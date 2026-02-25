# SFASTA Index Migration TODO

- [x] 0. Rename and normalize naming
  - [x] Remove legacy `bulk_load_bplus_tree/` crate directory and keep only `sfasta_index/`.
  - [x] Add `sfasta_index` to workspace members in `Cargo.toml`.
  - [x] Update `libsfasta/Cargo.toml` dependency from `libfractaltree` index path to `sfasta_index`.
  - [x] Update imports and type references to `sfasta_index::...` only.

- [x] 1. Fixed-width primitives
  - [x] Stabilize fixed-width value types in `sfasta_index/src/fixed_width/value.rs`.
    - `OffsetOnly::new(u64)`, `OffsetOnly::offset()`.
    - `OffsetLen12`, `OffsetLen24` and layout constants.
  - [x] Keep exact on-disk byte widths via packed structs and custom encode/decode.
  - [ ] Replace ad hoc width-specific structs in remaining stores once `SeqLocs` and block locators migrate fully.
  - [x] Add overflow and round-trip tests for every packed value type.

- [x] 2. PagedArray for implicit keys (`0..n-1`)
  - [x] Implement `sfasta_index/src/paged_array.rs`.
  - [x] Top-level `PageMeta` layout is already concrete:
    - `PageMeta { page_index: u64, start_key: u64, item_count: u32, byte_offset: u64, byte_len: u32 }`.
  - [x] `PagedArrayBuilder<T>` API now present:
    - `new(logical_items_per_page: usize) -> Self`
    - `push`, `extend`, `reserve`, `len`, `is_empty`, `clear`
    - `finish<W: Write>(&mut self, out: &mut W) -> io::Result<PagedArray<T>>`
    - `write_to_disk<W: Write + Seek>(&mut self, out: &mut W) -> io::Result<u64>`
  - [x] `PagedArray<T>` lookup API is in place:
    - `lookup(&self, key: u64) -> Option<T>`
    - `page_meta(&self, key: u64) -> Option<PageMeta>`
    - `read_page_unchecked(&self, key: u64) -> &[u8]`
    - `page_for_key = key / logical_items_per_page`.
- [x] Persist/restore APIs are in place:
    - `write_to_buffer(&self, out: &mut (impl Write + Seek)) -> io::Result<u64>`
    - `from_buffer(input: &mut (impl Read + Seek), pos: u64) -> io::Result<Self>`.
- [x] Page-local compression is implemented in `sfasta_index/src/paged_array.rs`:
  - Header stores versioned compression metadata (`flag`, `type`, `level`).
  - Supports compressed and uncompressed versioned page payloads.

- [x] 3. I/O-free traversal state machine
  - [x] `sfasta_index/src/search.rs` has explicit cursor model:
    - `enum SearchState<V> { NeedPage(u64), Found(V), NotFound, Error(&'static str) }`
    - `SearchCursor::<K, V>::start_search(target, root_page)`
    - `SearchCursor::resume(frame)`
    - `SearchCursor::finalize()`
    - `SearchCursor::result()`.
  - [x] `SearchFrame<K, V>` captures one decoded node:
    - `SearchFrame::leaf(page_id, keys, values)`
    - `SearchFrame::internal(page_id, keys, children)`.
  - [x] Add one-page helper constructors for common B+ node byte layouts.
  - [x] Add explicit doc examples for sync and async callers:
    - `while let SearchState::NeedPage(p) = state { ... state = cursor.resume(frame_for(p)); }`
    - async variant uses awaitable page reader around same loop.

- [x] 4. Streaming bottom-up B+ builder
  - [x] `sfasta_index/src/build.rs` builder pipeline active with single-page buffers:
    - `BPlusTreeBuilder<K,V>::new(order, branch_factor)`
    - `append_sorted`
    - `append_sorted_batch`
    - `finish`
    - `write_to_buffer`.
  - [x] Ordering contract currently: non-decreasing keys accepted (`key < last` rejected only).
  - [x] Cascading flushes are implemented to keep memory proportional to height.
  - [x] Keep metadata richer for caller validation:
    - expose `BPlusTreeMeta` page directory ordering and whether pages are written contiguously.
  - [x] Ensure explicit duplicate-key policy documented (find returns one match now).

- [x] 5. Front-coded string pages
  - [x] `encode_front_coded_string_u32` in `sfasta_index/src/codec.rs`.
  - [x] `FrontCodedStringU32PageDecoder` with iterator semantics.
  - [x] Front-coding is wired into ID leaf payload in `IdIndex` decode path.
  - [x] Add optional restart-point acceleration for leaf pages larger than single restart interval.
    - Added restart metadata footer (`FRSC`) and `find_front_coded_string_u32_value` runtime search.
    - Wired ID index writes to use restart interval `16`.

- [x] 6. External sort for ID pairs
  - [x] In-memory + spill pipeline implemented in `libsfasta/src/conversion.rs`.
    - `IdIndexBuildInputWriter::new(chunk_records)`
    - `push(id, loc)`
    - `finish() -> IdIndexBuildInput`
    - `IdIndexRunReader::open` and `next_pair`.
  - [x] k-way merge currently done via `BinaryHeap<Reverse<(Vec<u8>, usize, u32)>>`.
  - [x] Merged stream currently feeds `BPlusTreeBuilder` directly via `write_to_buffer`.
- [x] Final cleanup: remove old temp files on all error paths (all existing paths already cleaned in happy-path branches).

- [x] 7. On-disk ID index in `libsfasta`
  - [x] `sfasta::find` now routes through `IdIndex::find_in_buffer` for B+ trees.
  - [x] `Sfasta::open` uses `IdIndex::from_buffer` and honors B+ magic header.
  - [x] `IdIndex::from_buffer` supports both legacy sorted flat list and B+ magic format.
  - [x] Replace legacy write path:
    - `IdIndex::write_sorted_pairs` now writes B+ tree format.
    - `IdIndex::write_to_buffer` now routes legacy in-memory indices through B+ serialization.
    - `IdIndexBuildInputWriter` pipeline in conversion now emits B+ output directly.

- [ ] 8. Migrations and confidence
  - [x] Build/binary compatibility for key index write/read (`test_id_index_write_input_sorted_spill`).
  - [x] B+ traversal tests (`search.rs`) and front-code tests are in place.
  - [x] Paging and conversion smoke tests for round-trip flows pass.
 - [x] Add `convert -> open -> find` checks for duplicate and missing keys.
 - [x] Add async read-path integration coverage.
  - [x] Add `cargo test` + `cargo bench` targets for index-specific performance in CI matrix.
