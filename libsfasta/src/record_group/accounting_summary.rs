use std::io::{self, Read, Seek, SeekFrom, Write};

use xxhash_rust::xxh3::xxh3_64;

use super::RecordGroupSizeAccounting;

const MAGIC: &[u8; 4] = b"SFRS";
const VERSION: u16 = 1;
const FLAGS: u16 = 0;
const FIELD_COUNT: usize = 22;
const CHECKSUM_OFFSET: usize = 8 + FIELD_COUNT * size_of::<u64>();
pub(crate) const RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES: usize =
    CHECKSUM_OFFSET + size_of::<u64>();

const _: () = assert!(RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES == 192);

fn invalid_data(message: &str) -> io::Error
{
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn fields(accounting: RecordGroupSizeAccounting) -> [u64; FIELD_COUNT]
{
    [
        accounting.section_header_bytes,
        accounting.dictionary_bytes,
        accounting.group_header_bytes,
        accounting.ids_bytes,
        accounting.headers_bytes,
        accounting.record_metadata_bytes,
        accounting.sequence_metadata_bytes,
        accounting.sequence_chunk_metadata_bytes,
        accounting.sequence_payload_bytes,
        accounting.quality_chunk_metadata_bytes,
        accounting.quality_payload_bytes,
        accounting.length_index_payload_bytes,
        accounting.length_index_directory_bytes,
        accounting.length_index_footer_bytes,
        accounting.length_index_logical_bytes,
        accounting.length_index_fixed_pages,
        accounting.length_index_packed_pages,
        accounting.group_table_bytes,
        accounting.hash_header_bytes,
        accounting.hash_bucket_bytes,
        accounting.hash_entry_bytes,
        accounting.accounting_footer_bytes,
    ]
}

fn from_fields(values: [u64; FIELD_COUNT]) -> RecordGroupSizeAccounting
{
    RecordGroupSizeAccounting {
        section_header_bytes: values[0],
        dictionary_bytes: values[1],
        group_header_bytes: values[2],
        ids_bytes: values[3],
        headers_bytes: values[4],
        record_metadata_bytes: values[5],
        sequence_metadata_bytes: values[6],
        sequence_chunk_metadata_bytes: values[7],
        sequence_payload_bytes: values[8],
        quality_chunk_metadata_bytes: values[9],
        quality_payload_bytes: values[10],
        length_index_payload_bytes: values[11],
        length_index_directory_bytes: values[12],
        length_index_footer_bytes: values[13],
        length_index_logical_bytes: values[14],
        length_index_fixed_pages: values[15],
        length_index_packed_pages: values[16],
        group_table_bytes: values[17],
        hash_header_bytes: values[18],
        hash_bucket_bytes: values[19],
        hash_entry_bytes: values[20],
        accounting_footer_bytes: values[21],
        accounted_bytes: 0,
        residual_bytes: 0,
    }
}

pub(crate) fn write_accounting_summary<W: Write>(
    output: &mut W,
    accounting: RecordGroupSizeAccounting,
) -> io::Result<()>
{
    let mut encoded = [0u8; RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES];
    encoded[..4].copy_from_slice(MAGIC);
    encoded[4..6].copy_from_slice(&VERSION.to_le_bytes());
    encoded[6..8].copy_from_slice(&FLAGS.to_le_bytes());
    for (index, value) in fields(accounting).iter().enumerate() {
        let start = 8 + index * size_of::<u64>();
        encoded[start..start + 8].copy_from_slice(&value.to_le_bytes());
    }
    let checksum = xxh3_64(&encoded[..CHECKSUM_OFFSET]);
    encoded[CHECKSUM_OFFSET..].copy_from_slice(&checksum.to_le_bytes());
    output.write_all(&encoded)
}

pub(crate) fn read_accounting_summary<R: Read + Seek>(
    input: &mut R,
    offset: u64,
) -> io::Result<RecordGroupSizeAccounting>
{
    input.seek(SeekFrom::Start(offset))?;
    let mut encoded = [0u8; RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES];
    input.read_exact(&mut encoded)?;
    if &encoded[..4] != MAGIC {
        return Err(invalid_data("invalid record-group accounting magic"));
    }
    if u16::from_le_bytes(encoded[4..6].try_into().unwrap()) != VERSION {
        return Err(invalid_data(
            "unsupported record-group accounting version",
        ));
    }
    if u16::from_le_bytes(encoded[6..8].try_into().unwrap()) != FLAGS {
        return Err(invalid_data("unsupported record-group accounting flags"));
    }
    let expected =
        u64::from_le_bytes(encoded[CHECKSUM_OFFSET..].try_into().unwrap());
    if xxh3_64(&encoded[..CHECKSUM_OFFSET]) != expected {
        return Err(invalid_data("record-group accounting checksum mismatch"));
    }
    let mut values = [0u64; FIELD_COUNT];
    for (index, value) in values.iter_mut().enumerate() {
        let start = 8 + index * size_of::<u64>();
        *value =
            u64::from_le_bytes(encoded[start..start + 8].try_into().unwrap());
    }
    Ok(from_fields(values))
}

#[cfg(test)]
mod tests
{
    use std::io::Cursor;

    use super::*;

    #[test]
    fn accounting_summary_roundtrips_and_checksums()
    {
        let accounting = RecordGroupSizeAccounting {
            section_header_bytes: 80,
            dictionary_bytes: 11,
            sequence_payload_bytes: 123_456,
            hash_entry_bytes: 654,
            accounting_footer_bytes: RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES
                as u64,
            ..RecordGroupSizeAccounting::default()
        };
        let mut encoded = Cursor::new(Vec::new());
        write_accounting_summary(&mut encoded, accounting).unwrap();
        assert_eq!(
            encoded.get_ref().len(),
            RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES
        );
        encoded.set_position(0);
        assert_eq!(
            read_accounting_summary(&mut encoded, 0).unwrap(),
            accounting
        );

        encoded.get_mut()[32] ^= 1;
        assert_eq!(
            read_accounting_summary(&mut encoded, 0).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
