# default-dna benchmarks
Datasets:
- `Vgerm.assembly.fna`
- `reads_100k.fastq` (first 100,000 reads from `reads.fastq`)

## Conversion
### vgerm
| variant | size_bytes | ratio_vs_input | elapsed | max_rss_kb |
| --- | ---: | ---: | --- | ---: |
| default | 50261913 | 0.276338 | 0:01.25 | 179048 |
| default-dna | 42610878 | 0.234273 | 0:00.72 | 125288 |

### reads_100k
| variant | size_bytes | ratio_vs_input | elapsed | max_rss_kb |
| --- | ---: | ---: | --- | ---: |
| default | 6264700 | 0.230232 | 0:00.25 | 111468 |
| default-dna | 5878559 | 0.216041 | 0:00.24 | 102084 |

## Random retrieval
### vgerm
| variant | elapsed | max_rss_kb | notes |
| --- | --- | ---: | --- |
| default | 0:00.33 | 146944 | threads=1 |
| default | 0:00.13 | 149144 | threads=8 |
| default-dna | 0:00.26 | 147456 | threads=1 |
| default-dna | 0:00.11 | 149244 | threads=8 |

### reads_100k
| variant | elapsed | max_rss_kb | notes |
| --- | --- | ---: | --- |
| default | 0:00.64 | 4608 | threads=1 |
| default | 0:00.06 | 7680 | threads=8 |
| default-dna | 0:00.34 | 5120 | threads=1 |
| default-dna | 0:00.07 | 11776 | threads=8 |

## Linear sequence scan
### vgerm
| variant | elapsed | max_rss_kb |
| --- | --- | ---: |
| default | 0:00.28 | 24064 |
| default-dna | 0:00.20 | 24064 |

### reads_100k
| variant | elapsed | max_rss_kb |
| --- | --- | ---: |
| default | 0:03.09 | 4608 |
| default-dna | 0:03.17 | 4608 |

Summary:
- On `Vgerm`, `default-dna` is substantially smaller and faster than `default`.
- On `reads_100k`, `default-dna` is smaller and a bit lower-RSS for conversion; random access is better at 1 thread and roughly flat at 8 threads.
- `default-dna` is intended for DNA-centric datasets where the masked 2-bit transform is appropriate.
