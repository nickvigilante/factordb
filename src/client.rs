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

pub struct Client {
    http: Http,
    state: State,
    token: Option<String>,
    last_request: Option<Instant>,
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
        Ok(Self { http, state, token, last_request: None })
    }

    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        if let Some(last) = self.last_request {
            thread::sleep(MIN_INTERVAL.saturating_sub(last.elapsed()));
        }
        let mut request = self
            .http
            .post(RPC_URL)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}));
        if let Some(token) = &self.token {
            request = request.header("X-Fdb-User-Token", token);
        }
        let response = request.send();
        self.last_request = Some(Instant::now());
        let response = response.with_context(|| format!("{method} request failed"))?;

        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            self.state.record_lockout(now(), &format!("HTTP 429 on {method}"))?;
            return Err(RateLimited { method: method.to_string() }.into());
        }
        let body: Value = response
            .error_for_status()
            .with_context(|| format!("{method} request failed"))?
            .json()
            .with_context(|| format!("{method} returned invalid JSON"))?;

        // JSON-RPC errors arrive with HTTP 200, so the status code alone says nothing.
        if let Some(error) = body.get("error") {
            bail!("factordb rejected {method}: {error}");
        }
        body.get("result")
            .cloned()
            .with_context(|| format!("{method} response has no result"))
    }

    pub fn quota(&mut self) -> Result<Quota> {
        Ok(serde_json::from_value(self.call("quota_status", json!({}))?)?)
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

    pub fn report(&mut self, id: u64, factors: &[String]) -> Result<Value> {
        let credit = self.has_token();
        self.call(
            "report_factors",
            json!({"target": {"id": id}, "factors": factors, "credit": credit}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn parses_download() {
        let d: Download =
            serde_json::from_str(r#"{"count":2,"numbers":["8596550154","5463491826"]}"#).unwrap();
        assert_eq!(d.numbers, vec!["8596550154", "5463491826"]);
    }
}
