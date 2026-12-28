#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
fn main() {
    // A portable build can be checked in place under its actual process
    // token, without opening WebView2, downloading resources or committing.
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("--check-access")) {
        use genshin_switch::{install::Install, progress::Progress, transaction};
        let (Some(path), None) = (args.next(), args.next()) else {
            eprintln!("用法  GenshinSwitch.exe --check-access <游戏目录的绝对路径>");
            std::process::exit(2);
        };
        let result = Install::read(std::path::Path::new(&path)).and_then(|game| {
            transaction::ready(&game.path)?;
            transaction::check_access(&game.path, &[], true, &Progress::default())
        });
        if let Err(err) = result {
            eprintln!("{err:#}");
            std::process::exit(1);
        }
        return;
    }
    genshin_switch::run();
}
