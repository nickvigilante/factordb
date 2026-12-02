//! Compares the factoring methods on the same numbers, with the same number
//! of threads, so each machine can find out which is faster for it.
//!
//! Nothing is reported to factordb or written to the results database.

use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use num_bigint::BigUint;

use crate::client::Client;
use crate::ecm::Factorization;
use crate::hybrid::{compare, Hybrid, Method};
use crate::state::Verdict;

/// Downloads `count` composites, spreading them across the digit range.
pub fn fetch(client: &mut Client, digits_min: u32, digits_max: u32, count: usize) -> Result<Vec<BigUint>> {
    let mut numbers = Vec::with_capacity(count);
    let mut empty_batches = 0;
    let mut digits = digits_min;
    while numbers.len() < count {
        let before = numbers.len();
        let wanted = (count - numbers.len()).min(20) as u32;
        for expr in client.random_composites(digits, wanted)? {
            let info = client.number(&expr)?;
            if info.status == "C" && !info.decimal_omitted {
                numbers.push(info.term.parse().context("factordb returned a non-decimal term")?);
            }
        }
        if numbers.len() == before {
            empty_batches += 1;
            if empty_batches >= 5 {
                bail!("factordb returned no composites of {digits_min}-{digits_max} digits");
            }
        }
        digits = if digits >= digits_max { digits_min } else { digits + 1 };
    }
    numbers.truncate(count);
    eprintln!("downloaded {} composites", numbers.len());
    Ok(numbers)
}

/// Reads one decimal number per line, ignoring blank lines and `#` comments.
pub fn load(path: &Path) -> Result<Vec<BigUint>> {
    let text = fs::read_to_string(path).with_context(|| format!("could not read {}", path.display()))?;
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.parse().with_context(|| format!("{line:?} is not a decimal number")))
        .collect()
}

pub fn save(path: &Path, numbers: &[BigUint]) -> Result<()> {
    let text: String = numbers.iter().map(|n| format!("{n}\n")).collect();
    fs::write(path, text).with_context(|| format!("could not write {}", path.display()))
}

struct Run {
    method: Method,
    wall: f64,
    /// Indexed like the input numbers.
    results: Vec<(Factorization, f64)>,
}

impl Run {
    fn solved(&self) -> usize {
        self.results.iter().filter(|(f, _)| f.composites.is_empty()).count()
    }
}

pub fn run(numbers: &[BigUint], engines: &[Hybrid], threads: usize, timeout: Duration) -> Result<()> {
    if numbers.is_empty() {
        bail!("no numbers to benchmark");
    }
    let threads = threads.max(1);
    let mut runs = Vec::new();
    for engine in engines {
        eprintln!("running {} on {} numbers with {threads} threads", engine.method.name(), numbers.len());
        runs.push(run_one(engine, numbers, threads, timeout)?);
    }
    print!("{}", summary(&runs, numbers, threads));
    Ok(())
}

fn run_one(engine: &Hybrid, numbers: &[BigUint], threads: usize, timeout: Duration) -> Result<Run> {
    let (tx, rx) = crossbeam_channel::unbounded();
    for i in 0..numbers.len() {
        tx.send(i).expect("the receiver is alive");
    }
    drop(tx);
    let results: Mutex<Vec<Option<(Factorization, f64)>>> = Mutex::new(numbers.iter().map(|_| None).collect());
    let first_error: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let start = Instant::now();
    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                for i in rx.iter() {
                    let begun = Instant::now();
                    match engine.factor_with(engine.method, &numbers[i], begun + timeout) {
                        Ok(f) => results.lock().unwrap()[i] = Some((f, begun.elapsed().as_secs_f64())),
                        Err(e) => {
                            first_error.lock().unwrap().get_or_insert(e);
                            return;
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = first_error.into_inner().unwrap() {
        return Err(e.context(format!("the {} method failed", engine.method.name())));
    }
    let results = results.into_inner().unwrap().into_iter().map(|r| r.expect("every number ran")).collect();
    Ok(Run { method: engine.method, wall: start.elapsed().as_secs_f64(), results })
}

fn summary(runs: &[Run], numbers: &[BigUint], threads: usize) -> String {
    let mut out = format!(
        "\n{:<10} {:>9} {:>10} {:>10} {:>9} {:>9} {:>9} {:>10}\n",
        "method", "solved", "wall s", "cpu s", "median s", "p90 s", "max s", "solved/min"
    );
    for run in runs {
        let mut times: Vec<f64> = run.results.iter().map(|(_, s)| *s).collect();
        times.sort_by(f64::total_cmp);
        let at = |q: f64| times[((times.len() - 1) as f64 * q).round() as usize];
        out += &format!(
            "{:<10} {:>9} {:>10.1} {:>10.1} {:>9.2} {:>9.2} {:>9.2} {:>10.1}\n",
            run.method.name(),
            format!("{}/{}", run.solved(), numbers.len()),
            run.wall,
            times.iter().sum::<f64>(),
            at(0.5),
            at(0.9),
            at(1.0),
            run.solved() as f64 / run.wall * 60.0,
        );
    }
    out += &format!("({threads} threads; cpu s is the sum of per-number times)\n");

    for (i, a) in runs.iter().enumerate() {
        for b in &runs[i + 1..] {
            let (mut agreed, mut inconclusive, mut only_a, mut only_b) = (0, 0, 0, 0);
            let mut disagreements = Vec::new();
            for (k, n) in numbers.iter().enumerate() {
                let (fa, fb) = (&a.results[k].0, &b.results[k].0);
                match compare(n, fa, fb) {
                    Verdict::Agreed => agreed += 1,
                    Verdict::Disagreed => disagreements.push(n),
                    Verdict::Inconclusive => {
                        inconclusive += 1;
                        match (fa.composites.is_empty(), fb.composites.is_empty()) {
                            (true, false) => only_a += 1,
                            (false, true) => only_b += 1,
                            _ => {}
                        }
                    }
                }
            }
            out += &format!(
                "\n{} vs {}: {agreed} agreed, {} disagreed, {inconclusive} inconclusive \
                 ({only_a} solved only by {}, {only_b} only by {})\n",
                a.method.name(),
                b.method.name(),
                disagreements.len(),
                a.method.name(),
                b.method.name(),
            );
            for n in disagreements {
                out += &format!("FLAG  {n}\n");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn big(s: &str) -> BigUint {
        s.parse().unwrap()
    }

    #[test]
    fn loads_numbers_skipping_comments() {
        let path = std::env::temp_dir().join(format!("factordb-bench-{}.txt", std::process::id()));
        fs::write(&path, "# corpus\n91\n\n  1001  \n").unwrap();
        assert_eq!(load(&path).unwrap(), vec![big("91"), big("1001")]);
        save(&path, &[big("15")]).unwrap();
        assert_eq!(load(&path).unwrap(), vec![big("15")]);
    }

    #[test]
    fn benchmarks_rusqsieve() {
        let numbers = vec![big("1001"), big("100000000000031") * big("100000000000067")];
        let engine =
            Hybrid::new(Method::Rusqsieve, "ecm".into(), crate::hybrid::EcmTime::Fixed(Duration::ZERO), 0, Duration::ZERO);
        let run = run_one(&engine, &numbers, 2, Duration::from_secs(30)).unwrap();
        assert_eq!(run.solved(), 2);
        let text = summary(&[run], &numbers, 2);
        assert!(text.contains("rusqsieve        2/2"), "{text}");
    }
}
