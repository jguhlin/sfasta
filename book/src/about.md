# About SFASTA

SFASTA stores FASTA and FASTQ records in an immutable, indexed archive. Records
keep their input order. A reader can look up an exact ID, fetch a sequence
window by ordinal or export the whole archive in order. Sequence bytes retain
their case and ambiguity symbols, and FASTQ records retain their quality scores.

The 0.4.0-rc.1 writer produces container version 1 with record-group version 6.
Groups hold consecutive records. Sequence and quality bytes are split into
independently compressed frames, so a window into a long read or chromosome
can touch just the frames that cover it.

- To convert, query and export two FASTQ reads, follow the [CLI quickstart](cli.md).
- To fetch subsequences or batches in an application, see [Python queries](python.md) or [Rust queries](rust.md).
- For byte offsets, encodings and version numbers, use the [file format specification](file_format.md).
- For the steps involved in a query, see [how readers locate records](structs.md).
- For a worked example of a window that crosses a frame boundary, see [compressed frames](datatypes/compressed_blocks.md).
