# SFASTA in Rust

`libsfasta` reads and writes indexed FASTA and FASTQ archives. To query an
existing file, open it with `SfastaParser::open("reads.sfasta")?`. The reader
supports exact IDs and zero-based input ordinals. Sequence windows use a
zero-based start and an exclusive end.

## Write and query an archive in memory

This example uses the same two reads as the CLI quickstart. The converter
accepts a reader and a seekable destination. `try_convert` returns the
completed destination or an I/O error.

```rust
use std::error::Error;
use std::io::Cursor;

use libsfasta::prelude::{Converter, SequenceSliceRequest, SfastaParser};

fn main() -> Result<(), Box<dyn Error>> {
    let mut input = &b"@alpha note\nACGT\n+\n!I!I\n@beta\nNNuacg\n+\n123456\n"[..];
    let output = Converter::default().try_convert(&mut input, Box::new(Cursor::new(Vec::new())))?;
    let mut archive = SfastaParser::open_from_buffer(*output)?;

    let requests = [
        SequenceSliceRequest { id: "beta", start: 1, end: 5 },
        SequenceSliceRequest { id: "absent", start: 0, end: 2 },
    ];
    let by_id = archive.get_sequence_slices_by_ids(&requests)?;
    assert_eq!(by_id, vec![Some(b"Nuac".to_vec()), None]);

    let by_ordinal = archive.get_sequence_window_by_ordinal(1, 1, 5)?;
    assert_eq!(by_ordinal, by_id[0]);
    assert_eq!(archive.sequence_len_by_ordinal(1)?, Some(6));
    Ok(())
}
```

For repeated parallel reads from a local archive, `SfastaReadSession::open_pread`
shares one open file across batches. For sequential access, `SfastaParser::open`
uses buffered reads. The specification describes the tables and frames used
by each kind of query. [File format specification](https://jguhlin.github.io/sfasta/book/file_format.html)
