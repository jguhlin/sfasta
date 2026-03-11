# Store-Level Auto-Selection

Compared `a956fa9` (before store-level auto-selection) against current `HEAD` using `sfa convert --archive`.

## Results

| Dataset | Auto-selected change | Before size (bytes) | After size (bytes) | Delta | Before faidx | After faidx | Before convert | After convert |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `Vgerm.assembly.fna` | `sequence: none -> pack2_bit_masked`, `masking: ZSTD -> XZ` | 42310541 | 42169020 | -141521 (-0.33%) | 5.191 s | 5.373 s | 3.96 s | 4.79 s |
| `uniprot_sprot.fasta` | `ids: ZSTD -> XZ` | 64972185 | 64919147 | -53038 (-0.08%) | 19.340 s | 19.313 s | 64.56 s | 88.95 s |

## Notes

- `Vgerm.assembly.fna`
  - masking store shrank from `1,098,659` to `957,138` bytes (`-12.88%`).
  - total file shrank by `141,521` bytes.
  - random access was slightly slower in this run (`~4%`), so masking `XZ` is a size-first choice.
- `uniprot_sprot.fasta`
  - IDs store shrank from `4,030,160` to `3,977,122` bytes (`-1.32%`).
  - total file shrank by `53,038` bytes.
  - random access was unchanged within noise.
- Auto-selection is only applied for archive-family conversions and only when the sampled payload beats the current codec by a minimum threshold.
- `archive-xz` stays explicit and is not auto-mutated.
