mod arith;
mod bench;
mod client;
mod db;
mod ecm;
mod hybrid;
mod pipeline;
mod primality;
mod siqs;
mod state;
mod token;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use client::{Client, RateLimited};
use hybrid::Method;
use pipeline::{Engine, Pipeline, Settings, Source};
use state::{now, State};

#[derive(Parser)]
#[command(
    version,
    about = "Factor composites from factordb.com with GMP-ECM and a quadratic sieve, and report the factors found"
)]
struct Cli {
    #[command(subcommand)]
    mode: Mode,

    /// Seconds per number, ECM and sieve together, before moving on.
    #[arg(long, default_value_t = 60, global = true)]
    timeout: u64,

    /// How to factor: a short GMP-ECM pass then the sieve, or rusqsieve alone,
    /// which needs no external program. `bench` compares them.
    #[arg(long, value_enum, default_value_t = Method::Hybrid, global = true)]
    engine: Method,

    /// Seconds of GMP-ECM per number before the sieve takes over, with
    /// --engine hybrid. ECM finds the common small factors quickly; the sieve
    /// finishes balanced numbers.
    #[arg(long, default_value_t = 5.0, global = true)]
    ecm_secs: f64,

    /// Factor one number in this many again with the other engine and flag any
    /// disagreement, as a check on both. 0 turns the check off, and with
    /// --engine rusqsieve also removes the need for GMP-ECM.
    #[arg(long, default_value_t = 20, global = true)]
    cross_check: u64,

    /// Numbers to factor at the same time, each on its own thread. Only one thread
    /// talks to factordb, so more threads do not mean more requests at once.
    #[arg(long, default_value_t = 1, global = true)]
    threads: usize,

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

    /// Where the lockout file and the results database live.
    /// Defaults to $XDG_STATE_HOME/factordb or ~/.local/state/factordb.
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,

    /// Size limit for the results database, in megabytes. Old rows are deleted
    /// early to stay under it, and the run stops if that is not enough.
    #[arg(long, default_value_t = 256, global = true)]
    max_db_mb: u64,

    /// Hours to keep submitted and cancelled numbers in the database.
    #[arg(long, default_value_t = 24.0, global = true)]
    retain_hours: f64,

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
    /// Time the factoring methods on the same composites, reporting nothing.
    /// Uses --threads, --timeout, --digits and --ecm-secs like a real run.
    Bench {
        /// Composites to download from factordb, unless --input is given.
        #[arg(default_value_t = 30)]
        count: usize,
        /// Read the numbers from this file, one decimal per line, instead of downloading.
        #[arg(long)]
        input: Option<PathBuf>,
        /// Save the downloaded numbers here, so other machines can time the same set.
        #[arg(long)]
        save: Option<PathBuf>,
        /// Methods to compare.
        #[arg(long, value_delimiter = ',', default_value = "hybrid,rusqsieve")]
        methods: Vec<Method>,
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

    let new_engine = |method: Method, check_every: u64| {
        hybrid::Hybrid::new(
            method,
            cli.ecm.clone(),
            Duration::from_secs_f64(cli.ecm_secs.max(0.0)),
            check_every,
            Duration::from_secs(cli.timeout),
        )
    };

    // A benchmark reports nothing, so it needs no token.
    if let Mode::Bench { count, input, save, methods } = &cli.mode {
        let numbers = match input {
            Some(path) => bench::load(path)?,
            None => {
                let mut client = Client::new(state.clone(), None)?;
                client.ensure_quota(cli.max_quota)?;
                bench::fetch(&mut client, cli.digits.min, cli.digits.max, *count)?
            }
        };
        if let Some(path) = save {
            bench::save(path, &numbers)?;
            eprintln!("saved the numbers to {}", path.display());
        }
        let engines: Vec<_> = methods.iter().map(|&m| new_engine(m, 0)).collect();
        return bench::run(&numbers, &engines, cli.threads, Duration::from_secs(cli.timeout));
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
    let mut client = Client::new(state.clone(), token)?;
    // Checked up front because a report's `credited` count is 0 for most finds
    // (see the README), so it cannot reveal a token factordb does not recognise.
    if let Some(account) = client.whoami()? {
        if !account.found {
            bail!("factordb did not recognise the token; fix it, or pass --anonymous");
        }
        eprintln!(
            "reporting as factordb user {}",
            account.login.as_deref().unwrap_or("(no login name returned)")
        );
    }
    client.ensure_quota(cli.max_quota)?;

    let source = match &cli.mode {
        Mode::Prove { count, max_digits } => {
            return primality::prove(&mut client, &state, *count, *max_digits, cli.max_quota);
        }
        Mode::Unknown { count, max_digits } => {
            return primality::test_unknown(&mut client, &state, *count, *max_digits, cli.max_quota);
        }
        Mode::Once { number } => Source::One(number.clone()),
        Mode::Count { count } => Source::Random { limit: Some(*count) },
        Mode::Forever => Source::Random { limit: None },
        Mode::Bench { .. } => unreachable!("handled before the token check"),
    };

    let settings = Settings {
        threads: cli.threads,
        timeout_secs: cli.timeout,
        digits_min: cli.digits.min,
        digits_max: cli.digits.max,
        batch: cli.batch,
        max_quota: cli.max_quota,
        dry_run: cli.dry_run,
        engine_name: cli.engine.name(),
        retain: Duration::from_secs_f64(cli.retain_hours.max(0.0) * 3600.0),
    };
    let db = db::Db::open(&state.dir().join("factordb.sqlite"), cli.max_db_mb.max(1) * 1_000_000)?;
    let factorer = new_engine(cli.engine, cli.cross_check);
    let engine: Engine = Arc::new(move |n, deadline| factorer.factor(n, deadline));
    Pipeline::new(client, db, settings)?.run(source, engine)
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
