//! Fixed-width ordinal gaps in the record-group ID index.

use super::{HashBucket, HashEntry, HashEntryV5Row};
use std::io::{self, Read, Write};

pub(super) fn magic(row_bytes: u64) -> &'static [u8; 4]
{
    match row_bytes {
        3 => b"SFH1",
        4 => b"SFH2",
        5 => b"SFH3",
        _ => super::HASH_MAGIC,
    }
}

pub(super) fn row_bytes(magic: [u8; 4], version: u32) -> io::Result<u64>
{
    match &magic {
        b"SFHI" if version == super::LEGACY_VERSION => {
            Ok(super::LEGACY_HASH_ENTRY_ROW_BYTES)
        }
        b"SFHI" => Ok(super::HASH_ENTRY_ROW_BYTES),
        b"SFH1" if version == super::VERSION => Ok(3),
        b"SFH2" if version == super::VERSION => Ok(4),
        b"SFH3" if version == super::VERSION => Ok(5),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid record-group hash index magic",
        )),
    }
}

pub(super) fn write_entries<W: Write>(
    output: &mut W,
    buckets: &[HashBucket],
    entries: &[HashEntryV5Row],
    row_bytes: usize,
) -> io::Result<()>
{
    if row_bytes == 6 {
        return output.write_all(entries.as_flattened());
    }
    let mut encoded = [0u8; 3072];
    for bucket in buckets {
        let start = bucket.start as usize;
        let mut previous = 0;
        for rows in entries[start..start + bucket.count as usize].chunks(512) {
            let block = &mut encoded[..rows.len() * row_bytes];
            for (row, dest) in
                rows.iter().zip(block.chunks_exact_mut(row_bytes))
            {
                let ordinal = u32::from_le_bytes(row[2..].try_into().unwrap());
                dest[..2].copy_from_slice(&row[..2]);
                dest[2..].copy_from_slice(
                    &(ordinal - previous).to_le_bytes()[..row_bytes - 2],
                );
                previous = ordinal;
            }
            output.write_all(block)?;
        }
    }
    Ok(())
}

pub(super) fn read_bucket<R: Read>(
    input: &mut R,
    mut count: usize,
    row_bytes: usize,
    record_count: u64,
    entries: &mut Vec<HashEntry>,
) -> io::Result<()>
{
    let mut encoded = [0u8; 3072];
    let mut previous = 0u32;
    let mut first = true;
    while count != 0 {
        let rows = count.min(encoded.len() / row_bytes);
        let block = &mut encoded[..rows * row_bytes];
        input.read_exact(block)?;
        for row in block.chunks_exact(row_bytes) {
            let gap = match row {
                [_, _, a] => u32::from(*a),
                [_, _, a, b] => u32::from(u16::from_le_bytes([*a, *b])),
                [_, _, a, b, c] => u32::from_le_bytes([*a, *b, *c, 0]),
                _ => unreachable!(),
            };
            let ordinal = previous
                .checked_add(gap)
                .filter(|n| u64::from(*n) < record_count && (first || gap != 0))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid hash ordinal gap",
                    )
                })?;
            entries.push(HashEntry {
                fingerprint: u32::from(u16::from_le_bytes([row[0], row[1]])),
                ordinal,
            });
            previous = ordinal;
            first = false;
        }
        count -= rows;
    }
    Ok(())
}

#[cfg(test)]
mod tests
{
    use super::*;
    use std::io::Cursor;

    #[test]
    fn bucket_roundtrips_across_blocks_and_resets_at_boundaries()
    {
        for width in [3, 4, 5] {
            let step = match width {
                3 => 7,
                4 => 513,
                _ => 65_541,
            };
            let mut rows = Vec::new();
            let buckets = [
                HashBucket {
                    start: 0,
                    count: 3500,
                },
                HashBucket {
                    start: 3500,
                    count: 0,
                },
                HashBucket {
                    start: 3500,
                    count: 75,
                },
            ];
            for b in &buckets {
                for j in 0..b.count {
                    rows.push(super::super::encode_hash_entry_v5(
                        j as u16,
                        j * step,
                    ));
                }
            }
            let mut encoded = Vec::new();
            write_entries(&mut encoded, &buckets, &rows, width).unwrap();
            let mut input = Cursor::new(encoded);
            let mut decoded = Vec::new();
            for b in &buckets {
                read_bucket(
                    &mut input,
                    b.count as usize,
                    width,
                    u64::from(u32::MAX),
                    &mut decoded,
                )
                .unwrap();
            }
            let recovered: Vec<_> = decoded
                .into_iter()
                .map(|entry| {
                    super::super::encode_hash_entry_v5(
                        entry.fingerprint as u16,
                        entry.ordinal,
                    )
                })
                .collect();
            assert_eq!(recovered, rows);
        }
    }

    #[test]
    fn invalid_or_truncated_gaps_are_rejected()
    {
        for bytes in [
            &[0, 0, 10][..],
            &[0, 0, 3, 0, 0, 0],
            &[0, 0, 3, 0, 0, 9],
            &[0, 0],
        ] {
            let mut reader = bytes;
            let count = bytes.len().div_ceil(3);
            assert!(
                read_bucket(&mut reader, count, 3, 10, &mut Vec::new())
                    .is_err()
            );
        }
        assert!(
            row_bytes(*b"SFH2", super::super::LENGTH_INDEX_VERSION).is_err()
        );
        assert!(row_bytes(*b"SFH9", super::super::VERSION).is_err());
    }
}
