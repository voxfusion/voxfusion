//! Shared by the model and update downloads.

use std::time::Duration;

/// Waits before each new attempt after the connection fails.
pub const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(10),
];

/// A reqwest error with its causes. Its own message is only "error sending
/// request" or "error decoding response body", whatever went wrong. The URL is
/// left out: after a redirect it can carry a signature.
pub fn describe(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut message = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        message.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    message
}
