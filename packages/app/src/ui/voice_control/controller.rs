//! Runs dictation: the hotkeys start and end a recording, the recording is
//! transcribed, and the text is typed into the app in front. The controller
//! belongs to the app, not to a window; the overlay only shows its state.

use gpui_kit::{
    App, AppContext as _, AsyncApp, ClipboardItem, Context, Entity, Result, Subscription, Task,
    WeakEntity,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use crate::analytics;
use crate::backend::{self, AppEvent, StopRecordingError, TargetIdentity};
use crate::events;
use crate::settings::SettingsStore;
use crate::sounds::{self, Cue};
use crate::ui::t;
use crate::ui::widgets::animations_frozen;

use super::bars::{NUM_BARS, WAVE_STEP, bar_heights, next_wave_offset};
use super::hotkeys::{
    HotkeyEvent, HotkeyPlan, HotkeyRole, Hotkeys, dictation_hotkeys, hotkey_plan,
};
use super::state::{
    Command, Dictation, DictationError, HistoryRetention, Pill, RecordingMode, Retry, Target,
};

pub const WINDOW_WIDTH_COMPACT: f32 = 100.;
const WINDOW_WIDTH_HANDS_FREE: f32 = 140.;
const WINDOW_WIDTH_COMMAND_COMPACT: f32 = 136.;
const WINDOW_WIDTH_COMMAND_HANDS_FREE: f32 = 140.;
const WINDOW_WIDTH_ERROR: f32 = 320.;
const WINDOW_WIDTH_LOW_MEMORY: f32 = 380.;

/// The key code of Escape, which has its own shortcut while recording.
#[cfg(target_os = "windows")]
const ESCAPE_KEY_CODE: i64 = 0x1B;
#[cfg(not(target_os = "windows"))]
const ESCAPE_KEY_CODE: i64 = 53;

/// How long a transcription error, with its retry button, stays if untouched.
const TRANSCRIPTION_ERROR_HIDE: Duration = Duration::from_millis(5000);
/// How long a recording or typing error stays.
const RECORDING_ERROR_HIDE: Duration = Duration::from_millis(4000);
/// How long after the start cue began media is quieted, so the cue is heard
/// at full volume.
const START_CUE_MEDIA_DELAY: Duration = Duration::from_millis(180);
/// How long after a dictation the history is told about its new entry.
const TRANSCRIPTION_CREATED_DELAY: Duration = Duration::from_millis(1000);

const RECORDING_FAILED: &str = "voiceControl.recordingFailed";
const TRANSCRIPTION_FAILED: &str = "voiceControl.transcriptionFailed";
const LOW_MEMORY: &str = "voiceControl.lowMemory";
const COMMAND_FAILED: &str = "voiceControl.commandFailed";
const COMMAND_NEEDS_AUTH: &str = "voiceControl.commandNeedsAuth";
const COMMAND_TIMED_OUT: &str = "voiceControl.commandTimedOut";
const COMMAND_TOO_LARGE: &str = "voiceControl.commandTooLarge";
const COMMAND_NO_CLI: &str = "voiceControl.commandNoCli";
const FOCUS_CHANGED: &str = "voiceControl.focusChanged";
const COPY_FALLBACK: &str = "voiceControl.readyToCopy";
const UNSUPPORTED_CPU: &str = "voiceControl.unsupportedCpu";
const TYPING_FAILED: &str = "voiceControl.typingFailed";
/// How long a Command Mode `[COPY]` fallback pill stays visible before hiding.
const COPY_FALLBACK_HIDE: Duration = Duration::from_secs(12);

/// Maps a sanitized Command Mode backend error string to a short, actionable
/// localized message key for the overlay pill without echoing raw CLI stderr.
fn command_error_key(error: &str) -> &'static str {
    let lower = error.to_ascii_lowercase();
    if lower.contains("not signed in") {
        COMMAND_NEEDS_AUTH
    } else if lower.contains("timed out") {
        COMMAND_TIMED_OUT
    } else if lower.contains("too large") {
        COMMAND_TOO_LARGE
    } else if lower.contains("no registered ai cli")
        || lower.contains("is not installed")
        || lower.contains("cannot run in text-only mode")
    {
        COMMAND_NO_CLI
    } else {
        COMMAND_FAILED
    }
}

/// The window the overlay needs for the current state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowRequest {
    pub visible: bool,
    pub width: f32,
}

/// How long media keeps its volume once a recording runs whose start cue
/// began at `cue_started_at`.
fn media_quiet_delay(cue_started_at: Option<Instant>, now: Instant) -> Duration {
    cue_started_at.map_or(Duration::ZERO, |started_at| {
        START_CUE_MEDIA_DELAY.saturating_sub(now.saturating_duration_since(started_at))
    })
}

/// Where an in-flight recording start is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartPhase {
    /// Opening the microphone stream on the backend (in parallel with target
    /// context capture so the mic never waits on Accessibility or browsers).
    OpeningMic,
    /// The start was cancelled while opening the microphone; waiting for the
    /// backend call to return so the stream can be closed cleanly.
    CancellingMic,
}

/// Ownership and phase of an in-flight recording start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveStart {
    id: u64,
    mode: RecordingMode,
    phase: StartPhase,
}

/// Recordings on disk that have not been saved to history or discarded yet.
/// Shared with worker threads and app shutdown so a quit during stop or
/// transcription never leaves a temporary recording behind.
#[derive(Default)]
struct PendingRecordings {
    shutting_down: bool,
    paths: Vec<PathBuf>,
}

impl PendingRecordings {
    /// Tracks `path` unless shutdown has started (in which case the caller
    /// must discard it immediately).
    fn track(&mut self, path: PathBuf) -> bool {
        if self.shutting_down {
            return false;
        }
        if !self.paths.contains(&path) {
            self.paths.push(path);
        }
        true
    }

    fn untrack(&mut self, path: &Path) {
        self.paths.retain(|tracked| tracked != path);
    }
}

pub struct VoiceController {
    dictation: Dictation,
    /// The in-flight recording start, if any. Async completions check `id`
    /// before mutating controller state so stale starts never interfere with a
    /// newer one.
    active_start: Option<ActiveStart>,
    /// The id of the currently running recording, used to reject late errors
    /// emitted by an earlier recording stream.
    active_recording_id: Option<u64>,
    next_start_id: u64,
    audio_level: f32,
    wave_offset: usize,
    /// Where the running recording will be typed.
    target: Target,
    /// Stable OS identity of the app/window/control active when Command Mode started.
    target_identity: TargetIdentity,
    /// Selected text captured when a Command Mode recording started.
    selected_text: Option<String>,
    /// Generation of the active loading/execution/retry task so an earlier task
    /// finishing cannot hide or reset a newer recording's overlay or Escape key.
    loading_generation: u64,
    /// Generation of the active microphone stop/cancel operation so `stopping`
    /// stays set until that backend stop actually finishes, even if Escape
    /// dismisses the Command Mode pill first.
    stop_generation: u64,
    /// Per-command cancellation flag and immediate wakeup channel closed
    /// synchronously on the UI thread when Escape cancels an in-flight Command
    /// Mode run or on shutdown.
    active_command_cancel: Option<(Arc<AtomicBool>, async_channel::Sender<()>)>,
    /// In-flight frontmost app / Command Mode target+selection capture started
    /// concurrently with opening the microphone.
    pending_context: Option<async_channel::Receiver<backend::CommandContext>>,
    /// In-flight browser tab domain lookup started in parallel with recording.
    pending_domain: Option<Task<backend::CommandResult<Option<String>>>>,
    /// In-flight Accessibility screen context capture started in parallel with
    /// Command Mode recording so opening the microphone is never delayed.
    pending_screen_context: Option<Task<backend::CommandResult<Option<String>>>>,
    /// Whether saving transcription history has stayed enabled since the
    /// running recording started. Once turned off, stays false until the next
    /// recording starts.
    recording_save_history: bool,
    /// Keep the recording's original context if onboarding ends while
    /// transcribing or before a retry.
    recording_is_practice: bool,
    /// Per-transcription opt-in locks for in-flight transcriptions. Turning
    /// history off locks and clears every live flag so opt-out cannot overlap
    /// with the final storage commit, and even a brief opt-out discards it.
    active_transcriptions: Vec<Weak<Mutex<bool>>>,
    /// Serializes recording start/stop/cancel transitions with app shutdown.
    lifecycle: Arc<Mutex<()>>,
    /// Serializes background mute/muffle and restore calls so an early restore
    /// cannot be overtaken by a queued quiet request from the same recording.
    media_lock: Arc<Mutex<()>>,
    media_epoch: Arc<AtomicU64>,
    /// Unsaved recordings owned by active dictations, cleaned up on shutdown.
    pending: Arc<Mutex<PendingRecordings>>,
    /// The onboarding step that lets dictation be tried is showing.
    learning_active: bool,
    onboarding_complete: bool,
    window: WindowRequest,
    hotkeys: Entity<Hotkeys>,
    error_hide_timer: Option<Task<()>>,
    media_quiet_timer: Option<Task<()>>,
    wave_timer: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl VoiceController {
    pub fn new(cx: &mut Context<Self>) -> Self {
        // A stored hotkey that cannot be registered is replaced for good.
        let (toggle, hold, command) = dictation_hotkeys(SettingsStore::get(cx));
        SettingsStore::update(cx, {
            let (toggle, hold, command) = (toggle.clone(), hold.clone(), command.clone());
            move |settings| {
                settings.hotkey = toggle;
                settings.hold_to_speak_hotkey = hold;
                settings.command_hotkey = command;
            }
        });

        let onboarding_complete = SettingsStore::get(cx).onboarding_complete;
        let hotkeys = cx.new(Hotkeys::new);
        if onboarding_complete {
            hotkeys.update(cx, |hotkeys, cx| {
                hotkeys.register_dictation(toggle, hold, command, true, cx)
            });
        }

        let subscriptions = vec![
            cx.subscribe(&events::hub(cx), |this, _, event, cx| {
                this.handle_event(event, cx);
            }),
            cx.subscribe(&hotkeys, |this, _, event, cx| {
                this.handle_hotkey(*event, cx);
            }),
            cx.observe(&SettingsStore::entity(cx), |this, _, cx| {
                this.settings_changed(cx);
            }),
        ];

        Self {
            dictation: Dictation::default(),
            active_start: None,
            active_recording_id: None,
            next_start_id: 0,
            audio_level: 0.,
            wave_offset: 0,
            target: Target::default(),
            target_identity: TargetIdentity::default(),
            selected_text: None,
            loading_generation: 0,
            stop_generation: 0,
            active_command_cancel: None,
            pending_context: None,
            pending_domain: None,
            pending_screen_context: None,
            recording_save_history: true,
            recording_is_practice: false,
            active_transcriptions: Vec::new(),
            lifecycle: Arc::new(Mutex::new(())),
            media_lock: Arc::new(Mutex::new(())),
            media_epoch: Arc::new(AtomicU64::new(0)),
            pending: Arc::new(Mutex::new(PendingRecordings::default())),
            learning_active: false,
            onboarding_complete,
            window: WindowRequest {
                visible: false,
                width: WINDOW_WIDTH_COMPACT,
            },
            hotkeys,
            error_hide_timer: None,
            media_quiet_timer: None,
            wave_timer: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn pill(&self) -> Pill {
        self.dictation.pill()
    }

    pub fn error(&self) -> Option<&DictationError> {
        self.dictation.error.as_ref()
    }

    pub fn bar_heights(&self) -> [f32; NUM_BARS] {
        bar_heights(self.wave_offset, self.audio_level, self.dictation.loading)
    }

    pub fn window_request(&self) -> WindowRequest {
        self.window
    }

    /// Holds the wave at `wave_offset`; with animations frozen it never moves.
    #[cfg(feature = "fixture")]
    pub fn set_wave_offset(&mut self, wave_offset: usize) {
        self.wave_offset = wave_offset;
    }

    /// Leaves nothing behind when the app exits: media gets its volume back
    /// and any running, stopping, or unsaved recording is dropped.
    pub fn shut_down(&mut self, cx: &App) {
        if let Some((cancel, cancel_tx)) = self.active_command_cancel.take() {
            cancel.store(true, Ordering::SeqCst);
            cancel_tx.close();
        }
        let backend = backend::backend(cx);

        self.media_epoch.fetch_add(1, Ordering::SeqCst);
        let _media = self.media_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(error) = backend.restore_media_after_recording() {
            log::error!(target: "voice", "restore_media_on_exit_failed error={error}");
        }
        drop(_media);
        let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let paths_to_discard = {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.shutting_down = true;
            std::mem::take(&mut pending.paths)
        };
        // Block new recordings and Parakeet scratch WAVs before deleting any
        // files so a worker thread cannot create a scratch WAV afterward.
        backend.begin_shutdown();

        if self.dictation.recording.is_some() || self.dictation.starting || self.dictation.stopping
        {
            if let Ok(audio_path) = backend.stop_recording() {
                let _ = backend.discard_recording(&audio_path);
            }
        }

        for path in paths_to_discard {
            let _ = backend.discard_recording(&path);
        }
    }

    fn handle_event(&mut self, event: &AppEvent, cx: &mut Context<Self>) {
        match event {
            AppEvent::AudioLevel(level) => {
                self.audio_level = *level;
                cx.notify();
            }
            AppEvent::LearningStepActive(active) => {
                self.learning_active = *active;
                self.plan_hotkeys(*active || self.onboarding_complete, false, cx);
                self.cancel_unstoppable_recording(cx);
            }
            AppEvent::KeyboardKeyPressed { key_code } => {
                if *key_code == ESCAPE_KEY_CODE {
                    if self.active_start.is_some() {
                        self.cancel_pending_start(cx);
                    }
                    return;
                }
                if !self.hotkeys_live() {
                    return;
                }
                if self
                    .active_start
                    .is_some_and(|start| start.mode == RecordingMode::Hold)
                {
                    self.cancel_pending_start(cx);
                    return;
                }
                if let Some(command) = self.dictation.other_key_pressed() {
                    self.run(command, cx);
                }
            }
            // The default output may have moved; the next cue must not play
            // into a device that is gone.
            AppEvent::AudioDevicesChanged => sounds::reset_output(),
            AppEvent::RecordingError {
                message,
                recording_id,
                stall,
            } => self.recording_failed(message, *recording_id, *stall, cx),
            _ => {}
        }
    }

    fn handle_hotkey(&mut self, event: HotkeyEvent, cx: &mut Context<Self>) {
        if matches!(event, HotkeyEvent::Escape) && self.active_start.is_some() {
            self.cancel_pending_start(cx);
            return;
        }
        if matches!(event, HotkeyEvent::Released(HotkeyRole::Hold))
            && self
                .active_start
                .is_some_and(|start| start.mode == RecordingMode::Hold)
        {
            self.cancel_pending_start(cx);
            return;
        }
        // A quick second press of Command while startup (selection capture or
        // mic open) is still in flight cancels the pending Command start.
        if matches!(event, HotkeyEvent::Pressed(HotkeyRole::Command))
            && self
                .active_start
                .is_some_and(|start| start.mode == RecordingMode::Command)
        {
            self.cancel_pending_start(cx);
            return;
        }

        let command = match event {
            HotkeyEvent::Escape => Some(self.dictation.escape_pressed()),
            _ if !self.hotkeys_live() => None,
            HotkeyEvent::Pressed(HotkeyRole::Toggle) => self.dictation.toggle_pressed(),
            HotkeyEvent::Pressed(HotkeyRole::Command) if Self::command_enabled(cx) => {
                self.dictation.command_pressed()
            }
            HotkeyEvent::Pressed(HotkeyRole::Command) => None,
            HotkeyEvent::Pressed(HotkeyRole::Hold) if Self::hold_enabled(cx) => {
                self.dictation.hold_pressed()
            }
            HotkeyEvent::Pressed(HotkeyRole::Hold) => None,
            HotkeyEvent::Released(HotkeyRole::Hold) => self.dictation.hold_released(),
            HotkeyEvent::Released(HotkeyRole::Toggle | HotkeyRole::Command) => None,
        };

        if let Some(command) = command {
            self.run(command, cx);
        }
    }

    fn run(&mut self, command: Command, cx: &mut Context<Self>) {
        match command {
            Command::Start(mode) => self.start_recording(mode, cx),
            Command::Stop => self.stop_recording(cx),
            Command::Cancel => self.cancel_recording(cx),
            Command::DismissError => self.dismiss_error(cx),
        }
    }

    /// Dictation can be started once onboarding is done, and while its step
    /// for trying dictation is showing.
    fn hotkeys_live(&self) -> bool {
        self.onboarding_complete || self.learning_active
    }

    fn hold_enabled(cx: &App) -> bool {
        dictation_hotkeys(SettingsStore::get(cx)).1.is_some()
    }

    fn command_enabled(cx: &App) -> bool {
        dictation_hotkeys(SettingsStore::get(cx)).2.is_some()
    }

    fn mode_allowed(&self, mode: RecordingMode, cx: &App) -> bool {
        if !self.hotkeys_live() {
            return false;
        }
        match mode {
            RecordingMode::Toggle => true,
            RecordingMode::Hold => Self::hold_enabled(cx),
            RecordingMode::Command => Self::command_enabled(cx),
        }
    }

    fn settings_changed(&mut self, cx: &mut Context<Self>) {
        let settings = SettingsStore::get(cx);
        let now_complete = settings.onboarding_complete;
        let save_history = settings.save_transcription_history;
        let finished_onboarding = !self.onboarding_complete && now_complete;
        self.onboarding_complete = now_complete;

        if !save_history {
            self.recording_save_history = false;
            self.active_transcriptions.retain(|flag| {
                let Some(flag) = flag.upgrade() else {
                    return false;
                };
                *flag.lock().unwrap_or_else(|e| e.into_inner()) = false;
                true
            });
            if let Some(retry) = self
                .dictation
                .error
                .as_mut()
                .and_then(|error| error.retry.take())
            {
                self.discard_pending_async(retry.audio_path, cx);
                cx.notify();
            }
        }

        self.plan_hotkeys(
            now_complete || self.learning_active,
            finished_onboarding,
            cx,
        );
        self.cancel_unstoppable_recording(cx);
    }

    /// Brings the registered hotkeys in line with the settings.
    fn plan_hotkeys(&mut self, live: bool, force: bool, cx: &mut Context<Self>) {
        let (toggle, hold, command) = dictation_hotkeys(SettingsStore::get(cx));
        let plan = hotkey_plan(
            live,
            &toggle,
            hold.as_deref(),
            command.as_deref(),
            self.hotkeys.read(cx).registered(),
            force,
        );

        self.hotkeys.update(cx, |hotkeys, cx| match plan {
            HotkeyPlan::Register {
                toggle,
                hold,
                command,
            } => hotkeys.register_dictation(toggle, hold, command, force, cx),
            HotkeyPlan::Unregister => hotkeys.unregister_dictation(cx),
            HotkeyPlan::Keep => {}
        });
    }

    fn set_recording(&mut self, mode: Option<RecordingMode>, cx: &mut Context<Self>) {
        self.dictation.recording = mode;
        cx.notify();

        if mode.is_none() {
            self.wave_timer = None;
        } else if self.wave_timer.is_none() && !animations_frozen() {
            self.wave_timer = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(WAVE_STEP).await;

                    let moved = this.update(cx, |this, cx| {
                        this.wave_offset = next_wave_offset(this.wave_offset);
                        cx.notify();
                    });
                    if moved.is_err() {
                        break;
                    }
                }
            }));
        }
    }

    fn set_escape(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.hotkeys
            .update(cx, |hotkeys, cx| hotkeys.set_escape(enabled, cx));
    }

    /// Deletes `audio_path` in the background and untracks it from `pending`
    /// only after deletion succeeds, so a failed deletion or an immediate quit
    /// still cleans it up during shutdown.
    fn discard_pending_async(&self, audio_path: PathBuf, cx: &App) {
        let lifecycle = self.lifecycle.clone();
        let pending = self.pending.clone();
        backend::call(cx, move |backend| {
            let _lifecycle = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            match backend.discard_recording(&audio_path) {
                Ok(()) => {
                    pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .untrack(&audio_path);
                }
                Err(error) => {
                    log::warn!(target: "voice", "discard_recording_failed error={error}");
                }
            }
        })
        .detach();
    }

    fn clear_error_state(&mut self, cx: &App) {
        self.error_hide_timer = None;
        if let Some(retry) = self.dictation.error.take().and_then(|error| error.retry) {
            if !retry.retention.allowed() || !SettingsStore::get(cx).save_transcription_history {
                self.discard_pending_async(retry.audio_path, cx);
            } else {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .untrack(&retry.audio_path);
            }
        }
    }

    fn cancel_pending_media_quiet(&mut self) {
        self.media_quiet_timer = None;
        self.media_epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Quiets other apps' audio `delay` from now, if the settings ask for it
    /// and the recording still runs then.
    fn schedule_media_quiet(&mut self, delay: Duration, cx: &mut Context<Self>) {
        self.cancel_pending_media_quiet();

        let settings = SettingsStore::get(cx);
        if !settings.mute_media_while_recording && !settings.muffle_media_while_recording {
            return;
        }
        if delay.is_zero() {
            self.quiet_media(cx);
            return;
        }

        self.media_quiet_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;

            this.update(cx, |this, cx| {
                if this.dictation.recording.is_some() {
                    this.quiet_media(cx);
                }
            })
            .ok();
        }));
    }

    /// Nothing waits for this: the recording already runs, and muffling
    /// fades on a thread of the backend.
    fn quiet_media(&self, cx: &App) {
        let settings = SettingsStore::get(cx);
        let mute = settings.mute_media_while_recording;
        let muffle = settings.muffle_media_while_recording;
        if !mute && !muffle {
            return;
        }

        let epoch = self.media_epoch.load(Ordering::SeqCst);
        let media_epoch = self.media_epoch.clone();
        let media_lock = self.media_lock.clone();

        backend::call(cx, move |backend| {
            let _guard = media_lock.lock().unwrap_or_else(|e| e.into_inner());
            if media_epoch.load(Ordering::SeqCst) != epoch {
                return;
            }
            if mute {
                let _ = backend.mute_media_for_recording();
            } else {
                backend.muffle_media_for_recording();
            }
        })
        .detach();
    }

    fn restore_media(&self, cx: &App) -> Task<()> {
        Self::restore_media_with(&self.media_lock, &self.media_epoch, cx)
    }

    fn restore_media_with(
        media_lock: &Arc<Mutex<()>>,
        media_epoch: &Arc<AtomicU64>,
        cx: &App,
    ) -> Task<()> {
        media_epoch.fetch_add(1, Ordering::SeqCst);
        let media_lock = media_lock.clone();
        let restore = backend::call(cx, move |backend| {
            let _guard = media_lock.lock().unwrap_or_else(|e| e.into_inner());
            backend.restore_media_after_recording()
        });

        cx.background_spawn(async move {
            if let Err(error) = restore.await {
                log::error!(target: "voice", "restore_media_failed error={error}");
            }
        })
    }

    fn start_recording(&mut self, mode: RecordingMode, cx: &mut Context<Self>) {
        if self.dictation.recording.is_some()
            || self.dictation.stopping
            || self.dictation.starting
            || self.dictation.loading
        {
            return;
        }

        self.dictation.starting = true;
        self.next_start_id += 1;
        let start_id = self.next_start_id;
        self.active_start = Some(ActiveStart {
            id: start_id,
            mode,
            phase: StartPhase::OpeningMic,
        });
        self.recording_save_history = SettingsStore::get(cx).save_transcription_history;
        self.recording_is_practice = self.learning_active || !self.onboarding_complete;
        self.clear_error_state(cx);
        self.cancel_pending_media_quiet();
        // Register Escape right away so it can cancel even a pending start
        // when no modifier-only shortcut started the system key watcher.
        self.set_escape(true, cx);
        self.window = WindowRequest {
            visible: true,
            width: match mode {
                RecordingMode::Toggle => WINDOW_WIDTH_HANDS_FREE,
                RecordingMode::Hold => WINDOW_WIDTH_COMPACT,
                RecordingMode::Command => WINDOW_WIDTH_COMMAND_HANDS_FREE,
            },
        };
        cx.notify();
        log::info!(target: "voice", "start_recording_started mode={}", mode.name());

        // The cue plays before the microphone is set up: quieting media for
        // the recording would cut off a cue started any later.
        let cue_started_at = SettingsStore::get(cx).recording_sounds_enabled.then(|| {
            sounds::play(Cue::Scan);
            Instant::now()
        });

        self.target = Target::default();
        self.target_identity = TargetIdentity::default();
        self.selected_text = None;
        self.pending_context = None;
        self.pending_domain = None;
        self.pending_screen_context = None;
        let lifecycle = self.lifecycle.clone();
        let pending = self.pending.clone();
        // The native workers defer speculative loads on memory-constrained Macs.
        let cleanup_enabled =
            mode != RecordingMode::Command && SettingsStore::get(cx).text_cleanup_enabled;
        let warm_command_provider = (mode == RecordingMode::Command)
            .then(|| SettingsStore::get(cx).command_provider.clone());
        backend::call(cx, move |backend| {
            backend.warm_active_model();
            if cleanup_enabled {
                backend.warm_cleanup_model();
            }
        })
        .detach();
        if let Some(preferred_provider) = warm_command_provider {
            backend::call(cx, move |backend| {
                backend.warm_command_provider(preferred_provider);
            })
            .detach();
        }

        // Capture target identity/selection concurrently with microphone setup
        // so slow Accessibility or browser calls never delay audio recording
        // after the ready cue plays.
        let context_task = if mode == RecordingMode::Command {
            backend::call(cx, |backend| backend.capture_command_context())
        } else {
            backend::call(cx, |backend| {
                backend.get_frontmost_app_fast().map(|frontmost| backend::CommandContext {
                    frontmost,
                    selected_text: None,
                    target: TargetIdentity::default(),
                })
            })
        };
        let (ctx_tx, ctx_rx) = async_channel::bounded::<backend::CommandContext>(1);
        self.pending_context = Some(ctx_rx);

        cx.spawn(async move |this, cx| {
            let captured = context_task.await.ok().unwrap_or_default();
            let applied = this
                .update(cx, |this, cx| {
                    let owns_start = this
                        .active_start
                        .is_some_and(|s| s.id == start_id && s.phase != StartPhase::CancellingMic);
                    let owns_recording = this.active_recording_id == Some(start_id);
                    if !owns_start && !owns_recording {
                        return false;
                    }
                    this.pending_context = None;
                    this.target = Target::of(captured.frontmost.clone());
                    this.target_identity = captured.target.clone();
                    this.selected_text = captured.selected_text.clone();
                    if mode == RecordingMode::Command
                        && SettingsStore::get(cx).command_screen_context
                    {
                        let expected_target = this.target_identity.clone();
                        let selected_for_ctx = this.selected_text.clone();
                        this.pending_screen_context = Some(backend::call(cx, move |backend| {
                            backend.capture_command_screen_context(
                                &expected_target,
                                selected_for_ctx.as_deref(),
                            )
                        }));
                    } else if mode != RecordingMode::Command
                        && this.target.domain.is_none()
                        && let Some(bundle_id) = this.target.bundle_id.clone()
                    {
                        this.pending_domain = Some(backend::call(cx, move |backend| {
                            backend.get_browser_domain(&bundle_id)
                        }));
                    }
                    true
                })
                .unwrap_or(false);
            if !applied {
                let _ = ctx_tx.try_send(captured);
            }
        })
        .detach();

        let device = SettingsStore::get(cx)
            .selected_microphone_id
            .clone()
            .filter(|device| device != "default");
        let has_selected_microphone = device.is_some();
        let mic_lifecycle = lifecycle.clone();
        let mic_pending = pending.clone();
        let start = backend::call(cx, move |backend| {
            let _lifecycle = mic_lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            if mic_pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .shutting_down
            {
                return Err("shutting down".to_string());
            }
            backend.start_recording(device, start_id)
        });

        cx.spawn(async move |this, cx| {
            if let Err(error) = start.await {
                if pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .shutting_down
                {
                    return Ok(());
                }
                let show_error = this.update(cx, |this, cx| {
                    let Some(active) = this.active_start.filter(|start| start.id == start_id)
                    else {
                        return false;
                    };
                    this.dictation.starting = false;
                    this.active_start = None;
                    this.target = Target::default();
                    this.target_identity = TargetIdentity::default();
                    this.selected_text = None;
                    this.pending_context = None;
                    this.pending_domain = None;
                    this.pending_screen_context = None;
                    if active.phase == StartPhase::CancellingMic {
                        if this.dictation.recording.is_none() && this.dictation.error.is_none() {
                            this.set_escape(false, cx);
                        }
                        if this.dictation.recording.is_none()
                            && !this.dictation.loading
                            && this.dictation.error.is_none()
                        {
                            this.window.visible = false;
                        }
                        cx.notify();
                        return false;
                    }
                    true
                })?;
                if !show_error {
                    return Ok(());
                }
                log::error!(
                    target: "voice",
                    "start_recording_failed error={error} has_selected_microphone={has_selected_microphone}"
                );
                let message = if error == crate::memory::LOW_MEMORY_ERROR {
                    // The backend already reported this with the model and RAM.
                    LOW_MEMORY
                } else {
                    analytics::capture_error(
                        "start_recording_failed",
                        &error,
                        &[("has_selected_microphone", has_selected_microphone.into())],
                    );
                    RECORDING_FAILED
                };
                return Self::show_error(&this, cx, message, RECORDING_ERROR_HIDE, None, None, None)
                    .await;
            }

            let orphaned_stop_gen = this.update(cx, |this, cx| {
                // Only mutate state if this request still owns the start.
                let Some(active) = this.active_start.filter(|start| start.id == start_id) else {
                    return None;
                };
                this.dictation.starting = false;
                this.active_start = None;

                if active.phase == StartPhase::CancellingMic || !this.mode_allowed(mode, cx) {
                    // The start was cancelled while the mic was opening: keep
                    // `stopping` set while tearing down the stream so a new
                    // recording cannot collide with it.
                    this.stop_generation = this.stop_generation.wrapping_add(1);
                    let stop_gen = this.stop_generation;
                    this.dictation.stopping = true;
                    this.target = Target::default();
                    this.target_identity = TargetIdentity::default();
                    this.selected_text = None;
                    this.pending_context = None;
                    this.pending_domain = None;
                    this.pending_screen_context = None;
                    if this.dictation.recording.is_none() && this.dictation.error.is_none() {
                        this.set_escape(false, cx);
                    }
                    this.window.width = WINDOW_WIDTH_COMPACT;
                    cx.notify();
                    return Some(stop_gen);
                }

                this.active_recording_id = Some(start_id);
                this.set_recording(Some(mode), cx);
                this.schedule_media_quiet(media_quiet_delay(cue_started_at, Instant::now()), cx);
                this.set_escape(true, cx);
                log::info!(
                    target: "voice",
                    "start_recording_completed mode={} has_app_context={} has_site_context={} has_selected_microphone={has_selected_microphone}",
                    mode.name(),
                    this.target.bundle_id.is_some(),
                    this.target.domain.is_some(),
                );
                None
            });

            match orphaned_stop_gen {
                Ok(None) => {}
                Ok(Some(stop_gen)) => {
                    let cleanup = cx.update(|cx| {
                        let lifecycle = lifecycle.clone();
                        let pending = pending.clone();
                        backend::call(cx, move |backend| {
                            let _lifecycle = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                            if let Ok(audio_path) = backend.stop_recording() {
                                let tracked = pending
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .track(audio_path.clone());
                                match backend.discard_recording(&audio_path) {
                                    Ok(()) if tracked => {
                                        pending
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .untrack(&audio_path);
                                    }
                                    Ok(()) => {}
                                    Err(error) => {
                                        log::warn!(
                                            target: "voice",
                                            "discard_recording_failed error={error}"
                                        );
                                    }
                                }
                            }
                        })
                    });
                    cleanup.await;
                    this.update(cx, |this, cx| {
                        if this.stop_generation == stop_gen {
                            this.dictation.stopping = false;
                        }
                        if this.dictation.recording.is_none()
                            && !this.dictation.loading
                            && this.dictation.error.is_none()
                        {
                            this.window.visible = false;
                        }
                        cx.notify();
                    })?;
                }
                Err(_) => {
                    let cleanup = cx.update(|cx| {
                        backend::call(cx, move |backend| {
                            let _lifecycle = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                            if let Ok(audio_path) = backend.stop_recording() {
                                let tracked = pending
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .track(audio_path.clone());
                                match backend.discard_recording(&audio_path) {
                                    Ok(()) if tracked => {
                                        pending
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .untrack(&audio_path);
                                    }
                                    Ok(()) => {}
                                    Err(error) => {
                                        log::warn!(
                                            target: "voice",
                                            "discard_recording_failed error={error}"
                                        );
                                    }
                                }
                            }
                        })
                    });
                    cleanup.await;
                }
            }
            Ok(())
        })
        .detach();
    }

    /// Cancels an in-flight recording start before the microphone finishes
    /// opening (or marks it for immediate teardown once `start_recording`
    /// returns).
    fn cancel_pending_start(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.active_start else {
            return;
        };
        match active.phase {
            StartPhase::OpeningMic => {
                // Once `backend.start_recording` is in flight, keep `starting`
                // set until it returns and closes the stream so a new start
                // cannot collide.
                self.active_start = Some(ActiveStart {
                    phase: StartPhase::CancellingMic,
                    ..active
                });
                self.target = Target::default();
                self.target_identity = TargetIdentity::default();
                self.selected_text = None;
                self.pending_context = None;
                self.pending_domain = None;
                self.pending_screen_context = None;
            }
            StartPhase::CancellingMic => return,
        }
        log::warn!(target: "voice", "recording_cancelled mode={}", active.mode.name());
        if self.dictation.recording.is_none() && self.dictation.error.is_none() {
            self.set_escape(false, cx);
        }
        if self.dictation.recording.is_none()
            && !self.dictation.loading
            && self.dictation.error.is_none()
        {
            self.window.visible = false;
        }
        cx.notify();
    }

    /// Cancels a recording (or invalidates an in-flight start) whose hotkey
    /// went away (the onboarding trial step closed, or the optional
    /// hold-to-speak shortcut was disabled): its hotkey could no longer stop it.
    fn cancel_unstoppable_recording(&mut self, cx: &mut Context<Self>) {
        if let Some(active) = self.active_start
            && !self.mode_allowed(active.mode, cx)
        {
            self.cancel_pending_start(cx);
        }

        if let Some(mode) = self.dictation.recording
            && !self.mode_allowed(mode, cx)
        {
            self.cancel_recording(cx);
        }
    }

    pub fn stop_recording(&mut self, cx: &mut Context<Self>) {
        if self.dictation.stopping {
            return;
        }
        let Some(mode) = self.dictation.recording else {
            return;
        };

        let is_command = mode == RecordingMode::Command;
        let is_practice = self.recording_is_practice;
        let stopped_at = Instant::now();
        log::info!(target: "voice", "stop_recording_started mode={}", mode.name());
        self.cancel_pending_media_quiet();
        self.stop_generation = self.stop_generation.wrapping_add(1);
        let stop_gen = self.stop_generation;
        self.dictation.stopping = true;
        self.active_recording_id = None;
        self.set_recording(None, cx);
        let command_cancel = Arc::new(AtomicBool::new(false));
        let (command_cancel_tx, command_cancel_rx) = async_channel::bounded::<()>(1);
        let pre_generation = if is_command {
            // Arm cancellation and keep Escape active immediately while the
            // microphone stops so an Escape press during `stop_recording()`
            // cancels before transcription or CLI execution can start.
            self.loading_generation = self.loading_generation.wrapping_add(1);
            self.dictation.loading = true;
            self.dictation.loading_command = true;
            self.active_command_cancel = Some((command_cancel.clone(), command_cancel_tx));
            self.set_escape(true, cx);
            Some(self.loading_generation)
        } else {
            drop(command_cancel_tx);
            self.set_escape(false, cx);
            None
        };
        self.window.width = if is_command {
            WINDOW_WIDTH_COMMAND_COMPACT
        } else {
            WINDOW_WIDTH_COMPACT
        };

        // Kick off media restore in parallel with stopping the microphone so it
        // never adds to post-speech latency; we still await the final safety
        // restore before clearing `stopping`.
        self.restore_media(cx).detach();
        let media_lock = self.media_lock.clone();
        let media_epoch = self.media_epoch.clone();
        let lifecycle = self.lifecycle.clone();
        let pending = self.pending.clone();

        cx.spawn(async move |this, cx| {
            let stop = cx.update(|cx| {
                let lifecycle = lifecycle.clone();
                let pending = pending.clone();
                backend::call(cx, move |backend| {
                    let _lifecycle = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                    let result = backend.stop_recording();
                    if let Ok(path) = &result {
                        let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
                        if !pending.track(path.clone()) {
                            drop(pending);
                            let _ = backend.discard_recording(path);
                            return Err(StopRecordingError::Other("shutting down".into()));
                        }
                    }
                    result
                })
            });
            match stop.await {
                Ok(audio_path) => {
                    let stop_ms = stopped_at.elapsed().as_millis() as u64;
                    let prep = this.update(cx, |this, cx| {
                        let generation = if let Some(cmd_gen) = pre_generation {
                            if this.loading_generation != cmd_gen
                                || command_cancel.load(Ordering::Acquire)
                            {
                                return None;
                            }
                            cmd_gen
                        } else {
                            this.loading_generation = this.loading_generation.wrapping_add(1);
                            this.dictation.loading = true;
                            this.dictation.loading_command = false;
                            this.loading_generation
                        };
                        cx.notify();
                        let save_history = this.recording_save_history
                            && SettingsStore::get(cx).save_transcription_history;
                        let retention = this.register_transcription(save_history);
                        Some((
                            std::mem::take(&mut this.target),
                            std::mem::take(&mut this.target_identity),
                            this.selected_text.take(),
                            this.pending_context.take(),
                            this.pending_domain.take(),
                            this.pending_screen_context.take(),
                            retention,
                            generation,
                        ))
                    });
                    let Ok(Some((
                        target,
                        target_identity,
                        selected_text,
                        pending_context,
                        pending_domain,
                        pending_screen_context,
                        retention,
                        generation,
                    ))) = prep
                    else {
                        Self::discard_pending(cx, audio_path, &lifecycle, &pending).await;
                        let _ = this.update(cx, |this, cx| {
                            if this.stop_generation == stop_gen {
                                this.dictation.stopping = false;
                                cx.notify();
                            }
                        });
                        return Ok(());
                    };
                    let _ = this.update(cx, |this, cx| {
                        if this.stop_generation == stop_gen {
                            this.dictation.stopping = false;
                            cx.notify();
                        }
                    });
                    Self::transcribe_and_type(
                        &this,
                        cx,
                        audio_path,
                        target,
                        target_identity,
                        is_command,
                        is_practice,
                        generation,
                        command_cancel.clone(),
                        is_command.then_some(command_cancel_rx),
                        selected_text,
                        None,
                        pending_context,
                        pending_domain,
                        pending_screen_context,
                        retention,
                        stopped_at,
                        stop_ms,
                        &lifecycle,
                        &pending,
                    )
                    .await?;
                    let still_current = this
                        .update(cx, |this, _| this.loading_generation == generation)
                        .unwrap_or(false);
                    if !is_command || still_current {
                        cx.update(|cx| Self::restore_media_with(&media_lock, &media_epoch, cx))
                            .await;
                    }
                    return this.update(cx, |this, cx| {
                        if this.loading_generation == generation {
                            this.dictation.loading = false;
                            this.dictation.loading_command = false;
                            if is_command {
                                this.active_command_cancel = None;
                            }
                            if this.dictation.error.is_none()
                                && this.dictation.recording.is_none()
                                && !this.dictation.starting
                            {
                                this.set_escape(false, cx);
                                this.window.visible = false;
                            }
                        }
                        cx.notify();
                        log::info!(target: "voice", "stop_recording_completed");
                    });
                }
                Err(error) => {
                    let cancelled = is_command && command_cancel.load(Ordering::Acquire);
                    if !cancelled
                        && !pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .shutting_down
                    {
                        // Stop cleared active_recording_id, so a queued RecordingError
                        // for this input will be ignored. Report its cause here instead.
                        let message = match error {
                            StopRecordingError::Input { message, stall } => {
                                cx.update(|cx| Self::report_input_error(&message, stall, cx))
                            }
                            StopRecordingError::Other(error) => {
                                log::error!(target: "voice", "stop_recording_failed error={error}");
                                analytics::capture_error("stop_recording_failed", &error, &[]);
                                RECORDING_FAILED
                            }
                        };
                        Self::show_error(
                            &this,
                            cx,
                            message,
                            RECORDING_ERROR_HIDE,
                            None,
                            None,
                            pre_generation.map(|g| (g, command_cancel.clone())),
                        )
                        .await?;
                    }
                }
            }

            let still_current = pre_generation.is_none_or(|cmd_gen| {
                this.update(cx, |this, _| {
                    this.loading_generation == cmd_gen && !command_cancel.load(Ordering::Acquire)
                })
                .unwrap_or(false)
            });
            if !is_command || still_current {
                cx.update(|cx| Self::restore_media_with(&media_lock, &media_epoch, cx))
                    .await;
            }
            this.update(cx, |this, cx| {
                if this.stop_generation == stop_gen {
                    this.dictation.stopping = false;
                }
                if let Some(cmd_gen) = pre_generation {
                    if this.loading_generation != cmd_gen {
                        cx.notify();
                        return;
                    }
                    this.dictation.loading = false;
                    this.dictation.loading_command = false;
                    this.active_command_cancel = None;
                }
                if this.dictation.error.is_none()
                    && !this.dictation.loading
                    && this.dictation.recording.is_none()
                    && !this.dictation.starting
                {
                    this.set_escape(false, cx);
                    this.window.visible = false;
                }
                cx.notify();
                log::info!(target: "voice", "stop_recording_completed");
            })
        })
        .detach();
    }

    pub fn cancel_recording(&mut self, cx: &mut Context<Self>) {
        if self.dictation.recording.is_none()
            && self.dictation.loading
            && self.dictation.loading_command
        {
            self.cancel_command_loading(cx);
            return;
        }
        if self.dictation.stopping {
            return;
        }
        let Some(mode) = self.dictation.recording else {
            return;
        };

        log::warn!(target: "voice", "recording_cancelled mode={}", mode.name());
        self.cancel_pending_media_quiet();
        self.stop_generation = self.stop_generation.wrapping_add(1);
        let stop_gen = self.stop_generation;
        self.dictation.stopping = true;
        self.active_recording_id = None;
        self.set_recording(None, cx);
        self.target = Target::default();
        self.target_identity = TargetIdentity::default();
        self.selected_text = None;
        self.pending_context = None;
        self.pending_domain = None;
        self.pending_screen_context = None;
        self.set_escape(false, cx);
        self.window.width = WINDOW_WIDTH_COMPACT;

        let restore = self.restore_media(cx);
        let lifecycle = self.lifecycle.clone();
        let pending = self.pending.clone();

        cx.spawn(async move |this, cx| {
            restore.await;

            let stop_and_discard = cx.update(|cx| {
                backend::call(cx, move |backend| {
                    let _lifecycle = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                    if let Ok(audio_path) = backend.stop_recording() {
                        let tracked = pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .track(audio_path.clone());
                        match backend.discard_recording(&audio_path) {
                            Ok(()) if tracked => {
                                pending
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .untrack(&audio_path);
                            }
                            Ok(()) => {}
                            Err(error) => {
                                log::warn!(
                                    target: "voice",
                                    "discard_recording_failed error={error}"
                                );
                            }
                        }
                    }
                })
            });
            stop_and_discard.await;

            this.update(cx, |this, cx| {
                if this.stop_generation == stop_gen {
                    this.dictation.stopping = false;
                }
                if this.dictation.recording.is_none()
                    && !this.dictation.starting
                    && !this.dictation.loading
                    && this.dictation.error.is_none()
                {
                    this.window.visible = false;
                }
                cx.notify();
            })
        })
        .detach();
    }

    fn cancel_command_loading(&mut self, cx: &mut Context<Self>) {
        log::warn!(target: "command", "command_loading_cancelled");
        if let Some((cancel, cancel_tx)) = self.active_command_cancel.take() {
            cancel.store(true, Ordering::SeqCst);
            cancel_tx.close();
        }
        self.loading_generation = self.loading_generation.wrapping_add(1);
        self.dictation.loading = false;
        self.dictation.loading_command = false;
        // Keep `self.dictation.stopping` untouched if `stop_recording()` is
        // still closing the microphone; its completion clears it so an
        // immediate restart cannot race ahead of the backend stop.
        self.target = Target::default();
        self.target_identity = TargetIdentity::default();
        self.selected_text = None;
        self.pending_context = None;
        self.pending_domain = None;
        self.pending_screen_context = None;
        if self.dictation.error.is_none() {
            self.set_escape(false, cx);
            self.window.width = WINDOW_WIDTH_COMPACT;
            if self.dictation.recording.is_none() && !self.dictation.starting {
                self.window.visible = false;
            }
        }
        backend::call(cx, |backend| backend.cancel_command()).detach();
        cx.notify();
    }

    /// The microphone stream died. The recorder has reset itself already;
    /// this resets the state here, so the next press of a hotkey starts
    /// afresh, and reports the failure.
    fn recording_failed(
        &mut self,
        message: &str,
        recording_id: Option<u64>,
        stall: Option<backend::InputStall>,
        cx: &mut Context<Self>,
    ) {
        log::error!(
            target: "voice",
            "recording_error_event recording_id={recording_id:?} message={message}"
        );
        if let Some(id) = recording_id {
            let matches_recording = self.active_recording_id == Some(id);
            let matches_live_start = self
                .active_start
                .is_some_and(|start| start.id == id && start.phase == StartPhase::OpeningMic);
            if !matches_recording && !matches_live_start {
                return;
            }
        } else {
            if self
                .active_start
                .is_some_and(|start| start.phase != StartPhase::OpeningMic)
                && self.dictation.recording.is_none()
            {
                return;
            }
            if self.dictation.recording.is_none() && !self.dictation.starting {
                return;
            }
        }

        let error_key = Self::report_input_error(message, stall, cx);
        self.active_recording_id = None;
        self.set_recording(None, cx);
        self.target = Target::default();
        self.target_identity = TargetIdentity::default();
        self.selected_text = None;
        self.pending_context = None;
        self.pending_domain = None;
        self.pending_screen_context = None;
        self.dictation.starting = false;
        self.active_start = None;
        self.stop_generation = self.stop_generation.wrapping_add(1);
        self.dictation.stopping = false;
        self.dictation.loading = false;
        self.dictation.loading_command = false;

        let restore = self.restore_media(cx);

        cx.spawn(async move |this, cx| {
            restore.await;
            Self::show_error(&this, cx, error_key, RECORDING_ERROR_HIDE, None, None, None).await
        })
        .detach();
    }

    fn report_input_error(
        message: &str,
        stall: Option<backend::InputStall>,
        cx: &App,
    ) -> &'static str {
        let error_key = if stall.is_some_and(|s| s.pressure.elevated()) {
            LOW_MEMORY
        } else {
            RECORDING_FAILED
        };
        analytics::capture_error(
            "recording_error_event",
            message,
            &[
                (
                    "memory_pressure",
                    serde_json::json!(stall.map(|s| s.pressure)),
                ),
                (
                    "callback_age_ms",
                    stall.and_then(|s| s.callback_age_ms).into(),
                ),
                (
                    "processed_age_ms",
                    stall.and_then(|s| s.processed_age_ms).into(),
                ),
                ("ram_gib", crate::memory::physical_gib().into()),
                (
                    "cleanup_enabled",
                    SettingsStore::get(cx).text_cleanup_enabled.into(),
                ),
            ],
        );
        error_key
    }

    /// Creates and tracks a retention flag for an in-flight dictation (and any
    /// retry prompt it produces) so an opt-out at any point permanently marks
    /// it for discard.
    fn register_transcription(&mut self, initial: bool) -> HistoryRetention {
        let retention = HistoryRetention::new(initial);
        self.active_transcriptions
            .retain(|flag| flag.strong_count() > 0);
        self.active_transcriptions.push(retention.downgrade());
        retention
    }

    /// Discards `audio_path` and untracks it from `pending` only if deletion
    /// succeeds, so shutdown retries cleanup if deletion failed.
    async fn discard_pending(
        cx: &mut AsyncApp,
        audio_path: PathBuf,
        lifecycle: &Arc<Mutex<()>>,
        pending: &Arc<Mutex<PendingRecordings>>,
    ) {
        let discard = cx.update(|cx| {
            let lifecycle = lifecycle.clone();
            let pending = pending.clone();
            backend::call(cx, move |backend| {
                let _lifecycle = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                match backend.discard_recording(&audio_path) {
                    Ok(()) => {
                        pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .untrack(&audio_path);
                    }
                    Err(error) => {
                        log::warn!(target: "voice", "discard_recording_failed error={error}");
                    }
                }
            })
        });
        discard.await;
    }

    async fn await_bounded_context(
        rx: async_channel::Receiver<backend::CommandContext>,
        timeout: Duration,
        cancel_rx: Option<&async_channel::Receiver<()>>,
        cx: &AsyncApp,
    ) -> Option<backend::CommandContext> {
        let recv = std::pin::pin!(rx.recv());
        let timer = std::pin::pin!(cx.background_executor().timer(timeout));
        if let Some(cancel_rx) = cancel_rx {
            let cancel = std::pin::pin!(cancel_rx.recv());
            let wait = std::pin::pin!(futures_util::future::select(recv, timer));
            match futures_util::future::select(wait, cancel).await {
                futures_util::future::Either::Left((
                    futures_util::future::Either::Left((result, _)),
                    _,
                )) => result.ok(),
                futures_util::future::Either::Left((
                    futures_util::future::Either::Right(_),
                    _,
                )) => {
                    log::warn!(target: "voice", "context_capture_wait_timed_out");
                    None
                }
                futures_util::future::Either::Right(_) => None,
            }
        } else {
            match futures_util::future::select(recv, timer).await {
                futures_util::future::Either::Left((result, _)) => result.ok(),
                futures_util::future::Either::Right(_) => {
                    log::warn!(target: "voice", "context_capture_wait_timed_out");
                    None
                }
            }
        }
    }

    async fn await_bounded_domain(
        task: Task<backend::CommandResult<Option<String>>>,
        timeout: Duration,
        cx: &AsyncApp,
    ) -> Option<String> {
        let task = std::pin::pin!(task);
        let timer = std::pin::pin!(cx.background_executor().timer(timeout));
        match futures_util::future::select(task, timer).await {
            futures_util::future::Either::Left((result, _)) => result.ok().flatten(),
            futures_util::future::Either::Right(_) => {
                log::warn!(target: "voice", "domain_lookup_wait_timed_out");
                None
            }
        }
    }

    /// Transcribes the recording at `audio_path`, optionally runs it through
    /// Command Mode's selected local AI CLI when `is_command` is true, validates
    /// that focus stayed on the original target before pasting (or offers a
    /// `[COPY]` pill when focus moved or the target cannot safely accept paste),
    /// and persists history while `retention` remains allowed.
    async fn await_bounded_screen_context(
        task: Option<Task<backend::CommandResult<Option<String>>>>,
        timeout: Duration,
        cancel_rx: Option<&async_channel::Receiver<()>>,
        cx: &AsyncApp,
    ) -> Option<String> {
        let task = task?;
        let timer = cx.background_executor().timer(timeout);
        let task = std::pin::pin!(task);
        let timer = std::pin::pin!(timer);
        if let Some(cancel_rx) = cancel_rx {
            let cancel = std::pin::pin!(cancel_rx.recv());
            let wait = std::pin::pin!(futures_util::future::select(task, timer));
            match futures_util::future::select(wait, cancel).await {
                futures_util::future::Either::Left((
                    futures_util::future::Either::Left((result, _)),
                    _,
                )) => result.ok().flatten(),
                futures_util::future::Either::Left((
                    futures_util::future::Either::Right(_),
                    _,
                )) => {
                    log::warn!(target: "command", "screen_context_wait_timed_out");
                    None
                }
                futures_util::future::Either::Right(_) => None,
            }
        } else {
            match futures_util::future::select(task, timer).await {
                futures_util::future::Either::Left((result, _)) => result.ok().flatten(),
                futures_util::future::Either::Right(_) => {
                    log::warn!(target: "command", "screen_context_wait_timed_out");
                    None
                }
            }
        }
    }

    fn command_cancelled(
        this: &WeakEntity<Self>,
        cx: &mut AsyncApp,
        is_command: bool,
        generation: u64,
    ) -> bool {
        is_command
            && !this
                .update(cx, |this, _| this.loading_generation == generation)
                .unwrap_or(false)
    }

    #[allow(clippy::too_many_arguments)]
    async fn transcribe_and_type(
        this: &WeakEntity<Self>,
        cx: &mut AsyncApp,
        audio_path: PathBuf,
        mut target: Target,
        mut target_identity: TargetIdentity,
        is_command: bool,
        is_practice: bool,
        generation: u64,
        command_cancel: Arc<AtomicBool>,
        command_cancel_rx: Option<async_channel::Receiver<()>>,
        mut selected_text: Option<String>,
        screen_context: Option<String>,
        pending_context: Option<async_channel::Receiver<backend::CommandContext>>,
        mut pending_domain: Option<Task<backend::CommandResult<Option<String>>>>,
        mut pending_screen_context: Option<Task<backend::CommandResult<Option<String>>>>,
        retention: HistoryRetention,
        stopped_at: Instant,
        stop_ms: u64,
        lifecycle: &Arc<Mutex<()>>,
        pending: &Arc<Mutex<PendingRecordings>>,
    ) -> Result<()> {
        if Self::command_cancelled(this, cx, is_command, generation)
            || (is_command && command_cancel.load(Ordering::Acquire))
        {
            Self::discard_pending(cx, audio_path, lifecycle, pending).await;
            return Ok(());
        }

        let context_timeout = if is_command {
            Duration::from_millis(1200)
        } else {
            Duration::from_millis(400)
        };
        if let Some(ctx_rx) = pending_context
            && let Some(captured) =
                Self::await_bounded_context(ctx_rx, context_timeout, command_cancel_rx.as_ref(), cx)
                    .await
        {
            target = Target::of(captured.frontmost);
            target_identity = captured.target;
            selected_text = captured.selected_text;
            if is_command
                && pending_screen_context.is_none()
                && screen_context.is_none()
                && cx.update(|cx| SettingsStore::get(cx).command_screen_context)
            {
                let expected_target = target_identity.clone();
                let selected_for_ctx = selected_text.clone();
                pending_screen_context = Some(cx.update(|cx| {
                    backend::call(cx, move |backend| {
                        backend.capture_command_screen_context(
                            &expected_target,
                            selected_for_ctx.as_deref(),
                        )
                    })
                }));
            } else if !is_command
                && target.domain.is_none()
                && pending_domain.is_none()
                && let Some(bundle_id) = target.bundle_id.clone()
            {
                pending_domain = Some(cx.update(|cx| {
                    backend::call(cx, move |backend| backend.get_browser_domain(&bundle_id))
                }));
            }
        }

        if Self::command_cancelled(this, cx, is_command, generation)
            || (is_command && command_cancel.load(Ordering::Acquire))
        {
            // Transcription never started, so discard the pending WAV
            // unconditionally even when history saving (`retain_recording`) is off.
            Self::discard_pending(cx, audio_path, lifecycle, pending).await;
            return Ok(());
        }

        if target.domain.is_none()
            && let Some(domain_task) = pending_domain
            && let Some(domain) =
                Self::await_bounded_domain(domain_task, Duration::from_millis(400), cx).await
        {
            target.domain = Some(domain.clone());
            if target_identity.domain.is_none() {
                target_identity.domain = Some(domain);
            }
        }

        let retain_recording = retention.allowed();
        if Self::command_cancelled(this, cx, is_command, generation)
            || (is_command && command_cancel.load(Ordering::Acquire))
        {
            // Transcription never started, so discard the pending WAV
            // unconditionally even when history saving (`retain_recording`) is off.
            Self::discard_pending(cx, audio_path, lifecycle, pending).await;
            return Ok(());
        }
        let style = if is_command {
            "default".to_string()
        } else {
            cx.update(|cx| SettingsStore::get(cx).default_style.clone())
        };
        // Start transcription immediately without blocking on optional
        // Accessibility screen-context capture.
        let transcription = cx.update(|cx| {
            let (audio_path, target, style) = (audio_path.clone(), target.clone(), style.clone());
            let pending = pending.clone();
            backend::call(cx, move |backend| {
                let result = backend.transcribe_audio(
                    audio_path.clone(),
                    target.bundle_id,
                    target.app_name,
                    target.domain,
                    style,
                    retain_recording,
                    is_command,
                );
                if !retain_recording && backend.discard_recording(&audio_path).is_ok() {
                    pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .untrack(&audio_path);
                }
                result
            })
        });

        let mut result = match transcription.await {
            Ok(result) => {
                if Self::command_cancelled(this, cx, is_command, generation) {
                    if retain_recording {
                        Self::discard_pending(cx, audio_path, lifecycle, pending).await;
                    }
                    return Ok(());
                }
                result
            }
            Err(error) => {
                if Self::command_cancelled(this, cx, is_command, generation) {
                    if retain_recording {
                        Self::discard_pending(cx, audio_path, lifecycle, pending).await;
                    }
                    return Ok(());
                }
                log::error!(target: "voice", "transcription_failed error={error}");
                let low_memory = error == crate::memory::LOW_MEMORY_ERROR;
                if !low_memory {
                    analytics::capture_error(
                        "transcription_failed",
                        &error,
                        &[("is_command", is_command.into())],
                    );
                }
                let unsupported_cpu = error == crate::backend::native::UNSUPPORTED_CPU_ERROR;
                let (save_history, screen_context_enabled) = cx.update(|cx| {
                    let s = SettingsStore::get(cx);
                    (s.save_transcription_history, s.command_screen_context)
                });
                let keep_for_retry = !unsupported_cpu && retention.allowed() && save_history;
                let retry = if keep_for_retry {
                    let retry_screen_context = if is_command && screen_context_enabled {
                        if screen_context.is_some() {
                            screen_context
                        } else {
                            Self::await_bounded_screen_context(
                                pending_screen_context,
                                Duration::from_millis(50),
                                command_cancel_rx.as_ref(),
                                cx,
                            )
                            .await
                        }
                    } else {
                        None
                    };
                    Some(Retry {
                        audio_path,
                        target,
                        target_identity,
                        is_command,
                        is_practice,
                        selected_text,
                        screen_context: retry_screen_context,
                        retention,
                    })
                } else {
                    if retain_recording {
                        Self::discard_pending(cx, audio_path, lifecycle, pending).await;
                    }
                    None
                };
                let message = if low_memory {
                    LOW_MEMORY
                } else if unsupported_cpu {
                    UNSUPPORTED_CPU
                } else {
                    TRANSCRIPTION_FAILED
                };
                // Give the user time to quit other apps before retrying.
                let timeout = if low_memory && retry.is_some() {
                    Duration::from_secs(30)
                } else {
                    TRANSCRIPTION_ERROR_HIDE
                };
                return Self::show_error(
                    this,
                    cx,
                    message,
                    timeout,
                    retry,
                    None,
                    is_command.then(|| (generation, command_cancel.clone())),
                )
                .await;
            }
        };

        // Silent or empty clip: discard cleanly without saving an empty row or
        // pasting nothing.
        if result.text.trim().is_empty() {
            if retain_recording {
                Self::discard_pending(cx, audio_path, lifecycle, pending).await;
            }
            log::info!(
                target: "voice",
                "transcription_empty processing_time_ms={} audio_duration_ms={:?}",
                result.processing_time_ms,
                result.audio_duration_ms
            );
            return Ok(());
        }

        if is_command {
            let screen_context_enabled_before_wait =
                cx.update(|cx| SettingsStore::get(cx).command_screen_context);
            let screen_context = if !screen_context_enabled_before_wait {
                None
            } else if screen_context.is_some() {
                screen_context
            } else {
                Self::await_bounded_screen_context(
                    pending_screen_context,
                    Duration::from_millis(350),
                    command_cancel_rx.as_ref(),
                    cx,
                )
                .await
            };
            if Self::command_cancelled(this, cx, is_command, generation) {
                if retain_recording {
                    Self::discard_pending(cx, audio_path, lifecycle, pending).await;
                }
                return Ok(());
            }
            log::info!(
                target: "command",
                "screen_context_dispatch enabled={} present={} chars={}",
                screen_context_enabled_before_wait,
                screen_context.is_some(),
                screen_context.as_ref().map_or(0, |s| s.chars().count())
            );
            let instruction = result.text.clone();
            let command_run = cx.update(|cx| {
                let s = SettingsStore::get(cx);
                let provider_id = s.command_provider.clone();
                let provider_configs = s.command_provider_configs.clone();
                // Recheck the live toggle synchronously at dispatch so turning
                // Screen Context off during the bounded capture wait never
                // sends captured screen text.
                let live_screen_context = s
                    .command_screen_context
                    .then(|| screen_context.clone())
                    .flatten();
                let selected_text = selected_text.clone();
                let app_name = target.app_name.clone();
                let domain = target.domain.clone();
                let cancel = command_cancel.clone();
                backend::call(cx, move |backend| {
                    backend.run_command(
                        provider_id,
                        provider_configs,
                        instruction,
                        selected_text,
                        live_screen_context,
                        app_name,
                        domain,
                        cancel,
                    )
                })
            });

            match command_run.await {
                Ok(outcome) => {
                    if Self::command_cancelled(this, cx, is_command, generation)
                        || command_cancel.load(Ordering::Acquire)
                    {
                        if retain_recording {
                            Self::discard_pending(cx, audio_path, lifecycle, pending).await;
                        }
                        return Ok(());
                    }
                    result.word_count = outcome.output.split_whitespace().count() as i64;
                    result.processing_time_ms += outcome.processing_time_ms;
                    result.text = outcome.output;
                }
                Err(error) => {
                    if Self::command_cancelled(this, cx, is_command, generation)
                        || command_cancel.load(Ordering::Acquire)
                        || error == "Command cancelled."
                    {
                        if retain_recording {
                            Self::discard_pending(cx, audio_path, lifecycle, pending).await;
                        }
                        return Ok(());
                    }
                    // Structured error code & provider were already logged inside
                    // `command_cli::run_command`; never echo raw CLI error lines here.
                    let message_key = command_error_key(&error);
                    let (save_history, retry_context_enabled) = cx.update(|cx| {
                        let s = SettingsStore::get(cx);
                        (s.save_transcription_history, s.command_screen_context)
                    });
                    let keep_for_retry = retention.allowed() && save_history;
                    let retry = if keep_for_retry {
                        Some(Retry {
                            audio_path,
                            target,
                            target_identity,
                            is_command,
                            is_practice,
                            selected_text,
                            screen_context: retry_context_enabled.then_some(screen_context).flatten(),
                            retention,
                        })
                    } else {
                        if retain_recording {
                            Self::discard_pending(cx, audio_path, lifecycle, pending).await;
                        }
                        None
                    };
                    return Self::show_error(
                        this,
                        cx,
                        message_key,
                        TRANSCRIPTION_ERROR_HIDE,
                        retry,
                        None,
                        Some((generation, command_cancel.clone())),
                    )
                    .await;
                }
            }
        }

        // Insert text BEFORE saving to SQLite and pruning recordings so the
        // user sees their text immediately.
        let character_count = result.text.encode_utf16().count();
        let insert_started = Instant::now();

        let (insert_ms, post_speech_ms, inserted) = if is_command {
            if Self::command_cancelled(this, cx, is_command, generation)
                || command_cancel.load(Ordering::Acquire)
            {
                if retain_recording {
                    Self::discard_pending(cx, audio_path, lifecycle, pending).await;
                }
                return Ok(());
            }
            // Revalidate the captured target identity atomically inside the
            // native paste call so switching apps, tabs, or focused fields
            // never pastes into the wrong place.
            let expected = target_identity.clone();
            let cancel = command_cancel.clone();
            let pasted = cx.update(|cx| {
                let text = result.text.clone();
                backend::call(cx, move |backend| {
                    backend.paste_command_output(&text, &expected, cancel)
                })
            });
            let paste_result = pasted.await;
            let inserted = matches!(paste_result, Ok(backend::CommandPasteOutcome::Pasted));
            let insert_ms = insert_started.elapsed().as_millis() as u64;
            let post_speech_ms = stopped_at.elapsed().as_millis() as u64;
            match paste_result {
                Ok(backend::CommandPasteOutcome::Cancelled) => {
                    if retain_recording {
                        Self::discard_pending(cx, audio_path, lifecycle, pending).await;
                    }
                    return Ok(());
                }
                Ok(backend::CommandPasteOutcome::Pasted) => {
                    if Self::command_cancelled(this, cx, is_command, generation)
                        || command_cancel.load(Ordering::Acquire)
                    {
                        if retain_recording {
                            Self::discard_pending(cx, audio_path, lifecycle, pending).await;
                        }
                        return Ok(());
                    }
                    if cx.update(|cx| SettingsStore::get(cx).recording_sounds_enabled) {
                        sounds::play(Cue::Bloom);
                    }
                    log::info!(
                        target: "command",
                        "command_text_pasted character_count={character_count} stop_ms={stop_ms} processing_time_ms={} insert_ms={insert_ms} post_speech_ms={post_speech_ms}",
                        result.processing_time_ms
                    );
                }
                Ok(backend::CommandPasteOutcome::TargetChanged) => {
                    if Self::command_cancelled(this, cx, is_command, generation)
                        || command_cancel.load(Ordering::Acquire)
                    {
                        if retain_recording {
                            Self::discard_pending(cx, audio_path, lifecycle, pending).await;
                        }
                        return Ok(());
                    }
                    log::warn!(target: "command", "command_paste_skipped reason=target_changed");
                    Self::show_error(
                        this,
                        cx,
                        FOCUS_CHANGED,
                        COPY_FALLBACK_HIDE,
                        None,
                        Some(result.text.clone()),
                        Some((generation, command_cancel.clone())),
                    )
                    .await?;
                }
                Ok(backend::CommandPasteOutcome::Unavailable) | Err(_) => {
                    if Self::command_cancelled(this, cx, is_command, generation)
                        || command_cancel.load(Ordering::Acquire)
                    {
                        if retain_recording {
                            Self::discard_pending(cx, audio_path, lifecycle, pending).await;
                        }
                        return Ok(());
                    }
                    log::warn!(target: "command", "command_paste_fallback reason=paste_unavailable");
                    let accessible = cx
                        .update(|cx| backend::call(cx, |backend| backend.check_accessibility()));
                    if !accessible.await {
                        cx.update(|cx| {
                            events::emit(cx, AppEvent::AccessibilityPermissionNeeded)
                        });
                    }
                    if Self::command_cancelled(this, cx, is_command, generation)
                        || command_cancel.load(Ordering::Acquire)
                    {
                        if retain_recording {
                            Self::discard_pending(cx, audio_path, lifecycle, pending).await;
                        }
                        return Ok(());
                    }
                    Self::show_error(
                        this,
                        cx,
                        COPY_FALLBACK,
                        COPY_FALLBACK_HIDE,
                        None,
                        Some(result.text.clone()),
                        Some((generation, command_cancel.clone())),
                    )
                    .await?;
                }
            }
            (insert_ms, post_speech_ms, inserted)
        } else {
            let typed = cx.update(|cx| {
                let text = result.text.clone();
                backend::call(cx, move |backend| backend.type_text(&text))
            });

            let typed_result = typed.await;
            let inserted = typed_result.is_ok();
            let insert_ms = insert_started.elapsed().as_millis() as u64;
            let post_speech_ms = stopped_at.elapsed().as_millis() as u64;

            match typed_result {
                Ok(()) => {
                    if cx.update(|cx| SettingsStore::get(cx).recording_sounds_enabled) {
                        sounds::play(Cue::Bloom);
                    }
                    log::info!(
                        target: "voice",
                        "text_typed character_count={character_count} stop_ms={stop_ms} processing_time_ms={} insert_ms={insert_ms} post_speech_ms={post_speech_ms}",
                        result.processing_time_ms
                    );
                }
                Err(error) => {
                    log::error!(target: "voice", "type_text_failed error={error}");

                    let accessible =
                        cx.update(|cx| backend::call(cx, |backend| backend.check_accessibility()));
                    if !accessible.await {
                        // The permission was revoked after onboarding. The main
                        // window opens the settings for it.
                        cx.update(|cx| events::emit(cx, AppEvent::AccessibilityPermissionNeeded));
                    } else {
                        analytics::capture_error("type_text_failed", &error, &[]);
                    }

                    Self::show_error(this, cx, TYPING_FAILED, RECORDING_ERROR_HIDE, None, None, None)
                        .await?;
                }
            }
            (insert_ms, post_speech_ms, inserted)
        };

        if Self::command_cancelled(this, cx, is_command, generation)
            || (is_command && command_cancel.load(Ordering::Acquire))
        {
            if retain_recording {
                Self::discard_pending(cx, audio_path, lifecycle, pending).await;
            }
            return Ok(());
        }

        // One outcome per nonempty result, even with history disabled or no
        // main window. The delayed UI notification below only refreshes views.
        let mode = if is_practice {
            "practice"
        } else if is_command {
            "command"
        } else {
            "dictation"
        };
        cx.update(|cx| {
            analytics::capture(
                cx,
                "transcription_created",
                &[("mode", mode.into()), ("inserted", inserted.into())],
            );
        });

        let save_history = retention.allowed()
            && cx.update(|cx| SettingsStore::get(cx).save_transcription_history);
        if save_history {
            let saved = cx.update(|cx| {
                let result = result.clone();
                let audio_path = audio_path.clone();
                let retention = retention.clone();
                let lifecycle = lifecycle.clone();
                let pending = pending.clone();
                let cancel = command_cancel.clone();
                backend::call(cx, move |backend| -> backend::CommandResult<bool> {
                    let _lifecycle = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                    if pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .shutting_down
                    {
                        return Ok(false);
                    }
                    if !retention.allowed() || (is_command && cancel.load(Ordering::Acquire)) {
                        match backend.discard_recording(&audio_path) {
                            Ok(()) => {
                                pending
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .untrack(&audio_path);
                            }
                            Err(error) => {
                                log::warn!(
                                    target: "voice",
                                    "discard_recording_failed error={error}"
                                );
                            }
                        }
                        return Ok(false);
                    }
                    backend.save_transcription(&result, &audio_path, retention.lock_flag())?;
                    pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .untrack(&audio_path);
                    Ok(true)
                })
            });
            match saved.await {
                Ok(false) if is_command && command_cancel.load(Ordering::Acquire) => {
                    return Ok(());
                }
                Ok(_) => {}
                Err(error) => {
                    log::error!(target: "voice", "save_transcription_failed error={error}");
                    analytics::capture_error("save_transcription_failed", &error, &[]);
                }
            }
        } else if retain_recording {
            Self::discard_pending(cx, audio_path, lifecycle, pending).await;
        }

        if Self::command_cancelled(this, cx, is_command, generation)
            || (is_command && command_cancel.load(Ordering::Acquire))
        {
            return Ok(());
        }

        log::info!(
            target: "voice",
            "transcription_completed word_count={} processing_time_ms={} insert_ms={insert_ms} post_speech_ms={post_speech_ms} audio_duration_ms={:?} has_app_context={} has_site_context={} style={style}",
            result.word_count,
            result.processing_time_ms,
            result.audio_duration_ms,
            target.bundle_id.is_some(),
            target.domain.is_some(),
        );

        let notify_cancel = command_cancel.clone();
        cx.spawn(async move |cx| {
            cx.background_executor()
                .timer(TRANSCRIPTION_CREATED_DELAY)
                .await;
            if is_command && notify_cancel.load(Ordering::Acquire) {
                return;
            }
            cx.update(|cx| events::emit(cx, AppEvent::TranscriptionCreated));
        })
        .detach();

        Ok(())
    }

    pub fn retry_transcription(&mut self, cx: &mut Context<Self>) {
        if self.dictation.starting
            || self.dictation.recording.is_some()
            || self.dictation.stopping
            || self.dictation.loading
        {
            return;
        }
        let Some(retry) = self
            .dictation
            .error
            .as_mut()
            .and_then(|error| error.retry.take())
        else {
            return;
        };

        if !retry.retention.allowed() || !SettingsStore::get(cx).save_transcription_history {
            self.discard_pending_async(retry.audio_path, cx);
            cx.notify();
            return;
        }

        log::info!(target: "voice", "transcription_retry_requested");
        self.clear_error_state(cx);
        self.loading_generation = self.loading_generation.wrapping_add(1);
        let generation = self.loading_generation;
        self.dictation.loading = true;
        self.dictation.loading_command = retry.is_command;
        let command_cancel = Arc::new(AtomicBool::new(false));
        let (command_cancel_tx, command_cancel_rx) = async_channel::bounded::<()>(1);
        if retry.is_command {
            self.active_command_cancel = Some((command_cancel.clone(), command_cancel_tx));
            self.set_escape(true, cx);
        } else {
            drop(command_cancel_tx);
        }
        self.window = WindowRequest {
            visible: true,
            width: if retry.is_command {
                WINDOW_WIDTH_COMMAND_COMPACT
            } else {
                WINDOW_WIDTH_COMPACT
            },
        };
        cx.notify();

        let retention = self.register_transcription(true);
        let lifecycle = self.lifecycle.clone();
        let pending = self.pending.clone();
        let retry_started = Instant::now();
        let retry_is_command = retry.is_command;
        cx.spawn(async move |this, cx| {
            Self::transcribe_and_type(
                &this,
                cx,
                retry.audio_path,
                retry.target,
                retry.target_identity,
                retry.is_command,
                retry.is_practice,
                generation,
                command_cancel,
                retry_is_command.then_some(command_cancel_rx),
                retry.selected_text,
                retry.screen_context,
                None,
                None,
                None,
                retention,
                retry_started,
                0,
                &lifecycle,
                &pending,
            )
            .await?;

            this.update(cx, |this, cx| {
                if this.loading_generation == generation {
                    this.dictation.loading = false;
                    this.dictation.loading_command = false;
                    if retry_is_command {
                        this.active_command_cancel = None;
                    }
                    if this.dictation.error.is_none()
                        && this.dictation.recording.is_none()
                        && !this.dictation.starting
                    {
                        this.set_escape(false, cx);
                        this.window.visible = false;
                    }
                }
                cx.notify();
            })
        })
        .detach();
    }

    /// Copies the Command Mode fallback output carried by the current pill to
    /// the clipboard and dismisses the pill.
    pub fn copy_error_result(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self
            .dictation
            .error
            .as_mut()
            .and_then(|error| error.copy_text.take())
        else {
            return;
        };
        // `CF_UNICODETEXT` on Windows is NUL-terminated and would silently drop
        // bytes after an embedded NUL; explicitly escape any NUL before copying.
        let safe_text = if text.contains('\0') {
            log::warn!(target: "command", "command_copy_escaped_nul");
            text.replace('\0', "\\0")
        } else {
            text
        };
        cx.write_to_clipboard(ClipboardItem::new_string(safe_text));
        if SettingsStore::get(cx).recording_sounds_enabled {
            sounds::play(Cue::Bloom);
        }
        self.dismiss_error(cx);
    }

    /// Shows the error named `message` for `auto_hide`, with a retry button
    /// or a `[COPY]` button when Command Mode output could not be pasted.
    /// When `command_guard` is provided, aborts cleanly before and after
    /// `restore.await` if that Command Mode run was cancelled, preventing
    /// stale errors from resurrecting the overlay or mutating newer recordings.
    async fn show_error(
        this: &WeakEntity<Self>,
        cx: &mut AsyncApp,
        message: &'static str,
        auto_hide: Duration,
        retry: Option<Retry>,
        copy_text: Option<String>,
        command_guard: Option<(u64, Arc<AtomicBool>)>,
    ) -> Result<()> {
        let mut retry = retry;
        let restore = this.update(cx, |this, cx| {
            let cancelled = command_guard.as_ref().is_some_and(|(expected_gen, flag)| {
                this.loading_generation != *expected_gen || flag.load(Ordering::Acquire)
            });
            if cancelled {
                if let Some(retry) = retry.take() {
                    this.discard_pending_async(retry.audio_path, cx);
                }
                return None;
            }
            this.clear_error_state(cx);
            this.cancel_pending_media_quiet();
            cx.notify();
            Some(this.restore_media(cx))
        })?;
        let Some(restore) = restore else {
            return Ok(());
        };
        restore.await;

        this.update(cx, |this, cx| {
            let cancelled = command_guard.as_ref().is_some_and(|(expected_gen, flag)| {
                this.loading_generation != *expected_gen || flag.load(Ordering::Acquire)
            });
            if cancelled {
                if let Some(retry) = retry {
                    this.discard_pending_async(retry.audio_path, cx);
                }
                return;
            }
            if SettingsStore::get(cx).recording_sounds_enabled && copy_text.is_none() {
                sounds::play(Cue::Error);
            }

            let retry = match retry {
                Some(retry)
                    if !retry.retention.allowed()
                        || !SettingsStore::get(cx).save_transcription_history =>
                {
                    this.discard_pending_async(retry.audio_path, cx);
                    None
                }
                other => other,
            };

            let is_command = command_guard.is_some() || copy_text.is_some();
            this.dictation.error = Some(DictationError {
                message: t(cx, message),
                retry,
                copy_text,
                is_command,
            });
            this.window = WindowRequest {
                visible: true,
                width: if message == LOW_MEMORY {
                    WINDOW_WIDTH_LOW_MEMORY
                } else {
                    WINDOW_WIDTH_ERROR
                },
            };
            cx.notify();

            // Escape dismisses the error.
            this.set_escape(true, cx);
            this.error_hide_timer = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(auto_hide).await;
                this.update(cx, |this, cx| this.dismiss_error(cx)).ok();
            }));
        })
    }

    pub fn dismiss_error(&mut self, cx: &mut Context<Self>) {
        if self.dictation.error.is_none() {
            return;
        }

        self.clear_error_state(cx);
        if self.dictation.recording.is_none()
            && !self.dictation.starting
            && !(self.dictation.loading && self.dictation.loading_command)
        {
            self.set_escape(false, cx);
        }
        if self.dictation.recording.is_none()
            && !self.dictation.loading
            && !self.dictation.starting
        {
            self.window.visible = false;
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_is_quieted_at_once_without_a_start_cue() {
        assert_eq!(media_quiet_delay(None, Instant::now()), Duration::ZERO);
    }

    #[test]
    fn media_is_quieted_once_the_start_cue_has_played() {
        let cue_started_at = Instant::now();
        let after = |elapsed: u64| cue_started_at + Duration::from_millis(elapsed);

        assert_eq!(
            media_quiet_delay(Some(cue_started_at), after(0)),
            Duration::from_millis(180)
        );
        assert_eq!(
            media_quiet_delay(Some(cue_started_at), after(50)),
            Duration::from_millis(130)
        );
        assert_eq!(
            media_quiet_delay(Some(cue_started_at), after(400)),
            Duration::ZERO
        );
    }
}
