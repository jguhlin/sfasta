# SeqLoc Paged Codec Plan

## Goals

- Cut `seqlocs` from "dominant metadata section" to a materially smaller share of `.sfasta` files, especially for FASTQ.
- Remove redundant per-record ID locators from `SeqLoc`.
- Replace per-record compressed `SeqLoc` blobs with true page-compressed `SeqLoc` record groups.
- Keep behavior tunable for:
  - fast random lookup
  - fast linear export/view
  - archival compression
- Keep sync and async read paths straightforward.

## Current Problems

Today `SeqLocsStore` still behaves like:

- one logical `SeqLoc` record
- encoded independently
- compressed independently
- addressed by per-record byte offsets

That means:

- repeated structure across adjacent records is not exploited by compression
- every record pays a fixed header cost
- every record pays explicit `Loc` triples for sequence/score/id/header/etc
- every record pays a per-record index entry

For common FASTQ records (`id + seq + qual`), this is structurally expensive even before compression.

## Landed Prerequisites

- retrieval paths now prefer ordinal-based ID access instead of reaching into `SeqLoc` call sites directly
- a dedicated `OrdinalIdStore` now provides direct `ordinal -> id` access using:
  - front-coded ID pages
  - restart points inside each page
  - one top-level page directory
- page geometry is now configurable through:
  - built-in compression profiles
  - custom profile YAML
  - CLI overrides on `sfa convert`
- new `SeqLoc`s no longer carry ID locs during conversion
- `SeqLocsStore` now uses a first page-based internal layout:
  - top-level page directory
  - compressed page payloads
  - restart-only page offsets
  - sequential record payloads with a small length prefix
  - stable external `get_seqloc(...)` API

Current limitations of the landed page codec:

- it still uses the existing raw `SeqLoc` record encoding inside each page
- page-local records still carry a small length prefix each
- page-local lookup still scans from the nearest restart within a page, so very sparse restart intervals can trade size for latency
- the new `OrdinalIdStore` is page-based, but it still has room for page-shape tuning and larger-file benchmarking

So this is now a materially compact form, but not necessarily the final one.

## Core Changes

### 1. Remove ID locs from `SeqLoc`

`SeqLoc` should no longer store `ids: u16` or any ID `Loc`s.

Instead:

- ordinal-driven access uses `ordinal -> id`
- ID search still uses `id -> ordinal` via the B+ tree
- once ordinal is known, the ID bytes can be fetched from a dense ID store

Implication:

- linear iterators already know ordinal, so they can fetch ID directly
- `faidx` lookup already resolves an ordinal before retrieving sequence data
- `SeqLoc` is only responsible for non-ID payload streams

### 2. Replace per-record compression with paged compression

`SeqLocsStore` should become:

- `SeqLocPageIndex`
- `SeqLocPage`
- compressed page payloads containing many logical records

Suggested default geometry:

- random/balanced mode: page target around `16-64 KiB` compressed payloads
- linear/archive mode: page target around `64-256 KiB`

Each page contains:

- page header
- small restart / record directory
- encoded records
- optional fixed-layout run descriptors

Top-level index contains:

- page byte offsets
- record start ordinal for each page
- record count for each page

Lookup becomes:

- ordinal -> page via top-level paged array / page directory
- load one compressed page
- decode only target record or scan sequentially inside that page

### 3. Make fixed-layout a page-level record kind

Current fixed-layout support works and should be retained, but folded into the page codec.

Instead of bolting fixed-layout metadata onto the old `SeqLoc` record format, page records should support multiple kinds:

- `ExplicitCompact`
- `FixedLayoutRef`
- later: `SharedTemplateRef` if needed

This keeps the wire format cleaner.

### 4. Make SeqLoc storage policy configurable

Add a `SeqLocStorageProfile` concept separate from raw compression config.

Suggested modes:

- `Random`
  - smaller pages
  - more restart points
  - less aggressive packing
  - optimized for single-record lookup latency
- `Balanced`
  - medium pages
  - default mode
- `Linear`
  - larger pages
  - optimized for sequential decode / `sfa view`
- `Archive`
  - largest pages
  - strongest packing and page compression

Advanced tunables:

- `seqloc_page_target_bytes`
- `seqloc_restart_interval`
- `seqloc_fixed_layout_min_run`
- `seqloc_mode`

## Proposed Data Model

### Record payload kinds

```rust
pub enum SeqLocRecordKind {
    ExplicitCompact = 0,
    FixedLayoutRef = 1,
}
```

### In-memory `SeqLoc`

Keep an in-memory resolved representation, but make it ID-free:

```rust
pub struct SeqLoc {
    pub masking: u16,
    pub scores: u16,
    pub signal: u16,
    pub headers: u16,
    pub mods: u16,
    pub flags: u16,
    pub fixed_layout_id: Option<u32>,
    pub fixed_record_index: u32,
    pub fixed_sequence_base_offset: u64,
    pub fixed_sequence_len: u32,
    pub fixed_scores_base_offset: u64,
    pub fixed_scores_len: u32,
    pub locs: Vec<Loc>,
}
```

Sequence locs remain represented either by explicit `Loc`s or a fixed-layout ref.
IDs move out.

### Top-level store

```rust
pub struct SeqLocsStore {
    page_index: PagedArray<OffsetLen12>,
    page_ordinals: PagedArray<OffsetOnly>,
    fixed_layouts: Vec<FixedRecordLayout>,
    profile: SeqLocStorageProfile,
    ...
}
```

One top-level index entry per page, not per record.

## Page Format

### Page header

```text
magic
page_kind/version
record_count
first_ordinal
restart_interval
flags
fixed_layout_run_count
record_area_len
restart_area_len
```

### Record encoding

Within a page, encode records as tagged variants.

#### `ExplicitCompact`

Store only active stream counts and locator deltas.

Optimizations:

- presence bitmap instead of many `u16` count fields where possible
- delta-code `block`, `start`, `len` from prior loc in page
- common single-loc sequence/quality case should be compact

#### `FixedLayoutRef`

Store:

- layout id
- record index within layout
- optional small presence bitmap
- explicit non-fixed side streams only (masking/header/mods if present)

### Restart table

Every `N` records store a restart offset so a random ordinal lookup inside a page does not need to decode from record 0.

This is the main speed/size tuning knob:

- smaller interval: better random access, larger pages
- larger interval: better compression, slower random access inside page

## ID Store Change

IDs now use a dedicated dense ordinal-addressed store.

### Landed shape: paged front-coded ID pages

- compressed ID pages with restart points
- top-level directory tracks:
  - first ordinal
  - record count
  - page byte offset
  - page byte length
- ordinal lookup becomes:
  - ordinal -> page
  - decode one page
  - reconstruct one front-coded record

Why this was chosen:

- it avoids a raw `offset + len` index per ID
- it is materially smaller on repetitive IDs than an offset-array + raw-bytes design
- it matches the same tunable page-based approach being adopted for `SeqLocsStore`

Follow-up opportunities:

- benchmark page target sizes and restart intervals
- add a `Random/Balanced/Linear/Archive` tuning path for ordinal IDs too

## Initial Geometry Sweep

Quick 2,000-record `8000.fastq` conversion sweep with fixed-layout enabled:

- `128/8`:
  - ids: `12,314` bytes
  - seqlocs: `12,890` bytes
  - faidx 200 random IDs: `34.6 ms`
- `256/16`:
  - ids: `10,195` bytes
  - seqlocs: `11,649` bytes
  - faidx 200 random IDs: `41.7 ms`
- `512/32`:
  - ids: `9,021` bytes
  - seqlocs: `11,047` bytes
  - faidx 200 random IDs: `49.8 ms`
- `1024/64`:
  - ids: `8,359` bytes
  - seqlocs: `10,730` bytes
  - faidx 200 random IDs: `70.1 ms`

Takeaway:

- larger pages do reduce metadata bytes
- smaller pages materially improve random lookup latency
- this tradeoff is real enough to justify profile-specific defaults instead of one hardcoded geometry

Current preset direction:

- `fast` / `fastest`: smaller pages, denser restart points
- `default`: moderate pages
- `small` / `archive` / `archive-xz`: larger pages, sparser restart points

Larger 100,000-read FASTQ sample (`reads.fastq`, first 100k reads):

- `random` (`128/8`)
  - file size: `7,940,729`
  - ids: `609,395`
  - seqlocs: `640,695`
  - faidx 500 random IDs: `683.3 ms`
- `balanced` (`256/16`)
  - file size: `7,779,363`
  - ids: `509,668`
  - seqlocs: `579,056`
  - faidx 500 random IDs: `679.7 ms`
- `archive` (`1024/64`)
  - file size: `7,667,071`
  - ids: `420,978`
  - seqlocs: `555,454`
  - faidx 500 random IDs: `757.9 ms`

Updated recommendation:

- keep `balanced` as the default
- use `random` for smaller-query, latency-sensitive faidx/ML workloads
- use `archive` when metadata footprint matters more than point-lookup latency

## ID Index Tuning

The remaining metadata hotspot after `SeqLoc` and ordinal-ID compaction was
the on-disk B+ tree `id_index`.

100,000-read sample, default-profile variants:

- old baseline (`order=256`, `branch_factor=256`, `front_coded_restart=2`)
  - `id_index = 1,190,147`
  - faidx 500 random IDs: `683.7 ms`
- restart-only tuning (`256 / 256 / 16`)
  - `id_index = 748,092`
  - faidx 500 random IDs: `664.0 ms`
- wider archival tree (`1024 / 1024 / 32`)
  - `id_index = 631,383`
  - faidx 500 random IDs: `674.8 ms`

Takeaway:

- `front_coded_restart = 2` was too aggressive and duplicated too much key
  material
- increasing restart interval gives the biggest low-risk win
- wider leaves are useful for size-first presets, but not necessary for the
  default profile

Current built-in preset direction:

- `default`: `order=256`, `branch_factor=256`, `front_coded_restart=16`
- `fast` / `fastest`: `order=256`, `branch_factor=256`, `front_coded_restart=8`
- `small` / `smallest` / `archive` / `archive-xz`:
  `order=1024`, `branch_factor=1024`, `front_coded_restart=32`

Archive-style FASTA follow-up:

- `archive` / `archive-xz` now move further to:
  - `order=4096`
  - `branch_factor=4096`
  - `front_coded_restart=64`
- This was validated on:
  - `uniprot_sprot.fasta`
  - `aves_refprot.fasta.gz`
- if ID storage later becomes a real problem, front-code the ID store itself

Decision taken:

- use a dense ordinal-addressed index on top of the existing `StringBlockStore` first
- do not front-code the ID store in this step
- revisit front-coded ID pages only if the ID section itself becomes a dominant size problem

## Expected Wins

### Immediate

- remove one `Loc` per record for IDs
- compress adjacent `SeqLoc` records together
- replace per-record seqloc index with per-page seqloc index

### Likely outcome

On large FASTQ-like datasets, this should be a real reduction, because the current worst bytes are structural metadata, not sequence payload.

The biggest win is likely:

1. page-compressed seqlocs
2. no ID locs in seqlocs
3. fixed-layout refs for long same-length runs

## Implementation Order

### Phase 1: design-safe scaffolding

- add `SeqLocStorageMode` / `SeqLocStorageProfile`
- wire it into compression profiles and CLI
- add an ordinal-addressed ID accessor API so retrieval no longer depends on ID locs in `SeqLoc`

### Phase 2: decouple IDs from `SeqLoc`

- remove ID locs from the writer path
- add `ordinal -> id` fetch path everywhere needed
- update iterator, `find`, `faidx`, and view paths

### Phase 3: add paged `SeqLoc` writer/reader

- create `seq_loc_page.rs` codec module
- implement page writer and page index
- implement page reader with restart offsets
- keep fixed-layout support as a record variant

### Phase 4: replace old store

- change `SeqLocsStoreBuilder` and `SeqLocsStore`
- remove per-record payload offset index
- update stats/accounting

### Phase 5: tune profiles

- define defaults for `random`, `balanced`, `linear`, `archive`
- benchmark on:
  - FASTA
  - mixed FASTQ
  - uniform Illumina FASTQ
  - random-access faidx workloads
  - streaming `view`

## Recommended Defaults

- default `seqloc_mode = Balanced`
- default `fixed_layout_min_run = 32`
- default restart interval around `16` or `32`
- page target around `32 KiB` logical payload for balanced mode

## Hard Format Policy

Because there is no supported legacy release line, this should be a hard format move.

When the page codec lands:

- bump the single SFASTA format version
- hard-fail older test artifacts
- regenerate fixtures

No migration shim.

## Risks

- More complex page codec can hurt random single-record lookup if restart intervals are too sparse.
- Removing ID locs means all iterator/output paths must be audited carefully.
- Archive tuning and random tuning should not share the same default geometry.

## Review Questions

1. Should ID storage remain a simple offset+byte store first, or do we want front-coded ID pages immediately?
2. Do we want separate `linear` and `archive` seqloc modes, or keep just `random/balanced/archive`?
3. Should the page index use page ordinals only, or also store lightweight per-page summaries for faster scans?
