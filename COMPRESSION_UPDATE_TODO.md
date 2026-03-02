# Compression Update Plan

Goal: introduce compression options as first-class codecs (not ad-hoc transforms), with strong defaults for fast random access and smaller archived files.

## Status
- [x] Create implementation plan for codec-level compression updates.
- [x] Implement Delta and RLE codecs in `compression` crate.
- [x] Plumb codec support through `CompressionType`, `CompressionConfig`, and codec mappings in reader/writer sites.
- [x] Add codec-specific defaults by mode (fast vs smallest).
- [x] Add shared compression-profile section in sfasta header.
- [x] Add B+ page compression as smallest-mode option.
- [x] Add small-file conversion profile heuristics.
- [x] Add comprehensive compression benchmark/regression tests.

## 1) Codec Taxonomy (in `compression` crate)
- [x] Decide new codec names as explicit algorithm options.
  - Existing codec family remains unchanged for generic byte compression:
    - `NONE`, `ZSTD`, `LZ4`, `SNAPPY`, `GZIP`, `XZ`, `BROTLI`, `BZIP2`.
  - Add codec-style options:
    - `RLE` (byte run-length encoding)
    - `DeltaU32` (prefix-delta + varint for u32 streams)
- [x] Document codec behavior and preconditions (especially `DeltaU32` expects u32-aligned payloads).
- [x] Keep compatibility note: this is not format-stable for older files.

## 2) Wiring in Store/Index Paths
- [x] `compression/src/lib.rs`
  - Implement `compress` / `decompress` for `RLE` and `DeltaU32`.
  - Update `CompressionType::compression_level_range` defaults (`0..0` for non-level codecs).
  - Update worker compression path to support the same codecs.
- [x] `libsfasta/src/datatypes/stores/bytes_block_store.rs`
  - Ensure byte-code mapping remains deterministic for new codecs.
- [x] `sfasta_index/src/paged_array.rs`
  - Update on-disk compression codec codes for new options.
- [x] Add/update tests to round-trip RLE and DeltaU32 on synthetic payloads.

## 3) Compression Profile Strategy
- [x] Keep fast-mode defaults unchanged.
- [x] Add "smallest/archive" defaults that explicitly select:
  - stronger page/index compression,
  - explicit codec choices per profile for data/index/seqloc/id-index.
- [x] Expose per-store overrides in profile files:
  - sequence block stream codec
  - headers codec
  - seqloc codec
  - id index codec (via new B+ page codec path)

## 4) Global Profile Header (future)
- [x] Add shared profile table in file header (once format stability is reset).
- [x] Replace duplicated per-section config bytes with `(profile_id)` references.
- [x] Keep inline extension for per-section overrides only when needed.

## 5) B+ and Index Geometry Optimizations
- [x] Apply profile-tuned `order` / `branch_factor` (via per-profile `id_index` config).
- [x] Gate B+ page compression by mode (via per-profile `id_index.compression`).
- [x] Keep fast mode mostly uncompressed for lower lookup overhead (tracked as a follow-up tuning pass).

## 6) Small-File Profile
- [x] Add heuristic (or explicit profile switch) for small input files:
  - one-pass index geometry,
  - reduced overhead metadata,
  - avoid unnecessary multi-stage tuning.
- [x] Keep same API but add small-file heuristic for `id_index_chunk_records` in `Converter`.
