mod arith;
mod client;
mod ecm;
mod primality;
mod state;
mod token;

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use num_bigint::BigUint;

use client::{Client, RateLimited};
use state::{now, Outcome, Record, State};

#[derive(Parser)]
#[command(version, about = "Factor composites from factordb.com with GMP-ECM and report the factors found")]
struct Cli {
    #[command(subcommand)]
    mode: Mode,

    /// Seconds of ECM per number before moving on.
    #[arg(long, default_value_t = 60, global = true)]
    timeout: u64,

    /// Digit count of the composites to request, or a range such as 20-59. A range is
    /// worked from its low end up, moving on once a size has nothing left to do.
    #[arg(long, default_value = "70", global = true)]
    digits: DigitRange,

    /// Composites to download per request.
    #[arg(long, default_value_t = 20, global = true)]
    batch: u32,

    /// Stop when any factordb budget is at least this fraction used.
    #[arg(long, default_value_t = 0.8, global = true)]
    max_quota: f64,

    /// Path to the GMP-ECM binary.
    #[arg(long, default_value = "ecm", global = true)]
    ecm: PathBuf,

    /// Where the lockout file and results log live.
    /// Defaults to $XDG_STATE_HOME/factordb or ~/.local/state/factordb.
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,

    /// Factor but do not report anything to factordb.
    #[arg(long, global = true)]
    dry_run: bool,

    /// Run even though factordb refused a request with HTTP 429 within the last hour.
    #[arg(long, global = true)]
    force: bool,

    /// Report without credit. Without this flag the run fails unless a token is found
    /// in $FACTORDB_TOKEN or the macOS Keychain.
    #[arg(long, global = true)]
    anonymous: bool,
}

#[derive(Subcommand)]
enum Mode {
    /// Work on one number, given in decimal or as an expression factordb understands.
    Once { number: String },
    /// Work on this many random composites, then stop.
    Count { count: u64 },
    /// Work on random composites until stopped.
    Forever,
    /// Ask factordb's prover to prove this many PRPs that an N-1, N+1 or combined test can settle.
    Prove {
        count: u64,
        /// Skip PRPs larger than this; big proofs exhaust the 600 s background budget.
        #[arg(long, default_value_t = 5000)]
        max_digits: u64,
    },
    /// Have factordb run its probable-prime test on this many untested (U) numbers.
    Unknown {
        count: u64,
        #[arg(long, default_value_t = 20000)]
        max_digits: u64,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e.is::<RateLimited>() => {
            eprintln!("error: {e}. Further runs are blocked for an hour; pass --force to override.");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> Result<()> {
    let state = State::open(match &cli.state_dir {
        Some(dir) => dir.clone(),
        None => State::default_dir()?,
    })?;

    if let Some((secs, reason)) = state.lockout_remaining(now())? {
        if cli.force {
            eprintln!("warning: ignoring the lockout from {reason} because of --force");
        } else {
            bail!(
                "factordb refused a request ({reason}); runs are blocked for another {} min. \
                 Pass --force to override, or delete {}",
                secs.div_ceil(60),
                state.dir().join("lockout.json").display()
            );
        }
    }

    let token = if cli.anonymous {
        eprintln!("reporting anonymously (--anonymous)");
        None
    } else {
        match token::find()? {
            Some((token, source)) => {
                eprintln!("using the factordb token from {source}");
                Some(token)
            }
            // A dry run reports nothing, so there is no credit to lose.
            None if cli.dry_run => None,
            None => bail!(token::missing_message()),
        }
    };
    let mut worker = Worker {
        client: Client::new(state.clone(), token)?,
        exhausted: state.exhausted(cli.timeout)?,
        state,
        cli,
    };
    // Checked up front because a report's `credited` count is 0 for most finds
    // (see the README), so it cannot reveal a token factordb does not recognise.
    if let Some(account) = worker.client.whoami()? {
        if !account.found {
            bail!("factordb did not recognise the token; fix it, or pass --anonymous");
        }
        eprintln!(
            "reporting as factordb user {}",
            account.login.as_deref().unwrap_or("(no login name returned)")
        );
    }
    worker.check_quota()?;

    match &cli.mode {
        Mode::Once { number } => {
            worker.work(number, false)?;
        }
        Mode::Count { count } => worker.run_random(Some(*count))?,
        Mode::Forever => worker.run_random(None)?,
        Mode::Prove { count, max_digits } => {
            primality::prove(&mut worker.client, &worker.state, *count, *max_digits, cli.max_quota)?
        }
        Mode::Unknown { count, max_digits } => {
            primality::test_unknown(&mut worker.client, &worker.state, *count, *max_digits, cli.max_quota)?
        }
    }
    Ok(())
}

struct Worker<'a> {
    client: Client,
    state: State,
    exhausted: HashSet<u64>,
    cli: &'a Cli,
}

impl Worker<'_> {
    fn check_quota(&mut self) -> Result<()> {
        self.client.ensure_quota(self.cli.max_quota)
    }

    fn run_random(&mut self, limit: Option<u64>) -> Result<()> {
        let DigitRange { min, max } = self.cli.digits;
        let mut digits = min;
        let mut done = 0;
        loop {
            self.check_quota()?;
            let batch = self.client.random_composites(digits, self.cli.batch)?;
            let mut worked = false;
            for number in &batch {
                if limit.is_some_and(|limit| done >= limit) {
                    return Ok(());
                }
                if self.work(number, true)? {
                    done += 1;
                    worked = true;
                }
            }
            // A random download keeps returning numbers ECM already gave up on,
            // so a batch with nothing left to try means this size is finished.
            if !worked {
                if digits >= max {
                    println!("no composites of {} digits left to work on", self.cli.digits);
                    return Ok(());
                }
                digits += 1;
                println!("moving on to {digits}-digit composites");
            }
        }
    }

    /// Returns whether ECM ran, so skipped numbers do not count towards `count`.
    fn work(&mut self, expr: &str, skip_exhausted: bool) -> Result<bool> {
        let info = self.client.number(expr)?;
        let id = info.id();
        let label = format!("{} ({} digits, id {id})", abbreviate(&info.term), info.digits);

        let skip_reason = if info.status != "C" {
            Some(format!("status is {}, not C", info.status))
        } else if info.decimal_omitted {
            Some("factordb did not return its decimal expansion".to_string())
        } else if skip_exhausted && self.exhausted.contains(&id) {
            Some(format!("ECM already ran {} s on it without success", self.cli.timeout))
        } else {
            None
        };
        if let Some(reason) = skip_reason {
            println!("skip  {label}: {reason}");
            self.state.log(&Record {
                time: now(),
                id: Some(id),
                number: info.term,
                status: info.status,
                outcome: Outcome::Skipped,
                factors: vec![],
                seconds: 0.0,
                timeout_secs: self.cli.timeout,
                reported: false,
                credited: 0,
            })?;
            return Ok(false);
        }

        let n: BigUint = info.term.parse().context("factordb returned a non-decimal term")?;
        let start = Instant::now();
        let result = ecm::factor(&self.cli.ecm, &n, start + Duration::from_secs(self.cli.timeout))?;
        let seconds = start.elapsed().as_secs_f64();

        let factors: Vec<String> = result.reportable(&n).iter().map(ToString::to_string).collect();
        let outcome = if factors.is_empty() {
            Outcome::NoFactor
        } else if result.composites.is_empty() {
            Outcome::FullyFactored
        } else {
            Outcome::PartlyFactored
        };

        let reported = !factors.is_empty() && !self.cli.dry_run;
        let credited = if reported { self.client.report(id, &factors)? } else { 0 };
        if outcome == Outcome::NoFactor {
            self.exhausted.insert(id);
        }

        let millis = (seconds * 1000.0).round() as u64;
        let summary = match outcome {
            Outcome::NoFactor => format!("no factor in {millis} ms"),
            _ => format!(
                "{} in {millis} ms: {}{}",
                if outcome == Outcome::FullyFactored { "fully factored" } else { "partly factored" },
                factors.join(" "),
                if !reported {
                    " (not reported: --dry-run)".to_string()
                } else if self.client.has_token() {
                    format!(" (reported, {credited} credited)")
                } else {
                    " (reported anonymously)".to_string()
                }
            ),
        };
        println!("{:<5} {label}: {summary}", if factors.is_empty() { "none" } else { "found" });

        self.state.log(&Record {
            time: now(),
            id: Some(id),
            number: info.term,
            status: info.status,
            outcome,
            factors,
            seconds,
            timeout_secs: self.cli.timeout,
            reported,
            credited,
        })?;
        Ok(true)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DigitRange {
    min: u32,
    max: u32,
}

impl std::str::FromStr for DigitRange {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let parse = |part: &str| {
            part.trim()
                .parse::<u32>()
                .map_err(|_| format!("{part:?} is not a digit count"))
        };
        let (min, max) = match s.split_once('-') {
            Some((low, high)) => (parse(low)?, parse(high)?),
            None => {
                let n = parse(s)?;
                (n, n)
            }
        };
        if min == 0 || min > max {
            return Err(format!("{s:?} is not a valid range; use a count like 70 or a range like 20-59"));
        }
        Ok(Self { min, max })
    }
}

impl std::fmt::Display for DigitRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.min == self.max {
            write!(f, "{}", self.min)
        } else {
            write!(f, "{}-{}", self.min, self.max)
        }
    }
}

fn abbreviate(term: &str) -> String {
    if term.len() <= 20 {
        term.to_string()
    } else {
        format!("{}...{}", &term[..8], &term[term.len() - 8..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_digit_ranges() {
        assert_eq!("70".parse(), Ok(DigitRange { min: 70, max: 70 }));
        assert_eq!("20-59".parse(), Ok(DigitRange { min: 20, max: 59 }));
        assert_eq!(" 20 - 59 ".trim().parse(), Ok(DigitRange { min: 20, max: 59 }));
        assert!("59-20".parse::<DigitRange>().is_err());
        assert!("0".parse::<DigitRange>().is_err());
        assert!("abc".parse::<DigitRange>().is_err());
        assert_eq!(DigitRange { min: 20, max: 59 }.to_string(), "20-59");
        assert_eq!(DigitRange { min: 70, max: 70 }.to_string(), "70");
    }
}
