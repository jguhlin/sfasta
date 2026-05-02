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
