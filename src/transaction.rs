//! Write-ahead file transaction. The on-disk plan is immutable. Each rename
//! leaves enough evidence to undo a partially applied step, including a crash
//! between parking the original file and promoting its replacement.
use crate::{paths, progress::Progress};
use anyhow::{Context, Result, bail, ensure};
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[cfg(windows)]
mod access;
#[cfg(windows)]
pub use access::check_access;

#[cfg(not(windows))]
pub fn check_access(_: &Path, _: &[Edit], _: bool, _: &Progress) -> Result<()> {
    bail!("仅支持 Windows 目录权限检查")
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Hash {
    pub size: u64,
    pub md5: String,
}
impl Hash {
    pub fn of(bytes: &[u8]) -> Self {
        Self {
            size: bytes.len() as u64,
            md5: format!("{:x}", Md5::digest(bytes)),
        }
    }
    pub fn verify(&self, file: &Path, progress: Option<&Progress>) -> Result<()> {
        let mut input = File::open(file).with_context(|| format!("无法读取 {}", file.display()))?;
        ensure!(
            input.metadata()?.len() == self.size,
            "文件大小不符 {}",
            file.display()
        );
        let mut digest = Md5::new();
        let mut buf = vec![0; 1024 * 1024];
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            digest.update(&buf[..n]);
            if let Some(p) = progress {
                p.check()?;
                p.advance(n as u64);
            }
        }
        ensure!(
            format!("{:x}", digest.finalize()) == self.md5,
            "文件与清单不符 {}",
            file.display()
        );
        Ok(())
    }
}

/// A rename on the same volume preserves these fields. Compare only with
/// the original local file, regardless of its official size or contents.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct FileIdentity {
    volume: u64,
    file_id: u64,
    size: u64,
    #[cfg(windows)]
    modified: u64,
    #[cfg(unix)]
    modified: (i64, i64),
}

impl FileIdentity {
    #[cfg(windows)]
    fn capture(path: &Path) -> Result<Self> {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, GetFileInformationByHandle,
            },
        };
        let file = File::options()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)
            .with_context(|| format!("无法读取迁移文件属性 {}", path.display()))?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: file owns the handle for the duration of the call and
        // info is writable storage for exactly one BY_HANDLE_FILE_INFORMATION.
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }?;
        ensure!(
            info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0)
                == 0,
            "迁移对象不是普通文件 {}",
            path.display()
        );
        let combine = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
        let time = info.ftLastWriteTime;
        Ok(Self {
            volume: u64::from(info.dwVolumeSerialNumber),
            file_id: combine(info.nFileIndexHigh, info.nFileIndexLow),
            size: combine(info.nFileSizeHigh, info.nFileSizeLow),
            modified: combine(time.dwHighDateTime, time.dwLowDateTime),
        })
    }

    #[cfg(unix)]
    fn capture(path: &Path) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "迁移对象不是普通文件 {}", path.display());
        Ok(Self {
            volume: meta.dev(),
            file_id: meta.ino(),
            size: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
        })
    }
}

/// Keep pre-migration journals readable without inventing an identity
/// from whichever file happens to be present at recovery time.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(untagged, deny_unknown_fields)]
pub enum MoveCheck {
    Local { identity: FileIdentity },
    Legacy { hash: Hash },
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum Edit {
    Put {
        path: String,
        replace: bool,
        hash: Hash,
    },
    Retire {
        path: String,
    },
    Quarantine {
        path: String,
    },
    Move {
        from: String,
        to: String,
        #[serde(flatten)]
        check: MoveCheck,
    },
}

impl Edit {
    pub fn relocate(from: String, to: String, source: &Path) -> Result<Self> {
        Ok(Self::Move {
            from,
            to,
            check: MoveCheck::Local {
                identity: FileIdentity::capture(source)?,
            },
        })
    }

    pub fn check_move(&self, path: &Path) -> Result<()> {
        let Self::Move { check, .. } = self else {
            bail!("此操作不属于路径迁移");
        };
        match check {
            MoveCheck::Local { identity } => {
                ensure!(
                    FileIdentity::capture(path)? == *identity,
                    "迁移文件已变化 {}",
                    path.display()
                );
                Ok(())
            }
            MoveCheck::Legacy { hash } => hash.verify(path, None),
        }
    }

    pub fn path(&self) -> &str {
        match self {
            Self::Put { path, .. } | Self::Retire { path } | Self::Quarantine { path } => path,
            Self::Move { to, .. } => to,
        }
    }
}

fn validate(edits: &[Edit]) -> Result<()> {
    let mut names = HashSet::new();
    for edit in edits {
        let mut add = |p: &str| -> Result<()> {
            ensure!(
                names.insert(paths::relative(p)?.to_lowercase()),
                "重复的事务路径 {p}"
            );
            Ok(())
        };
        add(edit.path())?;
        if let Edit::Move { from, .. } = edit {
            add(from)?;
        }
    }
    Ok(())
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut out = File::create_new(path)?;
    out.write_all(bytes)?;
    out.sync_all()?;
    Ok(())
}

fn rename(from: &Path, to: &Path) -> Result<()> {
    rename_checked(from, to, || Ok(()))
}

fn rename_checked(from: &Path, to: &Path, check: impl Fn() -> Result<()>) -> Result<()> {
    ensure!(
        paths::regular(from)?.is_some() && paths::regular(to)?.is_none(),
        "文件状态已改变，未覆盖 {}",
        to.display()
    );
    fs::create_dir_all(to.parent().context("目标路径无效")?)?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW},
            core::PCWSTR,
        };
        let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
        let (from16, to16) = (wide(from), wide(to));
        // The buffers outlive this call. Without REPLACE_EXISTING the OS also
        // rejects a racing creator between our checks and the rename.
        // Indexers may briefly hold a newly created directory without FILE_SHARE_DELETE.
        // Bound retries to a second and never replace a competing destination.
        use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
        let mut delays = [30, 70, 150, 250, 500].into_iter();
        loop {
            // A competing writer could have replaced the file while a
            // previous attempt waited on a sharing violation.
            check()?;
            let result = unsafe {
                MoveFileExW(
                    PCWSTR(from16.as_ptr()),
                    PCWSTR(to16.as_ptr()),
                    MOVEFILE_WRITE_THROUGH,
                )
            };
            let Err(err) = result else {
                break;
            };
            if [ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION]
                .iter()
                .any(|code| code.to_hresult() == err.code())
                && let Some(delay) = delays.next()
                && paths::regular(to)?.is_none()
                && paths::regular(from)?.is_some()
            {
                std::thread::sleep(std::time::Duration::from_millis(delay));
                continue;
            }
            return Err(err)
                .with_context(|| format!("无法移动 {} 到 {}", from.display(), to.display()));
        }
    }
    #[cfg(not(windows))]
    {
        check()?;
        fs::rename(from, to)?;
    }
    Ok(())
}

pub struct Transaction {
    root: PathBuf,
    active: PathBuf,
    pub stage: PathBuf,
    backup: PathBuf,
    id: String,
}

pub fn pending(root: &Path) -> Result<bool> {
    let base = root.join(paths::WORK);
    paths::regular(&base)?;
    Ok(paths::regular(&base.join("active"))?.is_some())
}

pub fn ready(root: &Path) -> Result<()> {
    ensure!(!pending(root)?, "检测到中断的切换，请先恢复");
    Ok(())
}

/// Also serialize recovery and writes across portable profiles and Windows users.
pub fn write_lock(root: &Path) -> Result<File> {
    let base = root.join(paths::WORK);
    paths::regular(&base)?;
    fs::create_dir_all(&base)
        .with_context(|| format!("无法创建切换工作区 {}，请检查目录写入权限", base.display()))?;
    let lock = paths::safe(&base, "write.lock")?;
    let guard = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock)
        .with_context(|| format!("无法打开游戏目录写入锁 {}", lock.display()))?;
    guard
        .try_lock()
        .context("另一个进程正在操作这份游戏，请稍后再试")?;
    Ok(guard)
}

impl Transaction {
    fn at(root: &Path, id: String) -> Self {
        let active = root.join(paths::WORK).join("active");
        Self {
            root: root.into(),
            stage: active.join("stage"),
            backup: active.join("backup"),
            active,
            id,
        }
    }

    pub fn create(root: &Path) -> Result<Self> {
        ready(root)?;
        let tx = Self::at(root, Uuid::new_v4().to_string());
        let base = root.join(paths::WORK);
        fs::create_dir_all(&base)?;
        let init = base.join(&tx.id);
        fs::create_dir(&init)?;
        write_new(&init.join("id"), tx.id.as_bytes())?;
        fs::create_dir(init.join("stage"))?;
        fs::create_dir(init.join("backup"))?;
        rename(&init, &tx.active)?;
        Ok(tx)
    }

    pub fn config(&self, original: &str, updated: &str) -> Result<()> {
        let copy = self
            .root
            .join(paths::WORK)
            .join(format!("{}.config.ini", self.id));
        write_new(&copy, original.as_bytes())?;
        write_new(&paths::safe(&self.stage, "config.ini")?, updated.as_bytes())
    }

    /// Original managed files live here only until verification completes.
    pub fn parked(&self, rel: &str) -> Result<PathBuf> {
        ensure!(
            paths::regular(&self.backup)?.is_some_and(|m| m.is_dir()),
            "备份目录缺失"
        );
        paths::safe(&self.backup, rel)
    }

    // Outside "active" so even a successful cleanup cannot delete files
    // known only by their names from the official deprecation list.
    fn quarantine(&self) -> PathBuf {
        self.root
            .join(paths::WORK)
            .join(format!("{}.quarantine", self.id))
    }

    fn storage(&self, edit: &Edit) -> Result<PathBuf> {
        if let Edit::Quarantine { path } = edit {
            let quarantine = self.quarantine();
            ensure!(
                paths::regular(&quarantine)?.is_none_or(|m| m.is_dir()),
                "隔离目录不可用"
            );
            paths::safe(&quarantine, path)
        } else {
            self.parked(edit.path())
        }
    }

    fn journal(&self, edits: &[Edit]) -> Result<()> {
        validate(edits)?;
        let temp = self.active.join("intent.tmp");
        let bytes = serde_json::to_vec(edits)?;
        ensure!(bytes.len() <= 64 * 1024 * 1024, "事务清单过大");
        write_new(&temp, &bytes)?;
        rename(&temp, &self.active.join("intent.json"))
    }

    fn step(&self, edit: &Edit) -> Result<()> {
        let path = edit.path();
        let live = paths::safe(&self.root, path)?;
        if let Edit::Move { from, .. } = edit {
            let source = paths::safe(&self.root, from)?;
            return rename_checked(&source, &live, || edit.check_move(&source));
        }
        if matches!(
            edit,
            Edit::Retire { .. } | Edit::Quarantine { .. } | Edit::Put { replace: true, .. }
        ) {
            ensure!(live.is_file(), "原文件已变化 {path}");
            rename(&live, &self.storage(edit)?)?;
        }
        if let Edit::Put { .. } = edit {
            let new = paths::safe(&self.stage, path)?;
            ensure!(new.is_file(), "暂存文件缺失 {path}");
            rename(&new, &live)?;
        }
        Ok(())
    }

    fn undo(&self, edit: &Edit) -> Result<()> {
        let name = edit.path();
        let live = paths::safe(&self.root, name)?;
        if let Edit::Move { from, .. } = edit {
            let old = paths::safe(&self.root, from)?;
            if old.try_exists()? {
                // The target could have been created by another program
                // before the move. Never displace it if our source is intact.
                ensure!(old.is_file(), "原迁移路径被占用 {from}");
                return edit
                    .check_move(&old)
                    .context("原迁移文件已变化，已保留现场");
            }
            ensure!(live.is_file(), "无法恢复迁移文件 {name}");
            return rename_checked(&live, &old, || {
                edit.check_move(&live).context("迁移文件已变化，已保留现场")
            });
        }
        let backup = self.storage(edit)?;
        let has_original = backup.try_exists()?;
        if let Edit::Put { hash, replace, .. } = edit {
            let new = paths::safe(&self.stage, name)?;
            if !*replace {
                ensure!(!has_original, "新增文件出现意外备份，已保留现场 {name}");
            }
            if !new.try_exists()? {
                ensure!(!*replace || has_original, "替换前的原文件备份缺失 {name}");
                if live.try_exists()? {
                    // Never displace a file changed by another program during recovery.
                    hash.verify(&live, None)?;
                    rename(&live, &new)?;
                } else if *replace {
                    // A third party deleted the promoted file. Record that
                    // promotion has been undone before returning its backup.
                    fs::create_dir_all(new.parent().context("暂存目录无效")?)?;
                    write_new(&new, b"")?;
                }
            }
            if !*replace {
                return Ok(());
            }
        }
        if has_original {
            ensure!(backup.is_file(), "备份类型不正确");
            rename(&backup, &live)?;
        }
        ensure!(live.is_file(), "原文件与备份均无法恢复 {name}");
        Ok(())
    }

    fn undo_all(&self, edits: &[Edit], p: &Progress) -> Result<()> {
        p.begin("恢复原客户端", "正在还原文件", edits.len() as u64, "files");
        for edit in edits.iter().rev() {
            p.detail(edit.path());
            self.undo(edit)?;
            p.advance(1);
        }
        Ok(())
    }

    /// A successful rename of active is the durable completion marker. Never
    /// restart rollback once cleanup of old files may have begun.
    fn finish(&self) -> Result<Option<String>> {
        let done = self
            .root
            .join(paths::WORK)
            .join(format!("completed-{}", self.id));
        rename(&self.active, &done)?;
        Ok(fs::remove_dir_all(&done)
            .err()
            .map(|e| format!("暂存文件清理失败 {} ({e})", done.display())))
    }

    pub fn discard(&self) -> Result<()> {
        ensure!(
            !self.active.join("intent.json").try_exists()?,
            "提交已开始，请先恢复"
        );
        self.finish()?;
        Ok(())
    }

    pub fn commit(
        &self,
        edits: &[Edit],
        p: &Progress,
        verify: impl FnOnce() -> Result<()>,
    ) -> Result<Option<String>> {
        if let Err(err) = self.journal(edits) {
            self.discard().context("事务准备中断，请先恢复")?;
            return Err(err);
        }
        p.begin(
            "提交文件改动",
            "正在应用已验证的文件",
            edits.len() as u64,
            "files",
        );
        let mut attempted = 0;
        let result = (|| -> Result<()> {
            for edit in edits {
                p.detail(edit.path());
                // A failed replacement can already have parked the original.
                attempted += 1;
                self.step(edit)?;
                p.advance(1);
            }
            verify()
        })();
        if let Err(err) = result {
            if let Err(recovery) = self
                .undo_all(&edits[..attempted], p)
                .and_then(|_| self.finish())
            {
                bail!("切换失败 {err:#}。回滚未完成 {recovery:#}。请关闭游戏后恢复");
            }
            bail!("切换未完成，已恢复原客户端。{err:#}");
        }
        let cleanup = self.finish().context("无法完成事务，请先恢复")?;
        if edits
            .iter()
            .any(|edit| matches!(edit, Edit::Quarantine { .. }))
        {
            return Ok(Some(format!(
                "仅列为弃用的文件已保留在 {}。{}",
                self.quarantine().display(),
                cleanup.unwrap_or_default()
            )));
        }
        Ok(cleanup)
    }
}

pub fn recover(root: &Path, p: &Progress) -> Result<String> {
    let root = paths::root(root)?;
    ensure!(pending(&root)?, "没有待恢复的任务");
    let _guard = write_lock(&root)?;
    let active = root.join(paths::WORK).join("active");
    let id_file = paths::safe(&active, "id")?;
    ensure!(id_file.metadata()?.len() == 36, "事务标识异常");
    let id = Uuid::parse_str(&fs::read_to_string(id_file)?)?.to_string();
    let tx = Transaction::at(&root, id);
    for dir in [&tx.stage, &tx.backup] {
        ensure!(
            paths::regular(dir)?.is_some_and(|m| m.is_dir()),
            "恢复目录缺失"
        );
    }
    let journal = paths::safe(&tx.active, "intent.json")?;
    if journal.try_exists()? {
        ensure!(
            journal.metadata()?.len() <= 64 * 1024 * 1024,
            "恢复记录过大"
        );
        let edits: Vec<Edit> = serde_json::from_slice(&fs::read(journal)?)?;
        validate(&edits)?;
        tx.undo_all(&edits, p)?;
    } else {
        ensure!(
            fs::read_dir(&tx.backup)?.next().is_none(),
            "备份存在但缺少事务清单，已保留现场"
        );
    }
    Ok(tx.finish()?.unwrap_or_else(|| "已恢复切换前的状态".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    #[test]
    fn active_task_excludes_recovery() -> Result<()> {
        let tmp = tempdir()?;
        let root = tmp.path();
        let guard = write_lock(root)?;
        let _tx = Transaction::create(root)?;
        assert!(recover(root, &Progress::default()).is_err());
        assert!(pending(root)?);
        drop(guard);
        recover(root, &Progress::default())?;
        ready(root)
    }
    #[test]
    fn recovery_at_every_rename_boundary() -> Result<()> {
        for n in 0..=5 {
            let dir = tempdir()?;
            let root = dir.path();
            fs::write(root.join("old"), b"move")?;
            fs::write(root.join("replace"), b"before")?;
            fs::write(root.join("delete"), b"keep")?;
            let tx = Transaction::create(root)?;
            let edits = vec![
                move_edit(root)?,
                Edit::Put {
                    path: "added".into(),
                    replace: false,
                    hash: Hash::of(b"add"),
                },
                Edit::Retire {
                    path: "delete".into(),
                },
                Edit::Put {
                    path: "replace".into(),
                    replace: true,
                    hash: Hash::of(b"after"),
                },
            ];
            fs::write(tx.stage.join("added"), b"add")?;
            fs::write(tx.stage.join("replace"), b"after")?;
            tx.journal(&edits)?;
            for edit in edits.iter().take(if n == 5 { 4 } else { n.min(3) }) {
                tx.step(edit)?;
            }
            if n == 4 {
                rename(&root.join("replace"), &tx.backup.join("replace"))?;
            }
            assert!(ready(root).is_err());
            recover(root, &Progress::default())?;
            ready(root)?;
            assert_eq!(fs::read(root.join("replace"))?, b"before");
            assert_eq!(fs::read(root.join("delete"))?, b"keep");
            assert_eq!(fs::read(root.join("old"))?, b"move");
            assert!(!root.join("new").exists() && !root.join("added").exists());
        }
        Ok(())
    }
    #[test]
    fn external_changes_preserve_evidence() -> Result<()> {
        let dir = tempdir()?;
        let root = dir.path();
        let tx = Transaction::create(root)?;
        let edit = Edit::Put {
            path: "file".into(),
            replace: true,
            hash: Hash::of(b"after"),
        };
        fs::write(root.join("file"), b"original")?;
        fs::write(tx.stage.join("file"), b"after")?;
        tx.journal(std::slice::from_ref(&edit))?;
        tx.step(&edit)?;
        fs::write(root.join("file"), b"unrelated")?;
        assert!(recover(root, &Progress::default()).is_err());
        assert_eq!(fs::read(root.join("file"))?, b"unrelated");
        assert!(pending(root)?);
        assert_eq!(fs::read(tx.backup.join("file"))?, b"original");
        Ok(())
    }

    fn move_edit(root: &Path) -> Result<Edit> {
        Edit::relocate("old".into(), "new".into(), &root.join("old"))
    }

    #[test]
    fn relocation_preserves_local_bytes_and_records_only_identity() -> Result<()> {
        let dir = tempdir()?;
        let root = dir.path();
        fs::write(root.join("old"), b"local state")?;
        let tx = Transaction::create(root)?;
        let edit = move_edit(root)?;
        let encoded = serde_json::to_value(&edit)?;
        assert!(encoded["Move"]["identity"].is_object());
        assert!(encoded["Move"].get("hash").is_none());
        let decoded: Edit = serde_json::from_value(encoded)?;
        decoded.check_move(&root.join("old"))?;
        tx.commit(std::slice::from_ref(&edit), &Progress::default(), || {
            decoded.check_move(&root.join("new"))
        })?;
        assert!(!root.join("old").exists());
        assert_eq!(fs::read(root.join("new"))?, b"local state");
        assert!(Edit::relocate("old".into(), "new".into(), root).is_err());
        Ok(())
    }

    #[test]
    fn equally_sized_replacement_with_same_timestamp_is_not_our_file() -> Result<()> {
        let dir = tempdir()?;
        let root = dir.path();
        let old = root.join("old");
        fs::write(&old, b"copy")?;
        let edit = move_edit(root)?;
        let time = old.metadata()?.modified()?;
        // Keep the original alive so its ID cannot have been recycled.
        fs::rename(&old, root.join("other"))?;
        fs::write(&old, b"copy")?;
        File::options().write(true).open(&old)?.set_modified(time)?;
        assert_eq!(time, old.metadata()?.modified()?);
        let tx = Transaction::create(root)?;
        assert!(tx.step(&edit).is_err());
        assert!(!root.join("new").exists());
        assert!(edit.check_move(&root.join("other")).is_ok());
        Ok(())
    }

    #[test]
    fn timestamp_change_blocks_rollback_of_moved_file() -> Result<()> {
        let dir = tempdir()?;
        let root = dir.path();
        let tx = Transaction::create(root)?;
        fs::write(root.join("old"), b"same")?;
        let edit = move_edit(root)?;
        tx.journal(std::slice::from_ref(&edit))?;
        tx.step(&edit)?;
        let new = root.join("new");
        let changed = new.metadata()?.modified()? - std::time::Duration::from_secs(60);
        File::options()
            .write(true)
            .open(&new)?
            .set_modified(changed)?;
        assert!(recover(root, &Progress::default()).is_err());
        assert!(pending(root)? && new.is_file() && !root.join("old").exists());
        Ok(())
    }

    #[test]
    fn legacy_move_journal_still_uses_content_for_recovery() -> Result<()> {
        for modified in [false, true] {
            let dir = tempdir()?;
            let root = dir.path();
            let tx = Transaction::create(root)?;
            let old_format = serde_json::json!([{"Move":{
                "from":"old", "to":"new", "hash":{"size":3,"md5":"900150983cd24fb0d6963f7d28e17f72"}
            }}]);
            write_new(
                &tx.active.join("intent.json"),
                &serde_json::to_vec(&old_format)?,
            )?;
            fs::write(root.join("new"), if modified { b"xyz" } else { b"abc" })?;
            let result = recover(root, &Progress::default());
            if modified {
                assert!(result.is_err() && pending(root)?);
                assert_eq!(fs::read(root.join("new"))?, b"xyz");
            } else {
                result?;
                assert_eq!(fs::read(root.join("old"))?, b"abc");
            }
        }
        Ok(())
    }

    #[test]
    fn unstarted_steps_leave_competing_files_untouched() -> Result<()> {
        let dir = tempdir()?;
        let root = dir.path();
        let tx = Transaction::create(root)?;
        fs::write(root.join("old"), b"move")?;
        fs::write(tx.stage.join("added"), b"add")?;
        let edits = [
            move_edit(root)?,
            Edit::Put {
                path: "added".into(),
                replace: false,
                hash: Hash::of(b"add"),
            },
        ];
        tx.journal(&edits)?;
        fs::write(root.join("new"), b"other")?;
        fs::write(root.join("added"), b"foreign")?;
        assert!(tx.step(&edits[0]).is_err());
        recover(root, &Progress::default())?;
        assert_eq!(fs::read(root.join("old"))?, b"move");
        assert_eq!(fs::read(root.join("new"))?, b"other");
        assert_eq!(fs::read(root.join("added"))?, b"foreign");
        Ok(())
    }

    #[test]
    fn moved_file_or_original_path_modified_during_crash() -> Result<()> {
        for conflict in ["old", "new"] {
            let dir = tempdir()?;
            let root = dir.path();
            let tx = Transaction::create(root)?;
            fs::write(root.join("old"), b"move")?;
            let edit = move_edit(root)?;
            tx.journal(std::slice::from_ref(&edit))?;
            tx.step(&edit)?;
            fs::write(root.join(conflict), b"changed")?;
            assert!(recover(root, &Progress::default()).is_err());
            assert!(pending(root)?);
            assert_eq!(fs::read(root.join(conflict))?, b"changed");
            assert!(root.join("new").exists());
        }
        Ok(())
    }

    #[test]
    fn missing_original_is_never_reported_as_recovered() -> Result<()> {
        for edit in [
            Edit::Retire {
                path: "file".into(),
            },
            Edit::Put {
                path: "file".into(),
                replace: true,
                hash: Hash::of(b"after"),
            },
        ] {
            let dir = tempdir()?;
            let root = dir.path();
            let tx = Transaction::create(root)?;
            fs::write(root.join("file"), b"original")?;
            fs::write(tx.stage.join("file"), b"after")?;
            tx.journal(std::slice::from_ref(&edit))?;
            tx.step(&edit)?;
            fs::remove_file(tx.parked("file")?)?;
            assert!(recover(root, &Progress::default()).is_err());
            assert!(pending(root)?);
        }
        Ok(())
    }

    #[test]
    fn quarantine_is_persistent_on_success_and_recoverable_on_interruption() -> Result<()> {
        for commit in [true, false] {
            let dir = tempdir()?;
            let root = dir.path();
            fs::create_dir(root.join("Data"))?;
            let name = "Data/legacy.dll";
            let edit = Edit::Quarantine { path: name.into() };
            let tx = Transaction::create(root)?;
            let held = tx.quarantine().join("Data").join("legacy.dll");
            let live = root.join(name);
            fs::write(&live, b"unidentified")?;
            if commit {
                let note = tx.commit(&[edit], &Progress::default(), || Ok(()))?;
                assert!(note.unwrap().contains(".quarantine"));
                assert!(!live.exists());
                assert_eq!(fs::read(held)?, b"unidentified");
            } else {
                tx.journal(std::slice::from_ref(&edit))?;
                tx.step(&edit)?;
                fs::write(&live, b"foreign")?;
                assert!(recover(root, &Progress::default()).is_err());
                assert_eq!(fs::read(&held)?, b"unidentified");
                assert_eq!(fs::read(&live)?, b"foreign");
                fs::remove_file(&live)?;
                recover(root, &Progress::default())?;
                assert_eq!(fs::read(live)?, b"unidentified");
                assert!(!held.exists());
            }
            assert!(!pending(root)?);
        }
        Ok(())
    }
}
