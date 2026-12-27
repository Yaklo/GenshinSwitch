//! Read-only comparison. The webview receives a summary and a one-use token,
//! never a writable file list or a download URL.
use crate::{
    branch::Branch,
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
    pub version: String,
    pub install: usize,
    pub move_count: usize,
    pub remove: usize,
    pub download: u64,
    pub required: u64,
    pub available: u64,
    pub notes: Vec<String>,
}

pub struct Plan {
    pub summary: Summary,
    pub created: Instant,
    pub game: Install,
    pub source: Vec<Manifest>,
    pub target: Vec<Manifest>,
    pub sdk: sdk::Package,
    pub edits: Vec<Edit>,
    pub downloads: Vec<(usize, usize)>,
    pub old_sdk: Vec<sdk::Entry>,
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
    ensure!(target != game.branch, "当前已是该分支");
    platform::idle()?;
    p.begin(
        "获取官方清单",
        "核对正式版、渠道包和已安装的语音包",
        0,
        "none",
    );
    let (source, dest, package) = tokio::try_join!(
        get_manifests(http, &game, game.branch, p),
        get_manifests(http, &game, target, p),
        sdk::fetch(http, target)
    )?;
    let progress = p.clone();
    let plan = tokio::task::spawn_blocking(move || {
        compare(game, target, source, dest, package, &progress)
    })
    .await??;
    if plan.game.branch == Branch::Bili {
        p.begin("校验 B 服渠道包", "与官方 SDK 清单核对", 0, "none");
        ensure!(
            sdk::official_index(http).await? == plan.old_sdk,
            "本地 B 服 SDK 与官方包不符，请先用官方启动器修复"
        );
    }
    p.check()?;
    Ok(plan)
}

fn key(path: &str) -> String {
    path.to_lowercase()
}

pub(crate) fn compare(
    game: Install,
    target: Branch,
    source: Vec<Manifest>,
    dest: Vec<Manifest>,
    package: sdk::Package,
    p: &Progress,
) -> Result<Plan> {
    let root = &game.path;
    p.check()?;
    let old_sdk = sdk::installed(root, game.branch)?;
    let src: HashMap<_, _> = assets(&source).map(|a| (key(&a.path), a)).collect();
    ensure!(src.len() == assets(&source).count(), "官方清单间有重复资源");
    let exe = src
        .get(&key(game.branch.exe()))
        .context("官方清单缺少客户端程序")?;
    p.begin("核对客户端", "正在与官方程序校验值比对", exe.size, "bytes");
    hash(exe)
        .verify(&paths::safe(root, &exe.path)?, Some(p))
        .context("本地程序不匹配，请用官方启动器修复")?;
    p.begin(
        "检查本地资源",
        "核对文件大小与路径",
        src.len() as u64,
        "files",
    );
    for asset in assets(&source) {
        p.check()?;
        p.detail(&asset.path);
        let file = paths::safe(root, &asset.path)?;
        let meta = file
            .metadata()
            .with_context(|| format!("缺少 {}，请用官方启动器修复", asset.path))?;
        ensure!(
            meta.is_file() && meta.len() == asset.size,
            "{} 与官方大小不符，请用官方启动器检查资源",
            asset.path
        );
        p.advance(1);
    }

    let mut edits = vec![];
    let mut downloads = vec![];
    let mut moved = HashSet::new();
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
                    ensure!(moved.insert(key(&prev.path)), "重复迁移 {}", prev.path);
                    edits.push(Edit::Move {
                        from: prev.path.clone(),
                        to: a.path.clone(),
                        hash: hash(a),
                    });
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
        .chain(old_sdk.iter().map(|f| &f.path))
        .chain(&package.deprecated)
    {
        let id = key(path);
        if targets.contains(&id) || moved.contains(&id) || retired.contains(&id) {
            continue;
        }
        let file = paths::safe(root, path)?;
        if file.try_exists()? {
            ensure!(file.is_file(), "不是普通文件 {path}");
            let owned = src.contains_key(&id) || old_sdk.iter().any(|f| key(&f.path) == id);
            retired.insert(id);
            edits.push(if owned {
                Edit::Retire { path: path.clone() }
            } else {
                Edit::Quarantine { path: path.clone() }
            });
        }
    }
    let mut notes =
        vec!["确认后将完整校验游戏，耗时取决于磁盘速度。请保持游戏和官方启动器关闭。".into()];
    if !game.voices.is_empty() {
        notes.push(format!(
            "已包含 {} 个语音包，内容相同的文件将在本机复用。",
            game.voices.len()
        ));
    }
    if target == Branch::Bili {
        notes.push("下载量包含官方 B 服 SDK，渠道组件单独安装。".into());
    }
    if game.branch == Branch::Bili {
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
        version: game.version.clone(),
        install: downloads.len(),
        move_count: moved.len(),
        remove: retired.len(),
        available: platform::available(root)?,
        required,
        download,
        notes,
    };
    p.check()?;
    Ok(Plan {
        summary,
        game,
        created: Instant::now(),
        source,
        target: dest,
        sdk: package,
        edits,
        downloads,
        old_sdk,
    })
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
        let http = Http::new()?;
        for target in [Branch::Cn, Branch::Bili, Branch::Os] {
            if target != local.branch {
                let plan = preview(&http, root, target, &Progress::default()).await?;
                // Verify originals that would be replaced or retired, without
                // creating a transaction or touching the user's game files.
                for original in assets(&plan.source) {
                    if plan.edits.iter().any(|e| {
                        matches!(e, Edit::Put { replace: true, .. } | Edit::Retire { .. })
                            && e.path().eq_ignore_ascii_case(&original.path)
                    }) {
                        hash(original).verify(&paths::safe(root, &original.path)?, None)?;
                    }
                }
                eprintln!(
                    "{} -> {} v{}: {} downloads ({} bytes), {} moves, {} retired",
                    local.branch.id(),
                    target.id(),
                    plan.summary.version,
                    plan.summary.install,
                    plan.summary.download,
                    plan.summary.move_count,
                    plan.summary.remove
                );
            }
        }
        Ok(())
    }
}
