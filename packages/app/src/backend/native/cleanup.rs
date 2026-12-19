//! On-device post-transcription text cleanup using `spokenly/cleanup-1` GGUF
//! served by a warm, private `llama-server` sidecar process.
//!
//! Keeping `llama-server` isolated in its own child process gives:
//! 1. Zero `ggml` symbol clashes with `whisper-rs` or `crispasr`.
//! 2. Fast follow-up dictations (~150-350 ms) without reloading the 639 MB model
//!    on every utterance, plus complete RAM reclamation on idle, memory pressure,
//!    system sleep, toggle-off, model removal, or app quit.
//! 3. Private child-verified IPC: on Unix, a freshly created `0700` per-spawn
//!    Unix domain socket verified against the child PID (`LOCAL_PEERPID` /
//!    `SO_PEERCRED`); on Windows, loopback verified against the child PID via
//!    `GetExtendedTcpTable`; plus a per-spawn `LLAMA_API_KEY` secret in env.
//! 4. Crash isolation: if `llama-server` fails, times out, or produces partial
//!    or invalid output, dictation falls back to the raw transcript seamlessly.

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt as _;
#[cfg(unix)]
use std::os::unix::net::UnixStream;

#[cfg(not(unix))]
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};

use super::{models, whisper};

#[cfg(target_os = "windows")]
const BIN_NAME: &str = "llama-server.exe";
#[cfg(not(target_os = "windows"))]
const BIN_NAME: &str = "llama-server";

/// Languages `spokenly/cleanup-1` was trained on.
const SUPPORTED_LANGUAGES: [&str; 7] = ["en", "de", "es", "fr", "zh", "ru", "ja"];

/// Default idle lifetime before the warm `llama-server` exits to free memory.
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 120;
const WATCHDOG_INTERVAL: Duration = Duration::from_secs(15);

/// Background warmup startup timeout (first-ever Metal shader compilation on a
/// cold machine can take ~10-15 s, and warmup never blocks dictation directly).
const WARMUP_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard end-to-end wall-clock budget for a single `clean_text` call, including
/// waiting for any in-flight warmup, spawning if cold, and cleaning all chunks.
const CLEANUP_BUDGET: Duration = Duration::from_secs(15);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(not(unix))]
const MAX_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum characters per cleanup chunk so prompt + output comfortably fit
/// within `spokenly/cleanup-1`'s 4,096-token context even for Cyrillic/CJK.
const MAX_CHUNK_CHARS: usize = 1200;

/// Maximum bytes read from a local `llama-server` HTTP response.
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Maximum header field length for `app:` and `site:`.
const MAX_CONTEXT_HEADER_CHARS: usize = 128;

pub struct CleanupOutcome {
    pub text: String,
    pub warm: bool,
    pub load_ms: u64,
    pub infer_ms: u64,
    /// Pool epoch at which this cleanup ran; callers verify it is still active
    /// before applying `text` so an off-and-back-on toggle cancels in-flight work.
    pub epoch: u64,
}

/// Authoritative backend copy of the user's "Local Text Cleanup" toggle.
/// Updated synchronously when the setting changes so turning cleanup off
/// mid-transcription prevents starting a sidecar or applying a stale result.
static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Returns true iff cleanup is still enabled, the app is not shutting down, and
/// no disable/eviction has advanced the pool epoch since `epoch`.
pub fn is_epoch_active(epoch: u64) -> bool {
    let pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    !pool.shutting_down && is_enabled() && pool.epoch == epoch
}

/// Atomically verifies `epoch` and `ENABLED` under `POOL` and moves `cleaned`
/// into `target` while holding the same lock that serializes [`set_enabled`].
/// Returns `true` iff `cleaned` was applied.
pub fn apply_if_epoch_active(epoch: u64, target: &mut String, cleaned: String) -> bool {
    let pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if pool.shutting_down || !is_enabled() || pool.epoch != epoch {
        return false;
    }
    *target = cleaned;
    true
}

/// Updates the authoritative cleanup toggle under `POOL` so it is strictly
/// serialized with [`apply_if_epoch_active`]. Turning cleanup off immediately
/// bumps the epoch, terminates any idle, starting, or in-flight `llama-server`,
/// and wakes gate waiters without blocking the UI thread on process reaping.
pub fn set_enabled(enabled: bool) {
    let (mut evicted, had_worker) = {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        ENABLED.store(enabled, Ordering::Release);
        if !enabled {
            evict_locked(&mut pool, false)
        } else {
            (None, false)
        }
    };
    if !enabled {
        WORKER_GATE.1.notify_all();
        if had_worker {
            log::info!(target: "cleanup", "cleanup_worker_evicted reason=disabled");
        }
        if let Some(mut server) = evicted.take() {
            server.kill_now();
            let _ = std::thread::Builder::new()
                .name("cleanup-reap".into())
                .spawn(move || drop(server));
        }
    }
}

/// Whether the current OS meets the bundled `llama-server` minimum version
/// requirement (`minos 13.3` on macOS; always true on Windows/Linux).
pub fn os_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        static SUPPORTED: OnceLock<bool> = OnceLock::new();
        *SUPPORTED.get_or_init(macos_is_at_least_13_3)
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

#[cfg(target_os = "macos")]
fn macos_is_at_least_13_3() -> bool {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};

    unsafe extern "C" {
        fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *const c_void,
            newlen: usize,
        ) -> c_int;
    }

    let Ok(key) = CString::new("kern.osproductversion") else {
        return false;
    };
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    let rc = unsafe {
        sysctlbyname(
            key.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return false;
    }
    buf[buf.len() - 1] = 0;
    let Some(version) = CStr::from_bytes_until_nul(&buf)
        .ok()
        .and_then(|s| s.to_str().ok())
    else {
        return false;
    };
    let mut parts = version.trim().split('.');
    let major = parts
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    let minor = parts
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    (major, minor) >= (13, 3)
}

/// Resolves the `llama-server` engine binary. Search order:
/// 1. `VOXFUSION_LLAMA_BIN` env override (absolute path)
/// 2. bundled resource: `<resources>/bin/llama/llama-server[.exe]` (release builds)
/// 3. app data: `<app_data>/bin/llama/llama-server[.exe]` (dev — fetch-llama-engine.sh)
pub fn resolve_binary() -> Option<PathBuf> {
    if !os_supported() {
        return None;
    }
    if let Ok(path) = std::env::var("VOXFUSION_LLAMA_BIN") {
        let pb = PathBuf::from(path);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Some(resources) = crate::paths::resource_dir() {
        let pb = resources.join("bin").join("llama").join(BIN_NAME);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let pb = crate::paths::data_dir()
        .join("bin")
        .join("llama")
        .join(BIN_NAME);
    if pb.is_file() {
        return Some(pb);
    }
    None
}

/// Whether the OS supports `llama-server` and the binary is present.
pub fn engine_available() -> bool {
    resolve_binary().is_some()
}

/// Whether `spokenly/cleanup-1` supports the detected ISO language code.
pub fn supports_language(lang: &str) -> bool {
    let base = lang
        .trim()
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    SUPPORTED_LANGUAGES.contains(&base.as_str())
}

/// Fallback script check when the speech-to-text engine does not report a
/// language code (Parakeet / Qwen3-ASR). Allows Latin, Cyrillic, and CJK /
/// Japanese scripts that `spokenly/cleanup-1` handles, and skips transcripts
/// predominantly in unsupported scripts (Arabic, Hebrew, Korean, Greek, etc.).
pub fn supports_script(text: &str) -> bool {
    let mut alpha_total = 0usize;
    let mut supported = 0usize;
    for ch in text.chars() {
        if !ch.is_alphabetic() {
            continue;
        }
        alpha_total += 1;
        if is_supported_script_char(ch) {
            supported += 1;
        }
    }
    if alpha_total == 0 {
        return true;
    }
    supported * 2 >= alpha_total
}

fn is_supported_script_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        // Basic Latin, Latin-1 Supplement, Latin Extended-A/B, Latin Extended Additional
        0x0041..=0x024F
            | 0x1E00..=0x1EFF
            // Cyrillic & Cyrillic Supplement
            | 0x0400..=0x052F
            // Hiragana, Katakana, CJK Extension A, CJK Unified Ideographs, CJK Compatibility
            | 0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
    )
}

/// Maps VoxFusion's transcription style key to `spokenly/cleanup-1`'s `tone:`
/// value. `professional` keeps formal capitalization and ending punctuation,
/// `casual` produces relaxed chat punctuation while preserving proper nouns,
/// and `default`/`agents` omit `tone:` so cleanup fixes fillers and punctuation
/// neutrally.
pub fn tone_for_style(style_key: &str) -> Option<&'static str> {
    match style_key {
        "professional" => Some("formal"),
        "casual" => Some("casual"),
        _ => None,
    }
}

fn sanitize_single_line(input: &str, max_chars: Option<usize>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.chars() {
        if ch == '\r' || ch == '\n' || ch == '\t' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else if !ch.is_control() {
            out.push(ch);
            prev_space = ch == ' ';
        }
    }
    let trimmed = out.trim();
    match max_chars {
        Some(limit) if trimmed.chars().count() > limit => trimmed.chars().take(limit).collect(),
        _ => trimmed.to_string(),
    }
}

/// Formats a single completion prompt in `spokenly/cleanup-1`'s exact
/// `key: value` order (`app`, `site`, `tone`, `text`, `out:`).
pub fn build_prompt(
    app_name: Option<&str>,
    domain: Option<&str>,
    style_key: &str,
    raw_text: &str,
) -> String {
    let mut prompt = String::with_capacity(raw_text.len() + 96);
    if let Some(app) = app_name
        .map(|s| sanitize_single_line(s, Some(MAX_CONTEXT_HEADER_CHARS)))
        .filter(|s| !s.is_empty())
    {
        prompt.push_str("app: ");
        prompt.push_str(&app);
        prompt.push('\n');
    }
    if let Some(site) = domain
        .map(|s| sanitize_single_line(s, Some(MAX_CONTEXT_HEADER_CHARS)))
        .filter(|s| !s.is_empty())
    {
        prompt.push_str("site: ");
        prompt.push_str(&site);
        prompt.push('\n');
    }
    if let Some(tone) = tone_for_style(style_key) {
        prompt.push_str("tone: ");
        prompt.push_str(tone);
        prompt.push('\n');
    }
    let sanitized_text = sanitize_single_line(raw_text, None);
    prompt.push_str("text: ");
    prompt.push_str(&sanitized_text);
    prompt.push_str("\nout:");
    prompt
}

/// Splits long transcripts into chunks of at most `max_chars` characters,
/// preferring sentence boundaries and falling back to whitespace.
fn split_chunks(text: &str, max_chars: usize) -> Vec<String> {
    let sanitized = sanitize_single_line(text, None);
    if sanitized.chars().count() <= max_chars {
        return vec![sanitized];
    }

    let mut chunks = Vec::new();
    let mut remaining = sanitized.as_str();

    while !remaining.is_empty() {
        if remaining.chars().count() <= max_chars {
            chunks.push(remaining.trim().to_string());
            break;
        }

        // Byte index of the `max_chars`-th character boundary.
        let hard_cut = remaining
            .char_indices()
            .nth(max_chars)
            .map(|(idx, _)| idx)
            .unwrap_or(remaining.len());
        let window = &remaining[..hard_cut];

        // Prefer the last sentence terminator followed by whitespace (or CJK
        // sentence terminator) in the second half of the window.
        let min_preferred = hard_cut / 2;
        let sentence_cut = window
            .char_indices()
            .filter_map(|(idx, ch)| {
                let end = idx + ch.len_utf8();
                let is_cjk_end = matches!(ch, '。' | '！' | '？');
                let is_western_end = matches!(ch, '.' | '!' | '?')
                    && remaining[end..]
                        .chars()
                        .next()
                        .is_none_or(char::is_whitespace);
                if (is_cjk_end || is_western_end) && end >= min_preferred {
                    Some(end)
                } else {
                    None
                }
            })
            .next_back();

        let split_at = sentence_cut
            .or_else(|| window.rfind(char::is_whitespace).filter(|&idx| idx > 0))
            .unwrap_or(hard_cut);

        let chunk = remaining[..split_at].trim();
        if !chunk.is_empty() {
            chunks.push(chunk.to_string());
        }
        remaining = remaining[split_at..].trim_start();
    }

    if chunks.is_empty() {
        vec![sanitized]
    } else {
        chunks
    }
}

// ---------------------------------------------------------------------------
// Private per-spawn IPC endpoint
// ---------------------------------------------------------------------------

enum ServerEndpoint {
    #[cfg(unix)]
    Unix { dir: PathBuf, socket_path: PathBuf },
    #[cfg(not(unix))]
    Tcp { port: u16 },
}

#[cfg(unix)]
fn create_unix_endpoint() -> Result<ServerEndpoint, String> {
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..12];
    let dir_name = format!("vf-cl-{suffix}");

    // Prefer the user's temp dir, falling back to /tmp if `sun_path` would get
    // close to macOS's 104-byte Unix socket path limit.
    let mut dir = std::env::temp_dir().join(&dir_name);
    if dir.join("c.sock").as_os_str().len() > 96 {
        dir = PathBuf::from("/tmp").join(&dir_name);
    }

    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("Failed to create private cleanup socket dir: {e}"))?;

    let socket_path = dir.join("c.sock");
    Ok(ServerEndpoint::Unix { dir, socket_path })
}

#[cfg(not(unix))]
fn create_tcp_endpoint() -> Result<ServerEndpoint, String> {
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .map_err(|e| format!("Failed to allocate local port: {e}"))?;
    let port = listener
        .local_addr()
        .map(|addr| addr.port())
        .map_err(|e| format!("Failed to read allocated port: {e}"))?;
    Ok(ServerEndpoint::Tcp { port })
}

impl ServerEndpoint {
    fn cleanup_files(&self) {
        #[cfg(unix)]
        {
            let ServerEndpoint::Unix { dir, .. } = self;
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

// ---------------------------------------------------------------------------
// Warm llama-server lifecycle
// ---------------------------------------------------------------------------

/// Tracks every live or exiting `RunningServer` by its mapped model path so
/// [`evict_model`] can wait until the OS has reaped any exiting worker before
/// removing the GGUF file (required on Windows where open mmaps block unlink).
static LIVE_MODELS: LazyLock<(Mutex<Vec<PathBuf>>, Condvar)> =
    LazyLock::new(|| (Mutex::new(Vec::new()), Condvar::new()));

struct LiveModelLease(PathBuf);

impl LiveModelLease {
    fn acquire(model_path: &Path) -> Self {
        let (lock, _) = &*LIVE_MODELS;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(model_path.to_path_buf());
        Self(model_path.to_path_buf())
    }
}

impl Drop for LiveModelLease {
    fn drop(&mut self) {
        let (lock, cvar) = &*LIVE_MODELS;
        let mut live = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(idx) = live.iter().position(|p| p == &self.0) {
            live.swap_remove(idx);
        }
        cvar.notify_all();
    }
}

struct RunningServer {
    child: Child,
    pid: u32,
    endpoint: ServerEndpoint,
    api_key: String,
    model_path: PathBuf,
    last_used: Instant,
    reaped: bool,
    /// Dropped *after* `RunningServer::drop` finishes `child.wait()`, waking
    /// any `evict_model` waiting to delete the model file on disk.
    _live_lease: LiveModelLease,
}

impl RunningServer {
    /// Polls child exit status while holding `pool`, clearing `active_pid`
    /// atomically before `POOL` is released so a concurrent `terminate_pid`
    /// can never signal a PID after `try_wait()` has reaped it.
    fn try_wait_with_pool(&mut self, pool: &mut ServerPool) -> std::io::Result<Option<ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        let res = self.child.try_wait();
        if matches!(res, Ok(Some(_))) {
            self.reaped = true;
            if pool.active_pid == Some(self.pid) {
                pool.active_pid = None;
            }
        }
        res
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        self.try_wait_with_pool(&mut pool)
    }

    fn is_alive_with_pool(&mut self, pool: &mut ServerPool) -> bool {
        !self.reaped && matches!(self.try_wait_with_pool(pool), Ok(None))
    }

    fn is_alive(&mut self) -> bool {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        self.is_alive_with_pool(&mut pool)
    }

    fn kill_now(&mut self) {
        if !self.reaped {
            let _ = self.child.kill();
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        // Clear `active_pid` under POOL *before* calling `child.wait()` so
        // `terminate_pid` (called while holding POOL) can never signal a
        // recycled OS PID after reaping.
        let already_reaped = {
            let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
            if pool.active_pid == Some(self.pid) {
                pool.active_pid = None;
            }
            self.reaped
        };
        if !already_reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.reaped = true;
        }
        self.endpoint.cleanup_files();
    }
}

#[derive(Default)]
struct ServerPool {
    server: Option<RunningServer>,
    /// PID of the currently spawned `llama-server` process from spawn through
    /// health polling, idle residency, and active inference until right before
    /// reaping (`try_wait_with_pool` or `RunningServer::drop`).
    active_pid: Option<u32>,
    shutting_down: bool,
    epoch: u64,
}

/// Lock order: always `WORKER_GATE` -> `POOL`. Never acquire `WORKER_GATE`
/// while holding `POOL`.
static POOL: LazyLock<Mutex<ServerPool>> = LazyLock::new(|| Mutex::new(ServerPool::default()));
static WORKER_GATE: LazyLock<(Mutex<bool>, Condvar)> =
    LazyLock::new(|| (Mutex::new(false), Condvar::new()));
static WATCHDOG: Once = Once::new();

struct GateGuard;

impl Drop for GateGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*WORKER_GATE;
        let mut busy = lock.lock().unwrap_or_else(|e| e.into_inner());
        *busy = false;
        cvar.notify_one();
    }
}

fn try_acquire_gate() -> Option<GateGuard> {
    let (lock, _) = &*WORKER_GATE;
    let mut busy = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *busy {
        None
    } else {
        *busy = true;
        Some(GateGuard)
    }
}

fn acquire_gate_until(deadline: Instant) -> Option<GateGuard> {
    let (lock, cvar) = &*WORKER_GATE;
    let mut busy = lock.lock().unwrap_or_else(|e| e.into_inner());
    while *busy {
        if !is_enabled() || POOL.lock().unwrap_or_else(|e| e.into_inner()).shutting_down {
            return None;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let (guard, _) = cvar
            .wait_timeout(busy, remaining)
            .unwrap_or_else(|e| e.into_inner());
        busy = guard;
    }
    if !is_enabled() || POOL.lock().unwrap_or_else(|e| e.into_inner()).shutting_down {
        return None;
    }
    *busy = true;
    Some(GateGuard)
}

/// Sends an immediate OS termination signal to `pid`. Must only be called while
/// holding `POOL` after removing `active_pid`, guaranteeing neither
/// `try_wait_with_pool` nor `RunningServer::drop` has reaped `pid` yet.
fn terminate_pid(pid: u32) {
    #[cfg(not(target_os = "windows"))]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        const SIGKILL: i32 = 9;
        if let Ok(raw_pid) = i32::try_from(pid)
            && raw_pid > 0
        {
            unsafe {
                kill(raw_pid, SIGKILL);
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
        unsafe {
            if let Ok(handle) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                let _ = TerminateProcess(handle, 1);
                let _ = CloseHandle(handle);
            }
        }
    }
}

fn idle_timeout() -> Duration {
    let secs = std::env::var("VOXFUSION_MODEL_IDLE_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

fn ensure_watchdog() {
    WATCHDOG.call_once(|| {
        std::thread::Builder::new()
            .name("cleanup-worker-watchdog".into())
            .spawn(|| loop {
                std::thread::sleep(WATCHDOG_INTERVAL);
                let evicted = {
                    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
                    if pool.shutting_down {
                        return;
                    }
                    let timeout = idle_timeout();
                    let expired = pool
                        .server
                        .as_ref()
                        .is_some_and(|s| s.last_used.elapsed() >= timeout);
                    if expired {
                        pool.epoch = pool.epoch.wrapping_add(1);
                        pool.active_pid = None;
                        pool.server.take()
                    } else {
                        None
                    }
                };
                if let Some(server) = evicted {
                    log::info!(target: "cleanup", "cleanup_worker_evicted reason=idle");
                    drop(server);
                }
            })
            .ok();
    });
}

/// Takes any idle server out of `POOL` or terminates an in-flight child's PID
/// immediately while holding `POOL`. Returns the taken idle server (if any)
/// for the caller to reap synchronously or on a background thread.
fn evict_locked(pool: &mut ServerPool, shutdown: bool) -> (Option<RunningServer>, bool) {
    if shutdown {
        pool.shutting_down = true;
    }
    pool.epoch = pool.epoch.wrapping_add(1);
    if let Some(server) = pool.server.take() {
        pool.active_pid = None;
        return (Some(server), true);
    }
    if let Some(pid) = pool.active_pid.take() {
        terminate_pid(pid);
        return (None, true);
    }
    (None, false)
}

/// Immediately stops any warm, starting, or in-flight `llama-server` worker.
pub fn evict(reason: &'static str) {
    let (evicted, had_worker) = {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        evict_locked(&mut pool, false)
    };
    if had_worker {
        log::info!(target: "cleanup", "cleanup_worker_evicted reason={reason}");
    }
    drop(evicted);
}

/// Evicts any warm `llama-server` holding `model_path` and waits under one
/// shared deadline until every exiting worker for `model_path` (idle, recently
/// toggled off, or idle-evicted) has been reaped so deleting the GGUF file
/// succeeds on Windows too. Returns an error if a lease still remains at the
/// deadline so callers do not try to unlink a mapped file.
pub fn evict_model(model_path: &Path, reason: &'static str) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let evicted = {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        if pool
            .server
            .as_ref()
            .is_some_and(|s| s.model_path == model_path)
        {
            pool.epoch = pool.epoch.wrapping_add(1);
            pool.active_pid = None;
            pool.server.take()
        } else {
            None
        }
    };
    if let Some(mut server) = evicted {
        log::info!(target: "cleanup", "cleanup_worker_evicted reason={reason}");
        server.kill_now();
        let _ = std::thread::Builder::new()
            .name("cleanup-reap".into())
            .spawn(move || drop(server));
    }

    let (lock, cvar) = &*LIVE_MODELS;
    let mut live = lock.lock().unwrap_or_else(|e| e.into_inner());
    while live.iter().any(|p| p == model_path) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            log::warn!(
                target: "cleanup",
                "cleanup_evict_model_wait_timeout path={}",
                model_path.display()
            );
            return Err(
                "Cleanup worker is still releasing the model file — please try removing it again."
                    .to_string(),
            );
        }
        let (guard, _) = cvar
            .wait_timeout(live, remaining)
            .unwrap_or_else(|e| e.into_inner());
        live = guard;
    }
    Ok(())
}

/// Prevents new `llama-server` processes from starting and kills any idle,
/// starting, or in-flight child so quitting never leaves an orphan behind.
pub fn begin_shutdown() {
    let (evicted, had_worker) = {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        evict_locked(&mut pool, true)
    };
    WORKER_GATE.1.notify_all();
    if had_worker {
        log::info!(target: "cleanup", "cleanup_worker_evicted reason=shutdown");
    }
    drop(evicted);
}

/// Pre-warms `llama-server` with the cleanup model on a background thread so
/// recording start or toggling cleanup on hides model load time.
pub fn warm_async() {
    if !is_enabled() || crate::memory::defer_warmup() {
        return;
    }
    let Some(binary) = resolve_binary() else {
        return;
    };
    let Some(model) = models::find_model(crate::backend::CLEANUP_MODEL_ID) else {
        return;
    };
    if !models::is_downloaded(model) {
        return;
    }
    let Ok(model_path) = models::model_path(model) else {
        return;
    };

    {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        if pool.shutting_down {
            return;
        }
        let mut existing = pool.server.take();
        let alive = existing
            .as_mut()
            .is_some_and(|s| s.model_path == model_path && s.is_alive_with_pool(&mut pool));
        if alive {
            pool.server = existing;
            return;
        }
        drop(pool);
        drop(existing);
    }

    let _ = std::thread::Builder::new()
        .name("cleanup-warmup".into())
        .spawn(move || {
            let Some(_gate) = try_acquire_gate() else {
                // Another cleanup or warmup is already running.
                return;
            };
            if !is_enabled() || crate::memory::defer_warmup() {
                return;
            }
            let Ok((_model, path, _guard)) = models::begin_cleanup() else {
                return;
            };
            let epoch = {
                let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
                if pool.shutting_down || !is_enabled() {
                    return;
                }
                let mut existing = pool.server.take();
                let alive = existing
                    .as_mut()
                    .is_some_and(|s| s.model_path == path && s.is_alive_with_pool(&mut pool));
                if alive {
                    pool.server = existing;
                    return;
                }
                let epoch = pool.epoch;
                drop(pool);
                drop(existing);
                epoch
            };
            let t0 = Instant::now();
            let deadline = t0 + WARMUP_STARTUP_TIMEOUT;
            #[cfg(unix)]
            let attempts = 1;
            #[cfg(not(unix))]
            let attempts = 2;
            match spawn_server(&binary, &path, epoch, deadline, attempts) {
                Ok(server) => {
                    let load_ms = t0.elapsed().as_millis() as u64;
                    ensure_watchdog();
                    let discard = {
                        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
                        if pool.shutting_down || !is_enabled() || pool.epoch != epoch {
                            Some(server)
                        } else {
                            let old = pool.server.replace(server);
                            log::info!(
                                target: "cleanup",
                                "cleanup_worker_warmed load_ms={load_ms}"
                            );
                            old
                        }
                    };
                    drop(discard);
                }
                Err(error) => {
                    log::warn!(target: "cleanup", "cleanup_warmup_failed error={error}");
                }
            }
        });
}

enum HealthError {
    Exited(String),
    TimedOut(String),
    Aborted(String),
}

fn spawn_server(
    binary: &Path,
    model_path: &Path,
    expected_epoch: u64,
    deadline: Instant,
    max_attempts: usize,
) -> Result<RunningServer, String> {
    let threads = whisper::optimal_thread_count();
    let mut last_error = String::new();

    for attempt in 0..max_attempts.max(1) {
        if !is_epoch_active(expected_epoch) {
            return Err("Cleanup aborted".to_string());
        }
        if crate::memory::pressure().elevated() {
            return Err("Skipping text cleanup due to memory pressure".into());
        }
        if Instant::now() >= deadline {
            return Err("Timed out before starting llama-server".to_string());
        }

        #[cfg(unix)]
        let endpoint = create_unix_endpoint()?;
        #[cfg(not(unix))]
        let endpoint = create_tcp_endpoint()?;

        let api_key = uuid::Uuid::new_v4().simple().to_string();

        let mut cmd = Command::new(binary);
        if let Some(dir) = binary.parent() {
            cmd.current_dir(dir);
        }
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.env("LLAMA_API_KEY", &api_key)
            .arg("-m")
            .arg(model_path);

        match &endpoint {
            #[cfg(unix)]
            ServerEndpoint::Unix { socket_path, .. } => {
                cmd.arg("--host").arg(socket_path);
            }
            #[cfg(not(unix))]
            ServerEndpoint::Tcp { port } => {
                cmd.arg("--host")
                    .arg("127.0.0.1")
                    .arg("--port")
                    .arg(port.to_string());
            }
        }

        cmd.arg("-c")
            .arg("4096")
            .arg("-t")
            .arg(threads.to_string())
            .arg("-ngl")
            .arg("99")
            .arg("-np")
            .arg("1")
            .arg("--no-webui")
            .arg("--log-disable")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let live_lease = LiveModelLease::acquire(model_path);

        // Hold POOL across `cmd.spawn()` (~0.5 ms) and `active_pid` registration
        // so `begin_shutdown()` / `evict()` can never miss a newly spawned child.
        let mut server = {
            let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
            if pool.shutting_down || !is_enabled() || pool.epoch != expected_epoch {
                endpoint.cleanup_files();
                return Err("Cleanup aborted".to_string());
            }
            let child = match cmd.spawn() {
                Ok(child) => child,
                Err(e) => {
                    endpoint.cleanup_files();
                    return Err(format!(
                        "Failed to launch llama-server ({}): {e}",
                        binary.display()
                    ));
                }
            };
            let pid = child.id();
            pool.active_pid = Some(pid);
            RunningServer {
                child,
                pid,
                endpoint,
                api_key,
                model_path: model_path.to_path_buf(),
                last_used: Instant::now(),
                reaped: false,
                _live_lease: live_lease,
            }
        };

        match wait_for_health(&mut server, expected_epoch, deadline) {
            Ok(()) => {
                server.last_used = Instant::now();
                return Ok(server);
            }
            Err(HealthError::Exited(err)) => {
                drop(server);
                last_error = err;
                if attempt + 1 < max_attempts
                    && is_epoch_active(expected_epoch)
                    && Instant::now() < deadline
                {
                    log::warn!(
                        target: "cleanup",
                        "llama_server_start_retry error={last_error}"
                    );
                    continue;
                }
                return Err(last_error);
            }
            Err(HealthError::TimedOut(err) | HealthError::Aborted(err)) => {
                drop(server);
                return Err(err);
            }
        }
    }

    Err(last_error)
}

fn wait_for_health(
    server: &mut RunningServer,
    expected_epoch: u64,
    deadline: Instant,
) -> Result<(), HealthError> {
    loop {
        if !is_epoch_active(expected_epoch) {
            return Err(HealthError::Aborted("Cleanup aborted".to_string()));
        }
        if let Ok(Some(status)) = server.try_wait() {
            return Err(HealthError::Exited(format!(
                "llama-server exited early with status {status}"
            )));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(HealthError::TimedOut(
                "Timed out waiting for llama-server to load the cleanup model".to_string(),
            ));
        }
        let poll_deadline = (now + Duration::from_secs(1)).min(deadline);
        if let Ok((status_code, _)) = http_request(
            &server.endpoint,
            server.pid,
            &server.api_key,
            "GET",
            "/health",
            None,
            poll_deadline,
        ) && status_code == 200
        {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(HealthError::TimedOut(
                "Timed out waiting for llama-server to load the cleanup model".to_string(),
            ));
        }
        std::thread::sleep(HEALTH_POLL_INTERVAL.min(remaining));
    }
}

#[derive(Serialize)]
struct CompletionRequest<'a> {
    prompt: &'a str,
    temperature: f32,
    n_predict: usize,
    cache_prompt: bool,
}

#[derive(Deserialize)]
struct CompletionResponse {
    content: String,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    stop: Option<bool>,
    #[serde(default)]
    stop_type: Option<String>,
}

enum CompletionError {
    /// Socket/connection failure — worker may have died between dictations.
    Transport(String),
    /// Deadline expired — do not respawn/retry.
    TimedOut(String),
    /// Server responded cleanly, but output was truncated, limited, or invalid.
    Incomplete(String),
}

impl CompletionError {
    fn message(&self) -> &str {
        match self {
            CompletionError::Transport(m)
            | CompletionError::TimedOut(m)
            | CompletionError::Incomplete(m) => m,
        }
    }
}

/// Runs `spokenly/cleanup-1` on `raw_text` using the warm `llama-server` worker
/// within a single overall wall-clock budget ([`CLEANUP_BUDGET`]).
pub fn clean_text(
    model_path: &Path,
    app_name: Option<&str>,
    domain: Option<&str>,
    style_key: &str,
    raw_text: &str,
) -> Result<CleanupOutcome, String> {
    if !is_enabled() {
        return Err("Text cleanup is disabled".to_string());
    }
    let trimmed_raw = raw_text.trim();
    if trimmed_raw.is_empty() {
        let epoch = POOL.lock().unwrap_or_else(|e| e.into_inner()).epoch;
        return Ok(CleanupOutcome {
            text: String::new(),
            warm: true,
            load_ms: 0,
            infer_ms: 0,
            epoch,
        });
    }

    let binary = resolve_binary().ok_or_else(|| "llama-server binary not found".to_string())?;
    let deadline = Instant::now() + CLEANUP_BUDGET;

    let Some(_gate) = acquire_gate_until(deadline) else {
        return Err(if is_enabled() {
            "Timed out waiting for cleanup worker".to_string()
        } else {
            "Text cleanup is disabled".to_string()
        });
    };
    if !is_enabled() {
        return Err("Text cleanup is disabled".to_string());
    }

    let (server, warm, load_ms, epoch) = checkout_or_spawn(&binary, model_path, deadline)?;
    let infer_start = Instant::now();

    let result = clean_chunks(
        server,
        &binary,
        model_path,
        epoch,
        deadline,
        app_name,
        domain,
        style_key,
        trimmed_raw,
    );
    let infer_ms = infer_start.elapsed().as_millis() as u64;

    match result {
        Ok((cleaned, active_server)) => {
            if !return_server(active_server, epoch) {
                return Err("Cleanup canceled".to_string());
            }
            Ok(CleanupOutcome {
                text: cleaned,
                warm,
                load_ms,
                infer_ms,
                epoch,
            })
        }
        Err((error, reusable_server)) => {
            if let Some(server) = reusable_server {
                let _ = return_server(server, epoch);
            }
            Err(error)
        }
    }
}

fn checkout_or_spawn(
    binary: &Path,
    model_path: &Path,
    deadline: Instant,
) -> Result<(RunningServer, bool, u64, u64), String> {
    let (existing, epoch) = {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        if pool.shutting_down || !is_enabled() {
            return Err("Cleanup aborted".to_string());
        }
        let server = pool.server.take();
        (server, pool.epoch)
    };

    if let Some(mut server) = existing {
        if server.model_path == model_path && server.is_alive() {
            return Ok((server, true, 0, epoch));
        }
        drop(server);
    }

    let t0 = Instant::now();
    #[cfg(unix)]
    let attempts = 1;
    #[cfg(not(unix))]
    let attempts = 2;
    let server = spawn_server(binary, model_path, epoch, deadline, attempts)?;
    let load_ms = t0.elapsed().as_millis() as u64;
    ensure_watchdog();
    Ok((server, false, load_ms, epoch))
}

/// Returns `server` to the warm pool iff the epoch is still active and the app
/// is neither disabled nor shutting down; otherwise drops `server` and returns
/// `false` so callers discard any canceled result.
fn return_server(mut server: RunningServer, checked_out_epoch: u64) -> bool {
    server.last_used = Instant::now();
    let (discard, still_valid) = {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        if pool.shutting_down || !is_enabled() || pool.epoch != checked_out_epoch {
            (Some(server), false)
        } else {
            (pool.server.replace(server), true)
        }
    };
    drop(discard);
    still_valid
}

#[allow(clippy::too_many_arguments)]
fn clean_chunks(
    mut server: RunningServer,
    binary: &Path,
    model_path: &Path,
    epoch: u64,
    deadline: Instant,
    app_name: Option<&str>,
    domain: Option<&str>,
    style_key: &str,
    raw_text: &str,
) -> Result<(String, RunningServer), (String, Option<RunningServer>)> {
    let chunks = split_chunks(raw_text, MAX_CHUNK_CHARS);
    let mut cleaned_parts = Vec::with_capacity(chunks.len());
    // At most one respawn + retry across the entire dictation request.
    let mut retried = false;

    for chunk in &chunks {
        if !is_epoch_active(epoch) {
            drop(server);
            return Err(("Cleanup aborted".to_string(), None));
        }
        if Instant::now() >= deadline {
            drop(server);
            return Err(("Cleanup timed out".to_string(), None));
        }

        let prompt = build_prompt(app_name, domain, style_key, chunk);
        let n_predict = (chunk.chars().count().saturating_mul(2)).clamp(128, 2048);

        let response = match request_completion(&server, &prompt, n_predict, deadline) {
            Ok(text) => text,
            Err(CompletionError::Incomplete(err)) => {
                // Server responded cleanly; keep it warm for future dictations
                // and fall back to the raw transcript for this one.
                return Err((err, Some(server)));
            }
            Err(CompletionError::TimedOut(err)) => {
                // Kill the wedged server and return raw text without retrying.
                drop(server);
                return Err((err, None));
            }
            Err(CompletionError::Transport(first_err)) => {
                // Allow at most one respawn across the whole request, and only
                // when the worker actually died with time still remaining.
                let worker_dead = !server.is_alive();
                drop(server);
                if retried || !worker_dead || !is_epoch_active(epoch) || Instant::now() >= deadline
                {
                    return Err((first_err, None));
                }
                retried = true;
                match spawn_server(binary, model_path, epoch, deadline, 1) {
                    Ok(fresh) => {
                        server = fresh;
                        match request_completion(&server, &prompt, n_predict, deadline) {
                            Ok(text) => text,
                            Err(CompletionError::Incomplete(second_err)) => {
                                return Err((second_err, Some(server)));
                            }
                            Err(second_err) => {
                                drop(server);
                                return Err((
                                    format!(
                                        "Cleanup request failed after retry: {} (first: {first_err})",
                                        second_err.message()
                                    ),
                                    None,
                                ));
                            }
                        }
                    }
                    Err(spawn_err) => {
                        return Err((
                            format!(
                                "Cleanup request failed ({first_err}) and respawn failed ({spawn_err})"
                            ),
                            None,
                        ));
                    }
                }
            }
        };

        let cleaned = response.trim();
        if cleaned.is_empty() {
            return Err((
                "Cleanup model returned empty output".to_string(),
                Some(server),
            ));
        }

        // Guard against runaway repetition/hallucination.
        let max_reasonable = chunk.chars().count().saturating_mul(2).saturating_add(128);
        if cleaned.chars().count() > max_reasonable {
            return Err((
                "Cleanup output exceeded safe length bound".to_string(),
                Some(server),
            ));
        }

        cleaned_parts.push(cleaned.to_string());
    }

    Ok((cleaned_parts.join(" "), server))
}

fn request_completion(
    server: &RunningServer,
    prompt: &str,
    n_predict: usize,
    deadline: Instant,
) -> Result<String, CompletionError> {
    let payload = serde_json::to_vec(&CompletionRequest {
        prompt,
        temperature: 0.0,
        n_predict,
        cache_prompt: true,
    })
    .map_err(|e| CompletionError::Incomplete(format!("Encode completion request: {e}")))?;

    let (status, body) = match http_request(
        &server.endpoint,
        server.pid,
        &server.api_key,
        "POST",
        "/completion",
        Some(&payload),
        deadline,
    ) {
        Ok(res) => res,
        Err(HttpError::TimedOut(msg)) => return Err(CompletionError::TimedOut(msg)),
        Err(HttpError::Transport(msg)) => return Err(CompletionError::Transport(msg)),
    };
    if status != 200 {
        let preview = String::from_utf8_lossy(&body);
        return Err(CompletionError::Incomplete(format!(
            "llama-server returned HTTP {status}: {preview}"
        )));
    }
    let parsed: CompletionResponse = serde_json::from_slice(&body)
        .map_err(|e| CompletionError::Incomplete(format!("Decode completion response: {e}")))?;

    // Reject partial responses so an output token limit or prompt truncation
    // never silently clips a dictation.
    if parsed.truncated
        || parsed.stop == Some(false)
        || parsed
            .stop_type
            .as_deref()
            .is_some_and(|st| st != "eos" && st != "word")
    {
        return Err(CompletionError::Incomplete(format!(
            "Cleanup output incomplete (truncated={}, stop={:?}, stop_type={:?})",
            parsed.truncated, parsed.stop, parsed.stop_type
        )));
    }

    Ok(parsed.content)
}

// ---------------------------------------------------------------------------
// Minimal peer-verified local HTTP/1.1 client (zero extra dependencies)
// ---------------------------------------------------------------------------

enum HttpError {
    TimedOut(String),
    Transport(String),
}

fn is_timeout_io(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    )
}

/// Verifies at the OS kernel level that the connected Unix socket peer is our
/// exact spawned `llama-server` child process.
#[cfg(unix)]
fn verify_unix_peer_pid(stream: &UnixStream, expected_pid: u32) -> Result<(), HttpError> {
    use std::ffi::{c_int, c_void};
    use std::os::fd::AsRawFd as _;

    unsafe extern "C" {
        fn getsockopt(
            socket: c_int,
            level: c_int,
            option_name: c_int,
            option_value: *mut c_void,
            option_len: *mut u32,
        ) -> c_int;
    }

    #[cfg(target_os = "macos")]
    let peer_pid = {
        const SOL_LOCAL: c_int = 0;
        const LOCAL_PEERPID: c_int = 0x002;
        let mut pid: i32 = 0;
        let mut len = std::mem::size_of::<i32>() as u32;
        let rc = unsafe {
            getsockopt(
                stream.as_raw_fd(),
                SOL_LOCAL,
                LOCAL_PEERPID,
                (&mut pid as *mut i32).cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(HttpError::Transport(
                "Failed to verify cleanup server peer PID".to_string(),
            ));
        }
        pid
    };

    #[cfg(target_os = "linux")]
    let peer_pid = {
        const SOL_SOCKET: c_int = 1;
        const SO_PEERCRED: c_int = 17;
        #[repr(C)]
        struct UCred {
            pid: i32,
            uid: u32,
            gid: u32,
        }
        let mut cred = UCred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<UCred>() as u32;
        let rc = unsafe {
            getsockopt(
                stream.as_raw_fd(),
                SOL_SOCKET,
                SO_PEERCRED,
                (&mut cred as *mut UCred).cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(HttpError::Transport(
                "Failed to verify cleanup server peer PID".to_string(),
            ));
        }
        cred.pid
    };

    if u32::try_from(peer_pid).ok() != Some(expected_pid) {
        return Err(HttpError::Transport(format!(
            "Cleanup socket peer PID mismatch (got {peer_pid}, expected {expected_pid})"
        )));
    }
    Ok(())
}

/// Verifies via Windows's `GetExtendedTcpTable(TCP_TABLE_OWNER_PID_CONNECTIONS)`
/// that the established loopback connection `(127.0.0.1:server_port <-> 127.0.0.1:client_port)`
/// is owned on the server side by `expected_pid` before sending the API key or
/// dictation text.
#[cfg(target_os = "windows")]
fn verify_tcp_peer_pid(
    stream: &TcpStream,
    server_port: u16,
    expected_pid: u32,
) -> Result<(), HttpError> {
    const AF_INET: u32 = 2;
    const TCP_TABLE_OWNER_PID_CONNECTIONS: u32 = 4;
    const MIB_TCP_STATE_ESTAB: u32 = 5;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const NO_ERROR: u32 = 0;

    let client_port = stream
        .local_addr()
        .map_err(|e| HttpError::Transport(format!("read local TCP addr: {e}")))?
        .port();

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcpRowOwnerPid {
        dw_state: u32,
        dw_local_addr: u32,
        dw_local_port: u32,
        dw_remote_addr: u32,
        dw_remote_port: u32,
        dw_owning_pid: u32,
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetExtendedTcpTable(
            p_tcp_table: *mut u8,
            pdw_size: *mut u32,
            b_order: i32,
            ul_af: u32,
            table_class: u32,
            reserved: u32,
        ) -> u32;
    }

    let mut size: u32 = 0;
    let mut buf = Vec::new();
    let mut rc = ERROR_INSUFFICIENT_BUFFER;
    for _ in 0..3 {
        let ptr = if buf.is_empty() {
            std::ptr::null_mut()
        } else {
            buf.as_mut_ptr()
        };
        rc = unsafe {
            GetExtendedTcpTable(
                ptr,
                &mut size,
                0,
                AF_INET,
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        if rc == NO_ERROR {
            break;
        }
        if rc != ERROR_INSUFFICIENT_BUFFER {
            return Err(HttpError::Transport(format!(
                "GetExtendedTcpTable failed: {rc}"
            )));
        }
        buf.resize(size as usize, 0);
    }
    if rc != NO_ERROR || buf.len() < 4 {
        return Err(HttpError::Transport(format!(
            "GetExtendedTcpTable failed: {rc}"
        )));
    }

    let count = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let row_size = std::mem::size_of::<MibTcpRowOwnerPid>();
    let loopback_be = u32::from_ne_bytes([127, 0, 0, 1]);

    for idx in 0..count {
        let offset = 4 + idx * row_size;
        if offset + row_size > buf.len() {
            break;
        }
        let row = unsafe {
            std::ptr::read_unaligned(buf.as_ptr().add(offset).cast::<MibTcpRowOwnerPid>())
        };
        let local_port = u16::from_be((row.dw_local_port & 0xFFFF) as u16);
        let remote_port = u16::from_be((row.dw_remote_port & 0xFFFF) as u16);
        if row.dw_state == MIB_TCP_STATE_ESTAB
            && row.dw_local_addr == loopback_be
            && local_port == server_port
            && row.dw_remote_addr == loopback_be
            && remote_port == client_port
            && row.dw_owning_pid == expected_pid
        {
            return Ok(());
        }
    }

    Err(HttpError::Transport(format!(
        "Established loopback connection to 127.0.0.1:{server_port} is not owned by cleanup server PID {expected_pid}"
    )))
}

fn http_request(
    endpoint: &ServerEndpoint,
    expected_pid: u32,
    api_key: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    deadline: Instant,
) -> Result<(u16, Vec<u8>), HttpError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(HttpError::TimedOut("Cleanup deadline exceeded".to_string()));
    }

    #[cfg(unix)]
    let (mut stream, host_header) = {
        let ServerEndpoint::Unix { socket_path, .. } = endpoint;
        let stream = UnixStream::connect(socket_path)
            .map_err(|e| HttpError::Transport(format!("connect cleanup socket: {e}")))?;
        verify_unix_peer_pid(&stream, expected_pid)?;
        (stream, "localhost".to_string())
    };

    #[cfg(not(unix))]
    let (mut stream, host_header) = {
        let ServerEndpoint::Tcp { port } = *endpoint;
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        let stream =
            TcpStream::connect_timeout(&addr, remaining.min(MAX_CONNECT_TIMEOUT)).map_err(|e| {
                if is_timeout_io(&e) {
                    HttpError::TimedOut(format!("connect 127.0.0.1:{port} timed out"))
                } else {
                    HttpError::Transport(format!("connect 127.0.0.1:{port}: {e}"))
                }
            })?;
        // Verify that our established connection's server endpoint belongs to
        // our spawned child PID before transmitting the API key or transcript.
        #[cfg(target_os = "windows")]
        verify_tcp_peer_pid(&stream, port, expected_pid)?;
        (stream, format!("127.0.0.1:{port}"))
    };

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(HttpError::TimedOut("Cleanup deadline exceeded".to_string()));
    }
    let _ = stream.set_write_timeout(Some(remaining));

    let body_bytes = body.unwrap_or(&[]);
    let mut header = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nAuthorization: Bearer {api_key}\r\nConnection: close\r\n"
    );
    if body.is_some() {
        header.push_str("Content-Type: application/json\r\n");
        header.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    header.push_str("\r\n");

    let map_io = |label: &str, e: std::io::Error| {
        if is_timeout_io(&e) || Instant::now() >= deadline {
            HttpError::TimedOut(format!("{label}: timed out"))
        } else {
            HttpError::Transport(format!("{label}: {e}"))
        }
    };

    stream
        .write_all(header.as_bytes())
        .map_err(|e| map_io("write request header", e))?;
    if !body_bytes.is_empty() {
        stream
            .write_all(body_bytes)
            .map_err(|e| map_io("write request body", e))?;
    }
    stream.flush().map_err(|e| map_io("flush request", e))?;

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(HttpError::TimedOut("read response: timed out".to_string()));
        }
        let _ = stream.set_read_timeout(Some(remaining));
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if raw.len() + n > MAX_RESPONSE_BYTES {
                    return Err(HttpError::Transport(
                        "HTTP response exceeded size limit".to_string(),
                    ));
                }
                raw.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(map_io("read response", e)),
        }
    }

    parse_http_response(&raw).map_err(HttpError::Transport)
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "Malformed HTTP response: missing header terminator".to_string())?;
    let head = std::str::from_utf8(&raw[..header_end])
        .map_err(|e| format!("Invalid UTF-8 in HTTP headers: {e}"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "Empty HTTP status line".to_string())?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("Invalid HTTP status line: {status_line}"))?;

    let mut chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }

    let body_slice = &raw[header_end + 4..];
    let body = if chunked {
        decode_chunked(body_slice)?
    } else {
        body_slice.to_vec()
    };
    Ok((status, body))
}

fn decode_chunked(mut input: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line_end = input
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "Malformed chunked response".to_string())?;
        let size_str = std::str::from_utf8(&input[..line_end])
            .map_err(|e| format!("Invalid chunk size: {e}"))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|e| format!("Invalid hex chunk size '{size_str}': {e}"))?;
        input = &input[line_end + 2..];
        if size == 0 {
            break;
        }
        if input.len() < size + 2 {
            return Err("Truncated chunked response".to_string());
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size + 2..];
    }
    Ok(out)
}
