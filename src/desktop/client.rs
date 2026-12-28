//! Reuse only the launch requirements fetched in this process. Never cache
//! permission to start the game or take official hashes from the webview.
use crate::{
    branch::Branch, install::Install, net::Http, paths, plan, sdk, sophon, transaction::Hash,
};
use anyhow::{Context, Result};
use serde::Serialize;
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;

#[derive(Serialize)]
pub(super) struct Release {
    version: String,
    preload: Option<String>,
    pub verified: bool,
    pub sdk_issue: Option<String>,
}

struct Official {
    version: String,
    preload: Option<String>,
    exe: Option<Hash>,
    sdk: Vec<sdk::Entry>,
}

impl Official {
    async fn fetch(http: &Http, game: &Install) -> Result<Self> {
        let branch = game.branch;
        let current = sophon::release(http, branch).await?;
        let mut exe = None;
        let mut sdk = Vec::new();
        if current.version == game.version {
            let manifest = sophon::manifest(http, branch, &current).await?;
            let asset = manifest
                .files
                .iter()
                .find(|a| a.path.eq_ignore_ascii_case(branch.exe()))
                .context("清单缺少客户端程序")?;
            exe = Some(plan::hash(asset));
            if branch == Branch::Bili {
                sdk = sdk::official_index(http).await?;
            }
        }
        Ok(Self {
            version: current.version,
            preload: current.preload,
            exe,
            sdk,
        })
    }

    async fn verify(&self, game: &Install) -> Result<Release> {
        let mut sdk_issue = None;
        if let Some(hash) = self.exe.clone() {
            let branch = game.branch;
            let root = game.path.clone();
            let entries = self.sdk.clone();
            sdk_issue = tokio::task::spawn_blocking(move || -> Result<_> {
                hash.verify(&paths::safe(&root, branch.exe())?, None)?;
                Ok(sdk::inspect(&root, branch, entries)?.issue())
            })
            .await??;
        }
        Ok(Release {
            version: self.version.clone(),
            preload: self.preload.clone(),
            verified: self.exe.is_some() && self.version == game.version && sdk_issue.is_none(),
            sdk_issue,
        })
    }
}

struct Slot {
    game: Install,
    data: Arc<OnceCell<Official>>,
}

#[derive(Default)]
pub(super) struct ClientChecks {
    current: Mutex<Option<Slot>>,
}

impl ClientChecks {
    pub fn clear(&self) {
        self.current.lock().unwrap().take();
    }

    pub async fn refresh(&self, http: &Http, game: &Install) -> Result<Release> {
        self.check(game, true, Official::fetch(http, game)).await
    }

    pub async fn for_launch(&self, http: &Http, game: &Install) -> Result<Release> {
        self.check(game, false, Official::fetch(http, game)).await
    }

    async fn check(
        &self,
        game: &Install,
        refresh: bool,
        fetch: impl Future<Output = Result<Official>>,
    ) -> Result<Release> {
        // A launch racing the home check waits for that request. Replacing the
        // cell detaches any previous request so a late response cannot win.
        let data = {
            let mut current = self.current.lock().unwrap();
            if refresh || current.as_ref().is_some_and(|slot| slot.game != *game) {
                *current = None;
            }
            current
                .get_or_insert_with(|| Slot {
                    game: game.clone(),
                    data: Arc::default(),
                })
                .data
                .clone()
        };
        data.get_or_try_init(|| fetch).await?.verify(game).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path, time::Instant};

    fn example(root: &Path, branch: Branch) -> Result<Install> {
        fs::create_dir_all(root.join(branch.data()))?;
        fs::write(root.join(branch.exe()), b"game")?;
        fs::write(
            root.join("config.ini"),
            format!(
                "[General]\nchannel={}\nsub_channel=0\ncps={}\ngame_version=7.3.0",
                branch.channel(),
                branch.cps()
            ),
        )?;
        Install::read(root)
    }

    fn official() -> Official {
        Official {
            version: "7.3.0".into(),
            preload: None,
            exe: Some(Hash::of(b"game")),
            sdk: Vec::new(),
        }
    }

    async fn no_request() -> Result<Official> {
        panic!("命中缓存时不应再次查询官方接口")
    }

    #[tokio::test]
    async fn concurrent_launch_reuses_home_request_and_rechecks_local_bytes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let game = example(temp.path(), Branch::Cn)?;
        let checks = ClientChecks::default();
        let home = checks.check(&game, true, async {
            tokio::task::yield_now().await;
            Ok(official())
        });
        let (initial, launch) =
            tokio::join!(biased; home, checks.check(&game, false, no_request()));
        assert!(initial?.verified && launch?.verified);
        fs::write(game.path.join(game.branch.exe()), b"fake")?;
        assert!(checks.check(&game, false, no_request()).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn refresh_replaces_old_version_and_never_reuses_failed_or_foreign_data() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let game = example(temp.path(), Branch::Cn)?;
        let checks = ClientChecks::default();
        let online = || async { Ok(official()) };
        let offline = || async { anyhow::bail!("offline") };
        assert!(checks.check(&game, true, online()).await?.verified);
        let updated = Official {
            version: "7.4.0".into(),
            exe: None,
            ..official()
        };
        assert!(
            !checks
                .check(&game, true, async { Ok(updated) })
                .await?
                .verified
        );
        assert!(!checks.check(&game, false, no_request()).await?.verified);
        assert!(checks.check(&game, true, offline()).await.is_err());
        assert!(checks.check(&game, false, offline()).await.is_err());
        assert!(checks.check(&game, false, online()).await?.verified);
        checks.clear();
        assert!(checks.check(&game, false, offline()).await.is_err());
        let second = example(&temp.path().join("other"), Branch::Cn)?;
        let mut changed = game.clone();
        changed.version = "7.4.0".into();
        for other in [second, changed] {
            assert!(checks.check(&game, true, online()).await?.verified);
            assert!(checks.check(&other, false, offline()).await.is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn missing_sdk_after_home_check_is_detected_offline() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let game = example(temp.path(), Branch::Bili)?;
        let mut data = official();
        let dll = "YuanShen_Data/Plugins/PCGameSDK.dll";
        for name in ["sdk_pkg_version", dll] {
            let path = game.path.join(name);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, b"sdk")?;
            data.sdk.push(sdk::Entry {
                path: name.into(),
                md5: Hash::of(b"sdk").md5,
                size: 3,
            });
        }
        let checks = ClientChecks::default();
        assert!(
            checks
                .check(&game, true, async { Ok(data) })
                .await?
                .verified
        );
        fs::remove_file(game.path.join(dll))?;
        let blocked = checks.check(&game, false, no_request()).await?;
        assert!(!blocked.verified && blocked.sdk_issue.unwrap().contains("PCGameSDK.dll"));
        fs::write(game.path.join(dll), b"bad")?;
        assert!(checks.check(&game, false, no_request()).await.is_err());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "read-only home and launch checks against an explicit installation"]
    async fn live_launch_check_without_starting_game() -> Result<()> {
        let Some(path) = std::env::var_os("GS_PREVIEW_ROOT") else {
            return Ok(());
        };
        let temp = tempfile::tempdir()?;
        let http = Http::new()?.with_cache(crate::cache::Cache::new(temp.path().into()));
        let checks = ClientChecks::default();
        let game = super::super::read_game(Path::new(&path))?;
        let start = Instant::now();
        let initial = checks.refresh(&http, &game).await?;
        let cold = start.elapsed();
        let start = Instant::now();
        let local = super::super::read_game(&game.path)?;
        let cached = checks.check(&local, false, no_request()).await?;
        eprintln!(
            "Home check {cold:?}, cached launch check {:?}, verified {}",
            start.elapsed(),
            cached.verified
        );
        assert_eq!(cached.verified, initial.verified);
        assert_eq!(cached.sdk_issue, initial.sdk_issue);
        Ok(())
    }
}
