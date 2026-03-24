# Conversion queue cap tuning on Vgerm

Changed conversion scheduling so non-archive presets cap compression workers at 4 and size their queues from the active compression worker count rather than the requested CLI thread count.

Current measurements on `Vgerm.assembly.fna`:

| preset | size | wall | max rss (KB) | note |
|---|---:|---:|---:|---|
| `--default-dna` | `42,610,878` | `0:00.73` | `104276` | RSS down from ~`125288`, wall unchanged |
| `--archive` | `42,169,021` | `0:11.62` | `818024` | unchanged in practice; already capped |

This targets the common case where users request a high thread count but the conversion pipeline does not benefit from matching compression-worker fanout.
