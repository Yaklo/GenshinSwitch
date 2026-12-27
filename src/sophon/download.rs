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

    pub(super) fn accept(&self, cache: &Cache, packed: &[u8]) -> Result<Vec<u8>> {
        let plain = verify(self, packed)?;
        cache.store(&self.key(), &plain);
        Ok(plain)
    }
}

impl Asset {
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

async fn fetch(http: &Http, source: &Source, part: &Part, progress: &Progress) -> Result<Vec<u8>> {
    progress.check()?;
    if http.cache().enabled() {
        let client = http.clone();
        let spec = part.clone();
        if let Some(plain) =
            tokio::task::spawn_blocking(move || spec.cached(client.cache())).await?
        {
            return Ok(plain);
        }
        progress.check()?;
    }
    let bytes = http.bytes(&source.url(&part.name), part.packed).await?;
    progress.check()?;
    let spec = part.clone();
    let client = http.clone();
    tokio::task::spawn_blocking(move || spec.accept(client.cache(), &bytes))
        .await?
        .with_context(|| format!("校验分片 {} 失败", part.name))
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
    let result = write_asset(http, manifest, asset, &mut file, progress).await;
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(output).await;
    }
    result.with_context(|| format!("无法组装 {}", asset.path))
}

async fn write_asset(
    http: &Http,
    manifest: &Manifest,
    asset: &Asset,
    file: &mut fs::File,
    progress: &Progress,
) -> Result<()> {
    let mut hash = Md5::new();
    let mut written = 0;
    #[cfg(test)]
    if let Some(data) = &asset.fixture {
        file.write_all(data).await?;
        hash.update(data);
        written += data.len() as u64;
        progress.advance(written);
    }
    // buffered preserves manifest order, so random writes and re-reading the
    // assembled file are unnecessary. At most four chunks are in flight.
    let mut ready = stream::iter(0..asset.parts.len())
        .map(|index| fetch(http, &manifest.chunks, &asset.parts[index], progress))
        .buffered(4);
    for part in &asset.parts {
        let plain = ready.try_next().await?.context("缺少分片")?;
        progress.check()?;
        file.write_all(&plain).await?;
        hash.update(&plain);
        written += plain.len() as u64;
        progress.advance(part.packed);
    }
    ensure!(
        written == asset.size && format!("{:x}", hash.finalize()) == asset.md5,
        "组装后文件长度或 MD5 与清单不符"
    );
    file.flush().await?;
    file.sync_all().await?;
    Ok(())
}
