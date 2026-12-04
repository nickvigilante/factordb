use std::collections::BTreeMap;
use std::fmt;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use reqwest::blocking::Client as Http;
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::state::{now, State};

const RPC_URL: &str = "https://factordb.com/rpc";

/// factordb asks for "a few requests per second"; this stays well under that.
pub const MIN_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub struct RateLimited {
    pub method: String,
}

impl fmt::Display for RateLimited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "factordb refused a {} request with HTTP 429", self.method)
    }
}

impl std::error::Error for RateLimited {}

/// A run stopped because a factordb budget reached `--max-quota`: a pause
/// until the budget resets, not a failure.
#[derive(Debug)]
pub struct QuotaStop {
    pub budget: &'static str,
    pub fraction: f64,
    pub reset_secs: u64,
}

impl fmt::Display for QuotaStop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "factordb {} budget is {:.0}% used; stopping until it resets in {} min",
            self.budget,
            self.fraction * 100.0,
            self.reset_secs.div_ceil(60)
        )
    }
}

impl std::error::Error for QuotaStop {}

/// The first wait after a failed request when retrying. A failed request can
/// still have cost factordb its full processing time (a 32,000-candidate
/// `primo_batch` that timed out here spent 74 s of the 800 s budget), so
/// retries start slow.
const FIRST_RETRY: Duration = Duration::from_secs(60);

/// The wait before the next retry: double the last, up to `max`.
fn next_retry(last: Duration, max: Duration) -> Duration {
    (last * 2).min(max)
}

/// Whether a failed request may succeed if sent again: a timeout, a dropped
/// connection, a server error or a 405 (see `transient_status`). Any other
/// 4xx, a 429 or a JSON-RPC error fails the same way every time.
fn is_transient(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<reqwest::Error>().is_some_and(|e| {
            e.is_timeout()
                || e.is_connect()
                || e.is_request()
                || e.is_body()
                || e.status().is_some_and(transient_status)
        })
    })
}

/// A 5xx, or a 405: factordb's front end briefly answers POSTs with `405 Not
/// Allowed` while the site is down (four times on 2026-12-03, each over by
/// the next run), and the RPC itself never sends one.
fn transient_status(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::METHOD_NOT_ALLOWED
}

#[derive(Debug, Deserialize)]
pub struct Quota {
    pub ids_used: u64,
    pub ids_cap: u64,
    pub wall_used_ms: u64,
    pub wall_cap_ms: u64,
    pub bytes_used: u64,
    pub bytes_cap: u64,
    pub check_used_ms: u64,
    pub check_cap_ms: u64,
    pub reset_secs: u64,
}

impl Quota {
    /// Every budget's use and cap, for a log line.
    pub fn describe(&self) -> String {
        format!(
            "new numbers {}/{}, processing time {:.1}/{:.0} s, bandwidth {:.1}/{:.0} MB, \
             background proof time {:.1}/{:.0} s; resets in {} min",
            self.ids_used,
            self.ids_cap,
            self.wall_used_ms as f64 / 1e3,
            self.wall_cap_ms as f64 / 1e3,
            self.bytes_used as f64 / 1e6,
            self.bytes_cap as f64 / 1e6,
            self.check_used_ms as f64 / 1e3,
            self.check_cap_ms as f64 / 1e3,
            self.reset_secs.div_ceil(60)
        )
    }

    /// The most-used budget and the fraction of it already spent.
    pub fn tightest(&self) -> (&'static str, f64) {
        [
            ("new numbers", self.ids_used, self.ids_cap),
            ("processing time", self.wall_used_ms, self.wall_cap_ms),
            ("bandwidth", self.bytes_used, self.bytes_cap),
            ("background proof time", self.check_used_ms, self.check_cap_ms),
        ]
        .into_iter()
        .map(|(name, used, cap)| (name, if cap == 0 { 1.0 } else { used as f64 / cap as f64 }))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .expect("the list is not empty")
    }
}

#[derive(Debug, Deserialize)]
struct NumberId {
    fid: u64,
}

#[derive(Debug, Deserialize)]
pub struct NumberInfo {
    id: NumberId,
    pub status: String,
    pub digits: u32,
    pub term: String,
    pub decimal_omitted: bool,
}

impl NumberInfo {
    pub fn id(&self) -> u64 {
        self.id.fid
    }
}

#[derive(Debug, Deserialize)]
struct Download {
    numbers: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct PrimoBatch {
    numbers: Vec<UncertifiedPrp>,
}

#[derive(Debug, Deserialize)]
pub struct UncertifiedPrp {
    pub fid: u64,
    pub digits: u64,
    /// The value in base 16, as in a Primo input file.
    pub hex: String,
}

#[derive(Debug, Deserialize)]
pub struct Account {
    pub found: bool,
    pub login: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Rows<T> {
    rows: Vec<T>,
}

#[derive(Debug, Deserialize)]
pub struct PrpCandidate {
    pub fid: u64,
    pub digits: u64,
    /// Bits for the proofs factordb can already run: 1 N-1, 2 N+1, 4 combined.
    pub ready: u32,
    #[serde(default)]
    pub term: String,
}

#[derive(Debug, Deserialize)]
pub struct ProofProgress {
    pub est_ms: u64,
    pub check_remaining_ms: u64,
    pub queued: bool,
}

#[derive(Debug, Deserialize)]
pub struct Listed {
    pub fid: u64,
    pub digits: u64,
    #[serde(default)]
    pub term: String,
    /// For a C number up to at least 100 digits, its full decimal value;
    /// `term` is empty for those.
    #[serde(default)]
    pub preview: String,
}

#[derive(Debug, Deserialize)]
struct ListPage {
    rows: Vec<Listed>,
}

#[derive(Debug, Deserialize)]
struct DigitCount {
    /// The digit length.
    a: u32,
    /// Numbers of status C at that length. Signed because factordb has been
    /// seen to return small negative counts, presumably from counters that
    /// drifted; those count as none.
    #[serde(default)]
    c: i64,
}

#[derive(Debug, Deserialize)]
struct DigitRows {
    rows: Vec<DigitCount>,
}

/// What factordb said about one report in a batch.
#[derive(Debug, PartialEq, Eq)]
pub struct Reported {
    pub credited: u64,
    /// The number's status afterwards: FF when it is now fully factored,
    /// whether by this report or by someone else's earlier one.
    pub status: String,
}

#[derive(Debug, Deserialize)]
pub struct PrpTestInfo {
    pub status: String,
    pub testable: bool,
    pub est_ms: u64,
    pub check_remaining_ms: u64,
    pub queued: bool,
}

/// The result of one JSON-RPC response object. Errors arrive with HTTP 200,
/// so the status code alone says nothing.
fn rpc_result(method: &str, response: &Value) -> Result<Value> {
    if let Some(error) = response.get("error") {
        bail!("factordb rejected {method}: {error}");
    }
    response.get("result").cloned().with_context(|| format!("{method} response has no result"))
}

/// factordb documents `credited` only as optional; it has been seen as an
/// integer count, so accept a count, a boolean, or nothing.
fn credited_count(response: &Value) -> u64 {
    match response.get("credited") {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::Bool(b)) => u64::from(*b),
        _ => 0,
    }
}

/// What requests consumed, summed from factordb's `X-Fdb-Resources` header.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub requests: u64,
    pub ids: u64,
    pub time_ms: u64,
    pub bytes: u64,
    pub bg_ms: u64,
}

impl Usage {
    /// Parses `ids=1, time_ms=12, bytes=345, bg_ms=0`; unknown or malformed
    /// fields are skipped, since the header is informational.
    fn from_header(header: &str) -> Self {
        let mut usage = Usage { requests: 1, ..Usage::default() };
        for field in header.split(',') {
            let Some((key, value)) = field.trim().split_once('=') else { continue };
            let Ok(value) = value.trim().parse::<u64>() else { continue };
            match key.trim() {
                "ids" => usage.ids = value,
                "time_ms" => usage.time_ms = value,
                "bytes" => usage.bytes = value,
                "bg_ms" => usage.bg_ms = value,
                _ => {}
            }
        }
        usage
    }

    fn add(&mut self, other: Usage) {
        self.requests += other.requests;
        self.ids += other.ids;
        self.time_ms += other.time_ms;
        self.bytes += other.bytes;
        self.bg_ms += other.bg_ms;
    }
}

pub struct Client {
    http: Http,
    state: State,
    token: Option<String>,
    last_request: Option<Instant>,
    started: Instant,
    /// Per RPC method.
    usage: std::collections::BTreeMap<String, Usage>,
    reports: u64,
    /// New numbers factordb said reports created, from `created_ids`.
    created_by_reports: u64,
    /// The longest wait between retries of a failed request, or `None` to
    /// return the error at once.
    max_retry: Option<Duration>,
}

impl Client {
    pub fn new(state: State, token: Option<String>) -> Result<Self> {
        let http = Http::builder()
            .user_agent(concat!(
                "factordb-worker/",
                env!("CARGO_PKG_VERSION"),
                " (+https://github.com/nickvigilante/factordb)"
            ))
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            http,
            state,
            token,
            last_request: None,
            started: Instant::now(),
            usage: Default::default(),
            reports: 0,
            created_by_reports: 0,
            max_retry: None,
        })
    }

    /// Retry requests that fail transiently, waiting 1 min, then 2, 4 and so
    /// on up to `max` between tries, for as long as it takes. For long-running
    /// modes, where exiting would only have the supervisor restart the run and
    /// send the same request at once.
    pub fn retry_failures(&mut self, max: Duration) {
        self.max_retry = Some(max);
    }

    /// What the reports so far cost factordb, and what every request cost, so
    /// the binding limit shows: the request rate, or a quota budget. `None`
    /// before the first report.
    pub fn usage_summary(&self) -> Option<String> {
        if self.reports == 0 {
            return None;
        }
        let minutes = self.started.elapsed().as_secs_f64() / 60.0;
        let reports = self.usage.get("report_factors").copied().unwrap_or_default();
        let mut all = Usage::default();
        for usage in self.usage.values() {
            all.add(*usage);
        }
        let per = |x: u64| x as f64 / self.reports as f64;
        Some(format!(
            "api usage over {minutes:.1} min: {} reports, {:.1}/min; per report {:.2} new numbers \
             ({:.2} by the header), {:.1} ms server time; all {} requests: {:.1}/min, {} new numbers \
             ({:.0} per 30 min), {:.1} s server time ({:.0} s per 30 min), {:.1} MB",
            self.reports,
            self.reports as f64 / minutes,
            per(self.created_by_reports),
            per(reports.ids),
            per(reports.time_ms),
            all.requests,
            all.requests as f64 / minutes,
            all.ids,
            all.ids as f64 / minutes * 30.0,
            all.time_ms as f64 / 1e3,
            all.time_ms as f64 / 1e3 / minutes * 30.0,
            all.bytes as f64 / 1e6,
        ))
    }

    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let body = self.send(method, &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))?;
        rpc_result(method, &body)
    }

    /// Sends several calls of one method in a single request, as a JSON-RPC
    /// batch, and returns each call's result in order. One call failing does
    /// not fail the others. The request counts once against the spacing, and
    /// its resource header covers the whole batch.
    fn call_batch(&mut self, method: &str, params: Vec<Value>) -> Result<Vec<Result<Value>>> {
        if params.is_empty() {
            return Ok(vec![]);
        }
        let calls: Vec<Value> = params
            .into_iter()
            .enumerate()
            .map(|(i, p)| json!({"jsonrpc": "2.0", "id": i, "method": method, "params": p}))
            .collect();
        let count = calls.len();
        let body = self.send(method, &Value::Array(calls))?;
        let Value::Array(responses) = body else {
            bail!("{method} batch response is not an array");
        };
        let mut out: Vec<Option<Result<Value>>> = (0..count).map(|_| None).collect();
        for response in &responses {
            if let Some(slot) = response.get("id").and_then(Value::as_u64).and_then(|i| out.get_mut(i as usize)) {
                *slot = Some(rpc_result(method, response));
            }
        }
        Ok(out
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(anyhow::anyhow!("{method} batch response lacks this call"))))
            .collect())
    }

    /// Posts one JSON-RPC body (a call or a batch) and returns the parsed
    /// response, retrying transient failures when enabled.
    fn send(&mut self, method: &str, body: &Value) -> Result<Value> {
        let mut wait = FIRST_RETRY;
        loop {
            let result = self.send_once(method, body);
            let (Err(e), Some(max)) = (&result, self.max_retry) else { return result };
            if !is_transient(e) {
                return result;
            }
            eprintln!("warning: {e:#}; retrying in {} min", wait.as_secs().div_ceil(60));
            thread::sleep(wait);
            wait = next_retry(wait, max);
        }
    }

    fn send_once(&mut self, method: &str, body: &Value) -> Result<Value> {
        if let Some(last) = self.last_request {
            thread::sleep(MIN_INTERVAL.saturating_sub(last.elapsed()));
        }
        let mut request = self.http.post(RPC_URL).json(body);
        if let Some(token) = &self.token {
            request = request.header("X-Fdb-User-Token", token);
        }
        let response = request.send();
        self.last_request = Some(Instant::now());
        let response = response.with_context(|| format!("{method} request failed"))?;
        let usage = response
            .headers()
            .get("x-fdb-resources")
            .and_then(|h| h.to_str().ok())
            .map_or(Usage { requests: 1, ..Usage::default() }, Usage::from_header);
        self.usage.entry(method.to_string()).or_default().add(usage);

        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            self.state.record_lockout(now(), &format!("HTTP 429 on {method}"))?;
            return Err(RateLimited { method: method.to_string() }.into());
        }
        response
            .error_for_status()
            .with_context(|| format!("{method} request failed"))?
            .json()
            .with_context(|| format!("{method} returned invalid JSON"))
    }

    pub fn quota(&mut self) -> Result<Quota> {
        Ok(serde_json::from_value(self.call("quota_status", json!({}))?)?)
    }

    /// Fails with [`QuotaStop`] once any budget is at least `max_fraction`
    /// used; otherwise returns the quota, so callers can log it.
    pub fn ensure_quota(&mut self, max_fraction: f64) -> Result<Quota> {
        let quota = self.quota()?;
        let (budget, fraction) = quota.tightest();
        if fraction >= max_fraction {
            return Err(QuotaStop { budget, fraction, reset_secs: quota.reset_secs }.into());
        }
        Ok(quota)
    }

    /// Like [`Client::ensure_quota`], but sleeps until the budgets reset
    /// instead of failing.
    pub fn wait_for_quota(&mut self, max_fraction: f64) -> Result<Quota> {
        loop {
            let error = match self.ensure_quota(max_fraction) {
                Ok(quota) => return Ok(quota),
                Err(error) => error,
            };
            let Some(stop) = error.downcast_ref::<QuotaStop>() else {
                return Err(error);
            };
            // A little past the reset, so the next check sees fresh budgets.
            let secs = stop.reset_secs + 30;
            eprintln!(
                "factordb {} budget is {:.0}% used; waiting {} min for it to reset",
                stop.budget,
                stop.fraction * 100.0,
                secs.div_ceil(60)
            );
            thread::sleep(Duration::from_secs(secs));
        }
    }

    /// PRPs that factordb's own N-1, N+1 or combined test may be able to prove.
    pub fn prp_candidates(&mut self, max_digits: u64, limit: u32) -> Result<Vec<PrpCandidate>> {
        let result = self.call(
            "prp_candidates",
            json!({"sort": "best", "open": false, "max_digits": max_digits, "limit": limit}),
        )?;
        Ok(serde_json::from_value::<Rows<PrpCandidate>>(result)?.rows)
    }

    pub fn proof_progress(&mut self, id: u64) -> Result<ProofProgress> {
        let result = self.call("proof_progress", json!({"target": {"id": id}}))?;
        serde_json::from_value(result).context("unexpected proof_progress response")
    }

    pub fn prove(&mut self, id: u64) -> Result<Value> {
        self.call("prove", json!({"target": {"id": id}}))
    }

    pub fn unknowns(&mut self, max_digits: u64, limit: u32) -> Result<Vec<Listed>> {
        let result = self.call(
            "list_by_type",
            json!({"table": "U", "max_digits": max_digits, "offset": 0, "limit": limit}),
        )?;
        Ok(serde_json::from_value::<Rows<Listed>>(result)?.rows)
    }

    pub fn prp_test_info(&mut self, id: u64) -> Result<PrpTestInfo> {
        let result = self.call("prp_test_info", json!({"target": {"id": id}}))?;
        serde_json::from_value(result).context("unexpected prp_test_info response")
    }

    pub fn prp_test(&mut self, id: u64) -> Result<Value> {
        self.call("prp_test", json!({"target": {"id": id}}))
    }

    pub fn status(&mut self, id: u64) -> Result<String> {
        let result = self.call("get_number", json!({"target": {"id": id}, "detail": 0}))?;
        result
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_string)
            .context("get_number response has no status")
    }

    pub fn random_composites(&mut self, digits: u32, count: u32) -> Result<Vec<String>> {
        let result = self.call(
            "download",
            json!({"table": "C", "digits": digits, "count": count, "random": true}),
        )?;
        Ok(serde_json::from_value::<Download>(result)?.numbers)
    }

    pub fn number(&mut self, expr: &str) -> Result<NumberInfo> {
        let result = self.call("get_number", json!({"target": {"expr": expr}, "detail": 0}))?;
        serde_json::from_value(result).context("unexpected get_number response")
    }

    /// The account the token belongs to, or `None` when running anonymously.
    pub fn whoami(&mut self) -> Result<Option<Account>> {
        let Some(token) = self.token.clone() else {
            return Ok(None);
        };
        let result = self.call("whoami", json!({"session": token}))?;
        Ok(Some(serde_json::from_value(result).context("unexpected whoami response")?))
    }

    /// The smallest PRPs from `digits` digits up that have no certificate yet,
    /// with their values.
    pub fn uncertified_prps(&mut self, digits: u64, count: u32) -> Result<Vec<UncertifiedPrp>> {
        let result = self.call("primo_batch", json!({"digits": digits, "count": count}))?;
        Ok(serde_json::from_value::<PrimoBatch>(result).context("unexpected primo_batch response")?.numbers)
    }

    /// Uploads a primality certificate; factordb reads which number it proves
    /// from the text and credits the token's account. Returns the response,
    /// which factordb documents only as `{ ok, ... }`.
    pub fn upload_certificate(&mut self, text: &str) -> Result<Value> {
        let response = self.call("upload_certificate", json!({"data": text}))?;
        if response.get("ok").and_then(Value::as_bool) != Some(true) {
            bail!("factordb did not accept the certificate: {response}");
        }
        Ok(response)
    }

    /// Status-C numbers of exactly `digits` digits, `limit` of them from
    /// `offset` in factordb's order (by id). Each comes with its id and
    /// value, so nothing more needs looking up before it is factored.
    pub fn composites(&mut self, digits: u32, offset: u64, limit: u32) -> Result<Vec<Listed>> {
        let result = self.call(
            "list_by_type",
            json!({"table": "C", "min_digits": digits, "max_digits": digits, "offset": offset, "limit": limit}),
        )?;
        Ok(serde_json::from_value::<ListPage>(result).context("unexpected list_by_type response")?.rows)
    }

    /// How many status-C numbers factordb holds at each length in the range.
    pub fn composite_counts(&mut self, min_digits: u32, max_digits: u32) -> Result<BTreeMap<u32, u64>> {
        let result =
            self.call("digit_distribution", json!({"table": "C", "min_digits": min_digits, "max_digits": max_digits}))?;
        let rows = serde_json::from_value::<DigitRows>(result).context("unexpected digit_distribution response")?;
        Ok(rows
            .rows
            .into_iter()
            .filter(|r| (min_digits..=max_digits).contains(&r.a))
            .map(|r| (r.a, r.c.max(0) as u64))
            .collect())
    }

    /// The current status of each number, in one request.
    pub fn statuses(&mut self, ids: &[u64]) -> Result<Vec<Result<String>>> {
        let params = ids.iter().map(|id| json!({"target": {"id": id}, "detail": 0})).collect();
        Ok(self
            .call_batch("get_number", params)?
            .into_iter()
            .map(|r| {
                r.and_then(|v| v.get("status").and_then(Value::as_str).map(str::to_string).context("get_number response has no status"))
            })
            .collect())
    }

    /// Reports several numbers' factors in one request. Each report succeeds
    /// or fails on its own.
    pub fn report_many(&mut self, reports: &[(u64, Vec<String>)]) -> Result<Vec<Result<Reported>>> {
        let credit = self.has_token();
        let params = reports
            .iter()
            .map(|(id, factors)| json!({"target": {"id": id}, "factors": factors, "credit": credit}))
            .collect();
        let results = self.call_batch("report_factors", params)?;
        Ok(results
            .into_iter()
            .map(|r| {
                let response = r?;
                self.reports += 1;
                self.created_by_reports +=
                    response.get("created_ids").and_then(Value::as_array).map_or(0, |ids| ids.len() as u64);
                let status = response.get("status").and_then(Value::as_str).unwrap_or_default().to_string();
                Ok(Reported { credited: credited_count(&response), status })
            })
            .collect())
    }

    /// Returns how many of the factors factordb credited to the account.
    pub fn report(&mut self, id: u64, factors: &[String]) -> Result<u64> {
        let credit = self.has_token();
        let response = self.call(
            "report_factors",
            json!({"target": {"id": id}, "factors": factors, "credit": credit}),
        )?;
        self.reports += 1;
        self.created_by_reports += response.get("created_ids").and_then(Value::as_array).map_or(0, |ids| ids.len() as u64);
        Ok(credited_count(&response))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_server_errors_and_405_only() {
        for status in [StatusCode::METHOD_NOT_ALLOWED, StatusCode::BAD_GATEWAY, StatusCode::SERVICE_UNAVAILABLE] {
            assert!(transient_status(status), "{status}");
        }
        for status in [StatusCode::BAD_REQUEST, StatusCode::FORBIDDEN, StatusCode::NOT_FOUND, StatusCode::TOO_MANY_REQUESTS] {
            assert!(!transient_status(status), "{status}");
        }
    }

    #[test]
    fn parses_the_resources_header() {
        let usage = Usage::from_header("ids=2, time_ms=13, bytes=345, bg_ms=0");
        assert_eq!(usage, Usage { requests: 1, ids: 2, time_ms: 13, bytes: 345, bg_ms: 0 });
        // Unknown fields, junk and missing fields are tolerated.
        let odd = Usage::from_header("time_ms=7,new=3, ids=x ,garbage");
        assert_eq!(odd, Usage { requests: 1, time_ms: 7, ..Usage::default() });
        let mut total = usage;
        total.add(odd);
        assert_eq!((total.requests, total.time_ms, total.ids), (2, 20, 2));
    }

    #[test]
    fn retries_back_off_to_the_cap() {
        let max = Duration::from_secs(15 * 60);
        let mut wait = FIRST_RETRY;
        let mut minutes = vec![];
        for _ in 0..7 {
            minutes.push(wait.as_secs() / 60);
            wait = next_retry(wait, max);
        }
        assert_eq!(minutes, [1, 2, 4, 8, 15, 15, 15]);
    }

    #[test]
    fn only_transport_failures_are_transient() {
        assert!(!is_transient(&anyhow::anyhow!("factordb rejected report_factors: bad id")));
        assert!(!is_transient(&RateLimited { method: "download".into() }.into()));
        let stop: anyhow::Error = QuotaStop { budget: "processing time", fraction: 0.9, reset_secs: 61 }.into();
        assert!(!is_transient(&stop));
        assert_eq!(stop.to_string(), "factordb processing time budget is 90% used; stopping until it resets in 2 min");
        // A refused connection, with context on top as `call` adds it.
        let refused = Http::new().get("http://127.0.0.1:1/").send().context("download request failed").unwrap_err();
        assert!(is_transient(&refused));
    }

    #[test]
    fn parses_quota_status() {
        let quota: Quota = serde_json::from_str(
            r#"{"bypass":false,"bytes_cap":1073741824,"bytes_used":321559,"check_cap_ms":600000,
                "check_used_ms":0,"enabled":true,"ids_cap":5000,"ids_used":0,"reset_secs":1094,
                "wall_cap_ms":800000,"wall_used_ms":555}"#,
        )
        .unwrap();
        assert_eq!(quota.reset_secs, 1094);
        let (name, fraction) = quota.tightest();
        assert_eq!(name, "processing time");
        assert!((fraction - 555.0 / 800_000.0).abs() < 1e-12);
    }

    #[test]
    fn parses_get_number() {
        let info: NumberInfo = serde_json::from_str(
            r#"{"created":"2026-12-02","decimal_omitted":false,"digits":70,
                "id":{"fid":1100000015246748833,"kind":"stored"},"perfect_power":false,
                "preview":"85965","status":"C","term":"8596550154563611631757617135724214217128331373499201367563359650408537"}"#,
        )
        .unwrap();
        assert_eq!(info.id(), 1_100_000_015_246_748_833);
        assert_eq!(info.status, "C");
        assert_eq!(info.digits, 70);
        assert!(!info.decimal_omitted);
    }

    #[test]
    fn credited_is_a_count_or_boolean() {
        assert_eq!(credited_count(&json!({"credited": 0, "status": "FF"})), 0);
        assert_eq!(credited_count(&json!({"credited": 2})), 2);
        assert_eq!(credited_count(&json!({"credited": true})), 1);
        assert_eq!(credited_count(&json!({"status": "FF"})), 0);
    }

    #[test]
    fn parses_whoami() {
        let account: Account =
            serde_json::from_str(r#"{"found":true,"uid":7,"login":"nick","fullname":"N","perm":1}"#)
                .unwrap();
        assert!(account.found);
        assert_eq!(account.login.as_deref(), Some("nick"));
        let missing: Account = serde_json::from_str(r#"{"found":false}"#).unwrap();
        assert!(!missing.found);
    }

    #[test]
    fn parses_primality_responses() {
        let rows: Rows<PrpCandidate> = serde_json::from_str(
            r#"{"has_more":true,"rows":[{"comb":10000,"digits":100364,"fid":1100000015257135673,
                "nm1":10000,"np1":4,"preview":"163","ready":5,"tail":"249","term":"2^333355*3^28+1"}]}"#,
        )
        .unwrap();
        assert_eq!(rows.rows[0].fid, 1_100_000_015_257_135_673);
        assert_eq!(rows.rows[0].ready, 5);

        let progress: ProofProgress = serde_json::from_str(
            r#"{"check_enabled":true,"check_remaining_ms":600000,"combined":{"completeness":1.0,"provable":true},
                "digits":100364,"est_ms":4035033,"fid":"1100000015257135673","queued":false,"will_queue":true}"#,
        )
        .unwrap();
        assert_eq!(progress.est_ms, 4_035_033);
        assert_eq!(progress.check_remaining_ms, 600_000);

        let listed: Rows<Listed> = serde_json::from_str(
            r#"{"has_more":true,"rows":[{"digits":2075,"fid":1100000015269962246,"preview":"38","tail":"33","term":""}]}"#,
        )
        .unwrap();
        assert_eq!(listed.rows[0].digits, 2075);

        let info: PrpTestInfo = serde_json::from_str(
            r#"{"check_enabled":true,"check_remaining_ms":600000,"digits":2075,"est_ms":301,
                "fid":"1100000015269962246","queued":false,"status":"CF","testable":false,"will_queue":false}"#,
        )
        .unwrap();
        assert!(!info.testable);
        assert_eq!(info.status, "CF");
    }

    #[test]
    fn parses_listings_and_counts() {
        let page: ListPage = serde_json::from_str(
            r#"{"has_more":true,"rows":[{"digits":20,"fid":1100000015370564904,"preview":"23945668699014818827","tail":"","term":""}]}"#,
        )
        .unwrap();
        assert_eq!(page.rows[0].fid, 1_100_000_015_370_564_904);
        assert_eq!(page.rows[0].preview, "23945668699014818827");
        assert!(page.rows[0].term.is_empty());

        // A negative count, as factordb has returned, parses and counts as 0.
        let counts: DigitRows =
            serde_json::from_str(r#"{"rows":[{"a":20,"c":599,"p":0},{"a":21,"c":-3},{"a":22}]}"#).unwrap();
        let c: Vec<(u32, i64)> = counts.rows.iter().map(|r| (r.a, r.c)).collect();
        assert_eq!(c, [(20, 599), (21, -3), (22, 0)]);
    }

    #[test]
    fn parses_download() {
        let d: Download =
            serde_json::from_str(r#"{"count":2,"numbers":["8596550154","5463491826"]}"#).unwrap();
        assert_eq!(d.numbers, vec!["8596550154", "5463491826"]);
    }
}
