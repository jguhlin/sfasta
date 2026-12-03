# Candidate codecs and representations

The order is the research priority. A repeatable improvement on a named workload
can justify an opt-in file mode. Compare complete archive bytes and the relevant
access costs for each workload. Keep a record of the candidates that lost, the
tested settings, and the conditions that would justify revisiting them. FASTQ
sequence and quality lanes can choose different settings.

| Priority | Candidate and first workload | Comparison and current evidence |
| --- | --- | --- |
| 1 | Sequence representations before Zstd. Start with transcripts, assemblies, and whole-genome reads. | Compare ASCII, exact masked 2-bit, 4-bit IUPAC, PgRC2-style variable-length packing, and frequency-ranked phrases on the same blocks and at the same Zstd level. Count exact exception, case, and vocabulary bytes. Raw Zstd beat both 2-bit packing and phrases on the held-out transcript data. Packing beat phrases on whole-genome reads. The important remaining control is self-synchronizing packing. [PgRC2](https://academic.oup.com/bioinformatics/article/41/3/btaf101/8051895) |
| 2 | Long nucleotide matches before packing. Start with a repeat-rich assembly, then an ordinary assembly. | Test exact forward matches, then reverse complements. Preserve case and ambiguity bytes. Charge copy instructions and literal bytes, and compare against the best packing from #1 and Zstd with a larger search window. [Approximate LZ77 precompression](https://drops.dagstuhl.de/storage/00lipics/lipics-vol371-sea2026/html/LIPIcs.SEA.2026.16/LIPIcs.SEA.2026.16.html) |
| 3 | Alternating-position quality prediction. Start with native four-value Illumina, then full-resolution reads. | Decode even positions first and predict odd positions from both anchors. Compare the sum of both streams and tables against previous-two rANS at matched geometry. The held-out screen favored previous-two in four corpora, including native four-value NovaSeq. Retain the screen and rerun only when the anchor model or workload changes. [Conditional factorization](https://arxiv.org/abs/2611.37312) |
| 4 | Shared dictionaries for independent frames. Start with read, transcript, and interval queries. | Compare no dictionary, in-file training, and a reusable workload dictionary at 64 KiB, 256 KiB, and 1 MiB. Charge the dictionary and report both cold and warm latency. [Archive access trade-offs](https://arxiv.org/abs/1602.08829) |
| 5 | Related-sequence reference and delta coding. Start with revisions, haplotypes, and related transcript collections. | Start with at most one reference dependency. Compare nearest by k-mers with the cheapest candidate by encoded bytes, including the reference ID and additional retrieval reads. Benchmark in-file references before introducing external reference requirements. [DeepSketch](https://arxiv.org/abs/2202.10584) |
| 6 | Flow-cell-aware quality prediction. Start with Illumina reads with tile and x/y positions. | Add physical neighbourhood statistics to cycle, end, tile and recent-score features. Use the same model with x/y shuffled within tiles. Account for coordinate access and any model bytes at decode time. [Spatial context inspiration](https://arxiv.org/abs/2504.00481) |
| 7 | Small per-file corrections to shared quality tables. Start with full-resolution qualities from different runs or basecallers. | Compare shared, local, and integer-quantized rank-one and rank-two corrections. Account for every correction byte and table construction time. A 4 KiB correction costs about 0.0328 bits per score over a million scores. [PerLIC inspiration](https://arxiv.org/abs/2611.37389) |
| 8 | Parallel decoding with rANS checkpoints. Start with large quality streams. | Compare with independent blocks at the same thread count. Charge checkpoint offsets, coder state, and predictor state. Report throughput, footprint, and retrieval implications. [Recoil](https://arxiv.org/abs/2306.12141) |

## Value of per-file choice

Evaluate the same files, candidate modes, and retrieval budget for three totals.

1. Apply the best single configuration everywhere.
2. Pick the best tested configuration per file, including each file's lane choices.
3. Pick a configuration from a cheap sample and include sampling and selection time.

Include archive headers, indexes, model tables, dictionaries and required
references in each total. Charge shared artifacts once when the selected set can
actually share them. Report the gap between the single configuration and the
per-file oracle, and the remaining gap from the sampled selector. Use existing
Zstd and first-order rANS settings as controls. Keep standalone and repeat-rich
assemblies, transcript FASTA, native four-value FASTQ, and full-resolution FASTQ
in the corpus. Report applicability and bytes by workload as well as aggregate
bytes.
