use chrono::Local;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Stream, StreamError};
use hound::{SampleFormat, WavSpec, WavWriter};
use std::fs::{File, create_dir_all};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use super::microphones::{self, InputKind};
use crate::backend::{AppEvent, AudioDevice, EventSender, InputStall, StopRecordingError};

type Wav = WavWriter<BufWriter<File>>;
type WavWriterHandle = Arc<Mutex<Option<Wav>>>;

struct SafeStream(Stream);

unsafe impl Send for SafeStream {}
unsafe impl Sync for SafeStream {}

/// The dictation currently being captured. Stream callbacks and the input
/// watchdog carry the recording `id`, so late events from an earlier stream
/// cannot touch a newer recording.
struct Recording {
    sink: Sink,
    input: Input,
    /// Set while another microphone is being opened to take over from the
    /// built-in one, which the lid has disconnected; the watchdog waits.
    switching_input: bool,
    save_path: PathBuf,
}

/// Where a recording's samples go, whichever microphone they come from.
#[derive(Clone)]
struct Sink {
    id: u64,
    writer: WavWriterHandle,
    /// The file's format, which a microphone that takes over is converted to.
    spec: WavSpec,
    events: EventSender,
}

/// A microphone feeding a recording.
struct Input {
    device: cpal::Device,
    stream: SafeStream,
    kind: InputKind,
    clock: Arc<InputClock>,
    /// Cleared when another microphone takes over the recording. A callback
    /// of this stream still in flight then writes nothing, and its errors no
    /// longer end the recording.
    current: Arc<AtomicBool>,
}

/// When an input was opened and when it last delivered samples.
struct InputClock {
    opened_ms: u64,
    last_input_ms: AtomicU64,
    last_processed_ms: AtomicU64,
}

struct Recorder {
    active: Option<Recording>,
    // Keep the cause until Stop consumes it or another recording starts.
    interruption: Option<StopRecordingError>,
}

static RECORDER: Mutex<Recorder> = Mutex::new(Recorder {
    active: None,
    interruption: None,
});
/// Gates creating temporary recordings or Parakeet scratch WAVs against app
/// shutdown so a background worker cannot create a new file after shutdown
/// starts cleaning up pending recordings.
static SHUTDOWN_GATE: Mutex<bool> = Mutex::new(false);
/// Discarded recording paths whose initial deletion failed (for example, when
/// finalizing a WAV failed during stop or cancel), retried on shutdown.
static UNDELETED_DISCARDS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn record_failed_discard(path: &Path) {
    let mut discards = UNDELETED_DISCARDS.lock().unwrap_or_else(|e| e.into_inner());
    if !discards.iter().any(|tracked| tracked == path) {
        discards.push(path.to_path_buf());
    }
}

/// Prevents new recordings or temporary transcription scratch WAVs from being
/// created once application shutdown starts, and retries any previously failed
/// recording deletions.
pub fn begin_shutdown() {
    {
        let mut shutting_down = SHUTDOWN_GATE.lock().unwrap_or_else(|e| e.into_inner());
        *shutting_down = true;
    }

    let leftover =
        std::mem::take(&mut *UNDELETED_DISCARDS.lock().unwrap_or_else(|e| e.into_inner()));
    for path in leftover {
        let _ = discard_recording(&path);
    }
}

/// Runs `f` while holding the shutdown gate so shutdown cannot run cleanup
/// concurrently with file creation. Returns an error without running `f` if
/// shutdown has already started.
pub fn while_not_shutting_down<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let shutting_down = SHUTDOWN_GATE.lock().unwrap_or_else(|e| e.into_inner());
    if *shutting_down {
        return Err("Application is shutting down.".to_string());
    }
    f()
}

/// How long a newly opened input may take to deliver its first samples.
/// Bluetooth microphones switch profiles when opened and can take seconds.
const FIRST_INPUT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a running input may stop delivering samples before recovery.
/// CPAL may not report a disconnect when the mic is the system default.
const INPUT_STALL_TIMEOUT: Duration = Duration::from_secs(2);
const INPUT_WATCHDOG_INTERVAL: Duration = Duration::from_millis(250);
const NO_INPUT_YET: u64 = u64::MAX;

/// How many dictation WAVs to keep on disk (newest first). Everything older
/// is pruned after each successful transcription.
pub const RECORDINGS_TO_KEEP: usize = 20;

fn read_device_name(device: &cpal::Device) -> Option<String> {
    device
        .description()
        .ok()
        .map(|description| description.name().to_string())
}

pub fn list_audio_devices() -> Result<Vec<AudioDevice>, String> {
    let host = cpal::default_host();

    let default_device_name = host
        .default_input_device()
        .and_then(|d| read_device_name(&d));

    let devices = host
        .input_devices()
        .map_err(|e| e.to_string())?
        .filter_map(|device| {
            read_device_name(&device).and_then(|name| {
                // Filter out inactive capture devices
                if name.contains("Capture Inactive") {
                    return None;
                }
                Some(AudioDevice {
                    is_default: default_device_name.as_ref() == Some(&name),
                    name,
                })
            })
        })
        .collect();

    Ok(devices)
}

/// The microphone a recording uses: the one chosen in the settings, or the
/// system default — avoiding a closed laptop's built-in microphone, and
/// avoiding switching a Bluetooth headset into its slow, low-bandwidth call
/// profile when using the system default and a wired or built-in mic is ready.
pub(super) fn input_device(
    host: &cpal::Host,
    device_name: Option<&str>,
) -> Result<(cpal::Device, InputKind), String> {
    let explicit = device_name
        .filter(|name| *name != "default" && !name.is_empty())
        .is_some();
    let device = chosen_input_device(host, device_name)?;
    let kind = microphones::kind(&device);

    if !explicit
        && kind == InputKind::Bluetooth
        && let Some((preferred, preferred_kind)) = microphones::non_bluetooth_default(host)
    {
        log::info!(
            target: "audio",
            "bluetooth_default_microphone_skipped device={:?} replacement={:?} kind={preferred_kind:?}",
            read_device_name(&device).unwrap_or_default(),
            read_device_name(&preferred).unwrap_or_default()
        );
        return Ok((preferred, preferred_kind));
    }

    if kind != InputKind::BuiltIn || !microphones::lid_closed() {
        return Ok((device, kind));
    }

    match microphones::replacement(host) {
        Some((replacement, replacement_kind)) => {
            log::info!(
                target: "audio",
                "built_in_microphone_skipped reason=lid_closed device={:?} kind={replacement_kind:?}",
                read_device_name(&replacement).unwrap_or_default()
            );
            Ok((replacement, replacement_kind))
        }
        None => {
            log::warn!(target: "audio", "built_in_microphone_lid_closed no_other_microphone");
            Ok((device, kind))
        }
    }
}

fn chosen_input_device(
    host: &cpal::Host,
    device_name: Option<&str>,
) -> Result<cpal::Device, String> {
    if let Some(name) = device_name.filter(|name| *name != "default" && !name.is_empty()) {
        let found = host
            .input_devices()
            .map_err(|err| err.to_string())?
            .find(|device| read_device_name(device).as_deref() == Some(name));
        if let Some(device) = found {
            return Ok(device);
        }
        // The saved device may have been unplugged; fall back to the system
        // default input instead of failing the dictation.
        log::warn!(
            target: "audio",
            "input device not found, falling back to default device_name={name:?}"
        );
    }

    host.default_input_device()
        .ok_or_else(|| "No input device available".to_string())
}

pub fn start_recording_with_device(
    events: &EventSender,
    device_name: Option<String>,
    id: u64,
) -> Result<(), String> {
    let mut recorder = RECORDER.lock().map_err(|err| err.to_string())?;
    if recorder.active.is_some() {
        return Err("Recording is already in progress.".to_string());
    }

    let host = cpal::default_host();
    let (device, kind) = input_device(&host, device_name.as_deref())?;
    let supported_config = device
        .default_input_config()
        .map_err(|err| err.to_string())?;
    let sample_format = supported_config.sample_format();
    let config: cpal::StreamConfig = supported_config.config();

    // Capture as f32 whatever the hardware format is; CoreAudio converts, and
    // on Windows/Linux we convert non-f32 device samples in the callback so
    // the WAV spec stays independent of the device.
    let spec = WavSpec {
        channels: config.channels,
        sample_rate: config.sample_rate,
        bits_per_sample: 32,
        sample_format: SampleFormat::Float,
    };
    let (save_path, writer) = while_not_shutting_down(|| {
        let save_path = get_save_path(id)?;
        let writer = WavWriter::create(&save_path, spec).map_err(|err| err.to_string())?;
        Ok((save_path, writer))
    })?;
    let writer: WavWriterHandle = Arc::new(Mutex::new(Some(writer)));

    let sink = Sink {
        id,
        writer,
        spec,
        events: events.clone(),
    };
    let input = match open_input(&sink, &device, kind, &config, sample_format, true) {
        Ok(input) => input,
        Err(err) => {
            discard_recording_file(&sink.writer, &save_path);
            return Err(err);
        }
    };

    // Only publish the recording once the stream is running — any error above
    // leaves the recorder ready for a retry.
    recorder.interruption = None;
    recorder.active = Some(Recording {
        sink,
        input,
        switching_input: false,
        save_path,
    });
    drop(recorder);

    log::info!(
        target: "audio",
        "recording_started id={id} device={:?} kind={kind:?} sample_rate={} channels={}",
        read_device_name(&device).unwrap_or_default(),
        config.sample_rate,
        config.channels
    );

    let spawned = std::thread::Builder::new()
        .name("audio-input-watchdog".into())
        .spawn(move || watch_input(id));
    if let Err(err) = spawned {
        log::warn!(target: "audio", "input watchdog not started id={id} error={err}");
    }

    Ok(())
}

/// Opens `device` to write into `sink`, converted to its format when the
/// device's differs. Unless it is `current`, the stream writes nothing until
/// it is made so.
fn open_input(
    sink: &Sink,
    device: &cpal::Device,
    kind: InputKind,
    config: &cpal::StreamConfig,
    sample_format: cpal::SampleFormat,
    current: bool,
) -> Result<Input, String> {
    let id = sink.id;
    let clock = Arc::new(InputClock {
        opened_ms: elapsed_ms(),
        last_input_ms: AtomicU64::new(NO_INPUT_YET),
        last_processed_ms: AtomicU64::new(NO_INPUT_YET),
    });
    let current = Arc::new(AtomicBool::new(current));

    let data_writer = sink.writer.clone();
    let data_events = sink.events.clone();
    let data_clock = clock.clone();
    let data_current = current.clone();
    let mut converter = Converter::new(
        config.channels,
        config.sample_rate,
        sink.spec.channels,
        sink.spec.sample_rate,
    );
    let mut last_level_emit_ms = 0;

    // Surface stream errors (e.g. mic unplugged mid-recording) to the interface
    // and release the recorder so the next hotkey press can start fresh.
    let err_clock = clock.clone();
    let err_current = current.clone();
    let err_fn = move |err: StreamError| {
        if matches!(err, StreamError::BufferUnderrun) {
            log::warn!(target: "audio", "recording stream overrun id={id}");
            return;
        }
        // A microphone that was taken over from may fail as it goes away.
        if !err_current.load(Ordering::Relaxed) {
            log::info!(target: "audio", "inactive input stream error id={id}: {err}");
            return;
        }
        // Errors can arrive on CoreAudio's realtime thread; tear down elsewhere.
        let clock = err_clock.clone();
        let message = err.to_string();
        std::thread::spawn(move || fail_recording(id, &clock, message, None));
    };

    let mut handle_f32 = move |data: &[f32]| {
        if data.is_empty() {
            return;
        }
        data_clock
            .last_input_ms
            .store(elapsed_ms(), Ordering::Relaxed);
        // `current` is read under the writer's lock, which switching
        // microphones takes: no sample of the previous microphone
        // follows one of the next.
        if data_current.load(Ordering::Relaxed)
            && let Ok(mut guard) = data_writer.try_lock()
            && data_current.load(Ordering::Relaxed)
            && let Some(writer) = guard.as_mut()
        {
            write_input_data_with_levels(
                converter.convert(data),
                writer,
                &data_events,
                &mut last_level_emit_ms,
            );
            data_clock
                .last_processed_ms
                .store(elapsed_ms(), Ordering::Relaxed);
        }
    };

    // On Windows WASAPI, CPAL opens shared-mode streams with
    // AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, so requesting F32 lets WASAPI
    // convert any hardware format cleanly and avoids CPAL 0.17's malformed
    // WAVEFORMATEXTENSIBLE for 24-bit (I24/U24) endpoints.
    let sample_format = if cfg!(target_os = "windows") {
        cpal::SampleFormat::F32
    } else {
        sample_format
    };

    let stream = match sample_format {
        cpal::SampleFormat::F32 => device
            .build_input_stream(
                config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| handle_f32(data),
                err_fn,
                None,
            )
            .map_err(|err| err.to_string())?,
        cpal::SampleFormat::I16 => {
            build_converted_input_stream::<i16>(device, config, handle_f32, err_fn)?
        }
        cpal::SampleFormat::U16 => {
            build_converted_input_stream::<u16>(device, config, handle_f32, err_fn)?
        }
        cpal::SampleFormat::I24 => {
            build_converted_input_stream::<cpal::I24>(device, config, handle_f32, err_fn)?
        }
        cpal::SampleFormat::U24 => {
            build_converted_input_stream::<cpal::U24>(device, config, handle_f32, err_fn)?
        }
        cpal::SampleFormat::I32 => {
            build_converted_input_stream::<i32>(device, config, handle_f32, err_fn)?
        }
        cpal::SampleFormat::U32 => {
            build_converted_input_stream::<u32>(device, config, handle_f32, err_fn)?
        }
        cpal::SampleFormat::I64 => {
            build_converted_input_stream::<i64>(device, config, handle_f32, err_fn)?
        }
        cpal::SampleFormat::U64 => {
            build_converted_input_stream::<u64>(device, config, handle_f32, err_fn)?
        }
        cpal::SampleFormat::I8 => {
            build_converted_input_stream::<i8>(device, config, handle_f32, err_fn)?
        }
        cpal::SampleFormat::U8 => {
            build_converted_input_stream::<u8>(device, config, handle_f32, err_fn)?
        }
        cpal::SampleFormat::F64 => {
            build_converted_input_stream::<f64>(device, config, handle_f32, err_fn)?
        }
        other => {
            return Err(format!("Unsupported input sample format: {other:?}"));
        }
    };
    stream.play().map_err(|err| err.to_string())?;

    Ok(Input {
        device: device.clone(),
        stream: SafeStream(stream),
        kind,
        clock,
        current,
    })
}

fn build_converted_input_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut handle_f32: impl FnMut(&[f32]) + Send + 'static,
    err_fn: impl FnMut(StreamError) + Send + 'static,
) -> Result<Stream, String>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    let mut converted: Vec<f32> = Vec::new();
    device
        .build_input_stream(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                converted.clear();
                converted.extend(data.iter().map(|&sample| cpal::Sample::to_sample::<f32>(sample)));
                handle_f32(&converted);
            },
            err_fn,
            None,
        )
        .map_err(|err| err.to_string())
}

/// Prepare a second stream without writing over the current microphone.
fn open_replacement(
    sink: &Sink,
    device: &cpal::Device,
    kind: InputKind,
) -> Result<(Input, cpal::StreamConfig), String> {
    let supported = device
        .default_input_config()
        .map_err(|err| err.to_string())?;
    let config = supported.config();
    let input = open_input(
        sink,
        device,
        kind,
        &config,
        supported.sample_format(),
        false,
    )?;
    Ok((input, config))
}

/// Reports a lid change. When the lid closes during a recording from the
/// built-in microphone, another microphone takes over.
pub fn lid_changed(closed: bool) {
    log::info!(target: "audio", "lid_changed closed={closed}");
    if !closed {
        return;
    }
    // This runs on IOKit's notification queue, and opening a microphone can
    // take seconds.
    let spawned = std::thread::Builder::new()
        .name("audio-input-switch".into())
        .spawn(take_over_from_built_in_microphone);
    if let Err(err) = spawned {
        log::warn!(target: "audio", "failed to spawn input switch thread: {err}");
    }
}

/// Moves the running recording from the built-in microphone to another. What
/// was said so far stays in the file, and the next microphone's samples are
/// converted to its format.
fn take_over_from_built_in_microphone() {
    let sink = RECORDER.lock().ok().and_then(|mut recorder| {
        let recording = recorder
            .active
            .as_mut()
            .filter(|recording| recording.input.kind == InputKind::BuiltIn)?;
        recording.switching_input = true;
        Some(recording.sink.clone())
    });
    let Some(sink) = sink else {
        return;
    };
    let id = sink.id;

    let host = cpal::default_host();
    let input = microphones::replacement(&host)
        .ok_or_else(|| "no other microphone".to_string())
        .and_then(|(device, kind)| {
            let (input, config) = open_replacement(&sink, &device, kind)?;
            Ok((input, read_device_name(&device).unwrap_or_default(), config))
        });

    let Ok(mut recorder) = RECORDER.lock() else {
        return;
    };
    let Some(recording) = recorder
        .active
        .as_mut()
        .filter(|recording| recording.sink.id == id)
    else {
        // The recording ended meanwhile.
        drop(recorder);
        if let Ok((input, _, _)) = input {
            close_stream(input.stream);
        }
        return;
    };
    recording.switching_input = false;

    let (input, device_name, config) = match input {
        Ok(input) => input,
        Err(err) => {
            log::warn!(target: "audio", "input_switch_failed id={id} reason=lid_closed error={err}");
            return;
        }
    };
    {
        let _writer = recording.sink.writer.lock();
        recording.input.current.store(false, Ordering::Relaxed);
        input.current.store(true, Ordering::Relaxed);
    }
    let kind = input.kind;
    let previous = std::mem::replace(&mut recording.input, input);
    drop(recorder);
    close_stream(previous.stream);

    log::info!(
        target: "audio",
        "input_switched id={id} reason=lid_closed device={device_name:?} kind={kind:?} sample_rate={} channels={}",
        config.sample_rate,
        config.channels
    );
}

pub fn stop_recording_with_device() -> Result<PathBuf, StopRecordingError> {
    let recording = {
        let mut recorder = RECORDER.lock().map_err(|err| err.to_string())?;
        match recorder.active.take() {
            Some(recording) => recording,
            None => {
                return Err(recorder.interruption.take().unwrap_or_else(|| {
                    StopRecordingError::Other("No recording in progress.".into())
                }));
            }
        }
    };

    recording.input.current.store(false, Ordering::Relaxed);
    // Take the writer first so callbacks still in flight stop writing.
    let writer = recording
        .sink
        .writer
        .lock()
        .map_err(|err| err.to_string())?
        .take();
    close_stream(recording.input.stream);

    if let Some(writer) = writer {
        if let Err(err) = writer.finalize() {
            if let Err(remove_err) = std::fs::remove_file(&recording.save_path)
                && remove_err.kind() != std::io::ErrorKind::NotFound
            {
                log::warn!(
                    target: "audio",
                    "failed to delete discarded recording: {remove_err}"
                );
                record_failed_discard(&recording.save_path);
            }
            return Err(err.to_string().into());
        }
    }

    Ok(recording.save_path)
}

/// Ends recording `id` after its input failed: releases the device, drops the
/// partial WAV and tells the interface. A no-op if that recording already ended.
fn fail_recording(id: u64, clock: &Arc<InputClock>, message: String, stall: Option<InputStall>) {
    let recording = {
        let Ok(mut recorder) = RECORDER.lock() else {
            return;
        };
        // A replacement stream shares the recording id. Ignore an error
        // already queued by its predecessor, or a stall that has cleared.
        let Some(active) = recorder.active.as_ref() else {
            return;
        };
        if active.sink.id != id
            || !Arc::ptr_eq(clock, &active.input.clock)
            || (stall.is_some() && (active.switching_input || clock.stall().is_none()))
        {
            return;
        }
        recorder.interruption = Some(StopRecordingError::Input {
            message: message.clone(),
            stall,
        });
        recorder.active.take().unwrap()
    };

    log::error!(target: "audio", "recording stream error id={id}: {message} stall={stall:?}");
    // A stalled callback may still hold the writer. Report the failure
    // before waiting on it so the overlay can reset and restore media.
    recording.input.current.store(false, Ordering::Relaxed);
    recording.sink.events.emit(AppEvent::RecordingError {
        message,
        recording_id: Some(id),
        stall,
    });
    close_stream(recording.input.stream);
    discard_recording_file(&recording.sink.writer, &recording.save_path);
}

/// Pauses and drops a capture stream on a detached thread. CoreAudio teardown
/// can block on a device that has just disappeared, and that must not wedge
/// the recorder or the command that stopped it.
fn close_stream(stream: SafeStream) {
    let spawned = std::thread::Builder::new()
        .name("audio-stream-close".into())
        .spawn(move || {
            let _ = stream.0.pause();
            drop(stream);
        });
    if let Err(err) = spawned {
        log::warn!(target: "audio", "failed to spawn stream close thread: {err}");
    }
}

fn discard_recording_file(writer: &WavWriterHandle, save_path: &Path) {
    if let Ok(mut writer) = writer.lock() {
        writer.take();
    }
    if let Err(err) = std::fs::remove_file(save_path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!(target: "audio", "failed to delete discarded recording: {err}");
        record_failed_discard(save_path);
    }
}

impl InputClock {
    /// Time since the last callback, or since opening if none has arrived.
    fn stall(&self) -> Option<(u64, u64)> {
        let last = self.last_input_ms.load(Ordering::Relaxed);
        let (since, timeout) = if last == NO_INPUT_YET {
            (self.opened_ms, FIRST_INPUT_TIMEOUT)
        } else {
            (last, INPUT_STALL_TIMEOUT)
        };
        let gap = elapsed_ms().saturating_sub(since);
        (gap > timeout.as_millis() as u64).then_some((last, gap))
    }
}

/// Give a running stream one restart per recording. Keep the old stream
/// alive while opening the same device so a transient stall can clear on
/// its own. Opening a device can block, so the watchdog keeps its deadline.
fn restart_input(recording: &Recording, last: u64) {
    let sink = recording.sink.clone();
    let id = sink.id;
    let device = recording.input.device.clone();
    let kind = recording.input.kind;
    let clock = recording.input.clock.clone();
    let current = recording.input.current.clone();
    let spawned = std::thread::Builder::new()
        .name("audio-input-restart".into())
        .spawn(move || {
            let still_stalled = || {
                current.load(Ordering::Relaxed)
                    && clock.last_input_ms.load(Ordering::Relaxed) == last
                    && elapsed_ms().saturating_sub(last) <= FIRST_INPUT_TIMEOUT.as_millis() as u64
            };
            if !still_stalled() {
                return;
            }
            let (input, _) = match open_replacement(&sink, &device, kind) {
                Ok(input) => input,
                Err(error) => {
                    log::warn!(target: "audio", "input_restart_failed id={id} error={error}");
                    return;
                }
            };

            // play() can succeed on a disconnected device. Keep the old
            // stream until one of the two actually delivers samples.
            while input.clock.last_input_ms.load(Ordering::Relaxed) == NO_INPUT_YET
                && still_stalled()
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            let Ok(mut recorder) = RECORDER.lock() else {
                return;
            };
            // Never wait on a stalled writer with the recorder locked. Stop,
            // a lid change or a resumed callback may have beaten the restart.
            if let Some(active) = recorder.active.as_mut()
                && Arc::ptr_eq(&active.input.clock, &clock)
                && !active.switching_input
                && let Ok(_writer) = sink.writer.try_lock()
                && still_stalled()
            {
                active.input.current.store(false, Ordering::Relaxed);
                input.current.store(true, Ordering::Relaxed);
                let previous = std::mem::replace(&mut active.input, input);
                drop(recorder);
                close_stream(previous.stream);
                log::info!(target: "audio", "input_restarted id={id}");
            } else {
                drop(recorder);
                close_stream(input.stream);
            }
        });
    if let Err(error) = spawned {
        log::warn!(target: "audio", "input_restart_failed id={id} error={error}");
    }
}

/// The system-default mic can disappear without a stream error. Limit
/// recovery to one attempt and never wait indefinitely for an unresponsive device.
fn watch_input(id: u64) {
    // The last callback timestamp identifies the gap we tried to recover.
    let mut retried_after = None;
    loop {
        std::thread::sleep(INPUT_WATCHDOG_INTERVAL);
        let Ok(recorder) = RECORDER.lock() else {
            return;
        };
        let Some(active) = recorder.active.as_ref().filter(|r| r.sink.id == id) else {
            return;
        };
        if active.switching_input {
            continue;
        }
        let clock = active.input.clock.clone();
        let Some((last, gap)) = clock.stall() else {
            continue;
        };
        if retried_after.is_none()
            && last != NO_INPUT_YET
            && gap <= FIRST_INPUT_TIMEOUT.as_millis() as u64
        {
            log::warn!(target: "audio", "input_stalled id={id} gap_ms={gap} restarting");
            retried_after = Some(last);
            restart_input(active, last);
            continue;
        }
        if retried_after == Some(last) && gap <= FIRST_INPUT_TIMEOUT.as_millis() as u64 {
            continue;
        }
        drop(recorder);

        let now = elapsed_ms();
        let age = |ms| (ms != NO_INPUT_YET).then(|| now.saturating_sub(ms));
        fail_recording(
            id,
            &clock,
            format!("Input device delivered no audio for {gap} ms"),
            Some(InputStall {
                callback_age_ms: age(last),
                processed_age_ms: age(clock.last_processed_ms.load(Ordering::Relaxed)),
                pressure: crate::memory::pressure(),
            }),
        );
    }
}

fn recordings_dir() -> PathBuf {
    crate::paths::data_dir().join("recordings")
}

fn get_save_path(id: u64) -> Result<PathBuf, String> {
    let save_dir = recordings_dir();

    create_dir_all(&save_dir).map_err(|err| err.to_string())?;

    let timestamp = Local::now().format("%Y%m%d%H%M%S").to_string();
    let save_path = save_dir.join(format!("{timestamp}.wav"));
    if !save_path.exists() {
        return Ok(save_path);
    }

    let mut suffix = id;
    loop {
        let candidate = save_dir.join(format!("{timestamp}-{suffix}.wav"));
        if !candidate.exists() {
            return Ok(candidate);
        }
        suffix = suffix.wrapping_add(1);
    }
}

/// The `.wav` files in the recordings directory, with when each was last
/// written.
fn recordings() -> std::io::Result<Vec<(SystemTime, PathBuf)>> {
    Ok(std::fs::read_dir(recordings_dir())?
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("wav") {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect())
}

/// Prunes the recordings directory down to the `keep` newest `.wav` files by
/// modification time, skipping any recording currently being captured or
/// transcribed. Called after each saved transcription so dictation audio is
/// not retained forever. IO failures are logged and otherwise ignored —
/// cleanup must never fail a transcription.
pub fn cleanup_old_recordings(keep: usize) {
    let mut recordings = match recordings() {
        Ok(recordings) => recordings,
        Err(err) => {
            log::warn!(target: "audio", "recordings cleanup failed to read dir: {err}");
            return;
        }
    };

    let mut in_flight: Vec<PathBuf> = RECORDER
        .lock()
        .ok()
        .and_then(|recorder| Some(recorder.active.as_ref()?.save_path.clone()))
        .into_iter()
        .collect();
    if let Ok(transcribing) = TRANSCRIBING.lock() {
        in_flight.extend(transcribing.iter().cloned());
    }
    recordings.retain(|(_, path)| !in_flight.iter().any(|source| made_from(path, source)));

    if recordings.len() <= keep {
        return;
    }

    // Newest first; everything past `keep` gets deleted.
    recordings.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in recordings.drain(keep..) {
        if let Err(err) = std::fs::remove_file(&path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!(target: "audio", "failed to delete old recording: {err}");
        }
    }
}

/// The name `path` has in the recordings directory, if it is one of the
/// recordings.
pub fn recording_name(path: &Path) -> Option<String> {
    if path.parent()? != recordings_dir() {
        return None;
    }
    path.file_name()?.to_str().map(str::to_owned)
}

/// The newest recording last written between `from` and `to`.
pub fn recording_finished_between(from: SystemTime, to: SystemTime) -> Option<String> {
    recordings()
        .ok()?
        .into_iter()
        .filter(|(modified, _)| (from..=to).contains(modified))
        .max_by_key(|(modified, _)| *modified)
        .and_then(|(_, path)| recording_name(&path))
}

/// Deletes a temporary recording at `path` (and any derived Parakeet scratch
/// WAV beside it) when it lives inside the recordings directory. Missing files
/// are ignored so cleanup is idempotent.
pub fn discard_recording(path: &Path) -> Result<(), String> {
    let Some(name) = recording_name(path) else {
        return Ok(());
    };
    if Path::new(&name).extension().and_then(|ext| ext.to_str()) != Some("wav") {
        return Ok(());
    }

    let full_path = recordings_dir().join(&name);
    let parakeet_temp = full_path.with_extension("parakeet16k.wav");
    let scratch_err = match std::fs::remove_file(&parakeet_temp) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Some(err),
        _ => None,
    };
    let source_err = match std::fs::remove_file(&full_path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Some(err),
        _ => None,
    };

    match (source_err, scratch_err) {
        (None, None) => Ok(()),
        (Some(err), None) => Err(format!("Failed to delete recording: {err}")),
        (None, Some(err)) => Err(format!(
            "Failed to delete temporary parakeet recording: {err}"
        )),
        (Some(source), Some(scratch)) => Err(format!(
            "Failed to delete recording ({source}) and temporary parakeet recording ({scratch})"
        )),
    }
}

/// Deletes the recording called `name`, if it is still kept.
pub fn delete_recording(name: &str) -> Result<(), String> {
    // A bare file name only, so nothing outside the directory is reached.
    if Path::new(name).file_name() != Some(name.as_ref()) {
        return Err("Not a recording".to_string());
    }

    match std::fs::remove_file(recordings_dir().join(name)) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("Failed to delete recording: {err}"))
        }
        _ => Ok(()),
    }
}

/// Recordings being transcribed. Clearing the history leaves them, and the
/// files made from them, to the transcription.
static TRANSCRIBING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Marks `path` as being transcribed until the guard is dropped.
pub struct Transcribing(PathBuf);

pub fn transcribing(path: &Path) -> Transcribing {
    if let Ok(mut transcribing) = TRANSCRIBING.lock() {
        transcribing.push(path.to_path_buf());
    }
    Transcribing(path.to_path_buf())
}

impl Drop for Transcribing {
    fn drop(&mut self) {
        if let Ok(mut transcribing) = TRANSCRIBING.lock()
            && let Some(index) = transcribing.iter().position(|path| *path == self.0)
        {
            transcribing.remove(index);
        }
    }
}

/// Whether `path` is `source` or a file made from it, such as the copy
/// Parakeet reads (`<stem>.parakeet16k.wav`).
fn made_from(path: &Path, source: &Path) -> bool {
    let (Some(name), Some(stem)) = (path.file_name(), source.file_stem()) else {
        return false;
    };
    path.parent() == source.parent()
        && name
            .to_string_lossy()
            .starts_with(&format!("{}.", stem.to_string_lossy()))
}

/// Deletes every recording kept on disk, except the one being made and those
/// being transcribed. Fails if any recording could not be listed or deleted.
pub fn delete_recordings() -> Result<(), String> {
    let entries = match std::fs::read_dir(recordings_dir()) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("Failed to list recordings: {err}")),
    };
    let mut keep: Vec<PathBuf> = RECORDER
        .lock()
        .ok()
        .and_then(|recorder| Some(recorder.active.as_ref()?.save_path.clone()))
        .into_iter()
        .collect();
    // Held while deleting, so a transcription cannot start on a file that
    // is about to go.
    let transcribing = TRANSCRIBING.lock().map_err(|err| err.to_string())?;
    keep.extend(transcribing.iter().cloned());

    let mut failed = 0;
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(err) => return Err(format!("Failed to list recordings: {err}")),
        };
        if path.extension().and_then(|ext| ext.to_str()) != Some("wav")
            || keep.iter().any(|source| made_from(&path, source))
        {
            continue;
        }
        if let Err(err) = std::fs::remove_file(&path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!(target: "audio", "failed to delete recording: {err}");
            failed += 1;
        }
    }

    if failed > 0 {
        return Err(format!("Failed to delete {failed} recordings"));
    }
    Ok(())
}

// Timestamp tracking for throttling - using a static Instant for reference
static START_TIME: LazyLock<Instant> = LazyLock::new(Instant::now);

fn elapsed_ms() -> u64 {
    START_TIME.elapsed().as_millis() as u64
}

fn write_input_data_with_levels(
    input: &[f32],
    writer: &mut Wav,
    events: &EventSender,
    last_emit_ms: &mut u64,
) {
    if input.is_empty() {
        return;
    }

    // Calculate RMS (root mean square) for audio level
    let mut sum: f64 = 0.0;
    let mut peak: f64 = 0.0;

    for &sample in input.iter() {
        writer.write_sample(sample).ok();

        let value_f64 = sample as f64;
        sum += value_f64 * value_f64;
        peak = peak.max(value_f64.abs());
    }

    // Calculate RMS and normalize to 0-100 range
    let rms = (sum / input.len() as f64).sqrt();
    // Use a combination of RMS and peak for more responsive visualization
    let level = ((rms * 0.7 + peak * 0.3) * 150.0).min(100.0);

    // Throttle to ~30fps (every ~33ms)
    let now = elapsed_ms();
    if now - *last_emit_ms >= 33 {
        *last_emit_ms = now;
        events.emit(AppEvent::AudioLevel(level as f32));
    }
}

/// Brings a microphone's samples to the recording's format when a microphone
/// with another format takes over mid-recording: mixes the channels down,
/// resamples linearly and repeats the result in every channel of the file.
/// Transcription mixes down and resamples to 16 kHz anyway.
struct Converter {
    from_channels: usize,
    to_channels: usize,
    /// Input frames per output frame.
    step: f64,
    /// Where the next output frame falls, in input frames from the start of
    /// the next buffer. Below zero it falls between the previous buffer's
    /// last frame and the next buffer's first.
    position: f64,
    /// The previous buffer's last frame, mixed down.
    previous: f32,
    output: Vec<f32>,
}

impl Converter {
    fn new(from_channels: u16, from_rate: u32, to_channels: u16, to_rate: u32) -> Self {
        Self {
            from_channels: usize::from(from_channels.max(1)),
            to_channels: usize::from(to_channels.max(1)),
            step: f64::from(from_rate.max(1)) / f64::from(to_rate.max(1)),
            position: 0.0,
            previous: 0.0,
            output: Vec::new(),
        }
    }

    fn convert<'a>(&'a mut self, input: &'a [f32]) -> &'a [f32] {
        if self.from_channels == self.to_channels && self.step == 1.0 {
            return input;
        }

        let channels = self.from_channels;
        let frames = input.len() / channels;
        let mono = |frame: usize| {
            input[frame * channels..(frame + 1) * channels]
                .iter()
                .sum::<f32>()
                / channels as f32
        };

        self.output.clear();
        if frames == 0 {
            return &self.output;
        }

        let last = (frames - 1) as f64;
        while self.position <= last {
            let index = self.position.floor();
            let fraction = (self.position - index) as f32;
            let before = if index < 0.0 {
                self.previous
            } else {
                mono(index as usize)
            };
            let sample = if fraction == 0.0 {
                before
            } else {
                let after = mono((index + 1.0) as usize);
                before + (after - before) * fraction
            };

            self.output
                .extend(std::iter::repeat_n(sample, self.to_channels));
            self.position += self.step;
        }

        self.position -= frames as f64;
        self.previous = mono(frames - 1);
        &self.output
    }
}

#[cfg(test)]
mod tests {
    use super::Converter;

    fn convert_in_chunks(converter: &mut Converter, input: &[f32], chunk: usize) -> Vec<f32> {
        input
            .chunks(chunk)
            .flat_map(|chunk| converter.convert(chunk).to_vec())
            .collect()
    }

    #[test]
    fn the_same_format_passes_through() {
        let mut converter = Converter::new(2, 48_000, 2, 48_000);
        let input = [0.1, 0.2, 0.3, 0.4];

        assert_eq!(converter.convert(&input), &input);
    }

    #[test]
    fn channels_are_mixed_down_and_repeated() {
        let mut stereo_to_mono = Converter::new(2, 48_000, 1, 48_000);
        assert_eq!(stereo_to_mono.convert(&[1.0, 3.0, 2.0, 4.0]), &[2.0, 3.0]);

        let mut mono_to_stereo = Converter::new(1, 48_000, 2, 48_000);
        assert_eq!(mono_to_stereo.convert(&[1.0, 2.0]), &[1.0, 1.0, 2.0, 2.0]);
    }

    #[test]
    fn a_faster_input_is_thinned_out() {
        let mut converter = Converter::new(1, 48_000, 1, 24_000);
        let ramp: Vec<f32> = (0..8).map(|n| n as f32).collect();

        assert_eq!(converter.convert(&ramp), &[0.0, 2.0, 4.0, 6.0]);
    }

    #[test]
    fn a_slower_input_is_interpolated_across_buffers() {
        let ramp: Vec<f32> = (0..60).map(|n| n as f32).collect();
        let output = convert_in_chunks(&mut Converter::new(1, 12_000, 1, 48_000), &ramp, 7);

        // Every output frame is a quarter of an input frame further along.
        assert_eq!(output.len(), 237);
        for (index, sample) in output.iter().enumerate() {
            assert_eq!(*sample, index as f32 / 4.0);
        }
    }

    #[test]
    fn buffer_boundaries_do_not_change_the_result() {
        let signal: Vec<f32> = (0..480).map(|n| (n as f32 * 0.37).sin()).collect();
        let whole = Converter::new(2, 48_000, 1, 32_000)
            .convert(&signal)
            .to_vec();
        assert_eq!(whole.len(), 160);

        for chunk in [2, 10, 64, 130] {
            let chunked =
                convert_in_chunks(&mut Converter::new(2, 48_000, 1, 32_000), &signal, chunk);
            assert_eq!(chunked.len(), whole.len(), "chunks of {chunk}");
            for (a, b) in chunked.iter().zip(&whole) {
                assert!((a - b).abs() < 1e-5, "chunks of {chunk}");
            }
        }
    }
}
