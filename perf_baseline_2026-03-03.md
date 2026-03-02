# Long-Haul Performance Baselines (as of 2026-03-03)

Status note
- No releases have been published yet, so these results are all pre-release behavior of the current codebase (`HEAD=b6f5263` at time of capture).
- Files created before this date are treated as experimental test artifacts.
- Conversion commands use the `/mnt/data/development/AnnoQC/share/refprot/aves/aves_refprot.fasta` dataset (2,902,548,466 bytes, ~2.8 GB, ~5,059,383 sequences).
- Idx query workload: 500 random IDs sampled from the same FASTA (uniform reservoir sample, 500 entries).

## Environment
- Build: `target/release/sfa` (Rust release build from workspace)
- Host: current working environment on this machine (no container/containerized runner metadata captured)
- Benchmarker: `hyperfine` with 5 runs unless noted

## Conversion Baseline

Raw outputs are stored under:
- `perf_baseline_2026-03-02/`
- `perf_baseline_2026-03-03/`
- `perf_baseline_2026-03-02/conversion.csv`
- `perf_baseline_2026-03-02/conversion.md`
- `perf_baseline_2026-03-02/faidx_threads.csv`
- `perf_baseline_2026-03-02/faidx_threads.md`
- `perf_baseline_2026-03-03/faidx_threads.csv`
- `perf_baseline_2026-03-03/faidx_threads.md`
- `perf_baseline_2026-03-03/conversion_scaling_threads.csv`
- `perf_baseline_2026-03-03/conversion_scaling_threads.md`
- `perf_baseline_2026-03-03/faidx_threads_nt_randids.csv`
- `perf_baseline_2026-03-03/faidx_threads_nt_randids.md`
- `perf_baseline_2026-03-03/faidx_threads_nt_valid_ids.csv`
- `perf_baseline_2026-03-03/faidx_threads_nt_valid_ids.md`

### Blocksize 16384 kbp, threads=14
- `sfa convert --blocksize 16384` (default profile): **29.012 s** mean (3 runs)
- `sfa convert --blocksize 16384 --fastest` (fastest profile): **26.823 s** mean (3 runs)
- `sfa convert --blocksize 16384 --archive` (single measured run): **336.38 s** elapsed
- `--smallest` and `--archive-xz` were started for baseline completion but both were too slow in this run and were not completed to end-to-end completion before timeout budget (`--smallest` ~14m before termination, `--archive-xz` ~23m before termination).

### Blocksize 16384 kbp thread scaling (default profile, 3 runs, warmup 1)
- 8 threads: **29.854 s**
- 16 threads: **29.872 s**
- 24 threads: **29.492 s**

Observations:
- Conversion is effectively saturated by ~8 threads with this dataset and profile.
- This reinforces that benchmarking conversion can reasonably focus on 8+ and skip lower thread counts.

## Size Snapshot (successful runs)
- Input FASTA: `2,902,548,466` bytes
- `default` `.sfasta`: `1,326,842,781` bytes
- `fastest` `.sfasta`: `1,464,149,824` bytes
- `archive` `.sfasta`: `1,034,875,068` bytes

## Faidx Thread/Mode Baseline
Workload: 500 random IDs queried from a single file with warm cache.

From `perf_baseline_2026-03-02/faidx_threads.csv`:
- sync-1: **42.267 s**
- async-1: **41.595 s**
- sync-2: **21.267 s**
- async-2: **21.329 s**
- sync-4: **12.309 s**
- async-4: **12.257 s**
- sync-8: **7.572 s**
- async-8: **7.850 s**

Observations:
- Throughput scales strongly with thread count up to 8.
- `sync-8` is slightly ahead of `async-8` in this run (`~1.04x` faster).
- Async mode is functionally correct but not yet consistently faster on this query mix.

## Faidx Thread/Mode Baseline (16/24-thread follow-up)
Workload: same 500 random IDs, warm cache.

From `perf_baseline_2026-03-03/faidx_threads.csv`:
- sync-8: **7.874 s**
- async-8: **7.660 s**
- sync-16: **5.505 s**
- async-16: **5.616 s**
- sync-24: **5.354 s**
- async-24: **5.354 s**

Observations:
- In this follow-up, thread scaling continues from 8→16→24.
- `async-8` remains slightly ahead of `sync-8`.
- At 16/24 threads, sync and async are effectively tied, with `async-24` marginally better in one run.

Future faidx baselines should generally use 8, 16, and 24 threads (lower thread counts provide little insight at this scale).

## Long-Haul NT Sweep (Fresh Rebuild)
Workload: `/mnt/data2/nt/nt.gz` rebuilt into `/tmp/nt_reference.sfasta` with:
`sfa convert --threads 24 --blocksize 32768 /tmp/nt_reference.gz` (where `/tmp/nt_reference.gz` symlinks to `/mnt/data2/nt/nt.gz`).

Observed conversion time (one run):
- `/usr/bin/time ./sfa convert ...`: **4091.67 s** (`real`), with `user 30851.06`, `sys 4537.59`.

Output size:
- `nt.gz` (input): `216,968,193,080` bytes (`~202 GB`)
- `nt_reference.sfasta` (new build): `155,940,780,872` bytes (`~146 GB`)
- Compression ratio: **0.719×** of input.

## Faidx Thread/Mode Baseline (NT, mixed-validity IDs)
Workload: `/tmp/nt_reference.sfasta` with `500` IDs sampled from legacy `nt.fai` (some IDs may miss; see next section), warm cache.

From `perf_baseline_2026-03-03/faidx_threads_nt_randids.csv`:
- sync-8: **25.363 s**
- async-8: **25.396 s**
- sync-16: **22.261 s**
- async-16: **21.583 s**
- sync-24: **23.878 s**
- async-24: **22.868 s**

Observations:
- Mixed-validity workload was roughly flat from 8→16 and regressed at 24 in this run, likely due workload noise (I/O/cache variance and unresolved IDs).
- In this exact run, best result was `async-16`.

## Faidx Thread/Mode Baseline (NT, valid IDs)
Workload: `/tmp/nt_reference.sfasta` with `500` IDs confirmed present by `sfa list`.

From `perf_baseline_2026-03-03/faidx_threads_nt_valid_ids.csv`:
- sync-8: **9.595 s**
- async-8: **9.496 s**
- sync-16: **10.348 s**
- async-16: **10.323 s**
- sync-24: **12.880 s**
- async-24: **12.849 s**

Observations:
- Cache-aware valid-ID workload remains fastest at 8 threads for this query mix and dataset.
- `sync-16`/`async-16` are not beneficial here, and 24 threads is clearly worse in this run.

## Commands Used
- `SFA_BIN=$(realpath ./target/release/sfa) THREADS_OVERRIDE='1 2 4 8' RUNS=5 ./bench_scripts/bench_faidx_threads.sh /tmp/aves_refprot.sfasta /tmp/aves_refprot_random_ids_500.txt 5 perf_baseline_2026-03-02`
- `SFA_BIN=$(realpath ./target/release/sfa) THREADS_OVERRIDE='8 16 24' RUNS=5 ./bench_scripts/bench_faidx_threads.sh /tmp/aves_refprot.sfasta /tmp/aves_refprot_random_ids_500.txt 5 perf_baseline_2026-03-03`
- `hyperfine --runs 3 --warmup 1 --export-csv /mnt/data/development/sfasta/perf_baseline_2026-03-03/conversion_scaling_threads.csv --export-markdown /mnt/data/development/sfasta/perf_baseline_2026-03-03/conversion_scaling_threads.md '... --threads 8 ...' '... --threads 16 ...' '... --threads 24 ...'`
- `ln -sf /mnt/data2/nt/nt.gz /tmp/nt_reference.gz && /usr/bin/time ./target/release/sfa convert --threads 24 --blocksize 32768 /tmp/nt_reference.gz`
- `hyperfine ...` commands listed in `perf_baseline_2026-03-02/conversion.csv`/`.md` for conversion checks
- `/usr/bin/time ./target/release/sfa convert --threads 14 --blocksize 16384 --archive /tmp/aves_refprot_archive.fasta >/tmp/archive_convert.out`
- `SFA_BIN=$(realpath ./target/release/sfa) THREADS_OVERRIDE='8 16 24' RUNS=3 ./bench_scripts/bench_faidx_threads.sh /tmp/nt_reference.sfasta /tmp/nt_random_ids_500.txt 3 /tmp/perf_nt_longhaul_2026-03-03`
- `SFA_BIN=$(realpath ./target/release/sfa) THREADS_OVERRIDE='8 16 24' RUNS=3 ./bench_scripts/bench_faidx_threads.sh /tmp/nt_reference.sfasta /tmp/nt_reference_ids_500_valid.txt 3 /tmp/perf_nt_longhaul_valid_2026-03-03`

Next baseline step (optional):
- Add the same suite against a larger mixed workload (single nucleotide, protein + huge-ID-space).
- Repeat faidx random workloads at fixed thread counts with warmup and cold-cache variants (`--prepare 'echo 3 > /proc/sys/vm/drop_caches'` equivalent on Linux root).
