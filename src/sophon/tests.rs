use super::*;
use archive::{Entry, Part};
use md5::{Digest, Md5};
use prost::Message;
use ruzstd::encoding::{CompressionLevel, compress_to_vec};
use serde_json::json;
use xxhash_rust::xxh64::xxh64;

use crate::progress::Progress;

impl Asset {
    pub fn fixture(path: &str, bytes: &[u8]) -> Self {
        // Simulate only the network response. Fixtures go through the same
        // decompression, cache and checksum paths as real downloads.
        let (parts, fixture) = if bytes.is_empty() {
            (vec![], None)
        } else {
            let (part, wire) = part(bytes);
            (vec![part], Some(wire))
        };
        Self {
            path: path.into(),
            size: bytes.len() as u64,
            md5: digest(bytes),
            parts,
            fixture,
        }
    }
}

impl Manifest {
    pub fn fixture(files: Vec<Asset>) -> Self {
        Self {
            files,
            chunks: Source {
                prefix: String::new(),
                suffix: String::new(),
            },
        }
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Md5::digest(bytes))
}

fn part(data: &[u8]) -> (Part, Vec<u8>) {
    let bytes = compress_to_vec(data, CompressionLevel::Uncompressed);
    let part = Part {
        offset: 0,
        size: data.len() as u64,
        packed: bytes.len() as u64,
        name: format!("{:016x}_{}", xxh64(&bytes, 0), digest(data)),
        md5: digest(data),
    };
    (part, bytes)
}

fn entry(path: &str) -> Entry {
    let (first, _) = part(b"item");
    let (mut last, _) = part(b"2");
    last.offset = first.size;
    Entry {
        path: path.into(),
        kind: 0,
        md5: digest(b"item2").to_ascii_uppercase(),
        parts: vec![first, last],
        size: 5,
    }
}

fn decode(entries: &[Entry], branch: Branch) -> Result<Vec<Asset>> {
    decode_for(entries, branch, "game")
}

fn decode_for(entries: &[Entry], branch: Branch, category: &str) -> Result<Vec<Asset>> {
    archive::decode(
        &encode(entries)?,
        entries.len() as u64,
        category_marker(branch, category)?,
        branch,
    )
}

fn encode(entries: &[Entry]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for file in entries {
        bytes.push(0x0a);
        file.encode_length_delimited(&mut bytes)?;
    }
    Ok(bytes)
}

#[tokio::test]
async fn cached_manifest_is_bound_to_current_metadata_and_bad_data_is_refetched() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let http = Http::new()?.with_cache(Cache::new(temp.path().join("cache")));
    let plain = encode(&[entry("YuanShen.exe"), entry("YuanShen_Data/data")])?;
    let raw = compress_to_vec(plain.as_slice(), CompressionLevel::Uncompressed);
    let spec = ManifestSpec {
        branch: Branch::Cn,
        marker: Branch::Cn.exe(),
        checksum: digest(&plain),
        packed: raw.len() as u64,
        size: plain.len() as u64,
        count: 2,
    };
    let cache = http.cache();
    let bad = vec![0; raw.len()];
    assert!(
        spec.clone()
            .load(&http, async { Ok(bad.clone()) })
            .await
            .is_err()
    );
    assert!(cache.read(&spec.key()).is_none());
    cache.store(&spec.key(), &bad);
    assert_eq!(
        spec.clone()
            .load(&http, async { Ok(raw.clone()) })
            .await?
            .len(),
        2
    );
    assert_eq!(cache.read(&spec.key()), Some(raw));
    let offline = async { anyhow::bail!("不应重新下载有效的清单") };
    assert_eq!(spec.clone().load(&http, offline).await?.len(), 2);
    let changed = ManifestSpec { count: 3, ..spec };
    assert!(changed.cached(cache).is_none());
    assert!(cache.read(&changed.key()).is_none());
    Ok(())
}

#[test]
fn only_validated_plain_chunks_are_persisted() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let cache = Cache::new(temp.path().join("cache"));
    let (part, wire) = part(b"data");
    let key = Key::chunk(&part.md5, part.size);
    let mut corrupt = wire.clone();
    corrupt[0] ^= 1;
    assert!(part.accept(&cache, &corrupt, true).is_err());
    assert!(cache.read(&key).is_none());
    part.accept(&cache, &wire, false)?;
    assert_eq!(cache.read(&key).as_deref(), Some(b"data".as_slice()));
    Ok(())
}

#[tokio::test]
async fn predownload_persists_only_chunks_and_checks_whole_file_on_hits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let folder = dir.path().join("cache");
    let manifest = Manifest::fixture(vec![]);
    let progress = Progress::default();
    let mut asset = Asset::fixture("target.bin", b"official");
    let http = Http::new()?.with_cache(Cache::new(folder.clone()));
    predownload(&http, &manifest, &asset, &progress).await?;
    let keys: Vec<_> = asset.cache_keys().collect();
    assert_eq!(keys.len(), 1);
    assert_eq!(http.cache().read(&keys[0]).unwrap(), b"official");
    assert_eq!(http.cache().info()?.files, 1);
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
    assert!(!folder.join(&asset.path).exists());

    // Disable the synthetic download. The reopened cache is the only source.
    asset.fixture = None;
    let reopened = Http::new()?.with_cache(Cache::new(folder));
    predownload(&reopened, &manifest, &asset, &progress).await?;
    asset.md5 = digest(b"different");
    assert!(
        predownload(&reopened, &manifest, &asset, &progress)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn cache_write_errors_only_block_predownload() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let blocked = dir.path().join("file");
    std::fs::write(&blocked, b"unrelated")?;
    let manifest = Manifest::fixture(vec![]);
    let asset = Asset::fixture("asset", b"abc");
    let p = Progress::default();
    let http = Http::new()?;
    assert!(predownload(&http, &manifest, &asset, &p).await.is_err());
    let http = http.with_cache(Cache::new(blocked.clone()));
    assert!(predownload(&http, &manifest, &asset, &p).await.is_err());
    let output = dir.path().join("staged");
    assemble(&http, &manifest, &asset, &output, &p).await?;
    assert_eq!(std::fs::read(output)?, b"abc");
    assert_eq!(std::fs::read(blocked)?, b"unrelated");
    Ok(())
}

#[tokio::test]
async fn original_chunks_can_be_reassembled_offline_and_credit_wire_progress() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    let temp = tempfile::tempdir()?;
    let folder = temp.path().join("cache");
    let cache = Cache::new(folder.clone());
    let source = temp.path().join("parked");
    let asset = Asset::try_from(entry("test"))?;
    let done = Arc::new(AtomicU64::new(0));
    let reported = done.clone();
    let progress = Progress::new(move |event| {
        let event = serde_json::to_value(event).unwrap();
        reported.store(event["done"].as_u64().unwrap(), Ordering::Relaxed);
    });
    let key = Key::chunk(&asset.parts[0].md5, asset.parts[0].size);
    cache.store(&key, b"bad!");
    assert_eq!(asset.cached_bytes(&cache, &progress)?, 0);
    assert!(cache.read(&key).is_none());

    std::fs::write(&source, b"itemX")?;
    assert!(asset.verify_original(&cache, &source, &progress).is_err());
    assert_eq!(
        asset.cached_bytes(&cache, &progress)?,
        asset.parts[0].packed
    );
    std::fs::write(&source, b"item2")?;
    asset.verify_original(&cache, &source, &progress)?;
    let http = Http::new()?.with_cache(Cache::new(folder));
    assert_eq!(
        asset.cached_bytes(http.cache(), &progress)?,
        asset.download_size()
    );
    let output = temp.path().join("staged");
    progress.begin("预下载", "test", asset.download_size(), "bytes");
    predownload(&http, &Manifest::fixture(vec![]), &asset, &progress).await?;
    assert_eq!(done.load(Ordering::Relaxed), asset.download_size());
    assert!(!output.exists());
    progress.begin("准备资源", "test", asset.download_size(), "bytes");
    // No URL is configured on the fixture, so any network request fails.
    assemble(
        &http,
        &Manifest::fixture(vec![]),
        &asset,
        &output,
        &progress,
    )
    .await?;
    assert_eq!(std::fs::read(output)?, b"item2");
    assert_eq!(done.load(Ordering::Relaxed), asset.download_size());
    progress.cancel()?;
    assert!(asset.cached_bytes(http.cache(), &progress).is_err());
    Ok(())
}

#[test]
fn voice_category_needs_the_matching_marker_and_data_folder() {
    let files = [
        entry("Audio_English(US)_pkg_version"),
        entry("GenshinImpact_Data/StreamingAssets/AudioAssets/English(US)/1001.pck"),
    ];
    assert!(decode_for(&files, Branch::Os, "en-us").is_ok());
    assert!(decode_for(&files, Branch::Cn, "en-us").is_err());
    assert!(decode_for(&files, Branch::Os, "zh-cn").is_err());
    let mixed = [
        files[0].clone(),
        entry("GenshinImpact_Data/Plugins/other.dll"),
    ];
    assert!(decode_for(&mixed, Branch::Os, "en-us").is_err());
}

#[test]
fn release_is_bound_to_game_id_main_and_version() {
    let data = json!({"game_branches":[
        {"game":{"id":"other"}},
        {"game":{"id":Branch::Os.game()},
         "main":{"branch":"main", "tag":"1.2.0", "package_id":"x+y", "password":"abc/b"},
         "pre_download":{"tag":"1.3.0"}}
    ]});
    let r = parse_release(&data, Branch::Os).unwrap();
    assert_eq!(r.version, "1.2.0");
    assert_eq!(r.preload.as_deref(), Some("1.3.0"));
    assert!(r.build.as_str().starts_with(Branch::Os.sophon()));
    assert!(
        r.build
            .as_str()
            .contains("package_id=x%2By&password=abc%2Fb&tag=1.2.0")
    );
    assert!(parse_release(&data, Branch::Cn).is_err());
    for stale in ["1.2.0", "1.1.9", "", "internal"] {
        let mut changed = data.clone();
        changed["game_branches"][1]["pre_download"]["tag"] = json!(stale);
        assert!(
            parse_release(&changed, Branch::Os)
                .unwrap()
                .preload
                .is_none()
        );
    }
    let duplicate = &data["game_branches"][1];
    let bad = json!({"game_branches":[duplicate, duplicate]});
    assert!(parse_release(&bad, Branch::Os).is_err());
}

#[test]
fn public_downloads_only() {
    let mut source = json!({
        "url_prefix":"https://autopatchcn.yuanshen.com/files/",
        "url_suffix":"?key=value", "compression":"1", "encryption":0
    });
    assert_eq!(
        Source::parse(&source).unwrap().url("asset"),
        "https://autopatchcn.yuanshen.com/files/asset?key=value"
    );
    source["password"] = json!("encrypted");
    assert!(Source::parse(&source).is_err());
    source["password"] = json!("");
    source["url_prefix"] = json!("http://autopatchcn.yuanshen.com/files/");
    assert!(Source::parse(&source).is_err());
}

#[test]
fn checks_file_identity_offsets_paths_and_collisions() {
    let exe = entry("YuanShen.exe");
    let data = entry("YuanShen_Data/a");
    let good = [exe.clone(), data.clone()];
    let parsed = decode(&good, Branch::Cn).unwrap();
    assert_eq!(parsed[1].md5, digest(b"item2"));
    assert_eq!(
        parsed[1].download_size(),
        data.parts.iter().map(|p| p.packed).sum::<u64>()
    );
    assert!(decode(&good, Branch::Os).is_err());
    assert!(decode(std::slice::from_ref(&data), Branch::Cn).is_err());
    for path in [
        "YuanShen_Data/A",
        "../x",
        "config.ini",
        "GenshinImpact.exe",
        "D:/escape",
    ] {
        assert!(decode(&[exe.clone(), data.clone(), entry(path)], Branch::Cn).is_err());
    }
    for offset in [0, 1, 5, u64::MAX] {
        let mut bad = good.clone();
        bad[0].parts[1].offset = offset;
        assert!(decode(&bad, Branch::Cn).is_err());
    }
    let mut bad = good.clone();
    bad[1].parts[0].name.push_str("/..");
    assert!(decode(&bad, Branch::Cn).is_err());
}

#[test]
fn rejects_damage_before_and_after_decompression() {
    let (mut spec, mut data) = part(b"important");
    assert_eq!(download::verify(&spec, &data).unwrap(), b"important");
    spec.md5 = digest(b"garbage");
    assert!(download::verify(&spec, &data).is_err());
    spec.md5 = digest(b"important");
    spec.size -= 1;
    assert!(download::verify(&spec, &data).is_err());
    spec.size += 1;
    data[4] ^= 1;
    assert!(download::verify(&spec, &data).is_err());
    assert!(archive::unpack(&[0x28, 0xb5, 0x2f, 0xfd, 0, 0xff], 1, "").is_err());
}

#[tokio::test]
async fn assembled_file_is_exclusive_and_failed_output_is_removed() -> Result<()> {
    let http = Http::new()?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("new");
    let progress = Progress::default();
    let manifest = Manifest::fixture(vec![]);
    let mut asset = Asset::fixture("demo", b"ok");
    asset.md5 = digest(b"bad");
    assert!(
        assemble(&http, &manifest, &asset, &path, &progress)
            .await
            .is_err()
    );
    assert!(!path.exists());
    asset.md5 = digest(b"ok");
    assemble(&http, &manifest, &asset, &path, &progress).await?;
    assert!(
        assemble(&http, &manifest, &asset, &path, &progress)
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(path)?, b"ok");
    Ok(())
}

#[tokio::test]
#[ignore = "requests official manifests, predownloads a small file, then assembles it offline in a temporary directory"]
async fn live_sophon() -> Result<()> {
    let http = Http::new()?;
    for branch in [Branch::Cn, Branch::Bili, Branch::Os] {
        let current = release(&http, branch).await?;
        let game = manifest(&http, branch, &current).await?;
        let smallest = game
            .files
            .iter()
            .filter(|f| f.size > 0)
            .min_by_key(|f| f.size)
            .unwrap();
        ensure!(smallest.size < 1 << 20, "未找到适合测试的小文件");
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sample");
        let folder = dir.path().join("cache");
        let p = Progress::default();
        let download = Http::new()?.with_cache(Cache::new(folder.clone()));
        predownload(&download, &game, smallest, &p).await?;
        assert!(!path.exists());
        drop(download);
        let reopened = Http::new()?.with_cache(Cache::new(folder));
        assert_eq!(
            smallest.cached_bytes(reopened.cache(), &p)?,
            smallest.download_size()
        );
        // No CDN prefix is provided to the new HTTP instance for assembly.
        assemble(&reopened, &Manifest::fixture(vec![]), smallest, &path, &p).await?;
        assert_eq!(digest(&std::fs::read(path)?), smallest.md5);
        eprintln!(
            "{branch:?} {} game={} sample={} ({})",
            current.version,
            game.files.len(),
            smallest.path,
            smallest.size
        );
        for language in ["zh-cn", "ja-jp", "ko-kr", "en-us"] {
            let audio = category(&http, branch, &current, language).await?;
            eprintln!(
                "{branch:?} {language}={} sample={}",
                audio.files.len(),
                audio.files[0].path
            );
        }
    }
    Ok(())
}
