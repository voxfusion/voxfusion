mod api;
mod domain;
pub mod native;

pub use api::*;
pub use native::cleanup_os_supported;
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub use domain::browser_domain;
pub use domain::{domain_lookup_groups, normalize_domain, normalize_storage_domain};

use gpui_kit::{App, AppContext as _, Global, Task};

struct GlobalBackend {
    backend: SharedBackend,
    updater: SharedUpdater,
}

impl Global for GlobalBackend {}

pub fn init(backend: SharedBackend, updater: SharedUpdater, cx: &mut App) {
    cx.set_global(GlobalBackend { backend, updater });
}

pub fn backend(cx: &App) -> SharedBackend {
    cx.global::<GlobalBackend>().backend.clone()
}

/// Synchronously propagates the text cleanup toggle to the active backend when
/// initialized so mid-transcription toggle-offs take effect immediately.
pub fn sync_cleanup_enabled(cx: &App, enabled: bool) {
    if let Some(global) = cx.try_global::<GlobalBackend>() {
        global.backend.set_cleanup_enabled(enabled);
    }
}

pub fn updater(cx: &App) -> SharedUpdater {
    cx.global::<GlobalBackend>().updater.clone()
}

/// Runs a backend call on its own thread, since any of them may block: on
/// the database, on CoreAudio, or for the length of a download.
pub fn call<T: Send + 'static>(
    cx: &App,
    request: impl FnOnce(&dyn Backend) -> T + Send + 'static,
) -> Task<T> {
    run_off_thread(cx, backend(cx), move |backend| request(&**backend))
}

/// [`call`] for the updater.
pub fn call_updater<T: Send + 'static>(
    cx: &App,
    request: impl FnOnce(&dyn Updater) -> T + Send + 'static,
) -> Task<T> {
    run_off_thread(cx, updater(cx), move |updater| request(&**updater))
}

fn run_off_thread<S: Send + 'static, T: Send + 'static>(
    cx: &App,
    service: S,
    request: impl FnOnce(&S) -> T + Send + 'static,
) -> Task<T> {
    let (sender, receiver) = async_channel::bounded(1);

    std::thread::spawn(move || {
        let _ = sender.send_blocking(request(&service));
    });

    cx.background_spawn(async move {
        receiver
            .recv()
            .await
            .expect("a backend call always reports its result")
    })
}

/// The message the interface shows for a failed call.
pub fn command_error(command: &str, error: &str) -> String {
    format!("{command} failed: {error}")
}
