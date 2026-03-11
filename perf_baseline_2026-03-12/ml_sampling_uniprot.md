| Command | Mean [s] | Min [s] | Max [s] | Relative |
|:---|---:|---:|---:|---:|
| `python /tmp/bench_ml_sampling.py --file /tmp/uniprot_ml_current.sfasta --mode full_slice --count 2000 --window-len 256 --min-len 256 --seed 7 --threads 8` | 33.317 ± 0.154 | 33.147 | 33.494 | 1.10 ± 0.01 |
| `python /tmp/bench_ml_sampling.py --file /tmp/uniprot_ml_current.sfasta --mode serial_windows --count 2000 --window-len 256 --min-len 256 --seed 7 --threads 8` | 31.848 ± 0.315 | 31.580 | 32.379 | 1.05 ± 0.02 |
| `python /tmp/bench_ml_sampling.py --file /tmp/uniprot_ml_current.sfasta --mode parallel_windows --count 2000 --window-len 256 --min-len 256 --seed 7 --threads 8` | 30.284 ± 0.383 | 29.876 | 30.881 | 1.00 |
| `python /tmp/bench_ml_sampling.py --file /tmp/uniprot_ml_current.sfasta --mode parallel_sample_fetch --count 2000 --window-len 256 --min-len 256 --seed 7 --threads 8` | 59.938 ± 0.501 | 59.176 | 60.530 | 1.98 ± 0.03 |
