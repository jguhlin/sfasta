# Record identifiers

The 0.4.0-rc.1 writer preserves the case of record IDs. Exact lookups
distinguish `Chr1` from `chr1`. When multiple records have the same ID,
an ID lookup returns the first occurrence. Each occurrence is accessible
by its zero-based input ordinal. [ID index specification](FORMAT.md#record-group-id-hash-index)
