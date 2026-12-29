//! Persistent, pipe-isolated worker process for speech-to-text inference.
//!
//! Keeping a model warm eliminates per-dictation reload latency (444–526 ms on
//! Whisper, ~440 ms on Parakeet) and the first-run Metal shader compile freeze.
//! Running inference inside a dedicated child (`voxfusion-app --engine-worker`)
//! rather than inside the GUI process gives three guarantees:
//!
//! 1. **100% dirty Metal RAM reclamation:** macOS `footprint` shows warm Metal
//!    models hold 900 MB–2.0 GB of dirty `phys_footprint`. Exiting the worker
//!    on idle, memory pressure, sleep, model switch, or model removal hands
//!    every page back to the OS immediately.
//! 2. **Zero `ggml` symbol clashes:** a Parakeet worker only `dlopen`s
//!    `libcrispasr.1.dylib` and never touches `whisper-sys`, while a Whisper
//!    worker only uses `whisper-sys` and never loads `libcrispasr`.
//! 3. **Crash & security isolation:** communicates over private stdin/stdout
//!    pipes (no localhost port), exits immediately on parent EOF (never
//!    orphaned), and transparently respawns if a backend aborts.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Condvar, LazyLock, Mutex, Once};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::models::{self, Engine};
use super::parakeet;
use super::tinyasr::TinyAsr;
use super::whisper;
use crate::memory;

pub const ENGINE_WORKER_FLAG: &str = "--engine-worker";

/// How long an idle worker stays warm before exiting to free Metal RAM.
/// Can be overridden with `VOXFUSION_MODEL_IDLE_SECS` for testing.
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 120;
const WATCHDOG_INTERVAL: Duration = Duration::from_secs(15);

/// Maximum framed payload accepted over the worker pipe (256 MB ≈ ~66 minutes
/// of 16 kHz mono f32 audio).
const MAX_PCM_SAMPLES: usize = 64 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WorkerEngine {
    Whisper,
    Parakeet,
    Qwen3,
    TinyAsr,
}

impl WorkerEngine {
    fn from_engine(engine: Engine) -> Option<Self> {
        match engine {
            Engine::Whisper => Some(WorkerEngine::Whisper),
            Engine::Parakeet => Some(WorkerEngine::Parakeet),
            Engine::Qwen3 => Some(WorkerEngine::Qwen3),
            Engine::TinyAsr(_) => Some(WorkerEngine::TinyAsr),
            Engine::Llama => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WorkerRequest {
    Warm {
        engine: WorkerEngine,
        model_path: String,
        lib_path: Option<String>,
        threads: i32,
    },
    TranscribeParakeet {
        model_path: String,
        lib_path: String,
        threads: i32,
        hotwords: Option<String>,
    },
    TranscribeQwen3 {
        model_path: String,
        lib_path: String,
        threads: i32,
        hotwords: Option<String>,
    },
    TranscribeTinyAsr {
        model_path: String,
        threads: i32,
        languages: Vec<String>,
        dictionary: Option<String>,
    },
    TranscribeWhisper {
        model_path: String,
        threads: i32,
        style_key: String,
        dictionary: Option<String>,
    },
    Shutdown,
}

#[derive(Debug, Serialize, Deserialize)]
struct WorkerResponse {
    ok: bool,
    #[serde(default)]
    text: String,
    #[serde(default)]
    detected_lang: Option<String>,
    #[serde(default)]
    error: String,
    #[serde(default)]
    warm: bool,
    #[serde(default)]
    load_ms: u64,
    #[serde(default)]
    infer_ms: u64,
}

pub struct WorkerInference {
    pub text: String,
    pub detected_lang: Option<String>,
    pub warm: bool,
    pub load_ms: u64,
    pub infer_ms: u64,
}

// ---------------------------------------------------------------------------
// Pipe framing helpers
// ---------------------------------------------------------------------------

fn write_frame<W: Write>(
    writer: &mut W,
    header: &impl Serialize,
    pcm: &[f32],
) -> Result<(), String> {
    let hdr_bytes = serde_json::to_vec(header).map_err(|e| format!("encode header: {e}"))?;
    let hdr_len = u32::try_from(hdr_bytes.len()).map_err(|_| "header too large".to_string())?;
    let pcm_len = u32::try_from(pcm.len()).map_err(|_| "audio too large".to_string())?;

    writer
        .write_all(&hdr_len.to_le_bytes())
        .map_err(|e| format!("write header len: {e}"))?;
    writer
        .write_all(&hdr_bytes)
        .map_err(|e| format!("write header: {e}"))?;
    writer
        .write_all(&pcm_len.to_le_bytes())
        .map_err(|e| format!("write pcm len: {e}"))?;

    if !pcm.is_empty() {
        // SAFETY: `f32` is plain data with no padding; both parent and child
        // are the exact same binary on the same machine.
        let bytes =
            unsafe { std::slice::from_raw_parts(pcm.as_ptr().cast::<u8>(), std::mem::size_of_val(pcm)) };
        writer
            .write_all(bytes)
            .map_err(|e| format!("write pcm: {e}"))?;
    }

    writer.flush().map_err(|e| format!("flush pipe: {e}"))
}

fn read_request<R: Read>(reader: &mut R) -> Result<Option<(WorkerRequest, Vec<f32>)>, String> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(format!("read header len: {e}")),
    }
    let hdr_len = u32::from_le_bytes(len_buf) as usize;
    if hdr_len == 0 || hdr_len > MAX_HEADER_BYTES {
        return Err(format!("invalid header length: {hdr_len}"));
    }
    let mut hdr_bytes = vec![0u8; hdr_len];
    reader
        .read_exact(&mut hdr_bytes)
        .map_err(|e| format!("read header: {e}"))?;
    let req: WorkerRequest =
        serde_json::from_slice(&hdr_bytes).map_err(|e| format!("decode header: {e}"))?;

    reader
        .read_exact(&mut len_buf)
        .map_err(|e| format!("read pcm len: {e}"))?;
    let n_samples = u32::from_le_bytes(len_buf) as usize;
    if n_samples > MAX_PCM_SAMPLES {
        return Err(format!("audio sample count too large: {n_samples}"));
    }
    let mut pcm = vec![0.0f32; n_samples];
    if n_samples > 0 {
        // SAFETY: `pcm` owns `n_samples * 4` writable bytes on the same host.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(pcm.as_mut_ptr().cast::<u8>(), n_samples * 4)
        };
        reader
            .read_exact(bytes)
            .map_err(|e| format!("read pcm: {e}"))?;
    }

    Ok(Some((req, pcm)))
}

fn write_response<W: Write>(writer: &mut W, resp: &WorkerResponse) -> Result<(), String> {
    let payload = serde_json::to_vec(resp).map_err(|e| format!("encode response: {e}"))?;
    let len = u32::try_from(payload.len()).map_err(|_| "response too large".to_string())?;
    writer
        .write_all(&len.to_le_bytes())
        .map_err(|e| format!("write resp len: {e}"))?;
    writer
        .write_all(&payload)
        .map_err(|e| format!("write resp: {e}"))?;
    writer.flush().map_err(|e| format!("flush resp: {e}"))
}

fn read_response<R: Read>(reader: &mut R) -> Result<WorkerResponse, String> {
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .map_err(|e| format!("read resp len: {e}"))?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_HEADER_BYTES {
        return Err(format!("invalid response length: {len}"));
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .map_err(|e| format!("read resp: {e}"))?;
    serde_json::from_slice(&buf).map_err(|e| format!("decode resp: {e}"))
}

// ---------------------------------------------------------------------------
// Parent-side worker manager
// ---------------------------------------------------------------------------

struct RunningWorker {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    /// Returns the ggml assertion that aborted the worker, if any.
    abort_message: Option<JoinHandle<Option<String>>>,
    engine: WorkerEngine,
    model_path: PathBuf,
    last_used: Instant,
}

impl RunningWorker {
    /// Says how a worker that closed its pipe without replying ended. `None`
    /// if it is still running.
    fn crash_reason(&mut self) -> Option<String> {
        let deadline = Instant::now() + Duration::from_millis(250);
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(15));
                }
                _ => return None,
            }
        };
        let abort_message = self.abort_message.take().and_then(|t| t.join().ok()?);
        let detail = abort_message.map(|m| format!(": {m}")).unwrap_or_default();
        Some(format!("{:?} engine stopped ({status}){detail}", self.engine))
    }

    fn shutdown(mut self) {
        let _ = write_frame(&mut self.stdin, &WorkerRequest::Shutdown, &[]);
        drop(self.stdin);
        drop(self.stdout);
        // Wait briefly for a clean exit; force-kill if stuck in Metal teardown.
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(15));
                }
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
            }
        }
    }
}

struct ActiveWorker {
    /// OS PID of the currently running child once spawned; `None` while the
    /// slot is reserved before spawn completes. A child is never waited/reaped
    /// while its PID is published here.
    pid: Option<u32>,
    model_path: PathBuf,
    /// Remember a critical interruption even if killing the child clears it.
    interrupted: bool,
}

#[derive(Default)]
struct PoolState {
    /// Warm idle worker ready for immediate reuse (mutually exclusive with `in_flight`).
    idle: Option<RunningWorker>,
    /// Worker currently checked out for blocking pipe I/O or spawning.
    /// `POOL` is NEVER held across pipe I/O or `child.wait()`.
    in_flight: Option<ActiveWorker>,
    /// Model paths whose workers are currently shutting down, so `evict_model`
    /// waits until the target file's child has exited without waiting on
    /// unrelated models.
    closing_models: Vec<PathBuf>,
    shutting_down: bool,
    pending_evict: bool,
}

static POOL: LazyLock<(Mutex<PoolState>, Condvar)> =
    LazyLock::new(|| (Mutex::new(PoolState::default()), Condvar::new()));
static WATCHDOG_STARTED: Once = Once::new();

fn is_shutting_down() -> bool {
    POOL.0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .shutting_down
}

fn shutdown_and_untrack(worker: RunningWorker) {
    let model_path = worker.model_path.clone();
    worker.shutdown();
    let mut state = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = state.closing_models.iter().position(|p| p == &model_path) {
        state.closing_models.swap_remove(pos);
    }
    POOL.1.notify_all();
}

#[cfg(unix)]
fn force_kill_pid(pid: u32) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    if pid > 0
        && let Ok(pid_i32) = i32::try_from(pid)
    {
        unsafe {
            kill(pid_i32, 9 /* SIGKILL */);
        }
    }
}

#[cfg(not(unix))]
fn force_kill_pid(_pid: u32) {}

fn idle_timeout() -> Duration {
    std::env::var("VOXFUSION_MODEL_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS))
}

/// Recognizes what ggml prints when it aborts, `<source path>:<line>: <reason>`.
fn ggml_abort_message(line: &str) -> Option<String> {
    let (path, rest) = line.split_once(':')?;
    let (number, _) = rest.split_once(": ")?;
    let start = path.find("/ggml/src/")?;
    (path.starts_with('/') && !path.contains(' ') && number.parse::<u32>().is_ok())
        .then(|| line[start..].trim().to_string())
}

/// Drains the worker's stderr. Only ggml's reason for aborting is kept: the
/// engines may print what was said.
fn watch_stderr(stderr: ChildStderr) -> Option<JoinHandle<Option<String>>> {
    std::thread::Builder::new()
        .name("engine-worker-stderr".into())
        .spawn(move || {
            let mut reader = std::io::BufReader::new(stderr);
            let mut line = Vec::new();
            let mut abort_message = None;
            while matches!(reader.read_until(b'\n', &mut line), Ok(n) if n > 0) {
                let text = String::from_utf8_lossy(&line);
                if abort_message.is_none() {
                    abort_message = ggml_abort_message(&text);
                }
                line.clear();
            }
            abort_message
        })
        .ok()
}

fn ensure_watchdog() {
    WATCHDOG_STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("engine-worker-watchdog".into())
            .spawn(|| loop {
                std::thread::sleep(WATCHDOG_INTERVAL);
                let timeout = idle_timeout();
                let expired = {
                    let mut state = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
                    if state.shutting_down {
                        return;
                    }
                    if state.in_flight.is_none()
                        && state
                            .idle
                            .as_ref()
                            .is_some_and(|w| w.last_used.elapsed() >= timeout)
                    {
                        let worker = state.idle.take().expect("checked");
                        state.closing_models.push(worker.model_path.clone());
                        Some(worker)
                    } else {
                        None
                    }
                };
                if let Some(worker) = expired {
                    log::info!(
                        target: "engine",
                        "engine_worker_evicted reason=idle idle_secs={}",
                        timeout.as_secs()
                    );
                    shutdown_and_untrack(worker);
                }
            });
    });
}

/// Evicts any warm worker process so its dirty Metal RAM and open model file
/// descriptors are immediately released back to macOS. Never blocks waiting on
/// a long-running or hung transcription during shutdown, memory pressure, or
/// sleep.
pub fn evict(reason: &str) {
    let shutdown = matches!(reason, "shutdown" | "app_quit");
    let critical = reason == "memory_critical";
    let (idle_worker, force_killed_pid, deferred) = {
        let mut state = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
        if shutdown {
            state.shutting_down = true;
        }
        let idle_worker = state.idle.take();
        if let Some(ref w) = idle_worker {
            state.closing_models.push(w.model_path.clone());
        }
        let mut force_killed_pid = None;
        let mut deferred = false;
        if let Some(active) = state.in_flight.as_mut() {
            active.interrupted |= critical;
            if shutdown || critical {
                if let Some(pid) = active.pid {
                    // Holding `POOL.0` guarantees the in-flight owner has not
                    // cleared `in_flight` and therefore has not called `wait()`
                    // or `try_wait()` on this child yet, so `pid` cannot have
                    // been reaped or reused by the OS.
                    force_kill_pid(pid);
                    force_killed_pid = Some(pid);
                }
            } else {
                deferred = true;
            }
            state.pending_evict = true;
        }
        POOL.1.notify_all();
        (idle_worker, force_killed_pid, deferred)
    };

    if let Some(worker) = idle_worker {
        log::info!(target: "engine", "engine_worker_evicted reason={reason}");
        shutdown_and_untrack(worker);
    }
    if let Some(pid) = force_killed_pid {
        log::info!(
            target: "engine",
            "engine_worker_force_killed reason={reason} pid={pid}"
        );
    } else if deferred {
        log::info!(target: "engine", "engine_worker_evict_deferred reason={reason}");
    }
}

/// Evicts the warm worker only if it currently holds `model_path` (used when
/// removing an inactive model so the active warm model stays loaded and model
/// management never stalls behind an unrelated inference call).
pub fn evict_model(model_path: &Path, reason: &str) {
    loop {
        let worker_to_close = {
            let mut state = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
            if state
                .idle
                .as_ref()
                .is_some_and(|w| w.model_path == model_path)
            {
                let worker = state.idle.take().expect("checked");
                state.closing_models.push(worker.model_path.clone());
                Some(worker)
            } else if state
                .in_flight
                .as_ref()
                .is_some_and(|a| a.model_path == model_path)
            {
                state.pending_evict = true;
                let _guard = POOL.1.wait(state).unwrap_or_else(|e| e.into_inner());
                continue;
            } else if state.closing_models.iter().any(|p| p == model_path) {
                let _guard = POOL.1.wait(state).unwrap_or_else(|e| e.into_inner());
                continue;
            } else {
                return;
            }
        };

        if let Some(worker) = worker_to_close {
            log::info!(target: "engine", "engine_worker_evicted reason={reason}");
            shutdown_and_untrack(worker);
            return;
        }
    }
}

/// Marks shutdown in progress and terminates any warm worker immediately.
pub fn begin_shutdown() {
    evict("shutdown");
}

/// Whether the current executable can be spawned with `--engine-worker`.
/// Disabled inside `cargo test` harnesses (whose executable does not enter
/// `app::run()`) and on Windows (which caches Whisper in-process via
/// `WHISPER_CACHE` and does not use pipe-isolated Metal workers).
fn can_spawn_self() -> bool {
    if cfg!(test) || cfg!(target_os = "windows") {
        return false;
    }
    std::env::current_exe().is_ok()
}

/// Spawns a fresh worker child for an already-reserved `state.in_flight` slot
/// and publishes its PID under `POOL.0`. Releases the `in_flight` reservation
/// on any error or shutdown race.
fn spawn_and_publish_worker(
    engine: WorkerEngine,
    model_path: &Path,
    abort_on_pending_evict: bool,
) -> Result<RunningWorker, String> {
    let release_reservation = || {
        let mut state = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight = None;
        state.pending_evict = false;
        POOL.1.notify_all();
    };

    {
        let mut state = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutting_down {
            state.in_flight = None;
            state.pending_evict = false;
            POOL.1.notify_all();
            return Err("Application is shutting down.".to_string());
        }
        if abort_on_pending_evict && state.pending_evict {
            state.in_flight = None;
            state.pending_evict = false;
            POOL.1.notify_all();
            return Err("Warmup cancelled by eviction.".to_string());
        }
    }

    if abort_on_pending_evict && memory::defer_warmup() {
        release_reservation();
        return Err("Warmup deferred to transcription.".into());
    }
    memory::check_speech_memory().inspect_err(|_| release_reservation())?;

    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            release_reservation();
            return Err(format!("resolve current_exe: {e}"));
        }
    };
    let mut child = match Command::new(exe)
        .arg(ENGINE_WORKER_FLAG)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            release_reservation();
            if e.kind() == std::io::ErrorKind::OutOfMemory {
                return Err(memory::LOW_MEMORY_ERROR.into());
            }
            return Err(format!("spawn engine worker: {e}"));
        }
    };

    let Some(stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        release_reservation();
        return Err("engine worker missing stdin".to_string());
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        release_reservation();
        return Err("engine worker missing stdout".to_string());
    };

    // Publish PID under `POOL.0` while atomically checking `shutting_down` so
    // Quit can never miss a newly spawned worker, and so the child is never
    // reaped while its PID is visible to `evict`.
    let pid = child.id();
    {
        let mut state = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
        let interrupted = state.in_flight.as_ref().is_some_and(|a| a.interrupted);
        if state.shutting_down || interrupted || (abort_on_pending_evict && state.pending_evict) {
            let shutting_down = state.shutting_down;
            state.in_flight = None;
            state.pending_evict = false;
            POOL.1.notify_all();
            drop(state);
            drop(stdin);
            drop(stdout);
            let _ = child.kill();
            let _ = child.wait();
            return Err(if shutting_down {
                "Application is shutting down.".to_string()
            } else if interrupted {
                memory::LOW_MEMORY_ERROR.into()
            } else {
                "Warmup cancelled by eviction.".to_string()
            });
        }
        if let Some(active) = state.in_flight.as_mut() {
            active.pid = Some(pid);
        }
    }

    let abort_message = child.stderr.take().and_then(watch_stderr);
    ensure_watchdog();
    log::info!(
        target: "engine",
        "engine_worker_spawned engine={engine:?} pid={pid}"
    );

    Ok(RunningWorker {
        child,
        stdin,
        stdout,
        abort_message,
        engine,
        model_path: model_path.to_path_buf(),
        last_used: Instant::now(),
    })
}

fn send_request(
    engine: WorkerEngine,
    model_path: &Path,
    request: &WorkerRequest,
    pcm: &[f32],
) -> Result<WorkerResponse, String> {
    let mut carry_evict = false;

    for attempt in 0..2 {
        enum Acquired {
            Reuse(RunningWorker),
            NeedSpawn { old: Option<RunningWorker> },
        }

        let acquired = {
            let mut state = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
            while state.in_flight.is_some() && !state.shutting_down {
                state = POOL.1.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if state.shutting_down {
                return Err("Application is shutting down.".to_string());
            }

            if state
                .idle
                .as_ref()
                .is_some_and(|w| w.engine == engine && w.model_path == model_path)
            {
                let worker = state.idle.take().expect("checked");
                state.in_flight = Some(ActiveWorker {
                    pid: Some(worker.child.id()),
                    model_path: model_path.to_path_buf(),
                    interrupted: false,
                });
                state.pending_evict = false;
                Acquired::Reuse(worker)
            } else {
                let old = state.idle.take();
                if let Some(ref w) = old {
                    state.closing_models.push(w.model_path.clone());
                }
                state.in_flight = Some(ActiveWorker {
                    pid: None,
                    model_path: model_path.to_path_buf(),
                    interrupted: false,
                });
                state.pending_evict = false;
                Acquired::NeedSpawn { old }
            }
        };

        let mut worker = match acquired {
            Acquired::Reuse(w) => w,
            Acquired::NeedSpawn { old } => {
                if let Some(old_worker) = old {
                    log::info!(target: "engine", "engine_worker_evicted reason=model_switch");
                    shutdown_and_untrack(old_worker);
                }
                spawn_and_publish_worker(engine, model_path, false)?
            }
        };

        let started = Instant::now();
        let io_result = write_frame(&mut worker.stdin, request, pcm)
            .and_then(|()| read_response(&mut worker.stdout));

        match io_result {
            Ok(resp) => {
                let worker_to_close = {
                    let mut state = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
                    state.in_flight = None;
                    let should_evict = state.shutting_down || state.pending_evict || carry_evict;
                    state.pending_evict = false;
                    let to_close = if should_evict {
                        state.closing_models.push(worker.model_path.clone());
                        Some(worker)
                    } else {
                        worker.last_used = Instant::now();
                        state.idle = Some(worker);
                        None
                    };
                    POOL.1.notify_all();
                    to_close
                };
                if let Some(w) = worker_to_close {
                    log::info!(target: "engine", "engine_worker_evicted reason=deferred");
                    shutdown_and_untrack(w);
                }
                return Ok(resp);
            }
            Err(err) => {
                let (shutting_down, interrupted) = {
                    let mut state = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
                    let interrupted = state.in_flight.take().is_some_and(|a| a.interrupted);
                    if state.pending_evict {
                        carry_evict = true;
                        state.pending_evict = false;
                    }
                    state.closing_models.push(worker.model_path.clone());
                    let shutting_down = state.shutting_down;
                    POOL.1.notify_all();
                    (shutting_down, interrupted)
                };
                // Reaps the child, so only once its PID is unpublished above.
                let err = worker.crash_reason().unwrap_or(err);
                shutdown_and_untrack(worker);
                if shutting_down {
                    return Err("Application is shutting down.".to_string());
                }
                log::warn!(
                    target: "engine",
                    "engine_worker_io_failed attempt={attempt} engine={engine:?} error={err}"
                );
                // Don't repeat a multi-GB allocation after a pressure warning.
                if interrupted || memory::pressure_during(started.elapsed()) {
                    return Err(memory::LOW_MEMORY_ERROR.into());
                }
                if attempt == 1 {
                    return Err(err);
                }
            }
        }
    }

    Err("Engine worker failed after restart.".to_string())
}

/// Transcribes 16 kHz mono PCM via the warm `libcrispasr` Parakeet worker.
/// Returns `Ok(None)` when `libcrispasr` is not available (caller falls back
/// to the `crispasr` CLI binary).
pub fn transcribe_parakeet(
    model_path: &Path,
    samples: &[f32],
    dictionary: Option<&str>,
    threads: i32,
) -> Result<Option<WorkerInference>, String> {
    if !can_spawn_self() {
        return Ok(None);
    }
    let Some(lib_path) = parakeet::resolve_library() else {
        return Ok(None);
    };

    let req = WorkerRequest::TranscribeParakeet {
        model_path: model_path.to_string_lossy().into_owned(),
        lib_path: lib_path.to_string_lossy().into_owned(),
        threads,
        hotwords: dictionary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    };
    let resp = send_request(WorkerEngine::Parakeet, model_path, &req, samples)?;
    if !resp.ok {
        return Err(resp.error);
    }
    Ok(Some(WorkerInference {
        text: resp.text,
        detected_lang: resp.detected_lang,
        warm: resp.warm,
        load_ms: resp.load_ms,
        infer_ms: resp.infer_ms,
    }))
}

/// Transcribes 16 kHz mono PCM via the warm `libcrispasr` Qwen3-ASR worker.
/// Returns `Ok(None)` when `libcrispasr` is not available (caller falls back
/// to the `crispasr` CLI binary).
pub fn transcribe_qwen3(
    model_path: &Path,
    samples: &[f32],
    dictionary: Option<&str>,
    threads: i32,
) -> Result<Option<WorkerInference>, String> {
    if !can_spawn_self() {
        return Ok(None);
    }
    let Some(lib_path) = parakeet::resolve_library() else {
        return Ok(None);
    };

    let req = WorkerRequest::TranscribeQwen3 {
        model_path: model_path.to_string_lossy().into_owned(),
        lib_path: lib_path.to_string_lossy().into_owned(),
        threads,
        hotwords: dictionary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    };
    let resp = send_request(WorkerEngine::Qwen3, model_path, &req, samples)?;
    if !resp.ok {
        return Err(resp.error);
    }
    Ok(Some(WorkerInference {
        text: resp.text,
        detected_lang: resp.detected_lang,
        warm: resp.warm,
        load_ms: resp.load_ms,
        infer_ms: resp.infer_ms,
    }))
}

/// Transcribes 16 kHz mono PCM via the warm TinyASR worker. Returns `Ok(None)`
/// where no worker can be spawned (caller runs the engine in-process).
pub fn transcribe_tinyasr(
    model_path: &Path,
    samples: &[f32],
    languages: &[&str],
    dictionary: Option<&str>,
    threads: i32,
) -> Result<Option<WorkerInference>, String> {
    if !can_spawn_self() {
        return Ok(None);
    }

    let req = WorkerRequest::TranscribeTinyAsr {
        model_path: model_path.to_string_lossy().into_owned(),
        threads,
        languages: languages.iter().map(|&code| code.to_owned()).collect(),
        dictionary: dictionary.map(str::to_owned),
    };
    let resp = send_request(WorkerEngine::TinyAsr, model_path, &req, samples)?;
    if !resp.ok {
        return Err(resp.error);
    }
    Ok(Some(WorkerInference {
        text: resp.text,
        detected_lang: resp.detected_lang,
        warm: resp.warm,
        load_ms: resp.load_ms,
        infer_ms: resp.infer_ms,
    }))
}

/// Transcribes 16 kHz mono PCM via the warm Whisper worker.
/// Returns `Ok(None)` inside test harnesses where spawning `current_exe()`
/// cannot enter `app::run()` (caller runs in-process `whisper-sys`).
pub fn transcribe_whisper(
    model_path: &Path,
    samples: &[f32],
    style_key: &str,
    dictionary: Option<&str>,
    threads: i32,
) -> Result<Option<WorkerInference>, String> {
    if !can_spawn_self() {
        return Ok(None);
    }

    let req = WorkerRequest::TranscribeWhisper {
        model_path: model_path.to_string_lossy().into_owned(),
        threads,
        style_key: style_key.to_string(),
        dictionary: dictionary.map(str::to_owned),
    };
    let resp = send_request(WorkerEngine::Whisper, model_path, &req, samples)?;
    if !resp.ok {
        return Err(resp.error);
    }
    Ok(Some(WorkerInference {
        text: resp.text,
        detected_lang: resp.detected_lang,
        warm: resp.warm,
        load_ms: resp.load_ms,
        infer_ms: resp.infer_ms,
    }))
}

/// Pre-warms `model_id` (loads weights + compiles Metal pipelines with a tiny
/// silent pass) on a background thread so recording start or post-download
/// warmup never blocks the UI or queues behind an active transcription.
pub fn warm_model_async(active: models::ActiveModel, model_id: String) {
    if !can_spawn_self() || is_shutting_down() {
        return;
    }
    if memory::defer_warmup() {
        log::info!(
            target: "engine",
            "engine_warmup_deferred model_id={model_id} pressure={:?} ram_gib={:?}",
            memory::pressure(),
            memory::physical_gib()
        );
        return;
    }
    let Some(spec) = models::find_model(&model_id) else {
        return;
    };
    if !spec.engine.is_available() || !models::is_downloaded(spec) {
        return;
    }
    let Ok(model_path) = models::model_path(spec) else {
        return;
    };
    let Some(engine) = WorkerEngine::from_engine(spec.engine) else {
        return;
    };
    let lib_path = if matches!(engine, WorkerEngine::Parakeet | WorkerEngine::Qwen3) {
        let Some(lib) = parakeet::resolve_library() else {
            return;
        };
        Some(lib.to_string_lossy().into_owned())
    } else {
        None
    };

    let _ = std::thread::Builder::new()
        .name("engine-warmup".into())
        .spawn(move || {
            let old_worker = {
                // Hold `ActiveModel.0` across pool reservation (lock order 1 -> 4,
                // matching `remove_model`) so a queued warmup cannot reserve a
                // slot for a model after it stops being active and is being
                // evicted/removed.
                let active_guard = active.0.lock().unwrap_or_else(|e| e.into_inner());
                if *active_guard != model_id || !models::is_downloaded(spec) {
                    return;
                }
                let mut state = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
                // If shutdown is in progress or another request/warmup is
                // already in flight, skip quietly rather than queueing behind it.
                if state.shutting_down || state.in_flight.is_some() {
                    return;
                }
                if let Some(existing) = state.idle.as_mut()
                    && existing.engine == engine
                    && existing.model_path == model_path
                {
                    existing.last_used = Instant::now();
                    return;
                }

                let old = state.idle.take();
                if let Some(ref w) = old {
                    state.closing_models.push(w.model_path.clone());
                }
                state.in_flight = Some(ActiveWorker {
                    pid: None,
                    model_path: model_path.clone(),
                    interrupted: false,
                });
                state.pending_evict = false;
                old
            };

            if let Some(old) = old_worker {
                shutdown_and_untrack(old);
            }

            let Ok(mut worker) = spawn_and_publish_worker(engine, &model_path, true) else {
                return;
            };
            let req = WorkerRequest::Warm {
                engine,
                model_path: model_path.to_string_lossy().into_owned(),
                lib_path,
                threads: whisper::optimal_thread_count(),
            };
            let io_result = write_frame(&mut worker.stdin, &req, &[])
                .and_then(|()| read_response(&mut worker.stdout));

            match io_result {
                Ok(resp) if resp.ok => {
                    let worker_to_close = {
                        let mut state = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
                        state.in_flight = None;
                        let should_evict = state.shutting_down || state.pending_evict;
                        state.pending_evict = false;
                        let to_close = if should_evict {
                            state.closing_models.push(worker.model_path.clone());
                            Some(worker)
                        } else {
                            worker.last_used = Instant::now();
                            state.idle = Some(worker);
                            None
                        };
                        POOL.1.notify_all();
                        to_close
                    };
                    if let Some(w) = worker_to_close {
                        log::info!(target: "engine", "engine_worker_evicted reason=deferred");
                        shutdown_and_untrack(w);
                    } else {
                        log::info!(
                            target: "engine",
                            "engine_worker_warmed model_id={model_id} engine={engine:?} load_ms={} warmup_ms={}",
                            resp.load_ms,
                            resp.infer_ms
                        );
                    }
                }
                Ok(resp) => {
                    log::warn!(
                        target: "engine",
                        "engine_worker_warm_failed model_id={model_id} error={}",
                        resp.error
                    );
                    {
                        let mut state = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
                        state.in_flight = None;
                        state.pending_evict = false;
                        state.closing_models.push(worker.model_path.clone());
                        POOL.1.notify_all();
                    }
                    shutdown_and_untrack(worker);
                }
                Err(err) => {
                    {
                        let mut state = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
                        state.in_flight = None;
                        state.pending_evict = false;
                        state.closing_models.push(worker.model_path.clone());
                        POOL.1.notify_all();
                    }
                    let err = worker.crash_reason().unwrap_or(err);
                    log::warn!(
                        target: "engine",
                        "engine_worker_warm_io_failed model_id={model_id} error={err}"
                    );
                    shutdown_and_untrack(worker);
                }
            }
        });
}

// ---------------------------------------------------------------------------
// Child-side worker loop (`voxfusion-app --engine-worker`)
// ---------------------------------------------------------------------------

/// Runs the headless inference loop if this executable was invoked with
/// `--engine-worker`. Returns `true` if handled (caller must exit immediately).
pub fn run_if_asked() -> bool {
    if std::env::args().nth(1).as_deref() != Some(ENGINE_WORKER_FLAG) {
        return false;
    }

    worker_main();
    true
}

/// Duplicates stdout to a private fd and redirects fd 1 to `/dev/null` so any
/// `printf` inside `ggml` or `libcrispasr` can never corrupt our binary pipe.
#[cfg(unix)]
fn claim_protocol_stdout() -> std::fs::File {
    use std::os::unix::io::{AsRawFd, FromRawFd};

    unsafe extern "C" {
        fn dup(fd: i32) -> i32;
        fn dup2(oldfd: i32, newfd: i32) -> i32;
    }

    unsafe {
        let proto_fd = dup(1);
        assert!(proto_fd >= 0, "failed to dup stdout for engine worker");
        if let Ok(devnull) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
            dup2(devnull.as_raw_fd(), 1);
        }
        std::fs::File::from_raw_fd(proto_fd)
    }
}

#[cfg(not(unix))]
fn claim_protocol_stdout() -> std::io::Stdout {
    std::io::stdout()
}

enum LoadedBackend {
    None,
    #[cfg(unix)]
    Parakeet {
        model_path: String,
        session: crisp_ffi::CrispSession,
        /// The pinned CrispASR Parakeet engine (`2cb51b114a`) ignores empty/null
        /// `set_hotwords` calls instead of clearing its trie, so transitioning
        /// from a populated dictionary to an empty one must reopen the session.
        has_hotwords: bool,
    },
    #[cfg(unix)]
    Qwen3 {
        model_path: String,
        session: crisp_ffi::Qwen3Session,
    },
    TinyAsr {
        model_path: String,
        engine: TinyAsr,
    },
    Whisper {
        model_path: String,
        state: whisper_sys::WhisperState,
    },
}

fn worker_main() {
    let mut input = std::io::BufReader::new(std::io::stdin());
    let mut output = std::io::BufWriter::new(claim_protocol_stdout());
    let mut loaded = LoadedBackend::None;

    loop {
        let (req, pcm) = match read_request(&mut input) {
            Ok(Some(pair)) => pair,
            Ok(None) | Err(_) => break,
        };

        let resp = match req {
            WorkerRequest::Shutdown => break,
            WorkerRequest::Warm {
                engine,
                model_path,
                lib_path,
                threads,
            } => handle_warm(&mut loaded, engine, &model_path, lib_path.as_deref(), threads),
            WorkerRequest::TranscribeParakeet {
                model_path,
                lib_path,
                threads,
                hotwords,
            } => handle_parakeet(
                &mut loaded,
                &model_path,
                &lib_path,
                threads,
                hotwords.as_deref(),
                &pcm,
            ),
            WorkerRequest::TranscribeQwen3 {
                model_path,
                lib_path,
                threads,
                hotwords,
            } => handle_qwen3(
                &mut loaded,
                &model_path,
                &lib_path,
                threads,
                hotwords.as_deref(),
                &pcm,
            ),
            WorkerRequest::TranscribeTinyAsr {
                model_path,
                threads,
                languages,
                dictionary,
            } => handle_tinyasr(
                &mut loaded,
                &model_path,
                threads,
                &languages,
                dictionary.as_deref(),
                &pcm,
            ),
            WorkerRequest::TranscribeWhisper {
                model_path,
                threads,
                style_key,
                dictionary,
            } => handle_whisper(
                &mut loaded,
                &model_path,
                threads,
                &style_key,
                dictionary.as_deref(),
                &pcm,
            ),
        };

        if write_response(&mut output, &resp).is_err() {
            break;
        }
    }
}

fn handle_warm(
    loaded: &mut LoadedBackend,
    engine: WorkerEngine,
    model_path: &str,
    lib_path: Option<&str>,
    threads: i32,
) -> WorkerResponse {
    match engine {
        WorkerEngine::Parakeet => {
            #[cfg(unix)]
            {
                let Some(lib_path) = lib_path else {
                    return err_resp("Missing libcrispasr library path.".to_string());
                };
                let (warm, load_ms) =
                    match ensure_parakeet(loaded, model_path, lib_path, threads, false) {
                        Ok(stats) => stats,
                        Err(e) => return err_resp(e),
                    };
                // Run a 0.2s silent warmup pass on cold load so Metal shader
                // pipelines compile before the first real dictation.
                let infer_ms = if !warm {
                    let t0 = Instant::now();
                    if let LoadedBackend::Parakeet { session, .. } = loaded {
                        let silence = vec![0.0f32; 3200];
                        let _ = session.transcribe(&silence, None);
                    }
                    t0.elapsed().as_millis() as u64
                } else {
                    0
                };
                WorkerResponse {
                    ok: true,
                    text: String::new(),
                    detected_lang: None,
                    error: String::new(),
                    warm,
                    load_ms,
                    infer_ms,
                }
            }
            #[cfg(not(unix))]
            {
                let _ = (loaded, model_path, lib_path, threads);
                err_resp("Warm Parakeet session is not supported on this platform.".to_string())
            }
        }
        WorkerEngine::Qwen3 => {
            #[cfg(unix)]
            {
                let Some(lib_path) = lib_path else {
                    return err_resp("Missing libcrispasr library path.".to_string());
                };
                let (warm, load_ms) = match ensure_qwen3(loaded, model_path, lib_path, threads) {
                    Ok(stats) => stats,
                    Err(e) => return err_resp(e),
                };
                let infer_ms = if !warm {
                    let t0 = Instant::now();
                    if let LoadedBackend::Qwen3 { session, .. } = loaded {
                        let silence = vec![0.0f32; 3200];
                        let _ = session.transcribe(&silence, None);
                    }
                    t0.elapsed().as_millis() as u64
                } else {
                    0
                };
                WorkerResponse {
                    ok: true,
                    text: String::new(),
                    detected_lang: None,
                    error: String::new(),
                    warm,
                    load_ms,
                    infer_ms,
                }
            }
            #[cfg(not(unix))]
            {
                let _ = (loaded, model_path, lib_path, threads);
                err_resp("Warm Qwen3-ASR session is not supported on this platform.".to_string())
            }
        }
        // Runs on the CPU, so there are no shaders to compile: loading is all.
        WorkerEngine::TinyAsr => match ensure_tinyasr(loaded, model_path, threads) {
            Ok((warm, load_ms)) => WorkerResponse {
                ok: true,
                text: String::new(),
                detected_lang: None,
                error: String::new(),
                warm,
                load_ms,
                infer_ms: 0,
            },
            Err(e) => err_resp(e),
        },
        WorkerEngine::Whisper => {
            let (warm, load_ms) = match ensure_whisper(loaded, model_path) {
                Ok(stats) => stats,
                Err(e) => return err_resp(e),
            };
            let infer_ms = if !warm {
                let t0 = Instant::now();
                let warmup_res = if let LoadedBackend::Whisper { state, .. } = loaded {
                    let silence = vec![0.0f32; 16000];
                    whisper::run_whisper_warmup(state, &silence, threads)
                } else {
                    Ok(())
                };
                if let Err(err) = warmup_res {
                    // Drop the backend so a latched Metal error state cannot
                    // poison subsequent dictations.
                    *loaded = LoadedBackend::None;
                    return err_resp(err);
                }
                t0.elapsed().as_millis() as u64
            } else {
                0
            };
            WorkerResponse {
                ok: true,
                text: String::new(),
                detected_lang: None,
                error: String::new(),
                warm,
                load_ms,
                infer_ms,
            }
        }
    }
}

#[cfg(unix)]
fn ensure_parakeet(
    loaded: &mut LoadedBackend,
    model_path: &str,
    lib_path: &str,
    threads: i32,
    force_reopen: bool,
) -> Result<(bool, u64), String> {
    if !force_reopen
        && let LoadedBackend::Parakeet {
            model_path: current,
            ..
        } = loaded
        && current == model_path
    {
        return Ok((true, 0));
    }
    *loaded = LoadedBackend::None;
    let t0 = Instant::now();
    let session = crisp_ffi::CrispSession::open(lib_path, model_path, threads)?;
    let load_ms = t0.elapsed().as_millis() as u64;
    *loaded = LoadedBackend::Parakeet {
        model_path: model_path.to_string(),
        session,
        has_hotwords: false,
    };
    Ok((false, load_ms))
}

fn handle_parakeet(
    loaded: &mut LoadedBackend,
    model_path: &str,
    lib_path: &str,
    threads: i32,
    hotwords: Option<&str>,
    pcm: &[f32],
) -> WorkerResponse {
    #[cfg(unix)]
    {
        // Match CrispASR's comma-separated hotword parser: a comma-only string
        // produces zero parsed terms and is ignored by `parakeet_set_hotwords`.
        let effective_hotwords = hotwords
            .filter(|w| w.split(',').any(|term| !term.trim().is_empty()));
        let wants_hotwords = effective_hotwords.is_some();
        let needs_hotword_reset = matches!(
            loaded,
            LoadedBackend::Parakeet {
                has_hotwords: true,
                ..
            }
        ) && !wants_hotwords;
        let (warm, load_ms) =
            match ensure_parakeet(loaded, model_path, lib_path, threads, needs_hotword_reset) {
                Ok(stats) => stats,
                Err(e) => return err_resp(e),
            };
        let LoadedBackend::Parakeet {
            session,
            has_hotwords,
            ..
        } = loaded
        else {
            return err_resp("Parakeet session not loaded.".to_string());
        };
        // Mark `has_hotwords` before calling `transcribe` because `set_hotwords`
        // mutates the session's trie even if inference subsequently fails.
        if wants_hotwords {
            *has_hotwords = true;
        }
        let t0 = Instant::now();
        match session.transcribe(pcm, effective_hotwords) {
            Ok(text) => WorkerResponse {
                ok: true,
                text,
                detected_lang: None,
                error: String::new(),
                warm,
                load_ms,
                infer_ms: t0.elapsed().as_millis() as u64,
            },
            Err(e) => err_resp(e),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (loaded, model_path, lib_path, threads, hotwords, pcm);
        err_resp("Warm Parakeet session is not supported on this platform.".to_string())
    }
}

#[cfg(unix)]
fn ensure_qwen3(
    loaded: &mut LoadedBackend,
    model_path: &str,
    lib_path: &str,
    threads: i32,
) -> Result<(bool, u64), String> {
    if let LoadedBackend::Qwen3 {
        model_path: current,
        ..
    } = loaded
        && current == model_path
    {
        return Ok((true, 0));
    }
    *loaded = LoadedBackend::None;
    let t0 = Instant::now();
    let session = crisp_ffi::Qwen3Session::open(lib_path, model_path, threads)?;
    let load_ms = t0.elapsed().as_millis() as u64;
    *loaded = LoadedBackend::Qwen3 {
        model_path: model_path.to_string(),
        session,
    };
    Ok((false, load_ms))
}

fn handle_qwen3(
    loaded: &mut LoadedBackend,
    model_path: &str,
    lib_path: &str,
    threads: i32,
    hotwords: Option<&str>,
    pcm: &[f32],
) -> WorkerResponse {
    #[cfg(unix)]
    {
        let (warm, load_ms) = match ensure_qwen3(loaded, model_path, lib_path, threads) {
            Ok(stats) => stats,
            Err(e) => return err_resp(e),
        };
        let LoadedBackend::Qwen3 { session, .. } = loaded else {
            return err_resp("Qwen3-ASR session not loaded.".to_string());
        };
        let t0 = Instant::now();
        match session.transcribe(pcm, hotwords) {
            Ok(text) => WorkerResponse {
                ok: true,
                text,
                detected_lang: None,
                error: String::new(),
                warm,
                load_ms,
                infer_ms: t0.elapsed().as_millis() as u64,
            },
            Err(e) => err_resp(e),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (loaded, model_path, lib_path, threads, hotwords, pcm);
        err_resp("Warm Qwen3-ASR session is not supported on this platform.".to_string())
    }
}

fn ensure_tinyasr(
    loaded: &mut LoadedBackend,
    model_path: &str,
    threads: i32,
) -> Result<(bool, u64), String> {
    if let LoadedBackend::TinyAsr {
        model_path: current,
        ..
    } = loaded
        && current == model_path
    {
        return Ok((true, 0));
    }
    *loaded = LoadedBackend::None;
    let t0 = Instant::now();
    let engine = TinyAsr::open(Path::new(model_path), threads)?;
    let load_ms = t0.elapsed().as_millis() as u64;
    *loaded = LoadedBackend::TinyAsr {
        model_path: model_path.to_string(),
        engine,
    };
    Ok((false, load_ms))
}

fn handle_tinyasr(
    loaded: &mut LoadedBackend,
    model_path: &str,
    threads: i32,
    languages: &[String],
    dictionary: Option<&str>,
    pcm: &[f32],
) -> WorkerResponse {
    let (warm, load_ms) = match ensure_tinyasr(loaded, model_path, threads) {
        Ok(stats) => stats,
        Err(e) => return err_resp(e),
    };
    let LoadedBackend::TinyAsr { engine, .. } = loaded else {
        return err_resp("TinyASR model not loaded.".to_string());
    };
    let languages: Vec<&str> = languages.iter().map(String::as_str).collect();
    let t0 = Instant::now();
    match engine.transcribe(pcm, &languages, dictionary) {
        Ok((text, detected_lang)) => WorkerResponse {
            ok: true,
            text,
            detected_lang,
            error: String::new(),
            warm,
            load_ms,
            infer_ms: t0.elapsed().as_millis() as u64,
        },
        Err(e) => err_resp(e),
    }
}

fn ensure_whisper(loaded: &mut LoadedBackend, model_path: &str) -> Result<(bool, u64), String> {
    if let LoadedBackend::Whisper {
        model_path: current,
        ..
    } = loaded
        && current == model_path
    {
        return Ok((true, 0));
    }
    *loaded = LoadedBackend::None;
    let t0 = Instant::now();
    let state = whisper::load_whisper_state(Path::new(model_path))?;
    let load_ms = t0.elapsed().as_millis() as u64;
    *loaded = LoadedBackend::Whisper {
        model_path: model_path.to_string(),
        state,
    };
    Ok((false, load_ms))
}

fn handle_whisper(
    loaded: &mut LoadedBackend,
    model_path: &str,
    threads: i32,
    style_key: &str,
    dictionary: Option<&str>,
    pcm: &[f32],
) -> WorkerResponse {
    let (warm, load_ms) = match ensure_whisper(loaded, model_path) {
        Ok(stats) => stats,
        Err(e) => return err_resp(e),
    };
    let LoadedBackend::Whisper { state, .. } = loaded else {
        return err_resp("Whisper state not loaded.".to_string());
    };
    let t0 = Instant::now();
    match whisper::run_whisper_with_state(state, pcm, style_key, dictionary, threads) {
        Ok((text, detected_lang)) => WorkerResponse {
            ok: true,
            text,
            detected_lang,
            error: String::new(),
            warm,
            load_ms,
            infer_ms: t0.elapsed().as_millis() as u64,
        },
        Err(e) => {
            // Reset the loaded backend on failure: ggml-metal latches
            // `ctx->has_error` after any command-buffer error until recreated.
            *loaded = LoadedBackend::None;
            err_resp(e)
        }
    }
}

fn err_resp(error: String) -> WorkerResponse {
    WorkerResponse {
        ok: false,
        text: String::new(),
        detected_lang: None,
        error,
        warm: false,
        load_ms: 0,
        infer_ms: 0,
    }
}

/// Maximum sanitized context size (bytes) injected into Qwen3-ASR's system turn.
const QWEN3_MAX_CONTEXT_BYTES: usize = 1024;

/// Cleans user dictionary terms for Qwen3-ASR's system prompt: replaces angle
/// brackets and control characters with spaces so cleanup can never synthesize
/// a new `<|...|>` ChatML delimiter, and caps total length so user input cannot
/// exhaust the KV cache.
pub(super) fn sanitize_qwen3_context(hotwords: Option<&str>) -> String {
    let Some(raw) = hotwords else {
        return String::new();
    };
    let mut out = String::new();
    for term in raw.split(',') {
        let cleaned = term.replace(['<', '>', '\r', '\n', '\0'], " ");
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            continue;
        }
        let added = if out.is_empty() {
            trimmed.len()
        } else {
            2 + trimmed.len()
        };
        if out.len() + added > QWEN3_MAX_CONTEXT_BYTES {
            break;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(trimmed);
    }
    out
}

// ---------------------------------------------------------------------------
// Minimal ABI-stable opaque FFI wrapper for `libcrispasr.1.dylib`
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod crisp_ffi {
    use std::ffi::{CStr, CString, c_char, c_float, c_int, c_void};

    const RTLD_NOW: c_int = 0x2;
    const RTLD_LOCAL: c_int = 0x4;
    const HOTWORD_BOOST: c_float = 2.0;

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
        fn dlerror() -> *const c_char;
    }

    type FnOpen = unsafe extern "C" fn(*const c_char, c_int) -> *mut c_void;
    type FnSetHotwords = unsafe extern "C" fn(*mut c_void, *const c_char, c_float) -> c_int;
    type FnTranscribe = unsafe extern "C" fn(*mut c_void, *const c_float, c_int) -> *mut c_void;
    type FnNSegments = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnSegText = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;
    type FnResultFree = unsafe extern "C" fn(*mut c_void);
    type FnClose = unsafe extern "C" fn(*mut c_void);

    pub struct CrispSession {
        handle: *mut c_void,
        session: *mut c_void,
        set_hotwords: Option<FnSetHotwords>,
        transcribe: FnTranscribe,
        n_segments: FnNSegments,
        seg_text: FnSegText,
        result_free: FnResultFree,
        close: FnClose,
    }

    fn last_dlerror() -> String {
        unsafe {
            let err = dlerror();
            if err.is_null() {
                "unknown dlopen error".to_string()
            } else {
                CStr::from_ptr(err).to_string_lossy().into_owned()
            }
        }
    }

    unsafe fn load_sym<T>(handle: *mut c_void, name: &CStr) -> Result<T, String> {
        let ptr = unsafe { dlsym(handle, name.as_ptr()) };
        if ptr.is_null() {
            return Err(format!(
                "Missing symbol {} in libcrispasr: {}",
                name.to_string_lossy(),
                last_dlerror()
            ));
        }
        Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&ptr) })
    }

    impl CrispSession {
        pub fn open(lib_path: &str, model_path: &str, threads: i32) -> Result<Self, String> {
            let c_lib = CString::new(lib_path).map_err(|_| "invalid lib path".to_string())?;
            let c_model = CString::new(model_path).map_err(|_| "invalid model path".to_string())?;

            let handle = unsafe { dlopen(c_lib.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
            if handle.is_null() {
                return Err(format!("dlopen({lib_path}) failed: {}", last_dlerror()));
            }

            let init = (|| -> Result<Self, String> {
                let open_fn: FnOpen = unsafe { load_sym(handle, c"crispasr_session_open") }?;
                let set_hotwords: Option<FnSetHotwords> =
                    unsafe { load_sym(handle, c"crispasr_session_set_hotwords") }.ok();
                let transcribe: FnTranscribe =
                    unsafe { load_sym(handle, c"crispasr_session_transcribe") }?;
                let n_segments: FnNSegments =
                    unsafe { load_sym(handle, c"crispasr_session_result_n_segments") }?;
                let seg_text: FnSegText =
                    unsafe { load_sym(handle, c"crispasr_session_result_segment_text") }?;
                let result_free: FnResultFree =
                    unsafe { load_sym(handle, c"crispasr_session_result_free") }?;
                let close: FnClose = unsafe { load_sym(handle, c"crispasr_session_close") }?;

                let session = unsafe { open_fn(c_model.as_ptr(), threads.max(1) as c_int) };
                if session.is_null() {
                    return Err(format!("crispasr_session_open failed for {model_path}"));
                }

                Ok(Self {
                    handle,
                    session,
                    set_hotwords,
                    transcribe,
                    n_segments,
                    seg_text,
                    result_free,
                    close,
                })
            })();

            if init.is_err() {
                unsafe {
                    dlclose(handle);
                }
            }
            init
        }

        pub fn transcribe(&mut self, pcm: &[f32], hotwords: Option<&str>) -> Result<String, String> {
            if let Some(set_hw) = self.set_hotwords {
                match hotwords.filter(|w| !w.trim().is_empty()) {
                    Some(words) => {
                        if let Ok(c_words) = CString::new(words) {
                            unsafe { set_hw(self.session, c_words.as_ptr(), HOTWORD_BOOST) };
                        }
                    }
                    None => {
                        unsafe { set_hw(self.session, std::ptr::null(), 0.0) };
                    }
                }
            }

            let n_samples =
                c_int::try_from(pcm.len()).map_err(|_| "Audio clip is too long.".to_string())?;
            let result = unsafe { (self.transcribe)(self.session, pcm.as_ptr(), n_samples) };
            if result.is_null() {
                return Err("Parakeet session transcription failed.".to_string());
            }

            let mut text = String::new();
            let count = unsafe { (self.n_segments)(result) };
            for i in 0..count {
                let ptr = unsafe { (self.seg_text)(result, i) };
                if ptr.is_null() {
                    continue;
                }
                let seg = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
                let trimmed = seg.trim();
                if !trimmed.is_empty() {
                    if !text.is_empty() {
                        text.push(' ');
                    }
                    text.push_str(trimmed);
                }
            }

            unsafe { (self.result_free)(result) };
            Ok(text)
        }
    }

    impl Drop for CrispSession {
        fn drop(&mut self) {
            unsafe {
                (self.close)(self.session);
                dlclose(self.handle);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Direct `qwen3_asr_*` FFI (warm Metal KV cache + official system-turn
    // context biasing, avoiding `crispasr_session_set_hotwords`'s user-turn
    // placement bug on multilingual Qwen3-ASR 1.7B).
    // -----------------------------------------------------------------------

    const QWEN3_KV_MAX_CTX: usize = 4096;
    const QWEN3_MAX_NEW_TOKENS: usize = 1024;

    unsafe extern "C" {
        fn free(ptr: *mut c_void);
    }

    struct CAlloc<T>(*mut T);

    impl<T> Drop for CAlloc<T> {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { free(self.0.cast()) };
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Qwen3ContextParams {
        n_threads: c_int,
        verbosity: c_int,
        use_gpu: bool,
        flash_attn: bool,
    }

    type FnQwenDefaultParams = unsafe extern "C" fn() -> Qwen3ContextParams;
    type FnQwenInit = unsafe extern "C" fn(*const c_char, Qwen3ContextParams) -> *mut c_void;
    type FnQwenFree = unsafe extern "C" fn(*mut c_void);
    type FnQwenComputeMel =
        unsafe extern "C" fn(*mut c_void, *const c_float, c_int, *mut c_int, *mut c_int) -> *mut c_float;
    type FnQwenRunEncoder = unsafe extern "C" fn(
        *mut c_void,
        *const c_float,
        c_int,
        c_int,
        *mut c_int,
        *mut c_int,
    ) -> *mut c_float;
    type FnQwenTokenize = unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_int) -> *mut i32;
    type FnQwenEmbedTokens = unsafe extern "C" fn(*mut c_void, *const i32, c_int) -> *mut c_float;
    type FnQwenKvInit = unsafe extern "C" fn(*mut c_void, c_int) -> bool;
    type FnQwenKvReset = unsafe extern "C" fn(*mut c_void);
    type FnQwenRunLlmKv = unsafe extern "C" fn(
        *mut c_void,
        *const c_float,
        c_int,
        c_int,
        *mut c_int,
        *mut c_int,
    ) -> *mut c_float;
    type FnQwenTokenText = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;

    pub struct Qwen3Session {
        handle: *mut c_void,
        ctx: *mut c_void,
        audio_pad_id: i32,
        eos_id: i32,
        eot_id: Option<i32>,
        free_ctx: FnQwenFree,
        compute_mel: FnQwenComputeMel,
        run_encoder: FnQwenRunEncoder,
        tokenize: FnQwenTokenize,
        embed_tokens: FnQwenEmbedTokens,
        kv_reset: FnQwenKvReset,
        run_llm_kv: FnQwenRunLlmKv,
        token_text: FnQwenTokenText,
    }

    impl Qwen3Session {
        pub fn open(lib_path: &str, model_path: &str, threads: i32) -> Result<Self, String> {
            let c_lib = CString::new(lib_path).map_err(|_| "invalid lib path".to_string())?;
            let c_model = CString::new(model_path).map_err(|_| "invalid model path".to_string())?;

            let handle = unsafe { dlopen(c_lib.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
            if handle.is_null() {
                return Err(format!("dlopen({lib_path}) failed: {}", last_dlerror()));
            }

            let init = (|| -> Result<Self, String> {
                let default_params: FnQwenDefaultParams =
                    unsafe { load_sym(handle, c"qwen3_asr_context_default_params") }?;
                let init_fn: FnQwenInit =
                    unsafe { load_sym(handle, c"qwen3_asr_init_from_file") }?;
                let free_ctx: FnQwenFree = unsafe { load_sym(handle, c"qwen3_asr_free") }?;
                let compute_mel: FnQwenComputeMel =
                    unsafe { load_sym(handle, c"qwen3_asr_compute_mel") }?;
                let run_encoder: FnQwenRunEncoder =
                    unsafe { load_sym(handle, c"qwen3_asr_run_encoder") }?;
                let tokenize: FnQwenTokenize =
                    unsafe { load_sym(handle, c"qwen3_asr_tokenize") }?;
                let embed_tokens: FnQwenEmbedTokens =
                    unsafe { load_sym(handle, c"qwen3_asr_embed_tokens") }?;
                let kv_init: FnQwenKvInit = unsafe { load_sym(handle, c"qwen3_asr_kv_init") }?;
                let kv_reset: FnQwenKvReset = unsafe { load_sym(handle, c"qwen3_asr_kv_reset") }?;
                let run_llm_kv: FnQwenRunLlmKv =
                    unsafe { load_sym(handle, c"qwen3_asr_run_llm_kv") }?;
                let token_text: FnQwenTokenText =
                    unsafe { load_sym(handle, c"qwen3_asr_token_text") }?;

                let mut params = unsafe { default_params() };
                params.n_threads = threads.max(1) as c_int;
                params.verbosity = 0;
                params.use_gpu = true;

                let ctx = unsafe { init_fn(c_model.as_ptr(), params) };
                if ctx.is_null() {
                    return Err(format!("qwen3_asr_init_from_file failed for {model_path}"));
                }

                let setup = (|| -> Result<(i32, i32, Option<i32>), String> {
                    if !unsafe { kv_init(ctx, QWEN3_KV_MAX_CTX as c_int) } {
                        return Err("qwen3_asr_kv_init failed".to_string());
                    }
                    let audio_pad_id = lookup_single_token(tokenize, ctx, c"<|audio_pad|>")?;
                    let eos_id = lookup_single_token(tokenize, ctx, c"<|im_end|>")?;
                    let eot_id = lookup_single_token(tokenize, ctx, c"<|endoftext|>").ok();
                    Ok((audio_pad_id, eos_id, eot_id))
                })();

                let (audio_pad_id, eos_id, eot_id) = match setup {
                    Ok(ids) => ids,
                    Err(err) => {
                        unsafe { free_ctx(ctx) };
                        return Err(err);
                    }
                };

                Ok(Self {
                    handle,
                    ctx,
                    audio_pad_id,
                    eos_id,
                    eot_id,
                    free_ctx,
                    compute_mel,
                    run_encoder,
                    tokenize,
                    embed_tokens,
                    kv_reset,
                    run_llm_kv,
                    token_text,
                })
            })();

            if init.is_err() {
                unsafe {
                    dlclose(handle);
                }
            }
            init
        }

        pub fn transcribe(&mut self, pcm: &[f32], hotwords: Option<&str>) -> Result<String, String> {
            let n_samples =
                c_int::try_from(pcm.len()).map_err(|_| "Audio clip is too long.".to_string())?;
            if n_samples <= 0 {
                return Ok(String::new());
            }

            let mut n_mels: c_int = 0;
            let mut t_mel: c_int = 0;
            let mel = CAlloc(unsafe {
                (self.compute_mel)(
                    self.ctx,
                    pcm.as_ptr(),
                    n_samples,
                    &mut n_mels,
                    &mut t_mel,
                )
            });
            if mel.0.is_null() || n_mels <= 0 || t_mel <= 0 {
                return Err("Qwen3-ASR mel computation failed.".to_string());
            }

            let mut n_enc: c_int = 0;
            let mut pdim: c_int = 0;
            let audio_embeds = CAlloc(unsafe {
                (self.run_encoder)(self.ctx, mel.0, n_mels, t_mel, &mut n_enc, &mut pdim)
            });
            drop(mel);
            if audio_embeds.0.is_null() || n_enc <= 0 || pdim <= 0 {
                return Err("Qwen3-ASR audio encoder failed.".to_string());
            }
            let n_enc_usize = n_enc as usize;
            let pdim_usize = pdim as usize;

            // Official Qwen3-ASR ChatML prompt: put clean comma-separated
            // dictionary context directly in the system turn.
            let sys_context = super::sanitize_qwen3_context(hotwords);
            let (tokens, degenerated) = self.decode_with_context(
                audio_embeds.0,
                n_enc_usize,
                pdim_usize,
                &sys_context,
            )?;

            if !sys_context.is_empty() {
                // Retry once without dictionary context (reusing `audio_embeds`)
                // if context biasing triggered a runaway repetition loop or an
                // empty early-EOS decode on this chunk.
                let text = if degenerated {
                    None
                } else {
                    let decoded = self.decode_tokens(&tokens);
                    (!decoded.is_empty()).then_some(decoded)
                };
                if let Some(decoded) = text {
                    return Ok(decoded);
                }

                let (retry_tokens, retry_degenerated) =
                    self.decode_with_context(audio_embeds.0, n_enc_usize, pdim_usize, "")?;
                let slice = if retry_degenerated {
                    trim_trailing_repetition(&retry_tokens)
                } else {
                    &retry_tokens
                };
                return Ok(self.decode_tokens(slice));
            }

            let slice = if degenerated {
                trim_trailing_repetition(&tokens)
            } else {
                &tokens
            };
            Ok(self.decode_tokens(slice))
        }

        /// Runs LLM prefill and greedy KV-cached decoding against precomputed
        /// encoder frames. Returns `(tokens, degenerated)` where `degenerated`
        /// is `true` if a runaway repetition loop was detected or decoding hit
        /// `max_new` without reaching an end token.
        fn decode_with_context(
            &mut self,
            audio_embeds: *const c_float,
            n_enc_usize: usize,
            pdim_usize: usize,
            sys_context: &str,
        ) -> Result<(Vec<i32>, bool), String> {
            let mut prompt = String::with_capacity(sys_context.len() + n_enc_usize * 13 + 96);
            prompt.push_str("<|im_start|>system\n");
            prompt.push_str(sys_context);
            prompt.push_str("<|im_end|>\n<|im_start|>user\n<|audio_start|>");
            for _ in 0..n_enc_usize {
                prompt.push_str("<|audio_pad|>");
            }
            prompt.push_str("<|audio_end|><|im_end|>\n<|im_start|>assistant\n");

            let c_prompt =
                CString::new(prompt).map_err(|_| "Invalid Qwen3-ASR prompt.".to_string())?;
            let mut n_prompt: c_int = 0;
            let raw_ids =
                CAlloc(unsafe { (self.tokenize)(self.ctx, c_prompt.as_ptr(), &mut n_prompt) });
            if raw_ids.0.is_null() || n_prompt <= 0 {
                return Err("Qwen3-ASR prompt tokenization failed.".to_string());
            }
            let ids = unsafe { std::slice::from_raw_parts(raw_ids.0, n_prompt as usize) }.to_vec();
            drop(raw_ids);

            if ids.len() + 2 > QWEN3_KV_MAX_CTX {
                return Err("Audio clip exceeds Qwen3-ASR context window.".to_string());
            }

            let text_embeds =
                CAlloc(unsafe { (self.embed_tokens)(self.ctx, ids.as_ptr(), ids.len() as c_int) });
            if text_embeds.0.is_null() {
                return Err("Qwen3-ASR token embedding failed.".to_string());
            }

            // Splice audio encoder frames into the `<|audio_pad|>` positions.
            let mut spliced = 0usize;
            for (i, &tid) in ids.iter().enumerate() {
                if tid == self.audio_pad_id && spliced < n_enc_usize {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            audio_embeds.add(spliced * pdim_usize),
                            text_embeds.0.add(i * pdim_usize),
                            pdim_usize,
                        );
                    }
                    spliced += 1;
                }
            }
            if spliced != n_enc_usize {
                return Err("Qwen3-ASR audio pad splice count mismatch.".to_string());
            }

            unsafe { (self.kv_reset)(self.ctx) };
            let mut n_t: c_int = 0;
            let mut vocab: c_int = 0;
            let prefill_logits = CAlloc(unsafe {
                (self.run_llm_kv)(
                    self.ctx,
                    text_embeds.0,
                    ids.len() as c_int,
                    0,
                    &mut n_t,
                    &mut vocab,
                )
            });
            drop(text_embeds);
            if prefill_logits.0.is_null() || n_t <= 0 || vocab <= 0 {
                return Err("Qwen3-ASR LLM prefill failed.".to_string());
            }

            let vocab_usize = vocab as usize;
            let last_row = unsafe {
                std::slice::from_raw_parts(
                    prefill_logits.0.add((n_t as usize - 1) * vocab_usize),
                    vocab_usize,
                )
            };
            let mut next_tok = argmax_f32(last_row);
            drop(prefill_logits);

            let max_new = (QWEN3_KV_MAX_CTX - ids.len()).min(QWEN3_MAX_NEW_TOKENS);
            let mut generated = Vec::with_capacity(max_new.min(256));
            let mut n_past = ids.len() as c_int;
            let mut degenerated = false;

            while next_tok != self.eos_id
                && Some(next_tok) != self.eot_id
                && generated.len() < max_new
            {
                generated.push(next_tok);
                if detect_repetition_loop(&generated).is_some() {
                    degenerated = true;
                    break;
                }
                if generated.len() >= max_new || (n_past as usize) + 1 >= QWEN3_KV_MAX_CTX {
                    degenerated = true;
                    break;
                }

                let one = [next_tok];
                let tok_emb = CAlloc(unsafe { (self.embed_tokens)(self.ctx, one.as_ptr(), 1) });
                if tok_emb.0.is_null() {
                    return Err("Qwen3-ASR step embedding failed.".to_string());
                }
                let mut step_nt: c_int = 0;
                let mut step_vocab: c_int = 0;
                let step_logits = CAlloc(unsafe {
                    (self.run_llm_kv)(
                        self.ctx,
                        tok_emb.0,
                        1,
                        n_past,
                        &mut step_nt,
                        &mut step_vocab,
                    )
                });
                drop(tok_emb);
                if step_logits.0.is_null() || step_nt <= 0 || step_vocab <= 0 {
                    return Err("Qwen3-ASR decode step failed.".to_string());
                }
                let row = unsafe {
                    std::slice::from_raw_parts(step_logits.0, step_vocab as usize)
                };
                next_tok = argmax_f32(row);
                drop(step_logits);
                n_past += 1;
            }

            Ok((generated, degenerated))
        }

        fn decode_tokens(&self, tokens: &[i32]) -> String {
            let raw_pieces: Vec<String> = tokens
                .iter()
                .filter_map(|&id| {
                    let ptr = unsafe { (self.token_text)(self.ctx, id as c_int) };
                    if ptr.is_null() {
                        return None;
                    }
                    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
                    (!s.is_empty()).then(|| s.into_owned())
                })
                .collect();

            // Qwen3-ASR emits `language <Name><asr_text><transcript>`. Skip the
            // metadata prefix only when `<asr_text>` is present, preserving
            // the entire output otherwise (matching Qwen's official parser).
            let start = raw_pieces
                .iter()
                .position(|p| p == "<asr_text>")
                .map_or(0, |pos| pos + 1);

            let mut bytes = Vec::with_capacity(raw_pieces.len() * 4);
            for raw in &raw_pieces[start..] {
                if (raw.starts_with("<|") && raw.ends_with("|>"))
                    || (raw.starts_with('<') && raw.ends_with('>') && raw.len() >= 2)
                    || raw.starts_with("[PAD")
                {
                    continue;
                }
                gpt2_byte_decode_into(raw, &mut bytes);
            }
            String::from_utf8_lossy(&bytes).trim().to_string()
        }
    }

    impl Drop for Qwen3Session {
        fn drop(&mut self) {
            unsafe {
                (self.free_ctx)(self.ctx);
                dlclose(self.handle);
            }
        }
    }

    fn lookup_single_token(
        tokenize: FnQwenTokenize,
        ctx: *mut c_void,
        literal: &CStr,
    ) -> Result<i32, String> {
        let mut count: c_int = 0;
        let ptr = CAlloc(unsafe { tokenize(ctx, literal.as_ptr(), &mut count) });
        if ptr.0.is_null() || count < 1 {
            return Err(format!(
                "Failed to resolve Qwen3 special token {}",
                literal.to_string_lossy()
            ));
        }
        Ok(unsafe { *ptr.0 })
    }

    fn argmax_f32(slice: &[f32]) -> i32 {
        let mut best_idx = 0usize;
        let mut best_val = f32::NEG_INFINITY;
        for (i, &val) in slice.iter().enumerate() {
            if val > best_val {
                best_val = val;
                best_idx = i;
            }
        }
        best_idx as i32
    }

    /// Detects a runaway token repetition cycle at the tail of `tokens`,
    /// requiring both a minimum repeat count and at least 32 consecutive
    /// repeated tokens (bounded lookahead) so natural emphatic repetition
    /// like "no, no, no, no, no, wait until tomorrow" never trips the guard.
    fn detect_repetition_loop(tokens: &[i32]) -> Option<(usize, usize)> {
        const MIN_LOOP_TOKENS: usize = 32;
        let len = tokens.len();
        for period in 1..=48 {
            let min_repeats = if period <= 16 {
                6usize.max(MIN_LOOP_TOKENS.div_ceil(period))
            } else {
                4
            };
            let span = period * min_repeats;
            if len < span {
                continue;
            }
            if tokens[len - span..len - period] == tokens[len - span + period..len] {
                return Some((period, min_repeats));
            }
        }
        None
    }

    /// Strips extra trailing copies of a detected repetition cycle so a
    /// degenerate decode cannot flood the user's cursor with repeated text.
    fn trim_trailing_repetition(mut tokens: &[i32]) -> &[i32] {
        while let Some((period, repeats)) = detect_repetition_loop(tokens) {
            let trim = period * (repeats - 1);
            tokens = &tokens[..tokens.len().saturating_sub(trim)];
        }
        tokens
    }

    /// Standard GPT-2 byte-level BPE unicode-to-byte decoding table.
    fn gpt2_byte_decode_into(piece: &str, out: &mut Vec<u8>) {
        static TABLE: std::sync::LazyLock<std::collections::HashMap<char, u8>> =
            std::sync::LazyLock::new(|| {
                let mut bs: Vec<u32> = (b'!' as u32..=b'~' as u32)
                    .chain(0xA1u32..=0xACu32)
                    .chain(0xAEu32..=0xFFu32)
                    .collect();
                let mut cs = bs.clone();
                let mut extra = 0u32;
                for b in 0u32..=255u32 {
                    if !bs.contains(&b) {
                        bs.push(b);
                        cs.push(256 + extra);
                        extra += 1;
                    }
                }
                bs.into_iter()
                    .zip(cs)
                    .filter_map(|(b, c)| char::from_u32(c).map(|ch| (ch, b as u8)))
                    .collect()
            });

        let mut utf8_buf = [0u8; 4];
        for ch in piece.chars() {
            if let Some(&byte) = TABLE.get(&ch) {
                out.push(byte);
            } else {
                out.extend_from_slice(ch.encode_utf8(&mut utf8_buf).as_bytes());
            }
        }
    }
}
