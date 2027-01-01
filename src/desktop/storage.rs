//! Keep the profile and task lock fixed when the resource cache moves.
use crate::{
    cache::{Cache, Info},
    paths,
};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

const SETTING: &str = "cache-path.txt";
const FOLDER: &str = "cache-v1";

#[derive(serde::Serialize)]
pub(super) struct Status {
    #[serde(flatten)]
    info: Info,
    custom: bool,
}

fn location(profile: &Path) -> Result<(Cache, bool)> {
    let setting = paths::safe(profile, SETTING)?;
    if !setting.try_exists()? {
        return Ok((Cache::new(profile.join(FOLDER)), false));
    }
    let path = PathBuf::from(fs::read_to_string(setting).context("无法读取缓存位置")?);
    ensure!(
        path.is_absolute() && path.ends_with(FOLDER),
        "缓存位置无效，请重新选择"
    );
    Ok((Cache::new(path), true))
}

pub(super) fn load(profile: &Path) -> Cache {
    // If the preference cannot be read, don't silently write to another disk.
    location(profile)
        .map(|(cache, _)| cache)
        .unwrap_or_default()
}

pub(super) fn status(profile: &Path, clear: bool) -> Result<Status> {
    let (cache, custom) = location(profile)?;
    let info = if clear { cache.clear()? } else { cache.info()? };
    Ok(Status { info, custom })
}

fn destination(folder: PathBuf) -> Result<PathBuf> {
    ensure!(
        folder.is_absolute() && paths::regular(&folder)?.is_some_and(|m| m.is_dir()),
        "请选择已有的本地文件夹"
    );
    let folder = folder.canonicalize()?;
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        ensure!(
            matches!(folder.components().next(), Some(Component::Prefix(p))
            if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))),
            "请选择本地磁盘上的文件夹"
        );
    }
    for dir in folder.ancestors() {
        ensure!(
            !dir.ends_with(paths::WORK)
                && !dir.join("YuanShen.exe").is_file()
                && !dir.join("GenshinImpact.exe").is_file(),
            "请将转服缓存放在游戏目录之外"
        );
    }
    Ok(if folder.ends_with(FOLDER) {
        folder
    } else {
        folder.join(FOLDER)
    })
}

pub(super) fn change(profile: &Path, folder: Option<PathBuf>) -> Result<()> {
    let setting = paths::safe(profile, SETTING)?;
    let default = profile.join(FOLDER);
    let target = folder
        .map(destination)
        .transpose()?
        .unwrap_or_else(|| default.clone());
    Cache::new(target.clone()).check_writable()?;
    if target == default || target == default.canonicalize().unwrap_or(default) {
        if setting.try_exists()? {
            fs::remove_file(setting).context("无法恢复默认缓存位置")?;
        }
        return Ok(());
    }
    // Publish a complete path so another instance never reads a partial value.
    let text = target.to_str().context("缓存位置包含无效字符")?;
    let temp = profile.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut file = fs::File::create_new(&temp)?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|_| file.sync_all());
    drop(file);
    if let Err(error) = written.and_then(|_| fs::rename(&temp, setting)) {
        let _ = fs::remove_file(temp);
        return Err(error).context("无法保存缓存位置");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::Key;

    #[test]
    fn changes_persist_and_clear_is_scoped_to_the_selected_cache() -> Result<()> {
        let root = tempfile::tempdir()?;
        let profile = root.path();
        let other = profile.join("另一块盘");
        fs::create_dir(&other)?;
        let key = Key::chunk(&"a".repeat(32), 3);
        load(profile).store_required(&key, b"one")?;
        change(profile, Some(other.clone()))?;
        assert!(status(profile, false)?.custom);
        assert!(load(profile).read(&key).is_none());
        load(profile).store_required(&key, b"two")?;
        change(profile, Some(other.join(FOLDER)))?;
        assert_eq!(load(profile).read(&key).unwrap(), b"two");
        change(profile, None)?;
        assert!(!status(profile, false)?.custom);
        assert_eq!(load(profile).read(&key).unwrap(), b"one");
        change(profile, Some(other))?;
        assert_eq!(status(profile, true)?.info.files, 0);
        change(profile, None)?;
        assert_eq!(load(profile).read(&key).unwrap(), b"one");
        Ok(())
    }

    #[test]
    fn failed_change_preserves_preference_and_game_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let profile = root.path();
        let good = profile.join("good");
        let bad = profile.join("bad");
        fs::create_dir(&good)?;
        fs::create_dir(&bad)?;
        change(profile, Some(good))?;
        let original = status(profile, false)?.info.path;
        fs::write(bad.join(FOLDER), b"unrelated")?;
        assert!(change(profile, Some(bad.clone())).is_err());
        assert_eq!(fs::read(bad.join(FOLDER))?, b"unrelated");
        fs::write(bad.join("YuanShen.exe"), b"game")?;
        let data = bad.join("YuanShen_Data");
        fs::create_dir(&data)?;
        assert!(change(profile, Some(data.clone())).is_err());
        assert!(!data.join(FOLDER).exists());
        assert_eq!(status(profile, false)?.info.path, original);
        Ok(())
    }
}
