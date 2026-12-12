pub mod garmin;
pub mod intervals_icu;

use std::time::Duration;

use anyhow::{Result, anyhow};
use reqwest::Response;
use serde::de::DeserializeOwned;

/// What one fetch from a service did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FetchSummary {
    /// Activities stored.
    pub added: usize,
    /// Activities which are new, and which couldn't be had: a request failed,
    /// or what came back couldn't be read. They're tried again by the next
    /// fetch.
    pub failed: usize,
}

/// How long to wait for a connection to a service.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a service may go without sending anything.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// How long one request may take in all, its response body included.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// Overrides [`READ_TIMEOUT`] and [`REQUEST_TIMEOUT`] with a number of
/// seconds, for tests.
const TIMEOUT_ENV: &str = "HOTPOT_HTTP_TIMEOUT";

/// The HTTP client for every request to an external service. A service which
/// accepts a connection and then says nothing would otherwise hold up a fetch,
/// or a webhook request, forever: reqwest has no timeouts by default.
pub(crate) fn http_client() -> reqwest::Client {
    let (read, total) = std::env::var(TIMEOUT_ENV)
        .ok()
        .and_then(|it| it.parse::<f64>().ok())
        .filter(|secs| (0.001..=86_400.0).contains(secs))
        .map(Duration::from_secs_f64)
        .map_or((READ_TIMEOUT, REQUEST_TIMEOUT), |t| (t, t));

    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT.min(total))
        .read_timeout(read)
        .timeout(total)
        .build()
        // The same panic as `reqwest::Client::new`.
        .expect("failed to build HTTP client")
}

/// The base URL of an external service: `default`, unless the environment
/// variable `key` names another. The variables exist so that the tests can
/// point a client at a local mock server. They are not meant for normal use.
pub(crate) fn base_url(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|it| !it.is_empty())
        .map(|it| it.trim_end_matches('/').to_string())
        .unwrap_or_else(|| default.to_string())
}

/// The most that's read of a JSON response. The largest real ones, a page of
/// Garmin's activity list or a Strava activity with every lap and segment,
/// are a few hundred kilobytes.
pub(crate) const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;

/// The most that's read of the body of a failed request, for the error
/// message.
const MAX_ERROR_BYTES: usize = 2048;

/// Read a response body of at most `max` bytes. A longer one is an error, so
/// that a service can't have hotpot hold a body of any size in memory.
pub(crate) async fn read_body(mut res: Response, max: usize) -> Result<Vec<u8>> {
    let too_large = || anyhow!("response body is larger than {max} bytes");

    if res.content_length().is_some_and(|len| len > max as u64) {
        return Err(too_large());
    }

    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        if body.len() + chunk.len() > max {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Pass a successful HTTP response through, or turn a non-2xx status into an
/// error that includes the start of the response body.
pub(crate) async fn check_status(mut res: Response) -> Result<Response> {
    if !res.status().is_success() {
        let status = res.status();

        let mut body = Vec::new();
        while body.len() < MAX_ERROR_BYTES
            && let Ok(Some(chunk)) = res.chunk().await
        {
            body.extend_from_slice(&chunk);
        }
        body.truncate(MAX_ERROR_BYTES);
        let body = String::from_utf8_lossy(&body);

        return Err(anyhow!("HTTP request failed with status {status}: {body}"));
    }
    Ok(res)
}

/// Deserialize a JSON response body, erroring (with the start of the body) on
/// a non-2xx status.
pub(crate) async fn unwrap_response<T: DeserializeOwned>(res: Response) -> Result<T> {
    let res = check_status(res).await?;
    let url = res.url().clone();
    let body = read_body(res, MAX_JSON_BYTES).await?;

    serde_json::from_slice(&body)
        .map_err(|e| anyhow!("error decoding response body for url ({url}): {e}"))
}
