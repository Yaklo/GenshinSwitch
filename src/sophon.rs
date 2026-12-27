//! Resolve the official main release once, then pin all requested categories
//! (game and installed voice packs) to the same build.
mod archive;
mod download;

pub use archive::{Asset, Manifest};
pub use download::{assemble, predownload};

use crate::{
    branch::Branch,
    cache::{Cache, Key},
    net::Http,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tokio::sync::OnceCell;
use url::Url;

#[cfg(test)]
mod tests;

pub struct Release {
    pub version: String,
    pub preload: Option<String>,
    branch: Branch,
    build: Url,
    catalogue: OnceCell<Value>,
}

impl std::fmt::Debug for Release {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Release")
            .field("branch", &self.branch)
            .field("version", &self.version)
            .field("preload", &self.preload)
            .finish_non_exhaustive()
    }
}

fn field<'a>(object: &'a Value, key: &str) -> Result<&'a str> {
    object[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .with_context(|| format!("官方响应缺少 {key}"))
}

fn number(object: &Value, key: &str) -> Result<u64> {
    let value = &object[key];
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .with_context(|| format!("官方响应的 {key} 字段无效"))
}

fn unique<'a>(
    array: &'a Value,
    name: &str,
    predicate: impl Fn(&Value) -> bool,
) -> Result<&'a Value> {
    let mut items = array
        .as_array()
        .context("官方响应缺少列表")?
        .iter()
        .filter(|item| predicate(item));
    let item = items
        .next()
        .with_context(|| format!("未找到官方 {name} 信息"))?;
    ensure!(items.next().is_none(), "官方 {name} 信息重复");
    Ok(item)
}

pub async fn release(http: &Http, branch: Branch) -> Result<Release> {
    let url = Url::parse_with_params(
        &format!("{}/getGameBranches", branch.hyp()),
        [
            ("launcher_id", branch.launcher()),
            ("language", "zh-cn"),
            ("game_ids[]", branch.game()),
        ],
    )?;
    parse_release(&http.data(url.as_str()).await?, branch)
}

fn version(tag: &str) -> Option<[u32; 3]> {
    let mut parts = tag.split('.');
    let mut result = [0; 3];
    for value in &mut result {
        let part = parts.next()?;
        if !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *value = part.parse().ok()?;
    }
    parts.next().is_none().then_some(result)
}

fn parse_release(data: &Value, branch: Branch) -> Result<Release> {
    let game = unique(&data["game_branches"], branch.id(), |g| {
        g["game"]["id"] == branch.game()
    })?;
    let main = &game["main"];
    ensure!(main["branch"] == "main", "官方未提供正式分支");
    let tag = field(main, "tag")?;
    let current = version(tag).context("正式分支版本号无效")?;
    let build = Url::parse_with_params(
        &format!("{}/getBuild", branch.sophon()),
        [
            ("branch", "main"),
            ("package_id", field(main, "package_id")?),
            ("password", field(main, "password")?),
            ("tag", tag),
        ],
    )?;
    Ok(Release {
        version: tag.to_owned(),
        preload: game["pre_download"]["tag"]
            .as_str()
            .filter(|s| version(s).is_some_and(|v| v > current))
            .map(str::to_owned),
        branch,
        build,
        catalogue: OnceCell::new(),
    })
}

#[derive(Debug)]
struct Source {
    prefix: String,
    suffix: String,
}

impl Source {
    fn parse(object: &Value) -> Result<Self> {
        ensure!(
            number(object, "encryption")? == 0
                && object["password"].as_str().unwrap_or_default().is_empty()
                && number(object, "compression")? == 1,
            "仅支持公开的 zstd 分片与清单"
        );
        let prefix = field(object, "url_prefix")?.trim_end_matches('/');
        let url = Url::parse(prefix)?;
        let suffix = object["url_suffix"].as_str().unwrap_or_default();
        ensure!(
            url.scheme() == "https"
                && url.host_str().is_some()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none()
                && (suffix.is_empty() || suffix.starts_with('?')),
            "Sophon 下载地址格式异常"
        );
        // The shared Http layer enforces the official domain allowlist.
        Ok(Self {
            prefix: prefix.into(),
            suffix: suffix.into(),
        })
    }

    fn url(&self, name: &str) -> String {
        format!("{}/{name}{}", self.prefix, self.suffix)
    }
}

pub async fn manifest(http: &Http, branch: Branch, release: &Release) -> Result<Manifest> {
    category(http, branch, release, "game").await
}

fn category_marker(branch: Branch, language: &str) -> Result<&'static str> {
    Ok(match language {
        "game" => branch.exe(),
        "zh-cn" => "Audio_Chinese_pkg_version",
        "ja-jp" => "Audio_Japanese_pkg_version",
        "ko-kr" => "Audio_Korean_pkg_version",
        "en-us" => "Audio_English(US)_pkg_version",
        _ => anyhow::bail!("未知资源类型 {language}"),
    })
}

/// Only the compressed payload is persisted. All expectations, including the
/// category and installation layout, come from the current official build.
#[derive(Clone)]
struct ManifestSpec {
    branch: Branch,
    marker: &'static str,
    checksum: String,
    packed: u64,
    size: u64,
    count: u64,
}

impl ManifestSpec {
    fn key(&self) -> Key {
        Key::manifest(&self.checksum, self.packed)
    }

    fn decode(&self, raw: &[u8]) -> Result<Vec<Asset>> {
        ensure!(raw.len() as u64 == self.packed, "官方清单下载不完整");
        let bytes = archive::unpack(raw, self.size, &self.checksum)?;
        archive::decode(&bytes, self.count, self.marker, self.branch)
    }

    fn cached(&self, cache: &Cache) -> Option<Vec<Asset>> {
        let key = self.key();
        let raw = cache.read(&key)?;
        match self.decode(&raw) {
            Ok(files) => Some(files),
            Err(_) => {
                cache.invalidate(&key);
                None
            }
        }
    }

    async fn load(
        self,
        http: &Http,
        download: impl Future<Output = Result<Vec<u8>>>,
    ) -> Result<Vec<Asset>> {
        if http.cache().enabled() {
            let spec = self.clone();
            let client = http.clone();
            if let Some(files) =
                tokio::task::spawn_blocking(move || spec.cached(client.cache())).await?
            {
                return Ok(files);
            }
        }
        let raw = download.await?;
        let client = http.clone();
        tokio::task::spawn_blocking(move || {
            let files = self.decode(&raw)?;
            client.cache().store(&self.key(), &raw);
            Ok(files)
        })
        .await?
    }
}

pub async fn category(
    http: &Http,
    branch: Branch,
    release: &Release,
    language: &str,
) -> Result<Manifest> {
    ensure!(branch == release.branch, "游戏分支与清单请求不一致");
    let marker = category_marker(branch, language)?;
    let build = release
        .catalogue
        .get_or_try_init(|| http.data(release.build.as_str()))
        .await?;
    ensure!(
        build["tag"] == release.version,
        "官方构建版本已变化，请重新检测"
    );
    let entry = unique(&build["manifests"], language, |m| {
        m["matching_field"] == language
    })?;
    let source = Source::parse(&entry["manifest_download"])?;
    let chunks = Source::parse(&entry["chunk_download"])?;
    let meta = &entry["manifest"];
    let id = field(meta, "id")?;
    ensure!(
        id.len() <= 255
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "非法清单标识"
    );
    let packed = number(meta, "compressed_size")?;
    let size = number(meta, "uncompressed_size")?;
    ensure!(
        (1..=32 << 20).contains(&packed) && (1..=64 << 20).contains(&size),
        "官方清单大小超限"
    );
    let checksum = field(meta, "checksum")?.to_ascii_lowercase();
    ensure!(archive::valid_hash(&checksum), "官方清单校验值格式错误");
    let count = number(&entry["stats"], "file_count")?;
    let spec = ManifestSpec {
        branch,
        marker,
        checksum,
        packed,
        size,
        count,
    };
    let files = spec
        .load(http, http.bytes(&source.url(id), packed))
        .await
        .with_context(|| format!("{} 的 {language} 清单校验失败", branch.id()))?;
    Ok(Manifest { files, chunks })
}
