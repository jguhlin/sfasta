| Command | Mean [ms] | Min [ms] | Max [ms] | Relative |
|:---|---:|---:|---:|---:|
| `./bench_helpers/sfasta_linear_decode/target/release/sfasta_linear_decode perf_baseline_2026-03-25/compare_uniprot/work/uniprot.sfasta` | 379.2 ± 17.1 | 363.9 | 403.5 | 1.00 |
| `./target/release/sfa view perf_baseline_2026-03-25/compare_uniprot/work/uniprot.sfasta >/dev/null` | 622.3 ± 11.4 | 610.6 | 634.9 | 1.64 ± 0.08 |
| `./target/release/sfa view --no-wrap perf_baseline_2026-03-25/compare_uniprot/work/uniprot.sfasta >/dev/null` | 546.1 ± 3.9 | 543.6 | 552.9 | 1.44 ± 0.07 |
