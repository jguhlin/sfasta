# Masking Interval Specialization on `Vgerm.assembly.fna`

This compares the previous per-base masking payload against a new hybrid per-record masking payload:

- `dense`: byte-per-base `0/1` mask
- `interval`: varint-coded lowercase runs per record
- encoder picks the smaller payload per record

## Corpus characteristics

`Vgerm.assembly.fna`
- records: `138`
- total bases: `178,317,658`
- masked bases: `33,727,667` (`18.91%`)
- masked runs: `424,232`
- average masked run length: `79.5`

That is a good fit for interval encoding.

## Results

| Variant | File size | Delta | Masking bytes | Delta | `faidx` mean |
|---|---:|---:|---:|---:|---:|
| previous | `42,569,499` | baseline | `1,357,589` | baseline | `5.282 s` |
| interval-specialized | `42,310,541` | `-258,958` (`-0.61%`) | `1,098,659` | `-258,930` (`-19.07%`) | `4.831 s` |

## Interpretation

- The new masking payload reduced masking bytes by about `19%`.
- Total file size dropped by about `0.61%` on this corpus.
- Random access did not regress; in this run it improved.
- Conversion time measurements on this pair were noisy enough that they should not be used as the decision point.

## Conclusion

Masking interval specialization is worth keeping.
It is block-local, helps the one corpus class where masking matters, and does not add a random-access penalty.
