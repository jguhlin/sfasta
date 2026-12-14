# Compact ID indexes and FASTQ quality prediction

The default ID index in the 206,197-read NovaSeq fixture fell from 1,253,582 to 841,188 bytes. That saves 3.25% of the archive. On the full two-million-read file it saved 2,000,000 bytes (1.68%). On that file a warm batch of 256 mixed lookups took 12.38 → 12.43 ms, and a batch of 256 missing IDs took 1.42 → 1.20 ms.

The previous writer stored a 16-bit fingerprint and a 32-bit absolute ordinal per row. The new writer stores the ordinal gap from the previous record in the same bucket. All rows use the smallest whole-byte width that fits the largest gap in the archive. This keeps direct access to a bucket and the existing fingerprint collision checks. The reader groups queries by bucket, reads the bucket directory in blocks, and accounts for the size of *decoded* entries when deciding whether to load the whole index. [File format](../../FORMAT.md#record-group-id-hash-index)

## Storage

| Source | Records | Previous index, bytes | New index, bytes | Bytes saved | Reduction in whole archive |
|---|---:|---:|---:|---:|---:|
| NovaSeq sample | 206,197 | 1,253,582 | 841,188 | 412,394 | 3.25% |
| NovaSeq full | 2,000,000 | 12,131,088 | 10,131,088 | 2,000,000 | 1.68% |
| Swiss-Prot sample | 126,469 | 767,022 | 514,084 | 252,938 | 1.31% |
| Swiss-Prot full | 571,282 | 3,493,244 | 2,921,962 | 571,282 | 0.71% |
| Coding DNA, RNA, and lowercase DNA (each) | 17,785 | 108,774 | 73,204 | 35,570 | 0.65% |
| HG002 Nanopore sample | 1,108 | 6,792 | 3,468 | 3,324 | 0.011% |
| Wasp assembly | 138 | 860 | 446 | 414 | <0.001% |
| GRCh38 | 594 | 3,644 | 1,862 | 1,782 | <0.001% |

The two larger files require three bytes per gap. The smaller NovaSeq and Swiss-Prot fixtures fit in two. Every bucket boundary, fingerprint and reconstructed ordinal was compared with the previous writer on all ten archives. Exact storage accounting reconciled to the file size on each. [Fixture sizes](sizes.csv) · [Full-file sizes](full-sizes.csv)

The previous pass modeled variable-length ordinal gaps. On the NovaSeq sample, they saved a further 4,308 bytes over the fixed-width encoding. On the full NovaSeq file, they would save a further 1,220,086 bytes. A separate in-memory benchmark materialized the unique buckets needed for a mixed query. On the full file, absolute rows took 0.025 ms, fixed-width gaps 0.046 ms and variable-length gaps 0.157 ms. Those times isolate bucket decoding and exclude I/O and exact ID verification. [Fixture bucket timings](bucket-timings.csv) · [Full-file bucket timings](full-bucket-timings.csv) · [Variable-length size model](../format/model_index.py)

## Random lookups and subsequences

Times are median milliseconds per batch through the public API. Each process opened a fresh positional reader. The timer covers the query call, including exact ID verification, and excludes archive open, manifest parsing and output serialization. The cold trials evicted the archive's data pages on Linux before opening it. Across all 256 cold trials, `mincore` reported zero resident archive pages before launch. This preserves filesystem metadata and device caches.

| Full source | ID batch | Warm, previous → new | Evicted, previous → new |
|---|---|---:|---:|
| NovaSeq | 1 hit | 0.133 → 0.137 | 0.529 → 0.522 |
| NovaSeq | 256 mixed | 12.384 → 12.430 | 54.465 → 55.050 |
| NovaSeq | 256 misses | 1.423 → 1.197 | 25.547 → 23.796 |
| NovaSeq | 4,096 mixed | 58.025 → 57.805 | 175.851 → 176.312 |
| Swiss-Prot | 1 hit | 0.145 → 0.139 | 0.622 → 0.632 |
| Swiss-Prot | 256 mixed | 15.090 → 14.733 | 70.347 → 70.746 |
| Swiss-Prot | 256 misses | 0.981 → 0.797 | 4.588 → 3.157 |
| Swiss-Prot | 4,096 mixed | 40.905 → 41.371 | 192.568 → 192.623 |

On the smaller NovaSeq fixture, 256 mixed ID lookups took 8.04 → 7.87 ms. On the smaller Swiss-Prot fixture, they took 8.80 → 8.66 ms. The files include individual lookup calls as well as batch calls. Each timed result was checked against the source. [Fixture lookup timings](lookups.csv) · [Full-file warm timings](full-lookups.csv) · [Full-file cold timings and residency](full-cold.csv)

On the existing mixed subsequence workload, NovaSeq took 11.11 → 10.92 ms by ID and 3.89 → 3.92 ms by ordinal. Swiss-Prot took 21.72 → 21.41 ms by ID and 15.05 → 15.09 ms by ordinal. GRCh38 took 11.09 → 10.97 ms by ID. The same matrix includes 1-base queries, clustered and dispersed windows, and slices crossing chunk boundaries. All returned bytes matched their source-derived checksums. [Subsequence and export timings](read-timings.csv)

## Conversion and export

Four-thread conversion of the full NovaSeq file took 1,017.02 → 1,031.65 ms (+1.4%), and full Swiss-Prot took 589.11 → 591.59 ms (+0.4%). For the samples the medians were 129.92 → 128.36 ms on NovaSeq and 153.88 → 155.47 ms on Swiss-Prot. [Fixture conversions](convert-timings.csv) · [Full-file conversions](full-convert-timings.csv)

Sequential export reads the record groups directly. GRCh38 single-thread export took 1.825 → 1.825 s and four-thread export took 1.621 → 1.622 s. For the smaller fixtures, the four-thread timings showed more variation. Swiss-Prot took 43.55 → 47.19 ms and NovaSeq 52.40 → 50.57 ms. Both writers' outputs reproduced the full FASTA or FASTQ at both thread settings on all eight fixtures. Full exports were also checked on the two larger files. All 284 library, CLI, integration and documentation tests passed, including duplicate IDs, gap-width boundaries, multi-block buckets and malformed gaps. [Export timings](read-timings.csv)

## Nanopore qualities

A separate prototype stored each quality byte as a difference from the preceding byte, restarting every 256 positions. The reader recovered exact qualities using parallel prefix sums over groups of 16 bytes. Both profiles used the same index, chunk sizes and Zstd level. The Nanopore archive shrank from 29,786,969 to 28,048,773 bytes (5.84%). Single-thread FASTQ export rose from 72.99 to 85.61 ms and four-thread export from 51.77 to 54.95 ms. Four-thread conversion took 129.31 → 128.19 ms.

On NovaSeq the prototype increased the archive from 12,268,805 to 12,815,711 bytes and single-thread export from 109.31 to 127.37 ms. The production writer retains its existing quality encoding. These experiments preserved every quality byte on both FASTQ fixtures. [Prototype timings](quality-timings.csv) · [Experimental patch](quality-experiment.patch)

## Replay

Use release builds of baseline `cda32c8` and this revision with Rust 1.92. The eight fixtures and source digests are documented in the [preceding pass](../format/README.md#measurement-and-replay). The additional inputs were the entire normalized NovaSeq FASTQ (SHA-256 `b64879c55b727a7ab931146b8a687849ee16de2935116e9d0f7195f9ea86ae9d`) and the full Swiss-Prot FASTA (`2cdab283300b146619de70098a7952e0c65ae61d10768aaca5139b31f1127497`). The measured CLI digests were `546ed0b34ecbe78a743fbd5aa290fe9c49c758c44ac9ed0a2652b770f1c385b1` and `f0c959a9ed0777aa5cf8d3b455337a0057a5e666b318122581bc14385315192c`.

Each timing matrix shuffled workloads, paired the two binaries and excluded warmup round zero from the medians. Fixture ID lookups used CPU 16 and 15 measured pairs. Full-file lookups used CPU 26 with 11 warm or seven cold pairs. The eight-fixture export and subsequence matrix used five pairs on CPU 8 or CPUs 8, 10, 12 and 14. Conversions used four threads on CPUs 16, 18, 20 and 22, with three measured pairs for the fixtures and seven for the full inputs. Measurements ran on the same Threadripper 2990WX.

Set `old_archives` and `new_archives` to directories containing default archives from the respective writers. Set `old` and `new` to their release directories. The full-file runs use directories with the corresponding `short` and `protein` inputs and archives.

```bash
pass=perf_hot_loops_20261214
bash "$pass/masked/build_query_probe.sh" "$old" "$work/old-ranges"
bash "$pass/masked/build_query_probe.sh" "$new" "$work/new-ranges"
python3 "$pass/index/bench_lookup.py" "$inputs" "$old_archives" "$new_archives" \
    "$work/old-ranges" "$work/new-ranges" "$work/manifests" "$work/lookup.csv" --runs 15
# For full files, use --cpu 26 --runs 11 for warm and --cpu 26 --runs 7 --cold for evicted.
python3 "$pass/format/bench_format.py" "$old_archives" "$new_archives" "$queries" "$human_manifest" \
    "$new/sfa" "$work/new-ranges" "$work/reads.csv" --previous-cli "$old/sfa" \
    --previous-probe "$work/old-ranges" --runs 5
python3 "$pass/format/bench_convert.py" "$inputs" "$human_fasta" "$old/sfa" "$new/sfa" \
    "$work" "$work/writes.csv" --sizes "$pass/index/sizes.csv"
# For full files, pass the full input directory, --sizes "$pass/index/full-sizes.csv" and --runs 7.
xxhash=$(rg --files --no-ignore "$new/deps" -g 'libxxhash_rust-*.rlib' | head -1)
rustc +1.92 --edition=2021 -C opt-level=3 "$pass/index/bench_buckets.rs" \
    --extern "xxhash_rust=$xxhash" -o "$work/bench-buckets"
taskset -c 6 "$work/bench-buckets" short "$old_archives/short.sfasta" "$queries/short.mixed.tsv"
```

To reproduce the quality experiment, apply `quality-experiment.patch` with `git apply --unidiff-zero` in a separate checkout of this revision and build its release CLI. Copy `libsfasta/compression_profiles/default.yaml` and add `pre_compression_transform: delta_bytes` to the `record_groups.qualities` config in the copy. Run `bench_quality.py CLI INPUTS ORIGINAL_PROFILE MODIFIED_PROFILE WORK OUTPUT_CSV`.
