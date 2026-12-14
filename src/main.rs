#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod ui;

fn main() {
    let mut args = std::env::args_os().skip(1);
    let data_root = match args.next().as_deref() {
        Some(flag) if flag == "--data-root" => args
            .next()
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from),
        _ => None,
    };
    app::run(data_root);
}
