# Masked genome decoding and query performance

On the 178.3 Mbp wasp assembly, single-thread FASTA export fell from 273 to 239 ms. A batch of 512 dispersed 1 kbp subsequences fell from 44.9 to 40.2 ms by ID. When all 512 requests targeted one heavily masked 64 KiB chunk, the same API fell from 60.4 to 0.80 ms. The comparison starts at `7c7ae4f`, the [first performance pass](../README.md).

## Genome queries

Each cell gives median milliseconds per batch, previous → current. The library measurements use a newly opened `pread` reader for each batch. They time the public query call and exclude opening the archive, parsing the manifest and writing the results. Record ordinals are zero-based.

| Requests per batch | Slices by ID | Slices by ordinal |
|---|---:|---:|
| One 1 bp position | 0.171 → 0.163 | 0.171 → 0.162 |
| 256 mixed widths, including missing and duplicate requests | 6.602 → 4.667 | 6.545 → 4.582 |
| 512 dispersed 1 bp positions | 44.011 → 39.145 | 43.861 → 39.242 |
| 512 dispersed 1 kbp windows | 44.919 → 40.165 | 44.686 → 39.700 |
| 256 windows of 2,048 bp straddling 64 KiB boundaries | 43.347 → 39.070 | 43.164 → 38.965 |
| 512 windows of 1 kbp in one heavily masked chunk | 60.440 → 0.801 | 60.262 → 0.727 |

The mixed batch samples records uniformly using widths of 1, 31, 257 and 1,000, clipped to the record length. It includes 26 misses and 26 repeated requests. The dispersed batches sample records of at least 128 KiB uniformly, then choose a position within each. The high-locality batch deliberately selects the first 64 KiB region with at least 50% lowercase bases. An index-only lookup of the 256 mixed IDs took 0.247 → 0.256 ms.

Whole-record `faidx` timings include process startup and output. One genome ID took 3.97 → 4.01 ms. Fetching 128 of the assembly's 138 records took 571.5 → 544.0 ms with captured stdout, or 376.2 → 344.4 ms with an ID file and output to `/dev/null`.

## Other inputs and access patterns

These runs use the same seven [fixtures](../fixtures.csv) and default-profile archives as the first pass. RNA and uppercase DNA use corresponding coding records. FASTQ export includes qualities. Timings are median milliseconds per operation.

| Input | Single-thread export | 128 whole IDs, captured stdout | 256 mixed ID slices | 256 mixed ordinal slices |
|---|---:|---:|---:|---:|
| Genome assembly | 272.68 → 238.99 | 571.49 → 543.98 | 6.60 → 4.67 | 6.55 → 4.58 |
| Swiss-Prot | 82.93 → 83.12 | 35.36 → 34.92 | 22.07 → 22.15 | 14.92 → 14.93 |
| Coding DNA | 18.79 → 18.94 | 8.26 → 7.91 | 4.27 → 4.29 | 2.90 → 2.86 |
| Coding RNA | 18.69 → 18.56 | 8.13 → 8.13 | 4.26 → 4.26 | 2.82 → 2.85 |
| Lowercase coding DNA | 44.11 → 44.27 | 20.53 → 20.54 | 20.48 → 20.55 | 19.28 → 19.29 |
| NovaSeq short reads | 102.02 → 101.83 | 27.26 → 27.14 | 11.46 → 11.47 | 3.31 → 3.31 |
| Nanopore long reads | 65.44 → 65.47 | 27.35 → 27.04 | 3.85 → 3.86 | 3.45 → 3.43 |

Four-thread genome export took 280.63 → 247.04 ms. The fixed-width ordinal API, which writes a contiguous buffer and a validity mask, took 146.79 → 128.73 ms for 2,048 genome windows of 1 kbp. That manifest samples uniformly over all valid window starts, so longer records receive proportionally more requests.

Three additional DNA controls isolate different patterns of escaped bases. Each has sixteen 1 MiB records drawn from the same seeded ACGT sequence and is encoded with `--default-dna`.

| Escape pattern | Single-thread export | 2,048 fixed ordinal windows |
|---|---:|---:|
| N every 257 bases | 10.17 → 10.24 ms | 4.79 → 4.25 ms |
| Lowercase every fifth base | 27.25 → 25.50 ms | 75.88 → 42.28 ms |
| Runs of 192 lowercase bases every 1,024 bases | 26.52 → 22.34 ms | 72.66 → 33.58 ms |

## Where the time went

Masked two-bit frames store lowercase and ambiguous bases as positions and literal bytes. The previous decoder visited every escape separately even for a short slice. The new loop decodes common one- and two-byte position deltas directly and handles runs of 16 consecutive escapes together. It still checks all positions and rejects malformed trailing data, including outside the requested interval.

The read cache already retained the transformed frame. Repeated slices still rescanned its escapes. The cache now tracks the escape bytes rescanned on a retained frame. After that cost reaches the decoded frame's size, the next hit expands the frame into the existing bounded cache. A single small request can still decode just its interval.

Callgrind counted instructions for complete processes on the same archive. “Masked decoder” is the exclusive instruction count summed across source annotations for the range decoder. On export, it fell from 47.6% to 25.0% of total instructions. Zstandard's sequence decompression loop now accounts for 32.4% of export instructions.

| Genome operation | Total instructions, millions | Masked decoder, millions |
|---|---:|---:|
| Export, 1 thread | 3,884.5 → 2,713.0 | 1,848.6 → 677.2 |
| Fetch 128 whole records | 3,947.6 → 2,826.2 | 1,778.2 → 656.5 |
| 512 ID windows in the same masked chunk | 1,207.5 → 6.5 | 1,202.0 → 1.3 |
| 256 ordinal windows crossing boundaries | 570.7 → 384.8 | 325.5 → 139.6 |

## Sampling and verification

The host was a shared AMD Threadripper 2990WX running Linux. Both versions read identical local archives with warm filesystem caches. Each round shuffled the workloads and alternated binary order within pairs. Round 0 warmed both programs and is excluded from the medians. Single-thread runs used CPU 8. Four-thread exports used CPUs 8, 10, 12 and 14. The export and fixed-window matrix used 11 measured rounds, and the ID, ordinal and whole-record query matrix used nine. [Export and fixed-window samples](read-timings.csv) · [Query samples](query-timings.csv) · [Instruction counts](instructions.csv)

Every timed query batch was checked against its input FASTA or FASTQ. The ID and ordinal range checks include result order, row lengths, missing rows and every returned byte. The fixed-width checks cover the contiguous output and validity mask. Full unwrapped exports from both binaries matched the sources for all ten inputs at one and four threads. The library and CLI test suites passed all 269 tests, including malformed escapes outside a requested slice and promotion of a repeatedly accessed frame. [Expected query digests](query-checksums.csv)

## Replay

Use Python 3.11 or newer, Linux `taskset` and Rust 1.92. Build the baseline at `7c7ae4f` and the revision containing this report in separate checkouts with their own release directories. Run `cargo +1.92 build --locked --release -p sfasta` for each CLI, then `cargo +1.92 build --locked --release -p libsfasta` for the standalone range probe. The local build used the same lockfile as the first pass, SHA-256 `ff86807ce14a69ddbcb6c0dced173634dc23b5f4a7ce230eaf3b5e2372ac0a00`. The tested CLI hashes were `77e1799e8c9a92b51240376dcb8c176a35ceee6d351803919ea9d3337595d76a` and `6568d361054b0e518994f84041283b0988f6c6ecca0f1da551b82717bfa2cd82`.

In the commands below, `before` and `after` refer to the respective Cargo release directories. The one-time fixture preparation uses the source paths in the first pass's manifest. Each driver accepts a CPU override for hosts with a different affinity mask.

```bash
tools_dir=perf_hot_loops_20261214/masked
before=/path/to/baseline/release
after=/path/to/current/release
work=$(mktemp -d)
python3 "$tools_dir/../prepare.py" "$work/inputs"
mkdir "$work/archives"
for src in "$work"/inputs/*.{fa,fq}; do
    name=$(basename "$src")
    "$before/sfa" convert -t 1 -o "$work/archives/${name%.*}.sfasta" "$src"
done
bash "$tools_dir/build_query_probe.sh" "$before" "$work/before-ranges"
bash "$tools_dir/build_query_probe.sh" "$after" "$work/after-ranges"
python3 "$tools_dir/query_manifests.py" "$work/inputs" "$work/queries"
python3 "$tools_dir/bench_queries.py" "$work/inputs" "$work/archives" "$work/queries" \
    "$before/sfa" "$after/sfa" "$work/before-ranges" "$work/after-ranges" "$work/queries.csv"
```

The fixed-window measurements used the repository's `manifest_access` driver. Build it against the same library as its corresponding CLI. The read benchmark generates the three masking controls with seed 162 and the fixed-window manifests with seed 20261214, then times exports, whole queries and fixed windows.

```bash
git show 04c79e9:bench_helpers/sfasta_random_fetch/src/bin/manifest_access.rs > "$work/manifest_access.rs"
bash "$tools_dir/build_query_probe.sh" "$before" "$work/before-fixed" "$work/manifest_access.rs"
bash "$tools_dir/build_query_probe.sh" "$after" "$work/after-fixed" "$work/manifest_access.rs"
python3 "$tools_dir/bench_reads.py" "$work/inputs" "$work/archives" \
    "$before/sfa" "$after/sfa" "$work/before-fixed" "$work/after-fixed" "$work/reads"
```
