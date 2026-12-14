# Compressed frames and subsequences

The sequence chunk table stores a decoded byte count and a compressed byte
count for each frame in a group. Summing decoded counts gives coordinates in
the sequence lane. Summing compressed counts gives file offsets relative to
the first frame. A frame may contain several records or only part of one.

For example, take a FASTQ record with the sequence `ACGT` repeated 20,000
times. With `sfa convert --rg-random --raw-sequences`, its sequence frames
cover these zero-based, half-open intervals.

| Frame | Decoded interval | Bases |
| ---: | --- | ---: |
| 0 | [0, 32768) | 32768 |
| 1 | [32768, 65536) | 32768 |
| 2 | [65536, 80000) | 14464 |

The window `[32766, 32770)` takes the last two bases of frame 0 (`GT`)
and the first two of frame 1 (`AC`). The result is `GTAC`. The third
sequence frame and the quality lane are outside the requested range.

When a record starts partway through a group's sequence lane, add the
record's lane offset before selecting frames. Always use the stored frame
lengths for this calculation. The [group layout](../file_format.md#group-payload-and-frame-boundaries)
describes where each table begins.
