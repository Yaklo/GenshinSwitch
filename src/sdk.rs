//! Official channel metadata and the separately distributed Bilibili SDK.
//! Only the transaction layer may retire files from a live installation.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Cursor, Read};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use md5::{Digest, Md5};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;
use url::Url;
use zip::ZipArchive;

use crate::{
    branch::Branch,
    cache::{Cache, Key},
    net::Http,
    paths,
    progress::Progress,
};

const INDEX: &str = "sdk_pkg_version";
const ENTRY_LIMIT: usize = 2048;
const INDEX_LIMIT: u64 = 1024 * 1024;
const ZIP_LIMIT: u64 = 128 * 1024 * 1024;
const FILE_LIMIT: u64 = 256 * 1024 * 1024;
const TOTAL_LIMIT: u64 = 512 * 1024 * 1024;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Package {
    pub download_size: u64,
    /// Conservative space reservation. The API's decompressed_size can be too small.
    pub unpacked_size: u64,
    pub deprecated: Vec<String>,
    archive: Option<Archive>,
}

impl Package {
    pub fn cache_key(&self) -> Option<Key> {
        self.archive.as_ref().map(Archive::key)
    }

    fn target(&self, branch: Branch) -> Result<Option<Archive>> {
        ensure!(
            self.archive.is_some() == (branch == Branch::Bili),
            "缺少哔哩哔哩渠道包或与目标分支不符"
        );
        Ok(self.archive.clone())
    }

    /// A process-local index alone cannot supply the files for staging.
    /// Report only ZIP bytes that can be reused directly from disk.
    pub fn cached_bytes(&self, cache: &Cache) -> u64 {
        self.archive
            .as_ref()
            .and_then(|archive| archive.cached(cache))
            .map_or(0, |zip| zip.index.size)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
struct Archive {
    url: String,
    md5: String,
    #[serde(deserialize_with = "size")]
    size: u64,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Entry {
    #[serde(rename = "remoteName")]
    pub path: String,
    #[serde(rename = "fileSize", deserialize_with = "size")]
    pub size: u64,
    pub md5: String,
}

fn size<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    use serde::de::Error;
    match Value::deserialize(d)? {
        Value::String(s) => s.parse().map_err(D::Error::custom),
        Value::Number(n) => n
            .as_u64()
            .ok_or_else(|| D::Error::custom("SDK 文件大小无效")),
        _ => Err(D::Error::custom("SDK 文件大小无效")),
    }
}

fn digest(text: &str) -> Result<String> {
    ensure!(
        text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit()),
        "SDK 校验值无效"
    );
    Ok(text.to_ascii_lowercase())
}

fn url(branch: Branch, method: &str) -> Result<Url> {
    let mut url = Url::parse(&format!("{}/{method}", branch.hyp()))?;
    url.query_pairs_mut()
        .append_pair("channel", &branch.channel().to_string())
        .append_pair("game_ids[]", branch.game())
        .append_pair("launcher_id", branch.launcher())
        .append_pair("sub_channel", "0");
    Ok(url)
}

pub async fn fetch(http: &Http, branch: Branch) -> Result<Package> {
    let sdk = url(branch, "getGameChannelSDKs")?;
    let obsolete = url(branch, "getGameDeprecatedFileConfigs")?;
    let (catalog, deprecated) =
        tokio::try_join!(http.data(sdk.as_str()), http.data(obsolete.as_str()))?;
    parse_package(branch, catalog, deprecated)
}

fn parse_archive(branch: Branch, catalog: &Value) -> Result<Option<Archive>> {
    let items = catalog["game_channel_sdks"]
        .as_array()
        .context("官方渠道包列表缺失")?;
    if branch == Branch::Bili {
        ensure!(items.len() == 1, "未找到唯一的哔哩哔哩渠道包");
        let item = &items[0];
        ensure!(
            item["game"]["id"] == branch.game() && item["pkg_version_file_name"] == INDEX,
            "官方 SDK 游戏标识或版本清单名称不符"
        );
        let mut zip: Archive = serde_json::from_value(item["channel_sdk_pkg"].clone())
            .context("无法读取官方 SDK 信息")?;
        ensure!(
            (1..=ZIP_LIMIT).contains(&zip.size),
            "官方 SDK 包大小超出限制"
        );
        let source = Url::parse(&zip.url)?;
        ensure!(
            source.scheme() == "https"
                && source.host_str() == Some("launcher-webstatic.mihoyo.com")
                && source.username().is_empty()
                && source.password().is_none()
                && source.port().is_none(),
            "渠道包不在官方 SDK CDN 上"
        );
        zip.md5 = digest(&zip.md5)?;
        Ok(Some(zip))
    } else {
        ensure!(items.is_empty(), "此分支出现尚未支持的额外 SDK，已停止切换");
        Ok(None)
    }
}

fn parse_package(branch: Branch, catalog: Value, deprecated: Value) -> Result<Package> {
    let mut package = Package::default();
    if let Some(archive) = parse_archive(branch, &catalog)? {
        package.download_size = archive.size;
        package.unpacked_size = TOTAL_LIMIT;
        package.archive = Some(archive);
    }

    let records = deprecated["deprecated_file_configs"]
        .as_array()
        .context("官方弃用文件列表缺失")?;
    let mut seen = BTreeSet::new();
    for record in records {
        ensure!(
            record["game"]["id"] == branch.game(),
            "弃用列表与目标游戏不符"
        );
        for row in record["deprecated_files"]
            .as_array()
            .context("弃用列表格式错误")?
        {
            let name = paths::relative(row["name"].as_str().context("弃用文件缺少名称")?)?;
            // A root-level file is especially sensitive. Require a known engine
            // or legacy driver name even when it was returned by the API.
            let key = name.to_ascii_lowercase();
            let legacy = matches!(
                key.as_str(),
                "unityplayer.dll" | "mhyprot2.sys" | "mhyprot3.sys"
            );
            let component = name.starts_with(&format!("{}/", branch.data()))
                && (key.ends_with(".dll") || key.ends_with(".exe"));
            ensure!(legacy || component, "拒绝处理未支持的弃用文件 {name}");
            if seen.insert(key) {
                package.deprecated.push(name);
            }
        }
    }
    Ok(package)
}

/// Both ZIP names and the *local*, untrusted index must stay within this scope.
fn plugin(name: &str, branch: Branch) -> Result<String> {
    let path = paths::relative(name)?;
    let prefix = format!("{}/Plugins/", branch.data());
    let suffix = path
        .strip_prefix(&prefix)
        .context("SDK 文件超出目标插件目录")?;
    ensure!(
        branch == Branch::Bili
            && (suffix == "PCGameSDK.dll" || suffix.starts_with("BLPlatform64/")),
        "不是受支持的渠道组件 {path}"
    );
    Ok(path)
}

fn index(bytes: &[u8], branch: Branch) -> Result<Vec<Entry>> {
    let text = std::str::from_utf8(bytes)?.trim_start_matches('\u{feff}');
    let mut paths = BTreeSet::new();
    let mut files = Vec::new();
    let mut total = bytes.len() as u64;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let mut entry: Entry = serde_json::from_str(line).context("渠道清单格式错误")?;
        entry.path = plugin(&entry.path, branch)?;
        entry.md5 = digest(&entry.md5)?;
        ensure!(
            paths.insert(entry.path.to_ascii_lowercase()),
            "渠道清单中出现重复路径 {}",
            entry.path
        );
        ensure!(
            entry.size <= FILE_LIMIT && files.len() < ENTRY_LIMIT,
            "渠道清单超限"
        );
        total += entry.size;
        ensure!(total <= TOTAL_LIMIT, "渠道清单总大小超限");
        files.push(entry);
    }
    let dll = format!("{}/Plugins/PCGameSDK.dll", branch.data());
    ensure!(
        files.iter().any(|entry| entry.path == dll),
        "渠道清单未包含 PCGameSDK.dll"
    );
    files.push(Entry {
        path: INDEX.into(),
        size: bytes.len() as u64,
        md5: format!("{:x}", Md5::digest(bytes)),
    });
    Ok(files)
}

/// Files come from the current verified channel ZIP, never from a local list
/// of paths. Missing and foreign files must not be treated alike.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub files: Vec<Entry>,
    pub missing: Vec<Entry>,
}

impl Snapshot {
    pub fn issue(&self) -> Option<String> {
        let first = self.missing.first()?;
        let name = first.path.rsplit('/').next().unwrap_or(&first.path);
        Some(format!(
            "B 服缺少 {} 个渠道文件（{name}）。请先修复 B 服，或切换到其他分支。",
            self.missing.len()
        ))
    }

    pub fn recheck(&self, root: &Path, branch: Branch) -> Result<()> {
        ensure!(
            inspect(root, branch, self.files.clone())? == *self,
            "本机渠道组件已变化，请重新检测"
        );
        Ok(())
    }
}

fn verify_entry(path: &Path, entry: &Entry) -> Result<()> {
    let file = File::open(path).with_context(|| format!("无法读取 SDK 文件 {}", entry.path))?;
    let mut hash = Md5::new();
    let len = io::copy(&mut file.take(entry.size + 1), &mut hash)?;
    ensure!(
        len == entry.size && format!("{:x}", hash.finalize()) == entry.md5,
        "SDK 文件校验失败 {}，已停止以免改动未知文件",
        entry.path
    );
    Ok(())
}

pub(crate) fn inspect(root: &Path, branch: Branch, files: Vec<Entry>) -> Result<Snapshot> {
    if branch != Branch::Bili {
        ensure!(files.is_empty(), "非 B 服不应包含渠道包");
        installed(root, branch)?;
    } else {
        ensure!(
            files.iter().any(|e| e.path == INDEX),
            "缺少官方 B 服渠道清单"
        );
    }
    let mut missing = Vec::new();
    for entry in &files {
        let path = paths::safe(root, &entry.path)?;
        // Only an absent path is recoverable. Access errors, links, directory
        // collisions and content mismatches must abort instead of being skipped.
        if let Some(meta) = paths::regular(&path)? {
            ensure!(meta.is_file(), "渠道文件路径已被目录占用 {}", entry.path);
            verify_entry(&path, entry)?;
        } else {
            missing.push(entry.clone());
        }
    }
    Ok(Snapshot { files, missing })
}

/// Strict verification for staging and final verification. No omissions allowed.
pub fn installed(root: &Path, branch: Branch) -> Result<Vec<Entry>> {
    let path = paths::safe(root, INDEX)?;
    if branch != Branch::Bili {
        ensure!(
            !path.try_exists()?,
            "当前分支与本地 sdk_pkg_version 冲突，请先通过官方启动器修复"
        );
        return Ok(Vec::new());
    }
    let mut bytes = Vec::new();
    File::open(path)
        .context("缺少哔哩哔哩渠道清单，请先通过官方启动器修复")?
        .take(INDEX_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= INDEX_LIMIT, "渠道清单文件过大");
    let files = index(&bytes, branch)?;
    for entry in &files {
        verify_entry(&paths::safe(root, &entry.path)?, entry)?;
    }
    Ok(files)
}

/// Only an index extracted directly from a verified CDN package enters this
/// cache. Never populate it from mutable files in a game or staging directory.
struct VerifiedIndex {
    md5: String,
    size: u64,
    files: Vec<Entry>,
}

impl VerifiedIndex {
    fn matches(&self, archive: &Archive) -> bool {
        self.size == archive.size && self.md5 == archive.md5
    }

    fn read(archive: &Archive, bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() as u64 == archive.size
                && format!("{:x}", Md5::digest(bytes)) == archive.md5,
            "官方渠道包大小或 MD5 校验失败"
        );
        let mut zip = ZipArchive::new(Cursor::new(bytes))?;
        ensure!(zip.len() <= ENTRY_LIMIT, "渠道包文件过多");
        let mut raw = Vec::new();
        {
            let member = zip
                .by_name(INDEX)
                .context("官方渠道包缺少 sdk_pkg_version")?;
            let size = member.size();
            ensure!(
                member.is_file() && size <= INDEX_LIMIT,
                "官方渠道清单类型或大小异常"
            );
            member.take(size + 1).read_to_end(&mut raw)?;
            ensure!(raw.len() as u64 == size, "官方渠道清单长度异常");
        }
        let files = index(&raw, Branch::Bili)?;
        ensure!(
            zip.file_names().filter(|name| !name.ends_with('/')).count() == files.len(),
            "官方渠道包文件数量与清单不符"
        );
        for file in &files {
            let item = zip
                .by_name(&file.path)
                .with_context(|| format!("官方渠道包内缺少 {}", file.path))?;
            ensure!(
                item.is_file() && item.size() == file.size,
                "渠道清单与包内文件不符 {}",
                file.path
            );
        }
        Ok(Self {
            md5: archive.md5.clone(),
            size: archive.size,
            files,
        })
    }
}

struct VerifiedZip {
    bytes: Vec<u8>,
    index: VerifiedIndex,
}

enum Acquisition {
    BestEffort,
    Predownload(Progress),
}

impl Archive {
    fn key(&self) -> Key {
        Key::sdk(&self.md5, self.size)
    }

    fn cached(&self, cache: &Cache) -> Option<VerifiedZip> {
        let key = self.key();
        let bytes = cache.read(&key)?;
        match VerifiedIndex::read(self, &bytes) {
            Ok(index) => Some(VerifiedZip { bytes, index }),
            Err(_) => {
                cache.invalidate(&key);
                None
            }
        }
    }

    fn store_verified(
        &self,
        cache: &Cache,
        bytes: Vec<u8>,
        policy: Acquisition,
    ) -> Result<VerifiedZip> {
        let index = VerifiedIndex::read(self, &bytes)?;
        match policy {
            Acquisition::BestEffort => cache.store(&self.key(), &bytes),
            Acquisition::Predownload(progress) => {
                progress.check()?;
                cache
                    .store_required(&self.key(), &bytes)
                    .context("无法保存哔哩哔哩渠道包，请检查缓存目录及可用空间")?;
            }
        }
        Ok(VerifiedZip { bytes, index })
    }

    async fn acquire(self, http: &Http, policy: Acquisition) -> Result<VerifiedZip> {
        let disk = http.clone();
        let metadata = self.clone();
        if let Some(hit) =
            tokio::task::spawn_blocking(move || metadata.cached(disk.cache())).await?
        {
            if let Acquisition::Predownload(progress) = &policy {
                progress.check()?;
                progress.advance(hit.index.size);
            }
            return Ok(hit);
        }
        let bytes = match &policy {
            Acquisition::BestEffort => http.bytes(&self.url, self.size).await?,
            Acquisition::Predownload(progress) => {
                progress.check()?;
                http.bytes_progress(&self.url, self.size, progress).await?
            }
        };
        let disk = http.clone();
        tokio::task::spawn_blocking(move || self.store_verified(disk.cache(), bytes, policy))
            .await?
    }
}

// There is a single active Bilibili channel. Refresh metadata on each call,
// but serialize cache misses so concurrent checks share the large download.
static CURRENT: Mutex<Option<VerifiedIndex>> = Mutex::const_new(None);

pub async fn official_index(http: &Http) -> Result<Vec<Entry>> {
    let url = url(Branch::Bili, "getGameChannelSDKs")?;
    let catalog = http.data(url.as_str()).await?;
    let archive = parse_archive(Branch::Bili, &catalog)?.context("缺少哔哩哔哩渠道包")?;
    archive_index(http, archive).await
}

pub(crate) async fn package_index(http: &Http, package: &Package) -> Result<Vec<Entry>> {
    let archive = package.target(Branch::Bili)?.context("缺少 B 服渠道包")?;
    archive_index(http, archive).await
}

async fn archive_index(http: &Http, archive: Archive) -> Result<Vec<Entry>> {
    let mut cache = CURRENT.lock().await;
    if let Some(known) = cache.as_ref().filter(|v| v.matches(&archive)) {
        return Ok(known.files.clone());
    }
    let verified = archive.acquire(http, Acquisition::BestEffort).await?.index;
    let files = verified.files.clone();
    *cache = Some(verified);
    Ok(files)
}

/// Preloading needs the actual ZIP on disk, even when CURRENT already holds
/// its index. It never stages any files or touches the game directory.
pub async fn predownload(
    http: &Http,
    branch: Branch,
    package: &Package,
    progress: &Progress,
) -> Result<()> {
    progress.check()?;
    let Some(archive) = package.target(branch)? else {
        return Ok(());
    };
    ensure!(http.cache().enabled(), "请先启用缓存，再预下载渠道包");
    let mut current = CURRENT.lock().await;
    progress.check()?;
    let index = archive
        .acquire(http, Acquisition::Predownload(progress.clone()))
        .await?
        .index;
    progress.check()?;
    *current = Some(index);
    Ok(())
}

pub async fn stage(
    http: &Http,
    branch: Branch,
    package: &Package,
    stage: &Path,
    progress: &Progress,
) -> Result<Vec<Entry>> {
    progress.check()?;
    let Some(archive) = package.target(branch)? else {
        return Ok(Vec::new());
    };
    let mut current = CURRENT.lock().await;
    progress.check()?;
    let VerifiedZip { bytes, index } = archive.acquire(http, Acquisition::BestEffort).await?;
    // The progress total includes cached and transferred bytes exactly once.
    progress.advance(index.size);
    let stage = stage.to_owned();
    let progress = progress.clone();
    let files = tokio::task::spawn_blocking(move || {
        progress.check()?;
        unpack(&bytes, branch, &stage, &progress)
    })
    .await??;
    ensure!(files == index.files, "暂存 SDK 与官方清单不一致");
    *current = Some(index);
    Ok(files)
}

/// The official SDK is distributed as a single ZIP. For an in-place repair
/// only extract missing members into the transaction, never into the live game.
pub(crate) async fn stage_missing(
    http: &Http,
    package: &Package,
    snapshot: &Snapshot,
    stage: &Path,
    progress: &Progress,
) -> Result<()> {
    progress.check()?;
    let archive = package.target(Branch::Bili)?.context("缺少 B 服渠道包")?;
    let verified = archive.acquire(http, Acquisition::BestEffort).await?;
    ensure!(
        verified.index.files == snapshot.files,
        "官方渠道包已变化，请重新检测"
    );
    progress.advance(verified.index.size);
    let mut zip = ZipArchive::new(Cursor::new(verified.bytes))?;
    for entry in &snapshot.missing {
        progress.check()?;
        progress.detail(&entry.path);
        let member = zip.by_name(&entry.path)?;
        let mode = member.unix_mode().unwrap_or(0) & 0o170000;
        ensure!(
            member.is_file() && !member.is_symlink() && (mode == 0 || mode == 0o100000),
            "渠道包包含特殊文件 {}",
            entry.path
        );
        let dest = paths::safe(stage, &entry.path)?;
        fs::create_dir_all(dest.parent().context("渠道文件路径无效")?)?;
        let mut out = File::create_new(&dest)?;
        ensure!(
            io::copy(&mut member.take(entry.size + 1), &mut out)? == entry.size,
            "渠道文件长度不符 {}",
            entry.path
        );
        out.sync_all()?;
        drop(out);
        verify_entry(&dest, entry)?;
    }
    Ok(())
}

fn unpack(bytes: &[u8], branch: Branch, stage: &Path, progress: &Progress) -> Result<Vec<Entry>> {
    let mut zip = ZipArchive::new(Cursor::new(bytes))?;
    ensure!(zip.len() <= ENTRY_LIMIT, "渠道包文件过多");
    let mut remaining = TOTAL_LIMIT;
    let mut names = BTreeSet::new();
    for i in 0..zip.len() {
        progress.check()?;
        let member = zip.by_index(i)?;
        ensure!(!member.is_symlink(), "渠道包不能包含符号链接");
        if member.is_dir() {
            // Explicit directory entries are never created. Parents are
            // derived exclusively from validated file paths below.
            paths::relative(member.name().trim_end_matches(['/', '\\']))?;
            continue;
        }
        let mode = member.unix_mode().unwrap_or(0) & 0o170000;
        ensure!(mode == 0 || mode == 0o100000, "渠道包包含特殊文件");
        let (name, limit) = if member.name() == INDEX {
            (INDEX.to_string(), INDEX_LIMIT)
        } else {
            (plugin(member.name(), branch)?, FILE_LIMIT)
        };
        ensure!(
            names.insert(name.to_ascii_lowercase()),
            "渠道包存在重复文件 {name}"
        );
        let size = member.size();
        ensure!(size <= remaining.min(limit), "渠道包解压大小超限");
        remaining -= size;
        let dest = paths::safe(stage, &name)?;
        fs::create_dir_all(dest.parent().context("渠道文件路径无效")?)?;
        let mut out = File::create_new(dest)?;
        ensure!(
            io::copy(&mut member.take(size + 1), &mut out)? == size,
            "渠道文件长度不符 {name}"
        );
        out.sync_all()?;
    }
    // The index must describe precisely the files in this archive, even if
    // the staging area already holds unrelated Sophon downloads.
    ensure!(names.contains(INDEX), "渠道包缺少 sdk_pkg_version");
    let files = installed(stage, branch)?;
    ensure!(
        files.len() == names.len()
            && files
                .iter()
                .all(|f| names.contains(&f.path.to_ascii_lowercase())),
        "渠道包文件与 sdk_pkg_version 不一致"
    );
    Ok(files)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    use zip::{ZipWriter, write::SimpleFileOptions};

    const DLL: &str = "YuanShen_Data/Plugins/PCGameSDK.dll";
    const PLATFORM: &str = "YuanShen_Data/Plugins/BLPlatform64/helper.exe";

    fn row(path: &str) -> String {
        json!({"remoteName":path, "fileSize":"3", "md5":"900150983CD24FB0D6963F7D28E17F72"})
            .to_string()
    }

    fn archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in entries {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn resolves_only_expected_official_package() {
        let list = json!({"game_channel_sdks":[{
            "game":{"id":Branch::Bili.game()},
            "pkg_version_file_name":INDEX,
            "channel_sdk_pkg":{
                "url":"https://launcher-webstatic.mihoyo.com/launcher-public/test.zip",
                "size":"100",
                "md5":"900150983CD24FB0D6963F7D28E17F72"
            }
        }]});
        let empty = json!({"game_channel_sdks":[]});
        let clean = json!({"deprecated_file_configs":[]});
        let parse = |data| parse_package(Branch::Bili, data, clean.clone());
        let package = parse(list.clone()).unwrap();
        assert_eq!(package.download_size, 100);
        assert!(parse(empty.clone()).is_err());
        assert!(
            parse_package(Branch::Os, empty, clean.clone())
                .unwrap()
                .archive
                .is_none()
        );
        assert!(parse_package(Branch::Cn, list.clone(), clean.clone()).is_err());
        for (field, value) in [
            (
                "url",
                json!("https://launcher-webstatic.mihoyo.com.example.org/file"),
            ),
            ("size", json!(0)),
            ("md5", json!("bad")),
        ] {
            let mut broken = list.clone();
            broken["game_channel_sdks"][0]["channel_sdk_pkg"][field] = value;
            assert!(parse(broken).is_err());
        }
    }

    #[test]
    fn restricts_deprecation_to_target_game_components() {
        let parse = |id: &str, name: &str| {
            parse_package(
                Branch::Cn,
                json!({"game_channel_sdks":[]}),
                json!({"deprecated_file_configs":[{"game":{"id":id},"deprecated_files":[{"name":name}]}]}),
            )
        };
        let cn = Branch::Cn.game();
        assert_eq!(parse(cn, DLL).unwrap().deprecated, [DLL]);
        assert!(parse(cn, "mhyprot2.Sys").is_ok());
        assert!(parse(Branch::Os.game(), DLL).is_err());
        for name in [
            "config.ini",
            "user.dll",
            "GenshinImpact_Data/Plugins/PCGameSDK.dll",
            "YuanShen_Data/../user.dll",
        ] {
            assert!(parse(cn, name).is_err());
        }
    }

    #[test]
    fn installed_entries_are_limited_to_verified_sdk_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        assert!(installed(root, Branch::Cn)?.is_empty());
        assert!(installed(root, Branch::Bili).is_err());
        let index = format!("{}\n{}\n", row(DLL), row(PLATFORM));
        let bytes = archive(&[(INDEX, index.as_bytes()), (DLL, b"abc"), (PLATFORM, b"abc")]);
        let files = unpack(&bytes, Branch::Bili, root, &Progress::default())?;
        let official = VerifiedIndex::read(&description(&bytes), &bytes)?;
        assert_eq!(files, official.files);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].md5, "900150983cd24fb0d6963f7d28e17f72");
        fs::write(
            root.join("YuanShen_Data/Plugins/BLPlatform64/user.txt"),
            b"save me",
        )?;
        assert_eq!(installed(root, Branch::Bili)?, files);
        assert!(installed(root, Branch::Cn).is_err());
        fs::write(root.join(PLATFORM), b"xyz")?;
        assert!(installed(root, Branch::Bili).is_err());
        Ok(())
    }

    fn description(bytes: &[u8]) -> Archive {
        Archive {
            url: "https://launcher-webstatic.mihoyo.com/sdk.zip".into(),
            size: bytes.len() as u64,
            md5: format!("{:x}", Md5::digest(bytes)),
        }
    }

    pub(crate) fn cached_fixture(cache: &Cache) -> Result<(Package, Vec<Entry>)> {
        let text = format!("{}\n{}\n", row(DLL), row(PLATFORM));
        let bytes = archive(&[(INDEX, text.as_bytes()), (DLL, b"abc"), (PLATFORM, b"abc")]);
        let mut meta = description(&bytes);
        meta.url = "https://example.invalid/fixture.zip".into();
        let verified =
            meta.store_verified(cache, bytes, Acquisition::Predownload(Progress::default()))?;
        Ok((
            Package {
                download_size: meta.size,
                archive: Some(meta),
                ..Package::default()
            },
            verified.index.files,
        ))
    }

    #[test]
    fn only_absence_is_repairable_and_local_index_cannot_add_paths() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let expected = index(row(DLL).as_bytes(), Branch::Bili)?;
        let check = || inspect(root, Branch::Bili, expected.clone());
        assert_eq!(check()?.missing.len(), 2);
        fs::create_dir_all(root.join(DLL))?;
        assert!(check().is_err());
        fs::remove_dir(root.join(DLL))?;
        fs::write(root.join(DLL), b"bad")?;
        assert!(check().is_err());
        fs::write(root.join(DLL), b"abc")?;
        assert_eq!(check()?.missing[0].path, INDEX);
        fs::write(root.join(INDEX), format!("{}\n{}", row(DLL), row(PLATFORM)))?;
        assert!(check().is_err());
        fs::write(root.join(INDEX), row(DLL))?;
        assert!(check()?.issue().is_none());
        Ok(())
    }

    fn record_progress() -> (Progress, Arc<AtomicU64>) {
        let done = Arc::new(AtomicU64::new(0));
        let output = done.clone();
        let progress = Progress::new(move |event| {
            let value = serde_json::to_value(event).unwrap();
            output.store(value["done"].as_u64().unwrap(), Ordering::Relaxed);
        });
        (progress, done)
    }

    #[tokio::test]
    async fn disk_hit_stages_without_network_and_counts_progress() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache_dir = dir.path().join("cache");
        let text = row(DLL);
        let bytes = archive(&[(INDEX, text.as_bytes()), (DLL, b"abc")]);
        let mut meta = description(&bytes);
        let expected = meta
            .store_verified(
                &Cache::new(cache_dir.clone()),
                bytes,
                Acquisition::Predownload(Progress::default()),
            )?
            .index;
        // A fresh handle has no in-process file state. The URL cannot be
        // downloaded by Http, so a successful stage proves disk reuse.
        meta.url = "https://example.invalid/sdk.zip".into();
        let http = Http::new()?.with_cache(Cache::new(cache_dir));
        let package = Package {
            download_size: meta.size,
            archive: Some(meta),
            ..Package::default()
        };
        assert_eq!(package.cached_bytes(http.cache()), expected.size);
        assert_eq!(Package::default().cached_bytes(http.cache()), 0);
        let (progress, done) = record_progress();
        progress.begin("preload", "", expected.size, "bytes");
        predownload(&http, Branch::Bili, &package, &progress).await?;
        assert_eq!(done.load(Ordering::Relaxed), expected.size);
        assert!(http.cache().read(&package.cache_key().unwrap()).is_some());
        assert!(!dir.path().join("cache").join(INDEX).exists());
        progress.begin("sdk", "", expected.size, "bytes");
        let dest = tempfile::tempdir()?;
        let result = stage(&http, Branch::Bili, &package, dest.path(), &progress).await?;
        assert_eq!(result, expected.files);
        assert_eq!(done.load(Ordering::Relaxed), expected.size);
        assert_eq!(fs::read(dest.path().join(DLL))?, b"abc");
        // The in-memory index cannot substitute for the evicted package.
        http.cache().invalidate(&package.cache_key().unwrap());
        assert!(
            predownload(&http, Branch::Bili, &package, &progress)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn predownload_requires_the_right_branch_and_writable_cache() -> Result<()> {
        let disabled = Cache::default();
        let http = Http::new()?.with_cache(disabled.clone());
        let empty = Package::default();
        assert!(empty.cache_key().is_none());
        let p = Progress::default();
        for branch in [Branch::Cn, Branch::Os] {
            predownload(&http, branch, &empty, &p).await?;
        }
        assert!(predownload(&http, Branch::Bili, &empty, &p).await.is_err());
        let text = row(DLL);
        let bytes = archive(&[(INDEX, text.as_bytes()), (DLL, b"abc")]);
        let meta = description(&bytes);
        let package = Package {
            archive: Some(meta.clone()),
            download_size: meta.size,
            ..Package::default()
        };
        assert!(predownload(&http, Branch::Cn, &package, &p).await.is_err());
        assert!(
            predownload(&http, Branch::Bili, &package, &p)
                .await
                .is_err()
        );
        assert!(
            meta.store_verified(
                &disabled,
                bytes.clone(),
                Acquisition::Predownload(p.clone())
            )
            .is_err()
        );
        meta.store_verified(&disabled, bytes, Acquisition::BestEffort)?;
        p.cancel()?;
        assert!(
            predownload(&http, Branch::Bili, &package, &p)
                .await
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn corrupt_zip_is_a_miss_and_invalid_index_is_never_stored() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = Cache::new(dir.path().to_owned());
        let text = row(DLL);
        let valid = archive(&[(INDEX, text.as_bytes()), (DLL, b"abc")]);
        let meta = description(&valid);
        let package = Package {
            archive: Some(meta.clone()),
            ..Package::default()
        };
        let key = Key::sdk(&meta.md5, meta.size);
        let mut bad = valid.clone();
        bad[0] ^= 1;
        cache.store(&key, &bad);
        assert_eq!(package.cached_bytes(&cache), 0);
        assert!(cache.read(&key).is_none());
        meta.store_verified(&cache, valid, Acquisition::BestEffort)?;
        assert_eq!(package.cached_bytes(&cache), meta.size);
        let no_index = archive(&[(DLL, b"abc")]);
        let other = description(&no_index);
        assert!(
            other
                .store_verified(
                    &cache,
                    no_index,
                    Acquisition::Predownload(Progress::default())
                )
                .is_err()
        );
        assert!(cache.read(&Key::sdk(&other.md5, other.size)).is_none());
        Ok(())
    }

    #[test]
    fn official_index_requires_verified_content_and_ignores_url_rotation() -> Result<()> {
        let text = row(DLL);
        let bytes = archive(&[(INDEX, text.as_bytes()), (DLL, b"abc")]);
        let mut meta = description(&bytes);
        let verified = VerifiedIndex::read(&meta, &bytes)?;
        meta.url.push_str("?revision=1");
        assert!(verified.matches(&meta));
        meta.size += 1;
        assert!(!verified.matches(&meta));
        assert!(VerifiedIndex::read(&meta, &bytes).is_err());
        meta.size -= 1;
        meta.md5 = "0".repeat(32);
        assert!(!verified.matches(&meta));
        assert!(VerifiedIndex::read(&meta, &bytes).is_err());
        Ok(())
    }

    #[test]
    fn official_index_rejects_missing_or_mismatched_members() {
        let text = row(DLL);
        for bytes in [
            archive(&[(DLL, b"abc")]),
            archive(&[(INDEX, text.as_bytes())]),
            archive(&[(INDEX, text.as_bytes()), (DLL, b"abcd")]),
        ] {
            assert!(VerifiedIndex::read(&description(&bytes), &bytes).is_err());
        }
    }

    #[test]
    fn untrusted_index_cannot_claim_arbitrary_plugins() {
        for path in [
            DLL,
            INDEX,
            "YuanShen_Data/Plugins/mod.dll",
            "YuanShen_Data/Plugins/BLPlatform64/../mod.dll",
        ] {
            let text = format!("{}\n{}", row(DLL), row(path));
            assert!(index(text.as_bytes(), Branch::Bili).is_err());
        }
        assert!(index(row(PLATFORM).as_bytes(), Branch::Bili).is_err());
    }

    #[test]
    fn rejects_unregistered_missing_corrupt_and_escaping_zip_entries() {
        let version = row(DLL);
        let dll = (DLL, b"abc".as_slice());
        let info = (INDEX, version.as_bytes());
        for entries in [
            vec![dll],
            vec![info],
            vec![info, (DLL, b"xyz")],
            vec![info, dll, (PLATFORM, b"abc")],
            vec![
                info,
                dll,
                (
                    "YuanShen_Data/Plugins/BLPlatform64/../../../escape.exe",
                    b"x",
                ),
            ],
        ] {
            let dir = tempfile::tempdir().unwrap();
            assert!(
                unpack(
                    &archive(&entries),
                    Branch::Bili,
                    dir.path(),
                    &Progress::default()
                )
                .is_err()
            );
            assert!(!dir.path().join("escape.exe").exists());
        }
    }

    #[tokio::test]
    #[ignore = "downloads the official Bilibili SDK into a temporary directory"]
    async fn live_channel_packages() -> Result<()> {
        let cache = tempfile::tempdir()?;
        let http = Http::new()?.with_cache(Cache::new(cache.path().to_owned()));
        for branch in [Branch::Cn, Branch::Bili, Branch::Os] {
            let dir = tempfile::tempdir()?;
            let package = fetch(&http, branch).await?;
            let (progress, done) = record_progress();
            progress.begin("preload", "", package.download_size, "bytes");
            predownload(&http, branch, &package, &progress).await?;
            assert_eq!(done.load(Ordering::Relaxed), package.download_size);
            assert_eq!(package.cached_bytes(http.cache()), package.download_size);
            assert!(!cache.path().join(INDEX).exists() && !cache.path().join(DLL).exists());
            let files = stage(&http, branch, &package, dir.path(), &Progress::default()).await?;
            assert_eq!(files.is_empty(), branch != Branch::Bili);
            if branch == Branch::Bili {
                let meta = package.archive.as_ref().unwrap();
                assert!(
                    CURRENT
                        .lock()
                        .await
                        .as_ref()
                        .is_some_and(|cached| cached.matches(meta))
                );
                assert_eq!(official_index(&http).await?, installed(dir.path(), branch)?);
            }
            eprintln!(
                "{branch:?}: {} bytes, {} SDK files, {} deprecated files",
                package.download_size,
                files.len(),
                package.deprecated.len()
            );
        }
        Ok(())
    }
}
