#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod activity;
mod capture;
mod reports;
mod store;
mod ui;
#[cfg(target_os = "windows")]
mod update_shutdown;
mod worker;

fn main() {
    if let Err(error) = ui::run() {
        eprintln!("ScreenTrace 启动失败：{error:#}");
        std::process::exit(1);
    }
}
