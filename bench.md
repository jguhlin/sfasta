| Command | Mean [s] | Min [s] | Max [s] | Relative |
|:---|---:|---:|---:|---:|
| `./sfa convert reads.fasta --zstd --index` | 64.555 ± 1.988 | 63.149 | 65.961 | 1.16 ± 0.04 |
| `./sfa convert reads.fasta --lz4 --index` | 55.601 ± 0.721 | 55.092 | 56.111 | 1.00 |
| `./sfa convert reads.fasta --brotli --index` | 70.478 ± 1.558 | 69.376 | 71.580 | 1.27 ± 0.03 |
| `./sfa convert reads.fasta --xz --index` | 249.099 ± 1.506 | 248.034 | 250.164 | 4.48 ± 0.06 |

## Archive Preset Comparison

Use this script to benchmark the archive preset variants:

```bash
SFA_BIN=./target/release/sfa \
./bench_scripts/bench_archive_presets.sh \
  /path/to/input.fasta \
  14 \
  32768 \
  3 \
  /tmp/archive_preset_bench
```

Compared commands:

- `sfa convert --archive` (ZSTD archive preset)
- `sfa convert --archive-xz` (XZ archive preset)

Optional knobs:

- `NOINDEX=1` to compare no-index mode.
- `SFA_BIN` to point at a specific binary.
