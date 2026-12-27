use super::Source;
use crate::{branch::Branch, paths};
use anyhow::{Context, Result, ensure};
use md5::{Digest, Md5};
use prost::{Message, decode_length_delimiter};
use ruzstd::decoding::StreamingDecoder;
use std::{collections::HashSet, io::Read};

#[derive(Debug)]
pub struct Manifest {
    pub files: Vec<Asset>,
    pub(super) chunks: Source,
}

#[derive(Debug)]
pub struct Asset {
    pub path: String,
    pub size: u64,
    pub md5: String,
    pub(super) parts: Vec<Part>,
    #[cfg(test)]
    pub(super) fixture: Option<Vec<u8>>,
}

impl Asset {
    pub fn download_size(&self) -> u64 {
        #[cfg(test)]
        if self.fixture.is_some() {
            return self.size;
        }
        self.parts.iter().map(|p| p.packed).sum()
    }
}

// Wire types are local to this module. No network or disk work may be
// scheduled for the entries until their offsets and names have been checked.
#[derive(Clone, Message)]
pub(super) struct Entry {
    #[prost(string, tag = "1")]
    pub path: String,
    #[prost(message, repeated, tag = "2")]
    pub parts: Vec<Part>,
    #[prost(int32, tag = "3")]
    pub kind: i32,
    #[prost(uint64, tag = "4")]
    pub size: u64,
    #[prost(string, tag = "5")]
    pub md5: String,
}

#[derive(Clone, Message)]
pub(super) struct Part {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub md5: String,
    #[prost(uint64, tag = "3")]
    pub offset: u64,
    #[prost(uint64, tag = "4")]
    pub packed: u64,
    #[prost(uint64, tag = "5")]
    pub size: u64,
}

pub(super) fn valid_hash(hash: &str) -> bool {
    hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Part {
    pub(super) fn checksum(&self) -> Result<u64> {
        let (token, tail) = self.name.split_once('_').context("分片名缺少校验值")?;
        ensure!(
            token.len() == 16
                && token.bytes().all(|b| b.is_ascii_hexdigit())
                && (1..=200).contains(&tail.len())
                && tail
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
            "分片名格式错误"
        );
        Ok(u64::from_str_radix(token, 16)?)
    }
}

impl TryFrom<Entry> for Asset {
    type Error = anyhow::Error;

    fn try_from(mut entry: Entry) -> Result<Self> {
        let path = paths::relative(&entry.path)?;
        ensure!(
            entry.kind == 0 && valid_hash(&entry.md5),
            "无效的文件类型或 MD5"
        );
        let mut end = 0;
        for part in &mut entry.parts {
            part.checksum()?;
            ensure!(
                part.offset == end
                    && (1..=16 << 20).contains(&part.packed)
                    && (1..=16 << 20).contains(&part.size)
                    && valid_hash(&part.md5),
                "分片偏移、大小或 MD5 不合法"
            );
            part.md5.make_ascii_lowercase();
            end += part.size;
        }
        ensure!(entry.size == end, "分片未完整覆盖文件");
        entry.md5.make_ascii_lowercase();
        Ok(Self {
            path,
            size: end,
            md5: entry.md5,
            parts: entry.parts,
            #[cfg(test)]
            fixture: None,
        })
    }
}

pub(super) fn decode(
    mut bytes: &[u8],
    expected: u64,
    marker: &str,
    branch: Branch,
) -> Result<Vec<Asset>> {
    ensure!((1..=100_000).contains(&expected), "清单文件数量异常");
    let mut files = Vec::with_capacity(expected as usize);
    let mut names = HashSet::with_capacity(expected as usize);
    let mut contains_data = false;
    let game = marker == branch.exe();
    let data_root = if game {
        format!("{}/", branch.data())
    } else {
        let voice = marker
            .strip_prefix("Audio_")
            .and_then(|s| s.strip_suffix("_pkg_version"))
            .context("无法识别语音资源标识")?;
        format!("{}/StreamingAssets/AudioAssets/{voice}/", branch.data())
    }
    .to_ascii_lowercase();
    // Parse the repeated protobuf field incrementally. A corrupt body cannot
    // cause a single Vec allocation for millions of empty file messages.
    while !bytes.is_empty() {
        ensure!(
            bytes[0] == 0x0a && files.len() < expected as usize,
            "清单结构异常"
        );
        bytes = &bytes[1..];
        let len = decode_length_delimiter(&mut bytes)?;
        ensure!(len <= 2 << 20 && len <= bytes.len(), "清单文件条目长度错误");
        let (entry, next) = bytes.split_at(len);
        bytes = next;
        let raw = Entry::decode(entry)?;
        let path = raw.path.clone();
        let asset = Asset::try_from(raw).with_context(|| format!("资源 {path}"))?;
        let key = asset.path.to_lowercase();
        let data = key.starts_with(&data_root);
        contains_data |= data;
        ensure!(
            data || asset.path.eq_ignore_ascii_case(marker)
                || (game
                    && !key.contains('/')
                    && !matches!(key.as_str(), "config.ini" | "sdk_pkg_version")
                    && !key.ends_with(".exe")),
            "资源目录或程序名与分支不符：{}",
            asset.path
        );
        ensure!(names.insert(key), "清单包含重复文件：{}", asset.path);
        files.push(asset);
    }
    ensure!(
        files.len() == expected as usize
            && contains_data
            && names.contains(&marker.to_ascii_lowercase()),
        "清单缺少 {marker}、游戏数据或文件数不符"
    );
    Ok(files)
}

// Limit the zstd history window *before* constructing the decoder. Limiting
// only its output does not bound allocation for single-segment frames.
fn check_window(raw: &[u8]) -> Result<()> {
    ensure!(raw.len() >= 6, "zstd 帧不完整");
    let descriptor = raw[4];
    ensure!(descriptor & 3 == 0, "不支持带字典的 zstd 资源");
    if descriptor & 0x20 == 0 {
        // 10 + (window descriptor >> 3) is the base-2 window exponent.
        ensure!(raw[5] <= 16 << 3, "zstd 窗口大于 64 MiB");
    } else {
        let n = 1usize << (descriptor >> 6);
        let mut size = [0u8; 8];
        size[..n].copy_from_slice(raw.get(5..5 + n).context("zstd 缺少内容长度")?);
        ensure!(u64::from_le_bytes(size) <= 64 << 20, "zstd 单段过大");
    }
    Ok(())
}

pub(super) fn unpack(raw: &[u8], size: u64, md5: &str) -> Result<Vec<u8>> {
    check_window(raw)?;
    let mut decoder = StreamingDecoder::new(raw)?;
    let mut plain = vec![0; size as usize];
    decoder.read_exact(&mut plain).context("解压数据不完整")?;
    ensure!(
        decoder.read(&mut [0])? == 0 && decoder.into_inner().is_empty(),
        "解压长度不符或存在尾随数据"
    );
    let actual = format!("{:x}", Md5::digest(&plain));
    ensure!(md5.eq_ignore_ascii_case(&actual), "解压数据 MD5 校验失败");
    Ok(plain)
}
