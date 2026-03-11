# SeqLoc Archive Tuning on Uniprot

This experiment tests a wider archive layout for the paged `seqlocs` store only:

- baseline archive `seqlocs`: `page_target=1024`, `restart=64`
- candidate archive `seqlocs`: `page_target=4096`, `restart=128`

Other settings were held constant:

- ordinal IDs: `1024/64`
- `id_index`: `4096/4096/64`
- block size: `32768 KiB`
- compression: `ZSTD level 22`

## Result

| Corpus | Baseline size | Candidate size | Delta | `seqlocs` delta | `faidx` mean delta | Recommendation |
|---|---:|---:|---:|---:|---:|---|
| `uniprot_sprot` | `65,975,589` | `65,677,950` | `-297,639` (`-0.45%`) | `-297,639` (`-6.83%`) | `+1.28%` slower | keep current default |

## Interpretation

- Wider `seqloc` pages do shrink the `seqlocs` section.
- The total file-size reduction is small.
- Random access moved slightly in the wrong direction.
- This is worth keeping configurable, but not worth changing the archive preset.
