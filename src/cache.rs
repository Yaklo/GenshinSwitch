//! Shared across branches and restarts. Switching tolerates a failed cache
//! write, but a predownload must persist all requested resources.
//! Every consumer must validate bytes against current official metadata.
//! No URLs, game paths, credentials or account data are stored here.
use crate::{paths, platform};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};
use uuid::Uuid;

const LIMIT: u64 = 4 * 1024 * 1024 * 1024;
const RESERVE: u64 = 1024 * 1024 * 1024;
const MAX_ENTRY: u64 = 128 * 1024 * 1024;

pub struct Key {
    kind: &'static str,
    digest: String,
    size: u64,
}

impl Key {
    pub fn manifest(md5: &str, packed: u64) -> Self {
        Self {
            kind: "manifest",
            digest: md5.to_ascii_lowercase(),
            size: packed,
        }
    }
    pub fn chunk(md5: &str, size: u64) -> Self {
        Self {
            kind: "chunk",
            digest: md5.to_ascii_lowercase(),
            size,
        }
    }
    pub fn sdk(md5: &str, size: u64) -> Self {
        Self {
            kind: "sdk",
            digest: md5.to_ascii_lowercase(),
            size,
        }
    }
    fn filename(&self) -> Option<String> {
        (valid_digest(&self.digest) && (1..=MAX_ENTRY).contains(&self.size))
            .then(|| format!("{}-{}-{}.bin", self.kind, self.digest, self.size))
    }
}

fn valid_digest(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

// Cleanup is deliberately non-recursive. Leave unrelated files, links,
// directories and alternate name formats alone, even in a portable profile.
fn owned(name: &str) -> bool {
    if let Some(id) = name
        .strip_prefix("write-")
        .and_then(|n| n.strip_suffix(".part"))
    {
        return valid_digest(id);
    }
    let Some((kind, tail)) = name.strip_suffix(".bin").and_then(|s| s.split_once('-')) else {
        return false;
    };
    let Some((digest, size)) = tail.split_once('-') else {
        return false;
    };
    matches!(kind, "chunk" | "sdk" | "manifest")
        && valid_digest(digest)
        && size
            .parse::<u64>()
            .is_ok_and(|n| (1..=MAX_ENTRY).contains(&n) && n.to_string() == size)
}

#[derive(Debug, Serialize)]
pub struct Info {
    pub path: String,
    pub used: u64,
    pub limit: u64,
    pub files: usize,
    pub enabled: bool,
}

struct Directory {
    path: PathBuf,
    limit: u64,
    // Avoid enumerating thousands of entries for every downloaded chunk.
    usage: Mutex<Option<(SystemTime, u64)>>,
}

struct Entry {
    file: PathBuf,
    size: u64,
    modified: SystemTime,
    partial: bool,
}

#[derive(Clone, Default)]
pub struct Cache {
    directory: Option<Arc<Directory>>,
    reserve: u64,
    // Do not evict a target block to make room for another part of the
    // same plan, including while saving the outgoing branch on switch.
    protected: Arc<HashMap<PathBuf, u64>>,
}

impl Cache {
    pub fn new(path: PathBuf) -> Self {
        Self::with_limit(path, LIMIT)
    }

    fn with_limit(path: PathBuf, limit: u64) -> Self {
        Self {
            directory: Some(Arc::new(Directory {
                path,
                limit,
                usage: Mutex::default(),
            })),
            reserve: RESERVE,
            protected: Arc::default(),
        }
    }

    /// Leave room for transaction staging even in a portable profile on the game disk.
    pub fn reserving(&self, required: u64) -> Self {
        Self {
            reserve: self.reserve.saturating_add(required),
            ..self.clone()
        }
    }

    pub fn enabled(&self) -> bool {
        self.directory.is_some()
    }

    pub(crate) fn check_writable(&self) -> Result<()> {
        let dir = self.directory.as_ref().context("未启用转服缓存")?;
        let _guard = dir.lock().context("无法写入转服缓存，请检查缓存目录")?;
        Ok(())
    }

    pub fn protecting(&self, keys: impl Iterator<Item = Key>) -> Self {
        let Some(dir) = &self.directory else {
            return self.clone();
        };
        let protected = keys
            .filter_map(|key| Some((dir.path.join(key.filename()?), key.size)))
            .collect();
        Self {
            protected: Arc::new(protected),
            ..self.clone()
        }
    }

    /// Check the cache volume, independently of space for installing the
    /// game. Keys are unique and hold the decompressed size for game blocks.
    pub fn check_predownload_space(&self) -> Result<()> {
        let dir = self.directory.as_ref().context("未启用转服缓存")?;
        let _guard = dir.lock().context("无法写入转服缓存，请检查缓存目录")?;
        let mut total = 0u64;
        let mut missing = 0u64;
        for (file, &size) in self.protected.iter() {
            total = total.saturating_add(size);
            ensure!(
                total <= dir.limit,
                "目标资源超过缓存容量上限，请直接切换分支"
            );
            let meta = paths::regular(file)?;
            ensure!(
                meta.as_ref().is_none_or(|m| m.is_file()),
                "缓存文件路径已被占用"
            );
            if meta.is_none_or(|m| m.len() != size) {
                missing += size;
            }
        }
        if missing > 0 {
            ensure!(
                platform::available(&dir.path)? >= self.reserve.saturating_add(missing),
                "缓存所在磁盘空间不足，需为差异文件腾出 {} MiB 并保留 1 GiB 可用空间",
                missing.div_ceil(1024 * 1024)
            );
        }
        Ok(())
    }

    pub fn read(&self, key: &Key) -> Option<Vec<u8>> {
        let dir = self.directory.as_ref()?;
        dir.check().ok()?;
        let path = dir.path.join(key.filename()?);
        let meta = paths::regular(&path).ok()??;
        if !meta.is_file() || meta.len() != key.size {
            self.invalidate(key);
            return None;
        }
        let mut file = File::options()
            .read(true)
            .write(true)
            .open(&path)
            .or_else(|_| File::open(&path))
            .ok()?;
        let mut data = vec![0; key.size as usize];
        file.read_exact(&mut data).ok()?;
        if file.metadata().ok()?.len() != key.size {
            return None;
        }
        // Last use is only an eviction hint. Read-only entries remain reusable.
        let _ = file.set_modified(SystemTime::now());
        Some(data)
    }

    pub fn store(&self, key: &Key, bytes: &[u8]) {
        if self.enabled() {
            let _ = self.store_required(key, bytes);
        }
    }

    pub fn store_required(&self, key: &Key, bytes: &[u8]) -> Result<()> {
        let dir = self.directory.as_ref().context("未启用转服缓存")?;
        let name = key.filename().context("资源大小或校验值无效")?;
        ensure!(bytes.len() as u64 == key.size, "缓存写入长度不符");
        dir.store(&name, bytes, self.reserve, &self.protected)
            .context("无法保存转服缓存")
    }

    pub fn invalidate(&self, key: &Key) {
        if let (Some(dir), Some(name)) = (&self.directory, key.filename())
            && let Ok(mut usage) = dir.usage.lock()
            && let Ok(_guard) = dir.lock()
        {
            let path = dir.path.join(name);
            if paths::regular(&path).is_ok_and(|m| m.is_some_and(|m| m.is_file())) {
                *usage = None;
                let _ = fs::remove_file(path);
            }
        }
    }

    pub fn info(&self) -> Result<Info> {
        let mut info = Info {
            path: String::new(),
            used: 0,
            limit: LIMIT,
            files: 0,
            enabled: false,
        };
        if let Some(dir) = &self.directory {
            info.path = dir.path.display().to_string();
            info.limit = dir.limit;
            if dir.ensure_dir().is_ok() {
                let entries = dir.entries()?;
                info.enabled = true;
                info.files = entries.len();
                info.used = entries.iter().map(|e| e.size).sum();
            }
        }
        Ok(info)
    }

    pub fn clear(&self) -> Result<Info> {
        if let Some(dir) = &self.directory {
            let mut usage = dir
                .usage
                .lock()
                .map_err(|_| anyhow::anyhow!("缓存锁不可用"))?;
            let _guard = dir.lock()?;
            *usage = None;
            for entry in dir.entries()? {
                fs::remove_file(&entry.file).context("无法清除部分缓存，请稍后重试")?;
            }
            return self.info();
        }
        self.info()
    }
}

impl Directory {
    fn check(&self) -> Result<fs::Metadata> {
        paths::regular(&self.path)?
            .filter(|m| m.is_dir())
            .context("缓存目录不可用")
    }

    fn ensure_dir(&self) -> Result<()> {
        if paths::regular(&self.path)?.is_none() {
            fs::create_dir_all(&self.path)?;
        }
        self.check()?;
        Ok(())
    }

    fn lock(&self) -> Result<File> {
        self.ensure_dir()?;
        let guard = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(paths::safe(&self.path, "cache.lock")?)?;
        guard.try_lock().context("另一个窗口正在写入缓存")?;
        Ok(guard)
    }

    fn entries(&self) -> Result<Vec<Entry>> {
        self.check()?;
        let mut entries = vec![];
        for item in fs::read_dir(&self.path)? {
            let item = item?;
            let name = item.file_name();
            let Some(name) = name.to_str().filter(|n| owned(n)) else {
                continue;
            };
            let file = item.path();
            if let Ok(Some(meta)) = paths::regular(&file)
                && meta.is_file()
            {
                entries.push(Entry {
                    file,
                    size: meta.len(),
                    modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    partial: name.ends_with(".part"),
                });
            }
        }
        Ok(entries)
    }

    fn make_room(&self, size: u64, protected: &HashMap<PathBuf, u64>) -> Result<u64> {
        let mut entries = self.entries()?;
        let mut used = entries.iter().map(|e| e.size).sum::<u64>();
        // Amortize scans when full. Only one writer holds the directory lock,
        // so any partial files here are leftovers from an interrupted write.
        let budget = if used.saturating_add(size) > self.limit {
            (self.limit - size).min(self.limit - self.limit / 8)
        } else {
            self.limit - size
        };
        entries.sort_by_key(|e| (!e.partial, e.modified));
        for entry in entries {
            if !entry.partial && used <= budget {
                break;
            }
            if !protected.contains_key(&entry.file) && fs::remove_file(&entry.file).is_ok() {
                used -= entry.size;
            }
        }
        ensure!(used <= self.limit - size, "缓存空间不足");
        Ok(used)
    }

    fn store(
        &self,
        name: &str,
        data: &[u8],
        reserve: u64,
        protected: &HashMap<PathBuf, u64>,
    ) -> Result<()> {
        let size = data.len() as u64;
        ensure!(size <= self.limit, "资源超过缓存上限");
        let mut usage = self
            .usage
            .lock()
            .map_err(|_| anyhow::anyhow!("缓存锁不可用"))?;
        let _guard = self.lock()?;
        let dest = self.path.join(name);
        let old = paths::regular(&dest)?;
        ensure!(old.as_ref().is_none_or(|m| m.is_file()), "缓存路径已占用");
        // Recording the outgoing branch can encounter the same blocks on
        // every switch. Avoid rewriting them. Reads still validate all bytes
        // and invalidate a damaged entry before requesting a replacement.
        if old.is_some_and(|m| m.len() == size) {
            return Ok(());
        }
        ensure!(
            platform::available(&self.path)? >= reserve.saturating_add(size),
            "磁盘剩余空间不足"
        );
        let modified = self.check()?.modified()?;
        let used = match usage.take() {
            Some((stamp, used)) if stamp == modified && used <= self.limit - size => used,
            _ => self.make_room(size, protected)?,
        };
        let replaced = paths::regular(&dest)?.map_or(0, |m| m.len());
        let temp = self
            .path
            .join(format!("write-{}.part", Uuid::new_v4().simple()));
        let mut file = File::create_new(&temp)?;
        let write = || -> Result<()> {
            file.write_all(data)?;
            // Cached bytes are always verified again. A lost write on power
            // failure costs a cache miss, so avoid a disk barrier per chunk.
            file.flush()?;
            drop(file);
            fs::rename(&temp, &dest)?;
            Ok(())
        };
        if let Err(e) = write() {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
        *usage = Some((
            self.check()?.modified()?,
            used.saturating_sub(replaced) + size,
        ));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const DIGEST: &str = "900150983cd24fb0d6963f7d28e17f72";

    #[test]
    fn clear_is_scoped_and_shared_across_instances() -> Result<()> {
        let tmp = tempdir()?;
        let root = tmp.path();
        let key = Key::chunk(DIGEST, 3);
        let cache = Cache::new(root.into());
        cache.store(&key, b"abc");
        cache.store(&Key::manifest(DIGEST, 3), b"abc");
        cache.store(&Key::sdk(DIGEST, 3), b"abc");
        let nested = root.join("unrelated");
        fs::create_dir(&nested)?;
        let private = nested.join(key.filename().unwrap());
        fs::write(&private, b"private")?;
        fs::write(root.join("config.ini"), b"config")?;
        fs::write(root.join("chunk-bad-3.bin"), b"other")?;
        fs::write(root.join(format!("write-{DIGEST}.part")), b"xyz")?;
        let reopened = Cache::new(root.into());
        let stats = reopened.info()?;
        assert_eq!((stats.used, stats.files), (12, 4));
        assert_eq!(reopened.read(&key).as_deref(), Some(b"abc".as_slice()));
        assert_eq!(reopened.clear()?.used, 0);
        assert!(cache.read(&key).is_none());
        assert_eq!(fs::read(private)?, b"private");
        assert_eq!(fs::read(root.join("config.ini"))?, b"config");
        assert_eq!(fs::read(root.join("chunk-bad-3.bin"))?, b"other");
        Ok(())
    }

    #[test]
    fn predownload_reserves_unique_blocks_and_protects_them_during_switch() -> Result<()> {
        let tmp = tempdir()?;
        let cache = Cache::with_limit(tmp.path().into(), 6);
        let chunk = || Key::chunk(DIGEST, 3);
        let sdk = || Key::sdk(DIGEST, 3);
        let other = || Key::manifest(DIGEST, 3);
        cache.store_required(&chunk(), b"abc")?;
        cache.store_required(&other(), b"abc")?;
        let plan = cache.protecting([chunk(), sdk(), chunk()].into_iter());
        plan.check_predownload_space()?;
        plan.store_required(&sdk(), b"abc")?;
        assert!(plan.read(&other()).is_none());
        // Saving a replaced original is optional and must not evict the
        // already downloaded target blocks, even when the cache is full.
        plan.reserving(1).store(&other(), b"abc");
        assert!(plan.read(&chunk()).is_some() && plan.read(&sdk()).is_some());
        assert_eq!(plan.info()?.used, 6);
        let too_large = cache.protecting([chunk(), sdk(), other()].into_iter());
        assert!(too_large.check_predownload_space().is_err());
        assert!(
            cache
                .protecting(std::iter::once(other()))
                .reserving(u64::MAX)
                .check_predownload_space()
                .is_err()
        );
        assert!(Cache::default().store_required(&chunk(), b"abc").is_err());
        Ok(())
    }

    #[test]
    fn quota_evicts_the_least_recently_used_entries() -> Result<()> {
        use std::time::Duration;
        let tmp = tempdir()?;
        let root = tmp.path();
        let cache = Cache::with_limit(root.into(), 6);
        let a = Key::chunk(DIGEST, 3);
        let b = Key::sdk(DIGEST, 3);
        let c = Key::manifest(DIGEST, 3);
        cache.store(&a, b"abc");
        cache.store(&b, b"abc");
        let earlier = SystemTime::now() - Duration::from_secs(3600);
        for key in [&a, &b] {
            File::options()
                .write(true)
                .open(root.join(key.filename().unwrap()))?
                .set_modified(earlier)?;
        }
        assert!(cache.read(&a).is_some());
        cache.store(&c, b"abc");
        assert!(cache.read(&a).is_some() && cache.read(&b).is_none() && cache.read(&c).is_some());
        assert_eq!(cache.info()?.used, 6);
        cache.store(&Key::sdk(DIGEST, 7), b"toolong");
        assert_eq!(cache.info()?.used, 6);
        Ok(())
    }

    #[test]
    fn short_files_bad_keys_and_unavailable_storage_are_cache_misses() -> Result<()> {
        let tmp = tempdir()?;
        let root = tmp.path();
        let key = Key::chunk(DIGEST, 3);
        let cache = Cache::new(root.into());
        cache.store(&Key::sdk("../not-an-md5", 3), b"abc");
        cache.store(&key, b"xx");
        cache.reserving(u64::MAX).store(&key, b"abc");
        assert_eq!(cache.info()?.files, 0);
        fs::write(root.join(key.filename().unwrap()), b"x")?;
        assert!(cache.read(&key).is_none());
        assert_eq!(cache.info()?.files, 0);
        let file = root.join("not-a-directory");
        fs::write(&file, b"keep")?;
        let bad = Cache::new(file.clone());
        bad.store(&key, b"abc");
        assert!(!bad.info()?.enabled);
        assert!(bad.read(&key).is_none() && bad.clear().is_err());
        assert_eq!(fs::read(file)?, b"keep");
        Ok(())
    }
}
