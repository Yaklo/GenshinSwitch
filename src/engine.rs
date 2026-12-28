use crate::{
    branch::Branch,
    cache::Cache,
    install::Install,
    net::Http,
    paths,
    plan::{self, Plan},
    platform,
    progress::Progress,
    sdk, sophon,
    transaction::{self, Edit, Hash, Transaction},
};
use anyhow::{Context, Result, bail, ensure};
use std::{fs, time::Duration};
use uuid::Uuid;

const PLAN_LIFETIME: Duration = Duration::from_secs(15 * 60);

fn verify_sources(plan: &Plan, cache: &Cache, p: &Progress) -> Result<()> {
    let root = &plan.game.path;
    p.begin(
        "检查迁移路径",
        "仅读取文件属性",
        plan.summary.move_count as u64,
        "files",
    );
    for edit in &plan.edits {
        p.check()?;
        if let Edit::Move { from, to, .. } = edit {
            p.detail(from);
            edit.check_move(&paths::safe(root, from)?)?;
            ensure!(
                !paths::safe(root, to)?.try_exists()?,
                "迁移目标已被占用 {to}"
            );
            p.advance(1);
        }
    }
    p.begin(
        "校验原分支差异文件",
        "核对将被替换或移除的文件",
        plan.originals.values().map(|f| f.size).sum(),
        "bytes",
    );
    for a in plan.originals.values() {
        p.check()?;
        p.detail(&a.path);
        a.verify_original(cache, &paths::safe(root, &a.path)?, p)
            .with_context(|| format!("无法校验原分支差异文件 {}", a.path))?;
    }
    Ok(())
}

fn recheck(plan: &Plan) -> Result<()> {
    platform::idle()?;
    let root = &plan.game.path;
    ensure!(
        Install::read(root)? == plan.game,
        "本机配置已变化，请重新检测"
    );
    Ok(())
}

/// Both actions are tied to a human-reviewed plan and current official metadata.
async fn validate_release(http: &Http, plan: &Plan, p: &Progress) -> Result<()> {
    p.check()?;
    ensure!(
        plan.created.elapsed() < PLAN_LIFETIME,
        "预览已过期，请重新检测"
    );
    p.begin("重新核对官方版本", "检查分支与下载包是否有更新", 0, "none");
    let (src, dst, new_sdk) = tokio::try_join!(
        sophon::release(http, plan.game.branch),
        sophon::release(http, plan.summary.target),
        sdk::fetch(http, plan.summary.target)
    )?;
    ensure!(
        src.version == plan.game.version && dst.version == plan.game.version && new_sdk == plan.sdk,
        "官方发布信息已变化，请重新检测"
    );
    if plan.game.branch == Branch::Bili && !plan.summary.repair {
        ensure!(
            sdk::official_index(http).await? == plan.old_sdk.files,
            "B 服渠道包已更新，请重新检测"
        );
    }
    p.check()
}

pub async fn apply(http: &Http, plan: Plan, p: &Progress) -> Result<String> {
    validate_release(http, &plan, p).await?;
    execute(http, plan, p).await
}

pub async fn predownload(http: &Http, plan: Plan, p: &Progress) -> Result<Plan> {
    validate_release(http, &plan, p).await?;
    cache_targets(http, plan, p).await
}

/// Never open a game transaction, stage a file, or cache outgoing originals.
/// The only destination is the same verified cache used by a future switch.
async fn cache_targets(http: &Http, mut plan: Plan, p: &Progress) -> Result<Plan> {
    p.check()?;
    let root = plan.game.path.clone();
    transaction::ready(&root)?;
    ensure!(
        Install::read(&root)? == plan.game,
        "本机配置已变化，请重新检测"
    );
    p.begin("检查缓存空间", "检查目标分支的差异资源", 0, "none");
    let cache = plan.target_cache(http.cache());
    cache.check_predownload_space()?;
    let client = http.clone().with_cache(cache);
    p.begin(
        "预下载并校验差异资源",
        "只写入转服缓存",
        plan.summary.download + plan.summary.cached,
        "bytes",
    );
    for (manifest, asset) in plan.payloads() {
        p.check()?;
        p.detail(&asset.path);
        sophon::predownload(&client, manifest, asset, p).await?;
    }
    p.check()?;
    p.detail("官方渠道组件");
    sdk::predownload(&client, plan.summary.target, &plan.sdk, p).await?;
    p.check()?;

    // Return a fresh, single-use token. Never extend the lifetime of a
    // stale file plan if the download took longer than the review window.
    if plan.created.elapsed() >= PLAN_LIFETIME {
        plan = plan::preview(http, &root, plan.summary.target, p)
            .await
            .context("资源已缓存，原计划已过期，请重新检测")?;
    } else {
        plan.estimate_cache(client.cache(), p)?;
        plan.summary.available = platform::available(&root)?;
        plan.refresh_access(p)?;
        plan.summary.token = Uuid::new_v4().to_string();
    }
    p.check()?;
    ensure!(
        plan.summary.download == 0,
        "部分目标资源未能保存在缓存中，请检查缓存空间后重新检测"
    );
    Ok(plan)
}

async fn execute(http: &Http, mut plan: Plan, p: &Progress) -> Result<String> {
    let root = plan.game.path.clone();
    transaction::ready(&root)?;
    p.check()?;
    recheck(&plan)?;
    p.begin("复查转服权限", "确认游戏目录及待处理文件可写", 0, "none");
    plan.check_access(p)?;
    ensure!(
        platform::available(&root)? >= plan.summary.required,
        "磁盘可用空间不足"
    );
    let cache = plan
        .target_cache(http.cache())
        .reserving(plan.summary.required);
    let http = http.clone().with_cache(cache);
    if !plan.summary.repair {
        verify_sources(&plan, http.cache(), p)?;
    }
    p.check()?;
    let _guard = transaction::write_lock(&root)?;
    recheck(&plan)?;
    let tx = Transaction::create(&root).context("无法创建切换工作区，请检查写入权限")?;
    let prepared = prepare(&http, &mut plan, &tx, p).await;
    let sdk_files = match prepared {
        Ok(files) => files,
        Err(err) => {
            if let Err(cleanup) = tx.discard() {
                bail!("{err:#}。清理暂存文件失败 {cleanup:#}，请先恢复");
            }
            return Err(err);
        }
    };
    let warning = tx.commit(&plan.edits, p, || verify_target(&plan, &tx, &sdk_files, p))?;
    let mut result = if plan.summary.repair {
        format!(
            "已补齐 {} 个 B 服渠道文件，全部渠道组件复验通过。游戏分支和配置未变。",
            plan.edits.len()
        )
    } else {
        format!(
            "已切换至{} v{}。已校验 {} 个新增或替换的游戏文件、{} 个目标渠道文件，迁移 {} 个共用文件。",
            plan.summary.target.name(),
            plan.game.version,
            plan.summary.install,
            sdk_files.len(),
            plan.summary.move_count
        )
    };
    if let Some(w) = warning {
        result.push_str(&w);
    }
    Ok(result)
}

async fn prepare(
    http: &Http,
    plan: &mut Plan,
    tx: &Transaction,
    p: &Progress,
) -> Result<Vec<sdk::Entry>> {
    let root = &plan.game.path;
    if plan.summary.repair {
        p.begin(
            "修复 B 服渠道组件",
            "只暂存已确认缺失的文件",
            plan.sdk.download_size,
            "bytes",
        );
        sdk::stage_missing(http, &plan.sdk, &plan.old_sdk, &tx.stage, p).await?;
        p.check()?;
        recheck(plan)?;
        plan.old_sdk.recheck(root, plan.game.branch)?;
        p.seal()?;
        return Ok(plan.old_sdk.files.clone());
    }
    p.begin(
        "准备并校验差异文件",
        "复用本地缓存，下载缺少的分片",
        plan.summary.download + plan.summary.cached,
        "bytes",
    );
    for (m, a) in plan.payloads() {
        p.check()?;
        p.detail(&a.path);
        let output = paths::safe(&tx.stage, &a.path)?;
        fs::create_dir_all(output.parent().context("资源路径无效")?)?;
        sophon::assemble(http, m, a, &output, p).await?;
    }
    p.detail("官方渠道组件");
    let branch = plan.summary.target;
    let installed = sdk::stage(http, branch, &plan.sdk, &tx.stage, p).await?;
    for entry in &installed {
        let exists = paths::safe(root, &entry.path)?.try_exists()?;
        if exists {
            // Some channel-specific legacy files are also on the deprecation list.
            let index=plan.edits.iter().position(|edit| matches!(edit,Edit::Retire{path} if path.eq_ignore_ascii_case(&entry.path)))
                .with_context(||format!("渠道文件与未登记文件冲突，已停止以免覆盖 {}",entry.path))?;
            plan.edits.remove(index);
        }
        plan.edits.push(Edit::Put {
            path: entry.path.clone(),
            replace: exists,
            hash: Hash {
                size: entry.size,
                md5: entry.md5.clone(),
            },
        });
    }
    if !installed.is_empty() {
        // The channel file list is known only after reading its verified ZIP.
        let sdk_edits = &plan.edits[plan.edits.len() - installed.len()..];
        transaction::check_access(root, sdk_edits, true, p)?;
    }
    p.check()?;
    recheck(plan)?;
    plan.old_sdk.recheck(root, plan.game.branch)?;
    let updated = plan.game.for_target(branch);
    tx.config(&plan.game.config, &updated)?;
    plan.edits.push(Edit::Put {
        path: "config.ini".into(),
        replace: true,
        hash: Hash::of(updated.as_bytes()),
    });
    p.seal()?;
    Ok(installed)
}

fn verify_target(
    plan: &Plan,
    tx: &Transaction,
    expected: &[sdk::Entry],
    p: &Progress,
) -> Result<()> {
    let root = &plan.game.path;
    let installed = Install::read(root)?;
    ensure!(
        installed.branch == plan.summary.target
            && installed.version == plan.summary.version
            && (if plan.summary.repair {
                installed == plan.game
            } else {
                installed.sub_channel == 0
            })
            && installed.voices == plan.game.voices,
        "切换后的客户端标识或语音包不符"
    );
    p.begin(
        "复验转服文件",
        "核对分支标识、差异文件与迁移路径",
        plan.edits.len() as u64,
        "files",
    );
    // The domestic clients may share their executable. It is still an
    // identity check even when no game assets needed replacement.
    let exe = installed.branch.exe();
    if !plan
        .edits
        .iter()
        .any(|e| e.path().eq_ignore_ascii_case(exe))
    {
        let asset = plan::assets(&plan.target)
            .find(|a| a.path.eq_ignore_ascii_case(exe))
            .context("目标清单缺少客户端程序")?;
        plan::hash(asset).verify(&paths::safe(root, exe)?, None)?;
    }
    ensure!(
        sdk::installed(root, installed.branch)? == expected,
        "渠道组件复验失败"
    );
    if !plan.summary.repair {
        for entry in &plan.old_sdk.missing {
            ensure!(
                !paths::safe(root, &entry.path)?.try_exists()?,
                "切换时原渠道组件重新出现 {}",
                entry.path
            );
        }
    }
    for edit in &plan.edits {
        p.detail(edit.path());
        match edit {
            Edit::Move { to, .. } => edit.check_move(&paths::safe(root, to)?)?,
            Edit::Put { path, hash, .. }
                if !expected.iter().any(|f| f.path.eq_ignore_ascii_case(path)) =>
            {
                hash.verify(&paths::safe(root, path)?, None)?;
            }
            _ => {}
        }
        if let Edit::Move { from: path, .. } | Edit::Retire { path } | Edit::Quarantine { path } =
            edit
        {
            ensure!(
                !paths::safe(root, path)?.try_exists()?,
                "旧文件仍存在 {path}"
            );
        }
        if let Edit::Put {
            path,
            replace: true,
            ..
        }
        | Edit::Retire { path } = edit
        {
            let original = plan
                .originals
                .get(&path.to_lowercase())
                .map(plan::hash)
                .or_else(|| {
                    plan.old_sdk
                        .files
                        .iter()
                        .find(|f| f.path.eq_ignore_ascii_case(path))
                        .map(|f| Hash {
                            size: f.size,
                            md5: f.md5.clone(),
                        })
                })
                .or_else(|| (path == "config.ini").then(|| Hash::of(plan.game.config.as_bytes())))
                .context("备份中有未登记文件")?;
            original
                .verify(&tx.parked(path)?, None)
                .context("提交期间原文件发生变化")?;
        }
        p.advance(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        plan::compare,
        sophon::{Asset, Manifest},
    };
    use std::path::Path;
    use tempfile::TempDir;

    fn sample(branch: Branch) -> Vec<Manifest> {
        let exe = if branch == Branch::Os { b"os" } else { b"cn" };
        vec![Manifest::fixture(vec![
            Asset::fixture(branch.exe(), exe),
            Asset::fixture(&format!("{}/shared", branch.data()), b"same"),
            Asset::fixture(&format!("{}/different", branch.data()), exe),
            Asset::fixture("pkg_version", exe),
        ])]
    }
    fn example() -> Result<TempDir> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        fs::create_dir(dir.join("YuanShen_Data"))?;
        fs::write(
            dir.join("config.ini"),
            "[General]\r\nchannel = 1\r\nsub_channel = 1\r\ncps = mihoyo\r\ngame_version=7.3.0\r\nother=value",
        )?;
        for a in plan::assets(&sample(Branch::Cn)) {
            fs::write(
                dir.join(&a.path),
                if a.path.ends_with("shared") {
                    b"same".as_slice()
                } else {
                    b"cn"
                },
            )?;
        }
        fs::write(dir.join("YuanShen_Data/private"), b"untouched")?;
        Ok(tmp)
    }
    fn make_plan(dir: &Path, target: Branch, package: sdk::Package) -> Result<Plan> {
        let game = Install::read(dir)?;
        let branch = game.branch;
        compare(
            game,
            target,
            sample(branch),
            sample(target),
            package,
            sdk::installed(dir, branch)?,
            &Progress::default(),
        )
    }

    #[tokio::test]
    async fn incomplete_bili_can_switch_out_or_repair_without_replacing_files() -> Result<()> {
        const DLL: &str = "YuanShen_Data/Plugins/PCGameSDK.dll";
        const HELPER: &str = "YuanShen_Data/Plugins/BLPlatform64/helper.exe";
        for target in [Branch::Cn, Branch::Bili] {
            let game = example()?;
            let root = game.path();
            let cache = tempfile::tempdir()?;
            let http = Http::new()?.with_cache(Cache::new(cache.path().into()));
            let (pkg, official) = sdk::tests::cached_fixture(http.cache())?;
            let install = make_plan(root, Branch::Bili, pkg.clone())?;
            execute(&http, install, &Progress::default()).await?;
            let config = root.join("config.ini");
            let ini = fs::read_to_string(&config)?.replace("sub_channel = 0", "sub_channel = 1")
                + "\r\n[General]\r\ngame_version=7.3.0\r\n";
            fs::write(&config, &ini)?;
            fs::remove_file(root.join(DLL))?;
            let other = root.join("YuanShen_Data/Plugins/BLPlatform64/user.txt");
            fs::write(&other, b"untouched")?;
            let make = || {
                compare(
                    Install::read(root)?,
                    target,
                    sample(Branch::Bili),
                    sample(target),
                    if target == Branch::Bili {
                        pkg.clone()
                    } else {
                        sdk::Package::default()
                    },
                    official.clone(),
                    &Progress::default(),
                )
            };
            let stale = make()?;
            assert!(stale.old_sdk.issue().unwrap().contains("PCGameSDK.dll"));
            assert!(!root.join(DLL).exists());
            // The launcher may restore the missing file after preview. Even a
            // valid file invalidates the approved list of additions/removals.
            fs::write(root.join(DLL), b"abc")?;
            assert!(execute(&http, stale, &Progress::default()).await.is_err());
            assert_eq!(fs::read(root.join(DLL))?, b"abc");
            assert_eq!(fs::read_to_string(&config)?, ini);
            fs::remove_file(root.join(DLL))?;
            let mut plan = make()?;
            if target == Branch::Bili {
                assert!(plan.summary.repair);
                assert_eq!(plan.edits.len(), 1);
                assert!(
                    matches!(&plan.edits[0], Edit::Put { path, replace:false, .. } if path == DLL)
                );
                plan = cache_targets(&http, plan, &Progress::default()).await?;
                assert!(!root.join(DLL).exists());
                assert_eq!(plan.summary.download, 0);
            } else {
                assert!(!plan.summary.repair);
                assert!(plan.edits.iter().all(|edit| edit.path() != DLL));
            }
            let before = fs::metadata(root.join(HELPER))?.modified()?;
            execute(&http, plan, &Progress::default()).await?;
            assert_eq!(Install::read(root)?.branch, target);
            assert_eq!(fs::read(&other)?, b"untouched");
            if target == Branch::Bili {
                assert_eq!(fs::read_to_string(&config)?, ini);
                assert_eq!(fs::metadata(root.join(HELPER))?.modified()?, before);
                assert_eq!(sdk::installed(root, target)?, official);
                assert!(make().is_err());
            } else {
                assert!(official.iter().all(|e| !root.join(&e.path).exists()));
            }
            assert!(!transaction::pending(root)?);
        }
        Ok(())
    }

    #[tokio::test]
    async fn predownload_populates_only_target_cache_and_keeps_game_untouched() -> Result<()> {
        let game = example()?;
        let dir = game.path();
        let temp = tempfile::tempdir()?;
        let cache = Cache::new(temp.path().into());
        let http = Http::new()?.with_cache(cache.clone());
        let p = Progress::default();
        let make = || make_plan(dir, Branch::Os, sdk::Package::default());
        let mut plan = make()?;
        let original = plan.game.clone();
        let token = plan.summary.token.clone();
        let bytes = plan.summary.download;
        assert!(bytes > 0);
        // Lack of space for staging does not prevent using a separate cache.
        plan.summary.available = 0;
        let ready = cache_targets(&http, plan, &p).await?;
        assert_ne!(ready.summary.token, token);
        assert_eq!((ready.summary.download, ready.summary.cached), (0, bytes));
        assert_eq!(Install::read(dir)?, original);
        assert!(!dir.join(paths::WORK).exists());
        assert!(!dir.join(Branch::Os.data()).exists());
        for asset in plan::assets(&sample(Branch::Cn)) {
            plan::hash(asset).verify(&dir.join(&asset.path), None)?;
            assert_eq!(asset.cached_bytes(&cache, &p)?, 0);
        }
        // Three input files in this fixture share one target block.
        assert_eq!(cache.info()?.files, 1);
        assert_eq!(fs::read(dir.join("YuanShen_Data/private"))?, b"untouched");
        drop(ready);
        drop(http);
        drop(cache);

        let reopened = Http::new()?.with_cache(Cache::new(temp.path().into()));
        let mut next = make()?;
        next.estimate_cache(reopened.cache(), &p)?;
        assert_eq!((next.summary.download, next.summary.cached), (0, bytes));
        // Only an explicit second action may switch this simulated game.
        execute(&reopened, next, &Progress::default()).await?;
        assert_eq!(Install::read(dir)?.branch, Branch::Os);
        Ok(())
    }

    #[tokio::test]
    async fn predownload_refuses_expired_cancelled_or_unwritable_plans() -> Result<()> {
        let game = example()?;
        let dir = game.path();
        let make = || make_plan(dir, Branch::Os, sdk::Package::default());
        let http = Http::new()?;
        let mut expired = make()?;
        expired.created -= PLAN_LIFETIME;
        assert!(
            predownload(&http, expired, &Progress::default())
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("已过期")
        );
        let p = Progress::default();
        p.cancel()?;
        assert!(
            predownload(&http, make()?, &p)
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("取消")
        );
        assert!(
            cache_targets(&http, make()?, &Progress::default())
                .await
                .is_err()
        );
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("occupied");
        fs::write(&file, b"not a cache")?;
        let http = http.with_cache(Cache::new(file.clone()));
        assert!(
            cache_targets(&http, make()?, &Progress::default())
                .await
                .is_err()
        );
        assert_eq!(fs::read(file)?, b"not a cache");
        assert!(!dir.join(paths::WORK).exists());
        assert_eq!(Install::read(dir)?.branch, Branch::Cn);
        Ok(())
    }

    #[tokio::test]
    #[cfg(windows)]
    async fn denied_access_blocks_switch_but_preserves_preview_and_predownload() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = example()?;
        let root = tmp.path();
        let cache = tempfile::tempdir()?;
        let http = Http::new()?.with_cache(Cache::new(cache.path().into()));
        let config = root.join("config.ini");
        let before = fs::read(&config)?;
        let make = || make_plan(root, Branch::Os, sdk::Package::default());
        let allowed = make()?;
        assert!(allowed.summary.write_error.is_none());
        let held = fs::File::options().read(true).share_mode(1).open(&config)?;
        let blocked = make()?;
        assert!(
            blocked
                .summary
                .write_error
                .as_deref()
                .unwrap()
                .contains("config.ini")
        );
        let ready = cache_targets(&http, blocked, &Progress::default()).await?;
        assert_eq!(ready.summary.download, 0);
        assert!(ready.summary.write_error.is_some());
        let result = execute(&http, allowed, &Progress::default())
            .await
            .unwrap_err();
        assert!(result.to_string().contains("config.ini"));
        assert!(!root.join(paths::WORK).exists());
        assert_eq!(fs::read(&config)?, before);
        drop(held);
        assert!(make()?.summary.write_error.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn domestic_global_round_trip() -> Result<()> {
        let tmp = example()?;
        let dir = tmp.path();
        let http = Http::new()?;
        for branch in [Branch::Os, Branch::Cn] {
            let plan = make_plan(dir, branch, sdk::Package::default())?;
            assert_eq!(plan.summary.move_count, 1);
            assert_eq!(plan.summary.install, 3);
            execute(&http, plan, &Progress::default()).await?;
            assert_eq!(Install::read(dir)?.branch, branch);
            assert_eq!(fs::read(dir.join("YuanShen_Data/private"))?, b"untouched");
            assert!(fs::read_to_string(dir.join("config.ini"))?.ends_with("other=value"));
            assert!(!transaction::pending(dir)?);
        }
        Ok(())
    }

    #[tokio::test]
    async fn common_resources_do_not_trigger_integrity_checks_or_repairs() -> Result<()> {
        let tmp = example()?;
        let root = tmp.path();
        // These two common files are absent from disk. The third has
        // different bytes from both official manifests before the preview.
        let manifest = |branch: Branch| {
            let mut manifests = sample(branch);
            manifests[0]
                .files
                .push(Asset::fixture("missing.bin", b"shared"));
            manifests[0].files.push(Asset::fixture(
                &format!("{}/missing", branch.data()),
                b"shared",
            ));
            manifests
        };
        fs::write(
            root.join("YuanShen_Data/shared"),
            b"different local contents",
        )?;
        let plan = compare(
            Install::read(root)?,
            Branch::Os,
            manifest(Branch::Cn),
            manifest(Branch::Os),
            sdk::Package::default(),
            Vec::new(),
            &Progress::default(),
        )?;
        assert_eq!(plan.summary.move_count, 1);
        assert_eq!(plan.originals.len(), 3);
        assert_eq!(plan.downloads.len(), 3);
        execute(&Http::new()?, plan, &Progress::default()).await?;
        assert!(!root.join("missing.bin").exists());
        assert!(!root.join("GenshinImpact_Data/missing").exists());
        assert_eq!(
            fs::read(root.join("GenshinImpact_Data/shared"))?,
            b"different local contents"
        );
        Ok(())
    }

    #[tokio::test]
    async fn changed_or_retired_originals_are_still_protected() -> Result<()> {
        for path in ["pkg_version", "YuanShen_Data/different"] {
            let tmp = example()?;
            let root = tmp.path();
            let plan = make_plan(root, Branch::Os, sdk::Package::default())?;
            fs::write(root.join(path), b"xx")?;
            assert!(
                execute(&Http::new()?, plan, &Progress::default())
                    .await
                    .is_err()
            );
            assert_eq!(Install::read(root)?.branch, Branch::Cn);
            assert_eq!(fs::read(root.join(path))?, b"xx");
            assert!(!root.join(paths::WORK).exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn stale_cancelled_and_corrupt_plans_do_not_commit() -> Result<()> {
        let tmp = example()?;
        let dir = tmp.path();
        let http = Http::new()?;
        let make = || make_plan(dir, Branch::Os, sdk::Package::default());
        let p = Progress::default();
        p.cancel()?;
        assert!(execute(&http, make()?, &p).await.is_err());
        let stale = make()?;
        fs::write(dir.join("YuanShen_Data/shared"), b"changed")?;
        assert!(execute(&http, stale, &Progress::default()).await.is_err());
        assert!(!dir.join(paths::WORK).exists());
        fs::write(dir.join("YuanShen_Data/shared"), b"same")?;
        let stale = make()?;
        fs::write(dir.join("GenshinImpact.exe"), b"unknown")?;
        assert!(make().is_err());
        assert!(execute(&http, stale, &Progress::default()).await.is_err());
        assert_eq!(fs::read(dir.join("GenshinImpact.exe"))?, b"unknown");
        assert_eq!(fs::read(dir.join("YuanShen.exe"))?, b"cn");
        assert!(!transaction::pending(dir)?);
        Ok(())
    }

    #[tokio::test]
    async fn verification_failure_rolls_back_including_config() -> Result<()> {
        let tmp = example()?;
        let dir = tmp.path();
        let http = Http::new()?;
        let mut plan = make_plan(dir, Branch::Os, sdk::Package::default())?;
        let original = plan.game.clone();
        // Force the postcondition to fail after every edit has been applied.
        plan.summary.version = "0.0.0".into();
        let error = execute(&http, plan, &Progress::default())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("已恢复原客户端"));
        assert_eq!(Install::read(dir)?, original);
        assert!(!dir.join("GenshinImpact.exe").exists());
        assert_eq!(fs::read(dir.join("YuanShen_Data/shared"))?, b"same");
        assert!(!transaction::pending(dir)?);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "official Bilibili package, synthetic game directory only"]
    async fn live_bili_round_trip() -> Result<()> {
        let tmp = example()?;
        let cache = tempfile::tempdir()?;
        let release = sophon::release(&Http::new()?, Branch::Cn).await?;
        let ini = tmp.path().join("config.ini");
        fs::write(
            &ini,
            fs::read_to_string(&ini)?.replace("7.3.0", &release.version),
        )?;
        for (idx, branch) in [Branch::Bili, Branch::Cn, Branch::Bili]
            .into_iter()
            .enumerate()
        {
            let http = Http::new()?.with_cache(Cache::new(cache.path().into()));
            let package = sdk::fetch(&http, branch).await?;
            let mut plan = make_plan(tmp.path(), branch, package)?;
            plan.estimate_cache(http.cache(), &Progress::default())?;
            if idx == 2 {
                assert!(plan.summary.cached > 0 && plan.summary.download == 0);
                eprintln!(
                    "Bili SDK reused {} bytes after reopening the cache",
                    plan.summary.cached
                );
            } else {
                assert_eq!(plan.summary.cached, 0);
            }
            if idx == 0 {
                let initial = plan.game.clone();
                let size = plan.summary.download;
                plan = predownload(&http, plan, &Progress::default()).await?;
                assert!(size > 0);
                assert_eq!((plan.summary.cached, plan.summary.download), (size, 0));
                assert_eq!(Install::read(tmp.path())?, initial);
                assert!(!tmp.path().join(paths::WORK).exists());
                assert!(!tmp.path().join("sdk_pkg_version").exists());
                eprintln!(
                    "Bili predownload verified {size} bytes without installing SDK or creating a transaction"
                );
            }
            execute(&http, plan, &Progress::default()).await?;
            assert_eq!(Install::read(tmp.path())?.branch, branch);
            assert_eq!(
                tmp.path().join("sdk_pkg_version").is_file(),
                branch == Branch::Bili
            );
        }
        Ok(())
    }
}
