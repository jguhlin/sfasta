use super::*;
use std::{
    collections::BTreeMap,
    io::{Cursor, Read, Seek, SeekFrom},
};

struct CountingCursor
{
    inner: Cursor<Vec<u8>>,
    read_calls: usize,
    bytes_read: usize,
    seek_calls: usize,
    fail_next_read: bool,
}

impl CountingCursor
{
    fn new(bytes: Vec<u8>) -> Self
    {
        Self {
            inner: Cursor::new(bytes),
            read_calls: 0,
            bytes_read: 0,
            seek_calls: 0,
            fail_next_read: false,
        }
    }

    fn reset_counts(&mut self)
    {
        self.read_calls = 0;
        self.bytes_read = 0;
        self.seek_calls = 0;
    }

    fn fail_next_read(&mut self)
    {
        self.fail_next_read = true;
    }
}

impl Read for CountingCursor
{
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize>
    {
        if std::mem::take(&mut self.fail_next_read) {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "injected read failure",
            ));
        }
        let read = self.inner.read(output)?;
        self.read_calls = self.read_calls.saturating_add(1);
        self.bytes_read = self.bytes_read.saturating_add(read);
        Ok(read)
    }
}

impl Seek for CountingCursor
{
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64>
    {
        self.seek_calls = self.seek_calls.saturating_add(1);
        self.inner.seek(position)
    }
}

fn projection_fixture(record: RecordGroupRecord) -> (CountingCursor, RecordGroupStore)
{
    let mut bytes = Cursor::new(Vec::new());
    let mut writer = RecordGroupWriter::new(CompressionTransform::None);
    writer.push(&mut bytes, record).unwrap();
    let offset = writer.finish(&mut bytes).unwrap();
    let mut input = CountingCursor::new(bytes.into_inner());
    let store = RecordGroupStore::from_reader(&mut input, offset).unwrap();
    (input, store)
}

#[test]
fn record_projection_matches_requested_fields_and_frame_reads()
{
    let record = RecordGroupRecord {
        id: b"read".to_vec(),
        header: Some(b"details".to_vec()),
        sequence: b"ACGT".to_vec(),
        qualities: Some(b"####".to_vec()),
    };
    for bits in 0..16 {
        let id = bits & 1 != 0;
        let header = bits & 2 != 0;
        let sequence = bits & 4 != 0;
        let scores = bits & 8 != 0;
        let (mut input, mut store) = projection_fixture(record.clone());
        if header || scores {
            store.load_group_core(&mut input, 0).unwrap();
        } else if id {
            store.load_group_id_sequence_core(&mut input, 0).unwrap();
        } else if sequence {
            store.load_group_sequence_core(&mut input, 0).unwrap();
        }
        input.reset_counts();
        let result = store.sequence_by_ordinal_projected(
            &mut input, 0, id, header, sequence, scores,
        ).unwrap().unwrap();
        assert_eq!(result, Sequence {
            id: id.then(|| record.id.clone()),
            header: header.then(|| record.header.clone().unwrap()),
            sequence: sequence.then(|| record.sequence.clone()),
            scores: scores.then(|| record.qualities.clone().unwrap()),
            offset: 0,
        });
        assert_eq!(input.read_calls, usize::from(sequence) + usize::from(scores));
        assert_eq!(!store.cache.is_empty(), header || scores);
    }
}

#[test]
fn projection_distinguishes_absent_records_empty_fields_and_decode_errors()
{
    let (mut input, mut store) = projection_fixture(RecordGroupRecord {
        id: b"empty".to_vec(),
        header: Some(Vec::new()),
        sequence: Vec::new(),
        qualities: None,
    });
    assert_eq!(store.sequence_by_ordinal_projected(
        &mut input, 1, true, true, true, true,
    ).unwrap(), None);
    let record = store.sequence_by_ordinal(&mut input, 0).unwrap().unwrap();
    assert_eq!(record.header, None);
    assert_eq!(record.scores, None);
    assert_eq!(record.sequence, Some(Vec::new()));

    let (mut input, mut store) = projection_fixture(RecordGroupRecord {
        id: b"read".to_vec(),
        sequence: b"ACGT".to_vec(),
        qualities: Some(b"####".to_vec()),
        ..RecordGroupRecord::default()
    });
    store.load_group_core(&mut input, 0).unwrap();
    store.sequence_by_ordinal_projected(&mut input, 0, false, true, true, false).unwrap();
    let before = store.decoded_sequence_chunks.decoded_bytes;
    assert!(before > 0);
    input.fail_next_read();
    assert!(store.sequence_by_ordinal(&mut input, 0).is_err());
    assert_eq!(store.decoded_sequence_chunks.decoded_bytes, before);
    input.reset_counts();
    assert_eq!(
        store.sequence_by_ordinal(&mut input, 0).unwrap().unwrap().scores,
        Some(b"####".to_vec()),
    );
    assert_eq!(input.read_calls, 1);
}

fn sequence_record(len: u32) -> RecordMeta
{
    RecordMeta {
        id_start: 0,
        id_len: 0,
        header_start: 0,
        header_len: 0,
        sequence_start: 0,
        sequence_len: len,
        quality_start: 0,
        quality_len: 0,
    }
}

/// Expand a current fixture's compact hash rows into the legacy
/// v4 fp32/ordinal layout and remove its accounting summary plus
/// the trailing SFLI/accounting pointers.
fn convert_v5_fixture_to_v4(
    encoded: Vec<u8>,
    section_offset: u64,
    ids_by_ordinal: &[Vec<u8>],
) -> (Vec<u8>, u64)
{
    let mut parsed = Cursor::new(encoded.clone());
    let store = RecordGroupStore::from_reader(&mut parsed, section_offset)
        .expect("parse v5 fixture before legacy conversion");
    assert!(store.hash_index_present);
    assert_eq!(store.hash_entry_row_bytes, HASH_ENTRY_ROW_BYTES);
    assert!(!store.has_ordinal_length_index());
    assert_eq!(store.hash_entry_count, ids_by_ordinal.len());

    let hash_start = store.hash_index_offset as usize;
    let entries_start = store.hash_entries_offset as usize;
    let entries_end = entries_start
        + ids_by_ordinal.len() * HASH_ENTRY_ROW_BYTES as usize;
    let compact_entries = &encoded[entries_start..entries_end];
    assert_eq!(
        compact_entries.len(),
        ids_by_ordinal.len() * HASH_ENTRY_ROW_BYTES as usize,
    );

    let mut legacy_hash = Vec::with_capacity(
        entries_start - hash_start + ids_by_ordinal.len() * 8,
    );
    legacy_hash.extend_from_slice(&encoded[hash_start..entries_start]);
    for row in compact_entries.chunks_exact(HASH_ENTRY_ROW_BYTES as usize) {
        let ordinal = u32::from_le_bytes(row[2..6].try_into().unwrap());
        let id = &ids_by_ordinal[ordinal as usize];
        let hash = xxh3_64(id);
        legacy_hash.extend_from_slice(&((hash >> 32) as u32).to_le_bytes());
        legacy_hash.extend_from_slice(&ordinal.to_le_bytes());
    }

    let mut footer = encoded[section_offset as usize..].to_vec();
    footer[4..8].copy_from_slice(&LEGACY_VERSION.to_le_bytes());
    footer.truncate(footer.len() - 2 * size_of::<u64>());
    let legacy_section_offset = hash_start + legacy_hash.len();
    let mut legacy = Vec::with_capacity(
        encoded.len() + ids_by_ordinal.len() * 2
            - RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES
            - 2 * size_of::<u64>(),
    );
    legacy.extend_from_slice(&encoded[..hash_start]);
    legacy.extend_from_slice(&legacy_hash);
    legacy.extend_from_slice(&footer);
    (legacy, legacy_section_offset as u64)
}

fn packed_fixed_window_fixture(
    chunk_len: usize,
    chunk_count: usize,
) -> (CountingCursor, RecordGroupStore, Vec<u8>)
{
    let mut profile = RecordGroupCompressionProfile::fast_random();
    packed_fixed_window_fixture_with_profile(
        chunk_len,
        chunk_count,
        &mut profile,
    )
}

fn packed_fixed_window_fixture_with_profile(
    chunk_len: usize,
    chunk_count: usize,
    profile: &mut RecordGroupCompressionProfile,
) -> (CountingCursor, RecordGroupStore, Vec<u8>)
{
    profile.group_target_bytes = usize::MAX;
    profile.sequence_chunk_bytes = chunk_len;
    let mut writer = RecordGroupWriter::with_profile(
        profile.clone(),
        CompressionTransform::Pack2BitMasked,
    )
    .with_hash_index(false);
    let alphabet = b"ACGT";
    let sequence = (0..chunk_len * chunk_count)
        .map(|index| alphabet[index % alphabet.len()])
        .collect::<Vec<_>>();
    let mut output = Cursor::new(Vec::new());
    writer
        .push(
            &mut output,
            RecordGroupRecord {
                id: b"sequence".to_vec(),
                sequence: sequence.clone(),
                ..RecordGroupRecord::default()
            },
        )
        .expect("write packed fixed-window fixture");
    let section_offset =
        writer.finish(&mut output).expect("finish fixture");
    let mut input = CountingCursor::new(output.into_inner());
    let store = RecordGroupStore::from_reader(&mut input, section_offset)
        .expect("open packed fixed-window fixture");
    (input, store, sequence)
}

#[test]
fn text_index_and_window_touch_only_required_sequence_chunks() {
    let chunk_len = 32 * 1024;
    let (mut input, mut store, sequence) =
        packed_fixed_window_fixture(chunk_len, 128);
    let mut label = Vec::new();
    assert_eq!(
        store
            .text_record_metadata(&mut input, 0, &mut label)
            .unwrap(),
        (sequence.len() as u32, 0),
    );
    assert_eq!(label, b"sequence");
    assert!(store.decoded_sequence_chunks.chunks.is_empty());

    let chunks = &store
        .load_group_sequence_core(&mut input, 0)
        .unwrap()
        .sequence_chunks;
    assert_eq!(chunks.len(), 128);
    let index = 100;
    let chunk = chunks[index].clone();
    let start = chunk.uncompressed_start + 7;
    let end = start + 51;
    input.reset_counts();
    assert_eq!(
        store
            .sequence_window_by_ordinal(&mut input, 0, start, end)
            .unwrap(),
        Some(sequence[start as usize..end as usize].to_vec()),
    );
    assert_eq!(input.bytes_read as u64, u64::from(chunk.compressed_len));
}

#[test]
fn fresh_worker_shares_static_metadata_without_sharing_caches()
{
    let (mut input, mut coordinator, sequence) =
        packed_fixed_window_fixture(64, 4);
    coordinator.set_decoded_lane_cache_max_bytes(12_345);
    input.reset_counts();

    let mut worker = coordinator.fresh_worker();

    assert!(coordinator.shares_static_metadata_with(&worker));
    assert_eq!(input.read_calls, 0);
    assert_eq!(input.bytes_read, 0);
    assert_eq!(input.seek_calls, 0);
    assert_eq!(worker.decoded_sequence_chunks.max_bytes, 12_345);
    assert_eq!(worker.decoded_quality_chunks.max_bytes, 12_345);
    assert!(worker.buckets.is_none());
    assert!(worker.bucket_rows.is_empty());
    assert!(worker.bucket_entries.is_empty());
    assert!(worker.full_hash_entries.is_none());
    assert!(worker.cache.is_empty());
    assert!(worker.sequence_cache.is_empty());
    assert!(worker.id_sequence_cache.is_empty());
    assert!(worker.decoded_sequence_chunks.chunks.is_empty());
    assert!(worker.decoded_quality_chunks.chunks.is_empty());
    assert!(worker.compressed_scratch.is_empty());

    let worker_window = worker
        .sequence_window_by_ordinal(&mut input, 0, 17, 81)
        .expect("worker window")
        .expect("worker sequence");
    assert_eq!(worker_window, sequence[17..81]);
    assert!(!worker.sequence_cache.is_empty());

    // Populating the worker leaves every coordinator-local cache empty.
    assert!(coordinator.cache.is_empty());
    assert!(coordinator.sequence_cache.is_empty());
    assert!(coordinator.id_sequence_cache.is_empty());
    assert!(coordinator.decoded_sequence_chunks.chunks.is_empty());
    assert!(coordinator.compressed_scratch.is_empty());

    let coordinator_window = coordinator
        .sequence_window_by_ordinal(&mut input, 0, 17, 81)
        .expect("coordinator window")
        .expect("coordinator sequence");
    assert_eq!(coordinator_window, worker_window);
}

fn indexed_variable_length_fixture(
    build_hash_index: bool,
) -> (Vec<u8>, u64, Vec<u32>)
{
    let uncompressed = CompressionConfig::new().with_compression_type(
        crate::libcompression::CompressionType::NONE,
    );
    let mut profile = RecordGroupCompressionProfile::balanced()
        .with_all_codecs(uncompressed);
    profile.group_target_bytes = usize::MAX;
    let mut writer = RecordGroupWriter::with_profile(
        profile,
        CompressionTransform::None,
    )
    .with_hash_index(build_hash_index)
    .with_ordinal_length_index_min_records(0);
    let lengths = (0..1500u32)
        .map(|ordinal| 3 + (ordinal.wrapping_mul(37) % 97))
        .collect::<Vec<_>>();
    let mut output = Cursor::new(Vec::new());
    for (ordinal, &len) in lengths.iter().enumerate() {
        writer
            .push(
                &mut output,
                RecordGroupRecord {
                    id: format!("length-{ordinal}").into_bytes(),
                    sequence: vec![b'A'; len as usize],
                    ..RecordGroupRecord::default()
                },
            )
            .expect("write variable-length fixture");
    }
    let section_offset = writer
        .finish(&mut output)
        .expect("finish variable-length fixture");
    (output.into_inner(), section_offset, lengths)
}

#[test]
fn v5_ordinal_length_index_serves_points_batches_ranks_and_accounting()
{
    let (encoded, section_offset, lengths) =
        indexed_variable_length_fixture(false);
    let mut input = Cursor::new(encoded.clone());
    let mut store =
        RecordGroupStore::from_reader(&mut input, section_offset)
            .expect("open indexed variable-length fixture");

    assert!(store.has_ordinal_length_index());
    assert_eq!(store.hash_entry_count(), 0);
    assert_eq!(store.hash_bucket_count(), 0);
    assert!(!store.hash_index_present);
    store.set_ordinal_length_cache_max_bytes(12_345);
    let worker = store.fresh_worker();
    assert_eq!(store.ordinal_length_cache_max_bytes(), Some(12_345));
    assert_eq!(worker.ordinal_length_cache_max_bytes(), Some(12_345));
    assert_eq!(
        store
            .sequence_len_by_ordinal(&mut input, 1024)
            .expect("point length"),
        Some(lengths[1024] as usize)
    );
    let ordinals = [1499, 0, 1023, 1024, 1500];
    assert_eq!(
        store
            .sequence_lens_by_ordinals(&mut input, &ordinals)
            .expect("batch lengths"),
        vec![
            Some(lengths[1499] as usize),
            Some(lengths[0] as usize),
            Some(lengths[1023] as usize),
            Some(lengths[1024] as usize),
            None,
        ]
    );

    let required_len = 73;
    let expected = lengths
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, len)| *len >= required_len)
        .map(|(ordinal, len)| (ordinal as u32, len))
        .collect::<Vec<_>>();
    let ranks = store
        .eligible_ordinal_length_ranks(&mut input, required_len)
        .expect("plan eligible ranks")
        .expect("fixture has SFLI");
    assert_eq!(ranks.len(), expected.len());
    for (rank, &expected) in expected.iter().enumerate() {
        assert_eq!(
            store
                .ordinal_length_at_eligible_rank(&mut input, &ranks, rank,)
                .expect("resolve eligible rank"),
            Some(expected)
        );
    }
    assert_eq!(
        store
            .ordinal_length_at_eligible_rank(
                &mut input,
                &ranks,
                expected.len(),
            )
            .expect("out-of-range eligible rank"),
        None
    );
    store
        .validate_ordinal_length_index(&mut input)
        .expect("validate SFLI payloads");

    let accounting = store
        .size_accounting(&mut input)
        .expect("account indexed fixture");
    assert!(accounting.length_index_payload_bytes > 0);
    assert_eq!(accounting.length_index_directory_bytes, 2 * 36);
    assert_eq!(accounting.length_index_footer_bytes, 64);
    assert_eq!(
        accounting.length_index_logical_bytes,
        lengths.len() as u64 * 4
    );
    assert_eq!(accounting.length_index_fixed_pages, 0);
    assert_eq!(accounting.length_index_packed_pages, 2);
    assert_eq!(accounting.accounted_bytes, store.total_bytes());
    assert_eq!(accounting.residual_bytes, 0);
    assert_eq!(store.total_bytes(), encoded.len() as u64);

    let worker = store.fresh_worker();
    assert!(store.shares_static_metadata_with(&worker));
    assert!(
        store
            .ordinal_lengths
            .as_ref()
            .unwrap()
            .shares_page_metadata_with(
                worker.ordinal_lengths.as_ref().unwrap()
            )
    );
    assert!(Arc::ptr_eq(
        store.shared.ordinal_lengths.as_ref().unwrap(),
        worker.ordinal_lengths.as_ref().unwrap().directory(),
    ));
}

#[test]
fn order2_quality_chunks_are_skipped_by_base_only_reads()
{
    let records = [
        RecordGroupRecord {
            id: b"empty".to_vec(),
            qualities: Some(Vec::new()),
            ..RecordGroupRecord::default()
        },
        RecordGroupRecord {
            id: b"read".to_vec(),
            header: None,
            sequence: b"ACGT".repeat(3000),
            qualities: Some(b"IIIA".repeat(3000)),
        },
    ];
    let mut writer = RecordGroupWriter::new(CompressionTransform::None)
        .with_experimental_order2_qualities(&records)
        .unwrap();
    let mut bytes = Cursor::new(Vec::new());
    for record in records {
        writer.push(&mut bytes, record).unwrap();
    }
    let section_offset = writer.finish(&mut bytes).unwrap();
    let mut reader =
        RecordGroupStore::from_reader(&mut bytes, section_offset).unwrap();
    assert_eq!(
        reader.sequences_by_ordinals(&mut bytes, &[0]).unwrap()[0]
            .as_ref()
            .unwrap()
            .scores,
        None
    );
    let group = reader.load_group_core(&mut bytes, 0).unwrap();
    assert_eq!(group.quality_chunks.len(), 2);
    let first_quality_byte =
        group.quality_chunks[0].payload_offset as usize;
    bytes.get_mut()[first_quality_byte] = 255;
    let mut reader =
        RecordGroupStore::from_reader(&mut bytes, section_offset).unwrap();
    assert_eq!(
        reader
            .sequence_windows_by_ordinals(&mut bytes, &[(1, 1, 4)])
            .unwrap(),
        vec![Some(b"CGT".to_vec())],
    );
    assert!(reader.sequences_by_ordinals(&mut bytes, &[1]).is_err());
}

#[test]
fn ordinal_length_auto_policy_omits_small_and_all_fixed_archives()
{
    assert!(!should_write_ordinal_length_index(65_536, 65_536, false));
    assert!(should_write_ordinal_length_index(65_537, 65_536, false));
    assert!(!should_write_ordinal_length_index(65_537, 65_536, true));

    let mut small_writer =
        RecordGroupWriter::new(CompressionTransform::None);
    let mut small = Cursor::new(Vec::new());
    for len in [3usize, 7] {
        small_writer
            .push(
                &mut small,
                RecordGroupRecord {
                    sequence: vec![b'A'; len],
                    ..RecordGroupRecord::default()
                },
            )
            .expect("write small variable record");
    }
    let small_offset = small_writer.finish(&mut small).unwrap();
    let small_store =
        RecordGroupStore::from_reader(&mut small, small_offset).unwrap();
    assert!(!small_store.has_ordinal_length_index());

    let mut fixed_writer =
        RecordGroupWriter::new(CompressionTransform::None)
            .with_ordinal_length_index_min_records(0);
    let mut fixed = Cursor::new(Vec::new());
    for ordinal in 0..8 {
        fixed_writer
            .push(
                &mut fixed,
                RecordGroupRecord {
                    id: format!("fixed-{ordinal}").into_bytes(),
                    sequence: vec![b'C'; 31],
                    ..RecordGroupRecord::default()
                },
            )
            .expect("write fixed-length record");
    }
    let fixed_offset = fixed_writer.finish(&mut fixed).unwrap();
    let fixed_store =
        RecordGroupStore::from_reader(&mut fixed, fixed_offset).unwrap();
    assert!(!fixed_store.has_ordinal_length_index());
}

#[test]
fn legacy_v4_footer_remains_readable_without_sfli()
{
    let mut writer = RecordGroupWriter::new(CompressionTransform::None);
    let mut output = Cursor::new(Vec::new());
    let mut ids = Vec::new();
    for len in [4usize, 9, 6] {
        let id = format!("legacy-{len}").into_bytes();
        ids.push(id.clone());
        writer
            .push(
                &mut output,
                RecordGroupRecord {
                    id,
                    sequence: vec![b'G'; len],
                    ..RecordGroupRecord::default()
                },
            )
            .unwrap();
    }
    let section_offset = writer.finish(&mut output).unwrap();
    let (encoded, section_offset) =
        convert_v5_fixture_to_v4(output.into_inner(), section_offset, &ids);

    let mut input = Cursor::new(encoded.clone());
    let mut store =
        RecordGroupStore::from_reader(&mut input, section_offset)
            .expect("open legacy v4 footer");
    assert_eq!(
        store.hash_fingerprint_policy,
        HashFingerprintPolicy::LegacyFp32,
    );
    assert_eq!(store.hash_entry_row_bytes, LEGACY_HASH_ENTRY_ROW_BYTES);
    assert!(!store.has_ordinal_length_index());
    assert_eq!(
        store.lookup_ordinal(&mut input, "legacy-9").unwrap(),
        Some(1),
    );
    assert_eq!(
        store.sequence_len_by_ordinal(&mut input, 1).unwrap(),
        Some(9)
    );
    let accounting = store.size_accounting(&mut input).unwrap();
    assert_eq!(accounting.section_header_bytes, 72);
    assert_eq!(accounting.length_index_payload_bytes, 0);
    assert_eq!(accounting.length_index_directory_bytes, 0);
    assert_eq!(accounting.length_index_footer_bytes, 0);
    assert_eq!(accounting.hash_header_bytes, HASH_HEADER_BYTES);
    assert_eq!(accounting.hash_bucket_bytes, HASH_BUCKET_ROW_BYTES);
    assert_eq!(
        accounting.hash_entry_bytes,
        ids.len() as u64 * LEGACY_HASH_ENTRY_ROW_BYTES,
    );
    assert_eq!(accounting.accounted_bytes, encoded.len() as u64);
    assert_eq!(accounting.residual_bytes, 0);
}

#[test]
fn legacy_v4_empty_hash_index_at_zero_remains_readable()
{
    let mut output = Cursor::new(Vec::new());
    let section_offset = RecordGroupWriter::new(CompressionTransform::None)
        .finish(&mut output)
        .expect("finish empty v5 fixture");
    let (encoded, section_offset) =
        convert_v5_fixture_to_v4(output.into_inner(), section_offset, &[]);

    let mut input = Cursor::new(encoded.clone());
    let mut store =
        RecordGroupStore::from_reader(&mut input, section_offset)
            .expect("open empty legacy v4 hash index at offset zero");
    assert!(store.hash_index_present);
    assert_eq!(store.hash_index_offset, 0);
    assert_eq!(store.hash_bucket_count(), 1);
    assert_eq!(store.hash_entry_count(), 0);
    assert_eq!(store.lookup_ordinal(&mut input, "absent").unwrap(), None);

    let accounting = store.size_accounting(&mut input).unwrap();
    assert_eq!(accounting.hash_header_bytes, HASH_HEADER_BYTES);
    assert_eq!(accounting.hash_bucket_bytes, HASH_BUCKET_ROW_BYTES);
    assert_eq!(accounting.hash_entry_bytes, 0);
    assert_eq!(accounting.accounted_bytes, encoded.len() as u64);
    assert_eq!(accounting.residual_bytes, 0);
}

#[test]
fn v5_sfli_payload_and_pointer_corruption_are_rejected()
{
    let (encoded, section_offset, _) =
        indexed_variable_length_fixture(true);
    let mut initial = Cursor::new(encoded.clone());
    let store = RecordGroupStore::from_reader(&mut initial, section_offset)
        .expect("open intact SFLI fixture");
    let payload_offset =
        store.shared.ordinal_lengths.as_ref().unwrap().payload_offset() as usize;

    let mut payload_corrupt = encoded.clone();
    payload_corrupt[payload_offset] ^= 1;
    let mut input = Cursor::new(payload_corrupt);
    let mut corrupt_store =
        RecordGroupStore::from_reader(&mut input, section_offset)
            .expect("payload checksum is validated lazily");
    assert!(
        corrupt_store
            .validate_ordinal_length_index(&mut input)
            .is_err()
    );

    let mut pointer_corrupt = encoded;
    let pointer_offset = pointer_corrupt.len() - size_of::<u64>();
    pointer_corrupt[pointer_offset..].copy_from_slice(&1u64.to_le_bytes());
    assert!(
        RecordGroupStore::from_reader(
            &mut Cursor::new(pointer_corrupt),
            section_offset,
        )
        .is_err()
    );
}

#[test]
fn size_accounting_reconciles_multigroup_chunked_lanes_and_dictionary()
{
    let dictionary = (0..512)
        .map(|index| b"ACGTN"[index % 5])
        .collect::<Vec<_>>();
    let mut profile = RecordGroupCompressionProfile::balanced();
    profile.group_target_bytes = 96;
    profile.sequence_chunk_bytes = 8;
    profile.quality_chunk_bytes = 7;
    profile.random_access_layout =
        RecordGroupRandomAccessLayout::ByteChunks;
    let mut writer = RecordGroupWriter::with_profile(
        profile,
        CompressionTransform::None,
    )
    .with_sequence_dictionary(Some(dictionary.clone()));
    let lengths = [19usize, 23, 17, 29, 21, 27];
    let alphabet = b"ACGTN";
    let mut output = Cursor::new(Vec::new());
    for (index, len) in lengths.into_iter().enumerate() {
        let sequence = (0..len)
            .map(|position| alphabet[(index + position) % alphabet.len()])
            .collect::<Vec<_>>();
        writer
            .push(
                &mut output,
                RecordGroupRecord {
                    id: format!("read-{index}").into_bytes(),
                    header: Some(
                        format!("sample={}", index % 2).into_bytes(),
                    ),
                    qualities: Some(vec![b'I' - index as u8; len]),
                    sequence,
                },
            )
            .expect("write synthetic record group");
    }
    let section_offset = writer.finish(&mut output).expect("finish writer");
    let encoded = output.into_inner();
    let mut input = Cursor::new(encoded.clone());
    let store = RecordGroupStore::from_reader(&mut input, section_offset)
        .expect("open synthetic record groups");
    let accounting = store
        .size_accounting(&mut input)
        .expect("account synthetic record groups");

    assert!(store.group_count() > 1);
    assert_eq!(store.total_bytes(), encoded.len() as u64);
    assert_eq!(accounting.dictionary_bytes, dictionary.len() as u64);
    assert_eq!(
        accounting.group_header_bytes,
        store.group_count() as u64 * GROUP_HEADER_BYTES
    );
    assert_eq!(
        accounting.group_table_bytes,
        store.group_count() as u64 * GROUP_TABLE_ROW_BYTES
    );
    assert_eq!(
        accounting.hash_bucket_bytes,
        store.hash_bucket_count() as u64 * HASH_BUCKET_ROW_BYTES
    );
    assert_eq!(
        accounting.hash_entry_bytes,
        store.hash_entry_count() as u64 * HASH_ENTRY_ROW_BYTES
    );
    assert!(accounting.ids_bytes > 0);
    assert!(accounting.headers_bytes > 0);
    assert!(accounting.record_metadata_bytes > 0);
    assert!(accounting.sequence_metadata_bytes > 0);
    assert!(accounting.sequence_chunk_metadata_bytes > 0);
    assert!(accounting.sequence_payload_bytes > 0);
    assert!(accounting.quality_chunk_metadata_bytes > 0);
    assert!(accounting.quality_payload_bytes > 0);
    assert_eq!(accounting.accounted_bytes, store.total_bytes());
    assert_eq!(accounting.residual_bytes, 0);
    assert_eq!(
        accounting
            .component_bytes()
            .expect("sum record-group components"),
        store.total_bytes()
    );
}

#[test]
fn fastq_export_rejects_a_group_count_inconsistent_with_the_directory() {
    let mut input = Cursor::new(Vec::new());
    let mut writer = RecordGroupWriter::new(CompressionTransform::None);
    writer
        .push(
            &mut input,
            RecordGroupRecord {
                id: b"read".to_vec(),
                sequence: b"ACGT".to_vec(),
                qualities: Some(b"IIII".to_vec()),
                ..RecordGroupRecord::default()
            },
        )
        .unwrap();
    let offset = writer.finish(&mut input).unwrap();
    let mut store =
        RecordGroupStore::from_reader(&mut input, offset).unwrap();
    let group_count_field =
        store.groups[0].payload_offset as usize + GROUP_MAGIC.len();
    input.get_mut()[group_count_field..group_count_field + 4]
        .copy_from_slice(&0u32.to_le_bytes());

    let mut output = Vec::new();
    let error = store
        .write_fastq_range(&mut input, &mut output, 0, 1)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        error.to_string(),
        "record-group header does not match its table row"
    );
    assert!(output.is_empty());
}

#[test]
fn size_accounting_reconciles_empty_section()
{
    let mut output = Cursor::new(Vec::new());
    let section_offset = RecordGroupWriter::new(CompressionTransform::None)
        .finish(&mut output)
        .expect("finish empty record-group section");
    let encoded = output.into_inner();
    let mut input = Cursor::new(encoded.clone());
    let store = RecordGroupStore::from_reader(&mut input, section_offset)
        .expect("open empty record-group section");
    let accounting = store
        .size_accounting(&mut input)
        .expect("account empty record-group section");

    assert_eq!(store.len(), 0);
    assert_eq!(store.group_count(), 0);
    assert_eq!(
        section_offset,
        HASH_HEADER_BYTES
            + HASH_BUCKET_ROW_BYTES
            + RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64
    );
    assert_eq!(accounting.section_header_bytes, 88);
    assert_eq!(accounting.dictionary_bytes, 0);
    assert_eq!(accounting.group_payload_bytes().unwrap(), 0);
    assert_eq!(accounting.group_table_bytes, 0);
    assert_eq!(accounting.hash_header_bytes, HASH_HEADER_BYTES);
    assert_eq!(accounting.hash_bucket_bytes, HASH_BUCKET_ROW_BYTES);
    assert_eq!(accounting.hash_entry_bytes, 0);
    assert_eq!(
        accounting.accounting_footer_bytes,
        RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64
    );
    assert_eq!(accounting.accounted_bytes, encoded.len() as u64);
    assert_eq!(accounting.residual_bytes, 0);

    let mut noindex_output = Cursor::new(Vec::new());
    let noindex_offset = RecordGroupWriter::new(CompressionTransform::None)
        .with_hash_index(false)
        .finish(&mut noindex_output)
        .expect("finish empty unindexed record-group section");
    assert_eq!(
        noindex_offset,
        RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64
    );
    assert_eq!(
        encoded.len() - noindex_output.get_ref().len(),
        HASH_HEADER_BYTES as usize + HASH_BUCKET_ROW_BYTES as usize,
    );
    let noindex_store =
        RecordGroupStore::from_reader(&mut noindex_output, noindex_offset)
            .expect("open empty unindexed record-group section");
    assert!(!noindex_store.hash_index_present);
    assert_eq!(noindex_store.hash_bucket_count(), 0);
    assert_eq!(noindex_store.hash_entry_count(), 0);
    let noindex_accounting = noindex_store
        .size_accounting(&mut noindex_output)
        .expect("account empty unindexed section");
    assert_eq!(noindex_accounting.hash_header_bytes, 0);
    assert_eq!(noindex_accounting.hash_bucket_bytes, 0);
    assert_eq!(noindex_accounting.hash_entry_bytes, 0);
    assert_eq!(
        noindex_accounting.accounted_bytes,
        noindex_output.get_ref().len() as u64,
    );
    assert_eq!(noindex_accounting.residual_bytes, 0);
}

#[test]
fn current_accounting_summary_corruption_is_rejected_at_open()
{
    let mut output = Cursor::new(Vec::new());
    let mut writer = RecordGroupWriter::new(CompressionTransform::None);
    writer
        .push(
            &mut output,
            RecordGroupRecord {
                id: b"id".to_vec(),
                sequence: b"ACGTACGT".to_vec(),
                ..RecordGroupRecord::default()
            },
        )
        .unwrap();
    let section_offset = writer.finish(&mut output).unwrap();
    let summary_offset =
        section_offset as usize - RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES;
    output.get_mut()[summary_offset + 24] ^= 1;
    assert_eq!(
        RecordGroupStore::from_reader(&mut output, section_offset)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn rehashed_accounting_mismatches_are_rejected_at_the_expected_stage()
{
    let mut output = Cursor::new(Vec::new());
    let mut writer = RecordGroupWriter::new(CompressionTransform::None);
    writer
        .push(
            &mut output,
            RecordGroupRecord {
                id: b"id".to_vec(),
                sequence: b"ACGTACGT".to_vec(),
                ..RecordGroupRecord::default()
            },
        )
        .unwrap();
    let offset = writer.finish(&mut output).unwrap();
    let summary_offset = offset - RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64;
    let accounting =
        accounting_summary::read_accounting_summary(&mut output, summary_offset)
            .unwrap();

    let mut wrong_chunks = accounting;
    wrong_chunks.sequence_payload_bytes -= 1;
    wrong_chunks.sequence_chunk_metadata_bytes += 1;
    output.set_position(summary_offset);
    accounting_summary::write_accounting_summary(&mut output, wrong_chunks).unwrap();
    let error = RecordGroupStore::from_reader(&mut output, offset).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("sequence chunk tables"));

    let mut wrong_lanes = accounting;
    wrong_lanes.ids_bytes -= 1;
    wrong_lanes.headers_bytes += 1;
    output.set_position(summary_offset);
    accounting_summary::write_accounting_summary(&mut output, wrong_lanes).unwrap();
    let store = RecordGroupStore::from_reader(&mut output, offset).unwrap();
    let error = store.size_accounting(&mut output).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("does not match the persisted summary"));
}

#[test]
fn sequence_metadata_projection_retains_only_sequence_coordinates()
{
    assert_eq!(size_of::<SequenceRecordMeta>(), 8);
    assert_eq!(size_of::<RecordMeta>(), 32);

    let records = [
        RecordMeta {
            id_len: 3,
            header_len: 5,
            sequence_len: 7,
            quality_len: 7,
            ..sequence_record(0)
        },
        RecordMeta {
            id_len: 2,
            sequence_len: 11,
            quality_len: 11,
            ..sequence_record(0)
        },
    ];
    let encoded = encode_sequence_metadata(&records);
    let projected = decode_sequence_metadata(&encoded, records.len(), 18)
        .expect("decode sequence-only metadata");

    assert_eq!(
        projected,
        vec![
            SequenceRecordMeta {
                sequence_start: 0,
                sequence_len: 7,
            },
            SequenceRecordMeta {
                sequence_start: 7,
                sequence_len: 11,
            },
        ]
    );

    let mismatch = decode_sequence_metadata(&encoded, records.len(), 19)
        .expect_err("aggregate sequence lane mismatch must be rejected");
    assert_eq!(mismatch.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn sequence_metadata_projection_validates_sequence_offset_overflow()
{
    let records = [
        RecordMeta {
            sequence_len: u32::MAX,
            ..sequence_record(0)
        },
        RecordMeta {
            sequence_len: 1,
            ..sequence_record(0)
        },
    ];
    let encoded = encode_sequence_metadata(&records);
    let error = decode_sequence_metadata(&encoded, records.len(), 0)
        .expect_err("sequence metadata overflow must be rejected");

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "sequence metadata offset overflow");
}

fn compact_eligible_lengths_fixture() -> (RecordGroupStore, Cursor<Vec<u8>>)
{
    let uncompressed = CompressionConfig::new().with_compression_type(
        crate::libcompression::CompressionType::NONE,
    );
    let profile = RecordGroupCompressionProfile::balanced()
        .with_all_codecs(uncompressed);
    let mut writer = RecordGroupWriter::with_profile(
        profile,
        CompressionTransform::None,
    );
    let mut output = Cursor::new(Vec::new());

    let groups: [(u8, &[(&str, usize)]); 4] = [
        (b'A', &[("fixed-a-0", 8), ("fixed-a-1", 8)]),
        (b'A', &[("fixed-a-2", 8)]),
        (
            b'C',
            &[("variable-0", 3), ("variable-1", 7), ("variable-2", 5)],
        ),
        (b'G', &[("fixed-b-0", 10), ("fixed-b-1", 10)]),
    ];
    for (index, (base, records)) in groups.into_iter().enumerate() {
        if index > 0 {
            writer
                .flush_group(&mut output)
                .expect("flush fixture group");
        }
        for &(id, length) in records {
            writer
                .push(
                    &mut output,
                    RecordGroupRecord {
                        id: id.as_bytes().to_vec(),
                        sequence: vec![base; length],
                        ..RecordGroupRecord::default()
                    },
                )
                .expect("write fixture record");
        }
    }
    let section_offset = writer.finish(&mut output).expect("finish store");
    output.set_position(0);
    let store =
        RecordGroupStore::from_reader(&mut output, section_offset)
            .expect("open record-group store");
    (store, output)
}

#[test]
fn compact_eligible_lengths_keep_fixed_groups_as_runs()
{
    let (mut store, mut output) = compact_eligible_lengths_fixture();
    let compact = store
        .compact_ordinal_lengths_at_least(&mut output, 5)
        .expect("build compact eligible pool");
    assert_eq!(
        compact.segments,
        vec![
            CompactOrdinalLengthSegment::Fixed {
                eligible_start: 0,
                first_ordinal: 0,
                count: 3,
                len: 8,
            },
            CompactOrdinalLengthSegment::Explicit {
                eligible_start: 3,
                records: vec![(4, 7), (5, 5)],
            },
            CompactOrdinalLengthSegment::Fixed {
                eligible_start: 5,
                first_ordinal: 6,
                count: 2,
                len: 10,
            },
        ]
    );
    assert_eq!(compact.len(), 7);
    let expected =
        vec![(0, 8), (1, 8), (2, 8), (4, 7), (5, 5), (6, 10), (7, 10)];
    assert_eq!(
        (0..compact.len())
            .map(|index| compact.get(index).expect("eligible record"))
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(compact.get(compact.len()), None);
    assert_eq!(
        compact.clone().into_expanded().expect("expand pool"),
        expected
    );

    // Fixed groups are accepted directly from the group directory. Only
    // the variable group needs its sequence metadata and chunk table.
    assert_eq!(store.sequence_cache.len(), 1);
    assert_eq!(store.sequence_cache[0].group_index, 2);
}

#[test]
fn sequence_only_reads_do_not_depend_on_full_record_metadata()
{
    let uncompressed = CompressionConfig::new().with_compression_type(
        crate::libcompression::CompressionType::NONE,
    );
    let profile = RecordGroupCompressionProfile::balanced()
        .with_all_codecs(uncompressed);
    let mut writer = RecordGroupWriter::with_profile(
        profile,
        CompressionTransform::None,
    );
    let mut output = Cursor::new(Vec::new());
    writer
        .push(
            &mut output,
            RecordGroupRecord {
                id: b"record-0".to_vec(),
                header: Some(b"unrelated header".to_vec()),
                sequence: b"AACCGGTTAACC".to_vec(),
                qualities: None,
            },
        )
        .expect("write record");
    let section_offset = writer.finish(&mut output).expect("finish store");

    let mut bytes = output.into_inner();
    let metadata_payload = {
        let mut layout = Cursor::new(bytes.as_slice());
        expect_magic(&mut layout, GROUP_MAGIC).expect("group magic");
        let _record_count = read_u32(&mut layout).expect("record count");
        for _ in 0..6 {
            let _ = read_u64(&mut layout).expect("group lane length");
        }
        let _sequence_chunks =
            read_u32(&mut layout).expect("sequence chunk count");
        let _quality_chunks =
            read_u32(&mut layout).expect("quality chunk count");
        skip_compressed_lane(&mut layout).expect("skip IDs");
        skip_compressed_lane(&mut layout).expect("skip headers");
        let metadata_bytes = read_u64(&mut layout)
            .expect("metadata payload length")
            as usize;
        (layout.position() as usize, metadata_bytes)
    };
    bytes[metadata_payload.0..metadata_payload.0 + metadata_payload.1]
        .fill(0x80);
    bytes[..GROUP_MAGIC.len()].copy_from_slice(b"BAD!");

    let mut input = Cursor::new(bytes);
    let mut store =
        RecordGroupStore::from_reader(&mut input, section_offset)
            .expect("open record-group store");
    let window = store
        .sequence_window_by_ordinal(&mut input, 0, 2, 8)
        .expect("sequence-only projection ignores full metadata")
        .expect("sequence exists");
    assert_eq!(window, b"CCGGTT");

    let full = store
        .sequence_by_ordinal(&mut input, 0)
        .expect_err("full record header/metadata corruption must fail");
    assert_eq!(full.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn record_slabs_byte_split_a_single_long_record()
{
    let mut profile = RecordGroupCompressionProfile::fast_random();
    profile.sequence_chunk_bytes = 1024;
    let writer = RecordGroupWriter::with_profile(
        profile,
        CompressionTransform::None,
    );
    let sequence = (0..10_123usize)
        .map(|offset| b"ACGTN"[offset % 5])
        .collect::<Vec<_>>();
    let chunks = compress_sequence_chunks(
        &writer.codecs,
        &writer.profile,
        &[sequence_record(sequence.len() as u32)],
        &sequence,
        false,
    )
    .expect("compress long record slab");

    assert_eq!(chunks.len(), sequence.len().div_ceil(1024));
    assert!(chunks.iter().all(|chunk| chunk.uncompressed_len <= 1024));

    let mut decoded = Vec::with_capacity(sequence.len());
    for chunk in &chunks {
        assert_eq!(chunk.uncompressed_start as usize, decoded.len());
        decoded.extend(
            writer
                .codecs
                .sequences
                .decompress(&chunk.compressed)
                .expect("decompress record slab chunk"),
        );
    }
    assert_eq!(decoded, sequence);
}

#[test]
fn lane_window_decodes_only_overlapping_chunks_and_reuses_them()
{
    const CHUNK_LEN: usize = 1024;
    const CHUNK_COUNT: usize = 96;

    let codec = CompressionConfig::new();
    let mut payload = Vec::new();
    let mut chunks = Vec::new();
    for chunk_idx in 0..CHUNK_COUNT {
        let decoded = vec![chunk_idx as u8; CHUNK_LEN];
        let compressed = codec.compress(&decoded).expect("compress chunk");
        chunks.push(ChunkMeta {
            uncompressed_start: (chunk_idx * CHUNK_LEN) as u32,
            uncompressed_len: CHUNK_LEN as u32,
            payload_offset: payload.len() as u64,
            compressed_len: compressed.len() as u32,
        });
        payload.extend_from_slice(&compressed);
    }

    let mut input = Cursor::new(payload);
    let mut cache = DecodedLaneCache::default();
    cache.prepare(0, chunks.len());
    let mut compressed_scratch = Vec::new();

    let within = read_lane_range_cached(
        &mut input,
        &codec,
        &chunks,
        (50 * CHUNK_LEN + 11) as u32,
        100,
        &mut cache,
        &mut compressed_scratch,
    )
    .expect("read within one chunk");
    assert_eq!(within, vec![50; 100]);
    assert_eq!(cache.chunks.len(), 1);

    let crossing = read_lane_range_cached(
        &mut input,
        &codec,
        &chunks,
        (50 * CHUNK_LEN + 900) as u32,
        300,
        &mut cache,
        &mut compressed_scratch,
    )
    .expect("read across two chunks");
    assert_eq!(&crossing[..124], &[50; 124]);
    assert_eq!(&crossing[124..], &[51; 176]);
    assert_eq!(cache.chunks.len(), 2);

    cache.set_max_bytes(0);
    let uncached = read_lane_range_cached(
        &mut input,
        &codec,
        &chunks,
        (70 * CHUNK_LEN + 5) as u32,
        50,
        &mut cache,
        &mut compressed_scratch,
    )
    .expect("read with decoded cache disabled");
    assert_eq!(uncached, vec![70; 50]);
    assert!(cache.chunks.is_empty());
}

#[test]
fn uncompressed_lane_reads_only_the_requested_payload_bytes()
{
    const PREFIX_LEN: usize = 17;
    const CHUNK_LEN: usize = 1024;
    const START: usize = 321;
    const LEN: usize = 73;

    let codec = CompressionConfig::new()
        .with_compression_type(CompressionType::NONE);
    let decoded = (0..CHUNK_LEN)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    let mut payload = vec![0; PREFIX_LEN];
    payload.extend_from_slice(&decoded);
    let chunks = [ChunkMeta {
        uncompressed_start: 0,
        uncompressed_len: CHUNK_LEN as u32,
        payload_offset: PREFIX_LEN as u64,
        compressed_len: CHUNK_LEN as u32,
    }];
    let mut input = Cursor::new(payload);
    let mut cache = DecodedLaneCache::default();
    cache.prepare(0, chunks.len());
    let mut compressed_scratch = Vec::new();

    let window = read_lane_range_cached(
        &mut input,
        &codec,
        &chunks,
        START as u32,
        LEN as u32,
        &mut cache,
        &mut compressed_scratch,
    )
    .expect("read raw scalar range");
    assert_eq!(window, decoded[START..START + LEN]);
    assert_eq!(input.position(), (PREFIX_LEN + START + LEN) as u64);
    assert!(cache.chunks.is_empty());
    assert!(compressed_scratch.is_empty());

    let mut output = FixedWindowBatchBuilder::new(1, LEN as u32, b'N')
        .expect("raw fixed output");
    let mut range_scratch = Vec::new();
    // SAFETY: `read_lane_range_cached_into` succeeds only after writing
    // the complete row.
    unsafe {
        output.initialize_row(0, |row| {
            read_lane_range_cached_into(
                &mut input,
                &codec,
                &chunks,
                START as u32,
                row,
                &mut cache,
                &mut compressed_scratch,
                None,
                &mut range_scratch,
            )
        })
    }
    .expect("read raw fixed range");
    assert_eq!(output.finish().bytes, window);
    assert_eq!(input.position(), (PREFIX_LEN + START + LEN) as u64);
    assert!(compressed_scratch.is_empty());
}

#[test]
fn one_hit_packed_chunk_expands_only_the_requested_range()
{
    const CHUNK_LEN: usize = 32 * 1024;
    const WINDOW_START: usize = 12_345;
    const WINDOW_LEN: usize = 1_000;

    let alphabet = b"ACGTUNacgtnR";
    let decoded = (0..CHUNK_LEN)
        .map(|index| alphabet[index % alphabet.len()])
        .collect::<Vec<_>>();
    let codec = CompressionConfig::new()
        .with_compression_level(1)
        .with_pre_compression_transform(
            CompressionTransform::Pack2BitMasked,
        );
    let compressed = codec.compress(&decoded).expect("compress chunk");
    let chunks = [ChunkMeta {
        uncompressed_start: 0,
        uncompressed_len: CHUNK_LEN as u32,
        payload_offset: 0,
        compressed_len: compressed.len() as u32,
    }];

    let mut input = Cursor::new(compressed);
    let mut cache = DecodedLaneCache::default();
    cache.prepare(7, chunks.len());
    let mut compressed_scratch = Vec::new();
    let mut range_scratch = Vec::new();

    let mut partial =
        FixedWindowBatchBuilder::new(1, WINDOW_LEN as u32, b'N')
            .expect("partial output");
    // SAFETY: `read_lane_range_cached_into` succeeds only after writing
    // the complete row.
    unsafe {
        partial.initialize_row(0, |row| {
            read_lane_range_cached_into(
                &mut input,
                &codec,
                &chunks,
                WINDOW_START as u32,
                row,
                &mut cache,
                &mut compressed_scratch,
                Some(&[1]),
                &mut range_scratch,
            )
        })
    }
    .expect("decode requested packed range");
    assert_eq!(
        partial.finish().bytes,
        decoded[WINDOW_START..WINDOW_START + WINDOW_LEN],
    );
    assert!(
        cache.chunks.is_empty(),
        "a one-hit partial expansion must not materialize/cache the frame",
    );
    assert!(cache.partially_decoded.contains(&(7, 0)));
    assert_eq!(cache.transformed_key, Some((7, 0)));
    let after_first_partial = input.position();

    let mut repeated =
        FixedWindowBatchBuilder::new(1, WINDOW_LEN as u32, b'N')
            .expect("repeated output");
    // SAFETY: `read_lane_range_cached_into` succeeds only after writing
    // the complete row.
    unsafe {
        repeated.initialize_row(0, |row| {
            read_lane_range_cached_into(
                &mut input,
                &codec,
                &chunks,
                WINDOW_START as u32,
                row,
                &mut cache,
                &mut compressed_scratch,
                Some(&[2]),
                &mut range_scratch,
            )
        })
    }
    .expect("reuse hot packed frame");
    assert_eq!(
        repeated.finish().bytes,
        decoded[WINDOW_START..WINDOW_START + WINDOW_LEN],
    );
    assert_eq!(input.position(), after_first_partial);
    assert!(cache.chunks.is_empty());
    assert_eq!(cache.transformed_key, Some((7, 0)));

    cache.transformed_key = None;
    cache.transformed_scratch.clear();
    let mut promoted =
        FixedWindowBatchBuilder::new(1, WINDOW_LEN as u32, b'N')
            .expect("promoted output");
    // SAFETY: `read_lane_range_cached_into` succeeds only after writing
    // the complete row.
    unsafe {
        promoted.initialize_row(0, |row| {
            read_lane_range_cached_into(
                &mut input,
                &codec,
                &chunks,
                WINDOW_START as u32,
                row,
                &mut cache,
                &mut compressed_scratch,
                Some(&[2]),
                &mut range_scratch,
            )
        })
    }
    .expect("promote a revisited packed frame");
    assert_eq!(
        promoted.finish().bytes,
        decoded[WINDOW_START..WINDOW_START + WINDOW_LEN],
    );
    assert!(
        cache.chunks.contains_key(&(7, 0)),
        "a revisited frame should promote to the decoded-frame cache",
    );
    assert!(!cache.partially_decoded.contains(&(7, 0)));

    let mut scalar_cache = DecodedLaneCache::default();
    scalar_cache.prepare(8, chunks.len());
    let first_scalar = read_lane_range_cached(
        &mut input,
        &codec,
        &chunks,
        WINDOW_START as u32,
        WINDOW_LEN as u32,
        &mut scalar_cache,
        &mut compressed_scratch,
    )
    .expect("decode one ordinary scalar window");
    assert_eq!(
        first_scalar,
        decoded[WINDOW_START..WINDOW_START + WINDOW_LEN],
    );
    assert!(scalar_cache.chunks.is_empty());
    assert!(scalar_cache.partially_decoded.contains(&(8, 0)));
    let after_first_scalar = input.position();

    let repeated_scalar = read_lane_range_cached(
        &mut input,
        &codec,
        &chunks,
        WINDOW_START as u32,
        WINDOW_LEN as u32,
        &mut scalar_cache,
        &mut compressed_scratch,
    )
    .expect("reuse a repeated ordinary scalar window");
    assert_eq!(repeated_scalar, first_scalar);
    assert_eq!(input.position(), after_first_scalar);
    assert!(scalar_cache.chunks.is_empty());
    assert_eq!(scalar_cache.transformed_key, Some((8, 0)));

    let cached_scalar = read_lane_range_cached(
        &mut input,
        &codec,
        &chunks,
        WINDOW_START as u32,
        WINDOW_LEN as u32,
        &mut scalar_cache,
        &mut compressed_scratch,
    )
    .expect("promote repeatedly scanned escapes without rereading");
    assert_eq!(cached_scalar, first_scalar);
    assert_eq!(input.position(), after_first_scalar);
    assert!(scalar_cache.chunks.contains_key(&(8, 0)));
    assert_eq!(scalar_cache.transformed_key, None);

    let mut small_batch_cache = DecodedLaneCache::default();
    small_batch_cache.prepare(9, chunks.len());
    let mut small_batch =
        FixedWindowBatchBuilder::new(1, WINDOW_LEN as u32, b'N')
            .expect("small fixed batch");
    // SAFETY: `read_lane_range_cached_into` succeeds only after writing
    // the complete row.
    unsafe {
        small_batch.initialize_row(0, |row| {
            read_lane_range_cached_into(
                &mut input,
                &codec,
                &chunks,
                WINDOW_START as u32,
                row,
                &mut small_batch_cache,
                &mut compressed_scratch,
                None,
                &mut range_scratch,
            )
        })
    }
    .expect("partially decode a small unplanned batch");
    assert_eq!(
        small_batch.finish().bytes,
        decoded[WINDOW_START..WINDOW_START + WINDOW_LEN],
    );
    assert!(small_batch_cache.chunks.is_empty());
    assert!(small_batch_cache.partially_decoded.contains(&(9, 0)));
    assert_eq!(small_batch_cache.transformed_key, Some((9, 0)));
}

#[test]
fn fixed_batch_preserves_request_order_duplicates_and_invalid_rows()
{
    let mut profile = RecordGroupCompressionProfile::fast_random();
    profile.group_target_bytes = 1;
    let mut writer = RecordGroupWriter::with_profile(
        profile,
        CompressionTransform::Pack2BitMasked,
    )
    .with_hash_index(false);
    let mut input = Cursor::new(Vec::new());
    for (id, sequence) in [(b"a", b"ACGT"), (b"b", b"TgNR")] {
        writer
            .push(
                &mut input,
                RecordGroupRecord {
                    id: id.to_vec(),
                    sequence: sequence.to_vec(),
                    ..RecordGroupRecord::default()
                },
            )
            .unwrap();
    }
    let offset = writer.finish(&mut input).unwrap();
    let mut store = RecordGroupStore::from_reader(&mut input, offset)
        .unwrap();
    assert_eq!(store.groups.len(), 2);

    let requests = [(1, 1), (2, 0), (0, 2), (0, u32::MAX), (1, 1), (1, 3)];
    let batch = store
        .fixed_sequence_windows_by_ordinals(&mut input, &requests, 2, b'-')
        .unwrap();
    assert_eq!(batch.valid, [true, false, true, false, true, false]);
    assert_eq!(batch.bytes, b"gN--GT--gN--");

    let batch = store
        .fixed_sequence_windows_by_ordinals(
            &mut input,
            &[(1, 4), (1, 5), (2, 0)],
            0,
            b'-',
        )
        .unwrap();
    assert_eq!(batch.valid, [true, false, false]);
    assert!(batch.bytes.is_empty());
}

#[test]
fn oversized_fixed_batch_reuses_one_frame_within_the_call()
{
    const CHUNK_LEN: usize = 4 * 1024;
    const WINDOW_START: usize = 777;
    const WINDOW_LEN: usize = 256;

    let (mut input, mut store, sequence) =
        packed_fixed_window_fixture(CHUNK_LEN, 4);
    let compressed_len = {
        let core = store
            .load_group_sequence_core(&mut input, 0)
            .expect("preload sequence core");
        core.sequence_chunks[0].compressed_len as usize
    };
    // One expanded frame exceeds this persistent budget, forcing batch
    // scope. Dense use makes the planner fully expand it, while the
    // batch-local one-frame budget keeps that expansion reusable.
    store.set_decoded_lane_cache_max_bytes(CHUNK_LEN / 2);
    input.reset_counts();

    let requests = vec![(0, WINDOW_START as u32); 64];
    let batch = store
        .fixed_sequence_windows_by_ordinals(
            &mut input,
            &requests,
            WINDOW_LEN as u32,
            b'N',
        )
        .expect("decode duplicate batch-local windows");
    let expected = &sequence[WINDOW_START..WINDOW_START + WINDOW_LEN];
    for row in batch.bytes.chunks_exact(WINDOW_LEN) {
        assert_eq!(row, expected);
    }
    assert_eq!(batch.valid, vec![true; requests.len()]);
    assert_eq!(input.read_calls, 1);
    assert_eq!(input.bytes_read, compressed_len);
    assert!(store.decoded_sequence_chunks.chunks.is_empty());
    assert!(store.decoded_sequence_chunks.partially_decoded.is_empty());
    assert_eq!(store.decoded_sequence_chunks.transformed_key, None);
    assert_eq!(store.decoded_sequence_chunks.decoded_bytes, 0);
}

#[test]
fn oversized_fixed_batch_reuses_oversized_transformed_frame()
{
    const CHUNK_LEN: usize = 4 * 1024 * 1024;
    const WINDOW_LEN: usize = 1_000;
    const REQUEST_COUNT: usize = 64;

    let sequence_codec = CompressionConfig::new()
        .with_compression_type(CompressionType::ZSTD)
        .with_compression_level(1)
        .with_pre_compression_transform(
            CompressionTransform::Pack2BitMasked,
        );
    let mut profile = RecordGroupCompressionProfile::fast_random();
    profile.sequences = sequence_codec.clone();
    let (mut input, mut store, sequence) =
        packed_fixed_window_fixture_with_profile(
            CHUNK_LEN,
            1,
            &mut profile,
        );
    let chunk = {
        let core = store
            .load_group_sequence_core(&mut input, 0)
            .expect("preload sequence core");
        assert_eq!(core.sequence_chunks.len(), 1);
        core.sequence_chunks[0].clone()
    };

    // Zstd reserves the transform's validated worst-case bound. For a
    // masked 4 MiB frame that capacity exceeds the ordinary 8 MiB
    // retention cap even though this A/C/G/T payload packs much smaller.
    let payload_start = chunk.payload_offset as usize;
    let payload_end = payload_start + chunk.compressed_len as usize;
    let mut transformed = Vec::new();
    sequence_codec
        .decompress_pre_transform_into(
            &input.inner.get_ref()[payload_start..payload_end],
            CHUNK_LEN,
            &mut transformed,
        )
        .expect("inspect transformed-frame allocation");
    assert!(transformed.capacity() > COMPRESSED_SCRATCH_MAX_RETAINED_BYTES);
    drop(transformed);

    store.set_decoded_lane_cache_max_bytes(CHUNK_LEN / 2);
    let requests = (0..REQUEST_COUNT)
        .map(|index| (0, (index * 4096) as u32))
        .collect::<Vec<_>>();
    input.reset_counts();
    let batch = store
        .fixed_sequence_windows_by_ordinals(
            &mut input,
            &requests,
            WINDOW_LEN as u32,
            b'N',
        )
        .expect("reuse one oversized transformed frame");
    for (row, &(_, start)) in requests.iter().enumerate() {
        let start = start as usize;
        assert_eq!(
            &batch.bytes[row * WINDOW_LEN..(row + 1) * WINDOW_LEN],
            &sequence[start..start + WINDOW_LEN],
        );
    }
    assert_eq!(batch.valid, vec![true; requests.len()]);
    assert_eq!(input.read_calls, 1);
    assert_eq!(input.bytes_read, chunk.compressed_len as usize);
    assert!(store.decoded_sequence_chunks.chunks.is_empty());
    assert_eq!(store.decoded_sequence_chunks.transformed_key, None);
    assert!(
        !store
            .decoded_sequence_chunks
            .retain_oversized_transformed_scratch
    );
}

#[test]
fn changing_oversized_fixed_batches_do_not_retain_decode_history()
{
    const CHUNK_LEN: usize = 4 * 1024;
    const WINDOW_LEN: usize = 256;

    let (mut input, mut store, sequence) =
        packed_fixed_window_fixture(CHUNK_LEN, 5);
    store
        .load_group_sequence_core(&mut input, 0)
        .expect("preload sequence core");
    store.set_decoded_lane_cache_max_bytes(2 * CHUNK_LEN);

    for chunk_indices in [[0usize, 1, 2], [1usize, 2, 3]] {
        let requests = chunk_indices
            .map(|chunk_idx| (0, (chunk_idx * CHUNK_LEN + 31) as u32));
        input.reset_counts();
        let batch = store
            .fixed_sequence_windows_by_ordinals(
                &mut input,
                &requests,
                WINDOW_LEN as u32,
                b'N',
            )
            .expect("decode changing oversized batch");
        for (row, chunk_idx) in chunk_indices.into_iter().enumerate() {
            let start = chunk_idx * CHUNK_LEN + 31;
            assert_eq!(
                &batch.bytes[row * WINDOW_LEN..(row + 1) * WINDOW_LEN],
                &sequence[start..start + WINDOW_LEN],
            );
        }
        assert_eq!(batch.valid, vec![true; requests.len()]);
        assert_eq!(input.read_calls, requests.len());
        assert!(store.decoded_sequence_chunks.chunks.is_empty());
        assert!(store.decoded_sequence_chunks.lru.is_empty());
        assert!(store.decoded_sequence_chunks.partially_decoded.is_empty());
        assert!(store.decoded_sequence_chunks.partial_lru.is_empty());
        assert_eq!(store.decoded_sequence_chunks.transformed_key, None);
        assert_eq!(store.decoded_sequence_chunks.decoded_bytes, 0);
        assert_eq!(store.decoded_sequence_chunks.max_bytes, 2 * CHUNK_LEN,);
    }
}

#[test]
fn oversized_fixed_batch_restores_the_prior_hot_frame()
{
    const CHUNK_LEN: usize = 4 * 1024;
    const WINDOW_LEN: usize = 256;
    const HOT_START: usize = 73;

    let (mut input, mut store, sequence) =
        packed_fixed_window_fixture(CHUNK_LEN, 5);
    store
        .load_group_sequence_core(&mut input, 0)
        .expect("preload sequence core");
    store.set_decoded_lane_cache_max_bytes(2 * CHUNK_LEN);

    let hot = store
        .fixed_sequence_windows_by_ordinals(
            &mut input,
            &[(0, HOT_START as u32)],
            WINDOW_LEN as u32,
            b'N',
        )
        .expect("warm frame A");
    assert_eq!(hot.bytes, sequence[HOT_START..HOT_START + WINDOW_LEN],);
    assert_eq!(store.decoded_sequence_chunks.transformed_key, Some((0, 0)),);

    // B and C fit exactly in the 2-frame budget by themselves. Their
    // union with hot A does not, so the call must use a temporary epoch
    // rather than evicting A from the persistent cache.
    let oversized = [1usize, 2]
        .map(|chunk_idx| (0, (chunk_idx * CHUNK_LEN + 19) as u32));
    store
        .fixed_sequence_windows_by_ordinals(
            &mut input,
            &oversized,
            WINDOW_LEN as u32,
            b'N',
        )
        .expect("decode batch-local B through N");

    input.reset_counts();
    let repeated = store
        .fixed_sequence_windows_by_ordinals(
            &mut input,
            &[(0, HOT_START as u32)],
            WINDOW_LEN as u32,
            b'N',
        )
        .expect("reuse restored frame A");
    assert_eq!(repeated.bytes, hot.bytes);
    assert_eq!(input.read_calls, 0);
    assert_eq!(input.bytes_read, 0);
}

#[test]
fn oversized_fixed_batch_restores_cache_after_decode_error()
{
    const CHUNK_LEN: usize = 4 * 1024;
    const WINDOW_LEN: usize = 256;

    let (mut input, mut store, _) =
        packed_fixed_window_fixture(CHUNK_LEN, 5);
    store
        .load_group_sequence_core(&mut input, 0)
        .expect("preload sequence core");
    store.set_decoded_lane_cache_max_bytes(2 * CHUNK_LEN);
    store
        .fixed_sequence_windows_by_ordinals(
            &mut input,
            &[(0, 41)],
            WINDOW_LEN as u32,
            b'N',
        )
        .expect("warm persistent frame");
    let before = store.decoded_sequence_chunks.clone();

    let oversized = [1usize, 2, 3]
        .map(|chunk_idx| (0, (chunk_idx * CHUNK_LEN + 19) as u32));
    input.fail_next_read();
    let error = store
        .fixed_sequence_windows_by_ordinals(
            &mut input,
            &oversized,
            WINDOW_LEN as u32,
            b'N',
        )
        .expect_err("injected batch-local decode must fail");
    assert_eq!(error.kind(), io::ErrorKind::Other);

    let after = &store.decoded_sequence_chunks;
    assert_eq!(after.active_group, before.active_group);
    assert_eq!(after.chunks, before.chunks);
    assert_eq!(after.lru, before.lru);
    assert_eq!(after.partially_decoded, before.partially_decoded);
    assert_eq!(after.partial_lru, before.partial_lru);
    assert_eq!(after.transformed_key, before.transformed_key);
    assert_eq!(after.transformed_scratch, before.transformed_scratch);
    assert_eq!(
        after.retain_oversized_transformed_scratch,
        before.retain_oversized_transformed_scratch,
    );
    assert_eq!(after.range_scratch, before.range_scratch);
    assert_eq!(after.decoded_bytes, before.decoded_bytes);
    assert_eq!(after.max_bytes, before.max_bytes);
}

#[test]
fn fixed_short_records_share_one_persistent_physical_frame()
{
    const RECORD_COUNT: usize = 64;
    const SEQUENCE_LEN: usize = 150;
    const WINDOW_LEN: usize = 100;

    let mut profile = RecordGroupCompressionProfile::fast_random();
    profile.group_target_bytes = usize::MAX;
    profile.record_slab_records = RECORD_COUNT;
    profile.sequence_chunk_bytes = 32 * 1024;
    let mut writer = RecordGroupWriter::with_profile(
        profile,
        CompressionTransform::Pack2BitMasked,
    )
    .with_hash_index(false);
    let alphabet = b"ACGT";
    let mut sequences = Vec::with_capacity(RECORD_COUNT);
    let mut output = Cursor::new(Vec::new());
    for ordinal in 0..RECORD_COUNT {
        let sequence = (0..SEQUENCE_LEN)
            .map(|index| alphabet[(index + ordinal) % alphabet.len()])
            .collect::<Vec<_>>();
        sequences.push(sequence.clone());
        writer
            .push(
                &mut output,
                RecordGroupRecord {
                    id: format!("read-{ordinal}").into_bytes(),
                    sequence,
                    ..RecordGroupRecord::default()
                },
            )
            .expect("write short fixed record");
    }
    let section_offset = writer.finish(&mut output).expect("finish reads");
    let mut input = CountingCursor::new(output.into_inner());
    let mut store =
        RecordGroupStore::from_reader(&mut input, section_offset)
            .expect("open short-record store");
    let physical_chunk_len = {
        let core = store
            .load_group_sequence_core(&mut input, 0)
            .expect("preload short-record core");
        assert_eq!(core.sequence_chunks.len(), 1);
        core.sequence_chunks[0].uncompressed_len as usize
    };
    assert_eq!(physical_chunk_len, RECORD_COUNT * SEQUENCE_LEN);
    store.set_decoded_lane_cache_max_bytes(2 * physical_chunk_len);

    let requests = (0..RECORD_COUNT)
        .map(|ordinal| (ordinal as u32, 0))
        .collect::<Vec<_>>();
    input.reset_counts();
    let first = store
        .fixed_sequence_windows_by_ordinals(
            &mut input,
            &requests,
            WINDOW_LEN as u32,
            b'N',
        )
        .expect("decode records sharing one physical frame");
    for (row, sequence) in sequences.iter().enumerate() {
        assert_eq!(
            &first.bytes[row * WINDOW_LEN..(row + 1) * WINDOW_LEN],
            &sequence[..WINDOW_LEN],
        );
    }
    assert_eq!(input.read_calls, 1);
    assert_eq!(store.decoded_sequence_chunks.chunks.len(), 1);

    input.reset_counts();
    let shifted_requests = (0..RECORD_COUNT)
        .map(|ordinal| (ordinal as u32, 10))
        .collect::<Vec<_>>();
    let shifted = store
        .fixed_sequence_windows_by_ordinals(
            &mut input,
            &shifted_requests,
            WINDOW_LEN as u32,
            b'N',
        )
        .expect("reuse shared physical frame");
    for (row, sequence) in sequences.iter().enumerate() {
        assert_eq!(
            &shifted.bytes[row * WINDOW_LEN..(row + 1) * WINDOW_LEN],
            &sequence[10..10 + WINDOW_LEN],
        );
    }
    assert_eq!(input.read_calls, 0);
    assert_eq!(input.bytes_read, 0);
}

#[test]
fn decoded_lane_cache_has_a_hard_byte_bound()
{
    let mut cache = DecodedLaneCache::default();
    cache.prepare(0, 80);
    for chunk_idx in 0..80 {
        assert!(cache.insert(chunk_idx, vec![0; 128 * 1024]));
        assert!(cache.decoded_bytes <= DECODED_LANE_CACHE_MAX_BYTES);
    }
    assert!(!cache.chunks.contains_key(&(0, 0)));
    assert!(cache.chunks.contains_key(&(0, 79)));

    let local = DecodedLaneCache::empty_batch_epoch();
    assert_eq!(local.max_bytes, 0);
    assert_eq!(local.decoded_bytes, 0);
    assert!(local.chunks.is_empty());
    assert!(local.lru.is_empty());
    assert!(local.partially_decoded.is_empty());
    assert!(local.partial_lru.is_empty());
    assert_eq!(local.transformed_key, None);
    assert!(local.retain_oversized_transformed_scratch);
}

#[test]
fn decoded_lane_cache_reuses_groups_and_bounds_tiny_chunks()
{
    let mut cache = DecodedLaneCache::default();
    cache.prepare(0, DECODED_LANE_CACHE_MAX_ENTRIES + 2);
    for chunk_idx in 0..=DECODED_LANE_CACHE_MAX_ENTRIES {
        assert!(cache.insert(chunk_idx, vec![chunk_idx as u8]));
    }
    assert_eq!(cache.chunks.len(), DECODED_LANE_CACHE_MAX_ENTRIES);
    assert_eq!(cache.lru.len(), DECODED_LANE_CACHE_MAX_ENTRIES);
    assert!(!cache.chunks.contains_key(&(0, 0)));

    cache.prepare(1, 1);
    assert!(cache.insert(0, vec![7]));
    cache.prepare(0, DECODED_LANE_CACHE_MAX_ENTRIES + 2);
    assert!(
        cache
            .chunks
            .contains_key(&(0, DECODED_LANE_CACHE_MAX_ENTRIES))
    );
    assert!(cache.chunks.contains_key(&(1, 0)));
    assert!(cache.decoded_bytes <= DECODED_LANE_CACHE_MAX_BYTES);
    assert!(cache.chunks.len() <= DECODED_LANE_CACHE_MAX_ENTRIES);
}

#[test]
fn fixed_window_builder_initializes_valid_invalid_and_zero_width_rows()
{
    let mut builder =
        FixedWindowBatchBuilder::new(4, 3, b'N').expect("builder");
    unsafe {
        builder.initialize_row(2, |row| {
            write_uninit_bytes(row, b"ACG");
            Ok(())
        })
    }
    .expect("row 2");
    unsafe {
        builder.initialize_row(0, |row| {
            write_uninit_bytes(row, b"TTA");
            Ok(())
        })
    }
    .expect("row 0");
    let batch = builder.finish();
    assert_eq!(batch.bytes, b"TTANNNACGNNN");
    assert_eq!(batch.valid, vec![true, false, true, false]);

    let mut zero =
        FixedWindowBatchBuilder::new(3, 0, b'?').expect("zero builder");
    unsafe {
        zero.initialize_row(1, |row| {
            assert!(row.is_empty());
            Ok(())
        })
    }
    .expect("zero-width row");
    let zero = zero.finish();
    assert!(zero.bytes.is_empty());
    assert_eq!(zero.valid, vec![false, true, false]);
}

#[test]
fn fixed_window_builder_pads_partial_error_rows_and_rejects_overflow()
{
    let mut builder =
        FixedWindowBatchBuilder::new(2, 4, b'?').expect("builder");
    let error = unsafe {
        builder.initialize_row(0, |row| {
            write_uninit_bytes(&mut row[..2], b"AC");
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "injected short decode",
            ))
        })
    }
    .expect_err("partial decoder must fail");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    unsafe {
        builder.initialize_row(1, |row| {
            write_uninit_bytes(row, b"TGCA");
            Ok(())
        })
    }
    .expect("complete row");
    let batch = builder.finish();
    assert_eq!(batch.bytes, b"????TGCA");
    assert_eq!(batch.valid, vec![false, true]);

    let overflow = FixedWindowBatchBuilder::new(usize::MAX, 2, b'N')
        .expect_err("row byte count must not overflow");
    assert_eq!(overflow.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn record_aligned_chunks_do_not_split_short_records()
{
    let codec = CompressionConfig::new();
    let records = [
        RecordMeta {
            sequence_start: 0,
            sequence_len: 6,
            ..sequence_record(0)
        },
        RecordMeta {
            sequence_start: 6,
            sequence_len: 6,
            ..sequence_record(0)
        },
        RecordMeta {
            sequence_start: 12,
            sequence_len: 6,
            ..sequence_record(0)
        },
    ];
    let chunks = compress_record_aligned_chunks(
        &codec,
        &records,
        b"AAAAAABBBBBBCCCCCC",
        10,
        |record| (record.sequence_start, record.sequence_len),
        false,
    )
    .expect("compress record-aligned chunks");

    assert_eq!(
        chunks
            .iter()
            .map(|chunk| (chunk.uncompressed_start, chunk.uncompressed_len))
            .collect::<Vec<_>>(),
        vec![(0, 6), (6, 6), (12, 6)]
    );
}

#[test]
fn fast_random_quality_chunks_follow_record_slabs()
{
    let mut profile = RecordGroupCompressionProfile::fast_random();
    profile.record_slab_records = 2;
    let writer = RecordGroupWriter::with_profile(
        profile,
        CompressionTransform::None,
    );
    let records = [
        RecordMeta {
            quality_start: 0,
            quality_len: 4,
            ..sequence_record(0)
        },
        RecordMeta {
            quality_start: 4,
            quality_len: 0,
            ..sequence_record(0)
        },
        RecordMeta {
            quality_start: 4,
            quality_len: 4,
            ..sequence_record(0)
        },
        RecordMeta {
            quality_start: 8,
            quality_len: 4,
            ..sequence_record(0)
        },
    ];
    let chunks = compress_quality_chunks(
        &writer.codecs,
        &writer.profile,
        &records,
        b"AAAABBBBCCCC",
        false,
    )
    .expect("compress quality slabs");

    assert_eq!(
        chunks
            .iter()
            .map(|chunk| (chunk.uncompressed_start, chunk.uncompressed_len))
            .collect::<Vec<_>>(),
        vec![(0, 4), (4, 8)]
    );
}

#[test]
fn packed_short_dna_uses_the_random_access_chunk_target()
{
    let mut profile = RecordGroupCompressionProfile::fast_random();
    profile.sequences.pre_compression_transform =
        CompressionTransform::Pack2BitMasked;
    let records = [RecordMeta {
        sequence_start: 0,
        sequence_len: PROTEIN_LIKE_MAX_RECORD_LEN,
        ..sequence_record(0)
    }];
    assert_eq!(choose_sequence_chunk_target(&records, &profile), 32 * 1024,);

    profile.sequences.pre_compression_transform =
        CompressionTransform::None;
    assert_eq!(
        choose_sequence_chunk_target(&records, &profile),
        usize::MAX,
    );
}

#[test]
fn adaptive_geometry_splits_long_records_and_coalesces_short_runs()
{
    let kib = 1024u32;
    let records = [
        RecordMeta {
            sequence_start: 0,
            sequence_len: 20 * kib,
            ..sequence_record(0)
        },
        RecordMeta {
            sequence_start: 20 * kib,
            sequence_len: 20 * kib,
            ..sequence_record(0)
        },
        RecordMeta {
            sequence_start: 40 * kib,
            sequence_len: 70 * kib,
            ..sequence_record(0)
        },
        RecordMeta {
            sequence_start: 110 * kib,
            sequence_len: 20 * kib,
            ..sequence_record(0)
        },
        RecordMeta {
            sequence_start: 130 * kib,
            sequence_len: 20 * kib,
            ..sequence_record(0)
        },
    ];
    let chunks = compress_adaptive_record_aligned_chunks(
        &CompressionConfig::new(),
        &records,
        &vec![b'A'; 150 * kib as usize],
        48 * 1024,
        |record| (record.sequence_start, record.sequence_len),
        false,
    )
    .expect("compress adaptive chunks");
    assert_eq!(
        chunks
            .iter()
            .map(|chunk| (chunk.uncompressed_start, chunk.uncompressed_len))
            .collect::<Vec<_>>(),
        vec![
            (0, 40 * kib),
            (40 * kib, 48 * kib),
            (88 * kib, 22 * kib),
            (110 * kib, 40 * kib),
        ]
    );

    let quality_records = records.map(|mut record| {
        record.quality_start = record.sequence_start;
        record.quality_len = record.sequence_len;
        record
    });
    let adaptive_profile = RecordGroupCompressionProfile::adaptive();
    let adaptive_codecs = RecordGroupCodecs::from(&adaptive_profile);
    let quality_chunks = compress_quality_chunks(
        &adaptive_codecs,
        &adaptive_profile,
        &quality_records,
        &vec![b'I'; 150 * kib as usize],
        false,
    )
    .expect("compress adaptive quality chunks");
    assert_eq!(
        quality_chunks
            .iter()
            .map(|chunk| (chunk.uncompressed_start, chunk.uncompressed_len))
            .collect::<Vec<_>>(),
        vec![
            (0, 40 * kib),
            (40 * kib, 48 * kib),
            (88 * kib, 22 * kib),
            (110 * kib, 40 * kib),
        ]
    );
}

#[test]
fn disabled_hash_index_preserves_ordinal_access()
{
    let profile = RecordGroupCompressionProfile::fast_random();
    let record = RecordGroupRecord {
        id: b"chr1".to_vec(),
        sequence: b"AACCGGTTAACC".to_vec(),
        ..RecordGroupRecord::default()
    };
    let mut writer = RecordGroupWriter::with_profile(
        profile.clone(),
        CompressionTransform::Pack2BitMasked,
    )
    .with_hash_index(false);
    let mut output = Cursor::new(Vec::new());
    writer
        .push(&mut output, record.clone())
        .expect("write unindexed record");
    let section_offset = writer.finish(&mut output).expect("finish store");
    let unindexed_bytes = output.get_ref().len();
    output.set_position(0);
    let mut store =
        RecordGroupStore::from_reader(&mut output, section_offset)
            .expect("open unindexed store");
    assert_eq!(store.hash_entry_count, 0);
    assert!(!store.hash_index_present);
    assert_eq!(store.hash_index_offset, 0);
    let accounting = store
        .size_accounting(&mut output)
        .expect("account unindexed store");
    assert_eq!(accounting.hash_header_bytes, 0);
    assert_eq!(accounting.hash_bucket_bytes, 0);
    assert_eq!(accounting.hash_entry_bytes, 0);
    assert_eq!(accounting.accounted_bytes, store.total_bytes());
    assert_eq!(accounting.residual_bytes, 0);
    assert_eq!(
        store
            .sequence_window_by_ordinal(&mut output, 0, 2, 8)
            .expect("ordinal read")
            .as_deref(),
        Some(&b"CCGGTT"[..]),
    );
    assert_eq!(
        store
            .sequence_bytes_by_ids(&mut output, &["chr1"])
            .expect("unindexed ID lookup"),
        vec![None],
    );

    let mut indexed_writer = RecordGroupWriter::with_profile(
        profile,
        CompressionTransform::Pack2BitMasked,
    );
    let mut indexed = Cursor::new(Vec::new());
    indexed_writer.push(&mut indexed, record).unwrap();
    indexed_writer.finish(&mut indexed).unwrap();
    assert_eq!(
        indexed.get_ref().len() - unindexed_bytes,
        HASH_HEADER_BYTES as usize
            + HASH_BUCKET_ROW_BYTES as usize
            + HASH_ENTRY_ROW_BYTES as usize,
    );
}

#[test]
fn deferred_encoding_and_ordered_commit_match_serial_writer_bytes()
{
    let mut profile = RecordGroupCompressionProfile::fast_random();
    profile.group_target_bytes = 220;
    profile.sequence_chunk_bytes = 31;
    profile.quality_chunk_bytes = 29;
    let records = (0..24usize)
        .map(|ordinal| {
            let sequence = (0..73 + ordinal % 19)
                .map(|offset| b"ACGTN"[(ordinal + offset * 3) % 5])
                .collect::<Vec<_>>();
            RecordGroupRecord {
                id: format!("read-{ordinal:03}").into_bytes(),
                header: Some(format!("lane {ordinal}").into_bytes()),
                qualities: Some(vec![
                    b'!' + (ordinal % 40) as u8;
                    sequence.len()
                ]),
                sequence,
            }
        })
        .collect::<Vec<_>>();

    let mut serial_writer = RecordGroupWriter::with_profile(
        profile.clone(),
        CompressionTransform::Pack2BitMasked,
    )
    .with_ordinal_length_index_min_records(0);
    let mut serial = Cursor::new(Vec::new());
    for record in records.iter().cloned() {
        serial_writer
            .push(&mut serial, record)
            .expect("serial record group");
    }
    let serial_footer = serial_writer
        .finish(&mut serial)
        .expect("finish serial record groups");

    let mut deferred_writer = RecordGroupWriter::with_profile(
        profile,
        CompressionTransform::Pack2BitMasked,
    )
    .with_ordinal_length_index_min_records(0);
    let encoder = deferred_writer.encoder();
    let mut prepared = Vec::new();
    for record in records {
        if let Some(group) = deferred_writer
            .push_deferred(record)
            .expect("prepare deferred record group")
        {
            prepared.push(group);
        }
    }
    if let Some(group) = deferred_writer
        .take_pending_group()
        .expect("take final deferred record group")
    {
        prepared.push(group);
    }
    let mut encoded = prepared
        .into_iter()
        .rev()
        .map(|group| {
            let index = group.group_index();
            (index, encoder.encode(group, false).expect("encode group"))
        })
        .collect::<BTreeMap<_, _>>();
    let mut deferred = Cursor::new(Vec::new());
    for group_index in 0..encoded.len() as u32 {
        deferred_writer
            .commit_encoded_group(
                &mut deferred,
                encoded.remove(&group_index).expect("ordered group"),
            )
            .expect("commit deferred record group");
    }
    let deferred_footer = deferred_writer
        .finish(&mut deferred)
        .expect("finish deferred record groups");

    assert_eq!(deferred_footer, serial_footer);
    assert_eq!(deferred.into_inner(), serial.into_inner());
}

#[test]
fn parallel_chunk_encoding_is_byte_identical_for_one_large_record()
{
    fn prepared_group(
        profile: &RecordGroupCompressionProfile,
        sequence: &[u8],
    ) -> (RecordGroupEncoder, PreparedRecordGroup)
    {
        let mut writer = RecordGroupWriter::with_profile(
            profile.clone(),
            CompressionTransform::Pack2BitMasked,
        )
        .with_hash_index(false);
        let encoder = writer.encoder();
        let group = writer
            .push_deferred(RecordGroupRecord {
                id: b"chromosome".to_vec(),
                sequence: sequence.to_vec(),
                ..RecordGroupRecord::default()
            })
            .expect("prepare large record")
            .expect("large record exceeds group target");
        (encoder, group)
    }

    let mut profile = RecordGroupCompressionProfile::fast_random();
    profile.sequence_chunk_bytes = 32 * 1024;
    let sequence = (0..2 * 1024 * 1024usize)
        .map(|offset| b"ACGTNacgt"[(offset * 7 + offset / 31) % 9])
        .collect::<Vec<_>>();
    let (serial_encoder, serial_group) =
        prepared_group(&profile, &sequence);
    let (parallel_encoder, parallel_group) =
        prepared_group(&profile, &sequence);
    let serial = serial_encoder
        .encode(serial_group, false)
        .expect("serial chunk encoding");
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .expect("parallel chunk pool");
    let parallel = pool
        .install(|| parallel_encoder.encode(parallel_group, true))
        .expect("parallel chunk encoding");
    assert_eq!(parallel, serial);
}

#[test]
fn v5_fp16_collision_is_resolved_by_exact_id_verification()
{
    let mut seen = HashMap::<u16, Vec<u8>>::new();
    let (first, second) = (0u32..100_000)
        .find_map(|value| {
            let id = format!("fp16-collision-{value}").into_bytes();
            let fingerprint = (xxh3_64(&id) >> 48) as u16;
            if let Some(previous) = seen.get(&fingerprint) {
                if previous != &id {
                    return Some((previous.clone(), id));
                }
            }
            seen.insert(fingerprint, id);
            None
        })
        .expect("find deterministic 16-bit fingerprint collision");
    assert_eq!(xxh3_64(&first) >> 48, xxh3_64(&second) >> 48);

    let ids = [first, second];
    let mut writer = RecordGroupWriter::new(CompressionTransform::None);
    let mut encoded = Cursor::new(Vec::new());
    for id in &ids {
        writer
            .push(
                &mut encoded,
                RecordGroupRecord {
                    id: id.clone(),
                    sequence: b"ACGT".to_vec(),
                    ..RecordGroupRecord::default()
                },
            )
            .unwrap();
    }
    let section_offset = writer.finish(&mut encoded).unwrap();
    let mut store =
        RecordGroupStore::from_reader(&mut encoded, section_offset)
            .unwrap();
    assert_eq!(store.hash_fingerprint_policy, HashFingerprintPolicy::Fp16);
    assert_eq!(store.hash_entry_row_bytes, HASH_ENTRY_ROW_BYTES);
    assert_eq!(store.hash_bucket_count, 1);

    for (ordinal, id) in ids.iter().enumerate() {
        let id = std::str::from_utf8(id).unwrap();
        let candidates = store
            .lookup_candidate_ordinals(&mut encoded, &[id])
            .unwrap();
        assert_eq!(candidates[0], vec![0, 1]);
        assert_eq!(
            store.lookup_ordinal(&mut encoded, id).unwrap(),
            Some(ordinal as u32),
        );
    }
}

#[test]
fn chunk_tables_validate_bounds_and_truncated_rows()
{
    let bytes = [4, 0, 0, 0, 1, 0, 0, 0];
    let mut input = Cursor::new(&bytes);
    let chunks = read_chunk_table(&mut input, 1, 9).unwrap();
    assert_eq!(input.position(), 8);
    assert_eq!(chunks[0].payload_offset, 8);
    assert_eq!(chunks[0].uncompressed_len, 4);
    assert_eq!(read_chunk_table(&mut input, 0, 9).unwrap().len(), 0);

    let mut truncated = Cursor::new(&bytes[..7]);
    assert_eq!(
        read_chunk_table(&mut truncated, 1, 9).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof,
    );
    let mut oversized = Cursor::new(&bytes);
    assert_eq!(
        read_chunk_table(&mut oversized, 1, 8).unwrap_err().kind(),
        io::ErrorKind::InvalidData,
    );
    assert_eq!(read_chunk_table(&mut Cursor::new(&bytes), usize::MAX, 9)
        .unwrap_err().kind(), io::ErrorKind::InvalidData);
}

#[test]
fn chunk_table_rows_cross_scratch_boundaries()
{
    let row = [4, 0, 0, 0, 1, 0, 0, 0];
    for count in [16, 17, 1025] {
        let bytes = row.repeat(count);
        let payload_start = bytes.len() as u64;
        let payload_limit = payload_start + count as u64;
        let mut input = Cursor::new(bytes.as_slice());
        let chunks = read_chunk_table(&mut input, count, payload_limit).unwrap();
        assert_eq!(input.position(), payload_start);
        assert_eq!(chunks.len(), count);
        let last = chunks.last().unwrap();
        assert_eq!(last.payload_offset, payload_limit - 1);
        assert_eq!(last.uncompressed_start, (count as u32 - 1) * 4);

        let mut truncated = Cursor::new(&bytes[..bytes.len() - 1]);
        let error = read_chunk_table(&mut truncated, count, payload_limit)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }
}

#[test]
fn hash_rows_are_read_in_bounded_blocks()
{
    struct CountingReader<'a> {
        input: Cursor<&'a [u8]>,
        reads: usize,
    }

    impl Read for CountingReader<'_> {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            self.input.read(output)
        }
    }

    for policy in [HashFingerprintPolicy::LegacyFp32, HashFingerprintPolicy::Fp16] {
        let width = policy.row_bytes() as usize;
        let count = TABLE_READ_BUFFER_BYTES / width + 7;
        let expected = 0xabcdu32;
        let bytes = (0..count as u32).flat_map(|ordinal| {
            let mut row = expected.to_le_bytes()[..width - 4].to_vec();
            row.extend_from_slice(&ordinal.to_le_bytes());
            row
        }).collect::<Vec<_>>();
        let decode = |row: &[u8]| Ok(HashEntry::decode(row, policy));
        let mut input = CountingReader {
            input: Cursor::new(bytes.as_slice()),
            reads: 0,
        };
        let rows = read_table_rows(&mut input, count, width, decode).unwrap();
        assert_eq!(input.reads, 2);
        for (ordinal, row) in rows.into_iter().enumerate() {
            assert_eq!(row.fingerprint, expected);
            assert_eq!(row.ordinal, ordinal as u32);
        }
        let mut truncated = Cursor::new(&bytes[..bytes.len() - 1]);
        let err = read_table_rows(&mut truncated, count, width, decode).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    let width = HASH_BUCKET_ROW_BYTES as usize;
    let bytes = [0; SMALL_TABLE_READ_BUFFER_BYTES + 8];
    for count in [0, bytes.len() / width - 1, bytes.len() / width] {
        let mut input = CountingReader {
            input: Cursor::new(&bytes),
            reads: 0,
        };
        let buckets = read_table_rows(&mut input, count, width, |row| {
            Ok(HashBucket::decode(row))
        }).unwrap();
        assert_eq!(buckets.len(), count);
        assert_eq!(input.reads, usize::from(count != 0));
    }

    let bytes = [0; TABLE_READ_BUFFER_BYTES];
    let mut input = CountingReader {
        input: Cursor::new(&bytes),
        reads: 0,
    };
    let width = HASH_BUCKET_ROW_BYTES as usize;
    let buckets = read_table_rows(&mut input, bytes.len() / width, width, |row| {
        Ok(HashBucket::decode(row))
    }).unwrap();
    assert_eq!(buckets.len(), bytes.len() / width);
    assert_eq!(input.reads, 1);
}

#[test]
fn individual_hash_bucket_rows_are_loaded_lazily()
{
    const BUCKET_COUNT: usize = 2048;
    const BUCKET_INDEX: usize = 123;
    let mut encoded = vec![0u8; BUCKET_COUNT * 8];
    let row = &mut encoded[BUCKET_INDEX * 8..BUCKET_INDEX * 8 + 8];
    row[..4].copy_from_slice(&3u32.to_le_bytes());
    row[4..].copy_from_slice(&4u32.to_le_bytes());
    let mut input = Cursor::new(encoded);
    let mut store = RecordGroupStore {
        shared: Arc::new(RecordGroupStatic {
            offset: 0,
            total_bytes: 0,
            section_header_bytes: 0,
            dictionary_bytes: 0,
            record_count: 10,
            has_qualities: false,
            codecs: RecordGroupCodecs::default(),
            groups: Vec::new(),
            hash_index_offset: 0,
            hash_buckets_offset: 0,
            hash_entries_offset: (BUCKET_COUNT * 8) as u64,
            hash_bucket_count: BUCKET_COUNT,
            hash_entry_count: 10,
            hash_entry_row_bytes: HASH_ENTRY_ROW_BYTES,
            hash_fingerprint_policy: HashFingerprintPolicy::Fp16,
            hash_index_present: true,
            ordinal_lengths: None,
            persisted_accounting: None,
        }),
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
        ordinal_lengths: None,
    };

    let bucket = store
        .load_hash_bucket(&mut input, BUCKET_INDEX)
        .expect("load sparse bucket row");
    assert_eq!(bucket.start, 3);
    assert_eq!(bucket.count, 4);
    assert!(store.buckets.is_none());
    assert_eq!(store.bucket_rows.len(), 1);

    input.set_position(0);
    let cached = store
        .load_hash_bucket(&mut input, BUCKET_INDEX)
        .expect("reuse sparse bucket row");
    assert_eq!(cached.start, bucket.start);
    assert_eq!(input.position(), 0);
}

#[test]
fn writer_rejects_ordinal_overflow_before_writing_a_group()
{
    let mut writer = RecordGroupWriter::new(CompressionTransform::None);
    writer.next_ordinal = u32::MAX;
    writer.pending.push(RecordGroupRecord {
        id: b"overflow".to_vec(),
        header: None,
        sequence: b"ACGT".to_vec(),
        qualities: None,
    });
    let mut output = Cursor::new(Vec::new());
    let error = writer
        .flush_group(&mut output)
        .expect_err("ordinal overflow should be rejected");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(output.into_inner().is_empty());
}

#[test]
fn writer_rejects_invalid_or_mixed_quality_records()
{
    let mut output = Cursor::new(Vec::new());
    let mut writer = RecordGroupWriter::new(CompressionTransform::None);
    let mismatch = writer
        .push(
            &mut output,
            RecordGroupRecord {
                id: b"mismatch".to_vec(),
                header: None,
                sequence: b"ACGT".to_vec(),
                qualities: Some(vec![30; 3]),
            },
        )
        .expect_err("mismatched quality length should fail");
    assert_eq!(mismatch.kind(), io::ErrorKind::InvalidInput);

    writer
        .push(
            &mut output,
            RecordGroupRecord {
                id: b"fasta".to_vec(),
                header: None,
                sequence: b"ACGT".to_vec(),
                qualities: None,
            },
        )
        .expect("first FASTA record");
    let mixed = writer
        .push(
            &mut output,
            RecordGroupRecord {
                id: b"fastq".to_vec(),
                header: None,
                sequence: b"ACGT".to_vec(),
                qualities: Some(vec![30; 4]),
            },
        )
        .expect_err("mixed FASTA/FASTQ records should fail");
    assert_eq!(mixed.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn fasta_output_streams_sequence_chunks_with_continuous_wrapping()
{
    const CHUNK_LEN: usize = 7;
    const LINE_LEN: usize = 8;

    let mut profile = RecordGroupCompressionProfile::fast_random();
    profile.group_target_bytes = usize::MAX;
    profile.record_slab_records = usize::MAX;
    profile.sequence_chunk_bytes = CHUNK_LEN;
    let mut writer = RecordGroupWriter::with_profile(
        profile,
        CompressionTransform::Pack2BitMasked,
    )
    .with_hash_index(false);
    let alphabet = b"ACGTNRY-acgtu";
    let long_sequence = (0..53)
        .map(|index| alphabet[index % alphabet.len()])
        .collect::<Vec<_>>();
    let records = [
        RecordGroupRecord {
            id: b"skip".to_vec(),
            sequence: b"AACGT".to_vec(),
            ..RecordGroupRecord::default()
        },
        RecordGroupRecord {
            id: b"long".to_vec(),
            header: Some(b"details".to_vec()),
            sequence: long_sequence.clone(),
            ..RecordGroupRecord::default()
        },
        RecordGroupRecord {
            id: b"empty".to_vec(),
            ..RecordGroupRecord::default()
        },
        RecordGroupRecord {
            id: b"exact".to_vec(),
            sequence: b"AACCGGTT".to_vec(),
            ..RecordGroupRecord::default()
        },
    ];
    let mut encoded = Cursor::new(Vec::new());
    for record in records {
        writer
            .push(&mut encoded, record)
            .expect("write FASTA record");
    }
    let section_offset = writer.finish(&mut encoded).expect("finish store");
    let mut input = CountingCursor::new(encoded.into_inner());
    let mut store =
        RecordGroupStore::from_reader(&mut input, section_offset)
            .expect("open FASTA streaming store");
    let touched_chunks = {
        let core = store
            .load_group_core(&mut input, 0)
            .expect("preload FASTA group core");
        assert!(core.sequence_chunks.len() > 2);
        let start = core.records[1].sequence_start;
        let end = core.records[3]
            .sequence_start
            .saturating_add(core.records[3].sequence_len);
        core.sequence_chunks
            .iter()
            .filter(|chunk| {
                chunk.uncompressed_start < end
                    && chunk
                        .uncompressed_start
                        .saturating_add(chunk.uncompressed_len)
                        > start
            })
            .count()
    };

    input.reset_counts();
    let mut wrapped = Vec::new();
    store
        .write_fasta_range(&mut input, &mut wrapped, 1, 4, LINE_LEN)
        .expect("stream wrapped FASTA range");
    let mut expected = b">long details\n".to_vec();
    for line in long_sequence.chunks(LINE_LEN) {
        expected.extend_from_slice(line);
        expected.push(b'\n');
    }
    expected.extend_from_slice(b">empty\n\n>exact\nAACCGGTT\n");
    assert_eq!(wrapped, expected);
    assert_eq!(input.read_calls, touched_chunks);
    assert_eq!(input.seek_calls, 1);

    input.reset_counts();
    let mut unwrapped = Vec::new();
    store
        .write_fasta_range(&mut input, &mut unwrapped, 1, 4, usize::MAX)
        .expect("stream unwrapped FASTA range");
    let mut expected = b">long details\n".to_vec();
    expected.extend_from_slice(&long_sequence);
    expected.extend_from_slice(b"\n>empty\n\n>exact\nAACCGGTT\n");
    assert_eq!(unwrapped, expected);
    assert_eq!(input.read_calls, touched_chunks);
    assert_eq!(input.seek_calls, 1);
}

#[test]
fn fasta_stream_rejects_zero_line_length_before_writing()
{
    let mut writer = RecordGroupWriter::new(CompressionTransform::None)
        .with_hash_index(false);
    let mut encoded = Cursor::new(Vec::new());
    writer
        .push(
            &mut encoded,
            RecordGroupRecord {
                id: b"record".to_vec(),
                sequence: b"ACGT".to_vec(),
                ..RecordGroupRecord::default()
            },
        )
        .expect("write FASTA record");
    let section_offset = writer.finish(&mut encoded).expect("finish store");
    encoded.set_position(0);
    let mut store =
        RecordGroupStore::from_reader(&mut encoded, section_offset)
            .expect("open FASTA store");
    let mut output = Vec::new();
    let error = store
        .write_fasta_range(&mut encoded, &mut output, 0, 1, 0)
        .expect_err("zero line length must fail");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(output.is_empty());
}

#[test]
fn fasta_stream_supports_raw_and_zstd_sequence_frames()
{
    let cases = [
        (
            CompressionConfig::new()
                .with_compression_type(CompressionType::NONE),
            CompressionTransform::None,
        ),
        (
            CompressionConfig::new()
                .with_compression_type(CompressionType::ZSTD)
                .with_compression_level(1),
            CompressionTransform::Pack2BitMasked,
        ),
    ];
    let sequence = b"ACGTUNRY-acgtACGTUNRY-acgtACG";
    for (sequence_codec, transform) in cases {
        let mut profile = RecordGroupCompressionProfile::fast_random();
        profile.group_target_bytes = usize::MAX;
        profile.sequence_chunk_bytes = 7;
        profile.sequences = sequence_codec;
        let mut writer =
            RecordGroupWriter::with_profile(profile, transform)
                .with_hash_index(false);
        let mut encoded = Cursor::new(Vec::new());
        writer
            .push(
                &mut encoded,
                RecordGroupRecord {
                    id: b"codec".to_vec(),
                    sequence: sequence.to_vec(),
                    ..RecordGroupRecord::default()
                },
            )
            .expect("write codec fixture");
        let section_offset =
            writer.finish(&mut encoded).expect("finish codec fixture");
        encoded.set_position(0);
        let mut store =
            RecordGroupStore::from_reader(&mut encoded, section_offset)
                .expect("open codec fixture");
        let mut fasta = Vec::new();
        store
            .write_fasta_range(&mut encoded, &mut fasta, 0, 1, usize::MAX)
            .expect("stream codec fixture");
        let mut expected = b">codec\n".to_vec();
        expected.extend_from_slice(sequence);
        expected.push(b'\n');
        assert_eq!(fasta, expected);
    }
}

#[test]
fn hash_scatter_preserves_order_and_packs_ordinal_gaps()
{
    fn expected_hash_index(hashes: &[u64]) -> Vec<u8>
    {
        let bucket_count = (hashes.len() as u64)
            .div_ceil(HASH_BUCKET_TARGET)
            .next_power_of_two()
            .max(1) as usize;
        let mut by_bucket: Vec<Vec<HashEntry>> =
            vec![Vec::new(); bucket_count];
        for (ordinal, hash) in hashes.iter().copied().enumerate() {
            let bucket = (hash % bucket_count as u64) as usize;
            by_bucket[bucket].push(HashEntry {
                fingerprint: u32::from((hash >> 48) as u16),
                ordinal: ordinal as u32,
            });
        }
        let mut buckets = Vec::with_capacity(bucket_count);
        let mut entries = Vec::new();
        for bucket_entries in by_bucket {
            buckets.push(HashBucket {
                start: entries.len() as u32,
                count: bucket_entries.len() as u32,
            });
            entries.extend(bucket_entries);
        }
        let mut output = Vec::new();
        let (magic, width) = match hashes.len() {
            0 | 64 => (b"SFHI", 4),
            513 => (b"SFH1", 1),
            601 => (b"SFH2", 2),
            65_537 => (b"SFH3", 3),
            _ => unreachable!(),
        };
        output.extend_from_slice(magic);
        output.extend_from_slice(&(buckets.len() as u32).to_le_bytes());
        output.extend_from_slice(&(entries.len() as u64).to_le_bytes());
        for bucket in &buckets {
            output.extend_from_slice(&bucket.start.to_le_bytes());
            output.extend_from_slice(&bucket.count.to_le_bytes());
        }
        for bucket in buckets {
            let mut previous = 0;
            let start = bucket.start as usize;
            for entry in &entries[start..start + bucket.count as usize] {
                output.extend_from_slice(
                    &(entry.fingerprint as u16).to_le_bytes(),
                );
                let value = if width == 4 {
                    entry.ordinal
                } else {
                    entry.ordinal - previous
                };
                output.extend_from_slice(&value.to_le_bytes()[..width]);
                previous = entry.ordinal;
            }
        }
        output
    }

    assert_eq!(size_of::<HashBuildRecord>(), 6);
    assert_eq!(size_of::<HashEntryV5Row>(), 6);

    let cases = [
        Vec::new(),
        (0..64u32)
            .map(|ordinal| xxh3_64(format!("same-{ordinal}").as_bytes()))
            .collect(),
        (0..513u32)
            .map(|ordinal| xxh3_64(format!("multi-{ordinal}").as_bytes()))
            .collect(),
        // The final record starts a new bucket with a large first gap.
        (0..601).map(|i| u64::from(i == 600)).collect(),
        (0..65_537).map(|i| u64::from(i == 65_536)).collect(),
    ];
    for hashes in cases {
        let expected = expected_hash_index(&hashes);
        let mut writer = RecordGroupWriter::new(CompressionTransform::None);
        writer.hash_records = hashes
            .iter()
            .copied()
            .map(encode_hash_build_record)
            .collect();
        assert_eq!(
            writer.hash_records.len() * size_of::<HashBuildRecord>(),
            hashes.len() * 6,
        );
        let mut actual = Vec::new();
        writer
            .write_hash_index(&mut actual)
            .expect("stable hash scatter");
        assert_eq!(actual, expected);
    }
}

#[test]
fn buffered_id_metadata_keeps_absolute_chunk_offsets()
{
    let mut profile = RecordGroupCompressionProfile::balanced();
    profile.sequence_chunk_bytes = 128;
    profile.random_access_layout =
        RecordGroupRandomAccessLayout::ByteChunks;
    let mut writer = RecordGroupWriter::with_profile(
        profile,
        CompressionTransform::None,
    );
    let mut output = Cursor::new(vec![0; 321]);
    output.seek(SeekFrom::End(0)).unwrap();
    let mut state = 5331u32;
    let header = (0..32_768)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            b'!' + (state % 90) as u8
        })
        .collect();
    let sequence: Vec<_> =
        (0..512 * 1024).map(|i| b"ACGTN"[i % 5]).collect();
    writer
        .push(
            &mut output,
            RecordGroupRecord {
                id: b"check".to_vec(),
                header: Some(header),
                sequence: sequence.clone(),
                qualities: None,
            },
        )
        .unwrap();
    let section = writer.finish(&mut output).unwrap();
    let mut input = CountingCursor::new(output.into_inner());
    let mut store =
        RecordGroupStore::from_reader(&mut input, section).unwrap();
    let g = &store.groups[0];
    let prefix = g.sequence_payload_offset() - g.payload_offset;
    assert!((8193..=65536).contains(&prefix));
    assert!(g.sequence_chunk_count > 1);
    input.fail_next_read();
    assert!(store.id_by_ordinal(&mut input, 0).is_err());
    assert!(store.id_sequence_cache.is_empty());
    input.reset_counts();
    assert_eq!(store.id_by_ordinal(&mut input, 0).unwrap(), "check");
    assert_eq!((input.read_calls, input.bytes_read), (1, prefix as usize));
    let boundary = store.id_sequence_cache.back().unwrap().sequence_chunks
        [1]
    .uncompressed_start;
    let (start, end) = (boundary - 10, boundary + 10);
    assert_eq!(
        store
            .sequence_windows_by_ids(&mut input, &[("check", start, end)])
            .unwrap(),
        vec![Some(sequence[start as usize..end as usize].to_vec())]
    );
}

#[test]
fn compact_index_keeps_first_duplicate_in_sparse_and_dense_lookups()
{
    let mut writer = RecordGroupWriter::new(CompressionTransform::None);
    let mut output = Cursor::new(Vec::new());
    let names = (0..1024)
        .map(|i| {
            if i == 0 || i == 999 {
                "duplicate".to_owned()
            } else {
                format!("read-{i}")
            }
        })
        .collect::<Vec<_>>();
    for name in &names {
        writer
            .push(
                &mut output,
                RecordGroupRecord {
                    id: name.as_bytes().to_vec(),
                    sequence: vec![b'C'],
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let offset = writer.finish(&mut output).unwrap();
    let mut store =
        RecordGroupStore::from_reader(&mut output, offset).unwrap();
    assert!(store.hash_entry_row_bytes < HASH_ENTRY_ROW_BYTES);
    assert_eq!(
        store.lookup_ordinal(&mut output, "duplicate").unwrap(),
        Some(0)
    );
    let mut queries = names.iter().map(String::as_str).collect::<Vec<_>>();
    queries.push("absent");
    let found = store.lookup_ordinals(&mut output, &queries).unwrap();
    assert!(store.full_hash_entries.is_some());
    assert_eq!(found[0], Some(0));
    assert_eq!(found[998], Some(998));
    assert_eq!(found[999], Some(0));
    assert_eq!(found[1024], None);
}

#[test]
fn fasta_fragments_preserve_global_line_breaks_and_header()
{
    let mut profile = RecordGroupCompressionProfile::fast_random();
    profile.group_target_bytes = usize::MAX;
    profile.sequence_chunk_bytes = 257;
    let mut writer = RecordGroupWriter::with_profile(
        profile,
        CompressionTransform::Pack2BitMasked,
    );
    let mut input = Cursor::new(Vec::new());
    let sequence = b"NacgT".repeat(192);
    for (id, bases) in [
        (b"skip".as_slice(), b"A".as_slice()),
        (b"fragment", sequence.as_slice()),
        (b"empty", b""),
    ] {
        writer
            .push(
                &mut input,
                RecordGroupRecord {
                    id: id.to_vec(),
                    header: Some(b"description".to_vec()),
                    sequence: bases.to_vec(),
                    ..RecordGroupRecord::default()
                },
            )
            .unwrap();
    }
    let section = writer.finish(&mut input).unwrap();
    let mut store =
        RecordGroupStore::from_reader(&mut input, section).unwrap();
    for width in [1, 37, 80, usize::MAX] {
        let mut expected = b">fragment description\n".to_vec();
        for line in sequence.chunks(width) {
            expected.extend_from_slice(line);
            expected.push(b'\n');
        }
        expected.extend_from_slice(b">empty description\n\n");
        let mut output = Vec::new();
        let boundaries = [0, 1, 80, 80, 255, 259, 800, 959, 960];
        for pair in boundaries.windows(2) {
            store
                .write_fasta_record_fragment(
                    &mut input,
                    &mut output,
                    1,
                    pair[0]..pair[1],
                    width,
                )
                .unwrap();
        }
        store
            .write_fasta_record_fragment(
                &mut input,
                &mut output,
                2,
                0..0,
                width,
            )
            .unwrap();
        assert_eq!(output, expected);
    }
    for (ordinal, bases, width) in
        [(1, 0..961, 80), (3, 0..1, 80), (1, 0..1, 0)]
    {
        let mut output = Vec::new();
        let error = store
            .write_fasta_record_fragment(
                &mut input,
                &mut output,
                ordinal,
                bases,
                width,
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(output.is_empty());
    }
}

#[test]
fn chunk_table_offsets_span_multiple_reads()
{
    let count = 513;
    let mut bytes = vec![0; 13];
    for _ in 0..count {
        bytes.extend_from_slice(&17u32.to_le_bytes());
        bytes.extend_from_slice(&5u32.to_le_bytes());
    }
    let mut short = Cursor::new(&bytes[..bytes.len() - 1]);
    short.set_position(13);
    assert_eq!(
        read_chunk_table(&mut short, count, u64::MAX).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    let mut input = CountingCursor::new(bytes);
    input.inner.set_position(13);
    let table = read_chunk_table(&mut input, count, u64::MAX).unwrap();
    let payload_start = 13 + (count * 8) as u64;
    assert_eq!(input.inner.position(), payload_start);
    assert!(input.read_calls < count);
    for (i, chunk) in table.iter().enumerate() {
        assert_eq!(chunk.uncompressed_start, i as u32 * 17);
        assert_eq!(chunk.payload_offset, payload_start + i as u64 * 5);
    }
}
