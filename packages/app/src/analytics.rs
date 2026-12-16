//! Anonymous usage analytics and error tracking, sent to PostHog unless Do Not
//! Track is set.
//!
//! The VoxFusion dashboard counts installations using the local analytics_id.
//! Filter by the event property product=voxfusion and break down app_version
//! on events. This project also receives Request Eagle's app_opened events.
//!
//! Active use requires transcription_created with mode=dictation and
//! inserted=true. Keep capture in the voice controller. Through v0.14.3 the
//! Home page reported this event, missing background use and counting practice.
//! Only launch and onboarding history can span that change reliably.

use gpui_kit::App;
use posthog::{
    CaptureExceptionOptions, ClientOptions, ClientOptionsBuilder, ErrorTrackingOptionsBuilder,
    Event,
};
use serde_json::Value;
use std::fmt;
use std::path::Path;
use std::sync::OnceLock;

use crate::paths;
use crate::settings::SettingsStore;

const POSTHOG_KEY: &str = "phc_n9Bb8O4Xw0diLGriQ4FKjrfHvUnFWDYcwo0fdBbd36m";
const POSTHOG_HOST: &str = "https://eu.i.posthog.com";

/// Holds the random identifier that tells one installation's events from
/// another's. It is created only when analytics starts, so opting out via
/// `DO_NOT_TRACK` leaves no identifier behind.
const DISTINCT_ID_FILE: &str = "analytics_id";

const REQUEST_TIMEOUT_SECS: u64 = 10;
const FLUSH_AT: usize = 20;
const FLUSH_INTERVAL_MS: u64 = 2_000;
const SHUTDOWN_TIMEOUT_MS: u64 = 2_000;
const MAX_ERROR_MESSAGE_LEN: usize = 500;

/// Set by `release.yml` for the builds it publishes. Only those report usage
/// and errors: development, CI and QA builds would each count as another user.
const RELEASE_BUILD: bool = option_env!("VOXFUSION_RELEASE_BUILD").is_some();

/// Optional PostHog release ID embedded at build time (used alongside macOS
/// dSYM symbol uploads so error tracking links exceptions to their release).
const RELEASE_ID: Option<&str> = option_env!("POSTHOG_RELEASE_ID");

/// Populated once analytics initializes; serves both as the installation's
/// anonymous distinct ID and as the enabled flag for non-UI threads.
static DISTINCT_ID: OnceLock<String> = OnceLock::new();

/// Returns whether the Console Do Not Track (`DO_NOT_TRACK`) environment
/// variable asks the app not to send telemetry or non-essential background
/// network requests.
pub fn do_not_track() -> bool {
    let Some(value) = std::env::var_os("DO_NOT_TRACK") else {
        return false;
    };
    let Some(text) = value.to_str() else {
        return !value.is_empty();
    };

    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }

    !matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Starts analytics and error tracking (including panic capture) unless Do Not
/// Track, a prior saved opt-out, or a non-release / isolated profile disables
/// it.
pub fn init(cx: &mut App) {
    if do_not_track() {
        log::info!(target: "analytics", "disabled_by_do_not_track");
        return;
    }

    if SettingsStore::legacy_analytics_opted_out(cx) {
        log::info!(target: "analytics", "disabled_by_legacy_setting");
        return;
    }

    // A profile of its own (`VOXFUSION_APP_ID`) is a test run, such as CI's
    // and the release check's launches of a published build. Its fresh
    // identifier would show up as a new user.
    if !RELEASE_BUILD || std::env::var_os("VOXFUSION_APP_ID").is_some() {
        return;
    }

    let options = match build_client_options(POSTHOG_HOST) {
        Ok(options) => options,
        Err(error) => {
            log::debug!(target: "analytics", "options_invalid error={error}");
            return;
        }
    };

    if let Err(error) = posthog::init_global(options) {
        log::debug!(target: "analytics", "init_failed error={error}");
        return;
    }

    let distinct_id_file = paths::data_dir().join(DISTINCT_ID_FILE);
    let _ = DISTINCT_ID.set(load_distinct_id(&distinct_id_file));
}

/// Records `event` with `properties`.
pub fn capture(_cx: &App, event: &str, properties: &[(&str, Value)]) {
    let Some(distinct_id) = DISTINCT_ID.get() else {
        return;
    };

    posthog::capture(build_event(event, distinct_id, properties));
}

/// Records a handled application error as a PostHog `$exception` event.
///
/// Safe to call from any thread; no-op when analytics/error tracking is
/// disabled. Redacts local user home paths and bounds length before sending.
#[inline(never)]
pub fn capture_error(kind: &'static str, message: &str, properties: &[(&str, Value)]) {
    let Some(distinct_id) = DISTINCT_ID.get() else {
        return;
    };

    let error = TrackedError::new(kind, message);
    let options = build_exception_options(kind, distinct_id, properties);
    if let Err(err) = posthog::capture_exception_with(&error, options) {
        log::debug!(target: "analytics", "capture_error_failed kind={kind} error={err}");
    }
}

/// Best-effort flush of queued analytics and error events before stopping the
/// background worker.
///
/// The drain is bounded by `SHUTDOWN_TIMEOUT_MS`, though an HTTP request
/// already in flight can still run up to `REQUEST_TIMEOUT_SECS`. During normal
/// app quit, GPUI only gives quit handlers a short window (~200 ms), so events
/// already flushed on the periodic timer or within that window are delivered.
pub fn shutdown() {
    if DISTINCT_ID.get().is_some() {
        posthog::shutdown();
    }
}

fn build_client_options(host: &str) -> Result<ClientOptions, posthog::ClientOptionsBuilderError> {
    let error_tracking = ErrorTrackingOptionsBuilder::default()
        .capture_panics(true)
        .in_app_exclude_paths(vec![
            "analytics::capture_error".to_string(),
            "src/analytics.rs".to_string(),
        ])
        .build()
        .expect("default error tracking options are valid");

    ClientOptionsBuilder::default()
        .api_key(POSTHOG_KEY.to_string())
        .host(host)
        .is_server(false)
        .request_timeout_seconds(REQUEST_TIMEOUT_SECS)
        .flush_at(FLUSH_AT)
        .flush_interval_ms(FLUSH_INTERVAL_MS)
        .shutdown_timeout_ms(SHUTDOWN_TIMEOUT_MS)
        .error_tracking(error_tracking)
        .before_send(stamp_common_properties)
        .on_error(|error| {
            log::debug!(target: "analytics", "posthog_error error={error:?}");
        })
        .build()
}

/// Stamps VoxFusion identity, privacy sanitization, and personless processing
/// on every outgoing event, including automatic panic `$exception` events
/// captured by the SDK's panic hook.
fn stamp_common_properties(mut event: Event) -> Option<Event> {
    // This project also receives events from other desktop apps. Keep product,
    // platform, and app_version on every event, independent of person profiles.
    let _ = event.insert_prop("product", "voxfusion");
    let _ = event.insert_prop("platform", std::env::consts::OS);
    let _ = event.insert_prop("app_version", env!("CARGO_PKG_VERSION"));
    if let Some(release_id) = RELEASE_ID.map(str::trim).filter(|id| !id.is_empty()) {
        let _ = event.insert_prop("$release_id", release_id);
    }
    if event.event_name() == "$exception" {
        sanitize_exception_event(&mut event);
    }
    // The user is never identified, so PostHog should not keep a person
    // profile for them.
    let _ = event.insert_option("process_person_profile", false);
    Some(event)
}

/// Scrubs user-identifying paths and raw panic payloads from `$exception`
/// events while preserving debug IDs, addresses, locations, and stack traces
/// needed for server-side symbolication.
fn sanitize_exception_event(event: &mut Event) {
    if let Some(Value::Array(mut images)) = event.properties().get("$debug_images").cloned() {
        for image in &mut images {
            if let Some(code_file) = image.get_mut("code_file")
                && let Some(path) = code_file.as_str()
            {
                *code_file = Value::String(path_basename(path).to_string());
            }
        }
        let _ = event.insert_prop("$debug_images", Value::Array(images));
    }

    let panic_file = event
        .properties()
        .get("$exception_panic_file")
        .and_then(Value::as_str)
        .map(sanitize_error_message);
    if let Some(ref sanitized_file) = panic_file {
        let _ = event.insert_prop("$exception_panic_file", sanitized_file.as_str());
    }

    let panic_line = event
        .properties()
        .get("$exception_panic_line")
        .and_then(Value::as_u64);
    let safe_panic_value = match (panic_file.as_deref(), panic_line) {
        (Some(file), Some(line)) if !file.is_empty() => format!("panic at {file}:{line}"),
        (Some(file), None) if !file.is_empty() => format!("panic at {file}"),
        _ => "rust panic".to_string(),
    };

    if let Some(Value::Array(mut items)) = event.properties().get("$exception_list").cloned() {
        let mut changed = false;
        for item in &mut items {
            let is_panic = item
                .get("mechanism")
                .and_then(|m| m.get("type"))
                .and_then(Value::as_str)
                == Some("panic")
                || item.get("type").and_then(Value::as_str) == Some("Panic");
            if is_panic {
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("value".into(), Value::String(safe_panic_value.clone()));
                    changed = true;
                }
            }
        }
        if changed {
            let _ = event.insert_prop("$exception_list", Value::Array(items));
        }
    }
}

fn path_basename(path: &str) -> &str {
    path.rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or(path)
}

fn build_event(name: &str, distinct_id: &str, properties: &[(&str, Value)]) -> Event {
    let mut event = Event::new(name, distinct_id);
    let _ = event.insert_option("process_person_profile", false);
    for (key, value) in properties {
        let _ = event.insert_prop(*key, value);
    }
    event
}

fn build_exception_options(
    kind: &'static str,
    distinct_id: &str,
    properties: &[(&str, Value)],
) -> CaptureExceptionOptions {
    let mut options = CaptureExceptionOptions::new()
        .distinct_id(distinct_id)
        .fingerprint(format!("voxfusion:{kind}"));
    if let Ok(updated) = options.clone().option("process_person_profile", false) {
        options = updated;
    }
    if let Ok(updated) = options.clone().property("$issue_name", kind) {
        options = updated;
    }
    if let Ok(updated) = options.clone().property("error_kind", kind) {
        options = updated;
    }
    for (key, value) in properties {
        if let Ok(updated) = options.clone().property(*key, value) {
            options = updated;
        }
    }
    options
}

#[derive(Debug)]
struct TrackedError(String);

impl TrackedError {
    fn new(kind: &'static str, message: &str) -> Self {
        let sanitized = sanitize_error_message(message);
        if sanitized.is_empty() {
            Self(kind.to_string())
        } else {
            Self(sanitized)
        }
    }
}

impl fmt::Display for TrackedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TrackedError {}

/// Removes local home directory usernames from error messages and caps length
/// so personal directory names or huge buffers are never sent to PostHog.
fn sanitize_error_message(message: &str) -> String {
    let mut cleaned = message.trim().to_string();

    for var in ["HOME", "USERPROFILE"] {
        if let Ok(home) = std::env::var(var) {
            let home = home.trim_end_matches(['/', '\\']);
            if !home.is_empty() {
                cleaned = cleaned.replace(home, "~");
            }
        }
    }

    cleaned = redact_user_segment(&cleaned, "/Users/", '/');
    cleaned = redact_user_segment(&cleaned, "/home/", '/');
    cleaned = redact_user_segment(&cleaned, "\\Users\\", '\\');
    cleaned = redact_user_segment(&cleaned, ":/Users/", '/');

    if cleaned.len() > MAX_ERROR_MESSAGE_LEN {
        let mut end = MAX_ERROR_MESSAGE_LEN;
        while end > 0 && !cleaned.is_char_boundary(end) {
            end -= 1;
        }
        cleaned.truncate(end);
        cleaned.push_str("...");
    }

    cleaned
}

fn redact_user_segment(input: &str, marker: &str, sep: char) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(pos) = rest.find(marker) {
        let after_marker = pos + marker.len();
        out.push_str(&rest[..after_marker]);
        let tail = &rest[after_marker..];
        let seg_len = tail
            .find(|c: char| c == sep || c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']'))
            .unwrap_or(tail.len());
        if seg_len > 0 {
            out.push_str("<redacted>");
            rest = &tail[seg_len..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// Reads the installation's identifier from `path`, creating it on first use.
fn load_distinct_id(path: &Path) -> String {
    let stored = std::fs::read_to_string(path)
        .ok()
        .and_then(|contents| uuid::Uuid::parse_str(contents.trim()).ok());
    if let Some(id) = stored {
        return id.to_string();
    }

    let id = uuid::Uuid::new_v4().to_string();
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, &id));
    if let Err(error) = written {
        // The identifier then lasts for this run only.
        log::debug!(target: "analytics", "distinct_id_not_saved error={error}");
    }

    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn event_carries_common_properties_and_personless_option() {
        let event = stamp_common_properties(build_event(
            "settings_model_changed",
            "0c1f6f4e-52e5-4b0c-9d55-0f4b7d1f2a3b",
            &[("model", json!("parakeet-v3"))],
        ))
        .unwrap();

        assert_eq!(event.event_name(), "settings_model_changed");
        assert_eq!(event.distinct_id(), "0c1f6f4e-52e5-4b0c-9d55-0f4b7d1f2a3b");
        assert_eq!(event.properties().get("model"), Some(&json!("parakeet-v3")));
        assert_eq!(event.properties().get("product"), Some(&json!("voxfusion")));
        assert_eq!(
            event.properties().get("platform"),
            Some(&json!(std::env::consts::OS))
        );
        assert_eq!(
            event.properties().get("app_version"),
            Some(&json!(env!("CARGO_PKG_VERSION")))
        );
        assert_eq!(
            event.options().get("process_person_profile"),
            Some(&json!(false))
        );
    }

    #[test]
    fn page_views_keep_their_posthog_property_names() {
        let event = stamp_common_properties(build_event(
            "$pageview",
            "id",
            &[("$current_url", json!("/dictionary"))],
        ))
        .unwrap();

        assert_eq!(event.event_name(), "$pageview");
        assert_eq!(
            event.properties().get("$current_url"),
            Some(&json!("/dictionary"))
        );
    }

    #[test]
    fn the_distinct_id_is_created_once_and_kept() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("profile").join(DISTINCT_ID_FILE);

        let first = load_distinct_id(&path);
        assert!(uuid::Uuid::parse_str(&first).is_ok());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);

        assert_eq!(load_distinct_id(&path), first);
    }

    #[test]
    fn a_damaged_distinct_id_is_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(DISTINCT_ID_FILE);
        std::fs::write(&path, "not an id").unwrap();

        let id = load_distinct_id(&path);
        assert!(uuid::Uuid::parse_str(&id).is_ok());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), id);
    }

    #[test]
    fn an_unwritable_profile_still_gets_an_id_for_the_run() {
        let directory = tempfile::tempdir().unwrap();
        let blocker = directory.path().join("file");
        std::fs::write(&blocker, "").unwrap();

        let id = load_distinct_id(&blocker.join(DISTINCT_ID_FILE));
        assert!(uuid::Uuid::parse_str(&id).is_ok());
    }

    fn accept(listener: &TcpListener) -> Option<TcpStream> {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);

        while Instant::now() < deadline {
            if let Ok((stream, _)) = listener.accept() {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                return Some(stream);
            }
            thread::sleep(Duration::from_millis(5));
        }

        None
    }

    fn serve_one(listener: &TcpListener) -> (String, Value) {
        let mut stream = accept(listener).expect("no request arrived");
        let mut request = Vec::new();

        let (head, body) = loop {
            let mut buffer = [0; 4096];
            let read = stream.read(&mut buffer).unwrap();
            assert_ne!(read, 0, "the request ended early");
            request.extend_from_slice(&buffer[..read]);

            let Some(split) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = std::str::from_utf8(&request[..split]).unwrap().to_string();
            let body_bytes = &request[split + 4..];
            let length: usize = head
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())
                        .flatten()
                })
                .expect("no content-length");
            if body_bytes.len() >= length {
                break (
                    head,
                    serde_json::from_slice(&body_bytes[..length]).unwrap(),
                );
            }
        };

        let response_body = r#"{"status":1}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        stream.write_all(response.as_bytes()).unwrap();

        (head, body)
    }

    #[test]
    fn sends_queued_events_and_creates_distinct_id() {
        let directory = tempfile::tempdir().unwrap();
        let distinct_id_file = directory.path().join(DISTINCT_ID_FILE);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());

        let server = thread::spawn(move || serve_one(&listener));

        let distinct_id = load_distinct_id(&distinct_id_file);
        let client = posthog::client(build_client_options(&host).unwrap());
        client.capture(build_event(
            "default_style_changed",
            &distinct_id,
            &[("style", json!("casual"))],
        ));
        client.shutdown();

        let (head, body) = server.join().unwrap();
        assert!(head.contains("POST "), "{head}");
        let sent = &body["batch"][0];
        assert_eq!(sent["event"], "default_style_changed");
        assert_eq!(sent["properties"]["style"], "casual");
        assert_eq!(sent["properties"]["product"], "voxfusion");
        assert_eq!(sent["properties"]["app_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(sent["options"]["process_person_profile"], false);
        assert_eq!(
            sent["distinct_id"],
            std::fs::read_to_string(&distinct_id_file).unwrap()
        );
    }
}
