# Archive conversion RSS cap on Vgerm

Archive-family conversion now runs a single compression worker with minimal in-flight queueing.

Measured on `Vgerm.assembly.fna`:

| preset | size | wall | max rss (KB) | previous wall | previous max rss (KB) |
|---|---:|---:|---:|---:|---:|
| `--archive` | `42,169,021` | `0:14.07` | `464,936` | `0:11.62` | `818,024` |

Tradeoff:
- RSS drops by about `43.2%`
- wall time increases by about `21.1%`
- output size is unchanged
