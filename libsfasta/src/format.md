# SFASTA file format

The 0.4.0-rc.1 writer emits container version 1 with record-group version 6.
The [file format specification](../../FORMAT.md) defines the byte layout,
codec identifiers, indexes and subsequence coordinates.

To trace a read through the crate, start with `formats/sfasta.rs`, which
opens the container and follows the directory's `sequences_loc` pointer.
`record_group/section_reader.rs` opens the record-group section and reads
its group and index metadata. `record_group/writer.rs` and
`record_group/writer/encoder.rs` show how those sections and their frames
are written.

The B+ tree under `index/` and the sequence-location store under
`datatypes/seq_loc.rs` belong to the legacy stream layout.
