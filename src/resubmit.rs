//! Reports factors that were found but never sent to factordb.
//!
//! The worker records a result before reporting it, so a run stopped in
//! between (a 429, a crash, a restarted pod), or one made with --dry-run,
//! leaves rows with status `factored`. This sends them, oldest first, through
//! the same rate-limited client as a normal run.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;

use crate::client::Client;
use crate::db::Db;

/// Rows newer than this may still be reported by a worker that is running now.
const MIN_AGE: Duration = Duration::from_secs(5 * 60);

/// Reports between quota checks; each check is one API call.
const QUOTA_EVERY: usize = 50;

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub fn run(client: &mut Client, db: &mut Db, limit: u64, max_quota: f64, dry_run: bool) -> Result<()> {
    let rows = db.unreported(now_ms().saturating_sub(MIN_AGE.as_millis() as u64), limit)?;
    if rows.is_empty() {
        eprintln!("nothing to resubmit: no factored numbers older than {} min", MIN_AGE.as_secs() / 60);
        return Ok(());
    }
    match rows.len() {
        1 => eprintln!("1 factored number was never reported"),
        n => eprintln!("{n} factored numbers were never reported"),
    }
    let mut credited_total = 0;
    for (i, row) in rows.iter().enumerate() {
        let factors = row.factors.join(" ");
        if dry_run {
            println!("would report id {}: {factors}", row.id);
            continue;
        }
        if i > 0 && i % QUOTA_EVERY == 0 {
            client.ensure_quota(max_quota)?;
        }
        let credited = client.report(row.id, &row.factors)?;
        db.mark_submitted(row.id, credited, now_ms())?;
        credited_total += credited;
        let credit = if client.has_token() { format!("{credited} credited") } else { "anonymously".to_string() };
        println!("reported id {}: {factors} ({credit})", row.id);
    }
    if dry_run {
        eprintln!("--dry-run: reported nothing");
    } else {
        eprintln!("reported {} of them, {credited_total} factors credited", rows.len());
        if let Some(summary) = client.usage_summary() {
            eprintln!("{summary}");
        }
    }
    Ok(())
}
