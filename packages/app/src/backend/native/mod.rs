//! The services behind the interface on a real machine: recording,
//! transcription, models, the database, permissions and hotkeys.

mod apps;
mod audio;
mod browser;
mod cleanup;
mod command_cli;
mod db;
mod engine_worker;
mod hotkeys;
mod media;
mod microphones;
mod models;
mod parakeet;
pub mod permissions;
mod sites;
pub(crate) mod text;
mod tinyasr;
mod whisper;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::backend::{
    AppDictionary, AppInstruction, AudioDevice, Backend, CommandContext, CommandExecutionResult,
    CommandPasteOutcome, CommandProviderInfo, CommandResult, DictionaryWord, EventSender,
    FrontmostApp, InstalledApp, ModelInfo, PermissionState, SiteDictionary, SiteStyle,
    StopRecordingError, TargetIdentity, Transcription, TranscriptionCursor, TranscriptionPage,
    TranscriptionResult,
};
use crate::memory;

pub use cleanup::{
    begin_shutdown as shutdown_cleanup_worker, os_supported as cleanup_os_supported,
};
pub use command_cli::begin_shutdown as shutdown_command_clis;
pub use engine_worker::{
    evict as evict_engine_worker, run_if_asked as run_engine_worker_if_asked,
};
pub use hotkeys::resynchronize_system_keys;
pub use media::{
    muffle_permission, restore_media_on_exit, run_permission_request_if_asked,
    try_request_muffle_permission,
};
pub use microphones::report as microphones_report;
pub use whisper::UNSUPPORTED_CPU_ERROR;

pub struct NativeBackend {
    events: EventSender,
    db: db::DbState,
    active_model: models::ActiveModel,
    shortcuts: hotkeys::GlobalShortcuts,
    /// Drives the model downloads, the only calls that are asynchronous
    /// inside.
    runtime: tokio::runtime::Runtime,
}

impl NativeBackend {
    fn report_low_memory(&self, stage: &'static str) {
        let model = models::find_model(&models::active_model_id(&self.active_model));
        let model_id = model.map(|m| m.id).unwrap_or("unknown");
        let pressure = memory::pressure();
        let ram = memory::physical_gib();
        let cleanup_enabled = cleanup::is_enabled();
        log::error!(
            target: "engine",
            "model_low_memory stage={stage} model={model_id} pressure={pressure:?} ram_gib={ram:?} cleanup_enabled={cleanup_enabled}"
        );
        crate::analytics::capture_error(
            "model_low_memory",
            memory::LOW_MEMORY_ERROR,
            &[
                ("stage", stage.into()),
                ("model_id", model_id.into()),
                ("memory_pressure", serde_json::json!(pressure)),
                ("ram_gib", ram.into()),
                ("cleanup_enabled", cleanup_enabled.into()),
            ],
        );
    }

    /// Opens the database, loads the model selection and starts reporting
    /// audio device and Accessibility changes. One per process: the watchers
    /// and the global shortcuts report to the first one made.
    pub fn new(events: EventSender) -> Result<Arc<Self>, String> {
        let db = db::init_db()?;
        log::info!(target: "runtime", "database_initialized");

        let active_model = models::init_active_model();
        log::info!(target: "runtime", "active_model_initialized");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            // A download runs on the thread that asked for it; the workers
            // only carry the HTTP client's connection tasks.
            .worker_threads(2)
            .thread_name("backend-runtime")
            .enable_all()
            .build()
            .map_err(|err| format!("Failed to start the backend runtime: {err}"))?;

        #[cfg(target_os = "macos")]
        {
            crate::platform::accessibility_watcher::setup(&events);
            crate::platform::memory_pressure::watch(|reason| {
                engine_worker::evict(reason);
                cleanup::evict(reason);
            });
            media::watch_audio_devices(&events);
            log::info!(target: "runtime", "macos_listeners_setup");
        }

        #[cfg(target_os = "windows")]
        {
            media::watch_audio_devices(&events);
            log::info!(target: "runtime", "windows_listeners_setup");
        }

        microphones::watch_lid(audio::lid_changed);
        log::info!(
            target: "runtime",
            "lid_state closed={:?}",
            microphones::lid_state()
        );

        let shortcuts = hotkeys::GlobalShortcuts::new(events.clone());

        Ok(Arc::new(Self {
            events,
            db,
            active_model,
            shortcuts,
            runtime,
        }))
    }
}

/// For a transcription saved before transcriptions kept the name of their
/// recording: when that recording was last written. Transcription starts as
/// soon as the recording ends and the result is saved when it finishes, so
/// the recording ended shortly before the save, less the processing time.
fn legacy_recording_window(source: &db::TranscriptionSource) -> Option<(SystemTime, SystemTime)> {
    const SLACK: Duration = Duration::from_secs(3);

    let saved_at = SystemTime::from(chrono::DateTime::parse_from_rfc3339(&source.created_at).ok()?);
    let started_at = saved_at.checked_sub(Duration::from_millis(
        source.processing_time_ms.try_into().ok()?,
    ))?;
    Some((started_at.checked_sub(SLACK)?, started_at))
}

impl Backend for NativeBackend {
    fn type_text(&self, text: &str) -> CommandResult<()> {
        text::type_text(text)
    }

    fn check_accessibility(&self) -> bool {
        permissions::check_accessibility()
    }

    fn request_accessibility(&self) {
        permissions::request_accessibility();
    }

    fn microphone_permission(&self) -> PermissionState {
        permissions::microphone_permission()
    }

    fn request_microphone_permission(&self) -> bool {
        permissions::request_microphone_permission()
    }

    fn start_system_key_watcher(&self) -> CommandResult<()> {
        hotkeys::start_system_key_watcher(&self.events)
    }

    fn list_audio_devices(&self) -> CommandResult<Vec<AudioDevice>> {
        audio::list_audio_devices()
    }

    fn start_recording(&self, device_name: Option<String>, recording_id: u64) -> CommandResult<()> {
        memory::check_speech_memory().inspect_err(|_| self.report_low_memory("recording_start"))?;
        audio::start_recording_with_device(&self.events, device_name, recording_id)
    }

    fn stop_recording(&self) -> Result<PathBuf, StopRecordingError> {
        audio::stop_recording_with_device()
    }

    fn mute_media_for_recording(&self) -> CommandResult<()> {
        media::mute_media_for_recording()
    }

    fn muffle_media_for_recording(&self) {
        media::muffle_media_for_recording();
    }

    fn restore_media_after_recording(&self) -> CommandResult<()> {
        media::restore_media_after_recording()
    }

    fn request_muffle_permission(&self) {
        media::request_muffle_permission();
    }

    fn transcribe_audio(
        &self,
        audio_path: PathBuf,
        bundle_id: Option<String>,
        app_name: Option<String>,
        domain: Option<String>,
        fallback_style: String,
        retain_recording: bool,
        command_mode: bool,
    ) -> CommandResult<TranscriptionResult> {
        whisper::transcribe_audio(
            &self.db,
            &self.active_model,
            &audio_path,
            bundle_id.as_deref(),
            app_name.as_deref(),
            domain.as_deref(),
            &fallback_style,
            retain_recording,
            command_mode,
        )
        .inspect_err(|error| {
            if error == memory::LOW_MEMORY_ERROR {
                self.report_low_memory("transcription");
            }
        })
    }

    fn discard_recording(&self, audio_path: &Path) -> CommandResult<()> {
        audio::discard_recording(audio_path)
    }

    fn begin_shutdown(&self) {
        audio::begin_shutdown();
        engine_worker::begin_shutdown();
        cleanup::begin_shutdown();
        command_cli::begin_shutdown();
    }

    fn warm_active_model(&self) {
        let model_id = models::active_model_id(&self.active_model);
        engine_worker::warm_model_async(self.active_model.clone(), model_id);
    }

    fn set_cleanup_enabled(&self, enabled: bool) {
        cleanup::set_enabled(enabled);
    }

    fn warm_cleanup_model(&self) {
        cleanup::warm_async();
    }

    fn save_transcription(
        &self,
        result: &TranscriptionResult,
        audio_path: &Path,
        may_save: &Mutex<bool>,
    ) -> CommandResult<Option<Transcription>> {
        let recording = audio::recording_name(audio_path);
        let Some(saved) =
            db::save_transcription_if(&self.db, result, recording.as_deref(), may_save)?
        else {
            audio::discard_recording(audio_path)?;
            return Ok(None);
        };
        // Prune only after the new transcription is persisted so opted-out or
        // failed dictations never evict older saved recordings.
        audio::cleanup_old_recordings(audio::RECORDINGS_TO_KEEP);
        Ok(Some(saved))
    }

    fn list_transcriptions(
        &self,
        limit: i64,
        cursor: Option<String>,
    ) -> CommandResult<TranscriptionPage> {
        db::list_transcriptions(&self.db, limit, cursor)
    }

    fn search_transcriptions(
        &self,
        query: &str,
        limit: i64,
        cursor: Option<TranscriptionCursor>,
    ) -> CommandResult<TranscriptionPage> {
        db::search_transcriptions(&self.db, query, limit, cursor)
    }

    fn delete_transcription(&self, id: &str) -> CommandResult<()> {
        // The recording goes first: if it cannot be deleted, the transcription
        // stays listed and can be deleted again.
        if let Some(source) = db::transcription_source(&self.db, id)? {
            let recording = source.recording.clone().or_else(|| {
                let (from, to) = legacy_recording_window(&source)?;
                audio::recording_finished_between(from, to)
            });
            if let Some(recording) = recording {
                audio::delete_recording(&recording)?;
            }
        }

        db::delete_transcription(&self.db, id)
    }

    fn clear_transcriptions(&self) -> CommandResult<()> {
        audio::delete_recordings()?;
        db::clear_transcriptions(&self.db)
    }

    fn check_model_status(&self) -> CommandResult<bool> {
        whisper::check_model_status(&self.active_model)
    }

    fn list_models(&self) -> CommandResult<Vec<ModelInfo>> {
        Ok(models::list_models(&self.active_model))
    }

    fn set_active_model(&self, model_id: &str) -> CommandResult<()> {
        models::set_active_model(&self.active_model, model_id)
    }

    fn download_model(&self, model_id: &str) -> CommandResult<()> {
        let result = self
            .runtime
            .block_on(models::download_model(&self.events, model_id));
        if result.is_ok() && models::active_model_id(&self.active_model) == model_id {
            engine_worker::warm_model_async(self.active_model.clone(), model_id.to_string());
        }
        result
    }

    fn cancel_model_download(&self, model_id: &str) -> CommandResult<()> {
        models::cancel_model_download(model_id)
    }

    fn remove_model(&self, model_id: &str) -> CommandResult<u64> {
        models::remove_model(&self.active_model, model_id)
    }

    fn list_dictionary_words(&self) -> CommandResult<Vec<DictionaryWord>> {
        db::list_dictionary_words(&self.db)
    }

    fn add_dictionary_word(&self, word: &str) -> CommandResult<DictionaryWord> {
        db::add_dictionary_word(&self.db, word)
    }

    fn update_dictionary_word(&self, id: &str, word: &str) -> CommandResult<DictionaryWord> {
        db::update_dictionary_word(&self.db, id, word)
    }

    fn delete_dictionary_word(&self, id: &str) -> CommandResult<()> {
        db::delete_dictionary_word(&self.db, id)
    }

    fn list_app_dictionaries(&self) -> CommandResult<Vec<AppDictionary>> {
        apps::list_app_dictionaries(&self.db)
    }

    fn add_app_dictionary_word(
        &self,
        bundle_id: &str,
        app_name: &str,
        word: &str,
    ) -> CommandResult<DictionaryWord> {
        apps::add_app_dictionary_word(&self.db, bundle_id, app_name, word)
    }

    fn update_app_dictionary_word(&self, id: &str, word: &str) -> CommandResult<DictionaryWord> {
        apps::update_app_dictionary_word(&self.db, id, word)
    }

    fn delete_app_dictionary_word(&self, id: &str) -> CommandResult<()> {
        apps::delete_app_dictionary_word(&self.db, id)
    }

    fn delete_app_dictionary(&self, bundle_id: &str) -> CommandResult<()> {
        apps::delete_app_dictionary(&self.db, bundle_id)
    }

    fn list_site_dictionaries(&self) -> CommandResult<Vec<SiteDictionary>> {
        sites::list_site_dictionaries(&self.db)
    }

    fn add_site_dictionary_word(&self, domain: &str, word: &str) -> CommandResult<DictionaryWord> {
        sites::add_site_dictionary_word(&self.db, domain, word)
    }

    fn update_site_dictionary_word(&self, id: &str, word: &str) -> CommandResult<DictionaryWord> {
        sites::update_site_dictionary_word(&self.db, id, word)
    }

    fn delete_site_dictionary_word(&self, id: &str) -> CommandResult<()> {
        sites::delete_site_dictionary_word(&self.db, id)
    }

    fn delete_site_dictionary(&self, domain: &str) -> CommandResult<()> {
        sites::delete_site_dictionary(&self.db, domain)
    }

    fn list_installed_apps(&self) -> CommandResult<Vec<InstalledApp>> {
        Ok(apps::list_installed_apps())
    }

    fn get_frontmost_app(&self) -> CommandResult<Option<FrontmostApp>> {
        Ok(apps::get_frontmost_app())
    }

    fn get_frontmost_app_fast(&self) -> CommandResult<Option<FrontmostApp>> {
        Ok(apps::get_frontmost_app_fast())
    }

    fn get_browser_domain(&self, bundle_id: &str) -> CommandResult<Option<String>> {
        let has_rules = self
            .db
            .conn
            .lock()
            .map(|conn| sites::has_any_site_rules(&conn))
            .unwrap_or(false);
        if !has_rules {
            return Ok(None);
        }
        Ok(apps::get_browser_domain(bundle_id))
    }

    fn list_app_instructions(&self) -> CommandResult<Vec<AppInstruction>> {
        apps::list_app_instructions(&self.db)
    }

    fn set_app_instruction(
        &self,
        bundle_id: &str,
        app_name: &str,
        style: &str,
    ) -> CommandResult<AppInstruction> {
        apps::set_app_instruction(&self.db, bundle_id, app_name, style)
    }

    fn delete_app_instruction(&self, id: &str) -> CommandResult<()> {
        apps::delete_app_instruction(&self.db, id)
    }

    fn list_site_styles(&self) -> CommandResult<Vec<SiteStyle>> {
        sites::list_site_styles(&self.db)
    }

    fn set_site_style(&self, domain: &str, style: &str) -> CommandResult<SiteStyle> {
        sites::set_site_style(&self.db, domain, style)
    }

    fn delete_site_style(&self, id: &str) -> CommandResult<()> {
        sites::delete_site_style(&self.db, id)
    }

    fn register_shortcut(&self, shortcut: &str) -> CommandResult<()> {
        self.shortcuts.register(shortcut)
    }

    fn unregister_shortcut(&self, shortcut: &str) -> CommandResult<()> {
        self.shortcuts.unregister(shortcut)
    }

    fn list_command_providers(&self) -> CommandResult<Vec<CommandProviderInfo>> {
        Ok(command_cli::list_providers())
    }

    fn warm_command_provider(&self, provider_id: Option<String>) {
        command_cli::warm_provider(provider_id.as_deref());
    }

    fn cancel_command(&self) {
        command_cli::cancel_active_commands();
    }

    fn capture_command_context(&self) -> CommandResult<CommandContext> {
        text::capture_command_context()
    }

    fn capture_command_screen_context(
        &self,
        expected_target: &TargetIdentity,
        selected_text: Option<&str>,
    ) -> CommandResult<Option<String>> {
        text::capture_command_screen_context(expected_target, selected_text)
    }

    fn paste_command_output(
        &self,
        text: &str,
        expected_target: &TargetIdentity,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> CommandResult<CommandPasteOutcome> {
        text::paste_command_output(text, expected_target, &cancel)
    }

    fn run_command(
        &self,
        provider_id: Option<String>,
        provider_configs: std::collections::BTreeMap<String, crate::backend::CommandProviderConfig>,
        instruction: String,
        selected_text: Option<String>,
        screen_context: Option<String>,
        app_name: Option<String>,
        domain: Option<String>,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> CommandResult<CommandExecutionResult> {
        command_cli::run_command(
            provider_id.as_deref(),
            &provider_configs,
            &instruction,
            selected_text.as_deref(),
            screen_context.as_deref(),
            app_name.as_deref(),
            domain.as_deref(),
            Some(&self.events),
            cancel,
        )
    }
}
