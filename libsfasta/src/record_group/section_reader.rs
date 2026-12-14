use super::{
    CHUNK_TABLE_ROW_BYTES, DecodedLaneCache, GROUP_TABLE_ROW_BYTES, GroupMeta,
    HASH_BUCKET_ROW_BYTES, HashFingerprintPolicy, LEGACY_VERSION,
    LENGTH_INDEX_VERSION, MAGIC, ORDINAL_LENGTH_FOOTER_BYTES,
    OrdinalLengthDirectory, OrdinalLengthIndex, QualityCodec, RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES,
    RecordGroupCodecs, RecordGroupSizeAccounting, RecordGroupStatic,
    RecordGroupStore, VERSION, accounting_summary::read_accounting_summary,
    expect_magic, read_compression_config, read_table_rows, read_u8, read_u32, read_u64,
    record_group_dictionary_bytes,
};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read, Seek, SeekFrom},
    sync::Arc,
};

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

struct SectionHeader {
    version: u32,
    offset: u64,
    end: u64,
    record_count: u64,
    group_count: u32,
    has_qualities: bool,
    codecs: RecordGroupCodecs,
    group_table: u64,
    hash_index: u64,
    length_footer: u64,
    accounting_footer: u64,
}

impl SectionHeader {
    fn read(input: &mut (impl Read + Seek), offset: u64) -> io::Result<Self> {
        input.seek(SeekFrom::Start(offset))?;
        expect_magic(input, MAGIC)?;
        let version = read_u32(input)?;
        if !matches!(version, LEGACY_VERSION | LENGTH_INDEX_VERSION | VERSION) {
            return Err(invalid("unsupported record-group version"));
        }
        let record_count = read_u64(input)?;
        let group_count = read_u32(input)?;
        let has_qualities = read_u8(input)? != 0;
        let codecs = RecordGroupCodecs {
            ids: Arc::new(read_compression_config(input)?),
            headers: Arc::new(read_compression_config(input)?),
            sequences: Arc::new(read_compression_config(input)?),
            qualities: Arc::new(QualityCodec::from_file(
                read_compression_config(input)?,
            )?),
            metadata: Arc::new(read_compression_config(input)?),
        };
        let group_table = read_u64(input)?;
        let hash_index = read_u64(input)?;
        let length_footer = if version >= LENGTH_INDEX_VERSION {
            read_u64(input)?
        } else {
            0
        };
        let accounting_footer = if version >= VERSION {
            read_u64(input)?
        } else {
            0
        };
        let end = input.stream_position()?;
        Ok(Self {
            version,
            offset,
            end,
            record_count,
            group_count,
            has_qualities,
            codecs,
            group_table,
            hash_index,
            length_footer,
            accounting_footer,
        })
    }

    fn has_accounting(&self) -> bool {
        self.version >= VERSION
    }

    fn has_hash_index(&self, group_table_end: u64) -> bool {
        let data_end = if self.has_accounting() {
            self.accounting_footer
        } else {
            self.offset
        };
        // An indexed empty section can start at offset zero. The table
        // ending at the data boundary distinguishes an absent index.
        !(self.version >= LENGTH_INDEX_VERSION
            && self.hash_index == 0
            && group_table_end == data_end)
    }
}

fn read_groups(
    input: &mut (impl Read + Seek),
    header: &SectionHeader,
    file_len: u64,
) -> io::Result<(Vec<GroupMeta>, u64)> {
    let table_len = u64::from(header.group_count) * GROUP_TABLE_ROW_BYTES;
    let table_end = header
        .group_table
        .checked_add(table_len)
        .ok_or_else(|| invalid("record-group table offset overflow"))?;
    if table_end > file_len {
        return Err(invalid("record-group table exceeds the input length"));
    }

    input.seek(SeekFrom::Start(header.group_table))?;
    let mut first_ordinal = 0u64;
    let groups = read_table_rows(
        input,
        header.group_count as usize,
        GROUP_TABLE_ROW_BYTES as usize,
        |row| {
            let group = decode_group_row(row);
            if u64::from(group.first_ordinal) != first_ordinal {
                return Err(invalid(
                    "record-group ordinal ranges are not contiguous",
                ));
            }
            first_ordinal =
                u64::from(group.first_ordinal) + u64::from(group.record_count);
            validate_group_payload(&group, file_len)?;
            Ok(group)
        },
    )?;
    if first_ordinal != header.record_count {
        return Err(invalid(
            "record-group counts do not match the file record count",
        ));
    }
    debug_assert_eq!(input.stream_position()?, table_end);
    Ok((groups, table_end))
}

fn decode_group_row(row: &[u8]) -> GroupMeta {
    let u32_at = |start| {
        u32::from_le_bytes(row[start..start + 4].try_into().unwrap())
    };
    let u64_at = |start| {
        u64::from_le_bytes(row[start..start + 8].try_into().unwrap())
    };
    GroupMeta {
        first_ordinal: u32_at(0),
        record_count: u32_at(4),
        payload_offset: u64_at(8),
        payload_len: u64_at(16),
        sequences_len: u32_at(24),
        sequence_metadata_len: u32_at(28),
        sequence_metadata_offset: u64_at(32),
        sequence_metadata_compressed_len: u32_at(40),
        sequence_chunk_count: u32_at(44),
        fixed_sequence_len: u32_at(48),
    }
}

fn validate_group_payload(group: &GroupMeta, file_len: u64) -> io::Result<()> {
    let payload_end = group
        .payload_offset
        .checked_add(group.payload_len)
        .ok_or_else(|| invalid("record-group payload range overflow"))?;
    if payload_end > file_len {
        return Err(invalid("record-group payload exceeds the input length"));
    }
    let metadata_end = group
        .sequence_metadata_offset
        .checked_add(u64::from(group.sequence_metadata_compressed_len))
        .ok_or_else(|| {
            invalid("record-group sequence metadata range overflow")
        })?;
    let table_bytes =
        u64::from(group.sequence_chunk_count) * CHUNK_TABLE_ROW_BYTES;
    let sequence_table_end = metadata_end
        .checked_add(table_bytes)
        .ok_or_else(|| invalid("record-group sequence table range overflow"))?;
    if group.sequence_metadata_offset < group.payload_offset
        || sequence_table_end > payload_end
    {
        return Err(invalid(
            "record-group sequence directory exceeds its payload",
        ));
    }
    Ok(())
}

#[derive(Default)]
struct HashIndexLayout {
    bucket_count: usize,
    entry_count: usize,
    buckets_offset: u64,
    entries_offset: u64,
    end: u64,
    row_bytes: u64,
}

impl HashIndexLayout {
    fn read(
        input: &mut (impl Read + Seek),
        header: &SectionHeader,
        file_len: u64,
    ) -> io::Result<Self> {
        input.seek(SeekFrom::Start(header.hash_index))?;
        let mut magic = [0; 4];
        input.read_exact(&mut magic)?;
        let row_bytes = super::hash_deltas::row_bytes(magic, header.version)?;
        let bucket_count = read_u32(input)? as usize;
        let entries = read_u64(input)?;
        let entry_count = usize::try_from(entries).map_err(|_| {
            invalid("record-group hash entry count exceeds platform limits")
        })?;
        if !bucket_count.is_power_of_two()
            || bucket_count > entry_count.max(1)
            || entries > header.record_count
        {
            return Err(invalid(
                "record-group hash index counts are inconsistent",
            ));
        }
        let buckets_offset = input.stream_position()?;
        let bucket_bytes = bucket_count as u64 * HASH_BUCKET_ROW_BYTES;
        let entries_offset =
            buckets_offset.checked_add(bucket_bytes).ok_or_else(|| {
                invalid("record-group hash entry offset overflow")
            })?;
        let entry_bytes = entries.checked_mul(row_bytes).ok_or_else(|| {
            invalid("record-group hash entry table is too large")
        })?;
        let end = entries_offset.checked_add(entry_bytes).ok_or_else(|| {
            invalid("record-group hash index length overflow")
        })?;
        if end > file_len {
            return Err(invalid(
                "record-group hash index exceeds the input length",
            ));
        }
        Ok(Self {
            bucket_count,
            entry_count,
            row_bytes,
            buckets_offset,
            entries_offset,
            end,
        })
    }
}

fn read_ordinal_lengths(
    input: &mut (impl Read + Seek),
    header: &SectionHeader,
    groups: &[GroupMeta],
    file_len: u64,
) -> io::Result<Option<Arc<OrdinalLengthDirectory>>> {
    if header.length_footer == 0 {
        return Ok(None);
    }
    let end = header
        .length_footer
        .checked_add(ORDINAL_LENGTH_FOOTER_BYTES as u64)
        .ok_or_else(|| invalid("ordinal-length index range overflow"))?;
    if end != header.group_table {
        return Err(invalid(
            "ordinal-length index does not end at the group table",
        ));
    }
    let directory = OrdinalLengthDirectory::read_from(
        input,
        file_len,
        header.length_footer,
        header.record_count,
    )?;
    if groups.iter().any(|group| {
        group.payload_offset + group.payload_len > directory.payload_offset()
    }) {
        return Err(invalid(
            "ordinal-length index overlaps a record-group payload",
        ));
    }
    Ok(Some(Arc::new(directory)))
}

fn read_accounting(
    input: &mut (impl Read + Seek),
    header: &SectionHeader,
    data_end: u64,
    total_bytes: u64,
) -> io::Result<Option<RecordGroupSizeAccounting>> {
    if !header.has_accounting() {
        return Ok(None);
    }
    let end = header
        .accounting_footer
        .checked_add(RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64)
        .ok_or_else(|| {
            invalid("record-group accounting footer range overflow")
        })?;
    if end != header.offset {
        return Err(invalid(
            "record-group accounting footer is not adjacent to the section header",
        ));
    }
    if header.accounting_footer != data_end {
        return Err(invalid(
            "record-group accounting footer does not follow the section data",
        ));
    }
    let mut accounting =
        read_accounting_summary(input, header.accounting_footer)?;
    accounting.accounted_bytes = accounting.component_bytes()?;
    accounting.residual_bytes = total_bytes
        .checked_sub(accounting.accounted_bytes)
        .ok_or_else(|| {
            invalid("record-group accounting exceeds the section length")
        })?;
    Ok(Some(accounting))
}

fn section_bytes(
    header: &SectionHeader,
    groups: &[GroupMeta],
    ordinal_lengths: Option<&OrdinalLengthDirectory>,
    group_table_end: u64,
    hash_end: u64,
) -> u64 {
    let mut start = header.group_table.min(header.offset);
    let mut end = group_table_end.max(hash_end).max(header.end);
    for group in groups {
        start = start.min(group.payload_offset);
        end = end.max(group.payload_offset + group.payload_len);
    }
    if let Some(index) = ordinal_lengths {
        start = start.min(index.payload_offset());
        end =
            end.max(index.footer_offset() + ORDINAL_LENGTH_FOOTER_BYTES as u64);
    }
    if header.has_hash_index(group_table_end) {
        start = start.min(header.hash_index);
    }
    if header.has_accounting() {
        start = start.min(header.accounting_footer);
        end = end.max(
            header
                .accounting_footer
                .saturating_add(RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64),
        );
    }
    end - start
}

impl RecordGroupStore {
    pub fn from_reader<R: Read + Seek>(
        input: &mut R,
        offset: u64,
    ) -> io::Result<Self> {
        let file_len = input.seek(SeekFrom::End(0))?;
        let header = SectionHeader::read(input, offset)?;
        let dictionary_bytes = record_group_dictionary_bytes(&header.codecs)?;
        let section_header_bytes = header
            .end
            .checked_sub(offset)
            .and_then(|bytes| bytes.checked_sub(dictionary_bytes))
            .ok_or_else(|| {
                invalid("record-group section header size is inconsistent")
            })?;
        let (groups, group_table_end) = read_groups(input, &header, file_len)?;

        let hash_fingerprint_policy =
            HashFingerprintPolicy::for_record_group_version(header.version);
        let hash_entry_row_bytes = hash_fingerprint_policy.row_bytes();
        let hash_index_present = header.has_hash_index(group_table_end);
        let hash = if hash_index_present {
            HashIndexLayout::read(
                input,
                &header,
                file_len,
            )?
        } else {
            HashIndexLayout::default()
        };
        let ordinal_lengths = read_ordinal_lengths(input, &header, &groups, file_len)?;
        let total_bytes = section_bytes(
            &header,
            &groups,
            ordinal_lengths.as_deref(),
            group_table_end,
            hash.end,
        );
        let data_end = if hash_index_present {
            hash.end
        } else {
            group_table_end
        };
        let persisted_accounting =
            read_accounting(input, &header, data_end, total_bytes)?;

        let shared = Arc::new(RecordGroupStatic {
            offset,
            total_bytes,
            section_header_bytes,
            dictionary_bytes,
            record_count: header.record_count,
            has_qualities: header.has_qualities,
            codecs: header.codecs,
            groups,
            hash_index_offset: header.hash_index,
            hash_buckets_offset: hash.buckets_offset,
            hash_entries_offset: hash.entries_offset,
            hash_bucket_count: hash.bucket_count,
            hash_entry_count: hash.entry_count,
            hash_entry_row_bytes: if hash_index_present { hash.row_bytes } else { hash_entry_row_bytes },
            hash_fingerprint_policy,
            hash_index_present,
            ordinal_lengths,
            persisted_accounting,
        });
        shared.validate_persisted_accounting()?;

        let ordinal_lengths =
            shared.ordinal_lengths.clone().map(OrdinalLengthIndex::new);
        Ok(Self {
            shared,
            read_ahead: None,
            buckets: None,
            bucket_rows: HashMap::new(),
            bucket_entries: HashMap::new(),
            full_hash_entries: None,
            cache: VecDeque::new(),
            sequence_cache: VecDeque::new(),
            id_sequence_cache: VecDeque::new(),
            decoded_sequence_chunks: DecodedLaneCache::default(),
            decoded_quality_chunks: DecodedLaneCache::default(),
            compressed_scratch: Vec::new(),
            ordinal_lengths,
        })
    }
}
