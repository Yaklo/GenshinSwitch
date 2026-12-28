//! Read-only comparison. The webview receives a summary and a one-use token,
//! never a writable file list or a download URL.
use crate::{
    branch::Branch,
    cache::Cache,
    install::Install,
    net::Http,
    paths, platform,
    progress::Progress,
    sdk,
    sophon::{self, Asset, Manifest},
    transaction::{self, Edit, Hash},
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Instant,
};
use uuid::Uuid;

#[derive(Clone, Serialize, Debug)]
pub struct Summary {
    pub token: String,
    pub source: Branch,
    pub target: Branch,
    pub repair: bool,
    pub version: String,
    pub install: usize,
    pub move_count: usize,
    pub remove: usize,
    pub download: u64,
    pub cached: u64,
    pub required: u64,
    pub available: u64,
    pub write_error: Option<String>,
    pub notes: Vec<String>,
}

pub struct Plan {
    pub summary: Summary,
    pub created: Instant,
    pub game: Install,
    /// Only official game files being replaced or retired, keyed by normalized path.
    pub originals: HashMap<String, Asset>,
    pub target: Vec<Manifest>,
    pub sdk: sdk::Package,
    pub edits: Vec<Edit>,
    pub downloads: Vec<(usize, usize)>,
    pub(crate) old_sdk: sdk::Snapshot,
}

pub fn hash(a: &Asset) -> Hash {
    Hash {
        size: a.size,
        md5: a.md5.clone(),
    }
}

pub fn assets(manifests: &[Manifest]) -> impl Iterator<Item = &Asset> {
    manifests.iter().flat_map(|m| &m.files)
}

async fn get_manifests(
    http: &Http,
    game: &Install,
    branch: Branch,
    p: &Progress,
) -> Result<Vec<Manifest>> {
    let release = sophon::release(http, branch).await?;
    ensure!(
        release.version == game.version,
        "本地版本 {}，{}正式版 {}。请先用官方启动器更新到相同的正式版",
        game.version,
        branch.name(),
        release.version
    );
    p.check()?;
    let mut all = vec![sophon::manifest(http, branch, &release).await?];
    for language in &game.voices {
        p.check()?;
        all.push(sophon::category(http, branch, &release, language).await?);
    }
    Ok(all)
}

pub async fn preview(http: &Http, root: &Path, target: Branch, p: &Progress) -> Result<Plan> {
    let root = paths::root(root)?;
    transaction::ready(&root)?;
    let game = Install::read(&root)?;
    let repair = target == game.branch;
    ensure!(!repair || target == Branch::Bili, "当前已是该分支");
    platform::idle()?;
    p.begin(
        "获取官方清单",
        if repair {
            "核对 B 服版本和官方渠道包"
        } else {
            "核对正式版、渠道包和已安装的语音包"
        },
        0,
        "none",
    );
    let (source, dest, package) = if repair {
        // Only the base manifest is needed to establish the client's identity.
        let (release, package) =
            tokio::try_join!(sophon::release(http, target), sdk::fetch(http, target))?;
        ensure!(
            release.version == game.version,
            "本地版本与 B 服正式版本不符，请先更新"
        );
        (
            vec![sophon::manifest(http, target, &release).await?],
            Vec::new(),
            package,
        )
    } else {
        tokio::try_join!(
            get_manifests(http, &game, game.branch, p),
            get_manifests(http, &game, target, p),
            sdk::fetch(http, target)
        )?
    };
    p.check()?;
    let official = if game.branch == Branch::Bili {
        p.begin("校验 B 服渠道包", "与官方 SDK 清单核对", 0, "none");
        if repair {
            sdk::package_index(http, &package).await?
        } else {
            sdk::official_index(http).await?
        }
    } else {
        Vec::new()
    };
    let progress = p.clone();
    let cache = http.cache().clone();
    let plan = tokio::task::spawn_blocking(move || -> Result<Plan> {
        let mut plan = compare(game, target, source, dest, package, official, &progress)?;
        plan.estimate_cache(&cache, &progress)?;
        Ok(plan)
    })
    .await??;
    p.check()?;
    Ok(plan)
}

impl Plan {
    // A missing write right prevents committing, but cache-only operations
    // and the read-only preview are still useful.
    pub fn refresh_access(&mut self, p: &Progress) -> Result<()> {
        p.begin("检查转服权限", "检查工作区与本次文件操作的权限", 0, "none");
        self.summary.write_error = self.check_access(p).err().map(|err| format!("{err:#}"));
        p.check()
    }

    pub fn check_access(&self, p: &Progress) -> Result<()> {
        transaction::check_access(&self.game.path, &self.edits, !self.summary.repair, p)
    }

    pub fn payloads(&self) -> impl Iterator<Item = (&Manifest, &Asset)> {
        self.downloads.iter().map(|&(i, j)| {
            let manifest = &self.target[i];
            (manifest, &manifest.files[j])
        })
    }

    pub fn target_cache(&self, cache: &Cache) -> Cache {
        cache.protecting(
            self.payloads()
                .flat_map(|(_, asset)| asset.cache_keys())
                .chain(self.sdk.cache_key()),
        )
    }

    /// Count the wire bytes saved by verified hits. No target payload is
    /// downloaded during detection, and staging rechecks every hit.
    pub fn estimate_cache(&mut self, cache: &Cache, p: &Progress) -> Result<()> {
        p.check()?;
        let total = self.summary.download + self.summary.cached;
        p.begin("检查转服缓存", "核对渠道包和差异分片", total, "bytes");
        let mut cached = self.sdk.cached_bytes(cache);
        p.advance(self.sdk.download_size);
        for (_, asset) in self.payloads() {
            p.detail(&asset.path);
            cached += asset.cached_bytes(cache, p)?;
            p.advance(asset.download_size());
        }
        self.summary.download = total.checked_sub(cached).context("缓存估算异常")?;
        self.summary.cached = cached;
        Ok(())
    }
}

fn key(path: &str) -> String {
    path.to_lowercase()
}

fn repair_plan(
    game: Install,
    source: Vec<Manifest>,
    package: sdk::Package,
    old_sdk: sdk::Snapshot,
    p: &Progress,
) -> Result<Plan> {
    ensure!(
        game.branch == Branch::Bili && package.cache_key().is_some(),
        "仅支持修复 B 服渠道组件"
    );
    ensure!(
        !old_sdk.missing.is_empty(),
        "B 服渠道文件完整，无需修复，请刷新首页"
    );
    let edits: Vec<_> = old_sdk
        .missing
        .iter()
        .map(|entry| Edit::Put {
            path: entry.path.clone(),
            replace: false,
            hash: Hash {
                size: entry.size,
                md5: entry.md5.clone(),
            },
        })
        .collect();
    let summary = Summary {
        token: Uuid::new_v4().to_string(),
        source: game.branch,
        target: game.branch,
        repair: true,
        version: game.version.clone(),
        install: edits.len(),
        move_count: 0,
        remove: 0,
        available: platform::available(&game.path)?,
        write_error: None,
        required: 64 * 1024 * 1024 + old_sdk.missing.iter().map(|f| f.size).sum::<u64>(),
        download: package.download_size,
        cached: 0,
        notes: vec![
            format!(
                "将从官方渠道包补齐 {} 个缺失文件，包括 {}。",
                edits.len(),
                edits[0].path()
            ),
            "保留现有文件和 config.ini，不切换分支。".into(),
        ],
    };
    let mut plan = Plan {
        summary,
        game,
        created: Instant::now(),
        originals: HashMap::new(),
        target: source,
        sdk: package,
        edits,
        downloads: Vec::new(),
        old_sdk,
    };
    plan.refresh_access(p)?;
    Ok(plan)
}

pub(crate) fn compare(
    game: Install,
    target: Branch,
    source: Vec<Manifest>,
    dest: Vec<Manifest>,
    package: sdk::Package,
    official: Vec<sdk::Entry>,
    p: &Progress,
) -> Result<Plan> {
    let root = &game.path;
    p.check()?;
    let old_sdk = sdk::inspect(root, game.branch, official)?;
    let src: HashMap<_, _> = assets(&source).map(|a| (key(&a.path), a)).collect();
    ensure!(src.len() == assets(&source).count(), "官方清单间有重复资源");
    let exe = src
        .get(&key(game.branch.exe()))
        .context("官方清单缺少客户端程序")?;
    p.begin("核对客户端", "正在与官方程序校验值比对", exe.size, "bytes");
    hash(exe)
        .verify(&paths::safe(root, &exe.path)?, Some(p))
        .context("本地程序不匹配，请用官方启动器修复")?;
    if target == game.branch {
        return repair_plan(game, source, package, old_sdk, p);
    }
    p.begin("比较官方清单", "识别转服差异和路径迁移", 0, "none");

    let mut edits = vec![];
    let mut downloads = vec![];
    let mut moved = HashSet::new();
    let mut originals = HashSet::new();
    let mut targets = HashSet::new();
    let mut download = package.download_size;
    // Same-volume renames require no second copy of unchanged game data.
    let mut required = package.unpacked_size + 64 * 1024 * 1024;
    let data_prefix = format!("{}/", target.data());
    for (i, m) in dest.iter().enumerate() {
        for (j, a) in m.files.iter().enumerate() {
            p.check()?;
            let id = key(&a.path);
            ensure!(targets.insert(id.clone()), "目标清单路径重复 {}", a.path);
            let previous = src.get(&id);
            if let Some(prev) = previous {
                if prev.size == a.size && prev.md5 == a.md5 {
                    continue;
                }
                ensure!(
                    paths::safe(root, &a.path)?.is_file(),
                    "缺少待替换的转服文件 {}",
                    a.path
                );
                originals.insert(id);
            } else {
                let file = paths::safe(root, &a.path)?;
                ensure!(
                    !file.try_exists()?,
                    "目标路径已有未登记文件，已停止以免覆盖 {}",
                    a.path
                );
                if let Some(suffix) = a.path.strip_prefix(&data_prefix)
                    && let Some(prev) = src.get(&key(&format!("{}/{suffix}", game.branch.data())))
                    && prev.size == a.size
                    && prev.md5 == a.md5
                {
                    // A missing common resource is left to the official
                    // repair tool. Existing ones only need a same-volume rename.
                    let path = paths::safe(root, &prev.path)?;
                    if path.try_exists()? {
                        ensure!(moved.insert(key(&prev.path)), "重复迁移 {}", prev.path);
                        edits.push(Edit::relocate(prev.path.clone(), a.path.clone(), &path)?);
                    }
                    continue;
                }
            }
            required = required.checked_add(a.size).context("资源大小溢出")?;
            download = download
                .checked_add(a.download_size())
                .context("下载大小溢出")?;
            edits.push(Edit::Put {
                path: a.path.clone(),
                replace: previous.is_some(),
                hash: hash(a),
            });
            downloads.push((i, j));
        }
    }
    ensure!(
        targets.contains(&key(target.exe())),
        "目标清单缺少客户端程序"
    );

    let mut retired = HashSet::new();
    for path in assets(&source)
        .map(|a| &a.path)
        .chain(old_sdk.files.iter().map(|f| &f.path))
        .chain(&package.deprecated)
    {
        p.check()?;
        let id = key(path);
        if targets.contains(&id) || moved.contains(&id) || retired.contains(&id) {
            continue;
        }
        let file = paths::safe(root, path)?;
        if file.try_exists()? {
            ensure!(file.is_file(), "不是普通文件 {path}");
            let game_file = src.contains_key(&id);
            if game_file {
                originals.insert(id.clone());
            }
            let owned = game_file || old_sdk.files.iter().any(|f| key(&f.path) == id);
            retired.insert(id);
            edits.push(if owned {
                Edit::Retire { path: path.clone() }
            } else {
                Edit::Quarantine { path: path.clone() }
            });
        }
    }
    let mut notes = vec!["仅校验转服涉及的文件。共用文件改路径时不读取内容。".into()];
    if !game.voices.is_empty() {
        notes.push(format!(
            "已包含 {} 个语音包，内容相同的文件将在本机复用。",
            game.voices.len()
        ));
    }
    if target == Branch::Bili {
        notes.push("将单独安装官方 B 服 SDK，已缓存的渠道包可复用。".into());
    }
    if game.branch == Branch::Bili {
        if !old_sdk.missing.is_empty() {
            notes.push(format!(
                "B 服有 {} 个渠道文件已缺失，切出时会跳过，无需先修复。",
                old_sdk.missing.len()
            ));
        }
        notes.push("将移除已登记并通过校验的原 B 服渠道组件。".into());
    }
    let quarantine = edits
        .iter()
        .filter(|e| matches!(e, Edit::Quarantine { .. }))
        .count();
    if quarantine > 0 {
        notes.push(format!(
            "移除项中有 {quarantine} 个官方弃用的旧文件，将单独隔离并保留。"
        ));
    }
    notes.push("将备份 config.ini 并写入目标分支的默认子渠道。账号和角色数据不会迁移。".into());
    let summary = Summary {
        token: Uuid::new_v4().to_string(),
        source: game.branch,
        target,
        repair: false,
        version: game.version.clone(),
        install: downloads.len(),
        move_count: moved.len(),
        remove: retired.len(),
        available: platform::available(root)?,
        write_error: None,
        required,
        download,
        cached: 0,
        notes,
    };
    p.check()?;
    let mut plan = Plan {
        summary,
        game,
        created: Instant::now(),
        originals: source
            .into_iter()
            .flat_map(|m| m.files)
            .filter_map(|a| {
                let id = key(&a.path);
                originals.contains(&id).then_some((id, a))
            })
            .collect(),
        target: dest,
        sdk: package,
        edits,
        downloads,
        old_sdk,
    };
    plan.refresh_access(p)?;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "explicit game path for a read-only comparison"]
    async fn local_preview() -> Result<()> {
        let Ok(path) = std::env::var("GS_PREVIEW_ROOT") else {
            return Ok(());
        };
        let root = Path::new(&path);
        let local = Install::read(root)?;
        let tmp = tempfile::tempdir()?;
        let http = Http::new()?.with_cache(Cache::new(tmp.path().into()));
        for target in [Branch::Cn, Branch::Bili, Branch::Os] {
            if target != local.branch {
                let progress = Progress::default();
                let plan = preview(&http, root, target, &progress).await?;
                eprintln!(
                    "Game write permission check: {:?}",
                    plan.summary.write_error
                );
                // Verify originals that would be replaced or retired, without
                // creating a transaction or touching the user's game files.
                for original in plan.originals.values() {
                    original.verify_original(
                        http.cache(),
                        &paths::safe(root, &original.path)?,
                        &progress,
                    )?;
                }
                let reopened = Cache::new(tmp.path().into());
                let mut reusable = 0;
                for original in plan.originals.values() {
                    reusable += original.cached_bytes(&reopened, &progress)?;
                }
                eprintln!(
                    "{} -> {} v{}: {} downloads ({} bytes), {} moves, {} retired, {} originals, {} bytes reusable in reverse",
                    local.branch.id(),
                    target.id(),
                    plan.summary.version,
                    plan.summary.install,
                    plan.summary.download,
                    plan.summary.move_count,
                    plan.summary.remove,
                    plan.originals.len(),
                    reusable
                );
            }
        }
        Ok(())
    }
}
