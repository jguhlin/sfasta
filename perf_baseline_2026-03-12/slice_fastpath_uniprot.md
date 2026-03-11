| Command | Mean [s] | Min [s] | Max [s] | Relative |
|:---|---:|---:|---:|---:|
| `python /tmp/bench_ml_sampling.py --file /tmp/uniprot_ml_current.sfasta --mode serial_windows --count 2000 --window-len 256 --min-len 256 --seed 7 --threads 8` | 1.556 ± 0.012 | 1.549 | 1.578 | 2.28 ± 0.05 |
| `python /tmp/bench_ml_sampling.py --file /tmp/uniprot_ml_current.sfasta --mode parallel_windows --count 2000 --window-len 256 --min-len 256 --seed 7 --threads 8` | 0.682 ± 0.013 | 0.666 | 0.695 | 1.00 |
