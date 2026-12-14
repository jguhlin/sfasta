# 0.4.0-rc.1

- Establish the public archive baseline with the optimized record-group writer, compact ID index, masked DNA edit runs and optional representative previous-two rANS training for FASTQ qualities.
- Accelerate cold ID lookups, parallel chromosome export and two-bit DNA/RNA subsequences on x86 and AArch64. The scalar decoder is available on all supported targets.
- Include the Rust library, Linux CLI, Linux FUSE translator and Python 3.8+ bindings in the same release.
- The paper benchmark tag identifies its original measurements. See the [indexed FASTQ replay](bench_scripts/cram_windows/PAPER_BENCHMARK.md) and [optimization measurements](perf_hot_loops_20261214/simd/README.md) for the inputs and exact revisions.

# 0.3.5 (Unreleased)
## Major Changes
* Added cloning support for sharing across threads (read buffer must be set with with_buffer method for each new thread)

# 0.3.4 
## Major Changes
Breaks file format, please convert to FASTA then back to SFA
Far better CPU handling
Updated FASTQ file parser
Prefetching data for speeding up viewing entire files sequentially
Slice SeqLoc's to get sub-sequences (no more decompressing entire genomes for a small fraction)
Fuzzing for parse_fasta and parse_fastq
More efficient store of SeqLoc's for large files

## Minor Changes
Print out the correct version from cargo.toml
Less allocations for FASTA file parser
Util fn's to detect file type and some compression types
Switch project back to using rust workspace
Some refactoring for WASM support - WIP
Added convenience functions

# 0.3.3
Remove requirement for nightly rust compiler.