//! One thread talks to factordb; the others only factor.
//!
//! factordb's rate limit is per address, so every request goes through the
//! single API thread that owns the [`Client`]: requests can never overlap, and
//! a 429 stops the whole run in one place. Factoring threads block on a bounded
//! queue and send what they find back on a second channel, which the API
//! thread drains between requests.

use std::collections::HashSet;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crossbeam_channel::{bounded, unbounded, Receiver, RecvTimeoutError, Sender, TrySendError};
use num_bigint::BigUint;

use crate::client::Client;
use crate::ecm::Factorization;
use crate::state::{now, CrossCheck, Outcome, Record, State, Verdict};

/// Factors a number as far as it can before the deadline.
pub type Engine = Arc<dyn Fn(&BigUint, Instant) -> Result<Found> + Send + Sync>;

/// What an engine found, and its cross-check if this number was sampled.
pub struct Found {
    pub factorization: Factorization,
    pub check: Option<CrossCheck>,
}

/// How long the API thread waits on a result while the queue is full, before
/// checking again whether there is room.
const FULL_QUEUE_WAIT: Duration = Duration::from_millis(500);

pub struct Settings {
    pub threads: usize,
    pub timeout_secs: u64,
    pub digits_min: u32,
    pub digits_max: u32,
    pub batch: u32,
    pub max_quota: f64,
    pub dry_run: bool,
    /// Recorded with each result, so a number one engine gave up on is still
    /// tried by another.
    pub engine_name: &'static str,
}

pub enum Source {
    One(String),
    Random { limit: Option<u64> },
}

struct Job {
    id: u64,
    n: BigUint,
    term: String,
    digits: u32,
    status: String,
}

struct Done {
    job: Job,
    result: Result<Found>,
    seconds: f64,
}

pub struct Pipeline {
    client: Client,
    state: State,
    settings: Settings,
    exhausted: HashSet<u64>,
    in_flight: HashSet<u64>,
}

impl Pipeline {
    pub fn new(client: Client, state: State, settings: Settings) -> Result<Self> {
        let exhausted = state.exhausted(settings.timeout_secs, settings.engine_name)?;
        Ok(Self { client, state, settings, exhausted, in_flight: HashSet::new() })
    }

    pub fn run(mut self, source: Source, engine: Engine) -> Result<()> {
        let threads = self.settings.threads.max(1);
        let timeout = Duration::from_secs(self.settings.timeout_secs);
        // Room for one waiting job per thread keeps every thread busy without
        // holding numbers that may be factored by someone else in the meantime.
        let (work_tx, work_rx) = bounded::<Job>(threads);
        let (done_tx, done_rx) = unbounded::<Done>();

        let handles: Vec<_> = (0..threads)
            .map(|i| {
                let work_rx = work_rx.clone();
                let done_tx = done_tx.clone();
                let engine = Arc::clone(&engine);
                thread::Builder::new()
                    .name(format!("factor-{i}"))
                    .spawn(move || {
                        for job in work_rx {
                            let start = Instant::now();
                            let result = engine(&job.n, start + timeout);
                            let seconds = start.elapsed().as_secs_f64();
                            if done_tx.send(Done { job, result, seconds }).is_err() {
                                break;
                            }
                        }
                    })
                    .expect("spawning a thread")
            })
            .collect();
        drop(work_rx);
        drop(done_tx);

        let fed = self.feed(source, &work_tx, &done_rx);
        // Closing the queue lets each thread exit after its current number.
        drop(work_tx);
        let drained = match fed {
            Ok(()) => done_rx.iter().try_for_each(|done| self.finish(done)),
            Err(e) => {
                if !self.in_flight.is_empty() {
                    eprintln!("waiting for {} running numbers to stop", self.in_flight.len());
                }
                Err(e)
            }
        };
        for handle in handles {
            let _ = handle.join();
        }
        drained
    }

    fn feed(&mut self, source: Source, work_tx: &Sender<Job>, done_rx: &Receiver<Done>) -> Result<()> {
        match source {
            Source::One(expr) => {
                if let Some(job) = self.prepare(&expr, false)? {
                    self.dispatch(job, work_tx, done_rx)?;
                }
                Ok(())
            }
            Source::Random { limit } => self.feed_random(limit, work_tx, done_rx),
        }
    }

    fn feed_random(&mut self, limit: Option<u64>, work_tx: &Sender<Job>, done_rx: &Receiver<Done>) -> Result<()> {
        let mut digits = self.settings.digits_min;
        let mut dispatched = 0;
        loop {
            self.drain(done_rx)?;
            self.client.ensure_quota(self.settings.max_quota)?;
            let batch = self.client.random_composites(digits, self.settings.batch)?;
            let mut queued_any = false;
            for number in &batch {
                if limit.is_some_and(|limit| dispatched >= limit) {
                    return Ok(());
                }
                if let Some(job) = self.prepare(number, true)? {
                    self.dispatch(job, work_tx, done_rx)?;
                    dispatched += 1;
                    queued_any = true;
                }
            }
            // A random download keeps returning numbers that were already tried
            // or are still running, so a batch with nothing new means this size
            // is finished.
            if !queued_any {
                if digits >= self.settings.digits_max {
                    println!("no composites of {} digits left to work on", self.digits_label());
                    return Ok(());
                }
                digits += 1;
                println!("moving on to {digits}-digit composites");
            }
        }
    }

    fn digits_label(&self) -> String {
        let Settings { digits_min, digits_max, .. } = self.settings;
        if digits_min == digits_max {
            digits_min.to_string()
        } else {
            format!("{digits_min}-{digits_max}")
        }
    }

    /// Queues a job, reporting finished results while the queue is full.
    fn dispatch(&mut self, mut job: Job, work_tx: &Sender<Job>, done_rx: &Receiver<Done>) -> Result<()> {
        self.in_flight.insert(job.id);
        loop {
            match work_tx.try_send(job) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(returned)) => {
                    job = returned;
                    match done_rx.recv_timeout(FULL_QUEUE_WAIT) {
                        Ok(done) => self.finish(done)?,
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => bail!("every factoring thread stopped"),
                    }
                }
                Err(TrySendError::Disconnected(_)) => bail!("every factoring thread stopped"),
            }
        }
    }

    fn drain(&mut self, done_rx: &Receiver<Done>) -> Result<()> {
        while let Ok(done) = done_rx.try_recv() {
            self.finish(done)?;
        }
        Ok(())
    }

    /// Looks the number up and returns a job, or logs why it is skipped.
    fn prepare(&mut self, expr: &str, skip_exhausted: bool) -> Result<Option<Job>> {
        let info = self.client.number(expr)?;
        let id = info.id();
        let skip_reason = if info.status != "C" {
            Some(format!("status is {}, not C", info.status))
        } else if info.decimal_omitted {
            Some("factordb did not return its decimal expansion".to_string())
        } else if self.in_flight.contains(&id) {
            Some("already being factored".to_string())
        } else if skip_exhausted && self.exhausted.contains(&id) {
            Some(format!("already tried for {} s without success", self.settings.timeout_secs))
        } else {
            None
        };
        if let Some(reason) = skip_reason {
            println!("skip  {}: {reason}", label(&info.term, info.digits, id));
            self.state.log(&Record {
                time: now(),
                id: Some(id),
                number: info.term,
                status: info.status,
                outcome: Outcome::Skipped,
                factors: vec![],
                seconds: 0.0,
                timeout_secs: self.settings.timeout_secs,
                reported: false,
                credited: 0,
                engine: Some(self.settings.engine_name.to_string()),
                cross_check: None,
            })?;
            return Ok(None);
        }
        let n = info.term.parse().context("factordb returned a non-decimal term")?;
        Ok(Some(Job { id, n, term: info.term, digits: info.digits, status: info.status }))
    }

    /// Reports, prints and logs one factoring thread's result.
    fn finish(&mut self, done: Done) -> Result<()> {
        let Done { job, result, seconds } = done;
        self.in_flight.remove(&job.id);
        let Found { factorization: result, check } =
            result.with_context(|| format!("factoring id {} failed", job.id))?;
        // The thread's time includes the cross-check, which has its own entry.
        let seconds = seconds - check.as_ref().map_or(0.0, |c| c.seconds);

        let factors: Vec<String> = result.reportable(&job.n).iter().map(ToString::to_string).collect();
        let outcome = if factors.is_empty() {
            Outcome::NoFactor
        } else if result.composites.is_empty() {
            Outcome::FullyFactored
        } else {
            Outcome::PartlyFactored
        };

        let disagreed = check.as_ref().is_some_and(|c| c.verdict == Verdict::Disagreed);
        if let Some(check) = &check {
            let millis = (check.seconds * 1000.0).round() as u64;
            let line = format!(
                "{} {}: rusqsieve alone gave {} in {millis} ms",
                match check.verdict {
                    Verdict::Agreed => "check agreed",
                    Verdict::Inconclusive => "check inconclusive",
                    Verdict::Disagreed => "FLAG  cross-check disagreed, not reporting",
                },
                label(&job.term, job.digits, job.id),
                check.factors.join(" "),
            );
            if disagreed {
                eprintln!("{line}");
            }
            println!("{line}");
        }

        let reported = !factors.is_empty() && !self.settings.dry_run && !disagreed;
        let credited = if reported { self.client.report(job.id, &factors)? } else { 0 };
        if outcome == Outcome::NoFactor {
            self.exhausted.insert(job.id);
        }

        let millis = (seconds * 1000.0).round() as u64;
        let summary = match outcome {
            Outcome::NoFactor => format!("no factor in {millis} ms"),
            _ => format!(
                "{} in {millis} ms: {}{}",
                if outcome == Outcome::FullyFactored { "fully factored" } else { "partly factored" },
                factors.join(" "),
                if disagreed {
                    " (not reported: flagged)".to_string()
                } else if !reported {
                    " (not reported: --dry-run)".to_string()
                } else if self.client.has_token() {
                    format!(" (reported, {credited} credited)")
                } else {
                    " (reported anonymously)".to_string()
                }
            ),
        };
        println!(
            "{:<5} {}: {summary}",
            if factors.is_empty() { "none" } else { "found" },
            label(&job.term, job.digits, job.id)
        );

        self.state.log(&Record {
            time: now(),
            id: Some(job.id),
            number: job.term,
            status: job.status,
            outcome,
            factors,
            seconds,
            timeout_secs: self.settings.timeout_secs,
            reported,
            credited,
            engine: Some(self.settings.engine_name.to_string()),
            cross_check: check,
        })
    }
}

fn label(term: &str, digits: u32, id: u64) -> String {
    let term = if term.len() <= 20 {
        term.to_string()
    } else {
        format!("{}...{}", &term[..8], &term[term.len() - 8..])
    };
    format!("{term} ({digits} digits, id {id})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_abbreviate_long_terms() {
        assert_eq!(label("91", 2, 7), "91 (2 digits, id 7)");
        assert_eq!(
            label("1685893296508404504278958026900035216204249557900904371785789603253067", 70, 9),
            "16858932...03253067 (70 digits, id 9)"
        );
    }
}
