| Command | Mean [ms] | Min [ms] | Max [ms] | Relative |
|:---|---:|---:|---:|---:|
| `./bench_helpers/sfasta_linear_decode/target/release/sfasta_linear_decode perf_baseline_2026-03-25/compare_uniprot/work/uniprot.sfasta` | 384.0 ± 15.1 | 368.2 | 404.1 | 1.00 |
| `./target/release/sfa view perf_baseline_2026-03-25/compare_uniprot/work/uniprot.sfasta >/dev/null` | 643.1 ± 38.7 | 574.2 | 664.9 | 1.67 ± 0.12 |
| `./target/release/sfa view --line-length 1000000000 perf_baseline_2026-03-25/compare_uniprot/work/uniprot.sfasta >/dev/null` | 605.2 ± 29.6 | 569.4 | 642.2 | 1.58 ± 0.10 |
