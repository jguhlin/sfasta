| Command | Mean [s] | Min [s] | Max [s] | Relative |
|:---|---:|---:|---:|---:|
| `python /tmp/bench_ml_sampling.py --file /tmp/uniprot_ml_current.sfasta --mode serial_windows --count 2000 --window-len 256 --min-len 256 --seed 7 --threads 8` | 1.580 ± 0.025 | 1.546 | 1.607 | 2.29 ± 0.07 |
| `python /tmp/bench_ml_sampling.py --file /tmp/uniprot_ml_current.sfasta --mode parallel_windows --count 2000 --window-len 256 --min-len 256 --seed 7 --threads 8` | 0.691 ± 0.019 | 0.664 | 0.710 | 1.00 |
| `python /tmp/bench_ml_sampling.py --file /tmp/uniprot_ml_current.sfasta --mode parallel_sample_fetch --count 2000 --window-len 256 --min-len 256 --seed 7 --threads 8` | 1.158 ± 0.006 | 1.151 | 1.167 | 1.67 ± 0.05 |
