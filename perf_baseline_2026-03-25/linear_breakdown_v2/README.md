# Linear dump breakdown v2

This reruns the linear breakdown after two changes:

1. `--no-wrap` for `sfa view` and `sfa faidx`
2. a direct full-record sequence decode path in `get_sequence_from_seqloc_into`, which especially helps fixed-layout FASTQ-style data

## Results

| Corpus | Decode Only | `sfa view` | `sfa view --no-wrap` |
| --- | ---: | ---: | ---: |
| `reads_100k.fastq` | `40.1 ms` | `63.7 ms` | `65.1 ms` |
| `Vgerm.assembly.fna` | `193.0 ms` | `237.5 ms` | `226.7 ms` |
| `uniprot_sprot.fasta` | `379.2 ms` | `622.3 ms` | `546.1 ms` |

## Interpretation

- `reads_100k.fastq`
  - current `sfa view` is down from the earlier `74.5 ms` to `63.7 ms`
  - that is the clearest win from the direct full-record decode path
  - `--no-wrap` does not help here; output formatting is not the dominant cost anymore
- `Vgerm.assembly.fna`
  - decode remains the dominant cost
  - `--no-wrap` recovers a small amount of writer overhead
- `uniprot_sprot.fasta`
  - writer/header overhead is still meaningful
  - `--no-wrap` helps materially here, but decode is still the larger share

## Random full-record fetch, fixed-read FASTQ

`reads100k.sfasta`, `200` ordinals, `8` threads:

| Path | Mean |
| --- | ---: |
| `sfasta_random_fetch` | `18.0 ms` |

This is the current direct ordinal full-record fetch path benchmark for the fixed-read FASTQ fixture.
