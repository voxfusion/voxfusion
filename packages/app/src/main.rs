#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod actions;
mod analytics;
mod app;
mod assets;
mod backend;
mod diagnostics;
mod events;
#[cfg(feature = "fixture")]
mod fixture;
mod i18n;
mod logging;
mod memory;
mod net;
mod paths;
mod platform;
mod settings;
mod single_instance;
mod sounds;
mod tray;
mod ui;
mod updater;

fn main() {
    app::run();
}
