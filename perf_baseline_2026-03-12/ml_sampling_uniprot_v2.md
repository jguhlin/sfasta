| Command | Mean [s] | Min [s] | Max [s] | Relative |
|:---|---:|---:|---:|---:|
| `python /tmp/bench_ml_sampling.py --file /tmp/uniprot_ml_current.sfasta --mode full_slice --count 2000 --window-len 256 --min-len 256 --seed 7 --threads 8` | 3.546 ± 0.026 | 3.517 | 3.569 | 3.90 ± 0.03 |
| `python /tmp/bench_ml_sampling.py --file /tmp/uniprot_ml_current.sfasta --mode serial_windows --count 2000 --window-len 256 --min-len 256 --seed 7 --threads 8` | 2.063 ± 0.009 | 2.057 | 2.074 | 2.27 ± 0.01 |
| `python /tmp/bench_ml_sampling.py --file /tmp/uniprot_ml_current.sfasta --mode parallel_windows --count 2000 --window-len 256 --min-len 256 --seed 7 --threads 8` | 0.909 ± 0.002 | 0.907 | 0.911 | 1.00 |
| `python /tmp/bench_ml_sampling.py --file /tmp/uniprot_ml_current.sfasta --mode parallel_sample_fetch --count 2000 --window-len 256 --min-len 256 --seed 7 --threads 8` | 1.373 ± 0.011 | 1.362 | 1.384 | 1.51 ± 0.01 |
| `python /tmp/bench_ml_sampling.py --file /tmp/uniprot_ml_current.sfasta --mode parallel_sample_fetch_pool --pool-file /tmp/uniprot_ml_pool_256.json --count 2000 --window-len 256 --min-len 256 --seed 7 --threads 8` | 1.293 ± 0.062 | 1.252 | 1.365 | 1.42 ± 0.07 |
