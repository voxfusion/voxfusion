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
    fn stop_recording(&self) -> CommandResult<PathBuf>;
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
