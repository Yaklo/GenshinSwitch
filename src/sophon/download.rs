use super::{
    Asset, Manifest, Source,
    archive::{self, Part},
};
use crate::{net::Http, progress::Progress};
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, TryStreamExt, stream};
use md5::{Digest, Md5};
use std::path::Path;
use tokio::{fs, io::AsyncWriteExt};
use xxhash_rust::xxh64::xxh64;

pub(super) fn verify(part: &Part, bytes: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        bytes.len() as u64 == part.packed && xxh64(bytes, 0) == part.checksum()?,
        "分片下载长度或 xxHash64 校验失败"
    );
    archive::unpack(bytes, part.size, &part.md5)
}

async fn fetch(http: &Http, source: &Source, part: &Part, progress: &Progress) -> Result<Vec<u8>> {
    progress.check()?;
    let bytes = http.bytes(&source.url(&part.name), part.packed).await?;
    progress.check()?;
    let spec = part.clone();
    tokio::task::spawn_blocking(move || verify(&spec, &bytes))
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
