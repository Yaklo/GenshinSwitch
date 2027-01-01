//! Native Windows operations for the desktop application.
use anyhow::Result;
use std::path::{Path, PathBuf};

#[cfg(windows)]
pub use native::{available, discover, idle, pick};

#[cfg(windows)]
mod native {
    use super::*;
    use crate::{branch::Branch, paths};
    use anyhow::{Context, anyhow, ensure};
    use windows::{
        Win32::{
            Foundation::{ERROR_CANCELLED, ERROR_NO_MORE_FILES},
            Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives},
            System::{
                Com::{
                    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance,
                    CoInitializeEx, CoTaskMemFree, CoUninitialize,
                },
                Diagnostics::ToolHelp::{
                    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                    TH32CS_SNAPPROCESS,
                },
            },
            UI::Shell::{
                FOS_DONTADDTORECENT, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST,
                FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
            },
        },
        core::{HSTRING, Owned, w},
    };

    pub fn pick(cache: bool) -> Result<Option<String>> {
        std::thread::Builder::new()
            .name("folder-dialog".into())
            .spawn(move || pick_on_sta(cache))?
            .join()
            .map_err(|_| anyhow!("目录选择窗口异常退出"))?
    }

    fn pick_on_sta(cache: bool) -> Result<Option<String>> {
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                // SAFETY: constructed after successful initialization on this thread.
                unsafe { CoUninitialize() }
            }
        }

        // SAFETY: a dedicated STA thread owns every COM interface until drop.
        // The shell allocates the result with the COM task allocator.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
            let _apartment = Apartment;
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetOptions(
                dialog.GetOptions()?
                    | FOS_PICKFOLDERS
                    | FOS_FORCEFILESYSTEM
                    | FOS_NOCHANGEDIR
                    | FOS_PATHMUSTEXIST
                    | FOS_DONTADDTORECENT,
            )?;
            dialog.SetTitle(if cache {
                w!("选择转服缓存位置（使用 cache-v1 子目录）")
            } else {
                w!("选择包含 YuanShen.exe 或 GenshinImpact.exe 的游戏目录")
            })?;
            if let Err(error) = dialog.Show(None) {
                if error.code() == ERROR_CANCELLED.to_hresult() {
                    return Ok(None);
                }
                return Err(error.into());
            }
            let item = dialog.GetResult()?;
            let name = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            ensure!(!name.is_null(), "未获得有效的本地目录");
            let path = name.to_string();
            CoTaskMemFree(Some(name.as_ptr().cast()));
            Ok(Some(path.context("目录名称包含无效的 Unicode 字符")?))
        }
    }

    fn is_game(exe: &str) -> bool {
        [Branch::Cn, Branch::Os]
            .iter()
            .any(|b| exe.eq_ignore_ascii_case(b.exe()))
    }

    /// Do not infer an idle game when the process snapshot cannot be read.
    pub fn idle() -> Result<()> {
        let mut process = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        // SAFETY: uniquely owned snapshot. Toolhelp writes to an initialized
        // PROCESSENTRY32W of the declared size. Owned closes on all returns.
        unsafe {
            let snapshot = Owned::new(
                CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).context("无法检查游戏进程")?,
            );
            Process32FirstW(*snapshot, &mut process).context("无法读取进程列表")?;
            loop {
                let name = process
                    .szExeFile
                    .split(|&c| c == 0)
                    .next()
                    .unwrap_or_default();
                let exe = String::from_utf16_lossy(name);
                ensure!(!is_game(&exe), "请先退出正在运行的游戏 {exe}");
                match Process32NextW(*snapshot, &mut process) {
                    Ok(()) => {}
                    Err(e) if e.code() == ERROR_NO_MORE_FILES.to_hresult() => return Ok(()),
                    Err(e) => return Err(e).context("检查游戏进程时发生错误"),
                }
            }
        }
    }

    pub fn available(root: &Path) -> Result<u64> {
        let mut free = 0;
        // SAFETY: NUL-terminated path and writable output live through the call.
        unsafe { GetDiskFreeSpaceExW(&HSTRING::from(root), Some(&mut free), None, None) }
            .with_context(|| format!("无法查询 {} 所在磁盘的可用空间", root.display()))?;
        Ok(free)
    }

    pub(super) fn find_on(drive: &Path) -> Option<PathBuf> {
        const LOCATIONS: &[&str] = &[
            r"miHoYo Games\Genshin Impact Game",
            r"HoYoPlay\games\Genshin Impact game",
            r"miHoYo Launcher\games\Genshin Impact Game",
            r"Genshin Impact\Genshin Impact Game",
            r"Games\Genshin Impact Game",
            r"Genshin Impact Game",
            r"Program Files\miHoYo Games\Genshin Impact Game",
            r"Program Files\HoYoPlay\games\Genshin Impact game",
            r"Program Files\miHoYo Launcher\games\Genshin Impact Game",
            r"Program Files\Genshin Impact\Genshin Impact Game",
        ];
        LOCATIONS
            .iter()
            .filter_map(|path| paths::safe(drive, path).ok())
            .find(|root| {
                root.is_dir()
                    && paths::safe(root, "config.ini").is_ok_and(|file| file.is_file())
                    && [Branch::Cn, Branch::Os].iter().any(|b| {
                        paths::safe(root, b.exe()).is_ok_and(|exe| exe.is_file())
                            && paths::safe(root, b.data()).is_ok_and(|data| data.is_dir())
                    })
            })
    }

    /// Only check typical install paths on local fixed disks. The result is
    /// a suggestion. The install and CDN checks run separately.
    pub fn discover() -> Option<PathBuf> {
        const DRIVE_FIXED: u32 = 3;
        // SAFETY: GetLogicalDrives takes no arguments; the HSTRING passed to
        // GetDriveTypeW contains a terminated drive root with a trailing slash.
        let mask = unsafe { GetLogicalDrives() };
        (b'A'..=b'Z')
            .filter(|letter| mask & (1 << (*letter - b'A')) != 0)
            .map(|letter| PathBuf::from(format!("{}:\\", char::from(letter))))
            .filter(|root| unsafe { GetDriveTypeW(&HSTRING::from(root.as_path())) } == DRIVE_FIXED)
            .find_map(|root| find_on(&root))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs;

        #[test]
        fn client_names_are_exact_and_case_insensitive() {
            assert!(is_game("YUANSHEN.EXE"));
            assert!(is_game("genshinimpact.exe"));
            assert!(!is_game("GenshinImpact.exe.old"));
            assert!(!is_game("genshin-switch.exe"));
        }

        #[test]
        fn discovery_requires_matching_client_data_and_config() -> Result<()> {
            let temp = tempfile::tempdir()?;
            let path = temp.path().join(r"miHoYo Games\Genshin Impact Game");
            fs::create_dir_all(path.join(Branch::Cn.data()))?;
            fs::write(path.join("config.ini"), "[General]")?;
            fs::write(path.join(Branch::Os.exe()), "")?;
            assert!(find_on(temp.path()).is_none());
            fs::create_dir(path.join(Branch::Os.data()))?;
            assert_eq!(find_on(temp.path()).as_deref(), Some(path.as_path()));
            available(&path)?;
            Ok(())
        }
    }
}

#[cfg(not(windows))]
pub fn pick(_: bool) -> Result<Option<String>> {
    anyhow::bail!("仅支持 Windows 游戏目录")
}
#[cfg(not(windows))]
pub fn idle() -> Result<()> {
    anyhow::bail!("仅支持检查 Windows 游戏进程")
}
#[cfg(not(windows))]
pub fn available(_: &Path) -> Result<u64> {
    anyhow::bail!("仅支持 Windows 游戏磁盘")
}
#[cfg(not(windows))]
pub fn discover() -> Option<PathBuf> {
    None
}
