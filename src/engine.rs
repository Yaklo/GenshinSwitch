use crate::{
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
use std::{fs, path::Path, time::Duration};

fn verify_files(
    root: &Path,
    manifests: &[sophon::Manifest],
    p: &Progress,
    stage: &'static str,
) -> Result<()> {
    p.begin(
        stage,
        "逐个文件计算校验值",
        plan::assets(manifests).map(|f| f.size).sum(),
        "bytes",
    );
    for a in plan::assets(manifests) {
        p.check()?;
        p.detail(&a.path);
        plan::hash(a).verify(&paths::safe(root, &a.path)?, Some(p))?;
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
    ensure!(
        sdk::installed(root, plan.game.branch)? == plan.old_sdk,
        "本机渠道组件已变化，请重新检测"
    );
    Ok(())
}

/// A cached plan can only be executed after confirming the release is still live.
pub async fn apply(http: &Http, plan: Plan, p: &Progress) -> Result<String> {
    ensure!(
        plan.created.elapsed() < Duration::from_secs(15 * 60),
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
    execute(http, plan, p).await
}

async fn execute(http: &Http, mut plan: Plan, p: &Progress) -> Result<String> {
    let root = plan.game.path.clone();
    transaction::ready(&root)?;
    p.check()?;
    recheck(&plan)?;
    ensure!(
        platform::available(&root)? >= plan.summary.required,
        "磁盘可用空间不足"
    );
    verify_files(&root, &plan.source, p, "校验原客户端").context("原客户端校验未完成")?;
    p.check()?;
    let _guard = transaction::write_lock(&root)?;
    recheck(&plan)?;
    let tx = Transaction::create(&root).context("无法创建切换工作区，请检查写入权限")?;
    let prepared = prepare(http, &mut plan, &tx, p).await;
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
    let mut result = format!(
        "已切换至{} v{}。{} 个游戏资源文件和 {} 个渠道文件已校验。",
        plan.summary.target.name(),
        plan.game.version,
        plan::assets(&plan.target).count(),
        sdk_files.len()
    );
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
    p.begin(
        "下载并校验官方资源",
        "正在准备文件",
        plan.summary.download,
        "bytes",
    );
    for &(i, j) in &plan.downloads {
        p.check()?;
        let m = &plan.target[i];
        let a = &m.files[j];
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
    p.check()?;
    recheck(plan)?;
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
            && installed.sub_channel == 0
            && installed.voices == plan.game.voices,
        "切换后的客户端标识或语音包不符"
    );
    verify_files(root, &plan.target, p, "复验目标客户端")?;
    ensure!(
        sdk::installed(root, installed.branch)? == expected,
        "渠道组件复验失败"
    );
    for edit in &plan.edits {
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
            let original = plan::assets(&plan.source)
                .find(|f| f.path.eq_ignore_ascii_case(path))
                .map(plan::hash)
                .or_else(|| {
                    plan.old_sdk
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
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        branch::Branch,
        plan::compare,
        sophon::{Asset, Manifest},
    };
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
            &Progress::default(),
        )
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
    async fn stale_cancelled_and_corrupt_plans_do_not_commit() -> Result<()> {
        let tmp = example()?;
        let dir = tmp.path();
        let http = Http::new()?;
        let make = || make_plan(dir, Branch::Os, sdk::Package::default());
        let p = Progress::default();
        p.cancel()?;
        assert!(execute(&http, make()?, &p).await.is_err());
        let stale = make()?;
        fs::write(dir.join("YuanShen_Data/shared"), b"evil")?;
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
        let http = Http::new()?;
        for branch in [Branch::Bili, Branch::Cn] {
            let package = sdk::fetch(&http, branch).await?;
            let plan = make_plan(tmp.path(), branch, package)?;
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
