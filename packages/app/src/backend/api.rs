//! The interface between the windows and the services behind them: the data
//! they exchange, the events the services raise, and the [`Backend`] trait
//! that both the native services and the fixture stand-in implement.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub type CommandResult<T> = Result<T, String>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transcription {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub word_count: i64,
    pub processing_time_ms: i64,
    #[serde(default)]
    pub audio_duration_ms: Option<i64>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptionCursor {
    pub created_at: String,
    pub id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TranscriptionPage {
    pub transcriptions: Vec<Transcription>,
    pub has_more: bool,
    #[serde(default)]
    pub total_count: Option<usize>,
}

/// Appends the full Unicode case-folded form of `ch` to `out`.
///
/// Folding character-by-character with `unicase` keeps SQLite search, fixture
/// search, and Home preview highlighting in exact agreement across full
/// Unicode CaseFolding (including Greek `Σ`/`ς`, German `ß`/`ẞ`, and ligatures
/// such as `ﬃ` -> `ffi`).
pub fn fold_search_char(ch: char, out: &mut String) {
    if ch.is_ascii() {
        out.push(ch.to_ascii_lowercase());
    } else {
        let mut buf = [0u8; 4];
        let encoded = ch.encode_utf8(&mut buf);
        out.push_str(&unicase::UniCase::unicode(encoded).to_folded_case());
    }
}

/// Returns the full Unicode case-folded form of `input` used for dictation
/// search.
pub fn fold_search_text(input: &str) -> String {
    unicase::UniCase::new(input).to_folded_case()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptionResult {
    pub text: String,
    pub word_count: i64,
    pub processing_time_ms: i64,
    pub audio_duration_ms: Option<i64>,
}

/// A custom term. The default, per-app and per-site dictionaries share it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DictionaryWord {
    pub id: String,
    pub word: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

/// The most characters a dictionary word may have. The services refuse a
/// longer one, and the forms say so before it is sent.
pub const MAX_WORD_CHARS: usize = 100;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppDictionary {
    pub bundle_id: String,
    pub app_name: String,
    pub words: Vec<DictionaryWord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SiteDictionary {
    pub domain: String,
    pub words: Vec<DictionaryWord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppInstruction {
    pub id: String,
    pub bundle_id: String,
    pub app_name: String,
    pub style: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SiteStyle {
    pub id: String,
    pub domain: String,
    pub style: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstalledApp {
    pub name: String,
    pub bundle_id: String,
    pub path: String,
    /// A `data:image/png;base64,` URL of the app's icon.
    pub icon_data_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrontmostApp {
    pub name: String,
    pub bundle_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AudioDevice {
    pub name: String,
    pub is_default: bool,
}

/// Availability of an installed local AI CLI used by Command Mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandCliStatus {
    Ready,
    NeedsAuth,
    /// Installed, but this version cannot run in a restricted text-only mode
    /// safely (for example missing tool/hook/MCP isolation flags).
    Unavailable,
    NotInstalled,
}

/// One reasoning / thinking effort level dynamically reported by a local AI CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandEffortOption {
    /// Exact protocol value passed back to the CLI (e.g. `"low"`, `"medium"`, `"high"`).
    pub id: String,
    /// Human-readable label shown in the UI (e.g. `"Low"`, `"Extra"`).
    pub name: String,
}

/// One non-standard speed / service tier dynamically reported by a local AI CLI
/// (Standard speed is always the implicit `None` baseline).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandSpeedOption {
    /// Exact protocol value passed back to the CLI (e.g. `"priority"`, `"ultrafast"`, `"fast"`).
    pub id: String,
    /// Human-readable label from the CLI (e.g. `"Fast"`, `"Ultrafast"`).
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// When set, this tier is currently unavailable (e.g. Claude fast mode
    /// cooldown) and cannot be selected or executed.
    #[serde(default)]
    pub disabled_reason: Option<String>,
}

/// One model dynamically advertised by a local AI CLI's native protocol
/// (Claude `initialize`, Codex `app-server` `model/list`, or `agy acp` `session/new`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandModelInfo {
    /// Exact model ID passed back to the CLI (e.g. `"gpt-6-luna"`, `"haiku"`, `"gemini-3.8-flash"`).
    pub id: String,
    /// Human-readable display name from the CLI.
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// Reasoning/thinking effort levels supported by this model.
    #[serde(default)]
    pub effort_levels: Vec<CommandEffortOption>,
    /// Optional non-standard speed tiers advertised by this model (`Standard` is implicit `None`).
    #[serde(default)]
    pub speed_tiers: Vec<CommandSpeedOption>,
    /// Whether the CLI marked this model as its own default.
    #[serde(default)]
    pub cli_default: bool,
}

/// Per-provider Command Mode execution preferences persisted in `settings.json`.
/// `None` for any field means use the Command Mode default (or Standard speed).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandProviderConfig {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub speed: Option<String>,
}

impl CommandProviderConfig {
    pub fn has_overrides(&self) -> bool {
        self.model.is_some() || self.effort.is_some() || self.speed.is_some()
    }
}

/// One local AI CLI provider (`claude`, `codex`, `agy`) discovered on the user's PC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandProviderInfo {
    pub id: String,
    pub name: String,
    pub command: String,
    pub status: CommandCliStatus,
    #[serde(default)]
    pub binary_path: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
    /// Models, effort levels, and speed tiers dynamically discovered from this
    /// CLI's native protocol when `status == CommandCliStatus::Ready`.
    #[serde(default)]
    pub models: Vec<CommandModelInfo>,
    /// Recommended Command Mode default model ID chosen from `models`.
    #[serde(default)]
    pub default_model: Option<String>,
    /// Recommended Command Mode default effort level ID for `default_model`.
    #[serde(default)]
    pub default_effort: Option<String>,
    /// Monotonic snapshot revision stamped under the catalog cache lock so
    /// concurrent discovery refreshes and execution updates merge in order.
    #[serde(default)]
    pub revision: u64,
}

/// Picks Command Mode's fast, lightweight default `(model_id, effort_id)` from
/// a provider's live model catalog:
/// - Codex: first `luna` model with `low` effort.
/// - Claude: first `haiku` model with `low` effort.
/// - Antigravity: first `flash` model with `low` effort.
/// Falls back to the CLI's own default model (or first model) and `low` effort
/// (or first advertised effort level) whenever the preferred family isn't present.
pub fn pick_command_mode_defaults(
    provider_id: &str,
    models: &[CommandModelInfo],
) -> (Option<String>, Option<String>) {
    if models.is_empty() {
        return (None, None);
    }

    let preferred_needle = match provider_id {
        "codex" => Some("luna"),
        "claude" => Some("haiku"),
        "agy" => Some("flash"),
        _ => None,
    };

    let chosen = preferred_needle
        .and_then(|needle| {
            models.iter().find(|m| {
                m.id.to_ascii_lowercase().contains(needle)
                    || m.name.to_ascii_lowercase().contains(needle)
            })
        })
        .or_else(|| models.iter().find(|m| m.cli_default))
        .unwrap_or(&models[0]);

    let effort = chosen
        .effort_levels
        .iter()
        .find(|e| e.id.eq_ignore_ascii_case("low"))
        .or_else(|| chosen.effort_levels.first())
        .map(|e| e.id.clone());

    (Some(chosen.id.clone()), effort)
}

/// Resolves the effective `(model, effort, speed)` for `provider` given any
/// user-saved overrides, clamping every value to what `provider.models`
/// actually advertises. Shared by `CommandPage` and native execution so the UI
/// and CLI invocation always agree.
pub fn resolve_command_model_config(
    provider: &CommandProviderInfo,
    saved: Option<&CommandProviderConfig>,
) -> CommandProviderConfig {
    if provider.models.is_empty() {
        return CommandProviderConfig::default();
    }

    let chosen_model = saved
        .and_then(|cfg| cfg.model.as_deref())
        .and_then(|wanted| {
            provider
                .models
                .iter()
                .find(|m| m.id.eq_ignore_ascii_case(wanted))
        })
        .or_else(|| {
            provider.default_model.as_deref().and_then(|def| {
                provider
                    .models
                    .iter()
                    .find(|m| m.id.eq_ignore_ascii_case(def))
            })
        })
        .or_else(|| provider.models.iter().find(|m| m.cli_default))
        .unwrap_or(&provider.models[0]);

    let effort = if chosen_model.effort_levels.is_empty() {
        None
    } else {
        saved
            .and_then(|cfg| cfg.effort.as_deref())
            .and_then(|wanted| {
                chosen_model
                    .effort_levels
                    .iter()
                    .find(|e| e.id.eq_ignore_ascii_case(wanted))
                    .map(|e| e.id.clone())
            })
            .or_else(|| {
                chosen_model
                    .effort_levels
                    .iter()
                    .find(|e| e.id.eq_ignore_ascii_case("low"))
                    .map(|e| e.id.clone())
            })
            .or_else(|| {
                provider.default_effort.as_deref().and_then(|def| {
                    chosen_model
                        .effort_levels
                        .iter()
                        .find(|e| e.id.eq_ignore_ascii_case(def))
                        .map(|e| e.id.clone())
                })
            })
            .or_else(|| chosen_model.effort_levels.first().map(|e| e.id.clone()))
    };

    let speed = saved
        .and_then(|cfg| cfg.speed.as_deref())
        .and_then(|wanted| {
            chosen_model
                .speed_tiers
                .iter()
                .find(|s| s.disabled_reason.is_none() && s.id.eq_ignore_ascii_case(wanted))
                .map(|s| s.id.clone())
        });

    CommandProviderConfig {
        model: Some(chosen_model.id.clone()),
        effort,
        speed,
    }
}

/// Resolves which provider should handle a Command Mode request.
///
/// Shared between `CommandPage` and backend execution so both agree:
/// - `None` (Auto) picks the first `Ready` CLI.
/// - `Some(id)` (explicit user choice) strictly uses that provider and NEVER
///   silently redirects selected text to a different vendor if the pinned CLI
///   is signed out, unavailable, or uninstalled.
pub fn resolve_command_provider<'a>(
    preferred_id: Option<&str>,
    providers: &'a [CommandProviderInfo],
) -> Result<&'a CommandProviderInfo, String> {
    let explicit = preferred_id
        .map(str::trim)
        .filter(|id| !id.is_empty() && !id.eq_ignore_ascii_case("auto"));

    if let Some(id) = explicit {
        let provider = providers
            .iter()
            .find(|info| info.id.eq_ignore_ascii_case(id))
            .ok_or_else(|| format!("Unknown Command Mode CLI: {id}"))?;
        return match provider.status {
            CommandCliStatus::Ready => Ok(provider),
            CommandCliStatus::NeedsAuth => Err(format!(
                "{} is not signed in. {}",
                provider.name,
                provider
                    .detail
                    .as_deref()
                    .unwrap_or("Sign in via Terminal first.")
            )),
            CommandCliStatus::Unavailable => Err(format!(
                "{} cannot run in text-only mode. {}",
                provider.name,
                provider
                    .detail
                    .as_deref()
                    .unwrap_or("Update the CLI or choose another provider.")
            )),
            CommandCliStatus::NotInstalled => Err(format!(
                "{} (`{}`) is not installed on this PC.",
                provider.name, provider.command
            )),
        };
    }

    if let Some(ready) = providers
        .iter()
        .find(|info| info.status == CommandCliStatus::Ready)
    {
        return Ok(ready);
    }

    if let Some(needs_auth) = providers
        .iter()
        .find(|info| info.status == CommandCliStatus::NeedsAuth)
    {
        return Err(format!(
            "{} is installed but not signed in. {}",
            needs_auth.name,
            needs_auth
                .detail
                .as_deref()
                .unwrap_or("Sign in via Terminal first.")
        ));
    }

    if let Some(unavailable) = providers
        .iter()
        .find(|info| info.status == CommandCliStatus::Unavailable)
    {
        return Err(format!(
            "{} cannot run in text-only mode. {}",
            unavailable.name,
            unavailable
                .detail
                .as_deref()
                .unwrap_or("Update the CLI or choose another provider.")
        ));
    }

    Err(
        "No registered AI CLI found. Install and sign in to Claude Code, Codex CLI, or Antigravity CLI."
            .to_string(),
    )
}

/// Stable OS-level identity of the window, UI element, and selection that had
/// focus when a Command Mode instruction began, used to revalidate before
/// inserting output.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetIdentity {
    #[serde(default)]
    pub app_id: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub window_id: Option<u64>,
    #[serde(default)]
    pub element_hash: Option<u64>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub document_hash: Option<u64>,
    #[serde(default)]
    pub selection_range: Option<(u64, u64)>,
    #[serde(default)]
    pub selection_marker_bytes: Option<(Vec<u8>, Vec<u8>)>,
    #[serde(default)]
    pub selection_hash: Option<u64>,
    #[serde(default)]
    pub selection_unverifiable: bool,
}

impl TargetIdentity {
    /// Returns true when we captured a concrete app bundle/executable ID and
    /// process ID that can be verified at paste time.
    pub fn is_verifiable(&self) -> bool {
        self.pid.is_some() && self.app_id.is_some()
    }

    /// Returns true when the caret or selection has an exact, verifiable
    /// document-relative range or marker-byte identity.
    pub fn has_verified_selection_location(&self) -> bool {
        if self.selection_unverifiable {
            return false;
        }
        self.selection_range.is_some() || self.selection_marker_bytes.is_some()
    }

    /// Returns true when both targets are verifiable and still point to the
    /// same app, process, window, focused UI element, browser domain/document,
    /// and selection snapshot. Any captured identity component that changed or
    /// can no longer be identified fails verification.
    pub fn matches(&self, current: &TargetIdentity) -> bool {
        if !self.is_verifiable() || !current.is_verifiable() {
            return false;
        }
        if self.selection_unverifiable || current.selection_unverifiable {
            return false;
        }
        if self.pid != current.pid || self.app_id != current.app_id {
            return false;
        }
        if self.window_id != current.window_id {
            return false;
        }
        if self.element_hash != current.element_hash {
            return false;
        }
        if self.domain.is_some() && self.domain != current.domain {
            return false;
        }
        if self.document_hash.is_some() && self.document_hash != current.document_hash {
            return false;
        }
        if self.selection_range != current.selection_range {
            return false;
        }
        if self.selection_marker_bytes != current.selection_marker_bytes {
            return false;
        }
        if self.selection_hash != current.selection_hash {
            return false;
        }
        true
    }
}

/// Outcome of an atomic, target-validated Command Mode paste attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandPasteOutcome {
    Pasted,
    TargetChanged,
    Unavailable,
    Cancelled,
}

/// Atomic snapshot of the focused app, target identity, and selected text
/// captured at the moment Command Mode begins.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandContext {
    #[serde(default)]
    pub frontmost: Option<FrontmostApp>,
    #[serde(default)]
    pub selected_text: Option<String>,
    #[serde(default)]
    pub target: TargetIdentity,
}

/// Output produced by running a Command Mode instruction through a local AI CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandExecutionResult {
    pub provider_id: String,
    pub provider_name: String,
    pub output: String,
    pub processing_time_ms: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelKind {
    #[default]
    Transcription,
    Cleanup,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub engine: String,
    #[serde(default)]
    pub kind: ModelKind,
    pub size_label: String,
    pub languages: String,
    pub experimental: bool,
    pub recommended: bool,
    /// Whether this build has the engine that runs the model. Release builds
    /// bundle Parakeet's and llama-server; a development build may not have them.
    #[serde(default = "engine_present")]
    pub available: bool,
    pub downloaded: bool,
    pub active: bool,
    /// Whether any file for this model currently exists on disk (final file or
    /// partial `.download.tmp`), even when removing it would free 0 bytes.
    #[serde(default)]
    pub has_files: bool,
    /// Reclaimable bytes on disk occupied by this model's files (including any
    /// partial `.download.tmp` file), when known. `Some(0)` means removing the
    /// files reclaims no space; `None` is only for fixtures that omit the field.
    #[serde(default)]
    pub disk_size_bytes: Option<u64>,
    /// Whether a download is currently running for this model.
    #[serde(default)]
    pub downloading: bool,
}

fn engine_present() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDownloadProgress {
    pub model_id: String,
    /// Whole percentage, 0-100.
    pub progress: u32,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
}

pub const DEFAULT_MODEL_ID: &str = "whisper-large-v3-turbo";
pub const CLEANUP_MODEL_ID: &str = "spokenly-cleanup-1";
pub const DOWNLOAD_IN_PROGRESS_ERROR: &str = "download already in progress";
pub const DOWNLOAD_CANCELLED_ERROR: &str = "Download cancelled";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SystemKey {
    Fn,
    LeftControl,
    RightControl,
    LeftOption,
    RightOption,
    LeftShift,
    RightShift,
    LeftCommand,
    RightCommand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShortcutState {
    Pressed,
    Released,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionState {
    Granted,
    Denied,
    /// macOS has not asked the user yet.
    Prompt,
}

/// Captured by the input watchdog before stream teardown can delay reporting.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputStall {
    pub callback_age_ms: Option<u64>,
    pub processed_age_ms: Option<u64>,
    pub pressure: crate::memory::Pressure,
}

/// An input failure can win the race with Stop before its event reaches the UI.
#[derive(Debug)]
pub enum StopRecordingError {
    Input {
        message: String,
        stall: Option<InputStall>,
    },
    Other(String),
}

impl From<String> for StopRecordingError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// Everything the services and windows tell each other. The serialized names
/// are the event names of the Tauri app this was ported from, which the
/// fixture scripts still use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "payload", rename_all = "kebab-case")]
pub enum AppEvent {
    ModelDownloadProgress(ModelDownloadProgress),
    /// A model's file has every byte and is being checked against its
    /// checksum. A `ModelDownloadProgress` at 100 follows if it passes.
    #[serde(rename_all = "camelCase")]
    ModelVerifying {
        model_id: String,
    },
    /// A model download stopped without finishing (cancelled or failed).
    #[serde(rename_all = "camelCase")]
    ModelDownloadStopped {
        model_id: String,
    },
    /// A model's files were removed from disk.
    #[serde(rename_all = "camelCase")]
    ModelRemoved {
        model_id: String,
        freed_bytes: u64,
    },
    /// Another model was made the one that transcribes.
    ActiveModelChanged,
    AudioLevel(f32),
    #[serde(rename_all = "camelCase")]
    RecordingError {
        message: String,
        #[serde(default)]
        recording_id: Option<u64>,
        #[serde(default)]
        stall: Option<InputStall>,
    },
    AudioDevicesChanged,
    AccessibilityChanged,
    #[serde(rename_all = "camelCase")]
    SystemKeyPressed {
        key: SystemKey,
        pressed_keys: Vec<SystemKey>,
    },
    #[serde(rename_all = "camelCase")]
    SystemKeyReleased {
        key: SystemKey,
        pressed_keys: Vec<SystemKey>,
    },
    SystemKeysReleased,
    #[serde(rename_all = "camelCase")]
    KeyboardKeyPressed {
        key_code: i64,
    },
    TranscriptionCreated,
    /// Every transcription was deleted.
    TranscriptionsCleared,
    /// A Command Mode CLI's readiness or discovered model catalog updated during execution.
    CommandProviderUpdated(CommandProviderInfo),
    Navigate(String),
    SelectMicrophone(String),
    CheckForUpdates,
    AccessibilityPermissionNeeded,
    LearningStepActive(bool),
    HotkeyRecorderActive {
        active: bool,
    },
    /// A registered global shortcut changed state.
    GlobalShortcut {
        shortcut: String,
        state: ShortcutState,
    },
    /// The app was launched again, or the tray asked for the main window.
    ShowMainWindow,
}

/// Where services post [`AppEvent`]s from any thread.
#[derive(Clone)]
pub struct EventSender(pub async_channel::Sender<AppEvent>);

impl EventSender {
    pub fn emit(&self, event: AppEvent) {
        // The receiver lives as long as the app; a closed channel means exit.
        let _ = self.0.try_send(event);
    }
}

/// The services behind the interface. Every method blocks, so the interface
/// calls them off the main thread (see `ui::call`).
pub trait Backend: Send + Sync + 'static {
    // ---- permissions and text insertion ----
    fn type_text(&self, text: &str) -> CommandResult<()>;
    fn check_accessibility(&self) -> bool;
    /// Brings up the system prompt that leads to the Accessibility settings.
    fn request_accessibility(&self);
    fn microphone_permission(&self) -> PermissionState;
    /// Asks for microphone access and waits for the answer.
    fn request_microphone_permission(&self) -> bool;
    fn start_system_key_watcher(&self) -> CommandResult<()>;

    // ---- recording ----
    fn list_audio_devices(&self) -> CommandResult<Vec<AudioDevice>>;
    fn start_recording(&self, device_name: Option<String>, recording_id: u64) -> CommandResult<()>;
    fn stop_recording(&self) -> Result<PathBuf, StopRecordingError>;
    fn mute_media_for_recording(&self) -> CommandResult<()>;
    fn muffle_media_for_recording(&self);
    fn restore_media_after_recording(&self) -> CommandResult<()>;
    fn request_muffle_permission(&self);

    // ---- transcription ----
    /// Transcribes the recording at `audio_path`. When `retain_recording` is
    /// false, the recording is deleted as soon as transcription finishes,
    /// whether it succeeds or fails, without pruning older saved recordings.
    /// When local text cleanup is enabled via [`Backend::set_cleanup_enabled`]
    /// and the cleanup model is available, runs post-transcription cleanup
    /// before returning.
    #[allow(clippy::too_many_arguments)]
    fn transcribe_audio(
        &self,
        audio_path: PathBuf,
        bundle_id: Option<String>,
        app_name: Option<String>,
        domain: Option<String>,
        fallback_style: String,
        retain_recording: bool,
        command_mode: bool,
    ) -> CommandResult<TranscriptionResult>;
    /// Deletes a recording that is not kept in history, such as a cancelled
    /// recording or one opted out of retention.
    fn discard_recording(&self, audio_path: &Path) -> CommandResult<()>;
    /// Prevents new recordings or temporary transcription scratch files from
    /// being created once application shutdown begins.
    fn begin_shutdown(&self) {}
    /// Pre-warms the active transcription model on a background thread so
    /// recording start or model activation hides model load and Metal setup.
    fn warm_active_model(&self) {}
    /// Updates the authoritative backend text cleanup toggle. Disabling stops
    /// any idle, starting, or in-flight cleanup worker immediately.
    fn set_cleanup_enabled(&self, _enabled: bool) {}
    /// Pre-warms the local text cleanup model on a background thread when
    /// cleanup is enabled and the model is downloaded.
    fn warm_cleanup_model(&self) {}
    /// Saves `result` to the history along with the recording at
    /// `audio_path` it was transcribed from, which goes when it is deleted.
    /// Holds `may_save` across the storage commit so an opt-out cannot overlap
    /// with persisting the row; if `may_save` is false, discards `audio_path`
    /// instead and returns `Ok(None)`.
    fn save_transcription(
        &self,
        result: &TranscriptionResult,
        audio_path: &Path,
        may_save: &Mutex<bool>,
    ) -> CommandResult<Option<Transcription>>;
    fn list_transcriptions(
        &self,
        limit: i64,
        cursor: Option<String>,
    ) -> CommandResult<TranscriptionPage>;
    fn search_transcriptions(
        &self,
        query: &str,
        limit: i64,
        cursor: Option<TranscriptionCursor>,
    ) -> CommandResult<TranscriptionPage>;
    /// Deletes a transcription and its recording.
    fn delete_transcription(&self, id: &str) -> CommandResult<()>;
    /// Deletes every transcription and every recording kept on disk.
    fn clear_transcriptions(&self) -> CommandResult<()>;

    // ---- models ----
    fn check_model_status(&self) -> CommandResult<bool>;
    fn list_models(&self) -> CommandResult<Vec<ModelInfo>>;
    fn set_active_model(&self, model_id: &str) -> CommandResult<()>;
    /// Returns when the download has finished, failed or been cancelled.
    fn download_model(&self, model_id: &str) -> CommandResult<()>;
    fn cancel_model_download(&self, model_id: &str) -> CommandResult<()>;
    /// Removes a model's files from disk and returns the bytes freed. Refuses
    /// when the model is active, downloading, or in use by a transcription.
    fn remove_model(&self, model_id: &str) -> CommandResult<u64>;

    // ---- dictionary ----
    fn list_dictionary_words(&self) -> CommandResult<Vec<DictionaryWord>>;
    fn add_dictionary_word(&self, word: &str) -> CommandResult<DictionaryWord>;
    fn update_dictionary_word(&self, id: &str, word: &str) -> CommandResult<DictionaryWord>;
    fn delete_dictionary_word(&self, id: &str) -> CommandResult<()>;

    fn list_app_dictionaries(&self) -> CommandResult<Vec<AppDictionary>>;
    fn add_app_dictionary_word(
        &self,
        bundle_id: &str,
        app_name: &str,
        word: &str,
    ) -> CommandResult<DictionaryWord>;
    fn update_app_dictionary_word(&self, id: &str, word: &str) -> CommandResult<DictionaryWord>;
    fn delete_app_dictionary_word(&self, id: &str) -> CommandResult<()>;
    fn delete_app_dictionary(&self, bundle_id: &str) -> CommandResult<()>;

    fn list_site_dictionaries(&self) -> CommandResult<Vec<SiteDictionary>>;
    fn add_site_dictionary_word(&self, domain: &str, word: &str) -> CommandResult<DictionaryWord>;
    fn update_site_dictionary_word(&self, id: &str, word: &str) -> CommandResult<DictionaryWord>;
    fn delete_site_dictionary_word(&self, id: &str) -> CommandResult<()>;
    fn delete_site_dictionary(&self, domain: &str) -> CommandResult<()>;

    // ---- styles ----
    fn list_installed_apps(&self) -> CommandResult<Vec<InstalledApp>>;
    fn get_frontmost_app(&self) -> CommandResult<Option<FrontmostApp>>;
    /// Fast frontmost-app lookup that skips browser AppleScript URL queries so
    /// microphone startup is never delayed. Defaults to [`Self::get_frontmost_app`].
    fn get_frontmost_app_fast(&self) -> CommandResult<Option<FrontmostApp>> {
        self.get_frontmost_app()
    }
    /// Resolves the active browser tab's domain for `bundle_id`, if it is a
    /// known browser. Run in parallel with recording rather than before it.
    fn get_browser_domain(&self, _bundle_id: &str) -> CommandResult<Option<String>> {
        Ok(None)
    }
    fn list_app_instructions(&self) -> CommandResult<Vec<AppInstruction>>;
    fn set_app_instruction(
        &self,
        bundle_id: &str,
        app_name: &str,
        style: &str,
    ) -> CommandResult<AppInstruction>;
    fn delete_app_instruction(&self, id: &str) -> CommandResult<()>;
    fn list_site_styles(&self) -> CommandResult<Vec<SiteStyle>>;
    fn set_site_style(&self, domain: &str, style: &str) -> CommandResult<SiteStyle>;
    fn delete_site_style(&self, id: &str) -> CommandResult<()>;

    // ---- global shortcuts ----
    /// Registers a key combination such as `Command+Shift+K`. Its presses and
    /// releases arrive as [`AppEvent::GlobalShortcut`].
    fn register_shortcut(&self, shortcut: &str) -> CommandResult<()>;
    fn unregister_shortcut(&self, shortcut: &str) -> CommandResult<()>;

    // ---- command mode ----
    /// Discovers installed and authenticated AI CLIs (`claude`, `codex`, `agy`).
    fn list_command_providers(&self) -> CommandResult<Vec<CommandProviderInfo>>;
    /// Pre-warms the Command Mode CLI readiness/policy probe in the background
    /// while the user is speaking so stop-to-paste latency does not pay cold
    /// probe overhead.
    fn warm_command_provider(&self, _provider_id: Option<String>) {}
    /// Terminates any in-flight Command Mode CLI execution requested by the
    /// user (e.g. pressing Escape while processing).
    fn cancel_command(&self) {}
    /// Atomically captures the frontmost application, its target identity, and
    /// any currently selected text via Accessibility / UI Automation (never
    /// touching the clipboard).
    fn capture_command_context(&self) -> CommandResult<CommandContext>;
    /// Captures visible text context from the active window's Accessibility
    /// tree (window title, focused field label/draft, and visible conversation
    /// or document text) for Command Mode, after verifying `expected_target`
    /// is still focused.
    fn capture_command_screen_context(
        &self,
        expected_target: &TargetIdentity,
        selected_text: Option<&str>,
    ) -> CommandResult<Option<String>>;
    /// Revalidates `expected_target` immediately before inserting Command Mode
    /// output via a literal paste path (never converting newlines/tabs into
    /// synthetic Enter/Tab keypresses, and never pasting if focus changed or
    /// the focused target cannot be verified).
    fn paste_command_output(
        &self,
        text: &str,
        expected_target: &TargetIdentity,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    ) -> CommandResult<CommandPasteOutcome>;
    /// Executes a spoken or typed Command Mode instruction via a local AI CLI.
    #[allow(clippy::too_many_arguments)]
    fn run_command(
        &self,
        provider_id: Option<String>,
        provider_configs: std::collections::BTreeMap<String, CommandProviderConfig>,
        instruction: String,
        selected_text: Option<String>,
        screen_context: Option<String>,
        app_name: Option<String>,
        domain: Option<String>,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    ) -> CommandResult<CommandExecutionResult>;
}

pub type SharedBackend = Arc<dyn Backend>;

/// An update that can be downloaded and installed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub version: String,
    #[serde(default)]
    pub body: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data")]
pub enum UpdateDownloadEvent {
    #[serde(rename_all = "camelCase")]
    Started {
        content_length: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Progress {
        chunk_length: u64,
    },
    Finished,
}

pub trait Updater: Send + Sync + 'static {
    fn check(&self) -> CommandResult<Option<UpdateInfo>>;
    /// Downloads and installs `update`, reporting progress, then returns. The
    /// caller relaunches the app.
    fn download_and_install(
        &self,
        update: &UpdateInfo,
        on_event: &mut dyn FnMut(UpdateDownloadEvent),
    ) -> CommandResult<()>;
    fn relaunch(&self);
}

pub type SharedUpdater = Arc<dyn Updater>;
