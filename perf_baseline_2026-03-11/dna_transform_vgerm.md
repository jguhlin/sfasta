# DNA Transform Sweep on `Vgerm.assembly.fna`

Tested archive-style sequence compression on a real DNA reference with ambiguous bases.

## Profiles

- `archive`: baseline `ZSTD level 22`
- `pack3bit_zstd`: sequence `pack3_bit + ZSTD level 22`
- `pack2bit_masked_zstd`: sequence `pack2_bit_masked + ZSTD level 22`

Other settings held constant:
- block size: `32768 KiB`
- `id_index`: `4096/4096/64`
- `seqlocs`: `1024/64`
- `ordinal ids`: `1024/64`

## Results

| Profile | File size | Delta vs archive | Sequence bytes | `faidx` mean | Convert time |
|---|---:|---:|---:|---:|---:|
| `archive` | `45,092,184` | baseline | `43,731,920` | `6.033 s` | `93.25 s` |
| `pack3bit_zstd` | `49,236,888` | `+4,144,704` (`+9.19%`) | `47,876,624` | `5.913 s` | `52.23 s` |
| `pack2bit_masked_zstd` | `42,569,499` | `-2,522,685` (`-5.59%`) | `41,209,235` | `5.939 s` | `60.68 s` |

## Interpretation

- Plain `pack3_bit` is not a good archive transform here. It made the file materially larger.
- The new hybrid `pack2_bit_masked` transform did what we wanted:
  - handled `N`-containing DNA cleanly
  - reduced total file size by `5.59%`
  - reduced sequence bytes by `2,522,685`
  - kept random access essentially unchanged in this run
- Conversion time was also much lower than the plain archive baseline in this run.

## Practical conclusion

`pack2_bit_masked + ZSTD` is worth keeping as an opt-in DNA archive mode.
It is the first sequence transform tested here that gives a real size win on a real ambiguous-base reference without hurting lookup speed in a meaningful way.
