# New Architecture Checkpoint 2026-05-02

Record-group prototype benchmarked on branch `new-architecture`.

## Format

- Version remains `sfasta` format `1`.
- `sequences_loc` points at the new record-group section when `seqlocs_loc` is absent.
- Records are grouped into compressed ID/header/sequence/quality/metadata lanes.
- The ID index is a bucketed `xxh3` hash table with a 32-bit fingerprint and ordinal.
- Batch `faidx` verifies the returned record ID before emitting a result.

## Sizes

| Corpus | Old sfasta | Record groups | Delta |
| --- | ---: | ---: | ---: |
| Uniprot | `81,303,460` | `82,502,090` | `+1.47%` |
| Vgerm | `42,590,973` | `41,387,431` | `-2.83%` |
| reads100k | `5,876,597` | `6,339,820` | `+7.88%` |

## Linear Output

| Corpus | Command | Old mean | Record-group mean |
| --- | --- | ---: | ---: |
| Uniprot | `sfa view` | `485.6 ms` | `535.4 ms` |
| Uniprot | `sfa view --no-wrap` | `486.7 ms` | `524.9 ms` |
| Vgerm | `sfa view` | `233.8 ms` | `290.9 ms` |
| Vgerm | `sfa view --no-wrap` | `229.5 ms` | `283.8 ms` |
| reads100k | `sfa view --fastq --threads 1` | `66.1 ms` | `52.6 ms` |
| reads100k | `sfa view --fastq --threads 4` | `58.3 ms` | `47.8 ms` |

## Random Access

| Corpus | Command | Old mean | Record-group mean |
| --- | --- | ---: | ---: |
| Uniprot | `sfasta_random_fetch ... 8` | `24.8 ms` | `98.3 ms` |
| Uniprot | `sfa faidx ... --threads 8 --no-wrap` | `58.6 ms` | `109.2 ms` |
| reads100k | `sfasta_random_fetch ... 8` | `16.1 ms` | `37.8 ms` |
| reads100k | `sfa faidx ... --threads 8 --no-wrap` | `49.2 ms` | `42.5 ms` |

## Read

This checkpoint proves the new layout is functional, but it does not hit the
original FASTA linear or Uniprot random-access targets yet. The strongest wins
are FASTQ linear output and Vgerm size. The next architecture step should avoid
inflating whole 512 KiB sequence lanes for sparse random access, likely by adding
independently compressed sequence subchunks inside each group while retaining
group-level ID/header metadata.

## Chunked-Lane Checkpoint

Follow-up changes split sequence and quality lanes into independently compressed
128 KiB subchunks inside each record group. ID, header, and record metadata lanes
remain group-wide. Batch `faidx` now groups hits by record group and reuses
decoded sequence chunks within the batch.

### Sizes

| Corpus | Old sfasta | Chunked record groups | Delta |
| --- | ---: | ---: | ---: |
| Uniprot | `81,303,460` | `86,520,771` | `+6.42%` |
| Vgerm | `42,590,973` | `41,626,976` | `-2.26%` |
| reads100k | `5,876,597` | `6,380,676` | `+8.58%` |

### Linear Output

| Corpus | Command | Old mean | Chunked mean |
| --- | --- | ---: | ---: |
| Uniprot | `sfa view` | `485.6 ms` | `605.2 ms` |
| Vgerm | `sfa view` | `233.8 ms` | `286.7 ms` |
| reads100k | `sfa view --fastq --threads 4` | `58.3 ms` | `49.8 ms` |

### Random Access

| Corpus | Command | Old mean | Chunked mean |
| --- | --- | ---: | ---: |
| Uniprot | `sfasta_random_fetch ... 8` | `24.8 ms` | `76.2 ms` |
| Uniprot | `sfa faidx ... --threads 8 --no-wrap` | `58.6 ms` | `92.6 ms` |
| reads100k | `sfasta_random_fetch ... 8` | `16.1 ms` | `55.1 ms` |
| reads100k | `sfa faidx ... --threads 8 --no-wrap` | `49.2 ms` | `36.5 ms` |

### Interpretation

Subchunking helps `faidx`, especially reads100k, but does not yet solve Uniprot
random access and harms FASTA linear output and protein size. The next likely
direction is adaptive chunking: keep whole-group sequence lanes for small protein
records and use subchunks only for large records or FASTQ quality-heavy data.

## Adaptive-Lane Checkpoint

The next follow-up makes chunking lane-aware:

- Protein-like FASTA groups keep whole-group sequence compression when the group
  has no qualities and record lengths are small.
- Sequence lanes still use 128 KiB subchunks for FASTQ and long-record groups.
- Quality lanes use whole-group compression to recover FASTQ size and streaming
  speed; `faidx` does not emit qualities.

### Sizes

| Corpus | Old sfasta | Adaptive record groups | Delta |
| --- | ---: | ---: | ---: |
| Uniprot | `81,303,460` | `82,663,729` | `+1.67%` |
| Vgerm | `42,590,973` | `41,626,976` | `-2.26%` |
| reads100k | `5,876,597` | `6,377,682` | `+8.53%` |

### Linear Output

| Corpus | Command | Old mean | Adaptive mean |
| --- | --- | ---: | ---: |
| Uniprot | `sfa view` | `485.6 ms` | `552.2 ms` |
| Uniprot | `sfa view --no-wrap` | `486.7 ms` | `522.0 ms` |
| Vgerm | `sfa view` | `233.8 ms` | `297.8 ms` |
| Vgerm | `sfa view --no-wrap` | `229.5 ms` | `299.6 ms` |
| reads100k | `sfa view --fastq --threads 4` | `58.3 ms` | `45.0 ms` |

### Random Access

| Corpus | Command | Old mean | Adaptive mean |
| --- | --- | ---: | ---: |
| Uniprot | `sfasta_random_fetch ... 8` | `24.8 ms` | `84.4 ms` |
| Uniprot | `sfa faidx ... --threads 8 --no-wrap` | `58.6 ms` | `99.7 ms` |
| reads100k | `sfasta_random_fetch ... 8` | `16.1 ms` | `55.7 ms` |
| reads100k | `sfa faidx ... --threads 8 --no-wrap` | `49.2 ms` | `32.1 ms` |

### Interpretation

Adaptive chunking recovers protein size while preserving the reads100k `faidx`
win and improving FASTQ streaming. It still misses the original FASTA linear and
Uniprot random-access targets, which suggests the next experiment should focus
on reducing per-record and per-group decode overhead rather than only changing
chunk size.

## Compact-Metadata Checkpoint

This follow-up replaces fixed 32-byte record metadata entries with varint record
lengths and reconstructs lane starts with prefix sums. It also adds sequence-only
ordinal reads, a sequential streaming group reader for `view`, and a single-open
batch `faidx` path for FASTQ record-group files.

### Sizes

| Corpus | Old sfasta | Compact record groups | Delta |
| --- | ---: | ---: | ---: |
| Uniprot | `81,303,460` | `78,244,814` | `-3.76%` |
| Vgerm | `42,590,973` | `41,626,057` | `-2.27%` |
| reads100k | `5,876,597` | `5,759,579` | `-1.99%` |

### Linear Output

| Corpus | Command | Old mean | Compact mean |
| --- | --- | ---: | ---: |
| Uniprot | `sfa view` | `485.6 ms` | `523.9 ms` |
| Uniprot | `sfa view --no-wrap` | `486.7 ms` | `517.3 ms` |
| Vgerm | `sfa view` | `233.8 ms` | `301.7 ms` |
| Vgerm | `sfa view --no-wrap` | `229.5 ms` | `295.6 ms` |
| reads100k | `sfa view --fastq --threads 1` | `66.1 ms` | `47.7 ms` |
| reads100k | `sfa view --fastq --threads 4` | `58.3 ms` | `46.8 ms` |

### Random Access

| Corpus | Command | Old mean | Compact mean |
| --- | --- | ---: | ---: |
| Uniprot | `sfasta_random_fetch ... 8` | `24.8 ms` | `82.6 ms` |
| Uniprot | `sfa faidx ... --threads 8 --no-wrap` | `58.6 ms` | `110.1 ms` |
| reads100k | `sfasta_random_fetch ... 8` | `16.1 ms` | `62.2 ms` |
| reads100k | `sfa faidx ... --threads 8 --no-wrap` | `49.2 ms` | `27.5 ms` |

### Interpretation

Compact metadata is the first clear size win across all three benchmark corpora
and keeps the FASTQ streaming/random wins. FASTA linear output and Uniprot random
access remain slower than the old layout, so the next experiment should focus on
protein-specific small-record access rather than general record-group metadata.

## Parallel FASTA / Grouped `faidx` Checkpoint

This follow-up makes `sfa view --threads N` work for FASTA by splitting ordinal
ranges across workers and writing completed buffers in range order. It also
groups record-group `faidx` work by candidate group for larger ID batches, while
keeping small batches on the single-worker path to avoid thread/open overhead.

### Correctness

- `sfa view` and `sfa view --threads 4` produced identical SHA-256 output on the
  local proteins artifact.
- `sfa view --no-wrap` and `sfa view --threads 4 --no-wrap` produced identical
  SHA-256 output on the local fragmented-genome artifact.
- `sfa faidx --threads 1` and `sfa faidx --threads 4` produced identical
  SHA-256 output for 100 protein IDs.

### Local Timing Smoke Test

| Corpus/artifact | Command | Mean |
| --- | --- | ---: |
| proteins | `sfa view` | `474.2 ms` |
| proteins | `sfa view --threads 4` | `291.9 ms` |
| proteins | `sfa view --threads 8` | `334.6 ms` |
| fragmented_genome | `sfa view --no-wrap` | `227.8 ms` |
| fragmented_genome | `sfa view --threads 4 --no-wrap` | `387.6 ms` |
| proteins, 100 IDs | `sfa faidx --threads 1` | `17.0 ms` |
| proteins, 100 IDs | `sfa faidx --threads 4` | `11.7 ms` |

### Interpretation

The FASTA threaded view path is a clear win on protein-style small records with
4 threads (`1.62x` faster in this smoke run) and no file-size change. It is not
automatically beneficial for the fragmented-genome artifact, where the extra
worker buffers and file handles cost more than they save. The grouped `faidx`
path preserves output order and exact verification; larger query batches should
benefit most because repeated group decodes are avoided.

## Opt-In Dictionary Chunking Prototype

The existing converter `--dict` option now also trains a record-group sequence
dictionary from the initial sampled records. When a dictionary is present,
protein-like FASTA sequence lanes use 256 KiB chunks instead of whole-group
sequence compression. This is intentionally opt-in until a full corpus benchmark
shows it meets the size threshold; default conversion behavior is unchanged.

## Record-Group Test / Random-Batch Checkpoint

This follow-up makes the test suite record-group-aware, adds record-group stats,
and changes `sfasta_random_fetch` to batch ordinal reads per worker. The batched
path groups ordinals by record group and reuses decoded sequence chunks within
each worker batch.

### Uniprot Smoke Numbers

| Command / artifact | Mean / size |
| --- | ---: |
| default record-group size | `78,244,814` bytes |
| `sfa view --threads 4` | `323.3 ms` |
| `sfasta_random_fetch ... 8` | `77.8 ms` |
| `--dict` record-group size | `83,373,099` bytes |
| `--dict sfasta_random_fetch ... 8` | `77.1 ms` |

### Interpretation

Using `sfa view --threads 4` makes Uniprot linear output faster than the old
single-thread baseline while preserving the compact record-group size win.
Batched ordinal fetches improve Uniprot random access modestly versus the
compact checkpoint (`82.6 ms` -> `77.8 ms`) without changing file size. The
dictionary/chunked protein lane remains opt-in: it reads correctly now, but it
adds about `6.6%` over compact record groups for essentially the same random
access time in this smoke run.

## Sequence-Only Group-Core Checkpoint

This follow-up adds a metadata-only record-group loader for ordinal sequence
reads. Sequence-byte, sequence-window, sequence-length, and batched ordinal
fetches now skip ID/header lane decompression and load only record metadata plus
the sequence chunk table.

### Uniprot Smoke Numbers

| Command / artifact | Mean / size |
| --- | ---: |
| default record-group size | `78,244,814` bytes |
| `sfa view --threads 4` | `308.2 ms` |
| `sfasta_random_fetch ... 8` | `50.9 ms` |
| `sfa faidx --threads 8 --no-wrap` | `169.8 ms` |

### Broader Checks

| Corpus | Command | Mean |
| --- | --- | ---: |
| Vgerm | `sfa view --threads 4` | `460.1 ms` |
| Vgerm | `sfasta_random_fetch ... 8` | `326.8 ms` |
| reads100k | `sfa view --fastq --threads 4` | `48.6 ms` |
| reads100k | `sfasta_random_fetch ... 8` | `17.7 ms` |

### Interpretation

This is a clear keep: Uniprot ordinal random access improves from the previous
batch checkpoint (`77.8 ms` -> `50.9 ms`) with no file-size change, and the
FASTQ linear checkpoint stays within the `5%` acceptance threshold. `faidx`
still needs a separate fix because exact ID verification and FASTA output need
ID/header data.

## Configurable Record-Group Layout Checkpoint

This follow-up wires record-group codecs and random-access layout into the
compression profile table. Experiment profiles can now choose per-lane codecs,
sequence chunk sizes, and record-slab layout through YAML instead of hard-coded
constants. The default record-group behavior is unchanged.

### Uniprot Profile Matrix

| Profile | Size | `sfasta_random_fetch ... 8` | `sfa view --threads 4` |
| --- | ---: | ---: | ---: |
| current default | `78,244,814` | `50.9 ms` | `308.2 ms` |
| `byte_chunk_32k_zstd6` | `82,891,919` | `37.0 ms` | `524.3 ms` |
| `record_slab_64_zstd6` | `82,950,497` | `39.0 ms` | `611.7 ms` |
| `record_slab_32_zstd6` | `84,412,933` | `37.2 ms` | `930.8 ms` |
| `record_slab_64_lz4` | `133,883,708` | `28.5 ms` | `233.3 ms` |

### Interpretation

The best zstd random-access profile now reaches `37.0 ms` within the `+8%`
size budget, but it is not a safe default because linear output regresses too
much. LZ4 gets close to the old random-access target (`24.8 ms`) but is a size
non-starter. The useful outcome is configurability plus a clear next direction:
keep default compact lanes for streaming, and add a separate random-access
accelerator rather than making the primary sequence lane small for everyone.

## Record-Group Preset Checkpoint

This follow-up promotes record-group layout into explicit `sfa convert` presets:
`--rg-compact`, `--rg-balanced`, `--rg-random`, and `--rg-fast-random`.
`--rg-balanced` is the new default; `--profile <yaml>` still provides exact
layout control.

| Preset | Uniprot size | `sfasta_random_fetch ... 8` | `sfa view --threads 4` |
| --- | ---: | ---: | ---: |
| `--rg-compact` | `78,244,814` | `50.9 ms` | `308.2 ms` |
| default / `--rg-balanced` | `80,385,263` | `39.0 ms` | `396 ms` |
| `--rg-random` | `82,891,919` | `37.0 ms` | `524.3 ms` |
| `--rg-fast-random` | `133,883,708` | `28.5 ms` | `233.3 ms` |

The default now favors a more useful random-access baseline while keeping
compact and random-access extremes available as explicit choices.
