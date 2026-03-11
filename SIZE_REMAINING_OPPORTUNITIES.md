# Remaining Size Opportunities

This is the short list of remaining ways to reduce `.sfasta` size after:

- paged `SeqLoc` storage
- fixed-layout `SeqLoc` compaction
- restart-only `SeqLoc` page indexing
- ordinal ID store
- `id_index` tuning
- removal of the unused header ordinal index
- optional `pack2_bit_masked` DNA transform

The goal here is not "find every possible byte". The goal is to identify
what is still worth doing without damaging random access or making the
format harder to reason about than the gain justifies.

## Current State

On large ragged FASTA, file size is now dominated by:

- sequence payload
- actual header text
- legitimate metadata (`seqlocs`, `ids`, `id_index`)

Recent examples:

- `uniprot_sprot` archive-style build:
  - sequence: `79.57%`
  - headers: `0.42%`
  - ids: `6.11%`
  - seqlocs: `6.60%`
  - id_index: `7.29%`
- `aves_refprot` archive-style build:
  - sequence: `75.89%`
  - headers: `~2%` after removing header record-index waste
  - ids: `3.84%`
  - seqlocs: `8.02%`
  - id_index: `3.77%`

That means the obvious structural mistakes are mostly gone.

## Ranked Opportunities

### 1. Sequence-Transform Presets By Dataset Type

- What:
  - keep using store-specific transforms only when the alphabet and corpus justify them
  - current example: `pack2_bit_masked + ZSTD` for DNA references with sparse ambiguity
- Expected gain:
  - moderate on the right DNA corpora
  - weak or negative on proteins and many other sequence types
- Speed impact:
  - low to moderate
  - should stay near-neutral for random access if decode remains block-local
- Risk:
  - low if kept optional
- Worth doing:
  - yes
  - but only as explicit presets, not a universal default

### 2. Tune Ordinal ID Store Geometry Further

- What:
  - benchmark larger page targets / restart intervals for the ordinal ID store
  - especially for archive-heavy FASTA corpora
- Expected gain:
  - small to moderate
  - likely a few tenths of a percent to low single-digit percent of total file size
- Speed impact:
  - small
  - likely only affects ID materialization cost, not core sequence fetch cost
- Risk:
  - low
  - already page-based and configurable
- Worth doing:
  - maybe
  - archive-default sweep already showed diminishing returns, so this stays optional tuning rather than default work

### 3. Header Payload Compression Transforms

- What:
  - add optional header-specific compression modes
  - examples:
    - token dictionaries
    - common key-value field splitting
    - prefix tables for repetitive deflines
- Expected gain:
  - dataset-dependent
  - can be meaningful on highly repetitive reference headers
- Speed impact:
  - moderate
  - encode/decode complexity goes up
- Risk:
  - medium to high
  - quickly becomes format- and corpus-specific
- Worth doing:
  - only as an advanced archive-mode option
  - not a good default path

### 4. Sequence-Specific Transform Modes

- What:
  - keep and possibly extend optional sequence transforms such as:
    - 2-bit packing
    - alphabet-aware packing
    - transform + ZSTD combinations
- Expected gain:
  - real for some DNA datasets
  - weak or negative for many protein/ragged datasets
- Speed impact:
  - moderate
  - depends on transform cost and access pattern
- Risk:
  - low to medium if kept optional
- Worth doing:
  - yes, as configurable archival tooling
  - no, as a universal default

### 5. More Aggressive Store-Specific Archive Policies

- What:
  - continue letting different stores choose different compression/page settings
  - tune archive presets per store instead of globally
- Expected gain:
  - incremental
- Speed impact:
  - depends on which store is tuned
- Risk:
  - low
- Worth doing:
  - yes
  - this is good engineering hygiene, but not a major breakthrough by itself

## Probably Not Worth It

### More Heroic `id_index` Compression Work

- Why not:
  - the largest easy win already landed
  - current defaults are much better
  - further gains will be incremental unless the format is redesigned

### More Structural Header Work Right Now

- Why not:
  - the large wasted header ordinal index is gone
  - remaining bytes are mostly actual compressed header text

### Generic Bitpacking Everywhere

- Why not:
  - benefit is uneven
  - complexity is high
  - ZSTD already handles a lot of regularity well

## Recommended Next Order

1. keep hybrid DNA transforms as explicit archive presets, not general defaults
2. benchmark/tune ordinal ID store only for targeted corpora, not global defaults
3. keep header transforms as advanced optional archive features only

## Bottom Line

The format is no longer suffering from obvious metadata bloat.

Most remaining size is now:

- real sequence payload
- real header payload
- necessary lookup metadata

So remaining work should be treated as optimization, not rescue.
