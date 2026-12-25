use anyhow::Result;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;
use ureq::tls::{PemItem, RootCerts, TlsConfig, parse_pem};

use crate::cache::{CacheWarning, ResponseCache};

#[derive(Deserialize)]
struct CrateVersionResponse {
    version: VersionInfo,
}

#[derive(Deserialize)]
struct VersionInfo {
    created_at: DateTime<Utc>,
}

/// One version's record from the crates.io sparse index: its own version
/// string, whether it's yanked, and the requirements it places on its own
/// dependencies (used to check whether a candidate downgrade would still
/// satisfy a dependent).
#[derive(Deserialize, Serialize, Clone)]
pub struct IndexRecord {
    pub vers: String,
    #[serde(default)]
    pub yanked: bool,
    #[serde(default)]
    pub deps: Vec<IndexDep>,
    pub pubtime: Option<DateTime<Utc>>,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct IndexDep {
    pub name: String,
    pub req: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub optional: Option<bool>,
    /// The original crate name, present when `name` is a rename alias.
    #[serde(default)]
    pub package: Option<String>,
    /// The alternate registry this dependency is resolved from, if any.
    #[serde(default)]
    pub registry: Option<String>,
}

/// Computes the sparse-index path fragment for a crate name, per the rules
/// at <https://doc.rust-lang.org/cargo/reference/registry-index.html#index-files>:
/// 1-char names live under `1/`, 2-char under `2/`, 3-char under
/// `3/<first char>/`, and everything else is split into two two-character
/// prefix directories. Matching is done on the lowercased name.
pub fn sparse_index_path(name: &str) -> String {
    let lower = name.to_lowercase();
    let chars: Vec<char> = lower.chars().collect();
    match chars.len() {
        1 => format!("1/{lower}"),
        2 => format!("2/{lower}"),
        3 => format!("3/{}/{lower}", chars[0]),
        _ => format!(
            "{}/{}/{lower}",
            chars[0..2].iter().collect::<String>(),
            chars[2..4].iter().collect::<String>()
        ),
    }
}

/// Classifies API fetch errors for retry decision-making.
#[derive(Debug)]
pub enum FetchError {
    /// Retryable: network timeout, connection error, 429, 5xx
    Retryable(String),
    /// Permanent: non-retryable client errors, parse errors
    Permanent(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retryable(msg) | Self::Permanent(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for FetchError {}

/// A raw HTTP response: a status code and a body, with no interpretation of
/// either.
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// A transport-level failure: the request never produced an HTTP response
/// (timeout, connection refused, TLS error, ...).
#[derive(Debug)]
pub struct TransportError(pub String);

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for TransportError {}

/// The only part of the crates.io client that is generic: issuing a GET
/// request. Retry, status classification, and caching are all built on top
/// of this trait, so tests can drive them by implementing it instead of
/// hitting the network.
pub trait Transport {
    fn get(&self, url: &str) -> Result<HttpResponse, TransportError>;
}

/// The largest index files pass ureq's default of 10 MB.
const MAX_BODY_BYTES: u64 = 100 * 1024 * 1024;

/// The production transport, backed by a `ureq::Agent`.
pub struct UreqTransport {
    agent: ureq::Agent,
}

/// The CA certificates in the file named by `SSL_CERT_FILE`, or else the bundled ones.
fn root_certs() -> RootCerts {
    let path = std::env::var_os("SSL_CERT_FILE").unwrap_or_default();
    if path.is_empty() {
        return RootCerts::WebPki;
    }
    let pem = std::fs::read(&path).unwrap_or_default();
    let certs: Vec<_> = parse_pem(&pem)
        .filter_map(|item| match item {
            Ok(PemItem::Certificate(cert)) => Some(cert),
            _ => None,
        })
        .collect();
    if certs.is_empty() {
        eprintln!(
            "warning: SSL_CERT_FILE has no readable certificates: {}. Using the bundled ones",
            path.display()
        );
        return RootCerts::WebPki;
    }
    certs.into()
}

impl UreqTransport {
    pub fn new(timeout_secs: u64) -> Self {
        let agent = ureq::Agent::config_builder()
            .tls_config(TlsConfig::builder().root_certs(root_certs()).build())
            .user_agent(concat!(
                "cargo-oxidate/",
                env!("CARGO_PKG_VERSION"),
                " (https://github.com/timweri/cargo-oxidate)"
            ))
            .timeout_global(Some(Duration::from_secs(timeout_secs)))
            .http_status_as_error(false)
            .build()
            .new_agent();

        Self { agent }
    }
}

impl Transport for UreqTransport {
    fn get(&self, url: &str) -> Result<HttpResponse, TransportError> {
        let mut response = self
            .agent
            .get(url)
            .call()
            .map_err(|e| TransportError(e.to_string()))?;

        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_BODY_BYTES)
            .read_to_vec()
            .map_err(|e| TransportError(e.to_string()))?;

        Ok(HttpResponse { status, body })
    }
}

/// Retry and pacing timing, fixed at construction. Tests build one with
/// zeroed delays so the suite doesn't sleep; production uses `Default`.
pub(crate) struct RetryPolicy {
    pub(crate) retry_count: NonZeroU32,
    pub(crate) retry_delay: Duration,
    pub(crate) pacing_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            retry_count: NonZeroU32::new(3).unwrap(),
            // crates.io asks for at most one API request per second.
            retry_delay: Duration::from_secs(1),
            pacing_delay: Duration::from_secs(1),
        }
    }
}

/// Crates in a row the index may fail for before the rest of the run skips it.
const MAX_INDEX_FAILURES: u32 = 3;

pub struct CratesIoClient<T: Transport = UreqTransport> {
    transport: T,
    cache: ResponseCache,
    cache_max_age: ChronoDuration,
    retry_policy: RetryPolicy,
    index_failures: u32,
}

impl CratesIoClient<UreqTransport> {
    pub fn new(timeout_secs: u64, cache_path: Option<&Path>, cache_max_age_hours: u64) -> Self {
        Self::with_transport(
            UreqTransport::new(timeout_secs),
            cache_path,
            cache_max_age_hours,
            RetryPolicy::default(),
        )
    }
}

impl<T: Transport> CratesIoClient<T> {
    pub(crate) fn with_transport(
        transport: T,
        cache_path: Option<&Path>,
        cache_max_age_hours: u64,
        retry_policy: RetryPolicy,
    ) -> Self {
        Self {
            transport,
            cache: ResponseCache::load(cache_path),
            cache_max_age: ChronoDuration::hours(cache_max_age_hours as i64),
            retry_policy,
            index_failures: 0,
        }
    }

    pub fn take_cache_warning(&mut self) -> Option<CacheWarning> {
        self.cache.take_load_warning()
    }

    /// Saves the cache and returns any save error as a warning.
    pub fn finish(self) -> Option<CacheWarning> {
        self.cache.save().err()
    }

    /// Sleeps for the inter-request rate limit window. Called only from the
    /// fetch methods' cache-miss path, so a cache hit never pays it.
    fn pace(&self) {
        std::thread::sleep(self.retry_policy.pacing_delay);
    }

    /// Issues a GET, classifies HTTP errors, and parses JSON.
    ///
    /// Each endpoint decides how to interpret a 404 (`Ok(None)`).
    ///
    /// `subject` is the trailing fragment used in every error message
    /// (`"Network error {subject}: …"`, `"Rate limited {subject}"`, …,
    /// `"Failed to parse response {subject}: …"`).
    fn fetch_json<D: DeserializeOwned>(
        &self,
        url: &str,
        subject: &str,
    ) -> Result<Option<D>, FetchError> {
        let Some(body) = self.fetch_body(url, subject)? else {
            return Ok(None);
        };

        serde_json::from_slice(&body)
            .map(Some)
            .map_err(|e| FetchError::Permanent(format!("Failed to parse response {subject}: {e}")))
    }

    /// Issues a GET and classifies HTTP errors, without interpreting the
    /// body. Used by `fetch_json` and by the index fetch, whose body is
    /// newline-delimited JSON rather than a single document.
    ///
    /// Returns `Ok(None)` on HTTP 404, same as `fetch_json`.
    fn fetch_body(&self, url: &str, subject: &str) -> Result<Option<Vec<u8>>, FetchError> {
        let response = self
            .transport
            .get(url)
            .map_err(|e| FetchError::Retryable(format!("Network error {subject}: {e}")))?;

        match response.status {
            404 => Ok(None),
            429 => Err(FetchError::Retryable(format!("Rate limited {subject}"))),
            status if (500..600).contains(&status) => Err(FetchError::Retryable(format!(
                "Server error {status} {subject}"
            ))),
            status if (400..500).contains(&status) => Err(FetchError::Permanent(format!(
                "Client error {status} {subject}"
            ))),
            _ => Ok(Some(response.body)),
        }
    }

    /// Runs `op` up to `retry_count` times, sleeping `retry_delay` between
    /// transient failures. `Permanent` errors short-circuit immediately.
    fn with_retry<R>(
        &mut self,
        mut op: impl FnMut(&mut Self) -> Result<R, FetchError>,
    ) -> Result<R, FetchError> {
        for _ in 1..self.retry_policy.retry_count.get() {
            match op(self) {
                Ok(result) => return Ok(result),
                Err(error @ FetchError::Permanent(_)) => return Err(error),
                Err(FetchError::Retryable(_)) => std::thread::sleep(self.retry_policy.retry_delay),
            }
        }
        // The final attempt runs outside the loop so its error is returned as is.
        op(self)
    }

    fn fetch_publish_date_uncached(
        &self,
        name: &str,
        version: &str,
    ) -> Result<Option<DateTime<Utc>>, FetchError> {
        let url = format!("https://crates.io/api/v1/crates/{name}/{version}");
        let subject = format!("for {name}@{version}");
        let data: Option<CrateVersionResponse> = self.fetch_json(&url, &subject)?;
        Ok(data.map(|d| d.version.created_at))
    }

    pub fn fetch_publish_date(
        &mut self,
        name: &str,
        version: &str,
    ) -> Result<Option<DateTime<Utc>>, FetchError> {
        if let Some(date) = self.cache.get_publish_date(name, version) {
            return Ok(Some(date));
        }

        // The index has no rate limit. The slower API has the last word when
        // the index fails, lags behind or has no date for this version.
        if let Ok(records) = self.fetch_live_index(name, false)
            && let Some(record) = find_record(&records, version)
            && let Some(date) = record.pubtime
        {
            self.cache.set_publish_date(name, version, date);
            return Ok(Some(date));
        }

        let result = self.with_retry(|client| {
            let result = client.fetch_publish_date_uncached(name, version)?;
            if let Some(date) = result {
                client.cache.set_publish_date(name, version, date);
            }
            Ok(result)
        });
        self.pace();
        result
    }

    /// Skips an index that keeps failing: one that hangs would cost every
    /// crate a full timeout.
    fn fetch_live_index(
        &mut self,
        name: &str,
        retry: bool,
    ) -> Result<Vec<IndexRecord>, FetchError> {
        if self.index_failures >= MAX_INDEX_FAILURES {
            return Err(FetchError::Permanent(
                "The crates.io index is not responding".to_string(),
            ));
        }
        let records = if retry {
            self.with_retry(|client| client.fetch_index_record_uncached(name))
        } else {
            self.fetch_index_record_uncached(name)
        };
        self.index_failures = match records {
            Err(FetchError::Retryable(_)) => self.index_failures + 1,
            _ => 0,
        };
        records
    }

    fn fetch_index_record_uncached(&self, name: &str) -> Result<Vec<IndexRecord>, FetchError> {
        let url = format!("https://index.crates.io/{}", sparse_index_path(name));
        let subject = format!("fetching index record for {name}");
        let Some(body) = self.fetch_body(&url, &subject)? else {
            return Ok(vec![]);
        };
        let text = String::from_utf8_lossy(&body);

        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str(line).map_err(|e| {
                    FetchError::Permanent(format!("Failed to parse index record {subject}: {e}"))
                })
            })
            .collect()
    }

    /// A live sparse-index response is authoritative for this run, even
    /// when empty. A persisted response must be fresh and contain the
    /// requested version. The static index is outside API pacing.
    pub fn fetch_index_records(
        &mut self,
        name: &str,
        needed_version: &str,
    ) -> Result<&[IndexRecord], FetchError> {
        let usable = self
            .cache
            .get_index_records(name, self.cache_max_age)
            .is_some_and(|entry| {
                entry.fetched_this_run || find_record(&entry.records, needed_version).is_some()
            });
        if !usable {
            let records = self.fetch_live_index(name, true)?;
            self.cache.set_index_records(name, records);
        }
        Ok(self.cache.index_records(name))
    }

    pub fn fetch_index_record(
        &mut self,
        name: &str,
        needed_version: &str,
    ) -> Result<Option<&IndexRecord>, FetchError> {
        let records = self.fetch_index_records(name, needed_version)?;
        Ok(find_record(records, needed_version))
    }
}

fn find_record<'a>(records: &'a [IndexRecord], version: &str) -> Option<&'a IndexRecord> {
    records.iter().find(|r| r.vers == version)
}

/// Test-only fake `Transport` and URL helpers, shared by this module's own
/// tests and by the suggest-flow tests in `suggest.rs` (which previously
/// maintained a second, divergent copy of the same fake).
#[cfg(test)]
pub(crate) mod test_support {
    use super::{HttpResponse, Transport, TransportError};
    use std::cell::RefCell;
    use std::collections::{HashMap, VecDeque};
    use std::time::Instant;

    pub(crate) enum ScriptedResponse {
        Http(u16, String),
        Error,
    }

    /// An in-memory `Transport` driven by a script of canned responses per
    /// URL, consumed in order. Also records every call made, so tests can
    /// assert on request counts (e.g. "a cache hit issues no request").
    #[derive(Default)]
    pub(crate) struct FakeTransport {
        responses: RefCell<HashMap<String, VecDeque<ScriptedResponse>>>,
        pub(super) calls: RefCell<Vec<Instant>>,
        pub(crate) empty_index: bool,
    }

    impl FakeTransport {
        pub(crate) fn push(&self, url: &str, response: ScriptedResponse) {
            self.responses
                .borrow_mut()
                .entry(url.to_string())
                .or_default()
                .push_back(response);
        }

        pub(crate) fn call_count(&self) -> usize {
            self.calls.borrow().len()
        }
    }

    impl Transport for FakeTransport {
        fn get(&self, url: &str) -> Result<HttpResponse, TransportError> {
            self.calls.borrow_mut().push(Instant::now());

            let mut responses = self.responses.borrow_mut();
            let queued = responses
                .get_mut(url)
                .and_then(|q| q.pop_front())
                .or_else(|| {
                    let empty = self.empty_index && url.starts_with("https://index.crates.io/");
                    empty.then(|| ScriptedResponse::Http(404, String::new()))
                })
                .unwrap_or_else(|| panic!("no scripted response left for {url}"));

            match queued {
                ScriptedResponse::Http(status, body) => Ok(HttpResponse {
                    status,
                    body: body.as_bytes().to_vec(),
                }),
                ScriptedResponse::Error => Err(TransportError("connection timed out".to_string())),
            }
        }
    }

    pub(crate) fn index_url(name: &str) -> String {
        format!("https://index.crates.io/{}", super::sparse_index_path(name))
    }

    pub(crate) fn version_url(name: &str, version: &str) -> String {
        format!("https://crates.io/api/v1/crates/{name}/{version}")
    }

    pub(crate) fn version_body(created_at: impl std::fmt::Display) -> String {
        format!(r#"{{"version":{{"created_at":"{created_at}"}}}}"#)
    }

    /// For date checks: every crate is missing from the index.
    pub(crate) fn api_only_transport() -> FakeTransport {
        FakeTransport {
            empty_index: true,
            ..Default::default()
        }
    }

    /// Retry and pacing delays zeroed out, so the test suite doesn't sleep.
    pub(crate) fn instant_policy(retry_count: u32) -> super::RetryPolicy {
        super::RetryPolicy {
            retry_count: super::NonZeroU32::new(retry_count).unwrap(),
            retry_delay: super::Duration::ZERO,
            pacing_delay: super::Duration::ZERO,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{
        FakeTransport, ScriptedResponse, api_only_transport, index_url, instant_policy,
        version_body, version_url,
    };
    use super::*;
    use std::time::Instant;
    use tempfile::tempdir;

    fn record(vers: &str) -> IndexRecord {
        IndexRecord {
            vers: vers.to_string(),
            yanked: false,
            deps: vec![],
            pubtime: None,
        }
    }

    fn fast_client(transport: FakeTransport) -> CratesIoClient<FakeTransport> {
        CratesIoClient::with_transport(transport, None, 24, instant_policy(3))
    }

    #[test]
    fn finish_returns_cache_save_warning_without_failing_the_lookup() {
        let dir = tempdir().unwrap();
        let blocking_parent = dir.path().join("not-a-directory");
        let cache_path = blocking_parent.join("responses.json");
        let url = version_url("serde", "1.0.0");
        let transport = api_only_transport();
        transport.push(
            &url,
            ScriptedResponse::Http(200, version_body("2020-01-01T00:00:00Z")),
        );
        let mut client =
            CratesIoClient::with_transport(transport, Some(&cache_path), 24, instant_policy(3));

        assert!(
            client
                .fetch_publish_date("serde", "1.0.0")
                .unwrap()
                .is_some()
        );
        std::fs::write(&blocking_parent, "file").unwrap();
        let warning = client
            .finish()
            .expect("cache save failure should be reported");
        assert_eq!(warning.path, cache_path);
        assert!(
            warning
                .message
                .contains("does not change the dependency check result")
        );
    }

    #[test]
    fn transient_failure_is_retried_then_succeeds() {
        let failures = [
            ScriptedResponse::Http(429, String::new()),
            ScriptedResponse::Http(503, String::new()),
            ScriptedResponse::Error,
        ];
        for failure in failures {
            let url = version_url("serde", "1.0.0");
            let transport = api_only_transport();
            transport.push(&url, failure);
            transport.push(
                &url,
                ScriptedResponse::Http(200, version_body("2020-01-01T00:00:00Z")),
            );

            let mut client = fast_client(transport);
            let result = client.fetch_publish_date("serde", "1.0.0").unwrap();
            assert!(result.is_some());
            assert_eq!(client.transport.call_count(), 3);
        }
    }

    #[test]
    fn permanent_failure_is_not_retried() {
        let responses = [
            ScriptedResponse::Http(400, String::new()),
            ScriptedResponse::Http(200, "not json".to_string()),
        ];
        for response in responses {
            let transport = api_only_transport();
            transport.push(&version_url("serde", "1.0.0"), response);

            let mut client = fast_client(transport);
            let result = client.fetch_publish_date("serde", "1.0.0");
            assert!(matches!(result, Err(FetchError::Permanent(_))));
            assert_eq!(client.transport.call_count(), 2);
        }
    }

    #[test]
    fn a_date_from_the_index_needs_no_api_request() {
        let transport = FakeTransport::default();
        transport.push(
            &index_url("serde"),
            ScriptedResponse::Http(
                200,
                r#"{"vers":"1.0.0","yanked":true,"pubtime":"2020-01-01T00:00:00Z"}"#.into(),
            ),
        );

        let mut client = fast_client(transport);
        for _ in 0..2 {
            let date = client.fetch_publish_date("serde", "1.0.0").unwrap();
            assert_eq!(date, Some("2020-01-01T00:00:00Z".parse().unwrap()));
        }
        assert_eq!(client.transport.call_count(), 1);
    }

    #[test]
    fn the_index_is_skipped_after_three_failures_in_a_row() {
        let transport = FakeTransport::default();
        // The 404 for `c` is an answer, so counting starts again. `g` has no index response.
        let names = ["a", "b", "c", "d", "e", "f", "g"];
        for name in names {
            match name {
                "c" => transport.push(&index_url(name), ScriptedResponse::Http(404, String::new())),
                "g" => {}
                _ => transport.push(&index_url(name), ScriptedResponse::Error),
            }
            transport.push(
                &version_url(name, "1.0.0"),
                ScriptedResponse::Http(200, version_body("2020-01-01T00:00:00Z")),
            );
        }

        let mut client = fast_client(transport);
        for name in names {
            assert!(client.fetch_publish_date(name, "1.0.0").unwrap().is_some());
        }
        assert_eq!(client.transport.call_count(), 6 + 7);
    }

    #[test]
    fn suggestion_fetches_retry_and_stop_after_three_failing_crates() {
        let transport = FakeTransport::default();
        transport.push(&index_url("a"), ScriptedResponse::Http(500, String::new()));
        transport.push(
            &index_url("a"),
            ScriptedResponse::Http(200, r#"{"vers":"1.0.0"}"#.into()),
        );
        for name in ["b", "c", "d"] {
            transport.push(&index_url(name), ScriptedResponse::Error);
            transport.push(&index_url(name), ScriptedResponse::Error);
        }

        let mut client = CratesIoClient::with_transport(transport, None, 24, instant_policy(2));
        assert_eq!(client.fetch_index_records("a", "1.0.0").unwrap().len(), 1);
        for name in ["b", "c", "d", "e"] {
            assert!(client.fetch_index_records(name, "1.0.0").is_err());
        }
        assert_eq!(client.transport.call_count(), 8);
    }

    #[test]
    fn an_index_without_the_date_falls_back_to_the_api() {
        let responses = [
            ScriptedResponse::Error,
            ScriptedResponse::Http(200, "not json".into()),
            ScriptedResponse::Http(200, r#"{"vers":"1.0.0"}"#.into()),
            ScriptedResponse::Http(
                200,
                r#"{"vers":"0.9.0","pubtime":"2019-01-01T00:00:00Z"}"#.into(),
            ),
        ];
        for response in responses {
            let transport = FakeTransport::default();
            transport.push(&index_url("serde"), response);
            transport.push(
                &version_url("serde", "1.0.0"),
                ScriptedResponse::Http(200, version_body("2020-01-01T00:00:00Z")),
            );

            let mut client = fast_client(transport);
            let date = client.fetch_publish_date("serde", "1.0.0").unwrap();
            assert_eq!(date, Some("2020-01-01T00:00:00Z".parse().unwrap()));
        }
    }

    #[test]
    fn not_found_yields_no_date_not_an_error() {
        let url = version_url("serde", "1.0.0");
        let transport = api_only_transport();
        transport.push(&url, ScriptedResponse::Http(404, String::new()));

        let mut client = fast_client(transport);
        let result = client.fetch_publish_date("serde", "1.0.0").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn gives_up_after_retry_count_attempts() {
        for retry_count in [1, 3] {
            let url = version_url("serde", "1.0.0");
            let transport = api_only_transport();
            for _ in 0..retry_count {
                transport.push(&url, ScriptedResponse::Http(503, String::new()));
            }

            let mut client =
                CratesIoClient::with_transport(transport, None, 24, instant_policy(retry_count));
            let result = client.fetch_publish_date("serde", "1.0.0");
            assert!(matches!(result, Err(FetchError::Retryable(_))));
            assert_eq!(client.transport.call_count(), retry_count as usize + 1);
        }
    }

    #[test]
    fn default_policy_spaces_uncached_api_requests_by_at_least_one_second() {
        let transport = api_only_transport();
        transport.push(
            &version_url("serde", "1.0.0"),
            ScriptedResponse::Http(200, version_body("2020-01-01T00:00:00Z")),
        );
        transport.push(
            &version_url("serde", "1.0.1"),
            ScriptedResponse::Http(200, version_body("2020-01-01T00:00:00Z")),
        );
        let mut client =
            CratesIoClient::with_transport(transport, None, 24, RetryPolicy::default());

        client.fetch_publish_date("serde", "1.0.0").unwrap();
        client.fetch_publish_date("serde", "1.0.1").unwrap();

        let calls = client.transport.calls.borrow();
        assert!(calls[3].duration_since(calls[1]) >= Duration::from_secs(1));
    }

    #[test]
    fn cache_hit_issues_no_request_and_skips_pacing_delay() {
        let mut client = CratesIoClient::with_transport(
            FakeTransport::default(),
            None,
            24,
            RetryPolicy {
                pacing_delay: Duration::from_millis(300),
                ..instant_policy(3)
            },
        );
        client
            .cache
            .set_publish_date("serde", "1.0.0", "2020-01-01T00:00:00Z".parse().unwrap());

        let started = Instant::now();
        let result = client.fetch_publish_date("serde", "1.0.0").unwrap();
        assert!(result.is_some());
        assert_eq!(client.transport.call_count(), 0);
        assert!(started.elapsed() < Duration::from_millis(300));
    }

    #[test]
    fn sparse_index_path_prefix_rules() {
        assert_eq!(sparse_index_path("a"), "1/a");
        assert_eq!(sparse_index_path("io"), "2/io");
        assert_eq!(sparse_index_path("syn"), "3/s/syn");
        assert_eq!(sparse_index_path("serde"), "se/rd/serde");
        assert_eq!(sparse_index_path("Serde"), "se/rd/serde");
        assert_eq!(sparse_index_path("éa"), "2/éa");
        assert_eq!(sparse_index_path("éabcd"), "éa/bc/éabcd");
    }

    #[test]
    fn fetch_index_record_parses_multiple_lines_with_defaults() {
        let url = index_url("serde");
        let transport = FakeTransport::default();
        transport.push(
            &url,
            ScriptedResponse::Http(
                200,
                concat!(
                    r#"{"vers":"1.0.0","yanked":false,"deps":[{"name":"quote","req":"^1.0"}]}"#,
                    "\n",
                    r#"{"vers":"1.0.1","yanked":true}"#,
                    "\n",
                )
                .to_string(),
            ),
        );

        let mut client = fast_client(transport);
        let first = client
            .fetch_index_record("serde", "1.0.0")
            .unwrap()
            .unwrap();
        assert_eq!(first.vers, "1.0.0");
        assert!(!first.yanked);
        assert_eq!(first.deps.len(), 1);
        assert_eq!(first.deps[0].name, "quote");
        assert_eq!(first.deps[0].req, "^1.0");
        assert_eq!(first.deps[0].kind, None);
        assert_eq!(first.deps[0].package, None);

        let second = client
            .fetch_index_record("serde", "1.0.1")
            .unwrap()
            .unwrap();
        assert_eq!(second.vers, "1.0.1");
        assert!(second.yanked);
        assert!(second.deps.is_empty());
        assert!(
            client
                .fetch_index_record("serde", "1.0.2")
                .unwrap()
                .is_none()
        );
        assert_eq!(client.transport.call_count(), 1);
    }

    #[test]
    fn empty_sparse_index_result_is_cached_within_one_client() {
        let responses = [
            ScriptedResponse::Http(404, String::new()),
            ScriptedResponse::Http(200, " \n\t\n ".to_string()),
        ];
        for response in responses {
            let transport = FakeTransport::default();
            transport.push(&index_url("empty-index"), response);

            let mut client = fast_client(transport);
            for version in ["1.0.0", "2.0.0"] {
                let record = client.fetch_index_record("empty-index", version).unwrap();
                assert!(record.is_none());
            }
            assert_eq!(client.transport.call_count(), 1);
        }
    }

    #[test]
    fn empty_sparse_index_result_is_refetched_by_a_new_client() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.json");
        for version in ["1.0.0", "2.0.0"] {
            let transport = FakeTransport::default();
            transport.push(
                &index_url("empty"),
                ScriptedResponse::Http(404, String::new()),
            );
            let mut client =
                CratesIoClient::with_transport(transport, Some(&path), 24, instant_policy(1));
            assert!(
                client
                    .fetch_index_record("empty", version)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(client.transport.call_count(), 1);
            assert!(client.finish().is_none());
            assert!(path.is_file());
        }
    }

    #[test]
    fn sparse_index_transport_failure_is_not_cached() {
        let url = index_url("retryable");
        let transport = FakeTransport::default();
        transport.push(&url, ScriptedResponse::Error);
        transport.push(&url, ScriptedResponse::Http(404, String::new()));

        let mut client = CratesIoClient::with_transport(transport, None, 24, instant_policy(1));
        assert!(matches!(
            client.fetch_index_record("retryable", "1.0.0"),
            Err(FetchError::Retryable(_))
        ));
        assert!(
            client
                .fetch_index_record("retryable", "1.0.0")
                .unwrap()
                .is_none()
        );
        assert_eq!(client.transport.call_count(), 2);
    }

    #[test]
    fn a_saved_index_is_refreshed_only_when_the_requested_version_is_missing() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.json");
        let mut cache = ResponseCache::load(Some(&path));
        cache.set_index_records("serde", vec![record("1.0.0")]);
        cache.save().unwrap();

        let transport = FakeTransport::default();
        transport.push(
            &index_url("serde"),
            ScriptedResponse::Http(200, r#"{"vers":"1.0.1"}"#.into()),
        );
        let mut client =
            CratesIoClient::with_transport(transport, Some(&path), 24, instant_policy(1));

        let saved = client.fetch_index_record("serde", "1.0.0").unwrap();
        assert_eq!(saved.unwrap().vers, "1.0.0");
        assert_eq!(client.transport.call_count(), 0);

        for _ in 0..2 {
            let live = client.fetch_index_record("serde", "1.0.1").unwrap();
            assert_eq!(live.unwrap().vers, "1.0.1");
        }
        // The new response supersedes the saved one, even for a missing version.
        assert!(
            client
                .fetch_index_record("serde", "1.0.0")
                .unwrap()
                .is_none()
        );
        assert_eq!(client.transport.call_count(), 1);
    }

    #[test]
    fn live_index_records_are_reused_even_with_zero_cache_age() {
        let url = index_url("serde");
        let transport = FakeTransport::default();
        transport.push(
            &url,
            ScriptedResponse::Http(200, r#"{"vers":"1.0.0","yanked":false}"#.to_string()),
        );

        let mut client = CratesIoClient::with_transport(transport, None, 0, instant_policy(3));

        for _ in 0..2 {
            let record = client.fetch_index_record("serde", "1.0.0").unwrap();
            assert_eq!(record.unwrap().vers, "1.0.0");
        }
        assert_eq!(client.transport.call_count(), 1);
    }
}
