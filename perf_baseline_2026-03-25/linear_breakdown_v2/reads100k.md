| Command | Mean [ms] | Min [ms] | Max [ms] | Relative |
|:---|---:|---:|---:|---:|
| `./bench_helpers/sfasta_linear_decode/target/release/sfasta_linear_decode perf_baseline_2026-03-25/compare_reads100k/work/reads100k.sfasta` | 40.1 ± 4.8 | 36.2 | 46.3 | 1.00 |
| `./target/release/sfa view perf_baseline_2026-03-25/compare_reads100k/work/reads100k.sfasta >/dev/null` | 63.7 ± 0.4 | 63.3 | 64.2 | 1.59 ± 0.19 |
| `./target/release/sfa view --no-wrap perf_baseline_2026-03-25/compare_reads100k/work/reads100k.sfasta >/dev/null` | 65.1 ± 3.7 | 63.1 | 71.6 | 1.62 ± 0.21 |
