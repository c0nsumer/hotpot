pub mod garmin;
pub mod intervals_icu;

use std::time::Duration;

use anyhow::{Result, anyhow};
use reqwest::Response;
use serde::de::DeserializeOwned;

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

/// Pass a successful HTTP response through, or turn a non-2xx status into an
/// error that includes the response body.
pub(crate) async fn check_status(res: Response) -> Result<Response> {
    if !res.status().is_success() {
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        return Err(anyhow!("HTTP request failed with status {status}: {body}"));
    }
    Ok(res)
}

/// Deserialize a JSON response body, erroring (with the body) on a non-2xx
/// status.
pub(crate) async fn unwrap_response<T: DeserializeOwned>(res: Response) -> Result<T> {
    Ok(check_status(res).await?.json().await?)
}
