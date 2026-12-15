- **Title and byline**
  - Title in your own words, including SFASTA
  - Joseph Guhlin
  - Genomics Aotearoa, Department of Biochemistry, University of Otago, Dunedin 9016, New Zealand

- **Abstract**
  - Summary — which retrieval problem matters, how SFASTA addresses it, strongest measured result
  - Availability and Implementation — Rust library, CLI, Python interface, measured release `v0.4.0-rc.1`, permanent archive URL pending
  - Contact — joseph.guhlin@gmail.com
  - Supplementary Information — input accessions, input and query checksums, individual timings, reconstruction and replay instructions

- **Design points to explain**
  - Exact ID or input ordinal → record group → sequence frames overlapping the requested interval
  - Full identifier check after a hash match
  - Separate sequence and quality frames. What gets read for a 50-base window? What changes for a complete FASTQ record? [Format specification](../FORMAT.md)

- **Benchmark methods**
  - Two public HG002 subsets — 2,000,000 NovaSeq first mates and 40,000 Nanopore pass reads. [Accessions and normalization](../bench_scripts/cram_windows/PAPER_BENCHMARK.md#public-inputs)
  - Comparator — unaligned CRAM 3.1 (uCRAM), 1,000 reads per slice, name and ordinal indexes counted in size
  - Queries — one named 50-base window, 128 named windows, batches of complete records by ordinal
  - Warm — persistent reader. Cold — open and fetch after verified filesystem-cache eviction. Five cold trials per workload and format
  - Correctness — four full FASTQ exports checked per run, all 544 query outputs matched expected digests, including warmups

- **Results to draw from**
  - Median latency for 128 named windows, primary run, SFASTA / uCRAM
    - NovaSeq — warm 3.55 / 15.02 ms, cold 486 / 793 ms
    - Nanopore — warm 1.22 / 14.85 ms, cold 652 / 2,159 ms
  - Indexed sizes, SFASTA / uCRAM — NovaSeq 103.59 / 105.75 MB, Nanopore 884.64 / 891.60 MB. [Size and sequential I/O](../bench_scripts/cram_windows/results/v0.4.0-rc.1/storage.tsv)
  - Single cold Nanopore lookup — uCRAM led in the primary run, SFASTA in the repeat. [Primary timings](../bench_scripts/cram_windows/results/v0.4.0-rc.1/retrieval.tsv) · [Repeat timings](../bench_scripts/cram_windows/results/v0.4.0-rc.1/reconstructed/retrieval.tsv)

- **Interpretation**
  - Which workload benefited consistently across both runs? Where did the ordering change?
  - Limits — one host and rotating disk, two normalized FASTQ subsets, sequential SRA identifiers on NovaSeq
  - Sequential export trade-off — Nanopore export 11.09 s for SFASTA and 5.45 s for uCRAM, one measurement each

- **End matter**
  - Data availability — dataset identifiers, reconstruction steps, permanent deposit URL when available. [Archive contents](archive-readme.md)
  - Funding — none. Competing interests — none declared
  - Acknowledgements and disclosure — [record of AI assistance](working-draft.md)
  - References — your selection of prior work, software and source datasets
