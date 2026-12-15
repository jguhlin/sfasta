# Working draft from before journal selection

OpenAI Codex helped implement benchmark and reconstruction scripts, ran the
release-candidate comparisons, and checked the output hashes and timing summaries.
It generated the following manuscript draft, proposed references and table,
and wrote the R script that produced the figure from the timing records.
This file preserves that work for provenance. The journal requires researcher-written
papers. Joseph’s Application Note authoring file and the measured evidence are
available separately. [Authoring file](manuscript.md) · [Benchmark observations](../bench_scripts/cram_windows/results/v0.4.0-rc.1/README.md) · [Journal policy](https://academic.oup.com/bioinformatics/pages/author-guidelines)

## SFASTA for random access to subsequences in compressed FASTA and FASTQ archives

## Abstract

Retrieving 50 bases from a long sequencing read requires locating the read and decoding the portion that contains the requested bases. SFASTA stores FASTA and FASTQ records in input order, with an internal identifier index and independently compressed sequence and quality frames. We evaluated release candidate 0.4.0-rc.1 against indexed, unaligned CRAM 3.1 (uCRAM) on two public human read sets. For batches of 128 named 50-base windows, the median warm-reader latency was 3.55 ms versus 15.02 ms on NovaSeq and 1.22 ms versus 14.85 ms on Nanopore, with SFASTA using 2.05% and 0.78% fewer indexed bytes, respectively. SFASTA also returned these batches faster after filesystem-cache eviction. A second run on the same host reproduced the batch advantage. The ordering for single cold Nanopore lookups reversed between runs.

## Background

A read name, a position in the input file, and an interval within a read identify different things. A caller might need an entire FASTQ record to inspect its quality scores, or only a short sequence window from each of many reads. Existing tools support several forms of access. Pyfastx indexes plain and gzipped FASTA and FASTQ files. SPRING combines FASTQ compression with random access. CRAM 3.1 separates record fields and supports selective decoding through HTSlib. We asked how quickly SFASTA could serve named windows when both it and an unaligned CRAM archive had working name and ordinal indexes at comparable total size. [Du et al., 2021](https://doi.org/10.1093/bib/bbaa368) · [Chandak et al., 2019](https://doi.org/10.1093/bioinformatics/bty1015) · [Bonfield, 2022](https://doi.org/10.1093/bioinformatics/btac010)

## Archive design

SFASTA groups consecutive records and stores their identifiers, header suffixes, sequences, and qualities separately. A group table maps a record's zero-based ordinal to its group. For an exact-name lookup, a hash bucket and a short fingerprint identify candidates. The reader compares the full stored identifier before returning a match. Within a group, the reader uses the record lengths to translate a half-open interval into offsets in the sequence data. It decodes the frames that overlap the interval and joins their overlapping portions in order. A sequence-only query can therefore cross a frame boundary without decoding quality scores. The Rust and Python APIs expose both ordinal and named batch queries. [File format specification](../FORMAT.md) · [Python query interface](../book/src/python.md) · [Rust query interface](../book/src/rust.md)

## Methods

We used 2,000,000 first mates from Illumina NovaSeq 6000 run SRR22476789 (302.0 million bases) and the first 40,000 eligible Oxford Nanopore pass reads from HG002 flowcell PAF27096, parts 10–20 (1.094 billion bases). We kept the first whitespace-delimited identifier, the sequence, and every quality character, in input order, and wrote a bare FASTQ plus line. The normalizer excluded repeated identifiers and reads shorter than 50 bases. No records in either selected prefix triggered these exclusions. The NovaSeq identifiers were consecutive SRA spot IDs of the form `SRR22476789.1`. The Nanopore identifiers were UUIDs. [NovaSeq run metadata](https://trace.ncbi.nlm.nih.gov/Traces/sra-db-be/runinfo?acc=SRR22476789) · [Oxford Nanopore dataset release](https://epi2me.nanoporetech.com/gm24385_2020.09/) · [Input selection and normalization](../bench_scripts/cram_windows/PAPER_BENCHMARK.md#public-inputs)

We built SFASTA archives with a 512 KiB group target, 32 KiB sequence chunks, 8 KiB quality chunks, and the optional previous-two rANS quality coder trained on a sample from across the input. Samtools 1.19.2 wrote uCRAM 3.1 archives with 1,000 reads per slice and one slice per container. We included both custom uCRAM sidecars, for ordinal and name lookup, in its storage total. For both formats, a complete FASTQ export had to match the normalized input's SHA-256 digest before retrieval began. [Encoding profile](../bench_scripts/cram_windows/paper-profile.yaml) · [Build and verification protocol](../bench_scripts/cram_windows/results/v0.4.0-rc.1/README.md#verification-and-replay)

We sampled records uniformly without replacement within each batch and chose each 50-base window's start uniformly among valid positions. Both readers received identical saved requests within each workload and cache condition. The Python SFASTA and Python/HTSlib readers had four cores available for window queries. A single calling thread requested full records by ordinal. The uCRAM helper used the read lengths from the trace to size output buffers for full records. The machine had a Threadripper 2990WX processor and an ext4 filesystem on one rotating disk. Warm trials used a persistent reader after priming the archive and indexes. Before each cold trial we verified that zero archive or sidecar bytes remained in the filesystem page cache, then timed opening the reader and fetching the result. Drive firmware cache state was uncontrolled. We repeated the experiment on the same host after reconstructing the inputs and request traces from local copies of the public source files. In each run, all 544 outputs matched their expected digests, including 60 warmups. We report each run separately. [Benchmark driver](../bench_scripts/cram_windows/paper_benchmark.py) · [Environment and individual observations](../bench_scripts/cram_windows/results/v0.4.0-rc.1/README.md#verification-and-replay)

## Results

For batches of 128 windows, the ratio of uCRAM to SFASTA median latency was 4.23 on NovaSeq and 12.22 on Nanopore with warm readers. After eviction, the corresponding medians were 486 versus 793 ms on NovaSeq and 652 versus 2,159 ms on Nanopore (SFASTA versus uCRAM). Single cold lookups gave a different result. NovaSeq favored SFASTA at 7.53 versus 15.70 ms, while Nanopore favored uCRAM at 29.29 versus 33.19 ms. Returning whole reads also narrowed the difference. For 32 cold Nanopore reads, SFASTA took 428 ms and uCRAM took 409 ms.

![Warm and cold retrieval times for six workloads. SFASTA has lower medians for all warm workloads and both cold 128-window batches. The cold single-window and full-read medians on Nanopore favor uCRAM.](figures/retrieval.png)

**Figure 1. Retrieval latency per request or batch in the primary run.** Small points are timed trials. Circles and triangles mark medians. The two panels use logarithmic millisecond scales with different limits. Each cold median uses five trials. Warm medians use 40 trials, except for the Nanopore full-read batches, which use 12. The figure excludes five warmups per format, dataset, and query shape. [Vector figure](figures/retrieval.pdf) · [Raw timings](../bench_scripts/cram_windows/results/v0.4.0-rc.1/timings.tsv)

In the repeat run, the warm 128-window ratios were 3.94 on NovaSeq and 12.67 on Nanopore. The cold ratios were 1.38 and 2.43. Single cold Nanopore lookups changed order, with medians of 19.30 ms for SFASTA and 34.34 ms for uCRAM. The full-read cold Nanopore batch also changed order, with a difference of about 3% between medians in the repeat. [Repeat timings and sample counts](../bench_scripts/cram_windows/results/v0.4.0-rc.1/reconstructed/retrieval.tsv)

**Table 1. Indexed archive size and sequential I/O in the primary run.** Size includes all indexes, in decimal MB. Creation includes index construction. Each time is one wall-clock measurement. Export wrote the full normalized FASTQ stream to the null device. [Storage measurements](../bench_scripts/cram_windows/results/v0.4.0-rc.1/storage.tsv)

| Input | Format | Indexed size (MB) | Create and index (s) | Export (s) |
| --- | --- | ---: | ---: | ---: |
| NovaSeq | SFASTA | 103.59 | 5.06 | 1.20 |
| NovaSeq | uCRAM | 105.75 | 2.99 | 1.78 |
| Nanopore | SFASTA | 884.64 | 14.46 | 11.09 |
| Nanopore | uCRAM | 891.60 | 11.58 | 5.45 |

## Discussion

Batching 128 windows gave SFASTA a median latency advantage on both read sets even when each batch began by opening a cold archive. The layout allows the reader to skip quality frames for every requested window, although the benchmark measures the complete reader path and cannot assign the latency difference to any one design choice. For an application that exports whole archives, the trade-off changes. uCRAM built both indexed archives sooner and exported the Nanopore archive in about half the time.

The experiment covers one configuration per format, two normalized read sets, and one host. The NovaSeq name timings describe sequentially numbered SRA identifiers. Instrument-native identifiers have a different structure and may yield different index sizes and lookup costs. Five cold observations per workload also leave substantial uncertainty about latency on other storage devices. These measurements support a claim about named-window retrieval on the tested FASTQ inputs. Whole chromosomes, transcript and protein collections, and additional indexed readers remain separate comparisons.

## Software, data and reproducibility

The measured SFASTA CLI and Python wheel correspond to `v0.4.0-rc.1` (commit `f24acf6b2db4f5f41f0f72200d253d86bd9a9b25`). The repository contains the format specification, benchmark driver, raw timings, data checksums, and instructions to reconstruct the normalized inputs and saved traces from the public FASTQ files. Figure 1 can be regenerated from the checked-in timing tables with base R and Cairo graphics by running `Rscript --vanilla paper/plot_retrieval.R` from the repository root. [Software repository](https://github.com/jguhlin/sfasta) · [Reconstruction and replay](../bench_scripts/cram_windows/PAPER_BENCHMARK.md#reconstruct-the-rc1-inputs) · [Figure source](plot_retrieval.R)
