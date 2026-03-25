# FASTQ throughput profile experiment

Dataset:
- `/tmp/sfasta_fastq_presets/reads_100k.fastq`
- output compared against current default on the same file

Candidate profile:
- block size `2048 KiB`
- zstd level `1` for all sequence, quality, IDs, headers, indexes, and seqlocs
- no format changes

Results:

| Metric | Default | Candidate throughput profile | Delta |
| --- | ---: | ---: | ---: |
| Output size | `5,876,597` | `6,790,177` | `+15.5%` |
| Convert wall | `0.24 s` | `0.20 s` | faster |
| Convert RSS | `68,840 KB` | `54,036 KB` | lower |
| Linear dump, 1 thread | `63.9 ms` | `77.0 ms` | worse |
| Linear dump, 8 threads | `74.0 ms` | `70.8 ms` | slightly better |
| Random full-record fetch, 8 threads | `16.2 ms` | `20.8 ms` | worse |

Conclusion:
- This profile is not a good replacement for the current default.
- It improves conversion throughput and threaded linear dump slightly.
- It makes random access worse and increases file size materially.
- Existing `fast` / `fastest` presets are also poor FASTQ throughput choices because their tiny block sizes hurt decode throughput.
- No built-in FASTQ throughput preset should be added on this evidence.
