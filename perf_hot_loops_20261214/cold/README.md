# Cold ID lookups and subsequences

On the full two-million-read NovaSeq file, a cold batch of 256 absent IDs took 23.14 → 6.85 ms. On full Swiss-Prot, 4,096 mixed IDs took 188.51 → 109.63 ms. Both readers used the same archives written by `c2e56ad`.

Opening a record-group archive now reads its group directory and the adjacent hash header through a bounded buffer. When a group's ID, record metadata and sequence chunk table span more than 8 KiB and at most 64 KiB, the reader fetches the prefix in one read. It verifies candidate IDs against the stored bytes and uses the original absolute chunk offsets for subsequences.

File-backed readers also request dense runs of index buckets and record groups ahead of use. Each index or group pass advises at most 32 MiB in pieces of up to 512 KiB. A sequence request can include the first 64 KiB of sequence payload in a group's hint. Isolated requests follow the sparse read path. Linux files use `POSIX_FADV_WILLNEED` and Unix mappings use `MADV_WILLNEED`. Caller-supplied buffers use the directory and group-prefix changes directly.

On Swiss-Prot, 256 mixed IDs required 455 positional reads inside record groups before the change and 179 after it. Four reads initially counted with verification belonged to archive open. Bytes read from those groups rose from 3.55 to 5.91 MiB. On NovaSeq the same query still made 232 index reads and 213 group reads, with 30 advance requests covering 14.1 MiB. The syscall traces were collected separately from the timings. [I/O counts and advised bytes](io-traces.csv)

The main tradeoff appeared on warm batches. The 256 mixed-ID lists took roughly 3% longer on both full files. The 256 already-warm NovaSeq misses rose by 0.19 ms. On one initially cold NovaSeq reader, issuing the mixed list as 256 scalar calls took 55.46 → 56.79 ms, while the batch took 52.56 → 39.63 ms.

## ID lookups

Each cell gives median milliseconds for the previous and current reader. These times cover the query call after opening a fresh positional reader. The singleton here uses the same ID across trials. Mixed lists have one missing ID in every eleven requests. [Cold trials](full-cold.csv) · [Warm trials](full-warm.csv)

| Full archive | Requests | Cold | Warm |
|---|---|---:|---:|
| NovaSeq | 1 hit | 0.558 → 0.456 | 0.131 → 0.104 |
| NovaSeq | 256 mixed | 52.562 → 39.628 | 11.590 → 11.902 |
| NovaSeq | 256 misses | 23.138 → 6.850 | 0.926 → 1.113 |
| NovaSeq | 4,096 mixed | 170.875 → 91.939 | 51.138 → 51.871 |
| Swiss-Prot | 1 hit | 0.596 → 0.456 | 0.130 → 0.120 |
| Swiss-Prot | 256 mixed | 68.153 → 51.386 | 13.623 → 14.017 |
| Swiss-Prot | 256 misses | 3.097 → 2.135 | 0.662 → 0.700 |
| Swiss-Prot | 4,096 mixed | 188.505 → 109.633 | 38.085 → 39.264 |

## Cold open and first hit

Each reader looked up the same 32 uniformly sampled IDs, once per ID. Times are milliseconds. The total columns use each observation’s open time plus its own query time. P95 is the nearest-rank percentile. [Open and query measurements](first-query.csv)

| Full archive | Reader | Median open | Median lookup | Median total | P95 total |
|---|---|---:|---:|---:|---:|
| NovaSeq | pread | 0.915 → 0.839 | 0.501 → 0.401 | 1.418 → 1.227 | 1.691 → 1.479 |
| NovaSeq | buffered | 0.903 → 0.733 | 0.515 → 0.463 | 1.432 → 1.234 | 1.747 → 1.507 |
| NovaSeq | mmap | 1.525 → 1.546 | 0.636 → 0.716 | 2.167 → 2.255 | 2.465 → 2.500 |
| Swiss-Prot | pread | 1.080 → 0.875 | 0.573 → 0.537 | 1.663 → 1.414 | 1.935 → 1.690 |
| Swiss-Prot | buffered | 1.082 → 0.849 | 0.685 → 0.527 | 1.760 → 1.383 | 1.979 → 1.632 |
| Swiss-Prot | mmap | 1.393 → 1.374 | 0.937 → 0.951 | 2.345 → 2.334 | 2.602 → 2.568 |

## Subsequence queries

Median cold query times in milliseconds through the positional reader. The full-file batches contain 256 random windows with widths up to 1,000, repeated IDs and misses. Digest checks cover the returned bytes and their order. The fixture matrix also exercises slices across genome chunks. [Cold subsequences](first-query.csv) · [Warm subsequences and FASTA/Q export](read-timings.csv)

| Archive | By ID | By ordinal |
|---|---:|---:|
| Full NovaSeq | 83.27 → 67.85 | 50.58 → 51.21 |
| Full Swiss-Prot | 108.45 → 85.75 | 64.15 → 63.93 |
| NovaSeq sample | 33.89 → 14.57 | 27.10 → 26.92 |
| Swiss-Prot sample | 36.47 → 28.30 | 44.29 → 44.48 |
| Coding DNA | 9.56 → 6.29 | 8.47 → 8.52 |
| RNA | 9.18 → 6.26 | 7.95 → 8.01 |
| Masked DNA | 9.55 → 5.93 | 7.59 → 7.61 |
| Nanopore reads | 30.14 → 30.17 | 29.52 → 29.56 |
| Wasp assembly | 9.26 → 9.20 | 9.13 → 9.12 |
| GRCh38 | 68.86 → 67.72 | 67.71 → 67.92 |

The single-thread and four-thread exports reproduced the source FASTA/Q checksums on all eight fixtures. On GRCh38 the median single-thread time was 1762.38 → 1769.51 ms. The four-thread time was 1598.11 → 1595.37 ms. [Export trials](read-timings.csv)

## Measurement and replay

The Linux 6.8 host used a Samsung 970 EVO NVMe drive and an AMD Ryzen Threadripper 2990WX. Each cold timing evicted only the tested archive using `POSIX_FADV_DONTNEED`. A `mincore` check found zero resident archive pages before all 940 cold launches. Device and filesystem metadata caches stayed under normal OS control. The warm matrix primed the archive data and opened a fresh reader per trial.

Full-file lookup lists used seven measured cold pairs and eleven warm pairs, excluding warmup round zero. The separate cold-open and subsequence matrix used 32 IDs per dataset and backend for first hits and five pairs for each slice workload. Both lookup matrices ran on CPU 26 and alternated the two binaries. Warm fixture queries and sequential exports used five measured pairs. The public APIs' results matched source-derived checksums in every timed case. Single-record and 128-record CLI queries also reproduced the source bytes with one and four threads on auto, buffered, positional and mapped backends.

All 286 library, CLI, integration and documentation tests passed, including the regressions for bounded read-ahead and absolute chunk offsets after buffering. The writer and file layout are shared by both measurements. The corpus, input digests and archive preparation are documented in the [previous pass](../index/README.md#measurement-and-replay).

Build `c2e56ad` and the current revision as standalone release libraries with Rust 1.92. Link the same query driver from this revision against each build. The full input and archive directories contain `short` and `protein`. The fixture archive directory contains the same eight archives used in the previous pass. Run against scratch copies on Linux.

```bash
pass=perf_hot_loops_20261214
bash "$pass/masked/build_query_probe.sh" "$old_release" "$work/old"
bash "$pass/masked/build_query_probe.sh" "$new_release" "$work/new"

python3 "$pass/index/bench_lookup.py" "$inputs" "$archives" "$archives" \
    "$work/old" "$work/new" "$work/manifests" "$work/full-cold.csv" --cold --cpu 26 --runs 7
cat "$archives/"*.sfasta > /dev/null
python3 "$pass/index/bench_lookup.py" "$inputs" "$archives" "$archives" \
    "$work/old" "$work/new" "$work/manifests" "$work/full-warm.csv" --cpu 26 --runs 11
python3 "$pass/cold/bench_first_query.py" "$work/old" "$work/new" "$inputs" "$archives" \
    "$fixtures" "$queries" "$human_manifest" "$work/first" "$work/first-query.csv" --runs 5
cat "$fixtures/"*.sfasta > /dev/null
python3 "$pass/format/bench_format.py" "$fixtures" "$fixtures" "$queries" "$human_manifest" \
    "$new_release/sfa" "$work/new" "$work/read-timings.csv" --runs 5 \
    --previous-cli "$old_release/sfa" --previous-probe "$work/old"
```
