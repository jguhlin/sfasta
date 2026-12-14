# Random access and sequential export

Against `44da72e`, four-thread export of the full 3.26 Gbp GRCh38.p12 reference fell from 5.00 to 3.47 seconds. The 178.3 Mbp wasp assembly fell from 251 to 144 ms, and Nanopore FASTQ export fell from 74 to 53 ms. For NovaSeq, looking up 256 mixed IDs fell from 9.39 to 7.31 ms, and returning their subsequences fell from 13.00 to 10.71 ms.

## Sequential view

Each cell is the median time in milliseconds before → after. FASTA uses the default 80-column wrapping. FASTQ includes headers and qualities. Both binaries read the same archive and wrote to `/dev/null` for timing. Each binary and thread setting also streamed its complete output through an independent SHA-256 check.

| Source | One thread | Four threads | Four-thread speed ratio |
|---|---:|---:|---:|
| Human reference, 3.26 Gbp | 4,968 → 4,828 | 5,004 → 3,467 | 1.44× |
| Wasp assembly, 178.3 Mbp | 242.74 → 235.33 | 251.22 → 143.69 | 1.75× |
| Coding DNA | 19.39 → 18.31 | 18.30 → 17.28 | 1.06× |
| Coding RNA | 19.19 → 18.23 | 21.45 → 18.89 | 1.14× |
| Lowercase coding DNA | 45.09 → 43.58 | 42.42 → 27.63 | 1.54× |
| Swiss-Prot | 83.97 → 81.14 | 47.65 → 48.51 | 0.98× |
| NovaSeq short reads | 102.59 → 101.56 | 50.85 → 53.48 | 0.95× |
| HG002 Nanopore long reads | 67.37 → 66.95 | 74.05 → 52.97 | 1.40× |

The previous scheduler accumulated complete groups until a job reached 8,192 records. GRCh38 has only 594 records, including a chromosome of 248,956,422 bases. Its entire export ran serially even when four threads were requested. The new scheduler also accounts for sequence bytes. It can distribute a long FASTA record in a single-record group across workers in 4 MiB fragments. Each fragment uses its record-relative starting column, and the writer drains results in order. FASTQ scheduling keeps sequence and quality together. The 80-column FASTA writer also copies complete lines in blocks.

A separate 21-pair four-thread check measured 17.34 → 15.18 ms on DNA and 17.64 → 16.67 ms on RNA. Swiss-Prot was 42.09 → 43.14 ms and NovaSeq was 48.60 → 49.36 ms. The small export slowdowns on those two inputs persisted at about 2% in the confirmation. [Export and individual-lookup samples](access-timings.csv) · [Four-thread confirmation](export-confirmation.csv)

## Random ID lookups and subsequences

The first column times a series of individual `lookup_ordinal` calls on one newly opened reader. The remaining columns time a single batch API call on a fresh reader. Times are milliseconds per entire request list and exclude archive opening, parsing the manifest and serializing results.

| Source | Individual ID lookups | Batch ID lookup | Slices by ID | Slices by ordinal |
|---|---:|---:|---:|---:|
| Human reference, 512 requests | 1.90 → 1.06 | 1.85 → 1.04 | 45.48 → 44.27 | 44.74 → 43.72 |
| Wasp assembly, 256 requests | 0.28 → 0.23 | 0.26 → 0.21 | 4.75 → 4.72 | 4.79 → 4.67 |
| Coding DNA | 2.08 → 1.79 | 1.85 → 1.67 | 4.52 → 4.34 | 2.96 → 2.94 |
| Coding RNA | 2.09 → 1.76 | 1.75 → 1.60 | 4.56 → 4.42 | 2.94 → 2.90 |
| Lowercase coding DNA | 2.08 → 1.76 | 1.81 → 1.67 | 21.32 → 21.14 | 20.46 → 20.52 |
| Swiss-Prot | 10.37 → 9.17 | 9.27 → 8.20 | 23.65 → 22.49 | 16.33 → 16.13 |
| NovaSeq short reads | 10.32 → 7.89 | 9.39 → 7.31 | 13.00 → 10.71 | 3.46 → 3.44 |
| HG002 Nanopore long reads | 0.80 → 0.72 | 0.64 → 0.63 | 3.96 → 3.93 | 3.59 → 3.55 |

The seven smaller fixtures reuse the [second pass's manifests](../masked/README.md). Each mixed workload has 256 requests of 1, 31, 257 or 1,000 bases or residues, with shorter records clipped. The human workload samples uniformly over valid window starts for each width, includes 52 misses and 51 deliberate repeats, and returns 177,383 bases from 38 distinct records. Long chromosomes therefore receive a larger share of the human requests.

Dispersed genome slices spent much of their time reading and decompressing sequence chunks. For 512 dispersed 1 kbp windows on the wasp assembly, ID retrieval was 40.12 → 40.36 ms and ordinal retrieval was 40.43 → 40.66 ms. On GRCh38, `faidx` for 16 randomly selected complete records took 194.24 → 192.30 ms including startup and captured output. On NovaSeq, fetching 128 complete records took 29.42 → 28.11 ms. The raw samples also include single lookups, repeated requests in a masked region, chunk-boundary slices and whole records across all seven smaller fixtures. [Query samples](query-timings.csv)

## Profiles and checks

Before the change, decoding variable-length record lengths accounted for 17.16 million of the 62.02 million instructions in the NovaSeq batch ID lookup. The decoder now handles common one- and two-byte lengths inline. The index and chunk-directory readers also read consecutive rows in blocks. Exact ID matching and ordinal bounds checks still run. Callgrind counted 45.02 million instructions for the same lookup after the changes, 27.4% fewer. The equivalent Swiss-Prot lookup fell from 69.14 to 56.90 million.

Single-thread GRCh38 export fell from 61.09 to 58.60 billion instructions. Zstandard's sequence-decompression loop accounted for 53.99 billion in both runs. The larger wall-time gain at four threads comes from sharing that work across cores. The instruction CSV sums exclusive counts across source annotations. Inlined instructions can be attributed to the caller. [Instruction counts](instructions.csv)

The measurements used warm local filesystem caches on an AMD Threadripper 2990WX and release builds with Rust 1.92. Each matrix ran one warmup followed by seven measured rounds, with deterministic workload shuffles and alternating binary order. The smaller-fixture query matrix used CPU 8. The expanded matrix used CPU 16 for single-thread operations and CPUs 16, 18, 20 and 22 for four-thread export. The confirmation used CPUs 0, 2, 4 and 6 and shuffled the four datasets with seed 19 plus the round number. Round 0 in every CSV is the warmup.

Every timed query result was checked against the source, including misses, duplicates, output order and exact slice contents. Both binaries reproduced the complete source-derived FASTA or FASTQ on all eight fixtures at one and four threads. Both GRCh38 exports matched the original 80-column FASTA byte for byte. All 272 library and CLI tests passed, including fragment joins at non-aligned columns, empty records and chunk directories spanning multiple reads. [Expected output digests](checksums.csv)

## Replay

Use the seven [fixture specifications](../fixtures.csv) and the [previous pass's build and archive preparation](../masked/README.md#replay). Use `44da72e` for the previous release and the revision containing this report for the candidate. Compile the range driver from this revision against each standalone release library so that both probes support `scalar-index`. The tested CLI SHA-256 digests were `6568d361054b0e518994f84041283b0988f6c6ecca0f1da551b82717bfa2cd82` and `8188f8885ea3a338dcf492246ce5f623d77e9b94a4da212db9d14f0db5b7edfa`.

The additional source was the full `GCF_000001405.38_GRCh38.p12_genomic.fna`, SHA-256 `e9625574692d38750576848b57bb969d7e7994df4547b2c7e3889fa54770d8ff`. It contains 3,257,319,537 bases. The default four-thread baseline conversion produced a 1,008,614,156-byte archive with 179 record groups. The following commands use the release directories, work directory and seven prepared archives from the previous report.

```bash
pass=perf_hot_loops_20261214
human="$work/human.fa"
cp /mnt/data/data/humans/GCF_000001405.38_GRCh38.p12_genomic.fna "$human"
samtools faidx "$human"
"$before/sfa" convert -t 4 -o "$work/human.sfasta" "$human"
bash "$pass/masked/build_query_probe.sh" "$before" "$work/before-ranges"
bash "$pass/masked/build_query_probe.sh" "$after" "$work/after-ranges"
python3 "$pass/masked/bench_queries.py" "$work/inputs" "$work/archives" "$work/queries" \
    "$before/sfa" "$after/sfa" "$work/before-ranges" "$work/after-ranges" "$work/pass3-queries.csv" --runs 7
python3 "$pass/access/bench_access.py" "$work/inputs" "$work/archives" "$work/queries" \
    "$human" "$work/human.sfasta" "$before/sfa" "$after/sfa" "$work/before-ranges" "$work/after-ranges" \
    "$work/pass3-access" --cpu 16 --four-cpus 16,18,20,22
```
