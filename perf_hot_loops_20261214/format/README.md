# DNA run encoding and ID index size

The default GRCh38.p12 archive shrank by 228,972,176 bytes (22.70%). Single-thread export fell from 4.89 to 1.78 seconds, and 512 mixed subsequences by ID fell from 44.38 to 10.21 ms. The previous archive spent 99.95% of its bytes on compressed sequence data and 0.04% on the sequence chunk directory. The change is confined to the representation inside each sequence chunk.

The writer packs four DNA bases per byte and emits one edit interval for each stretch of lowercase DNA or repetitions of another character. The decoder restores the exact input bytes, including mixed case and ambiguity symbols. Subsequence reads only expand the requested bases. The writer switches an individual chunk to verbatim storage before outer compression if its packed bases and edits together would reach the input size. [Wire representation](../../FORMAT.md#two-bit-dna-with-edit-runs)

## Default archive and access results

The two archive columns use decimal megabytes. Each timing is the median in milliseconds for archives produced by the previous and current default writers, in that order. Both archives were read with the same candidate binary. The mixed query requests 512 windows on GRCh38 and 256 on each other dataset. Requests include widths of 1, 31, 257 and 1,000, repeats and misses.

| Dataset | Previous MB | Current MB | Reduction | Export, 1 thread | Export, 4 threads | Slices by ID | Slices by ordinal |
|---|---:|---:|---:|---:|---:|---:|---:|
| GRCh38.p12, 3.26 Gbp | 1,008.614 | 779.642 | 22.70% | 4,886.53 → 1,775.20 | 3,513.71 → 1,608.14 | 44.38 → 10.21 | 44.83 → 10.01 |
| Wasp assembly, 178.3 Mbp | 54.833 | 43.167 | 21.27% | 231.23 → 101.18 | 142.01 → 85.83 | 4.64 → 1.43 | 4.51 → 1.34 |
| Lowercase coding DNA | 6.881 | 5.437 | 20.99% | 42.89 → 18.90 | 24.87 → 19.47 | 20.52 → 3.80 | 19.17 → 2.63 |
| Uppercase coding DNA | 5.435 | 5.435 | 0% | 17.74 → 17.85 | 18.13 → 16.97 | 3.99 → 4.12 | 2.82 → 2.95 |
| Coding RNA | 5.435 | 5.435 | 0% | 17.44 → 17.61 | 15.99 → 15.98 | 4.01 → 4.24 | 2.84 → 3.01 |
| Swiss-Prot | 19.296 | 19.296 | 0% | 80.10 → 80.97 | 45.46 → 45.32 | 20.96 → 21.22 | 14.60 → 14.95 |
| NovaSeq short reads | 12.681 | 12.681 | 0% | 100.46 → 102.29 | 50.53 → 52.95 | 9.89 → 10.23 | 3.39 → 3.57 |
| HG002 Nanopore reads | 29.790 | 29.790 | 0% | 64.84 → 67.09 | 48.94 → 48.61 | 3.83 → 4.07 | 3.44 → 3.64 |

A byte comparison of each of the last five archive pairs found differences only in the creation timestamp. Their timing differences indicate the variation between repeated measurements of identical payloads. Forcing the prototype DNA transform onto the RNA control increased its size from 5.44 to 9.20 MB. The default writer keeps the existing RNA encoding there. [Exact archive sizes and selected transform codes](sizes.csv) · [Read timings](read-timings.csv)

### Wasp subsequences

| Access pattern | Slices by ID, ms | Slices by ordinal, ms |
|---|---:|---:|
| 1 single-base query | 0.157 → 0.084 | 0.141 → 0.084 |
| 512 dispersed single bases | 39.018 → 10.566 | 39.000 → 10.474 |
| 512 dispersed 1,000-base windows | 40.035 → 11.279 | 39.562 → 11.090 |
| 256 windows crossing chunk boundaries | 39.113 → 11.668 | 38.868 → 11.711 |
| 512 windows in one heavily masked chunk | 0.779 → 0.670 | 0.730 → 0.614 |

Index-only lookup of the mixed IDs was 1.08 → 1.04 ms on GRCh38 and 0.20 → 0.21 ms on the wasp assembly. The large gains appear when the reader retrieves sequence bytes. [Query samples](read-timings.csv)

## Conversion

Default four-thread conversion of GRCh38 fell from 11.35 to 10.31 seconds. The wasp assembly fell from 504.11 to 412.75 ms and lowercase coding DNA from 70.99 to 64.79 ms. For the five controls, the medians ranged from 3.3% faster on NovaSeq to 2.9% slower on Swiss-Prot. The short conversion timings use three measured pairs. [Conversion timings](convert-timings.csv)

## ID index experiment

NovaSeq spends 1,253,582 bytes on its ID hash index, 9.89% of this archive. The current index stores a 16-bit fingerprint and 32-bit ordinal per row. Within each bucket, ordinals are already sorted. A model storing the fingerprints together and unsigned LEB128 ordinal differences reduced the index to 836,880 bytes, including bucket offsets and counts. That would save 416,702 bytes (3.29% of the entire archive). Swiss-Prot would save 263,706 bytes (1.37%). A fixed-width alternative using three-byte ordinals for NovaSeq would save 206,197 bytes.

The model reconstructed every fingerprint and ordinal in all eight indexes. Query latency for the proposed representation is unmeasured. The production writer still uses the existing ID index. [Model](model_index.py) · [Per-dataset results](index-model.csv)

## Measurement and replay

Release builds used Rust 1.92 on an AMD Threadripper 2990WX with warm filesystem caches. The baseline writer was `d6af810`. The candidate used the default profile with no transform or geometry overrides. The previous and candidate CLI SHA-256 digests were `8188f8885ea3a338dcf492246ce5f623d77e9b94a4da212db9d14f0db5b7edfa` and `546ed0b34ecbe78a743fbd5aa290fe9c49c758c44ac9ed0a2652b770f1c385b1`.

Reads used one warmup and seven measured rounds. The workload order was shuffled for each round, with paired archive order alternated. Single-thread reads used CPU 8 and four-thread exports used CPUs 8, 10, 12 and 14. Each query opened a fresh reader and timed the public API call, excluding opening the archive and serializing the result. Every query result was checked against a source-derived SHA-256. Both sets of archives also reproduced the complete FASTA or FASTQ at both thread counts. Conversion used one warmup and three measured rounds, with four threads on CPUs 16, 18, 20 and 22. Each output size matched the recorded size. Round zero in the CSVs is the warmup.

Use the seven prepared inputs and query TSVs from the [masked-genome pass](../masked/README.md#replay), and the human FASTA and manifest from the [large-reference pass](../access/README.md#replay). Set `before` and `after` to the respective release directories. The commands below use a fresh work directory for generated archives and output CSVs.

```bash
pass=perf_hot_loops_20261214
mkdir -p "$work/previous" "$work/candidate"
for pair in previous candidate; do
    cli="$before/sfa"
    if [[ "$pair" == candidate ]]; then cli="$after/sfa"; fi
    for ds in genome dna rna masked protein short long human; do
        case "$ds" in
            short|long) source="$inputs/$ds.fq" ;;
            human) source="$human_fasta" ;;
            *) source="$inputs/$ds.fa" ;;
        esac
        "$cli" convert -t 4 -o "$work/$pair/$ds.sfasta" "$source"
    done
done
bash "$pass/masked/build_query_probe.sh" "$after" "$work/ranges"
python3 "$pass/format/bench_format.py" "$work/previous" "$work/candidate" \
    "$queries" "$human_manifest" "$after/sfa" "$work/ranges" "$work/reads.csv"
python3 "$pass/format/bench_convert.py" "$inputs" "$human_fasta" \
    "$before/sfa" "$after/sfa" "$work" "$work/writes.csv"
python3 "$pass/format/model_index.py" "$work"/previous/*.sfasta
```
