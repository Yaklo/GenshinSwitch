//! Check the rights needed for a same-volume rename transaction. Only open
//! existing objects. Never probe by creating, moving or deleting a test file.
use super::Edit;
use crate::{paths, progress::Progress};
use anyhow::{Context, Result, ensure};
use std::{collections::HashSet, fs::File, os::windows::fs::OpenOptionsExt, path::Path};
use windows::Win32::Storage::FileSystem::{
    DELETE, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT,
};

fn check_handle(path: &Path, rights: u32, action: &str) -> Result<()> {
    // No CREATE, TRUNCATE or DELETE_ON_CLOSE flags. DELETE is the access
    // right required by a rename. The handle is closed immediately.
    File::options()
        .access_mode(rights)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .map(drop)
        .map_err(|err| {
            let advice = match err.raw_os_error() {
                Some(5) => "请从非受限目录运行便携版，并确认当前用户有权修改游戏目录后重新检测。",
                Some(32 | 33) => "文件被占用，请关闭游戏、官方启动器及占用程序后重新检测。",
                _ => "请检查路径和访问权限后重新检测。",
            };
            let name = path.to_string_lossy();
            let name = name.strip_prefix(r"\\?\").unwrap_or(&name);
            anyhow::anyhow!("无法{action}（{name}）。{err}\n{advice}")
        })
}

fn workspace(root: &Path) -> Result<()> {
    let work = root.join(paths::WORK);
    if let Some(meta) = paths::regular(&work)? {
        ensure!(
            meta.is_dir(),
            "切换工作区被非目录文件占用 {}",
            work.display()
        );
        check_handle(
            &work,
            FILE_ADD_FILE.0 | FILE_ADD_SUBDIRECTORY.0,
            "写入切换工作区",
        )?;
        let lock = paths::safe(&work, "write.lock")?;
        if let Some(meta) = paths::regular(&lock)? {
            ensure!(meta.is_file(), "切换锁不是普通文件 {}", lock.display());
            File::options()
                .read(true)
                .write(true)
                .open(&lock)
                .with_context(|| format!("无法访问切换锁 {}", lock.display()))?;
        }
    } else {
        check_handle(root, FILE_ADD_SUBDIRECTORY.0, "在游戏目录创建切换工作区")?;
    }
    Ok(())
}

/// Only paths in the plan are probed. For a missing destination directory,
/// Windows can check creation rights on its nearest existing ancestor.
pub fn check_access(
    root: &Path,
    edits: &[Edit],
    replace_config: bool,
    progress: &Progress,
) -> Result<()> {
    progress.check()?;
    workspace(root)?;
    if replace_config {
        check_handle(root, FILE_ADD_FILE.0, "写入游戏目录")?;
        check_handle(&paths::safe(root, "config.ini")?, DELETE.0, "替换游戏配置")?;
    }
    let mut checked = HashSet::new();
    for edit in edits {
        progress.check()?;
        let source = match edit {
            Edit::Move { from, .. } => Some(from),
            Edit::Put {
                path,
                replace: true,
                ..
            }
            | Edit::Retire { path }
            | Edit::Quarantine { path } => Some(path),
            Edit::Put { replace: false, .. } => None,
        };
        if let Some(rel) = source {
            check_handle(&paths::safe(root, rel)?, DELETE.0, "移动原文件")?;
        }
        if matches!(edit, Edit::Put { .. } | Edit::Move { .. }) {
            let rel = paths::relative(edit.path())?;
            let Some((dir, _)) = rel.rsplit_once('/') else {
                if !replace_config && checked.insert(String::new()) {
                    check_handle(root, FILE_ADD_FILE.0, "写入游戏目录")?;
                }
                continue;
            };
            if !checked.insert(dir.to_owned()) {
                continue;
            }
            let dest = paths::safe(root, dir)?;
            let mut parent = dest.as_path();
            while paths::regular(parent)?.is_none() {
                parent = parent.parent().context("无效的目标目录")?;
                ensure!(parent.starts_with(root), "目标路径超出游戏目录");
            }
            ensure!(parent.is_dir(), "目标目录已被文件占用 {}", parent.display());
            if parent == dest {
                check_handle(parent, FILE_ADD_FILE.0, "写入目标目录")?;
            } else {
                check_handle(parent, FILE_ADD_SUBDIRECTORY.0, "创建目标子目录")?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transaction::Hash;
    use std::{fs, os::windows::fs::OpenOptionsExt};

    #[test]
    fn no_probe_file_or_target_folder_is_created() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(root.join("config.ini"), "original")?;
        let edit = Edit::Put {
            path: "New/Data/file".into(),
            replace: false,
            hash: Hash::of(b"x"),
        };
        check_access(root, &[edit], true, &Progress::default())?;
        assert_eq!(fs::read_dir(root)?.count(), 1);
        assert_eq!(fs::read(root.join("config.ini"))?, b"original");
        Ok(())
    }

    #[test]
    fn shared_file_without_delete_sharing_prevents_rename() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::write(root.join("config.ini"), "config")?;
        let file = root.join("busy.dll");
        fs::write(&file, "old")?;
        let held = File::options().read(true).share_mode(1).open(&file)?;
        let edits = [Edit::Retire {
            path: "busy.dll".into(),
        }];
        let err = check_access(root, &edits, true, &Progress::default()).unwrap_err();
        assert!(err.to_string().contains("busy.dll"));
        assert!(!root.join(paths::WORK).exists());
        drop(held);
        check_access(root, &edits, true, &Progress::default())?;
        assert_eq!(fs::read(file)?, b"old");
        Ok(())
    }
}
