# RepoWise score history

Scores use RepoWise's production scope. Overall includes Git-derived signals.
Code shape measures the source structure. Deltas compare the scores with the
listed baseline. Earlier reports recorded the analyzer version only.
A revision identifies the code measured before any ledger update.
A held row records an isolated candidate. Raw reports and benchmark tables are
under `target/repowise-audit/` in the local workspace.

| Pass or candidate | Measured revision | Baseline | Status | RepoWise / analyzer | Overall | Δ overall | Code shape | Δ code shape |
|---|---|---|---|---|---:|---:|---:|---:|
| 13 | `a5e9503` | — | Landed | — / 48 | 5.80 | — | 7.20 | — |
| 14 | `b42b8c4` | `a5e9503` | Landed | — / 48 | 5.83 | +0.03 | 7.22 | +0.02 |
| 15 | `3ab61be` | `b42b8c4` | Landed | — / 48 | 5.91 | +0.08 | 7.28 | +0.06 |
| 16 | `90119bf` | `3ab61be` | Landed | 0.64.0 / 48 | 5.92 | +0.01 | 7.42 | +0.14 |
| 17 | `4f9ddf1` | `90119bf` | Landed | 0.64.0 / 48 | 5.96 | +0.04 | 7.58 | +0.16 |
| 18 conversion | `d7e13a7` | `4f9ddf1` | Held | 0.64.0 / 48 | 6.03 | +0.07 | 7.61 | +0.03 |
| 19 model allocation | `419e73b` | `4f9ddf1` | Landed | 0.64.0 / 48 | 5.97 | +0.01 | 7.59 | +0.01 |
| 19 metadata blocks | `926c6df` | `4f9ddf1` | Held | 0.64.0 / 48 | 5.96 | +0.00 | 7.58 | +0.00 |
| 19 reader pair | `3d1ed7d` | `4f9ddf1` | Landed | 0.64.0 / 48 | 5.97 | +0.01 | 7.59 | +0.01 |
| 19 reader and sampling | `9be66a0` | `4f9ddf1` | Landed | 0.64.0 / 48 | 6.02 | +0.06 | 7.61 | +0.03 |
| 19 reader and both FASTA changes | `ef5f415` | `4f9ddf1` | Held | 0.64.0 / 48 | 6.05 | +0.09 | 7.62 | +0.04 |
| 20 calling-thread worker | `c0448a7` | `9be66a0` | Landed | 0.64.0 / 48 | 6.02 | +0.00 | 7.61 | +0.00 |
| 20 direct result reduction | `ce77b2a` | `9be66a0` | Held | 0.64.0 / 48 | 6.02 | +0.00 | 7.61 | +0.00 |
| 20 worker and reduction | `f85adbf` | `9be66a0` | Held | 0.64.0 / 48 | 6.02 | +0.00 | 7.61 | +0.00 |
| 20 reduction and per-query hit sort | `7fdfcd2` | `9be66a0` | Held | 0.64.0 / 48 | 6.02 | +0.00 | 7.61 | +0.00 |
| 20 worker and FASTA buffer reuse | `0c57fab` | `9be66a0` | Held | 0.64.0 / 48 | 6.04 | +0.02 | 7.62 | +0.01 |
| 21 flat ID candidates | `e3a661d` | `c0448a7` | Held | 0.64.0 / 48 | 6.37 | +0.35 | 7.96 | +0.35 |
| 21 flat candidates and group planner | `b19eb75` | `c0448a7` | Held | 0.64.0 / 48 | 6.37 | +0.35 | 7.96 | +0.35 |
| 21 planner and shared byte decoder | `b74fad2` | `c0448a7` | Held | 0.64.0 / 48 | 6.38 | +0.36 | 7.96 | +0.35 |
| 21 shared reader and all singleton buffers | `c35a5b0` | `c0448a7` | Held | 0.64.0 / 48 | 6.40 | +0.38 | 7.97 | +0.36 |
| 21 shared reader and singleton sequence buffer | `6ff6121` | `c0448a7` | Held | 0.64.0 / 48 | 6.34 | +0.32 | 7.93 | +0.32 |
| 22 packed-range first draft | `3e570e2` | `c0448a7` | Held | 0.64.0 / 48 | 5.91 | -0.11 | 7.50 | -0.11 |
| 22 whole-block first draft | `9ecd52d` | `c0448a7` | Held | 0.64.0 / 48 | 5.92 | -0.10 | 7.50 | -0.11 |
| 22 packed-range decoder | `479caab` | `c0448a7` | Landed in bulk | 0.64.0 / 48 | 6.02 | +0.00 | 7.61 | +0.00 |
| 22 whole-block consolidation | `eec2a60` | `c0448a7` | Held | 0.64.0 / 48 | 6.03 | +0.01 | 7.61 | +0.00 |
| 22 eight-quad decoder | `37e28e4` | `c0448a7` | Landed | 0.64.0 / 48 | 6.02 | +0.00 | 7.61 | +0.00 |
| 22 decoder and singleton buffer reuse | `107b4e0` | `c0448a7` | Landed | 0.64.0 / 48 | 6.04 | +0.02 | 7.62 | +0.01 |
| 23 packed-base bulk append | `7ed3e93` | `107b4e0` | Held | 0.64.0 / 48 | 6.04 | +0.00 | 7.62 | +0.00 |
| 23 short table scratch | `6449126` | `107b4e0` | Landed | 0.64.0 / 48 | 6.04 | +0.00 | 7.62 | +0.00 |
| 23 bulk append and short table scratch | `053a4be` | `107b4e0` | Held | 0.64.0 / 48 | 6.04 | +0.00 | 7.62 | +0.00 |
| 23 iterator append and short table scratch | `91405a4` | `107b4e0` | Held | 0.64.0 / 48 | 6.04 | +0.00 | 7.62 | +0.00 |
| 24 capped run scan | `61a96af` | `0d840d8` | Held | 0.64.0 / 48 | 6.08 | +0.04 | 7.66 | +0.04 |
| 24 direct literal lookahead | `f53e043` | `0d840d8` | Held | 0.64.0 / 48 | 6.08 | +0.04 | 7.66 | +0.04 |
| 24 first-mismatch scan | `7983575` | `0d840d8` | Held | 0.64.0 / 48 | 6.08 | +0.04 | 7.66 | +0.04 |
| 24 bounded first-mismatch scan | `97b6d0c` | `0d840d8` | Held | 0.64.0 / 48 | 6.08 | +0.04 | 7.66 | +0.04 |
| 25 quality harness | `816a9be` | `9eb0ae1` | Landed | 0.64.0 / 48 | 6.05 | +0.01 | 7.62 | +0.00 |
| 25 CRAM preparation | `7a30eb0` | `9eb0ae1` | Landed in combined | 0.64.0 / 48 | 6.04 | +0.00 | 7.62 | +0.00 |
| 25 both benchmark harnesses | `aa40252` | `9eb0ae1` | Landed | 0.64.0 / 48 | 6.05 | +0.01 | 7.63 | +0.01 |
| 26 sequence iterator | `bd4fbb3` | `52ca8d8` | Held | 0.64.0 / 48 | 6.09 | +0.04 | 7.68 | +0.05 |
| 27 quad packing | `8bd61e4` | `b346e5e` | Held | 0.64.0 / 48 | 6.05 | +0.00 | 7.63 | +0.00 |
| 27 whole-input packing | `3c53263` | `b346e5e` | Held | 0.64.0 / 48 | 6.05 | +0.00 | 7.63 | +0.00 |
| 27 block-level offset check | `b3a5c79` | `b346e5e` | Held | 0.64.0 / 48 | 6.05 | +0.00 | 7.63 | +0.00 |
| 27 restored RNA loop | `2ccf934` | `b346e5e` | Held | 0.64.0 / 48 | 6.05 | +0.00 | 7.63 | +0.00 |
| 27 out-of-line RNA loop | `9689b72` | `b346e5e` | Held | 0.64.0 / 48 | 6.05 | +0.00 | 7.63 | +0.00 |
| 28 reader parity tests | `1200726` | `cea84f1` | Landed | 0.64.0 / 48 | 6.09 | +0.04 | 7.67 | +0.04 |
| 29 measured CLI coverage | `53db809` | `f4b6dc9` | Held | 0.64.0 / 48 | 6.00 | -0.09 | 7.58 | -0.09 |
| 30 legacy lookup and compact length tests | `15e7963` | `484e742` | Landed | 0.64.0 / 48 | 6.12 | +0.03 | 7.73 | +0.06 |
| 31 CRAM benchmark harness | `a8808f5` | `cd81dba` | Landed | 0.64.0 / 48 | 6.15 | +0.03 | 7.75 | +0.02 |
| 32 random-window benchmark input | `e1b557d` | `053099d` | Landed | 0.64.0 / 48 | 6.17 | +0.02 | 7.77 | +0.02 |
| 33 archive inspection | `a511d74` | `9675190` | Held | 0.64.0 / 48 | 6.28 | +0.11 | 7.85 | +0.08 |
| 33 inspection and conversion diagnostics | `01b22fb` | `9675190` | Held | 0.64.0 / 48 | 6.29 | +0.12 | 7.86 | +0.09 |
| 34 parallel window batches | `969345f` | `930b205` | Held | 0.64.0 / 48 | 6.21 | +0.04 | 7.81 | +0.04 |
| 34 direct iteration | `5bc0b94` | `930b205` | Held | 0.64.0 / 48 | 6.21 | +0.04 | 7.81 | +0.04 |
| 35 planner module | `6b9f2de` | `47a1b34` | Held | 0.64.0 / 48 | 6.22 | +0.05 | 7.81 | +0.04 |
| 35 planner and archive stats | `e750357` | `47a1b34` | Held | 0.64.0 / 48 | 6.27 | +0.10 | 7.87 | +0.10 |
| 35 archive stats | `18b3a20` | `47a1b34` | Landed | 0.64.0 / 48 | 6.22 | +0.05 | 7.82 | +0.05 |
| 35 conversion diagnostics | `22598e9` | `18b3a20` | Held | 0.64.0 / 48 | 6.23 | +0.01 | 7.83 | +0.01 |
| 36 AVX2 masked DNA packing | `020e728` | `cbc2000` | Held | 0.64.0 / 48 | 6.23 | +0.01 | 7.82 | +0.00 |
| 36 AVX2 nibble lookup | `c813748` | `cbc2000` | Held | 0.64.0 / 48 | 6.23 | +0.01 | 7.82 | +0.00 |
| 36 packing and ordinal-window planner | `33452a8` | `020e728` | Held | 0.64.0 / 48 | 6.28 | +0.05 | 7.87 | +0.05 |
| 36 packing and conversion diagnostics | `13420bd` | `020e728` | Held | 0.64.0 / 48 | 6.24 | +0.01 | 7.84 | +0.02 |
| 37 record-group unit test module | `90ed950` | `202c40e` | Landed | 0.64.0 / 48 | 6.56 | +0.34 | 8.04 | +0.22 |
| 38 archive-reader unit test module | `c477af7` | `de3c1cc` | Landed | 0.64.0 / 48 | 6.81 | +0.25 | 8.20 | +0.16 |
| 39 compression and masking unit test modules | `98f7564` | `d267e1d` | Landed | 0.64.0 / 48 | 6.88 | +0.07 | 8.24 | +0.04 |

Pass 19 landed the reader changes and skipped unused FASTA sampling. The
candidate that also reused singleton buffers stayed on hold after repeated
slower four-thread NovaSeq batches.

Pass 20 ran one worker on the calling thread. Four-thread path-based batches
took 2.68–4.06% less time on NovaSeq and 12.02–14.84% less on first-order ONT
in two ten-pair confirmations. Guard workloads showed no repeatable slowdown
above 1% after confirmation. The reduction variants produced no code-shape
gain and did not establish a faster guarded reader.

The FASTA buffer candidate cut conversion time by 12.46–15.46% and peak RSS
by 12.97–15.67% versus the calling-thread revision. It stayed on hold after
two higher-sample runs measured 1.83% and 2.80% slower reused-session NovaSeq
batches versus the pass baseline. The corresponding same-binary controls
were +0.02% and −0.22%. Other runs fell within 1%.

Both the landed worker revision and the FASTA candidate passed 327 tests,
including seven FUSE tests. Thirteen timestamp-normalized archive cases and
the full ONT FASTQ export matched the baseline for both revisions. Raw
measurements and health reports are in `target/repowise-audit/pass20-bench/`.

Pass 21 tested flat ID lookup and contiguous group assignment. Both were
10.05–11.44% slower on one-thread ONT sequence-byte batches in confirmation
runs. Routing whole-sequence byte reads through the ID-window decoder brought
those batches within 1% on the initial two core sets. The shared-reader
revision took 3.63–3.81% longer on one-thread FASTA conversion.

Both buffer-reuse revisions recovered FASTA conversion time. The version
that reused all singleton buffers cut it by 13.23–15.58% and peak RSS by
12.98–14.51% versus the pass baseline. The sequence-only version cut time by
13.84–17.47%. The combined builds were 4.00–5.17% slower than the baseline on
one-thread ONT sequence-byte batches in two further confirmation runs.
Direct comparisons with the shared-reader revision stayed within 1% on that
workload. The shared reader itself was 4.46% and 4.82% slower on the same two
core sets. The sequence-only revision also introduced a high-severity finding
in `RecordGroupWriter`.

Each candidate passed 327 tests, including seven FUSE tests. The extended
fingerprint-collision test, 13 timestamp-normalized archive cases, and full
ONT FASTQ output matched expectations. All five code candidates stayed on
hold under the 1% performance guard. Raw reports are in
`target/repowise-audit/pass21-bench/`.

Pass 22 expanded packed bases directly into a sized output buffer. The
initial parity test introduced a high-nesting finding. The revised test
retained coverage with simpler loops. The range-only and full-block builds
showed repeated slowdowns in FASTQ conversion CPU time or legacy CLI reads.
The eight-quad decoder passed the guards and cut one-thread ONT sequence-byte
batch latency by 26.07–26.24% in two confirmations. The profiled unpacking
loop fell from 102.60 to 23.29 million instructions on the same ONT trace.

The singleton-buffer retry passed on top of the eight-quad decoder. Compared
with the pass baseline, FASTA conversion took 12.95–17.13% less time and peak
RSS fell 13.16–14.18%. ONT sequence-byte batches took 25.50–25.86% less time.
Compared with the decoder alone, the reused NovaSeq sessions were within 1%
in the two primary confirmations. Isolated four-thread ONT byte-batch
rechecks measured −2.01% and +0.23% after mixed results in earlier runs.

The combined revision passed 330 tests, including seven FUSE tests. The
decoder parity tests passed with SIMD disabled. All 13 timestamp-normalized
archive cases and the full ONT FASTQ export matched the baseline. Raw reports
are in `target/repowise-audit/pass22-bench/`.

Pass 23 used a 128-byte buffer for short record-group tables and kept the
8 KiB read batches for larger tables. Warm-cache NovaSeq archive opens took
2.23–2.28% less time in two ten-pair confirmations. The profiled ONT probe
executed 218.07 million instructions versus 222.98 million on the baseline,
including the probe's output digest. Four-thread ONT sequence-byte batches
varied across runs. The final isolated check was +0.10%, and the landed
revision passed the 1% regression guard.

The combined eight-quad append build reduced the instruction count further.
Its one-thread FASTA export took 7.93–11.46% longer in confirmation. An iterator-based append recovered export latency
and cut one-thread ONT sequence-byte batch time by 1.69–2.95% in confirmation.
It stayed on hold after four-thread ONT byte batches took 2.60% and 6.25%
longer on a tested core set.

The landed revision passed 331 tests, including seven FUSE tests. Targeted
decoder and table tests passed with default features disabled. All 13
timestamp-normalized archive cases and full ONT FASTQ output matched the
baseline. Raw reports are in `target/repowise-audit/pass23-bench/`.

Pass 24 tested four RLE encoders with the same bitstream. All four cleared
the high-severity finding in `compress_rle` and passed the high-severity
gate. Each exceeded the 1% performance guard in two ten-pair confirmations.

The capped run scan cut mixed-block encode time by 35.46–36.04% and custom
4 MiB RLE archive conversion time by 1.29–1.57%. Encoding 1 MiB literal
blocks took 1.05–1.63% longer, with same-binary controls within 1%.

The direct lookahead cut encode time by 18.40–19.15% on run-heavy blocks,
36.51–36.75% on literal blocks, and 53.87–54.39% on mixed blocks. Custom
archive conversion took 1.97–2.11% less time. In default one-thread
conversion, CPU time rose by 3.29–4.26% for FASTA and 1.43–1.74% for FASTQ.
Callgrind counted about 838.8 million instructions for both one-thread
FASTA builds. The instruction count did not explain the measured CPU
time increase.

The first-mismatch scan sped up all six encoder cases and added 1.66–1.96%
to custom archive conversion time. The bounded first-mismatch scan cut
run-heavy encode time by 19.36–19.80% and mixed encode time by 35.76–36.26%.
In targeted rechecks, encoding 32 KiB literal blocks took 1.12–1.28% longer.
The corresponding same-binary controls were +0.18% and +0.28%.

All four revisions passed 333 tests, including seven FUSE tests each.
The deterministic RLE corpus and custom RLE archive matched byte for byte
after archive timestamp normalization. All 13 other normalized archive
cases and the full ONT FASTQ export also matched. The production source
retains the baseline scores of 6.04 overall and 7.62 for code shape.
Raw results are in `target/repowise-audit/pass24-bench/`.

Pass 25 split the representative-quality and CRAM preparation harnesses
into stages. Both targeted high-severity findings cleared and the combined
revision passed the high-severity gate.

On 16,384 FASTQ records, quality preprocessing CPU time fell by
38.34–38.49% and CRAM normalization CPU time fell by 18.32–18.50% in two
ten-pair confirmations. CRAM screen and full runs took 0.00–0.58% longer
on the wall clock. The full quality harness measured −0.24% and +1.06%
wall time and −4.63% and +1.61% Python process CPU time. An isolated
ten-pair recheck measured −0.43% wall time and −0.87% CPU time. Its
same-script control measured −0.41% wall time and +0.18% CPU time.

The runs used identical SFASTA, Python binding, samtools, and CRAM helper
binaries. The command sequences, report fields independent of runtime
measurements, normalized FASTQ, timestamp-normalized SFASTA archives,
CRAM archives, and sidecars matched. The normalizer and missing-training
timing checks passed. The CRAM driver passed its fixture and all 24
stored smoke traces, which also matched for every setting in the
generated full-run manifest. Raw results are in
`target/repowise-audit/pass25-bench/`.

Pass 26 separated ordinal selection from decoding and skipped redundant
legacy reader work. It cleared both high-severity findings in
`Sequences::next` and passed the high-severity gate. RepoWise emitted
one new low-severity size warning for the test fixture builder.

In two ten-pair confirmations, full legacy linear scans took
4.14–5.07% less time and metadata-only scans took 4.17–5.10% less time.
Seeded legacy and record-group iterator cases stayed within 1%.
Callgrind counted 71.16 million instructions before and 63.50 million
after on the legacy metadata probe, including output serialization.

Default one-thread FASTA conversion took 3.45–4.22% longer on the wall
clock and used 3.95–4.79% more CPU time in two ten-pair confirmations.
The matching same-binary CPU controls were +0.03% and −0.33%. Callgrind
counted about 838.8 million instructions in both FASTA builds. The
instruction count did not explain the slowdown. The candidate stayed
on hold under the 1% guard.

All 334 workspace tests passed, including seven FUSE tests. Iterator
digests, all 13 timestamp-normalized archive cases, and the full ONT
FASTQ export matched. The query guard rechecks, index probes, and FUSE
copy and seek checks passed. Raw runs and reports are in
`target/repowise-audit/pass26-bench/`.

Pass 27 compared masked 2-bit encoders with identical output. The two
initial candidates used four-base packing with either the existing
chunk dispatch or one scan over the whole input. In ten-pair releases,
canonical 32 KiB RNA packing took 9.84–13.03% longer with chunk dispatch
and 15.83–15.88% longer with the whole-input loop.

Checking escape-offset bounds once per input cut canonical DNA packing
time by 17.22–29.13% across the two sizes and confirmation core sets.
The 32 KiB canonical RNA case still took 3.18–3.90% longer. Restoring the
original RNA loop increased the instruction count on the canonical
1 MiB RNA probe from 310.49 million to 375.23 million. Keeping that loop
out of line restored the count to 310.49 million.

The out-of-line candidate cut one-thread synthetic FASTA conversion
wall time by 1.52–2.28% and CPU time by 1.41–2.08%. Callgrind counted
726.56 million conversion instructions versus 838.81 million on the
baseline. The canonical 32 KiB RNA probe took 3.17–3.27% longer in
two focused rechecks with same-binary controls of −0.23% and −0.69%.
All candidates stayed on hold under the 1% guard.

All five revisions passed the high-severity gate and 333 workspace
tests each, including seven FUSE tests. Targeted tests with SIMD
disabled passed. Raw DNA and RNA streams, all 13 timestamp-normalized
archive cases, and the full ONT FASTQ export matched. Raw runs and
reports are in `target/repowise-audit/pass27-bench/`.

Pass 28 split read-session parity into path-open and shared-reader tests.
Both use the existing deterministic fixture and sequential reference.
They cover the same five backends, cache and metadata checks, and two
passes over each of the four retrieval APIs. RepoWise cleared the
high-severity test-size finding, and the high-severity gate passed.

All 332 workspace tests passed, including seven FUSE tests. Matched
release builds produced byte-identical CLI and translator binaries
on the first attempt. Conversion, export, lookup, and FUSE copy and
seek checks passed. The installed artifacts kept their original
checksums. Raw results are in `target/repowise-audit/pass28-bench/`.

Pass 29 measured all nine CLI source files exercised by the instrumented
integration suites. The existing tests covered 64 of 143 executable lines
in `sfa/src/main.rs` (44.76%). Regressions for disabled subcommands and
strict list errors raised this to 76 of 143 lines (53.15%). Across the
CLI, measured line coverage rose from 65.90% to 66.43%.

In the scratch index, both reports cleared the `main.rs` untested-hotspot
finding. The coverage report exposed two high-severity findings in
`sfa/src/view.rs`, where 73 of 349 lines were covered (20.92%). The
complete CLI report scored 6.00 overall and 7.58 for code shape both
before and after the new tests. The report and test revision stayed on
hold under the score gate. Production measured 6.09 overall and 7.67
for code shape before coverage ingestion in the scratch index.

The candidate passed 334 workspace tests, including seven FUSE tests.
The uninstrumented CLI and translator matched their baseline builds
byte for byte and passed conversion, lookup, and FUSE smoke checks.
The installed artifacts kept their original checksums. Raw coverage,
commands, and RepoWise reports are in `target/repowise-audit/pass29-bench/`.

Pass 30 separated the legacy lookup assertions from the four-case worker
and I/O mode matrix. It also replaced the repetitive compact-length
fixture with a table describing the original four groups. Both targeted
findings cleared. The high-severity gate passed.

All 332 workspace tests passed, including seven FUSE tests. Matched
release builds produced byte-identical CLI and translator binaries.
Conversion, export, lookup, and FUSE copy and seek checks passed.
The installed artifacts kept their original checksums. Raw results
are in `target/repowise-audit/pass30-bench/`.

Pass 31 grouped matched-budget comparisons by workload and split request
sampling, FASTQ scanning, and digest generation. All three targeted
structure findings cleared, and the high-severity gate passed.

In two ten-pair confirmations, manifest generation on 16,384 NovaSeq reads
took 1.88–2.20% less wall time and 1.87–2.27% less CPU time. Report wall time
fell by 61.03–61.23% on the 74-row fixture and 97.43–97.48% on the 1,154-row
fixture. The median wall and CPU differences in the confirmation controls
were within 1%.

Both reports and all three manifest files matched byte for byte. The
cached-manifest and short-read checks passed, along with 24 stored
CRAM/SFASTA smoke traces and all 332 workspace tests, including seven FUSE
tests. Matched release builds produced byte-identical CLI and translator
binaries. Conversion, export, lookup, and FUSE copy and seek checks passed.
The installed checksums matched. Raw results are in
`target/repowise-audit/pass31-bench/`.

Pass 32 separated lookup mode selection from stream and ordering options.
The request loader now reads the two columns directly instead of collecting
each row into a vector. The targeted findings cleared and the high-severity
gate passed. Ordered requests, CLI results, and diagnostics matched.

In two ten-pair confirmations, the loader took 15.35–16.40% less time on
10,000 rows and 22.86–23.38% less on one million rows. The largest
same-binary loader control was 1.09%. The 10,000-window packed lookup stayed
within 0.66% on wall time, process CPU time, and reported retrieval latency.

All 332 workspace tests passed, including seven FUSE tests. Matched
release builds produced byte-identical CLI and translator binaries.
Conversion, export, lookup, and FUSE copy and seek checks passed.
The installed checksums matched. Raw results are in
`target/repowise-audit/pass32-bench/`.

Pass 33 moved archive inspection into its own module and reused the loaded
legacy header index. The combined revision also split conversion diagnostics
by layout. Both passed the high-severity gate. Tracing showed header index
loads fell from two to one per stats invocation. In two ten-pair
confirmations, the combined revision took 7.03–7.64% less wall time on the
indexed legacy fixture.

Single-threaded FASTA conversion took 2.20–3.98% longer with the combined
revision and 3.97–5.05% longer with just the library change. The corresponding
same-binary controls stayed within 0.87% on this workload. Both revisions
stayed on hold under the 1% speed guard.

Both revisions passed all 332 workspace tests, including seven FUSE tests.
Fast and exact stats output, malformed archive diagnostics, conversion
debug output, the 13 timestamp-normalized archive cases, and the full ONT
FASTQ export matched the baseline. The installed checksums matched. Raw
results are in `target/repowise-audit/pass33-bench/`.

Pass 34 assigned contiguous ranges directly to ordinal-window workers and
cleared the planner finding. Both versions reduced allocations from 16,442
to five in the 16,384-request planner probe. Worker assignments matched
across 3,612 cases, including both sides of the sharding threshold.

In two ten-pair confirmations per revision, the four-worker reused-session
batch took 59.38–59.76% less wall time, with same-binary controls within
0.92%. The 4,096-window NovaSeq and ONT batches took 2.11–3.42% less time.

Single-threaded FASTA conversion took 3.88–4.00% longer with the first
revision and 3.94–4.62% longer with direct iteration. Both revisions stayed
on hold under the 1% speed guard.

Both revisions matched reused-session and path-based retrieval results and
passed all 332 workspace tests, including seven FUSE tests. The preload
translator builds matched byte for byte and the installed checksums
matched. Raw results are in `target/repowise-audit/pass34-bench/`.

Pass 35 checked two ways to recover the window batch speedup. Callgrind
counted about 838.8 million instructions in single-threaded FASTA conversion
with both the baseline and the held pass 34 CLI. Thin LTO increased the
baseline conversion wall time by 4.48–5.01%.

Moving the planner into a private module cut 16,384-window batch wall time
by 51.33–52.24% and brought the final FASTA wall and CPU measurements
within 1%. Single-threaded FASTQ conversion took 3.75–5.57% longer in two
confirmations. Adding the accounting change to that planner also slowed
fast NovaSeq stats by 6.66–8.93% in two confirmations. Both stayed on hold.

The standalone accounting change landed. The indexed legacy stats command
took 3.64–6.89% less wall time in the longer confirmations, and tracing
showed header index loads fall from two to one. Focused rechecks put fast
NovaSeq stats and the four-worker reused-session guard within 1% on
two core sets. FASTA and FASTQ conversion, export, and FUSE guards passed.

Splitting conversion diagnostics cleared its findings and preserved the
debug output. Single-threaded FASTQ conversion took 2.62–3.47% longer
against the landed accounting revision in two interleaved confirmations.
The same-binary controls stayed within 0.53% on wall time. The diagnostics
revision stayed on hold.

The landed revision passed 332 workspace tests, 11 release Python binding
tests, 13 timestamp-normalized archive cases, and full ONT FASTQ export
parity. Stats output and error diagnostics matched. Installed checksums
matched. Raw results are in `target/repowise-audit/pass35-bench/`.

Pass 36 tested AVX2 masked DNA packing for blocks of 32 uppercase bases.
The scalar path handles exceptions and partial blocks. The original
revision cut single-threaded conversion wall time by 9.10–9.49% on the
variable-length FASTQ fixture, 6.06–7.63% on the NovaSeq prefix, and
22.79–23.80% on the FASTA fixture in two ten-pair confirmations. The DNA
packing probe took 91–92% less time on canonical DNA and 49–50% less on
DNA with sparse exceptions. The 32 KiB and 1 MiB RNA rechecks cleared the
slowdown guard.

Longer timings brought the original four-worker NovaSeq window lookup
within the slowdown guard. Fast NovaSeq stats took 4.22–6.64% longer on two
core sets, with same-binary wall controls of −0.62% and +0.13%. The nibble
lookup variant cut variable-length FASTQ conversion wall time by 8.36–8.47%
and had two four-worker NovaSeq lookup runs that took 2.38–3.47% longer.
Its stats results varied across core sets. Both packing revisions stayed
on hold under the 1% speed guard.

The planner cut elapsed time for a reused-session batch of 16,384 ordinal
windows by 51.95–57.43% in two confirmations with same-binary controls
within 1%. All 3,612 worker assignments matched. Two single-threaded FASTA
timings took 1.02–1.79% longer than the original packing revision. The
diagnostics revision matched debug output and kept the single-threaded
conversion gains. Its legacy lookup checks varied across core sets. Both
follow-up revisions stayed on hold with packing.

All four candidates passed the high-severity gate. Both packing revisions
and the diagnostics revision passed 334 workspace tests, including seven
FUSE tests. The non-SIMD masked-packing tests passed. Both packing
revisions matched the 13 timestamp-normalized archive cases. The original
packing and diagnostics revisions also passed 11 release Python binding
tests and matched the full ONT FASTQ export. The installed checksums
matched. Raw results are in `target/repowise-audit/pass36-bench/`.

Pass 37 moved 52 record-group unit tests and their private fixtures into
the record-group test module. All discovered test names matched the
baseline. The production code-shape score rose from 7.82 to 8.04 and the
high-severity gate passed.

Matched Fat LTO release builds produced byte-identical CLI, preload
translator, and Python extension binaries. The standalone query and
window probes matched after removing static symbols and build IDs. Paired
lookup runs showed no repeatable slowdown above 1%.

All 332 workspace tests passed, including seven FUSE tests, along with
11 release Python binding tests. All 13 timestamp-normalized archive cases
and the full ONT FASTQ export matched. Conversion, stats, lookup, and
preload copy and seek checks passed. The installed checksums matched.
Raw results are in `target/repowise-audit/pass37-bench/`.

Pass 38 moved 39 archive-reader unit tests and their fixtures into a
dedicated test module. All discovered test names matched, and the three
updated fixture paths resolved to the original files. The production
code-shape score rose from 8.04 to 8.20 and the high-severity gate passed.

Matched Fat LTO release builds produced byte-identical CLI, preload
translator, and Python extension binaries. The standalone lookup and
window probes matched after removing static symbols and build IDs, and
their retrieval results matched on the benchmark fixtures.

All 332 workspace tests passed, including seven FUSE tests, along with
11 release Python binding tests. All 13 timestamp-normalized archive
cases and the full ONT FASTQ export matched. Conversion, stats, lookup,
and preload copy and seek checks passed. The installed checksums matched.
Raw results are in `target/repowise-audit/pass38-bench/`.

Pass 39 moved 45 compression and masking test definitions into dedicated
test modules. All discovered test names and fixture literals matched the
baseline. Code shape rose from 8.20 to 8.24 and the high-severity gate
passed.

Matched Fat LTO release builds produced byte-identical CLI, preload
translator, and Python extension binaries. The standalone lookup and
window probes matched after removing static symbols and build IDs, and
their retrieval results matched on the benchmark fixtures.

All 332 workspace tests and 11 release Python binding tests passed.
With default features disabled, 34 compression and nine masking tests
passed. All 13 timestamp-normalized archive cases and the full ONT FASTQ
export matched. Conversion, stats, lookup, and preload copy and seek
checks passed. The installed checksums matched. Raw results are in
`target/repowise-audit/pass39-bench/`.
