# Fast / Fastest Block Size Refresh

Profiles changed:
- `fast`: block size `16 KiB -> 64 KiB`
- `fastest`: block size `8 KiB -> 32 KiB`

The goal was to keep low-compression presets throughput-oriented while avoiding the very small blocks that hurt decode throughput, especially on FASTQ.

Summary:
- The larger blocks did not make `fast` or `fastest` competitive with the current default for linear export.
- They remain materially larger on disk than the default preset.
- They are still useful only as explicit low-compression presets, not as replacements for the current default.
