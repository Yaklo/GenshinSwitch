use super::{
    Asset, Manifest, Source,
    archive::{self, Part},
};
use crate::{
    cache::{Cache, Key},
    net::Http,
    progress::Progress,
};
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, TryStreamExt, stream};
use md5::{Digest, Md5};
use std::{fs::File, io::Read, path::Path};
use tokio::{fs, io::AsyncWriteExt};
use xxhash_rust::xxh64::xxh64;

pub(super) fn verify(part: &Part, bytes: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        bytes.len() as u64 == part.packed && xxh64(bytes, 0) == part.checksum()?,
        "分片下载长度或 xxHash64 校验失败"
    );
    archive::unpack(bytes, part.size, &part.md5)
}

impl Part {
    fn key(&self) -> Key {
        Key::chunk(&self.md5, self.size)
    }

    fn matches_plain(&self, bytes: &[u8]) -> bool {
        bytes.len() as u64 == self.size
            && self
                .md5
                .eq_ignore_ascii_case(&format!("{:x}", Md5::digest(bytes)))
    }

    fn cached(&self, cache: &Cache) -> Option<Vec<u8>> {
        let key = self.key();
        let plain = cache.read(&key)?;
        if self.matches_plain(&plain) {
            Some(plain)
        } else {
            cache.invalidate(&key);
            None
        }
    }

    pub(super) fn accept(&self, cache: &Cache, packed: &[u8], required: bool) -> Result<Vec<u8>> {
        let plain = verify(self, packed)?;
        if required {
            cache.store_required(&self.key(), &plain)?;
        } else {
            cache.store(&self.key(), &plain);
        }
        Ok(plain)
    }
}

impl Asset {
    pub fn cache_keys(&self) -> impl Iterator<Item = Key> + '_ {
        self.parts.iter().map(Part::key)
    }

    /// Preview and assembly use identical checks. Count wire bytes here so
    /// progress and the projected network saving use the same units.
    pub fn cached_bytes(&self, cache: &Cache, progress: &Progress) -> Result<u64> {
        progress.check()?;
        if !cache.enabled() {
            return Ok(0);
        }
        let mut total = 0;
        for part in &self.parts {
            progress.check()?;
            if part.cached(cache).is_some() {
                total += part.packed;
            }
        }
        Ok(total)
    }

    /// Only called for originals that are about to be replaced or retired.
    /// Collect reusable blocks during the existing pass over these files.
    pub fn verify_original(&self, cache: &Cache, path: &Path, p: &Progress) -> Result<()> {
        if !cache.enabled() || self.parts.is_empty() {
            return crate::transaction::Hash {
                size: self.size,
                md5: self.md5.clone(),
            }
            .verify(path, Some(p));
        }
        let mut file = File::open(path)?;
        ensure!(
            file.metadata()?.len() == self.size,
            "文件大小不符 {}",
            self.path
        );
        let mut digest = Md5::new();
        let mut plain = Vec::new();
        for part in &self.parts {
            p.check()?;
            // Manifest decoding has already checked contiguous offsets.
            plain.resize(part.size as usize, 0);
            file.read_exact(&mut plain)?;
            ensure!(
                part.matches_plain(&plain),
                "原文件分片与官方清单不符 {}",
                self.path
            );
            digest.update(&plain);
            cache.store(&part.key(), &plain);
            p.advance(part.size);
        }
        ensure!(
            format!("{:x}", digest.finalize()) == self.md5,
            "原文件与官方清单不符 {}",
            self.path
        );
        Ok(())
    }
}

async fn fetch(
    http: &Http,
    source: &Source,
    asset: &Asset,
    index: usize,
    progress: &Progress,
    required: bool,
) -> Result<Vec<u8>> {
    progress.check()?;
    let part = &asset.parts[index];
    if http.cache().enabled() {
        let client = http.clone();
        let spec = part.clone();
        if let Some(plain) =
            tokio::task::spawn_blocking(move || spec.cached(client.cache())).await?
        {
            progress.check()?;
            progress.advance(part.packed);
            return Ok(plain);
        }
        progress.check()?;
    }
    #[cfg(test)]
    if let Some(wire) = &asset.fixture {
        progress.advance(part.packed);
        return part.accept(http.cache(), wire, required);
    }
    let bytes = http
        .bytes_progress(&source.url(&part.name), part.packed, progress)
        .await?;
    progress.check()?;
    let spec = part.clone();
    let client = http.clone();
    tokio::task::spawn_blocking(move || spec.accept(client.cache(), &bytes, required))
        .await?
        .with_context(|| format!("处理分片 {} 失败", part.name))
}

/// Fetch and validate every chunk in order, including the complete file hash.
/// There is no staged file, so a failed cache write must fail the operation.
pub async fn predownload(
    http: &Http,
    manifest: &Manifest,
    asset: &Asset,
    progress: &Progress,
) -> Result<()> {
    progress.check()?;
    ensure!(http.cache().enabled(), "未启用资源缓存，无法预下载");
    stream_asset(http, manifest, asset, None, progress)
        .await
        .with_context(|| format!("无法预下载 {}", asset.path))
}

/// Write a new file in the transaction's isolated staging directory.
/// The caller owns the parent directory and must not promote it before success.
pub async fn assemble(
    http: &Http,
    manifest: &Manifest,
    asset: &Asset,
    output: &Path,
    progress: &Progress,
) -> Result<()> {
    progress.check()?;
    let mut file = fs::File::create_new(output)
        .await
        .with_context(|| format!("无法新建暂存文件 {}", output.display()))?;
    let result = stream_asset(http, manifest, asset, Some(&mut file), progress).await;
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(output).await;
    }
    result.with_context(|| format!("无法组装 {}", asset.path))
}

async fn stream_asset(
    http: &Http,
    manifest: &Manifest,
    asset: &Asset,
    mut output: Option<&mut fs::File>,
    progress: &Progress,
) -> Result<()> {
    let mut hash = Md5::new();
    let mut written = 0;
    let required = output.is_none();
    // buffered preserves manifest order, so random writes and re-reading the
    // assembled file are unnecessary. At most four chunks are in flight.
    let mut ready = stream::iter(0..asset.parts.len())
        .map(|index| fetch(http, &manifest.chunks, asset, index, progress, required))
        .buffered(4);
    while let Some(plain) = ready.try_next().await? {
        progress.check()?;
        if let Some(file) = &mut output {
            file.write_all(&plain).await?;
        }
        hash.update(&plain);
        written += plain.len() as u64;
    }
    ensure!(
        written == asset.size && format!("{:x}", hash.finalize()) == asset.md5,
        "文件长度或 MD5 与清单不符"
    );
    if let Some(file) = output {
        file.flush().await?;
        file.sync_all().await?;
    }
    Ok(())
}
