# Fuzzing

This directory contains the `cargo-fuzz` targets for `libsfasta`.

Run all commands from `libsfasta/`.

## Targets

- `parse_fasta`
  - Exercises the FASTA/FASTQ parser entry path through `needletail`.
  - Good for malformed text input and parser error handling.

- `parse_fastq`
  - Exercises the FASTQ parser entry path through `needletail`.
  - Good for malformed records, truncated qualities, and separator handling.

- `parse_sfasta`
  - Exercises `SfastaParser::open_from_buffer(...)`.
  - Good for malformed headers, invalid offsets, and on-disk format rejection behavior.

- `fuzz_seqloc`
  - Exercises `SeqLoc` / `SeqLocsStore` encode/decode and page handling.
  - Good for page-boundary, restart-point, and malformed payload handling.

- `fuzz_compression_roundtrip`
  - Exercises selected compression backends and pre-compression transforms.
  - Good for roundtrip correctness and backend panic resistance.

## Common commands

Smoke run:

```bash
cargo fuzz run parse_fasta -- -runs=1000
cargo fuzz run parse_fastq -- -runs=1000
cargo fuzz run parse_sfasta -- -runs=5000
cargo fuzz run fuzz_seqloc -- -runs=5000
cargo fuzz run fuzz_compression_roundtrip -- -runs=2000
```

Longer run:

```bash
cargo fuzz run parse_sfasta -- -detect_leaks=0 -rss_limit_mb=4096 -max_len=8388608
cargo fuzz run fuzz_seqloc -- -detect_leaks=0 -rss_limit_mb=4096 -max_len=8388608
```

Replay a crash:

```bash
cargo fuzz run parse_sfasta fuzz/artifacts/parse_sfasta/<crash-file>
```

Minimize a crash:

```bash
cargo fuzz tmin parse_sfasta fuzz/artifacts/parse_sfasta/<crash-file>
```

## Notes

- Fuzz builds disable the `simd` default feature and use scalar fallbacks. That keeps fuzzing independent of SIMD availability and avoids toolchain-specific `pulp` issues.
- The fuzz crate is patched to use the local `../bincode` checkout, matching the main workspace.
- `fuzz_compression_roundtrip` intentionally restricts transform inputs to byte-preserving alphabets. Some transforms normalize case or nucleotide aliases and are not full arbitrary-byte roundtrips.
