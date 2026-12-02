# Benchmark sets

Fixed sets of composites for `factordb bench`, so runs on different machines, builds and settings time exactly the same numbers.

| File | Numbers | Digits each |
| --- | --- | --- |
| `composites-60.txt` | 30 | 60 |
| `composites-70.txt` | 30 | 70 |
| `composites-80.txt` | 30 | 80 |

Each file has one decimal number per line.
They were drawn at random from factordb.com's unfactored composites on 2 December 2026 with `factordb bench 30 --digits N --save FILE`, so some may have been factored since; that does not matter for timing.

## Running them

```bash
./target/release/factordb bench --input bench/composites-70.txt --threads 8 --timeout 150
```

`bench` reports nothing to factordb, needs no token and leaves the results database alone.
Use the same `--threads` and `--timeout` on both sides of a comparison, and run each configuration twice: on these 30 numbers the same setting varied by 7–12% between runs.
The 80-digit set takes about 11 minutes per engine with 8 threads on an Apple M3 Pro, and a few times that on older machines.

## Reference results

Apple M3 Pro, 8 threads, timeout 120 s (300 s at 80 digits), from the build that added `--ecm-secs auto`.
Every number was solved by both engines, and all 90 factorizations agreed.

| Engine | 60 digits | 70 digits | 80 digits |
| --- | --- | --- | --- |
| `hybrid` | 348 per minute | 54–60 per minute | 3.6 per minute |
| `rusqsieve` | 267 per minute | 27 per minute | 2.3 per minute |

The composition of each set matters as much as its size.
In the 80-digit set more than half the numbers have a factor GMP-ECM finds within a minute, which is why the hybrid's median there is 24 s while `rusqsieve`, which sieves nearly every number, takes about 190 s.
