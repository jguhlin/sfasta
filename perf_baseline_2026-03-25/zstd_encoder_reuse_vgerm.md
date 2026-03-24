# ZSTD encoder reuse and selective long-distance matching

Changes:
- reuse the thread-local ZSTD compressor unless level or dictionary changes
- enable long-distance matching and `window_log(31)` only for high-compression ZSTD levels (`>=19`)

Measured on `Vgerm.assembly.fna`:

| preset | size | wall | max rss (KB) | previous wall | previous max rss (KB) |
|---|---:|---:|---:|---:|---:|
| `--default-dna` | `42,602,635` | `0:00.67` | `103,256` | `0:00.73` | `104,276` |
| `--archive` | `42,169,021` | `0:13.41` | `464,800` | `0:14.07` | `464,936` |

Interpretation:
- compressor reuse removes per-block encoder reconstruction overhead
- disabling LDM for normal/default presets improves throughput and slightly improves size on this DNA corpus
- archive still keeps the heavy ZSTD knobs where they are relevant
