# Random Access Experiments 2026-05-02

Branch: `new-architecture`

Baseline checkpoint: `98cb77a` (`record-group random batch checkpoint`)

## Method

- Build: `cargo build --release --bin sfa --manifest-path sfa/Cargo.toml` and
  `cargo build --release --manifest-path bench_helpers/sfasta_random_fetch/Cargo.toml`
- Random sample: deterministic ordinal sample with seed `7`
- Uniprot: `200` sorted ordinals from `571282` records
- reads100k: `200` sorted ordinals from `100000` records
- Vgerm: all `138` records sampled in sorted random order
- Linear FASTA baseline uses `sfa view --threads 4`
- Random ordinal baseline uses `sfasta_random_fetch ... 8`

## Experiment A: Sequence-Only Group Core

Change: ordinal sequence helpers now load only record metadata plus sequence
chunk tables. They skip ID and header lanes unless the caller needs IDs,
headers, or quality scores.

No file-format change. No file-size change.

| Corpus | Size | Linear command | Linear mean | Random command | Random mean |
| --- | ---: | --- | ---: | --- | ---: |
| Uniprot | `78,244,814` | `sfa view --threads 4` | `308.2 ms` | `sfasta_random_fetch ... 8` | `50.9 ms` |
| Vgerm | `41,626,057` | `sfa view --threads 4` | `460.1 ms` | `sfasta_random_fetch ... 8` | `326.8 ms` |
| reads100k | `5,759,579` | `sfa view --fastq --threads 4` | `48.6 ms` | `sfasta_random_fetch ... 8` | `17.7 ms` |

Additional Uniprot `faidx` check:

| Command | Mean |
| --- | ---: |
| `sfa faidx --threads 8 --no-wrap --ids-file ...` | `169.8 ms` |

## Comparison To Checkpoint

| Metric | Checkpoint | Experiment A | Delta |
| --- | ---: | ---: | ---: |
| Uniprot size | `78,244,814` | `78,244,814` | `0.00%` |
| Uniprot `sfa view --threads 4` | `323.3 ms` | `308.2 ms` | `-4.7%` |
| Uniprot `sfasta_random_fetch ... 8` | `77.8 ms` | `50.9 ms` | `-34.6%` |
| reads100k `sfa view --fastq --threads 4` | `46.8 ms` | `48.6 ms` | `+3.8%` |
| reads100k `sfasta_random_fetch ... 8` | `62.2 ms` | `17.7 ms` | `-71.5%` |

## Decision

Keep Experiment A. It materially improves the targeted Uniprot ordinal random
access path, keeps the compact file size, and does not regress the FASTQ linear
checkpoint beyond the `5%` threshold.

The `faidx` path remains a separate problem because exact ID verification and
FASTA output still require ID/header data. The next useful experiment is a
record-group ID/header checkpoint or a grouped `faidx` path that loads ID/header
metadata once while sharing the sequence-only core for payload reads.

## Experiment B: Record Metadata Checkpoints

Change tested: a v2 record-group payload with compressed metadata checkpoints
every `64` records, allowing sparse ordinal reads to decode only from the
nearest checkpoint instead of reconstructing all record starts in the group.

| Corpus | Size | Linear command | Linear mean | Random command | Random mean |
| --- | ---: | --- | ---: | --- | ---: |
| Uniprot | `78,383,360` | `sfa view --threads 4` | `318.9 ms` | `sfasta_random_fetch ... 8` | `62.5 ms` |

Decision: reject. Size growth was acceptable at `+0.18%`, but random ordinal
fetch regressed from Experiment A (`50.9 ms` -> `62.5 ms`). The extra checkpoint
lane and per-query checkpoint decode did not beat decoding the compact metadata
once per visited group.

## Experiment C: Configurable Record-Group Layouts

Change: record-group lane codecs and random-access layout are now profile-driven
through `CompressionProfile.record_groups`. This keeps zstd as the default
benchmark codec while allowing future profiles to tune lane codecs, chunk sizes,
and record-slab layout without more hard-coded constants.

| Profile | Size | Random mean | View mean | Decision |
| --- | ---: | ---: | ---: | --- |
| `record_slab_64_zstd6` | `82,950,497` | `39.0 ms` | `611.7 ms` | reject as default, useful random profile |
| `record_slab_32_zstd6` | `84,412,933` | `37.2 ms` | `930.8 ms` | reject; near size limit and poor linear |
| `byte_chunk_32k_zstd6` | `82,891,919` | `37.0 ms` | `524.3 ms` | best zstd random/size compromise |
| `record_slab_64_zstd1` | `82,886,079` | `37.0 ms` | `601.0 ms` | no clear win over zstd6 |
| `byte_chunk_32k_zstd1` | `82,672,234` | `38.7 ms` | `523.0 ms` | smaller, slower random than zstd6 |
| `byte_chunk_16k_zstd1` | `84,756,207` | `37.1 ms` | `748.6 ms` | reject; exceeds `+8%` size budget |
| `record_slab_64_zstd6_dict` | `87,707,352` | `44.7 ms` | `662.4 ms` | reject; size and speed both worse |
| `record_slab_64_lz4` | `133,883,708` | `28.5 ms` | `233.3 ms` | reject for size; useful decompression bound |

Additional `faidx` checks:

| Profile | `faidx --threads 8 --no-wrap` |
| --- | ---: |
| `byte_chunk_32k_zstd6` | `100.8 ms` |
| `record_slab_64_lz4` | `85.5 ms` |

Decision: keep the configurable layout/profile plumbing and the experiment
profiles. Do not change the default record-group profile yet: the best acceptable
zstd random profile improves ordinal random fetch (`50.9 ms` -> `37.0 ms`) but
regresses `view --threads 4` too much (`308.2 ms` -> `524.3 ms`). LZ4 proves the
old random-access target is reachable on decompression speed alone, but not
within the size budget.

## Preset Decision

Record-group layout is now exposed as explicit conversion presets:

| Preset | Intended use | Representative Uniprot result |
| --- | --- | --- |
| `--rg-compact` | smallest practical files / old compact behavior | `78,244,814` bytes, random `50.9 ms`, view `308.2 ms` |
| default / `--rg-balanced` | normal use, better random without extreme chunking | `80,385,263` bytes, random `39.0 ms`, view `396 ms` |
| `--rg-random` | faster random access inside normal size budget | `82,891,919` bytes, random `37.0 ms`, view `524.3 ms` |
| `--rg-fast-random` | decompression-speed bound, large files | `133,883,708` bytes, random `28.5 ms`, view `233.3 ms` |

`--rg-balanced` is the new default. `--profile <yaml>` remains the exact
override for record-group layout, and global codec flags still override codecs
while preserving the selected record-group layout.
