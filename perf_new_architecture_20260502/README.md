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
