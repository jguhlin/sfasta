use super::hash_deltas;
use super::{
    GROUP_TABLE_ROW_BYTES, GroupMeta, HASH_BUCKET_ROW_BYTES,
    HASH_ENTRY_ROW_BYTES, HASH_HEADER_BYTES, HashBucket,
    HashBuildRecord, HashEntryV5Row, MAGIC, MAX_RECORDS_PER_GROUP,
    ORDINAL_LENGTH_FOOTER_BYTES, ORDINAL_LENGTH_INDEX_MIN_RECORDS,
    QualityCodec, RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES, RecordGroupCodecs,
    RecordGroupRecord, RecordGroupSizeAccounting, RecordMeta,
    VARIABLE_SEQUENCE_LEN, VERSION,
    accounting_summary::write_accounting_summary, encode_hash_build_record,
    encode_hash_entry_v5, hash_bucket_count_for_entries, hash_build_bucket,
    hash_build_fingerprint, order2, ordinal_lengths::OrdinalLengthIndexBuilder,
    record_group_dictionary_bytes, should_write_ordinal_length_index, write_u8,
    write_u32, write_u64,
};
use crate::{
    datatypes::RecordGroupCompressionProfile,
    libcompression::{CompressionTransform, write_compression_config},
};
use std::{
    io::{self, Seek, Write},
    sync::Arc,
};
use xxhash_rust::xxh3::xxh3_64;

mod encoder;

use encoder::encode_prepared_record_group;
#[cfg(test)]
pub(super) use encoder::{
    choose_sequence_chunk_target, compress_adaptive_record_aligned_chunks,
    compress_quality_chunks, compress_record_aligned_chunks,
    compress_sequence_chunks,
};

#[derive(Debug, PartialEq, Eq)]
enum EncodedOrdinalLengths
{
    Fixed
    {
        len: u32,
        count: u32,
    },
    Explicit(Vec<u32>),
}

impl EncodedOrdinalLengths
{
    fn from_records(records: &[RecordMeta]) -> io::Result<Self>
    {
        let count = u32::try_from(records.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "record group contains too many ordinal lengths",
            )
        })?;
        let Some(first) = records.first() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot describe lengths for an empty record group",
            ));
        };
        if first.sequence_len != VARIABLE_SEQUENCE_LEN
            && records
                .iter()
                .all(|record| record.sequence_len == first.sequence_len)
        {
            Ok(Self::Fixed {
                len: first.sequence_len,
                count,
            })
        } else {
            Ok(Self::Explicit(
                records.iter().map(|record| record.sequence_len).collect(),
            ))
        }
    }

    fn count(&self) -> usize
    {
        match self {
            Self::Fixed { count, .. } => *count as usize,
            Self::Explicit(lengths) => lengths.len(),
        }
    }

    fn fixed_len(&self) -> Option<u32>
    {
        match self {
            Self::Fixed { len, .. } => Some(*len),
            Self::Explicit(_) => None,
        }
    }

    fn retained_bytes(&self) -> usize
    {
        match self {
            Self::Fixed { .. } => 0,
            Self::Explicit(lengths) => {
                lengths.capacity().saturating_mul(size_of::<u32>())
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct PreparedRecordGroup
{
    group_index: u32,
    first_ordinal: u32,
    ids: Vec<u8>,
    headers: Vec<u8>,
    sequences: Vec<u8>,
    qualities: Vec<u8>,
    records: Vec<RecordMeta>,
    ordinal_lengths: EncodedOrdinalLengths,
}

impl PreparedRecordGroup
{
    pub(crate) fn group_index(&self) -> u32
    {
        self.group_index
    }

    pub(crate) fn retained_bytes(&self) -> usize
    {
        self.ids
            .capacity()
            .saturating_add(self.headers.capacity())
            .saturating_add(self.sequences.capacity())
            .saturating_add(self.qualities.capacity())
            .saturating_add(
                self.records
                    .capacity()
                    .saturating_mul(size_of::<RecordMeta>()),
            )
            .saturating_add(self.ordinal_lengths.retained_bytes())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct EncodedRecordGroup
{
    group_index: u32,
    first_ordinal: u32,
    record_count: u32,
    payload: Vec<u8>,
    sequences_len: u32,
    sequence_metadata_len: u32,
    sequence_metadata_offset: u64,
    sequence_metadata_compressed_len: u32,
    sequence_chunk_count: u32,
    fixed_sequence_len: u32,
    ordinal_lengths: EncodedOrdinalLengths,
    accounting: RecordGroupSizeAccounting,
}

#[derive(Debug, Clone)]
pub(crate) struct RecordGroupEncoder
{
    codecs: RecordGroupCodecs,
    profile: RecordGroupCompressionProfile,
}

impl RecordGroupEncoder
{
    pub(crate) fn encode(
        &self,
        prepared: PreparedRecordGroup,
        parallel_chunks: bool,
    ) -> io::Result<EncodedRecordGroup>
    {
        encode_prepared_record_group(
            &self.codecs,
            &self.profile,
            prepared,
            parallel_chunks,
        )
    }
}

pub struct RecordGroupWriter
{
    pub(super) codecs: RecordGroupCodecs,
    pub(super) profile: RecordGroupCompressionProfile,
    groups: Vec<GroupMeta>,
    pub(super) hash_records: Vec<HashBuildRecord>,
    build_hash_index: bool,
    pub(super) pending: Vec<RecordGroupRecord>,
    pending_bytes: usize,
    pub(super) next_ordinal: u32,
    next_group_index: u32,
    has_qualities: bool,
    quality_mode: Option<bool>,
    ordinal_length_builder: Option<OrdinalLengthIndexBuilder>,
    all_groups_fixed_length: bool,
    ordinal_length_index_min_records: u32,
    accounting: RecordGroupSizeAccounting,
}

impl RecordGroupWriter
{
    pub fn new(sequence_transform: CompressionTransform) -> Self
    {
        let mut profile = RecordGroupCompressionProfile::default();
        profile.sequences.pre_compression_transform = sequence_transform;
        let codecs = RecordGroupCodecs::from(&profile);
        Self::from_profile(profile, codecs)
    }

    pub fn with_profile(
        mut profile: RecordGroupCompressionProfile,
        sequence_transform: CompressionTransform,
    ) -> Self
    {
        profile.sequences.pre_compression_transform = sequence_transform;
        let codecs = RecordGroupCodecs::from(&profile);
        Self::from_profile(profile, codecs)
    }

    fn from_profile(
        profile: RecordGroupCompressionProfile,
        codecs: RecordGroupCodecs,
    ) -> Self
    {
        Self {
            codecs,
            profile,
            groups: Vec::new(),
            hash_records: Vec::new(),
            build_hash_index: true,
            pending: Vec::new(),
            pending_bytes: 0,
            next_ordinal: 0,
            next_group_index: 0,
            has_qualities: false,
            quality_mode: None,
            ordinal_length_builder: None,
            all_groups_fixed_length: true,
            ordinal_length_index_min_records: ORDINAL_LENGTH_INDEX_MIN_RECORDS,
            accounting: RecordGroupSizeAccounting::default(),
        }
    }

    #[cfg(test)]
    pub(super) fn with_ordinal_length_index_min_records(
        mut self,
        min_records: u32,
    ) -> Self
    {
        self.ordinal_length_index_min_records = min_records;
        self
    }

    pub(crate) fn with_experimental_order2_qualities(
        self,
        records: &[RecordGroupRecord],
    ) -> io::Result<Self>
    {
        let model = order2::Model::train(
            records
                .iter()
                .filter_map(|record| record.qualities.as_deref()),
        )?;
        self.with_experimental_order2_model(model)
    }

    pub(crate) fn with_experimental_order2_model(
        mut self,
        model: order2::Model,
    ) -> io::Result<Self>
    {
        self.codecs.qualities = Arc::new(QualityCodec {
            config: model.to_config()?,
            model: Some(model),
        });
        Ok(self)
    }

    pub fn with_sequence_dictionary(
        mut self,
        dictionary: Option<Vec<u8>>,
    ) -> Self
    {
        let sequences = self
            .codecs
            .sequences
            .as_ref()
            .clone()
            .with_compression_dict(dictionary);
        self.profile.sequences = sequences.clone();
        self.codecs.sequences = Arc::new(sequences);
        self
    }

    /// Enable or disable the ID hash index. Ordinal and linear reads
    /// remain available when the index is disabled.
    pub fn with_hash_index(mut self, enabled: bool) -> Self
    {
        self.build_hash_index = enabled;
        if !enabled {
            self.hash_records.clear();
        }
        self
    }

    pub(crate) fn encoder(&self) -> RecordGroupEncoder
    {
        RecordGroupEncoder {
            codecs: self.codecs.clone(),
            profile: self.profile.clone(),
        }
    }

    pub(crate) fn push_deferred(
        &mut self,
        record: RecordGroupRecord,
    ) -> io::Result<Option<PreparedRecordGroup>>
    {
        let record_has_qualities = record.qualities.is_some();
        if let Some(qualities) = &record.qualities
            && qualities.len() != record.sequence.len()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "record-group quality length must match sequence length",
            ));
        }
        if let Some(expected) = self.quality_mode
            && expected != record_has_qualities
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "record-group records must consistently include qualities",
            ));
        }
        self.quality_mode = Some(record_has_qualities);
        self.pending_bytes = self.pending_bytes.saturating_add(
            record.id.len()
                + record.header.as_ref().map_or(0, Vec::len)
                + record.sequence.len()
                + record.qualities.as_ref().map_or(0, Vec::len),
        );
        self.has_qualities = record_has_qualities;
        self.pending.push(record);
        if self.pending_bytes >= self.profile.group_target_bytes
            || self.pending.len() >= MAX_RECORDS_PER_GROUP
        {
            self.prepare_pending_group()
        } else {
            Ok(None)
        }
    }

    pub(crate) fn take_pending_group(
        &mut self,
    ) -> io::Result<Option<PreparedRecordGroup>>
    {
        self.prepare_pending_group()
    }

    pub fn push<W>(
        &mut self,
        output: &mut W,
        record: RecordGroupRecord,
    ) -> io::Result<()>
    where
        W: Write + Seek,
    {
        if let Some(prepared) = self.push_deferred(record)? {
            let encoded = encode_prepared_record_group(
                &self.codecs,
                &self.profile,
                prepared,
                false,
            )?;
            self.commit_encoded_group(output, encoded)?;
        }
        Ok(())
    }

    pub fn finish<W>(mut self, output: &mut W) -> io::Result<u64>
    where
        W: Write + Seek,
    {
        self.flush_group(output)?;
        let length_index_footer_offset = self.write_length_index(output)?;
        let group_table_offset = self.write_group_table(output)?;
        let hash_index_offset = self.write_hash_index_if_enabled(output)?;
        self.write_section_footer(
            output,
            length_index_footer_offset,
            group_table_offset,
            hash_index_offset,
        )
    }

    fn write_length_index<W: Write + Seek>(
        &mut self,
        output: &mut W,
    ) -> io::Result<u64>
    {
        let write_ordinal_lengths = should_write_ordinal_length_index(
            self.next_ordinal,
            self.ordinal_length_index_min_records,
            self.all_groups_fixed_length,
        );
        if !write_ordinal_lengths {
            // Dropping an unused builder also removes any spill file.
            self.ordinal_length_builder.take();
            return Ok(0);
        }
        let builder = self.ordinal_length_builder.take().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group lengths are missing their index builder",
            )
        })?;
        if builder.record_count() != u64::from(self.next_ordinal) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ordinal-length builder does not match the record count",
            ));
        }
        let written = builder.write_sidecar(output)?;
        self.accounting.length_index_payload_bytes = written.payload_bytes;
        self.accounting.length_index_directory_bytes = written.directory_bytes;
        self.accounting.length_index_footer_bytes =
            ORDINAL_LENGTH_FOOTER_BYTES as u64;
        self.accounting.length_index_logical_bytes = written
            .record_count
            .checked_mul(size_of::<u32>() as u64)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "ordinal-length logical size overflow",
                )
            })?;
        self.accounting.length_index_fixed_pages =
            u64::from(written.fixed_page_count);
        self.accounting.length_index_packed_pages =
            u64::from(written.packed_page_count);
        Ok(written.footer_offset)
    }

    fn write_group_table<W: Write + Seek>(
        &mut self,
        output: &mut W,
    ) -> io::Result<u64>
    {
        let group_table_offset = output.stream_position()?;
        for group in &self.groups {
            write_u32(output, group.first_ordinal)?;
            write_u32(output, group.record_count)?;
            write_u64(output, group.payload_offset)?;
            write_u64(output, group.payload_len)?;
            write_u32(output, group.sequences_len)?;
            write_u32(output, group.sequence_metadata_len)?;
            write_u64(output, group.sequence_metadata_offset)?;
            write_u32(output, group.sequence_metadata_compressed_len)?;
            write_u32(output, group.sequence_chunk_count)?;
            write_u32(output, group.fixed_sequence_len)?;
        }
        self.accounting.group_table_bytes = u64::try_from(self.groups.len())
            .ok()
            .and_then(|count| count.checked_mul(GROUP_TABLE_ROW_BYTES))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group table size overflow",
                )
            })?;
        Ok(group_table_offset)
    }

    fn write_hash_index_if_enabled<W: Write + Seek>(
        &mut self,
        output: &mut W,
    ) -> io::Result<u64>
    {
        if !self.build_hash_index {
            return Ok(0);
        }
        let offset = output.stream_position()?;
        let bucket_count =
            hash_bucket_count_for_entries(self.hash_records.len());
        self.accounting.hash_header_bytes = HASH_HEADER_BYTES;
        self.accounting.hash_bucket_bytes = (bucket_count as u64)
            .checked_mul(HASH_BUCKET_ROW_BYTES)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group hash bucket size overflow",
                )
            })?;
        self.accounting.hash_entry_bytes = self.write_hash_index(output)?;
        Ok(offset)
    }

    fn write_section_footer<W: Write + Seek>(
        &mut self,
        output: &mut W,
        length_index_footer_offset: u64,
        group_table_offset: u64,
        hash_index_offset: u64,
    ) -> io::Result<u64>
    {
        let accounting_footer_offset = output.stream_position()?;
        let mut section_header = Vec::new();
        section_header.write_all(MAGIC)?;
        write_u32(&mut section_header, VERSION)?;
        write_u64(&mut section_header, u64::from(self.next_ordinal))?;
        write_u32(&mut section_header, self.groups.len() as u32)?;
        write_u8(&mut section_header, u8::from(self.has_qualities))?;
        write_compression_config(&mut section_header, &self.codecs.ids)?;
        write_compression_config(&mut section_header, &self.codecs.headers)?;
        write_compression_config(&mut section_header, &self.codecs.sequences)?;
        write_compression_config(
            &mut section_header,
            &self.codecs.qualities.config,
        )?;
        write_compression_config(&mut section_header, &self.codecs.metadata)?;
        write_u64(&mut section_header, group_table_offset)?;
        write_u64(&mut section_header, hash_index_offset)?;
        write_u64(&mut section_header, length_index_footer_offset)?;
        write_u64(&mut section_header, accounting_footer_offset)?;

        self.accounting.dictionary_bytes =
            record_group_dictionary_bytes(&self.codecs)?;
        self.accounting.section_header_bytes =
            u64::try_from(section_header.len())
                .ok()
                .and_then(|bytes| {
                    bytes.checked_sub(self.accounting.dictionary_bytes)
                })
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group section header size is inconsistent",
                    )
                })?;
        self.accounting.accounting_footer_bytes =
            RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64;
        self.accounting.accounted_bytes = self.accounting.component_bytes()?;
        self.accounting.residual_bytes = 0;
        write_accounting_summary(output, self.accounting)?;

        let section_offset = output.stream_position()?;
        output.write_all(&section_header)?;
        let data_start = self
            .groups
            .first()
            .map_or(group_table_offset, |group| group.payload_offset);
        let written_bytes = output
            .stream_position()?
            .checked_sub(data_start)
            .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group section byte range is inconsistent",
            )
        })?;
        if written_bytes != self.accounting.accounted_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group writer accounting does not reconcile",
            ));
        }
        Ok(section_offset)
    }

    pub(super) fn flush_group<W>(&mut self, output: &mut W) -> io::Result<()>
    where
        W: Write + Seek,
    {
        let Some(prepared) = self.prepare_pending_group()? else {
            return Ok(());
        };
        let encoded = encode_prepared_record_group(
            &self.codecs,
            &self.profile,
            prepared,
            false,
        )?;
        self.commit_encoded_group(output, encoded)
    }

    fn prepare_pending_group(
        &mut self,
    ) -> io::Result<Option<PreparedRecordGroup>>
    {
        if self.pending.is_empty() {
            return Ok(None);
        }

        let pending_count =
            u32::try_from(self.pending.len()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record group contains too many records",
                )
            })?;
        let next_ordinal = self
            .next_ordinal
            .checked_add(pending_count)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record count exceeds the 32-bit ordinal limit",
                )
            })?;
        let next_group_index =
            self.next_group_index.checked_add(1).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group count exceeds the 32-bit limit",
                )
            })?;

        let lane_totals = validate_lane_lengths(&self.pending)?;
        let first_ordinal = self.next_ordinal;
        if self.build_hash_index
            && self.hash_records.len() != first_ordinal as usize
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group hash ordinals are not contiguous",
            ));
        }

        let ([ids, headers, sequences, qualities], records) =
            self.pack_pending_lanes(lane_totals);

        self.next_ordinal = next_ordinal;
        self.next_group_index = next_group_index;
        self.pending_bytes = 0;
        let ordinal_lengths = EncodedOrdinalLengths::from_records(&records)?;
        Ok(Some(PreparedRecordGroup {
            group_index: next_group_index - 1,
            first_ordinal,
            ids,
            headers,
            sequences,
            qualities,
            records,
            ordinal_lengths,
        }))
    }

    fn pack_pending_lanes(
        &mut self,
        lane_totals: [u64; 4],
    ) -> ([Vec<u8>; 4], Vec<RecordMeta>)
    {
        if self.pending.len() == 1 {
            let record = self.pending.pop().unwrap();
            if self.build_hash_index {
                self.hash_records
                    .push(encode_hash_build_record(xxh3_64(&record.id)));
            }
            let [id, header, sequence, quality] = lane_totals.map(|len| len as u32);
            let meta = RecordMeta {
                id_start: 0,
                id_len: id,
                header_start: 0,
                header_len: header,
                sequence_start: 0,
                sequence_len: sequence,
                quality_start: 0,
                quality_len: quality,
            };
            let lanes = [
                record.id,
                record.header.unwrap_or_default(),
                record.sequence,
                record.qualities.unwrap_or_default(),
            ];
            // Match the compact capacity of the multi-record path.
            return (lanes.map(compact_owned_lane), vec![meta]);
        }

        let mut ids = Vec::with_capacity(lane_totals[0] as usize);
        let mut headers = Vec::with_capacity(lane_totals[1] as usize);
        let mut sequences = Vec::with_capacity(lane_totals[2] as usize);
        let mut qualities = Vec::with_capacity(lane_totals[3] as usize);
        let mut records = Vec::with_capacity(self.pending.len());

        for record in self.pending.drain(..) {
            if self.build_hash_index {
                self.hash_records
                    .push(encode_hash_build_record(xxh3_64(&record.id)));
            }
            let [id, header, sequence, quality] = record_lanes(&record);
            let (id_start, id_len) = append_lane(&mut ids, id);
            let (header_start, header_len) = append_lane(&mut headers, header);
            let (sequence_start, sequence_len) =
                append_lane(&mut sequences, sequence);
            let (quality_start, quality_len) =
                append_lane(&mut qualities, quality);
            records.push(RecordMeta {
                id_start,
                id_len,
                header_start,
                header_len,
                sequence_start,
                sequence_len,
                quality_start,
                quality_len,
            });
        }

        ([ids, headers, sequences, qualities], records)
    }

    pub(crate) fn commit_encoded_group<W>(
        &mut self,
        output: &mut W,
        encoded: EncodedRecordGroup,
    ) -> io::Result<()>
    where
        W: Write + Seek,
    {
        let expected_group_index =
            u32::try_from(self.groups.len()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group count exceeds the 32-bit limit",
                )
            })?;
        if encoded.group_index != expected_group_index {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "encoded record groups must be committed in input order",
            ));
        }
        let expected_first_ordinal =
            self.groups.last().map_or(Ok(0), |group| {
                group
                    .first_ordinal
                    .checked_add(group.record_count)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "committed record-group ordinal overflow",
                        )
                    })
            })?;
        if encoded.first_ordinal != expected_first_ordinal {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "encoded record-group ordinals are not contiguous",
            ));
        }
        if encoded.ordinal_lengths.count() != encoded.record_count as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "encoded ordinal lengths do not match the record count",
            ));
        }
        if encoded.ordinal_lengths.fixed_len()
            != (encoded.fixed_sequence_len != VARIABLE_SEQUENCE_LEN)
                .then_some(encoded.fixed_sequence_len)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "encoded ordinal lengths do not match the group layout",
            ));
        }

        if self.ordinal_length_builder.is_none() {
            self.ordinal_length_builder =
                Some(OrdinalLengthIndexBuilder::new(None)?);
        }
        let builder = self.ordinal_length_builder.as_mut().unwrap();
        match &encoded.ordinal_lengths {
            EncodedOrdinalLengths::Fixed { len, count } => {
                builder.push_constant(*len, *count)?;
            }
            EncodedOrdinalLengths::Explicit(lengths) => {
                self.all_groups_fixed_length = false;
                builder.push_explicit(lengths)?;
            }
        }

        let payload_offset = output.stream_position()?;
        self.accounting.add_group(&encoded.accounting)?;
        output.write_all(&encoded.payload)?;
        let payload_len =
            u64::try_from(encoded.payload.len()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group payload exceeds platform limits",
                )
            })?;
        let sequence_metadata_offset = payload_offset
            .checked_add(encoded.sequence_metadata_offset)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group sequence metadata offset overflow",
                )
            })?;
        self.groups.push(GroupMeta {
            first_ordinal: encoded.first_ordinal,
            record_count: encoded.record_count,
            payload_offset,
            payload_len,
            sequences_len: encoded.sequences_len,
            sequence_metadata_len: encoded.sequence_metadata_len,
            sequence_metadata_offset,
            sequence_metadata_compressed_len: encoded
                .sequence_metadata_compressed_len,
            sequence_chunk_count: encoded.sequence_chunk_count,
            fixed_sequence_len: encoded.fixed_sequence_len,
        });
        Ok(())
    }

    pub(super) fn write_hash_index<W>(&mut self, output: &mut W) -> io::Result<u64>
    where
        W: Write,
    {
        let bucket_count =
            hash_bucket_count_for_entries(self.hash_records.len());
        let bucket_mask = bucket_count - 1;
        let mut buckets = vec![HashBucket { start: 0, count: 0 }; bucket_count];
        for hash in &self.hash_records {
            let bucket = hash_build_bucket(hash, bucket_mask);
            buckets[bucket].count =
                buckets[bucket].count.checked_add(1).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "record-group hash bucket exceeds the 32-bit limit",
                    )
                })?;
        }
        let mut entry_count = 0u32;
        for bucket in &mut buckets {
            bucket.start = entry_count;
            entry_count =
                entry_count.checked_add(bucket.count).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "record-group hash index exceeds the 32-bit limit",
                    )
                })?;
        }
        let mut next_entry = buckets
            .iter()
            .map(|bucket| bucket.start)
            .collect::<Vec<_>>();
        let hashes = std::mem::take(&mut self.hash_records);
        let mut entries: Vec<HashEntryV5Row> =
            vec![[0u8; HASH_ENTRY_ROW_BYTES as usize]; hashes.len()];
        let mut max_gap = 0u32;
        let mut previous = vec![0u32; bucket_count];
        for (ordinal, hash) in hashes.iter().enumerate() {
            let bucket = hash_build_bucket(hash, bucket_mask);
            let ordinal = ordinal as u32; // The prefix sum above fits in u32.
            max_gap = max_gap.max(ordinal - previous[bucket]);
            previous[bucket] = ordinal;
            entries[next_entry[bucket] as usize] =
                encode_hash_entry_v5(hash_build_fingerprint(hash), ordinal);
            next_entry[bucket] += 1;
        }
        drop(hashes);

        // Keep the small single-bucket layout and fall back to absolute
        // ordinals when gaps would require all four bytes.
        let row_bytes = if bucket_count == 1 {
            HASH_ENTRY_ROW_BYTES
        } else {
            2 + u64::from((32 - max_gap.leading_zeros()).div_ceil(8).max(1))
        };
        output.write_all(hash_deltas::magic(row_bytes))?;
        write_u32(output, buckets.len() as u32)?;
        write_u64(output, entries.len() as u64)?;
        write_hash_buckets(output, &buckets)?;
        hash_deltas::write_entries(
            output,
            &buckets,
            &entries,
            row_bytes as usize,
        )?;
        Ok(entries.len() as u64 * row_bytes)
    }
}

fn write_hash_buckets(
    output: &mut impl Write,
    buckets: &[HashBucket],
) -> io::Result<()>
{
    let width = HASH_BUCKET_ROW_BYTES as usize;
    let mut encoded = [0; 8 * 1024];
    for batch in buckets.chunks(encoded.len() / width) {
        let bytes = &mut encoded[..batch.len() * width];
        for (row, bucket) in bytes.chunks_exact_mut(width).zip(batch) {
            row[..4].copy_from_slice(&bucket.start.to_le_bytes());
            row[4..].copy_from_slice(&bucket.count.to_le_bytes());
        }
        output.write_all(bytes)?;
    }
    Ok(())
}

fn record_lanes(record: &RecordGroupRecord) -> [&[u8]; 4]
{
    [
        &record.id,
        record.header.as_deref().unwrap_or_default(),
        &record.sequence,
        record.qualities.as_deref().unwrap_or_default(),
    ]
}

fn compact_owned_lane(lane: Vec<u8>) -> Vec<u8>
{
    if lane.capacity() == lane.len() {
        lane
    } else {
        lane.as_slice().to_vec()
    }
}

fn append_lane(lane: &mut Vec<u8>, bytes: &[u8]) -> (u32, u32)
{
    let start = lane.len() as u32;
    lane.extend_from_slice(bytes);
    (start, bytes.len() as u32)
}

fn validate_lane_lengths(records: &[RecordGroupRecord])
-> io::Result<[u64; 4]>
{
    let mut lane_totals = [0u64; 4];
    for record in records {
        for (total, lane) in lane_totals.iter_mut().zip(record_lanes(record)) {
            let len = lane.len();
            let len = u64::try_from(len).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group lane length exceeds platform limits",
                )
            })?;
            *total = total.checked_add(len).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group lane length overflow",
                )
            })?;
            if *total > u64::from(u32::MAX) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group lane exceeds the 32-bit coordinate limit",
                ));
            }
        }
    }

    Ok(lane_totals)
}

#[cfg(test)]
mod tests
{
    use super::*;

    #[test]
    fn singleton_group_reuses_compact_lanes_and_discards_spare_capacity()
    {
        let mut writer = RecordGroupWriter::new(CompressionTransform::None);
        let sequence = b"ACGT".to_vec();
        let sequence_ptr = sequence.as_ptr();
        let mut qualities = Vec::with_capacity(64);
        qualities.extend_from_slice(b"abcd");
        let mut prepared = writer.push_deferred(RecordGroupRecord {
            id: b"id".to_vec(),
            header: Some(b"description".to_vec()),
            sequence,
            qualities: Some(qualities),
        }).unwrap();
        if prepared.is_none() {
            prepared = writer.take_pending_group().unwrap();
        }
        let group = prepared.unwrap();
        assert_eq!(group.sequences.as_ptr(), sequence_ptr);
        assert_eq!(group.qualities, b"abcd");
        assert_eq!(group.qualities.capacity(), 4);
        assert_eq!(group.records.len(), 1);
        assert_eq!(group.records[0].quality_len, 4);
        assert_eq!(group.ordinal_lengths.fixed_len(), Some(4));
    }
}
