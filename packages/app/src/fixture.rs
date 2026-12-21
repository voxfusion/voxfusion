//! Runs the interface against canned data instead of the native services.
//!
//! `VOXFUSION_FIXTURE` names a scenario file: the settings and data to start
//! with, which window to show and at what size. Scripted events arrive as
//! JSON lines on stdin. This is how the interface is screenshotted and
//! checked on machines without a microphone, models or macOS.

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::backend::*;

#[derive(Debug, Clone, Deserialize)]
pub struct Scenario {
    /// The system appearance the scenario was recorded with: `light` or `dark`.
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub window: ScenarioWindow,
    #[serde(default = "default_route")]
    pub route: String,
    pub size: (f32, f32),
    pub fixture: FixtureData,
}

fn default_route() -> String {
    "/".into()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScenarioWindow {
    #[default]
    Main,
    VoiceControl,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FixtureData {
    pub now: Option<DateTime<Utc>>,
    pub app_version: String,
    pub settings: Map<String, Value>,
    pub permissions: FixturePermissions,
    #[serde(default)]
    pub model_ready: bool,
    #[serde(default)]
    pub models: Vec<ModelInfo>,
    #[serde(default)]
    pub audio_devices: Vec<AudioDevice>,
    #[serde(default)]
    pub transcriptions: Vec<Transcription>,
    #[serde(default)]
    pub dictionary_words: Vec<DictionaryWord>,
    #[serde(default)]
    pub app_dictionaries: Vec<AppDictionary>,
    #[serde(default)]
    pub site_dictionaries: Vec<SiteDictionary>,
    #[serde(default)]
    pub app_instructions: Vec<AppInstruction>,
    #[serde(default)]
    pub site_styles: Vec<SiteStyle>,
    #[serde(default)]
    pub installed_apps: Vec<InstalledApp>,
    #[serde(default)]
    pub frontmost_app: Option<FrontmostApp>,
    #[serde(default)]
    pub command_providers: Vec<CommandProviderInfo>,
    #[serde(default)]
    pub selected_text: Option<String>,
    #[serde(default)]
    pub screen_context: Option<String>,
    #[serde(default)]
    pub command_output: Option<String>,
    #[serde(default)]
    pub update: Option<UpdateInfo>,
    /// The step the voice overlay's wave is held at.
    #[serde(default)]
    pub wave_offset: usize,
    /// Commands that never answer, to hold a loading state.
    #[serde(default)]
    pub pending: HashMap<String, bool>,
    /// Commands that fail, with their error.
    #[serde(default)]
    pub failures: HashMap<String, String>,
    /// Commands that take a while to answer, with the delay in milliseconds.
    #[serde(default)]
    pub latency: HashMap<String, u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FixturePermissions {
    /// `granted`, `prompt`, `denied`, or `checking` to never answer.
    pub microphone: String,
    /// What asking for the microphone leads to: `granted`, `denied`, `pending`.
    #[serde(default = "granted")]
    pub microphone_request: String,
    pub accessibility: bool,
}

fn granted() -> String {
    "granted".into()
}

pub fn load_scenario() -> Option<Scenario> {
    let path = std::env::var_os("VOXFUSION_FIXTURE")?;
    let contents = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read fixture {path:?}: {error}"));

    Some(
        serde_json::from_str(&contents)
            .unwrap_or_else(|error| panic!("cannot parse fixture {path:?}: {error}")),
    )
}

/// The clock scenarios run on: the scenario's start time, advancing normally.
static CLOCK: Mutex<Option<(DateTime<Utc>, Instant)>> = Mutex::new(None);

pub fn set_clock(now: DateTime<Utc>) {
    *CLOCK.lock().unwrap() = Some((now, Instant::now()));
}

pub fn now() -> Option<DateTime<Utc>> {
    let (start, started_at) = (*CLOCK.lock().unwrap())?;
    Some(start + chrono::Duration::from_std(started_at.elapsed()).ok()?)
}

const DOWNLOAD_RUNNING: u8 = 0;
const DOWNLOAD_COMPLETED: u8 = 1;
const DOWNLOAD_CANCELLED: u8 = 2;

pub struct FixtureBackend {
    data: Mutex<FixtureData>,
    events: EventSender,
    next_id: Mutex<u32>,
    /// In-flight downloads keyed by model id, each with its own attempt state
    /// so duplicate calls are rejected and cancellations or completions apply
    /// only to the registered attempt. Lock order: `downloads.0` -> `data`.
    downloads: (Mutex<HashMap<String, Arc<AtomicU8>>>, Condvar),
}

fn block_forever() -> ! {
    loop {
        std::thread::park();
    }
}

impl FixtureBackend {
    pub fn new(data: FixtureData, events: EventSender) -> Self {
        Self {
            data: Mutex::new(data),
            events,
            next_id: Mutex::new(1000),
            downloads: (Mutex::new(HashMap::new()), Condvar::new()),
        }
    }

    /// Applies the scenario's `latency`, `pending` and `failures` for
    /// `command`.
    fn gate(&self, command: &str) -> CommandResult<()> {
        let (latency, pending, failure) = {
            let data = self.data.lock().unwrap();
            (
                data.latency.get(command).copied(),
                data.pending.get(command).copied().unwrap_or(false),
                data.failures.get(command).cloned(),
            )
        };

        if let Some(milliseconds) = latency {
            std::thread::sleep(Duration::from_millis(milliseconds));
        }
        if let Some(failure) = failure {
            return Err(failure);
        }
        if pending {
            block_forever();
        }

        Ok(())
    }

    fn new_word(&self, word: &str) -> DictionaryWord {
        let mut next_id = self.next_id.lock().unwrap();
        *next_id += 1;
        let now = Utc::now().to_rfc3339();

        DictionaryWord {
            id: format!("mock-{}", *next_id),
            word: word.to_string(),
            created_at: now.clone(),
            updated_at: now,
        }
    }

    fn with<T>(&self, change: impl FnOnce(&mut FixtureData) -> T) -> T {
        change(&mut self.data.lock().unwrap())
    }
}

impl Backend for FixtureBackend {
    fn type_text(&self, _text: &str) -> CommandResult<()> {
        self.gate("type_text")
    }

    fn check_accessibility(&self) -> bool {
        // A probe that fails counts as "not granted", as it did in the
        // interface this was ported from.
        if self.gate("check_accessibility_probe").is_err() {
            return false;
        }

        self.with(|data| data.permissions.accessibility)
    }

    fn request_accessibility(&self) {}

    fn microphone_permission(&self) -> PermissionState {
        match self
            .with(|data| data.permissions.microphone.clone())
            .as_str()
        {
            "granted" => PermissionState::Granted,
            "denied" => PermissionState::Denied,
            "checking" => block_forever(),
            _ => PermissionState::Prompt,
        }
    }

    fn request_microphone_permission(&self) -> bool {
        match self
            .with(|data| data.permissions.microphone_request.clone())
            .as_str()
        {
            "granted" => {
                self.with(|data| data.permissions.microphone = "granted".into());
                true
            }
            "pending" => block_forever(),
            _ => {
                self.with(|data| data.permissions.microphone = "denied".into());
                false
            }
        }
    }

    fn start_system_key_watcher(&self) -> CommandResult<()> {
        self.gate("start_system_key_watcher")
    }

    fn list_audio_devices(&self) -> CommandResult<Vec<AudioDevice>> {
        self.gate("list_audio_devices")?;
        Ok(self.with(|data| data.audio_devices.clone()))
    }

    fn start_recording(
        &self,
        _device_name: Option<String>,
        _recording_id: u64,
    ) -> CommandResult<()> {
        self.gate("start_recording_with_device")
    }

    fn stop_recording(&self) -> Result<PathBuf, StopRecordingError> {
        self.gate("stop_recording_with_device")?;
        Ok(PathBuf::from("/tmp/mock-recording.wav"))
    }

    fn mute_media_for_recording(&self) -> CommandResult<()> {
        Ok(())
    }

    fn muffle_media_for_recording(&self) {}

    fn restore_media_after_recording(&self) -> CommandResult<()> {
        Ok(())
    }

    fn request_muffle_permission(&self) {}

    fn transcribe_audio(
        &self,
        _audio_path: PathBuf,
        _bundle_id: Option<String>,
        _app_name: Option<String>,
        _domain: Option<String>,
        _fallback_style: String,
        _retain_recording: bool,
        _command_mode: bool,
    ) -> CommandResult<TranscriptionResult> {
        self.gate("transcribe_audio")?;
        Ok(TranscriptionResult {
            text: "Mock transcription".into(),
            word_count: 2,
            processing_time_ms: 420,
            audio_duration_ms: Some(1800),
        })
    }

    fn discard_recording(&self, _audio_path: &Path) -> CommandResult<()> {
        self.gate("discard_recording")
    }

    fn save_transcription(
        &self,
        result: &TranscriptionResult,
        _audio_path: &Path,
        may_save: &Mutex<bool>,
    ) -> CommandResult<Option<Transcription>> {
        self.gate("save_transcription")?;
        let word = self.new_word("");
        let transcription = Transcription {
            id: word.id,
            text: result.text.clone(),
            word_count: result.word_count,
            processing_time_ms: result.processing_time_ms,
            audio_duration_ms: result.audio_duration_ms,
            created_at: word.created_at,
        };
        Ok(self.with(|data| {
            let allowed = may_save.lock().unwrap_or_else(|e| e.into_inner());
            if !*allowed {
                return None;
            }
            data.transcriptions.insert(0, transcription.clone());
            Some(transcription)
        }))
    }

    fn list_transcriptions(
        &self,
        limit: i64,
        cursor: Option<String>,
    ) -> CommandResult<TranscriptionPage> {
        self.gate("list_transcriptions")?;
        Ok(self.with(|data| {
            let items: Vec<_> = data
                .transcriptions
                .iter()
                .filter(|item| {
                    cursor
                        .as_ref()
                        .is_none_or(|cursor| &item.created_at < cursor)
                })
                .cloned()
                .collect();
            let limit = limit.max(0) as usize;

            TranscriptionPage {
                has_more: items.len() > limit,
                transcriptions: items.into_iter().take(limit).collect(),
                total_count: None,
            }
        }))
    }

    fn search_transcriptions(
        &self,
        query: &str,
        limit: i64,
        cursor: Option<TranscriptionCursor>,
    ) -> CommandResult<TranscriptionPage> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return self.list_transcriptions(limit, cursor.map(|c| c.created_at));
        }

        self.gate("search_transcriptions")?;
        let needle = fold_search_text(trimmed);
        Ok(self.with(|data| {
            let mut matching: Vec<_> = data
                .transcriptions
                .iter()
                .filter(|item| fold_search_text(&item.text).contains(&needle))
                .cloned()
                .collect();
            matching.sort_by(|a, b| {
                b.created_at
                    .cmp(&a.created_at)
                    .then_with(|| b.id.cmp(&a.id))
            });
            let total_count = matching.len();
            let items: Vec<_> = matching
                .into_iter()
                .filter(|item| {
                    cursor.as_ref().is_none_or(|cursor| {
                        (item.created_at.as_str(), item.id.as_str())
                            < (cursor.created_at.as_str(), cursor.id.as_str())
                    })
                })
                .collect();
            let limit = limit.max(0) as usize;

            TranscriptionPage {
                has_more: items.len() > limit,
                transcriptions: items.into_iter().take(limit).collect(),
                total_count: Some(total_count),
            }
        }))
    }

    fn delete_transcription(&self, id: &str) -> CommandResult<()> {
        self.gate("delete_transcription")?;
        self.with(|data| data.transcriptions.retain(|item| item.id != id));
        Ok(())
    }

    fn clear_transcriptions(&self) -> CommandResult<()> {
        self.gate("clear_transcriptions")?;
        self.with(|data| data.transcriptions.clear());
        Ok(())
    }

    fn check_model_status(&self) -> CommandResult<bool> {
        self.gate("check_model_status")?;
        Ok(self.with(|data| data.model_ready))
    }

    fn list_models(&self) -> CommandResult<Vec<ModelInfo>> {
        self.gate("list_models")?;
        Ok(self.with(|data| data.models.clone()))
    }

    fn set_active_model(&self, model_id: &str) -> CommandResult<()> {
        self.gate("set_active_model")?;
        self.with(|data| {
            for model in &mut data.models {
                model.active = model.id == model_id;
            }
        });
        Ok(())
    }

    fn download_model(&self, model_id: &str) -> CommandResult<()> {
        self.gate("download_model")?;
        if model_id == DEFAULT_MODEL_ID {
            self.gate("download_whisper_model")?;
        }
        let (downloads, changed) = &self.downloads;
        let mut active = downloads.lock().unwrap();
        let already_downloading = active.contains_key(model_id)
            || self.with(|data| {
                data.models
                    .iter()
                    .any(|model| model.id == model_id && model.downloading)
            });
        if already_downloading {
            return Err(DOWNLOAD_IN_PROGRESS_ERROR.into());
        }

        let attempt = Arc::new(AtomicU8::new(DOWNLOAD_RUNNING));
        active.insert(model_id.to_string(), attempt.clone());
        self.with(|data| {
            if let Some(model) = data.models.iter_mut().find(|model| model.id == model_id) {
                model.downloading = true;
            }
        });

        // Progress is scripted through events; this attempt waits until it is
        // cancelled, stopped, or completed at 100%.
        loop {
            match attempt.load(Ordering::SeqCst) {
                DOWNLOAD_RUNNING => active = changed.wait(active).unwrap(),
                DOWNLOAD_COMPLETED => return Ok(()),
                _ => return Err(DOWNLOAD_CANCELLED_ERROR.into()),
            }
        }
    }

    fn cancel_model_download(&self, model_id: &str) -> CommandResult<()> {
        self.gate("cancel_model_download")?;
        let (downloads, changed) = &self.downloads;
        let stopped = {
            let mut active = downloads.lock().unwrap();
            let removed = active.remove(model_id);
            if let Some(attempt) = &removed {
                attempt.store(DOWNLOAD_CANCELLED, Ordering::SeqCst);
            }
            let was_downloading = self.with(|data| {
                let mut found = false;
                for model in &mut data.models {
                    if model.id == model_id && model.downloading {
                        model.downloading = false;
                        found = true;
                    }
                }
                found
            });
            changed.notify_all();
            removed.is_some() || was_downloading
        };
        if !stopped {
            return Err(format!("No download in progress for {model_id}"));
        }
        self.events.emit(AppEvent::ModelDownloadStopped {
            model_id: model_id.to_string(),
        });
        Ok(())
    }

    fn remove_model(&self, model_id: &str) -> CommandResult<u64> {
        self.gate("remove_model")?;
        let (downloads, _) = &self.downloads;
        let active = downloads.lock().unwrap();
        self.with(|data| {
            let model = data
                .models
                .iter_mut()
                .find(|model| model.id == model_id)
                .ok_or_else(|| format!("Unknown model: {model_id}"))?;
            if model.kind == ModelKind::Transcription && model.active {
                return Err(format!(
                    "Cannot remove {} while it is the active model. Select another model first.",
                    model.name
                ));
            }
            if active.contains_key(model_id) || model.downloading {
                return Err(format!(
                    "Cannot remove {} while it is downloading.",
                    model.name
                ));
            }
            model.downloaded = false;
            model.has_files = false;
            let freed = model.disk_size_bytes.replace(0).unwrap_or(0);
            Ok(freed)
        })
    }

    fn list_dictionary_words(&self) -> CommandResult<Vec<DictionaryWord>> {
        self.gate("list_dictionary_words")?;
        Ok(self.with(|data| data.dictionary_words.clone()))
    }

    fn add_dictionary_word(&self, word: &str) -> CommandResult<DictionaryWord> {
        self.gate("add_dictionary_word")?;
        let word = self.new_word(word);
        self.with(|data| data.dictionary_words.insert(0, word.clone()));
        Ok(word)
    }

    fn update_dictionary_word(&self, id: &str, word: &str) -> CommandResult<DictionaryWord> {
        self.gate("update_dictionary_word")?;
        self.with(|data| {
            let entry = data
                .dictionary_words
                .iter_mut()
                .find(|entry| entry.id == id)
                .ok_or("Word not found")?;
            entry.word = word.to_string();
            Ok(entry.clone())
        })
    }

    fn delete_dictionary_word(&self, id: &str) -> CommandResult<()> {
        self.gate("delete_dictionary_word")?;
        self.with(|data| data.dictionary_words.retain(|entry| entry.id != id));
        Ok(())
    }

    fn list_app_dictionaries(&self) -> CommandResult<Vec<AppDictionary>> {
        self.gate("list_app_dictionaries")?;
        Ok(self.with(|data| data.app_dictionaries.clone()))
    }

    fn add_app_dictionary_word(
        &self,
        bundle_id: &str,
        app_name: &str,
        word: &str,
    ) -> CommandResult<DictionaryWord> {
        self.gate("add_app_dictionary_word")?;
        let word = self.new_word(word);
        self.with(|data| {
            let position = data
                .app_dictionaries
                .iter()
                .position(|group| group.bundle_id == bundle_id)
                .unwrap_or_else(|| {
                    data.app_dictionaries.push(AppDictionary {
                        bundle_id: bundle_id.to_string(),
                        app_name: app_name.to_string(),
                        words: Vec::new(),
                    });
                    data.app_dictionaries.len() - 1
                });
            data.app_dictionaries[position].words.push(word.clone());
        });
        Ok(word)
    }

    fn update_app_dictionary_word(&self, id: &str, word: &str) -> CommandResult<DictionaryWord> {
        self.gate("update_app_dictionary_word")?;
        self.with(|data| {
            let entry = data
                .app_dictionaries
                .iter_mut()
                .flat_map(|group| group.words.iter_mut())
                .find(|entry| entry.id == id)
                .ok_or("Word not found")?;
            entry.word = word.to_string();
            Ok(entry.clone())
        })
    }

    fn delete_app_dictionary_word(&self, id: &str) -> CommandResult<()> {
        self.gate("delete_app_dictionary_word")?;
        self.with(|data| {
            for group in &mut data.app_dictionaries {
                group.words.retain(|entry| entry.id != id);
            }
        });
        Ok(())
    }

    fn delete_app_dictionary(&self, bundle_id: &str) -> CommandResult<()> {
        self.gate("delete_app_dictionary")?;
        self.with(|data| {
            data.app_dictionaries
                .retain(|group| group.bundle_id != bundle_id)
        });
        Ok(())
    }

    fn list_site_dictionaries(&self) -> CommandResult<Vec<SiteDictionary>> {
        self.gate("list_site_dictionaries")?;
        Ok(self.with(|data| data.site_dictionaries.clone()))
    }

    fn add_site_dictionary_word(&self, domain: &str, word: &str) -> CommandResult<DictionaryWord> {
        self.gate("add_site_dictionary_word")?;
        if domain.trim().is_empty() {
            return Err("Invalid domain".to_string());
        }
        let word = self.new_word(word);
        self.with(|data| -> CommandResult<()> {
            if let Some(group) = data
                .site_dictionaries
                .iter_mut()
                .find(|group| group.domain == domain)
            {
                group.words.push(word.clone());
                return Ok(());
            }

            let domain =
                normalize_storage_domain(domain).ok_or_else(|| "Invalid domain".to_string())?;
            let position = data
                .site_dictionaries
                .iter()
                .position(|group| group.domain == domain)
                .unwrap_or_else(|| {
                    data.site_dictionaries.push(SiteDictionary {
                        domain,
                        words: Vec::new(),
                    });
                    data.site_dictionaries.len() - 1
                });
            data.site_dictionaries[position].words.push(word.clone());
            Ok(())
        })?;
        Ok(word)
    }

    fn update_site_dictionary_word(&self, id: &str, word: &str) -> CommandResult<DictionaryWord> {
        self.gate("update_site_dictionary_word")?;
        self.with(|data| {
            let entry = data
                .site_dictionaries
                .iter_mut()
                .flat_map(|group| group.words.iter_mut())
                .find(|entry| entry.id == id)
                .ok_or("Word not found")?;
            entry.word = word.to_string();
            Ok(entry.clone())
        })
    }

    fn delete_site_dictionary_word(&self, id: &str) -> CommandResult<()> {
        self.gate("delete_site_dictionary_word")?;
        self.with(|data| {
            for group in &mut data.site_dictionaries {
                group.words.retain(|entry| entry.id != id);
            }
        });
        Ok(())
    }

    fn delete_site_dictionary(&self, domain: &str) -> CommandResult<()> {
        self.gate("delete_site_dictionary")?;
        if domain.trim().is_empty() {
            return Err("Invalid domain".to_string());
        }
        self.with(|data| {
            data.site_dictionaries
                .retain(|group| group.domain != domain)
        });
        Ok(())
    }

    fn list_installed_apps(&self) -> CommandResult<Vec<InstalledApp>> {
        self.gate("list_installed_apps")?;
        Ok(self.with(|data| data.installed_apps.clone()))
    }

    fn get_frontmost_app(&self) -> CommandResult<Option<FrontmostApp>> {
        self.gate("get_frontmost_app")?;
        Ok(self.with(|data| data.frontmost_app.clone()))
    }

    fn list_app_instructions(&self) -> CommandResult<Vec<AppInstruction>> {
        self.gate("list_app_instructions")?;
        Ok(self.with(|data| data.app_instructions.clone()))
    }

    fn set_app_instruction(
        &self,
        bundle_id: &str,
        app_name: &str,
        style: &str,
    ) -> CommandResult<AppInstruction> {
        self.gate("set_app_instruction")?;
        let fresh = self.new_word("");
        Ok(self.with(|data| {
            if let Some(existing) = data
                .app_instructions
                .iter_mut()
                .find(|instruction| instruction.bundle_id == bundle_id)
            {
                existing.style = style.to_string();
                return existing.clone();
            }

            let instruction = AppInstruction {
                id: fresh.id,
                bundle_id: bundle_id.to_string(),
                app_name: app_name.to_string(),
                style: style.to_string(),
                created_at: fresh.created_at,
                updated_at: fresh.updated_at,
            };
            data.app_instructions.push(instruction.clone());
            instruction
        }))
    }

    fn delete_app_instruction(&self, id: &str) -> CommandResult<()> {
        self.gate("delete_app_instruction")?;
        self.with(|data| {
            data.app_instructions
                .retain(|instruction| instruction.id != id)
        });
        Ok(())
    }

    fn list_site_styles(&self) -> CommandResult<Vec<SiteStyle>> {
        self.gate("list_site_styles")?;
        Ok(self.with(|data| data.site_styles.clone()))
    }

    fn set_site_style(&self, domain: &str, style: &str) -> CommandResult<SiteStyle> {
        self.gate("set_site_style")?;
        if domain.trim().is_empty() {
            return Err("Invalid domain".to_string());
        }
        let fresh = self.new_word("");
        self.with(|data| {
            if let Some(existing) = data
                .site_styles
                .iter_mut()
                .find(|site| site.domain == domain)
            {
                existing.style = style.to_string();
                return Ok(existing.clone());
            }

            let domain =
                normalize_storage_domain(domain).ok_or_else(|| "Invalid domain".to_string())?;
            if let Some(existing) = data
                .site_styles
                .iter_mut()
                .find(|site| site.domain == domain)
            {
                existing.style = style.to_string();
                return Ok(existing.clone());
            }

            let site = SiteStyle {
                id: fresh.id,
                domain,
                style: style.to_string(),
                created_at: fresh.created_at,
                updated_at: fresh.updated_at,
            };
            data.site_styles.push(site.clone());
            Ok(site)
        })
    }

    fn delete_site_style(&self, id: &str) -> CommandResult<()> {
        self.gate("delete_site_style")?;
        self.with(|data| data.site_styles.retain(|site| site.id != id));
        Ok(())
    }

    fn register_shortcut(&self, _shortcut: &str) -> CommandResult<()> {
        Ok(())
    }

    fn unregister_shortcut(&self, _shortcut: &str) -> CommandResult<()> {
        Ok(())
    }

    fn list_command_providers(&self) -> CommandResult<Vec<CommandProviderInfo>> {
        self.gate("list_command_providers")?;
        Ok(self.with(|data| data.command_providers.clone()))
    }

    fn capture_command_context(&self) -> CommandResult<CommandContext> {
        self.gate("capture_command_context")?;
        Ok(self.with(|data| {
            let frontmost = data.frontmost_app.clone();
            let selection_hash = data.selected_text.as_deref().map(|s| {
                let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                for b in s.as_bytes() {
                    h ^= u64::from(*b);
                    h = h.wrapping_mul(0x0000_0100_0000_01b3);
                }
                h
            });
            let target = TargetIdentity {
                app_id: frontmost.as_ref().map(|a| a.bundle_id.clone()),
                pid: frontmost.as_ref().map(|_| 4242),
                window_id: frontmost.as_ref().map(|_| 1),
                element_hash: frontmost.as_ref().map(|_| 777),
                domain: frontmost.as_ref().and_then(|a| a.domain.clone()),
                document_hash: None,
                selection_range: Some((
                    0,
                    data.selected_text
                        .as_deref()
                        .map_or(0, |s| s.encode_utf16().count() as u64),
                )),
                selection_marker_bytes: None,
                selection_hash,
                selection_unverifiable: false,
            };
            CommandContext {
                frontmost,
                selected_text: data.selected_text.clone(),
                target,
            }
        }))
    }

    fn capture_command_screen_context(
        &self,
        _expected_target: &TargetIdentity,
        _selected_text: Option<&str>,
    ) -> CommandResult<Option<String>> {
        self.gate("capture_command_screen_context")?;
        Ok(self.with(|data| data.screen_context.clone()))
    }

    fn paste_command_output(
        &self,
        _text: &str,
        expected_target: &TargetIdentity,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    ) -> CommandResult<CommandPasteOutcome> {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(CommandPasteOutcome::Cancelled);
        }
        self.gate("paste_command_output")?;
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(CommandPasteOutcome::Cancelled);
        }
        let current = self.with(|data| {
            let selection_hash = data.selected_text.as_deref().map(|s| {
                let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                for b in s.as_bytes() {
                    h ^= u64::from(*b);
                    h = h.wrapping_mul(0x0000_0100_0000_01b3);
                }
                h
            });
            TargetIdentity {
                app_id: data.frontmost_app.as_ref().map(|a| a.bundle_id.clone()),
                pid: data.frontmost_app.as_ref().map(|_| 4242),
                window_id: data.frontmost_app.as_ref().map(|_| 1),
                element_hash: data.frontmost_app.as_ref().map(|_| 777),
                domain: data.frontmost_app.as_ref().and_then(|a| a.domain.clone()),
                document_hash: None,
                selection_range: Some((
                    0,
                    data.selected_text
                        .as_deref()
                        .map_or(0, |s| s.encode_utf16().count() as u64),
                )),
                selection_marker_bytes: None,
                selection_hash,
                selection_unverifiable: false,
            }
        });
        if !expected_target.matches(&current) {
            return Ok(CommandPasteOutcome::TargetChanged);
        }
        Ok(CommandPasteOutcome::Pasted)
    }

    fn run_command(
        &self,
        provider_id: Option<String>,
        _provider_configs: std::collections::BTreeMap<String, crate::backend::CommandProviderConfig>,
        instruction: String,
        selected_text: Option<String>,
        _screen_context: Option<String>,
        _app_name: Option<String>,
        _domain: Option<String>,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    ) -> CommandResult<CommandExecutionResult> {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Err("Command cancelled.".to_string());
        }
        self.gate("run_command")?;
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Err("Command cancelled.".to_string());
        }
        let (provider_id, provider_name, output) = self.with(|data| {
            let chosen = provider_id
                .as_deref()
                .and_then(|id| data.command_providers.iter().find(|p| p.id == id))
                .or_else(|| {
                    data.command_providers
                        .iter()
                        .find(|p| p.status == CommandCliStatus::Ready)
                });
            let (id, name) = match chosen {
                Some(p) => (p.id.clone(), p.name.clone()),
                None => ("claude".to_string(), "Claude Code".to_string()),
            };
            let output = data.command_output.clone().unwrap_or_else(|| {
                match selected_text.filter(|s| !s.trim().is_empty()) {
                    Some(text) => format!("{text} [applied: {instruction}]"),
                    None => format!("Result for: {instruction}"),
                }
            });
            (id, name, output)
        });
        Ok(CommandExecutionResult {
            provider_id,
            provider_name,
            output,
            processing_time_ms: 850,
        })
    }
}

/// An updater whose download is scripted from stdin.
pub struct FixtureUpdater {
    update: Option<UpdateInfo>,
    download_events: async_channel::Receiver<UpdateDownloadEvent>,
}

impl Updater for FixtureUpdater {
    fn check(&self) -> CommandResult<Option<UpdateInfo>> {
        Ok(self.update.clone())
    }

    fn download_and_install(
        &self,
        _update: &UpdateInfo,
        on_event: &mut dyn FnMut(UpdateDownloadEvent),
    ) -> CommandResult<()> {
        while let Ok(event) = self.download_events.recv_blocking() {
            on_event(event);
        }
        block_forever()
    }

    fn relaunch(&self) {}
}

/// One line of the script on stdin.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum Command {
    Emit {
        event: String,
        #[serde(default)]
        payload: Value,
    },
    UpdateEvent {
        message: UpdateDownloadEvent,
    },
    Shortcut {
        shortcut: String,
        state: ShortcutState,
    },
    Wheel(Wheel),
    /// Replaces the scenario's `failures`, so that a retry can succeed.
    Failures {
        failures: HashMap<String, String>,
    },
}

/// A scroll by an exact distance, which a virtual display's wheel clicks
/// cannot express.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Wheel {
    pub x: f32,
    pub y: f32,
    /// Positive scrolls the content up, revealing what is below.
    pub dy: f32,
}

fn parse_event(event: String, payload: Value) -> Result<AppEvent, serde_json::Error> {
    let mut wire = Map::new();
    wire.insert("event".into(), Value::String(event));
    if !payload.is_null() {
        wire.insert("payload".into(), payload);
    }

    serde_json::from_value(Value::Object(wire))
}

/// Builds the fixture services and starts reading the script from stdin.
pub fn services(
    data: FixtureData,
    events: EventSender,
) -> (SharedBackend, SharedUpdater, async_channel::Receiver<Wheel>) {
    let (download_sender, download_events) = async_channel::unbounded();
    let (wheel_sender, wheels) = async_channel::unbounded();
    let updater = FixtureUpdater {
        update: data.update.clone(),
        download_events,
    };
    let backend = std::sync::Arc::new(FixtureBackend::new(data, events.clone()));
    let scripted = backend.clone();

    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }

            match serde_json::from_str::<Command>(&line) {
                Ok(Command::Emit { event, payload }) => match parse_event(event, payload) {
                    Ok(event) => {
                        // Mirror model download/removal events into fixture
                        // state so later `list_models` calls see partial files,
                        // completed downloads, and removals like the real backend.
                        match &event {
                            AppEvent::ModelDownloadProgress(report) => {
                                let (downloads, changed) = &scripted.downloads;
                                let mut active = downloads.lock().unwrap();
                                if report.progress >= 100
                                    && let Some(attempt) = active.remove(&report.model_id)
                                {
                                    attempt.store(DOWNLOAD_COMPLETED, Ordering::SeqCst);
                                }
                                scripted.with(|data| {
                                    for model in &mut data.models {
                                        if model.id == report.model_id {
                                            if report.progress >= 100 {
                                                model.downloaded = true;
                                                model.has_files = true;
                                                model.downloading = false;
                                                let size = if report.total_bytes > 0 {
                                                    report.total_bytes
                                                } else {
                                                    report.downloaded_bytes
                                                };
                                                if size > 0 {
                                                    model.disk_size_bytes = Some(size);
                                                }
                                            } else {
                                                model.downloading = true;
                                                if report.downloaded_bytes > 0 {
                                                    model.has_files = true;
                                                    model.disk_size_bytes =
                                                        Some(report.downloaded_bytes);
                                                }
                                            }
                                        }
                                    }
                                });
                                if report.progress >= 100 {
                                    changed.notify_all();
                                }
                            }
                            AppEvent::ModelVerifying { model_id } => {
                                let (downloads, _) = &scripted.downloads;
                                let _active = downloads.lock().unwrap();
                                scripted.with(|data| {
                                    for model in &mut data.models {
                                        if model.id == *model_id {
                                            model.downloading = true;
                                        }
                                    }
                                });
                            }
                            AppEvent::ModelDownloadStopped { model_id } => {
                                let (downloads, changed) = &scripted.downloads;
                                let mut active = downloads.lock().unwrap();
                                if let Some(attempt) = active.remove(model_id) {
                                    attempt.store(DOWNLOAD_CANCELLED, Ordering::SeqCst);
                                }
                                scripted.with(|data| {
                                    for model in &mut data.models {
                                        if model.id == *model_id {
                                            model.downloading = false;
                                        }
                                    }
                                });
                                changed.notify_all();
                            }
                            AppEvent::ModelRemoved { model_id, .. } => {
                                scripted.with(|data| {
                                    for model in &mut data.models {
                                        if model.id == *model_id {
                                            model.downloaded = false;
                                            model.has_files = false;
                                            model.disk_size_bytes = Some(0);
                                        }
                                    }
                                });
                            }
                            _ => {}
                        }
                        events.emit(event);
                    }
                    Err(error) => eprintln!("fixture: unknown event in {line}: {error}"),
                },
                Ok(Command::UpdateEvent { message }) => {
                    let _ = download_sender.send_blocking(message);
                }
                Ok(Command::Shortcut { shortcut, state }) => {
                    events.emit(AppEvent::GlobalShortcut { shortcut, state });
                }
                Ok(Command::Wheel(wheel)) => {
                    let _ = wheel_sender.send_blocking(wheel);
                }
                Ok(Command::Failures { failures }) => {
                    scripted.with(|data| data.failures = failures);
                }
                Err(error) => eprintln!("fixture: cannot parse {line}: {error}"),
            }
        }
    });

    (backend, std::sync::Arc::new(updater), wheels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn script_events_use_the_tauri_event_names() {
        assert_eq!(
            parse_event(
                "model-download-progress".into(),
                json!({ "modelId": "m", "progress": 42, "downloadedBytes": 10, "totalBytes": 20 })
            )
            .unwrap(),
            AppEvent::ModelDownloadProgress(ModelDownloadProgress {
                model_id: "m".into(),
                progress: 42,
                downloaded_bytes: 10,
                total_bytes: 20,
            })
        );
        assert_eq!(
            parse_event(
                "system-key-pressed".into(),
                json!({ "key": "leftControl", "pressedKeys": ["leftControl", "leftOption"] })
            )
            .unwrap(),
            AppEvent::SystemKeyPressed {
                key: SystemKey::LeftControl,
                pressed_keys: vec![SystemKey::LeftControl, SystemKey::LeftOption],
            }
        );
        assert_eq!(
            parse_event("transcription-created".into(), Value::Null).unwrap(),
            AppEvent::TranscriptionCreated
        );
        assert_eq!(
            parse_event("audio-level".into(), json!(0.5)).unwrap(),
            AppEvent::AudioLevel(0.5)
        );
        assert_eq!(
            parse_event("hotkey-recorder-active".into(), json!({ "active": true })).unwrap(),
            AppEvent::HotkeyRecorderActive { active: true }
        );
    }
}
