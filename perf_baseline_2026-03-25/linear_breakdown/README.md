# Linear dump breakdown

This isolates `sfa view` into:

1. sequence decode only (`sfasta_linear_decode`)
2. FASTA text emission with default line wrapping (`sfa view`)
3. FASTA text emission with effectively no wrapping (`sfa view --line-length 1000000000`)

## Summary

### reads_100k.fastq

| Path | Mean |
| --- | ---: |
| sequence decode only | 38.7 ms |
| `sfa view` default wrapping | 74.5 ms |
| `sfa view` no wrapping | 69.1 ms |

Interpretation:
- decode is about 52% of current linear dump time
- wrapping/text emission is the other major half
- removing wrapping only saves about 5.4 ms (`~7%` of total)

### Vgerm.assembly.fna

| Path | Mean |
| --- | ---: |
| sequence decode only | 256.6 ms |
| `sfa view` default wrapping | 222.1 ms |
| `sfa view` no wrapping | 217.1 ms |

Interpretation:
- this run is noisy, but wrapping cost is small
- large-record DNA linear export is dominated by sequence decode

### uniprot_sprot.fasta

| Path | Mean |
| --- | ---: |
| sequence decode only | 384.0 ms |
| `sfa view` default wrapping | 643.1 ms |
| `sfa view` no wrapping | 605.2 ms |

Interpretation:
- decode is about 60% of current linear dump time
- text emission plus wrapping adds about 220 ms
- removing wrapping recovers about 38 ms (`~6%` of total)

## Takeaways

- FASTQ linear dump is split roughly evenly between decode and text emission.
- Large-reference DNA linear dump is mostly decode-bound.
- Protein FASTA linear dump still spends meaningful time on text/header emission, but decode remains the larger share.
- A no-wrap mode helps a little, but it does not close the gap by itself.
