mod client;
mod storage;

use crate::{
    branch::Branch, engine, feed, install::Install, net::Http, paths, plan, platform,
    progress::Progress, transaction,
};
use anyhow::{Context, Result, ensure};
use client::{ClientChecks, Release};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::Mutex,
};
use tauri::{AppHandle, Emitter, Manager, State};

type Reply<T> = std::result::Result<T, String>;
fn message(e: anyhow::Error) -> String {
    format!("{e:#}")
}

struct Desktop {
    http: Http,
    checks: ClientChecks,
    profile: PathBuf,
    active: Mutex<Option<Progress>>,
    preview: Mutex<Option<plan::Plan>>,
}

/// The application lock also covers recovery and launching from another window.
/// Adopting a stale on-disk lock file is safe because the OS owns the lock.
struct Task<'a> {
    desktop: &'a Desktop,
    _lock: File,
    progress: Progress,
}
impl Drop for Task<'_> {
    fn drop(&mut self) {
        self.desktop.active.lock().unwrap().take();
    }
}

impl Desktop {
    // Snapshot one directory for the whole operation, even across awaits.
    fn http(&self) -> Http {
        self.http.clone().with_cache(storage::load(&self.profile))
    }

    fn take_plan(&self, token: &str) -> Reply<plan::Plan> {
        self.preview
            .lock()
            .unwrap()
            .take_if(|plan| plan.summary.token == token)
            .ok_or_else(|| "计划已失效，请重新检测".into())
    }

    fn save_plan(&self, plan: plan::Plan) -> plan::Summary {
        let summary = plan.summary.clone();
        *self.preview.lock().unwrap() = Some(plan);
        summary
    }

    fn begin(&self, app: AppHandle) -> Result<Task<'_>> {
        let mut active = self.active.lock().unwrap();
        ensure!(active.is_none(), "已有操作正在进行");
        let path = self.profile.join("task.lock");
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("无法访问应用任务锁 {}", path.display()))?;
        lock.try_lock().context("另一个窗口正在操作游戏目录")?;
        let progress = Progress::new(move |event| {
            let _ = app.emit("progress", event);
        });
        *active = Some(progress.clone());
        Ok(Task {
            desktop: self,
            _lock: lock,
            progress,
        })
    }
}

#[tauri::command]
async fn home(state: State<'_, Desktop>) -> Reply<String> {
    Ok(fs::read_to_string(state.profile.join("location.txt"))
        .ok()
        .filter(|s| Path::new(s).is_dir())
        .or_else(|| platform::discover().map(|p| p.to_string_lossy().into_owned()))
        .unwrap_or_default())
}

#[tauri::command]
async fn cache_info(state: State<'_, Desktop>) -> Reply<storage::Status> {
    let profile = state.profile.clone();
    tauri::async_runtime::spawn_blocking(move || storage::status(&profile, false))
        .await
        .map_err(|e| e.to_string())?
        .map_err(message)
}

#[tauri::command]
async fn clear_cache(app: AppHandle, state: State<'_, Desktop>) -> Reply<storage::Status> {
    let task = state.begin(app).map_err(message)?;
    task.progress.seal().map_err(message)?;
    state.preview.lock().unwrap().take();
    state.checks.clear();
    let profile = state.profile.clone();
    tauri::async_runtime::spawn_blocking(move || storage::status(&profile, true))
        .await
        .map_err(|e| e.to_string())?
        .map_err(message)
}

#[tauri::command]
async fn change_cache(app: AppHandle, state: State<'_, Desktop>, reset: bool) -> Reply<()> {
    let folder = if reset {
        None
    } else {
        let Some(path) = tauri::async_runtime::spawn_blocking(|| platform::pick(true))
            .await
            .map_err(|e| e.to_string())?
            .map_err(message)?
        else {
            return Ok(());
        };
        Some(PathBuf::from(path))
    };
    let task = state.begin(app).map_err(message)?;
    task.progress.seal().map_err(message)?;
    let profile = state.profile.clone();
    tauri::async_runtime::spawn_blocking(move || storage::change(&profile, folder))
        .await
        .map_err(|e| e.to_string())?
        .map_err(message)?;
    state.preview.lock().unwrap().take();
    Ok(())
}

#[tauri::command]
async fn pick() -> Reply<Option<String>> {
    tauri::async_runtime::spawn_blocking(|| platform::pick(false))
        .await
        .map_err(|e| e.to_string())?
        .map_err(message)
}

fn read_game(path: &Path) -> Result<Install> {
    let root = paths::root(path)?;
    transaction::ready(&root)?;
    Install::read(&root)
}

#[tauri::command]
async fn inspect(path: PathBuf, state: State<'_, Desktop>) -> Reply<Install> {
    let game = read_game(&path).map_err(message)?;
    let saved = state.profile.join("location.txt");
    fs::write(saved, game.path.to_string_lossy().as_bytes())
        .map_err(|e| format!("无法保存目录 {e}"))?;
    Ok(game)
}

#[tauri::command]
async fn release(path: PathBuf, state: State<'_, Desktop>) -> Reply<Release> {
    let game = read_game(&path).map_err(message)?;
    state
        .checks
        .refresh(&state.http(), &game)
        .await
        .map_err(message)
}

#[tauri::command]
async fn feed(branch: Branch, state: State<'_, Desktop>) -> Reply<feed::Feed> {
    feed::load(&state.http, branch).await.map_err(message)
}

#[tauri::command]
fn open_link(url: String) -> Reply<()> {
    if !feed::allowed_link(&url) {
        return Err("仅允许打开官方资讯链接".into());
    }
    open::that(url).map_err(|e| format!("无法打开浏览器 {e}"))
}

#[tauri::command]
async fn launch(app: AppHandle, path: PathBuf, state: State<'_, Desktop>) -> Reply<Option<String>> {
    let _task = state.begin(app).map_err(message)?;
    platform::idle().map_err(message)?;
    let game = read_game(&path).map_err(message)?;
    let status = state
        .checks
        .for_launch(&state.http(), &game)
        .await
        .map_err(message)?;
    if let Some(issue) = status.sdk_issue {
        return Ok(Some(issue));
    }
    if !status.verified {
        return Err("游戏版本与官方不符，请先用官方启动器更新".into());
    }
    platform::idle().map_err(message)?;
    if game != read_game(&path).map_err(message)? {
        return Err("游戏配置有变化，请重新检测".into());
    }
    start(&game).map_err(message)?;
    Ok(None)
}

#[cfg(windows)]
fn start(game: &Install) -> Result<()> {
    use windows::{
        Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
        core::{HSTRING, PCWSTR, w},
    };
    let directory = game.path.to_string_lossy();
    let folder = directory.strip_prefix(r"\\?\").unwrap_or(&directory);
    let file = paths::safe(Path::new(folder), game.branch.exe())?;
    // Use a fixed executable name, no arguments, and the game's own working directory.
    let status = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(file.as_path()),
            PCWSTR::null(),
            &HSTRING::from(folder),
            SW_SHOWNORMAL,
        )
    };
    ensure!(
        status.0 as usize > 32,
        "Windows 未能启动游戏，返回值 {}",
        status.0 as usize
    );
    Ok(())
}

#[cfg(not(windows))]
fn start(_: &Install) -> Result<()> {
    anyhow::bail!("仅支持 Windows")
}

#[tauri::command]
async fn preview(
    app: AppHandle,
    state: State<'_, Desktop>,
    path: PathBuf,
    target: Branch,
) -> Reply<plan::Summary> {
    let task = state.begin(app).map_err(message)?;
    state.preview.lock().unwrap().take();
    let plan = plan::preview(&state.http(), &path, target, &task.progress)
        .await
        .map_err(message)?;
    Ok(state.save_plan(plan))
}

#[tauri::command]
async fn predownload(
    app: AppHandle,
    state: State<'_, Desktop>,
    token: String,
) -> Reply<plan::Summary> {
    let task = state.begin(app).map_err(message)?;
    let plan = state.take_plan(&token)?;
    let http = state.http();
    let progress = task.progress.clone();
    let handle = tokio::runtime::Handle::current();
    let updated = tauri::async_runtime::spawn_blocking(move || {
        handle.block_on(engine::predownload(&http, plan, &progress))
    })
    .await
    .map_err(|e| format!("预下载任务异常，请重新检测 {e}"))?
    .map_err(message)?;
    Ok(state.save_plan(updated))
}

#[tauri::command]
async fn apply(app: AppHandle, state: State<'_, Desktop>, token: String) -> Reply<String> {
    let task = state.begin(app).map_err(message)?;
    let plan = state.take_plan(&token)?;
    state.checks.clear();
    let http = state.http();
    let progress = task.progress.clone();
    let handle = tokio::runtime::Handle::current();
    // Keep long disk passes off the runtime's async workers.
    tauri::async_runtime::spawn_blocking(move || {
        handle.block_on(engine::apply(&http, plan, &progress))
    })
    .await
    .map_err(|e| format!("后台任务异常，请重新检测目录 {e}"))?
    .map_err(message)
}

#[tauri::command]
async fn recover(app: AppHandle, state: State<'_, Desktop>, path: PathBuf) -> Reply<String> {
    let task = state.begin(app).map_err(message)?;
    state.preview.lock().unwrap().take();
    state.checks.clear();
    task.progress.seal().map_err(message)?;
    let p = task.progress.clone();
    tauri::async_runtime::spawn_blocking(move || {
        platform::idle()?;
        transaction::recover(&path, &p)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(message)
}

#[tauri::command]
fn cancel(state: State<'_, Desktop>) -> Reply<()> {
    let guard = state.active.lock().unwrap();
    guard
        .as_ref()
        .ok_or("没有正在进行的任务")?
        .cancel()
        .map_err(message)
}

fn profile_dir(app: &tauri::App) -> Result<PathBuf> {
    if let Some(folder) = std::env::var_os("GENSHINSWITCH_HOME") {
        let dir = PathBuf::from(folder);
        ensure!(dir.is_absolute(), "GENSHINSWITCH_HOME 必须是绝对路径");
        fs::create_dir_all(&dir).context("无法创建指定的数据目录")?;
        return Ok(dir);
    }
    let local = app.path().app_local_data_dir()?;
    if fs::create_dir_all(&local).is_ok() {
        return Ok(local);
    }
    let portable = std::env::current_exe()?
        .parent()
        .context("程序路径无效")?
        .join("GenshinSwitch.data");
    fs::create_dir_all(&portable).context("用户目录与便携数据目录均不可写")?;
    Ok(portable)
}

pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            let profile = profile_dir(app)?;
            let webview = profile.join("webview");
            app.manage(Desktop {
                http: Http::new()?,
                checks: ClientChecks::default(),
                profile,
                active: Mutex::default(),
                preview: Mutex::default(),
            });
            tauri::WebviewWindowBuilder::from_config(app.handle(), &app.config().app.windows[0])?
                .data_directory(webview)
                .build()?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event
                && window.state::<Desktop>().active.lock().unwrap().is_some()
            {
                api.prevent_close();
            }
        })
        .invoke_handler(tauri::generate_handler![
            home,
            cache_info,
            change_cache,
            clear_cache,
            pick,
            inspect,
            release,
            feed,
            open_link,
            launch,
            preview,
            predownload,
            apply,
            recover,
            cancel
        ])
        .run(tauri::generate_context!())
        .expect("GenshinSwitch 启动失败");
}
