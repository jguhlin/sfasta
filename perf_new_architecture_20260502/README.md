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
