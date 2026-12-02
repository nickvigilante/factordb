use anyhow::Result;
use serde_json::{json, Value};

use crate::client::Client;
use crate::state::{now, State};

/// No single job may spend more than this share of the background budget
/// left in the window, so one large proof cannot starve the rest.
const MAX_SHARE_OF_REMAINING: u64 = 2;

fn label(fid: u64, digits: u64, term: &str) -> String {
    if term.is_empty() || term.len() > 40 {
        format!("id {fid} ({digits} digits)")
    } else {
        format!("{term} ({digits} digits, id {fid})")
    }
}

fn method_name(response: &Value) -> &'static str {
    match response.get("method").and_then(Value::as_u64) {
        Some(1) => "N-1",
        Some(2) => "N+1",
        Some(3) => "combined",
        Some(4) => "N-1 Konyagin-Pomerance",
        _ => "unknown method",
    }
}

fn is_true(response: &Value, field: &str) -> bool {
    match response.get(field) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_u64().is_some_and(|n| n != 0),
        _ => false,
    }
}

/// Asks factordb's own prover to prove PRPs whose N-1, N+1 or combined test is
/// already possible, skipping any whose estimate would take too much of the
/// background budget.
pub fn prove(client: &mut Client, state: &State, count: u64, max_digits: u64, max_quota: f64) -> Result<()> {
    let candidates = client.prp_candidates(max_digits, 200)?;
    let mut done = 0;
    for c in candidates.into_iter().filter(|c| c.ready != 0) {
        if done >= count {
            break;
        }
        client.ensure_quota(max_quota)?;
        let label = label(c.fid, c.digits, &c.term);
        let progress = client.proof_progress(c.fid)?;
        if progress.queued {
            println!("skip  {label}: a proof is already queued");
            continue;
        }
        if progress.est_ms > progress.check_remaining_ms / MAX_SHARE_OF_REMAINING {
            println!(
                "skip  {label}: estimated {} ms of the {} ms background budget left",
                progress.est_ms, progress.check_remaining_ms
            );
            continue;
        }

        let response = client.prove(c.fid)?;
        let outcome = if is_true(&response, "proved") {
            format!("proved prime by {}", method_name(&response))
        } else if is_true(&response, "queued") {
            format!("queued for the background prover, about {} ms", progress.est_ms)
        } else {
            format!("not proved: {response}")
        };
        println!("prove {label}: {outcome}");
        state.log_event(&json!({
            "time": now(), "mode": "prove", "id": c.fid, "digits": c.digits, "response": response,
        }))?;
        done += 1;
    }
    if done < count {
        println!("only {done} of {count} PRPs could be proved within the limits; try a larger --max-digits");
    }
    Ok(())
}

/// Has factordb run its BPSW test on untested (U) numbers, which settles each
/// as PRP or composite.
pub fn test_unknown(client: &mut Client, state: &State, count: u64, max_digits: u64, max_quota: f64) -> Result<()> {
    let listed = client.unknowns(max_digits, 100)?;
    let mut done = 0;
    for u in listed {
        if done >= count {
            break;
        }
        client.ensure_quota(max_quota)?;
        let label = label(u.fid, u.digits, &u.term);
        let info = client.prp_test_info(u.fid)?;
        if !info.testable || info.queued {
            println!("skip  {label}: status is {}, not testable", info.status);
            continue;
        }
        if info.est_ms > info.check_remaining_ms / MAX_SHARE_OF_REMAINING {
            println!(
                "skip  {label}: estimated {} ms of the {} ms background budget left",
                info.est_ms, info.check_remaining_ms
            );
            continue;
        }

        let response = client.prp_test(u.fid)?;
        let outcome = if is_true(&response, "queued") {
            "queued for testing".to_string()
        } else {
            format!("now {}", client.status(u.fid)?)
        };
        println!("test  {label}: {outcome}");
        state.log_event(&json!({
            "time": now(), "mode": "unknown", "id": u.fid, "digits": u.digits, "response": response,
        }))?;
        done += 1;
    }
    if done < count {
        println!("only {done} of {count} unknown numbers were testable; try a larger --max-digits");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_flags_as_bool_or_number() {
        assert!(is_true(&json!({"proved": true}), "proved"));
        assert!(is_true(&json!({"queued": 1}), "queued"));
        assert!(!is_true(&json!({"queued": 0}), "queued"));
        assert!(!is_true(&json!({}), "proved"));
    }

    #[test]
    fn names_proof_methods() {
        assert_eq!(method_name(&json!({"method": 1})), "N-1");
        assert_eq!(method_name(&json!({"method": 3})), "combined");
        assert_eq!(method_name(&json!({})), "unknown method");
    }

    #[test]
    fn labels_short_terms_only() {
        assert_eq!(label(7, 12, "2^41-1"), "2^41-1 (12 digits, id 7)");
        assert_eq!(label(7, 12, ""), "id 7 (12 digits)");
    }
}
