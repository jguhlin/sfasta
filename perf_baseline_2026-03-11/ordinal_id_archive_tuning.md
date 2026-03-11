# Ordinal ID Archive Tuning

This experiment tests a more aggressive archive layout for the ordinal ID store only:

- baseline archive IDs: `page_target=1024`, `restart=64`
- candidate archive IDs: `page_target=4096`, `restart=128`

Other archive settings were held constant:

- `seqlocs`: `1024/64`
- `id_index`: `4096/4096/64`
- block size: `32768 KiB`
- compression: `ZSTD level 22`

## Results

| Corpus | Baseline size | Candidate size | Delta | `ids` delta | `faidx` mean delta | Recommendation |
|---|---:|---:|---:|---:|---:|---|
| `uniprot_sprot` | `65,975,589` | `65,585,504` | `-390,085` (`-0.59%`) | `-390,085` (`-9.68%`) | `+0.78%` slower | keep current default |
| `aves_refprot` | `580,928,666` | `579,758,717` | `-1,169,949` (`-0.20%`) | `-1,169,949` (`-4.90%`) | `+1.13%` slower | keep current default |

## Interpretation

- Larger ordinal-ID pages do reduce the `ids` section.
- The total file-size gain is small on these large ragged FASTA corpora.
- Random-access speed moved slightly in the wrong direction.
- The tradeoff is real but weak. It is worth keeping configurable, but not worth changing the archive preset defaults.

## Conclusion

For large ragged FASTA corpora, the current archive ordinal-ID geometry (`1024/64`) is the better default. Wider ordinal-ID pages (`4096/128`) are still available as an explicit tuning knob when size matters more than single-query latency.
