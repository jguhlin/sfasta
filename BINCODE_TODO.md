# Bincode Hand-Roll TODO

## Status: Completed
- [x] `sfasta_index` page codecs are now manual LE encoders/decoders for hot paths:
  - `sfasta_index/src/build.rs` (`BPlusTreeBuilder` serialization)
  - `sfasta_index/src/search.rs` (`SearchFrame::from_leaf_page` / `from_internal_page`)
- [x] `libsfasta` now calls the above manual decoders in index lookup:
  - `libsfasta/src/formats/sfasta.rs`
- [x] `sfasta_index` no longer depends on bincode directly and uses local patched bincode only via workspace resolution.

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
  - external-run temp file writes use bincode for `(count, len, bytes, loc)`.
  - this is external merge pipeline; hand-rolled format reduces overhead and removes format ambiguity:
    - `u64 record_count`
    - repeated: `u32 id_len + id bytes + u32 loc`
- `Sfasta` header writes/reads (`write_headers`, `from_buffer`-style reads in `formats/sfasta.rs`):
  - directory/version/parameters/metadata are currently bincode.
  - these are fixed schema elements in file format and can be made manual for strict control.
  - _Do this when format stability is required and backward compatibility for these sections is handled explicitly._

### 3) `libsfasta/src/formats/sfasta.rs`
- Legacy id-index path:
  - current fallback in `from_buffer` parses `(count, id_len, id, loc)` with bincode.
  - this path is already for legacy migration, but if we want fully local, explicit manual decode should replace it.

### 4) `fractaltree` crate (if still shipped)
- `fractaltree/src/disk.rs`, `fractaltree/src/lib.rs`, and related benches use bincode broadly.
- If this crate remains in production, move it to fixed-layout codecs before considering it stable.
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
