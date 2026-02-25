# Bincode Hand-Roll TODO

## Status: Completed
- [x] `sfasta_index` page codecs are now manual LE encoders/decoders for hot paths:
  - `sfasta_index/src/build.rs` (`BPlusTreeBuilder` serialization)
  - `sfasta_index/src/search.rs` (`SearchFrame::from_leaf_page` / `from_internal_page`)
- [x] `libsfasta` now calls the above manual decoders in index lookup:
  - `libsfasta/src/formats/sfasta.rs`
- [x] `sfasta_index` no longer depends on bincode directly and uses local patched bincode only via workspace resolution.
- [x] Temp-run spill format in conversion is hand-rolled for ID-index input sorting.
- [x] `Sfasta` header serialization/deserialization is now manual:
  - `libsfasta/src/conversion.rs`
  - `libsfasta/src/formats/sfasta.rs`
- [x] Legacy ID-index parser path is now manual.

## Places to avoid serde/bincode and hand-roll (high priority)
### 1) `libsfasta/src/datatypes/stores/bytes_block_store.rs`
- [x] `write_header`:
  - now writes `compression_config`, `block_locations_pos`, `block_size` as fixed-layout LE fields.
- [x] removed per-section versioning from block store headers; file-level `sfasta` version remains authoritative (currently at the container header, right after `sfasta` magic).
- [x] `get_block_uncached`:
  - now reads block payload as fixed `[u32 compressed_len][compressed_bytes]`.
- [x] `from_buffer`:
  - now parses header via fixed LE fields and explicit `CompressionType` code.
- [x] `libsfasta/src/io/worker.rs`
  - now writes block payloads in the matching `[u32 len][bytes]` layout.
- [x] `sfasta_index/src/build.rs`:
  - removed internal B+ tree `version` field from on-disk writes/reads.
- [x] `sfasta_index/src/paged_array.rs`:
  - removed internal `version` field from on-disk writes/reads.
- [x] `sfasta_index/src/codec.rs`:
  - removed front-coded restart metadata version tag.

### 2) `libsfasta/src/conversion.rs`
- `IdIndexBuildInputBuilder::flush_run`:
  - [x] external-run temp file writes use hand-rolled LE for `(count, len, bytes, loc)`.
  - this is external merge pipeline; hand-rolled format reduces overhead and removes format ambiguity:
    - `u64 record_count`
    - repeated: `u32 id_len + id bytes + u32 loc`
- `Sfasta` header writes/reads (`write_headers`, `from_buffer`-style reads in `formats/sfasta.rs`):
  - [x] directory/version/parameters/metadata are now manual LE codecs.

### 3) `libsfasta/src/formats/sfasta.rs`
- [x] Legacy id-index path:
  - fallback in `from_buffer` parses `(count, id_len, id, loc)` with manual LE codecs.

### 4) `fractaltree` crate (if still shipped)
- [x] `fractaltree/src/disk.rs` now uses explicit LE fixed-layout framing for the tree/node record boundaries (magic fields, lengths, offsets, compression config, node payload sizes).
  - Remaining value/key material is serialized via local bincode payloads for generic types where needed, but structural format is no longer fully bincode-driven.
- `fractaltree/src/lib.rs` trait aliases are still bincode-bound and can be further simplified only if `fractaltree` is a long-term in-product primitive.
- Benchmarks in `fractaltree/benches/integer_compression.rs` still compare plain-bincode as a baseline and are intentionally left as-is.
- If this crate remains in production, evaluate removing bincode trait bounds from `Key`/`Value` and key/value payload codecs next.
- If fractaltree is kept only as a reference/legacy tree, this can be deferred.

## Places that are lower priority / acceptable to keep serde/bincode for now
- `libsfasta/src/datatypes/simple/*`, `libsfasta/src/datatypes/seq_loc.rs`, `compression/src/lib.rs`:
  - these are config/metadata/container serializations and/or internal algorithm crates, not in the most latency-sensitive read path.
  - keep serde/bincode until we define a dedicated binary schema plan for those sections.

## Working rule for future code
Use serde/bincode only when:
- schema is unstable,
- binary compatibility is not critical,
- and the data is not on the hot read/write path.

Use manual LE codecs when:
- layout must be exactly fixed,
- data is page-oriented or random-access hot path,
- or cross-version deterministic layout is required.
