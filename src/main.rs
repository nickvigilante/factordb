mod arith;
mod bench;
mod certify;
mod client;
mod db;
mod ecm;
mod hybrid;
mod pipeline;
mod primality;
mod queue;
mod resubmit;
mod siqs;
mod state;
mod token;
mod tuning;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use client::{Client, QuotaStop, RateLimited};
use hybrid::Method;
use pipeline::{Engine, Pipeline, Settings, Source};
use state::{now, State};

#[derive(Parser)]
#[command(
    version,
    about = "Factor composites from factordb.com with GMP-ECM and a quadratic sieve, and report the factors found",
    after_help = "Exit status:\n  \
        0  finished\n  \
        1  failed\n  \
        2  factordb answered HTTP 429; runs are blocked for an hour\n  \
        3  stopped because a factordb budget reached --max-quota\n  \
        4  did not start because of an earlier HTTP 429 (see 2)"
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
    /// --engine hybrid, or `auto` for --ecm-fraction of the sieve's predicted
    /// time for a number of that size. ECM finds the common small factors
    /// quickly; the sieve finishes balanced numbers.
    #[arg(long, default_value = "auto", value_parser = parse_ecm_secs, global = true)]
    ecm_secs: EcmSecs,

    /// With --ecm-secs auto, the share of the sieve's predicted time to spend
    /// on ECM first.
    #[arg(long, default_value_t = 0.3, value_parser = parse_fraction, global = true)]
    ecm_fraction: f64,

    /// How many times slower this machine sieves than the one the time model
    /// was fitted on (an Apple M3 Pro), which scales --ecm-secs auto. `auto`
    /// times a test number for about a second at startup; give a number, such
    /// as one an earlier run printed, to skip that.
    #[arg(long, default_value = "auto", value_parser = parse_slowdown, global = true)]
    sieve_slowdown: Slowdown,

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

    /// Composites to list per request. Each comes with its id and value, so
    /// one request queues a whole chunk; the next is fetched when under a
    /// quarter is left. A chunk of 200 is about 20 kB.
    #[arg(long, default_value_t = 200, value_parser = clap::value_parser!(u32).range(1..=1000), global = true)]
    batch: u32,

    /// Reports to send per request, as one JSON-RPC batch; 1 sends each on its
    /// own. Waiting reports also go out every 5 seconds. factordb does not say
    /// whether each call in a batch counts against its rate limit, so batching
    /// is opt-in; 5 was tested without a 429.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=100), global = true)]
    report_batch: u32,

    /// Stop when any factordb budget is at least this fraction used.
    #[arg(long, default_value_t = 0.8, global = true)]
    max_quota: f64,

    /// With `forever` or `count`, wait for the budgets to reset at
    /// `--max-quota` instead of stopping, so a run under a scheduler resumes
    /// as soon as the window resets rather than at its next start.
    #[arg(long, global = true)]
    wait_for_quota: bool,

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
    /// Show how big the hardest factor (the second-largest prime) was in the
    /// numbers finished so far, by number size, and the ECM target that would
    /// have been fastest on them.
    Stats,
    /// Report factors found earlier but never sent, such as after a run was
    /// stopped between factoring and reporting, or one made with --dry-run.
    /// With --dry-run, only lists them.
    Resubmit {
        /// Report at most this many numbers, oldest first.
        #[arg(long, default_value_t = u64::MAX, hide_default_value = true)]
        limit: u64,
    },
    /// Prove this many probable primes with an ECPP program and upload the
    /// certificates. factordb proves PRPs under 300 digits itself; the ones
    /// left are picked at random from the smallest without a certificate,
    /// refetched every few numbers, so a large count runs indefinitely.
    /// With --dry-run, certificates are kept in the state directory instead.
    Certify {
        count: u64,
        /// Only PRPs at least this long. Others race for the smallest
        /// uncertified ones: in testing, one at 1369 digits was certified
        /// elsewhere while this was still proving it.
        #[arg(long, default_value_t = 1500)]
        min_digits: u64,
        /// The program that writes certificates.
        #[arg(long, value_enum, default_value_t = certify::Generator::Cm)]
        generator: certify::Generator,
        /// Path to that program; defaults to its usual name on PATH (`ecpp` for CM).
        #[arg(long)]
        program: Option<PathBuf>,
        /// Hours to spend on one number before moving on.
        #[arg(long, default_value_t = 2.0)]
        max_hours: f64,
    },
}

/// A run that did not start because of an earlier HTTP 429.
#[derive(Debug)]
struct LockedOut(String);

impl std::fmt::Display for LockedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LockedOut {}

/// The exit status for a run's result, as listed in `--help`. Stops that
/// were meant (a budget, a lockout) get their own codes, so a supervisor can
/// treat them as success without also hiding real failures.
fn exit_code(result: &Result<()>) -> u8 {
    match result {
        Ok(()) => 0,
        Err(e) if e.is::<RateLimited>() => 2,
        Err(e) if e.is::<QuotaStop>() => 3,
        Err(e) if e.is::<LockedOut>() => 4,
        Err(_) => 1,
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = run(&cli);
    let code = exit_code(&result);
    match (&result, code) {
        (Ok(()), _) => {}
        (Err(e), 2) => eprintln!("error: {e}. Further runs are blocked for an hour; pass --force to override."),
        (Err(e), 3) => eprintln!("{e}"),
        (Err(e), _) => eprintln!("error: {e:#}"),
    }
    ExitCode::from(code)
}

fn run(cli: &Cli) -> Result<()> {
    let state = State::open(match &cli.state_dir {
        Some(dir) => dir.clone(),
        None => State::default_dir()?,
    })?;
    let open_db = || db::Db::open(&state.dir().join("factordb.sqlite"), cli.max_db_mb.max(1) * 1_000_000);

    // Reads only the local database.
    if let Mode::Stats = cli.mode {
        let rows = open_db()?.stats()?;
        let slowdown = if rows.is_empty() { 1.0 } else { sieve_slowdown(cli.sieve_slowdown) };
        print!("{}", stats_report(&rows, slowdown));
        return Ok(());
    }

    if let Some((secs, reason)) = state.lockout_remaining(now())? {
        if cli.force {
            eprintln!("warning: ignoring the lockout from {reason} because of --force");
        } else {
            return Err(LockedOut(format!(
                "factordb refused a request ({reason}); runs are blocked for another {} min. \
                 Pass --force to override, or delete {}",
                secs.div_ceil(60),
                state.dir().join("lockout.json").display()
            ))
            .into());
        }
    }

    // Measured once, before any factoring thread competes for the core.
    let factors_numbers = matches!(cli.mode, Mode::Once { .. } | Mode::Count { .. } | Mode::Forever | Mode::Bench { .. });
    let ecm_time = match cli.ecm_secs {
        EcmSecs::Fixed(secs) => hybrid::EcmTime::Fixed(Duration::from_secs_f64(secs)),
        EcmSecs::Auto => hybrid::EcmTime::Auto {
            fraction: cli.ecm_fraction,
            slowdown: if factors_numbers { sieve_slowdown(cli.sieve_slowdown) } else { 1.0 },
        },
    };
    let new_engine = |method: Method, check_every: u64| {
        hybrid::Hybrid::new(
            method,
            cli.ecm.clone(),
            ecm_time,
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
    // Long-running modes usually run under a supervisor that restarts them on
    // exit, which would resend a failing request straight away; they wait
    // and retry instead. certify also waits out a spent budget rather than
    // stop, before each number and before each upload. Set before whoami, the
    // first request, so an outage at startup is waited out too.
    if matches!(cli.mode, Mode::Forever | Mode::Certify { .. }) {
        client.retry_failures(Duration::from_secs(15 * 60));
    }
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
    // The caps depend on the token, so log them: they bound the run's speed.
    let quota = match cli.mode {
        Mode::Certify { .. } => client.quota()?,
        Mode::Forever | Mode::Count { .. } if cli.wait_for_quota => client.wait_for_quota(cli.max_quota)?,
        _ => client.ensure_quota(cli.max_quota)?,
    };
    eprintln!("quota: {}", quota.describe());

    let source = match &cli.mode {
        Mode::Prove { count, max_digits } => {
            return primality::prove(&mut client, &state, *count, *max_digits, cli.max_quota);
        }
        Mode::Unknown { count, max_digits } => {
            return primality::test_unknown(&mut client, &state, *count, *max_digits, cli.max_quota);
        }
        Mode::Resubmit { limit } => {
            return resubmit::run(&mut client, &mut open_db()?, *limit, cli.max_quota, cli.dry_run);
        }
        Mode::Certify { count, min_digits, generator, program, max_hours } => {
            if !(max_hours.is_finite() && *max_hours > 0.0 && *max_hours <= 24.0 * 365.0) {
                bail!("--max-hours must be above 0 and at most a year");
            }
            let settings = certify::Settings {
                count: *count,
                min_digits: *min_digits,
                generator: *generator,
                program: program.clone().unwrap_or_else(|| generator.default_program().into()),
                timeout: Duration::from_secs_f64(max_hours * 3600.0),
                work_dir: state.dir().join("certify"),
                max_quota: cli.max_quota,
                dry_run: cli.dry_run,
            };
            return certify::run(&mut client, &settings);
        }
        Mode::Once { number } => Source::One(number.clone()),
        Mode::Count { count } => Source::Random { limit: Some(*count) },
        Mode::Forever => Source::Random { limit: None },
        Mode::Bench { .. } | Mode::Stats => unreachable!("handled before the token check"),
    };

    let settings = Settings {
        threads: cli.threads,
        timeout_secs: cli.timeout,
        digits_min: cli.digits.min,
        digits_max: cli.digits.max,
        batch: cli.batch,
        report_batch: cli.report_batch as usize,
        max_quota: cli.max_quota,
        wait_for_quota: cli.wait_for_quota,
        dry_run: cli.dry_run,
        engine_name: cli.engine.name(),
        retain: Duration::from_secs_f64(cli.retain_hours.max(0.0) * 3600.0),
    };
    let db = open_db()?;
    let factorer = new_engine(cli.engine, cli.cross_check);
    let engine: Engine = Arc::new(move |n, deadline| factorer.factor(n, deadline));
    Pipeline::new(client, db, settings)?.run(source, engine)
}

fn parse_fraction(s: &str) -> std::result::Result<f64, String> {
    match s.parse::<f64>() {
        Ok(f) if (0.0..=10.0).contains(&f) => Ok(f),
        _ => Err(format!("{s:?} is not a share between 0 and 10")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Slowdown {
    Auto,
    Fixed(f64),
}

fn parse_slowdown(s: &str) -> std::result::Result<Slowdown, String> {
    if s.eq_ignore_ascii_case("auto") {
        return Ok(Slowdown::Auto);
    }
    match s.parse::<f64>() {
        Ok(x) if (0.1..=20.0).contains(&x) => Ok(Slowdown::Fixed(x)),
        _ => Err(format!("{s:?} is neither `auto` nor a slowdown between 0.1 and 20")),
    }
}

/// The given slowdown, or one measured now. Falls back to 1 if the
/// measurement fails, since a wrong ECM time only costs speed.
fn sieve_slowdown(setting: Slowdown) -> f64 {
    match setting {
        Slowdown::Fixed(x) => x,
        Slowdown::Auto => match tuning::measure_slowdown() {
            Some(x) => {
                eprintln!("calibrated: the sieve takes {x:.2}x the reference machine's time (--sieve-slowdown {x:.2})");
                x
            }
            None => {
                eprintln!("warning: sieve calibration failed; assuming the reference speed");
                1.0
            }
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum EcmSecs {
    Auto,
    Fixed(f64),
}

fn parse_ecm_secs(s: &str) -> std::result::Result<EcmSecs, String> {
    if s.eq_ignore_ascii_case("auto") {
        return Ok(EcmSecs::Auto);
    }
    match s.parse::<f64>() {
        // Capped at a year so the Duration conversion cannot panic.
        Ok(secs) if (0.0..=31_536_000.0).contains(&secs) => Ok(EcmSecs::Fixed(secs)),
        _ => Err(format!("{s:?} is neither `auto` nor a number of seconds")),
    }
}

/// One line per engine and number size: the share of numbers whose hardest
/// factor fell in each size band, and the ECM target that would have been fastest.
fn stats_report(rows: &[db::StatRow], slowdown: f64) -> String {
    use std::collections::BTreeMap;
    if rows.is_empty() {
        return "no results recorded yet\n".to_string();
    }
    let mut groups: BTreeMap<(&str, u32), Vec<tuning::FactorClass>> = BTreeMap::new();
    for row in rows {
        groups.entry((&row.engine, row.digits)).or_default().push(tuning::FactorClass {
            hardest_digits: row.hardest_digits,
            count: row.count,
            mean_secs: row.seconds / row.count.max(1) as f64,
        });
    }
    let bands: [(&str, u32, u32); 6] = [
        ("<=10", 1, 10),
        ("11-15", 11, 15),
        ("16-20", 16, 20),
        ("21-25", 21, 25),
        ("26-30", 26, 30),
        (">30", 31, u32::MAX),
    ];
    let mut out = format!("{:<9} {:>6} {:>6}", "engine", "digits", "count");
    for (name, _, _) in bands {
        out += &format!(" {name:>6}");
    }
    out += &format!(" {:>6} {:>8} {:>15}\n", "none", "mean s", "best ECM target");
    for ((engine, digits), classes) in &groups {
        let total: u64 = classes.iter().map(|c| c.count).sum();
        let share = |lo: u32, hi: u32| {
            let n: u64 = classes
                .iter()
                .filter(|c| c.hardest_digits >= lo && c.hardest_digits <= hi)
                .map(|c| c.count)
                .sum();
            format!("{:.0}%", 100.0 * n as f64 / total as f64)
        };
        let mean = classes.iter().map(|c| c.mean_secs * c.count as f64).sum::<f64>() / total as f64;
        let best = match tuning::best_target(*digits, classes, slowdown) {
            Some((0, secs)) => format!("none ({secs:.1} s)"),
            Some((target, secs)) => format!("t{target} ({secs:.1} s)"),
            None => "-".to_string(),
        };
        out += &format!("{engine:<9} {digits:>6} {total:>6}");
        for (_, lo, hi) in bands {
            out += &format!(" {:>6}", share(lo, hi));
        }
        out += &format!(" {:>6} {mean:>8.2} {best:>15}\n", share(0, 0));
    }
    out += "(bands are the digits of each number's second-largest prime; `none` is not fully factored. \
            The target is rough until there are hundreds of numbers per size.)\n";
    out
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
    use anyhow::Context;

    #[test]
    fn stops_on_purpose_have_their_own_exit_codes() {
        let quota = || QuotaStop { budget: "processing time", fraction: 0.8, reset_secs: 60 };
        assert_eq!(exit_code(&Ok(())), 0);
        assert_eq!(exit_code(&Err(anyhow::anyhow!("connection reset"))), 1);
        assert_eq!(exit_code(&Err(RateLimited { method: "download".into() }.into())), 2);
        assert_eq!(exit_code(&Err(quota().into())), 3);
        assert_eq!(exit_code(&Err(LockedOut("blocked".into()).into())), 4);
        // Context added on the way up does not hide the reason.
        assert_eq!(exit_code(&Err(anyhow::Error::from(quota())).context("certify")), 3);
    }

    #[test]
    fn cli_definition_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
        let ecm_secs = |args: &[&str]| Cli::try_parse_from(args).map(|cli| cli.ecm_secs).map_err(|e| e.kind());
        assert_eq!(ecm_secs(&["factordb", "stats"]), Ok(EcmSecs::Auto));
        assert_eq!(ecm_secs(&["factordb", "stats", "--ecm-secs", "2.5"]), Ok(EcmSecs::Fixed(2.5)));
        assert!(ecm_secs(&["factordb", "stats", "--ecm-secs", "-1"]).is_err());
        assert!(ecm_secs(&["factordb", "stats", "--ecm-secs", "1e300"]).is_err());
        for bad in ["nan", "inf", "-0.1", "11"] {
            assert!(Cli::try_parse_from(["factordb", "stats", "--ecm-fraction", bad]).is_err(), "{bad}");
        }
        let wait = |args: &[&str]| Cli::try_parse_from(args).map(|cli| cli.wait_for_quota).map_err(|e| e.kind());
        assert_eq!(wait(&["factordb", "forever"]), Ok(false));
        assert_eq!(wait(&["factordb", "forever", "--wait-for-quota"]), Ok(true));
        assert_eq!(wait(&["factordb", "--wait-for-quota", "forever"]), Ok(true));
    }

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
