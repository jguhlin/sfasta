| Command | Mean [s] | Min [s] | Max [s] | Relative |
|:---|---:|---:|---:|---:|
| `python /tmp/bench_ml_sampling.py --file /tmp/reads_100k_current.sfasta --mode serial_windows --count 2000 --window-len 64 --min-len 64 --seed 7 --threads 8` | 1.357 ± 0.006 | 1.350 | 1.365 | 5.10 ± 0.08 |
| `python /tmp/bench_ml_sampling.py --file /tmp/reads_100k_current.sfasta --mode parallel_windows --count 2000 --window-len 64 --min-len 64 --seed 7 --threads 8` | 0.266 ± 0.004 | 0.263 | 0.271 | 1.00 |
