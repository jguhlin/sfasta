# preload

Optional runtime compatibility shim for tools that only know how to read gzipped FASTA/FASTQ.

The crate builds `libpreload.so` and intercepts common zlib entrypoints (`gzopen`,
`gzopen64`, `gzread`, `gzwrite`, `gzseek`, `gzclose`, `uncompress`, `zlibVersion`).
For `.sfasta` / `.sfa` paths opened through `gzopen*`, it converts stream output on
the fly into FASTA text so legacy consumers can process SFASTA files without code
changes.

## Build

```bash
cargo build -p preload --release
```

Shared object is emitted as:

- `target/release/libpreload.so`

## Quick smoke test

```bash
# Build a tiny sfasta file first with the sfa CLI
printf ">a\nACGT\n" > /tmp/test.fa
cargo run -p sfasta -- convert /tmp/test.fa > /tmp/test.sfasta

# Run a zlib reader against it via LD_PRELOAD
LD_PRELOAD=$PWD/target/release/libpreload.so \
  <command that uses gzopen/gzread> /tmp/test.sfasta
```

The current implementation is a first pass:

- read-path passthrough for all non-SFASTA inputs
- read of `.sfasta`/`.sfa` (and magic `sfasta` header) inputs through `libsfasta`
- write and random-seek behavior on SFASTA inputs is intentionally not supported

