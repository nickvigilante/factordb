# factordb

A small worker that takes composite numbers from [factordb.com](https://factordb.com), factors them locally with [GMP-ECM](https://gitlab.inria.fr/zimmerma/ecm) and the [rusqsieve](https://crates.io/crates/rusqsieve) quadratic sieve, and reports the factors it finds.
It can also ask factordb to prove probable primes and to test untested numbers, and can write and upload primality certificates for the PRPs factordb cannot prove itself.

## Requirements

- Rust (stable) to build.
- GMP-ECM on `PATH`, or passed with `--ecm`, for the default `hybrid` engine. On macOS: `brew install gmp-ecm`; on Debian or Ubuntu: `apt install gmp-ecm`.
  With `--engine rusqsieve --cross-check 0` nothing outside the binary is needed.
- For `certify` only, `ecpp` from [CM](https://www.multiprecision.org/cm/) 0.4.4 or later (see [Primality certificates](#primality-certificates)).

## Usage

```bash
cargo build --release

# Try it without reporting anything (no token needed).
./target/release/factordb count 5 --dry-run

# One specific number, as decimal or as an expression factordb understands.
./target/release/factordb once 1685893296508404504278958026900035216204249557900904371785789603253067

# Random 70-digit composites, up to 60 seconds each, until stopped.
./target/release/factordb forever

# Clear every composite from 20 to 59 digits, smallest first, then stop.
./target/release/factordb forever --digits 20-59
```

| Option | Default | Meaning |
| --- | --- | --- |
| `--timeout` | `60` | Seconds per number, ECM and sieve together, before moving on. |
| `--engine` | `hybrid` | `hybrid`: a short GMP-ECM pass, then rusqsieve's sieve. `rusqsieve`: rusqsieve alone. See [Choosing an engine](#choosing-an-engine). |
| `--ecm-secs` | `5` | Seconds of GMP-ECM per number before the sieve takes over, with the `hybrid` engine. |
| `--cross-check` | `20` | Factor one number in this many again with the other engine, and flag any disagreement instead of reporting. `0` turns it off. |
| `--threads` | `1` | Numbers to factor at the same time, each on its own thread. Requests still go one at a time (see [How it works](#how-it-works)). |
| `--digits` | `70` | Digit count of the composites requested from factordb, or a range such as `20-59`, worked from the low end up. A size counts as done once a chunk has nothing left that has not already been tried. |
| `--batch` | `200` | Composites listed per request, with their ids and values, and queued; the next chunk is fetched when under a quarter is left. At most 1000. |
| `--report-batch` | `1` | Reports sent per request, as one JSON-RPC batch. Waiting reports also go out every 5 seconds. Opt-in, since factordb does not say whether each call in a batch counts against its rate limit; `5` was tested without a 429. |
| `--max-quota` | `0.8` | Stop when any factordb budget is at least this fraction used. |
| `--wait-for-quota` | off | With `forever` or `count`, wait for the budgets to reset at `--max-quota` instead of stopping. |
| `--ecm` | `ecm` | Path to the GMP-ECM binary. |
| `--state-dir` | `~/.local/state/factordb` | Where the lockout file and results database live (`$XDG_STATE_HOME/factordb` if set). |
| `--max-db-mb` | `256` | Size limit for the results database (see [Results database](#results-database)). |
| `--retain-hours` | `24` | How long submitted and cancelled numbers stay in the database. |
| `--dry-run` | off | Factor, but report nothing. |
| `--force` | off | Run despite a recent HTTP 429. |
| `--anonymous` | off | Report without credit instead of requiring a token (see [Credit](#credit)). |

Each number gets one line of output, `found`, `none` or `skip`, and a row in the results database.

## Choosing an engine

The `hybrid` engine is faster on numbers with a small factor, which GMP-ECM finds in under a second; the `rusqsieve` engine sends nearly every number through its sieve, which costs the same for every number of a given size, and needs no external program.
Both finish balanced numbers that ECM alone would time out on.
`bench` times them on the same composites without reporting anything or touching the database, and [`bench/`](bench/README.md) has fixed sets of 60-, 70- and 80-digit composites for comparing machines and settings:

```bash
# Time both engines on the saved 70-digit set with 8 threads.
./target/release/factordb bench --input bench/composites-70.txt --threads 8 --timeout 150

# Or download 30 fresh composites, save them, and time them.
./target/release/factordb bench 30 --digits 75 --threads 8 --timeout 150 --save corpus.txt
```

It prints how many numbers each engine solved, wall and CPU time, the median, 90th-percentile and slowest number, the throughput, and whether the two engines agreed on every factorization.
On an M3 Pro with 8 threads the hybrid was faster at every size, solving 348, 54–60 and 3.6 numbers per minute at 60, 70 and 80 digits, against 267, 27 and 2.3 for `rusqsieve`; [`bench/README.md`](bench/README.md) has the details.

### How long ECM runs

With `--ecm-secs auto`, the default, the hybrid gives GMP-ECM 30% (`--ecm-fraction`) of the time the sieve is predicted to need for a number of that size: about 0.6 s at 60 digits, 5 s at 70 and 50 s at 80 on an M3 Pro.
At startup the worker sieves a fixed test number for about a second and scales those times by how much slower the machine is, printing the result as `--sieve-slowdown`; an i7-6700 measured 2.17.
Set `--timeout` to cover ECM and the sieve together with room to spare: a balanced 70-digit number needs about 23 s on an M3 Pro and 50 s on the i7-6700, more when threads share cores, so 150 s suits 70 digits on slower machines.
`factordb stats` shows how big the factors of finished numbers turned out to be and which ECM depth would have been fastest on them.

## Results database

Every number the worker claims is kept in `factordb.sqlite` in the state directory, with its factors in a second table indexed by value: one row per distinct factor, marked prime or composite, with an exponent for how many times it divides the number.
SQLite runs in write-ahead-log mode with serializable transactions, so several worker processes can share one database on a local disk (not a network drive): claiming a number is a single write transaction, and two workers never factor the same one.

| Status | Meaning |
| --- | --- |
| `queued` | Claimed, waiting for or being factored. |
| `factored` | Factored but not reported: a dry run, or the report failed, so the factors are not lost. `factordb resubmit` reports them. |
| `submitted` | Reported to factordb. |
| `no_factor` | Ran for the whole timeout without a factor; skipped later unless the timeout is raised. |
| `flagged` | The cross-check disagreed and nothing was reported. Kept for review. |
| `cancelled` | The run stopped first, or the claim was abandoned by a worker that crashed. |

At startup and every 10 minutes the worker deletes `submitted` and `cancelled` rows older than `--retain-hours`, and cancels `queued` claims older than any number could take to finish.
If the database is still over `--max-db-mb`, it deletes every `submitted` and `cancelled` row, then the oldest `no_factor` rows, until it is back under 90% of the limit; forgetting a `no_factor` result only means the number may be tried again.
If that is not enough the run stops with an error, and SQLite itself refuses to grow the file past 125% of the limit in case trimming ever falls behind.

A run stopped between finding factors and reporting them, by a 429, a crash or a restarted container, leaves those numbers `factored`, and cleanup never deletes them.
`factordb resubmit` reports them oldest first through the same rate-limited client, skipping `flagged` numbers and anything recorded in the last 5 minutes, which a running worker may still be reporting; with `--dry-run` it only lists them, and `--limit N` caps how many it sends.
It also sends the results of earlier `--dry-run` runs, so run it with `--dry-run` first if those should stay unreported.

```bash
sqlite3 ~/.local/state/factordb/factordb.sqlite \
  "SELECT status, count(*) FROM numbers GROUP BY status" \
  "SELECT n.id, n.number FROM numbers n JOIN factors f ON f.number_id = n.id WHERE f.factor = '1000003'"
```

## Probable primes and untested numbers

Two more modes hand work to factordb's own servers instead of running it locally:

```bash
# Prove up to 20 PRPs whose N-1, N+1 or combined test factordb can already run.
./target/release/factordb prove 20 --max-digits 5000

# Have factordb run its BPSW probable-prime test on 5 untested (U) numbers.
./target/release/factordb unknown 5
```

Both draw on factordb's background budget of 600 s per 30 minutes, so each checks factordb's time estimate first and skips any job that would use more than half of what is left in the window.
Proofs of large PRPs can take over an hour of server time, which is why `prove` caps the size with `--max-digits`.
Their results go to `primality.jsonl` in the state directory.

## Primality certificates

PRPs that none of those tests can settle stay PRPs until someone uploads a primality certificate for them, and `certify` writes and uploads those certificates:

```bash
# Prove 10 PRPs of at least 1500 digits, up to 2 hours each, and upload the certificates.
./target/release/factordb certify 10

# Keep the certificates in the state directory instead of uploading them.
./target/release/factordb certify 1 --dry-run
```

It asks factordb for up to 500 of the smallest uncertified PRPs from `--min-digits` up, proves 5 picked at random, then fetches a fresh list, so several workers rarely pick the same number and a long run never works from a stale list.
A large count, such as `certify 1000000`, keeps one running indefinitely; it skips numbers it already tried in the run, and numbers proven elsewhere since the list was fetched.
Each is proved with `ecpp` from [CM](https://www.multiprecision.org/cm/), which checks its own certificate before the worker uploads the Primo-format copy; the worker also confirms the certificate names the right number and that the number is still a PRP.
factordb stores and verifies CM's certificates like Primo's: a 1500-digit PRP took 5.4 minutes to prove on an M3 Pro and showed as proven straight after the upload.
The default of 1500 digits is above the range others are working, where a 1369-digit PRP was certified elsewhere while the worker was still proving it.
`ecpp` needs about 1 GB of memory, and the [Dockerfile](Dockerfile) builds it in; elsewhere, build CM from its signed release and pass its path with `--program` if it is not on `PATH`.
`--generator` picks the program, and CM is the only one so far.

Each attempt works in its own directory under `certify/` in the state directory, so replicas can share one state directory, even when two pick the same number.
A directory is removed when its certificate is uploaded or the attempt times out, and kept when `ecpp` fails (for its log), with `--dry-run` (for the certificate), or when the run is killed mid-proof.
Kept directories are removed once nothing in them has changed for a day past `--max-hours`; a live attempt never goes that long, so a run never removes another replica's work.

`--max-hours` caps each `ecpp` as a CPU-time limit (`RLIMIT_CPU`), so the kernel stops it without a signal from the worker; on the Raspberry Pi kernels AppArmor refuses a container's signals to its own children.
Since `ecpp` uses one core, its CPU time matches the clock unless other work starves it; a minute past `--max-hours` on the clock the worker also tries to stop it, and where that is refused it waits for the limit.

Each `ecpp` uses one core and only a handful of API calls per number, so certificates scale with machines in a way factoring does not: every worker shares the account's request limits, but `certify` barely touches them.
The published image is multi-arch (amd64 and arm64), so spare arm64 boards such as Raspberry Pis with at least 4 GB of memory can run it, one replica per spare core with a 2 GiB memory limit each.

## How it works

One thread talks to factordb and `--threads` others factor.
factordb limits requests per address, so only the API thread holds the connection: requests never overlap, however many numbers are being factored, and an HTTP 429 stops the run in one place.
The factoring threads wait on a small queue, holding at most one waiting number per thread, and hand their results back to the API thread, which reports them between its other requests.

1. The API thread lists a chunk of `--batch` status-`C` composites of one size with factordb's `list_by_type` RPC, which returns each number's id and value, so a number needs no request of its own before it is factored.
   The chunk starts at a random offset within that size's pool, sized by one `digit_distribution` call every 10 minutes, so workers rarely list the same numbers.
2. It claims each number in the results database and queues it, skipping any whose value is not plain decimal, that another worker sharing the database has claimed, or on which the same engine already ran at least as long without success.
   A claim is renewed when the number leaves the queue, since cleanup takes old claims for a dead worker's; if it lapsed and another worker took the number meanwhile, it is skipped.
   Numbers that waited more than 10 minutes are rechecked with one batched `get_number` request and dropped if they are no longer `C`; younger ones rely on the report's answer.
   The next chunk is listed when under a quarter of one is left, so the factoring threads never wait for it.
3. A factoring thread removes primes below 10,000 by trial division, then runs GMP-ECM with rising bounds (B1 from 2,000 upward, following the GMP-ECM README) for up to `--ecm-secs`, repeating on each factor that is not a probable prime.
   Most composites have a factor small enough for ECM to find in well under a second.
4. Whatever is still composite goes to rusqsieve's quadratic sieve, whose time depends on the size of the number rather than of its factors, so it finishes the balanced numbers ECM would spend minutes on: a 70-digit product of two 35-digit primes takes about 15 seconds.
   The sieve accepts up to 400 bits, about 120 digits.
5. Every `--cross-check`-th number is factored again by rusqsieve alone, with its own ECM, independent of GMP-ECM.
   Both results are checked to multiply back to the number, and prime factorizations are unique, so two complete results can only differ if one method has a bug: such a number is printed as `FLAG`, kept as `flagged`, and not reported.
   If the main result stopped short and the check finished, the check's result is used.
6. Every factor is checked to divide the number before the API thread sends them all with `report_factors`; factordb verifies them again.
   With `--report-batch` above 1, several numbers' reports go in one request as a JSON-RPC batch; a report factordb rejects is kept as `factored` for `resubmit`, and the run goes on.

At 20 digits a number takes about 1.04 requests with one report per request (against 2.3 when each number was looked up on its own), and about 0.33 with five, measured with the usage summary the worker logs every 10 minutes.
Each report still costs factordb about 130-190 ms of processing time, so at about 150 reports a minute the 800 s processing-time budget, not the request rate, becomes the limit.

## Being polite to factordb

factordb is a free service, and its [limits page](https://factordb.com/limits.php) asks scripts to stay at a few requests per second, at most three at once, and to back off on HTTP 429.

- Requests are sequential and at least 0.5 s apart; in practice ECM time spaces them far more widely.
- Every run calls `quota_status` first, before each chunk and every 15 seconds while factoring (the call itself is exempt from the quota), and stops once any 30-minute budget reaches `--max-quota`, sending any reports still waiting first.
  `certify` instead waits for the budgets to reset, before each number and again before uploading its certificate, so a proof is never thrown away.
  `--wait-for-quota` makes `forever` and `count` wait too: the numbers already with the factoring threads finish, their reports go out, and the run sleeps until 30 seconds past the reset, so a run under a scheduler doesn't sit idle until its next start.
- An HTTP 429 writes `lockout.json` to the state directory and exits with status 2. Later runs refuse to start for an hour, the length of factordb's own block, unless given `--force`.
- `forever` and `certify` retry a request that timed out, lost its connection or got a server error, waiting 1 minute, then 2, 4 and 8, then every 15 minutes until it succeeds.
  A failed request can still have cost factordb its full processing time, and exiting would only have a supervisor such as Kubernetes restart the run and send it again at once.
  A `405 Not Allowed` counts as a server error: factordb's front end answers with it for a few minutes while the site is down.
  Other modes, and errors a retry cannot fix (any other 4xx, or a request factordb rejects), exit with status 1.
- Requests carry the user agent `factordb-worker/<version> (+https://github.com/nickvigilante/factordb)`.

### Exit status

A supervisor can treat statuses 3 and 4 as success, since they are deliberate stops, and still alert on 1.

| Status | Meaning                                                     |
| ------ | ----------------------------------------------------------- |
| 0      | Finished.                                                   |
| 1      | Failed.                                                     |
| 2      | factordb answered HTTP 429; runs are blocked for an hour.   |
| 3      | Stopped because a factordb budget reached `--max-quota`.    |
| 4      | Did not start because of an earlier HTTP 429 (see 2).       |

## Credit

Every report asks for credit, so a run fails at startup unless it finds a factordb user token or is given `--anonymous`.
The worker sends the token as `X-Fdb-User-Token` and checks it with factordb's `whoami` before doing any work, so a bad token stops the run at startup.
A `--dry-run` reports nothing and needs no token.

factordb only credits a factor when both it and the cofactor it leaves are new to the database and have at least 30 digits.
Most quick ECM finds are smaller than that, so `(reported, 0 credited)` is the usual result and not an error; the count is also kept in the `credited` column of the results database.

The worker looks for the token in two places, in this order:

1. The `FACTORDB_TOKEN` environment variable, which suits servers: inject it from a Kubernetes secret or a systemd `EnvironmentFile`.
1. On macOS, the login Keychain item with service `factordb`. Store it once with the command below, which prompts for the token so it never lands in your shell history:

   ```bash
   security add-generic-password -U -s factordb -a "$USER" -w
   ```

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
