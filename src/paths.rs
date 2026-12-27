use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

pub const WORK: &str = ".genshin-switch";

/// Only accept ordinary Windows file names, even when tests run on other platforms.
pub fn relative(raw: &str) -> Result<String> {
    let path = raw.replace('\\', "/");
    for part in path.split('/') {
        let stem = part
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_uppercase();
        let device = matches!(
            stem.as_str(),
            "CON" | "AUX" | "NUL" | "PRN" | "CONIN$" | "CONOUT$"
        ) || ["LPT", "COM"].iter().any(|prefix| {
            stem.strip_prefix(prefix)
                .is_some_and(|tail| tail.chars().count() == 1 && "0123456789¹²³".contains(tail))
        });
        ensure!(
            !part.is_empty()
                && part.len() <= 255
                && !device
                && !part.ends_with(['.', ' '])
                && !part
                    .chars()
                    .any(|c| c.is_control() || "<>:\"|?*".contains(c))
                && !part.eq_ignore_ascii_case(WORK)
                && !part.eq_ignore_ascii_case(".gs-switch"),
            "拒绝不安全的相对路径 {raw}"
        );
    }
    Ok(path)
}

pub fn regular(path: &Path) -> Result<Option<fs::Metadata>> {
    let meta = match path.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("无法访问 {}", path.display())),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "拒绝重解析点 {}",
            path.display()
        );
    }
    ensure!(
        meta.is_dir() || meta.is_file(),
        "拒绝链接或特殊文件 {}",
        path.display()
    );
    Ok(Some(meta))
}

/// Validate existing components before a write. The root is a trusted directory.
pub fn safe(root: &Path, rel: &str) -> Result<PathBuf> {
    let rel = relative(rel)?;
    let mut path = root.to_owned();
    for part in rel.split('/') {
        path.push(part);
        regular(&path)?;
    }
    Ok(path)
}

pub fn root(raw: &Path) -> Result<PathBuf> {
    ensure!(
        raw.is_absolute() && regular(raw)?.is_some_and(|m| m.is_dir()),
        "请指定有效的游戏安装目录"
    );
    let path = raw.canonicalize()?;
    ensure!(path.parent().is_some(), "不能选择磁盘根目录");
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        ensure!(
            matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::VerbatimDisk(_)|Prefix::Disk(_))),
            "请使用本地磁盘上的游戏目录"
        );
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_path_attacks() {
        for name in [
            "",
            "a/../b",
            r"\Windows",
            r"C:\temp\a",
            "//server/a",
            "nUl.txt",
            "aux .sys",
            "COM3",
            "Lpt¹.ini",
            "a::$DATA",
            "a/./b",
            ".GENSHIN-SWITCH/work",
            "file.",
        ] {
            assert!(relative(name).is_err(), "{name}");
        }
        assert_eq!(
            relative(r"YuanShen_Data\普通文件.bin").unwrap(),
            "YuanShen_Data/普通文件.bin"
        );
    }
}
