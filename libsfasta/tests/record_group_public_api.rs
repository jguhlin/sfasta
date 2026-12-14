use std::{
    fs,
    io::Cursor,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use libsfasta::prelude::*;

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
struct ExpectedRecord
{
    id: String,
    header: Vec<u8>,
    sequence: Vec<u8>,
}

struct RecordGroupFixture
{
    path: PathBuf,
    records: Vec<ExpectedRecord>,
}

impl RecordGroupFixture
{
    fn new() -> Self
    {
        let mut fasta = Vec::new();
        let mut records = Vec::new();
        let alphabet = b"ACGTNacgtuURYSWKMBDHV";

        for ordinal in 0..18usize {
            let id = format!("seq_{ordinal:02}");
            let header =
                format!("record {ordinal} boundary fixture").into_bytes();
            let sequence_len = 91 + ((ordinal * 11) % 37);
            let sequence = (0..sequence_len)
                .map(|offset| {
                    alphabet[(ordinal * 3 + offset * 2) % alphabet.len()]
                })
                .collect::<Vec<_>>();

            fasta.extend_from_slice(b">");
            fasta.extend_from_slice(id.as_bytes());
            fasta.push(b' ');
            fasta.extend_from_slice(&header);
            fasta.push(b'\n');
            fasta.extend_from_slice(&sequence);
            fasta.push(b'\n');

            records.push(ExpectedRecord {
                id,
                header,
                sequence,
            });
        }

        let mut profile = CompressionProfile::preset_default();
        profile.record_groups.group_target_bytes = 260;
        profile.record_groups.sequence_chunk_bytes = 24;
        profile.record_groups.protein_sequence_chunk_bytes = 24;
        profile.record_groups.protein_dict_sequence_chunk_bytes = 24;
        profile.record_groups.random_access_layout =
            RecordGroupRandomAccessLayout::ByteChunks;

        let mut converter = Converter::default();
        converter
            .with_threads(1)
            .with_compression_profile(profile)
            .with_index();
        let output = converter.convert(
            &mut Cursor::new(fasta),
            Box::new(Cursor::new(Vec::new())),
        );

        let nonce = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before Unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "sfasta-record-group-public-api-{}-{now}-{nonce}.sfasta",
            std::process::id()
        ));
        fs::write(&path, output.into_inner())
            .expect("write record-group fixture");

        let stats = inspect_sfasta_file(&path).expect("inspect fixture");
        let record_groups = stats
            .record_groups
            .expect("fixture should use record-group storage");
        assert!(
            record_groups.groups >= 4,
            "fixture must span several record groups, got {}",
            record_groups.groups
        );

        Self { path, records }
    }
}

impl Drop for RecordGroupFixture
{
    fn drop(&mut self)
    {
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Debug)]
struct ExpectedFastqRecord
{
    id: String,
    header: Vec<u8>,
    sequence: Vec<u8>,
    scores: Vec<u8>,
}

struct RecordGroupFastqFixture
{
    path: PathBuf,
    records: Vec<ExpectedFastqRecord>,
}

impl RecordGroupFastqFixture
{
    fn new() -> Self
    {
        let mut fastq = Vec::new();
        let mut records = Vec::new();
        let alphabet = b"ACGTN";

        for ordinal in 0..16usize {
            let id = format!("read_{ordinal:02}");
            let header = format!("instrument lane {ordinal}").into_bytes();
            let sequence_len = 73 + ((ordinal * 7) % 29);
            let sequence = (0..sequence_len)
                .map(|offset| {
                    alphabet[(ordinal * 2 + offset * 3) % alphabet.len()]
                })
                .collect::<Vec<_>>();
            let scores = (0..sequence_len)
                .map(|offset| b'!' + ((ordinal + offset) % 40) as u8)
                .collect::<Vec<_>>();

            fastq.extend_from_slice(b"@");
            fastq.extend_from_slice(id.as_bytes());
            fastq.push(b' ');
            fastq.extend_from_slice(&header);
            fastq.push(b'\n');
            fastq.extend_from_slice(&sequence);
            fastq.extend_from_slice(b"\n+\n");
            fastq.extend_from_slice(&scores);
            fastq.push(b'\n');

            records.push(ExpectedFastqRecord {
                id,
                header,
                sequence,
                scores,
            });
        }

        let mut profile = CompressionProfile::preset_default();
        profile.record_groups.group_target_bytes = 220;
        profile.record_groups.sequence_chunk_bytes = 19;
        profile.record_groups.protein_sequence_chunk_bytes = 19;
        profile.record_groups.protein_dict_sequence_chunk_bytes = 19;
        profile.record_groups.quality_chunk_bytes = 17;
        profile.record_groups.random_access_layout =
            RecordGroupRandomAccessLayout::ByteChunks;

        let mut converter = Converter::default();
        converter
            .with_threads(1)
            .with_compression_profile(profile)
            .with_index();
        let output = converter.convert(
            &mut Cursor::new(fastq),
            Box::new(Cursor::new(Vec::new())),
        );

        let nonce = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before Unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "sfasta-record-group-fastq-public-api-{}-{now}-{nonce}.sfasta",
            std::process::id()
        ));
        fs::write(&path, output.into_inner())
            .expect("write record-group FASTQ fixture");

        Self { path, records }
    }
}

impl Drop for RecordGroupFastqFixture
{
    fn drop(&mut self)
    {
        let _ = fs::remove_file(&self.path);
    }
}

fn expected_slice(
    records: &[ExpectedRecord],
    ordinal: u32,
    start: u32,
    end: u32,
) -> Option<Vec<u8>>
{
    let record = records.get(ordinal as usize)?;
    let len = record.sequence.len();
    let start = (start as usize).min(len);
    let end = (end as usize).min(len).max(start);
    Some(record.sequence[start..end].to_vec())
}

fn expected_kmers(
    records: &[ExpectedRecord],
    request: &OrdinalKmerGroupRequest,
) -> Vec<Option<Vec<u8>>>
{
    let Some(record) = records.get(request.ordinal as usize) else {
        return vec![None; request.starts.len()];
    };
    if request.k == 0 {
        return vec![Some(Vec::new()); request.starts.len()];
    }

    request
        .starts
        .iter()
        .map(|&start| {
            let end = start.checked_add(request.k)?;
            if end as usize > record.sequence.len() {
                return None;
            }
            Some(record.sequence[start as usize..end as usize].to_vec())
        })
        .collect()
}

fn assert_record_matches(actual: &Sequence, expected: &ExpectedRecord)
{
    assert_eq!(actual.id.as_deref(), Some(expected.id.as_bytes()));
    assert_eq!(actual.header.as_deref(), Some(expected.header.as_slice()));
    assert_eq!(
        actual.sequence.as_deref(),
        Some(expected.sequence.as_slice())
    );
}

fn assert_fastq_record_matches(
    actual: &Sequence,
    expected: &ExpectedFastqRecord,
)
{
    assert_eq!(actual.id.as_deref(), Some(expected.id.as_bytes()));
    assert_eq!(actual.header.as_deref(), Some(expected.header.as_slice()));
    assert_eq!(
        actual.sequence.as_deref(),
        Some(expected.sequence.as_slice())
    );
    assert_eq!(actual.scores.as_deref(), Some(expected.scores.as_slice()));
    assert_eq!(actual.offset, 0);
}

#[test]
fn record_group_sequences_iterator_is_complete_and_ordered()
{
    let fixture = RecordGroupFixture::new();
    let sfasta = SfastaParser::open(&fixture.path).expect("open fixture");
    let actual = Sequences::new(sfasta).with_header().collect::<Vec<_>>();

    assert_eq!(actual.len(), fixture.records.len());
    for (actual, expected) in actual.iter().zip(&fixture.records) {
        assert_record_matches(actual, expected);
    }
}

#[test]
fn record_group_sequences_iterator_decodes_only_requested_fastq_lanes()
{
    let fixture = RecordGroupFastqFixture::new();

    let sfasta = SfastaParser::open(&fixture.path).expect("open fixture");
    let default = Sequences::new(sfasta).collect::<Vec<_>>();
    assert_eq!(default.len(), fixture.records.len());
    for (actual, expected) in default.iter().zip(&fixture.records) {
        assert_eq!(actual.id.as_deref(), Some(expected.id.as_bytes()));
        assert_eq!(actual.header, None);
        assert_eq!(
            actual.sequence.as_deref(),
            Some(expected.sequence.as_slice())
        );
        assert_eq!(actual.scores, None);
    }

    let sfasta = SfastaParser::open(&fixture.path).expect("reopen fixture");
    let full = Sequences::new(sfasta)
        .with_header()
        .with_scores()
        .collect::<Vec<_>>();
    for (actual, expected) in full.iter().zip(&fixture.records) {
        assert_eq!(actual.id.as_deref(), Some(expected.id.as_bytes()));
        assert_eq!(actual.header.as_deref(), Some(expected.header.as_slice()));
        assert_eq!(
            actual.sequence.as_deref(),
            Some(expected.sequence.as_slice())
        );
        assert_eq!(actual.scores.as_deref(), Some(expected.scores.as_slice()));
    }

    let sfasta = SfastaParser::open(&fixture.path).expect("reopen fixture");
    let sequences_only =
        Sequences::new(sfasta).without_ids().collect::<Vec<_>>();
    for (actual, expected) in sequences_only.iter().zip(&fixture.records) {
        assert_eq!(actual.id, None);
        assert_eq!(actual.header, None);
        assert_eq!(
            actual.sequence.as_deref(),
            Some(expected.sequence.as_slice())
        );
        assert_eq!(actual.scores, None);
    }

    let sfasta = SfastaParser::open(&fixture.path).expect("reopen fixture");
    let metadata_only = Sequences::new(sfasta)
        .without_ids()
        .without_sequences()
        .with_header()
        .with_scores()
        .collect::<Vec<_>>();
    for (actual, expected) in metadata_only.iter().zip(&fixture.records) {
        assert_eq!(actual.id, None);
        assert_eq!(actual.header.as_deref(), Some(expected.header.as_slice()));
        assert_eq!(actual.sequence, None);
        assert_eq!(actual.scores.as_deref(), Some(expected.scores.as_slice()));
    }

    let sfasta = SfastaParser::open(&fixture.path).expect("reopen fixture");
    let empty = Sequences::new(sfasta)
        .without_ids()
        .without_sequences()
        .collect::<Vec<_>>();
    assert_eq!(empty.len(), fixture.records.len());
    assert!(empty.iter().all(|sequence| {
        sequence.id.is_none()
            && sequence.header.is_none()
            && sequence.sequence.is_none()
            && sequence.scores.is_none()
    }));
}

#[test]
fn record_group_sequences_random_iterator_visits_each_record_once()
{
    let fixture = RecordGroupFixture::new();
    let sfasta = SfastaParser::open(&fixture.path).expect("open fixture");
    let mut sequences = Sequences::new(sfasta).with_header().with_seed(8675309);
    sequences.set_mode(SeqMode::Random);
    let mut actual = sequences.collect::<Vec<_>>();

    assert_eq!(actual.len(), fixture.records.len());
    actual.sort_by(|left, right| left.id.cmp(&right.id));
    for (actual, expected) in actual.iter().zip(&fixture.records) {
        assert_record_matches(actual, expected);
    }
}

#[test]
fn record_group_sequence_bytes_by_ids_preserve_duplicates_missing_and_order()
{
    let fixture = RecordGroupFixture::new();
    let ids = [
        fixture.records[17].id.as_str(),
        fixture.records[2].id.as_str(),
        "definitely_missing",
        fixture.records[11].id.as_str(),
        fixture.records[2].id.as_str(),
        fixture.records[0].id.as_str(),
    ];
    let expected = [Some(17usize), Some(2), None, Some(11), Some(2), Some(0)]
        .into_iter()
        .map(|ordinal| {
            ordinal.map(|ordinal| fixture.records[ordinal].sequence.clone())
        })
        .collect::<Vec<_>>();

    let mut sfasta = SfastaParser::open(&fixture.path).expect("open fixture");
    let actual = sfasta
        .get_sequence_bytes_by_ids(&ids)
        .expect("batch sequence bytes by ID");

    assert_eq!(actual, expected);
}

#[test]
fn record_group_parallel_candidate_batches_match_sync_for_bytes_and_slices()
{
    let fixture = RecordGroupFixture::new();
    let ids = (0..65usize)
        .map(|query_idx| {
            if query_idx % 13 == 4 {
                "definitely_missing".to_string()
            } else {
                fixture.records[(query_idx * 7) % fixture.records.len()]
                    .id
                    .clone()
            }
        })
        .collect::<Vec<_>>();
    let borrowed = ids.iter().map(String::as_str).collect::<Vec<_>>();

    let mut sfasta = SfastaParser::open(&fixture.path).expect("open fixture");
    let expected_bytes = sfasta
        .get_sequence_bytes_by_ids(&borrowed)
        .expect("sync byte batch");
    for async_mode in [false, true] {
        let actual = SfastaParser::get_sequence_bytes_by_ids_parallel(
            &fixture.path,
            &ids,
            4,
            async_mode,
        )
        .expect("parallel candidate byte batch");
        assert_eq!(actual, expected_bytes);
    }

    let slices = ids
        .iter()
        .enumerate()
        .map(|(query_idx, id)| SequenceSliceRequest {
            id,
            start: (query_idx % 31) as u32,
            end: (45 + query_idx % 47) as u32,
        })
        .collect::<Vec<_>>();
    let expected_slices = sfasta
        .get_sequence_slices_by_ids(&slices)
        .expect("sync slice batch");
    for async_mode in [false, true] {
        let actual = SfastaParser::get_sequence_slices_by_ids_parallel(
            &fixture.path,
            &slices,
            4,
            async_mode,
        )
        .expect("parallel candidate slice batch");
        assert_eq!(actual, expected_slices);
    }
}

#[test]
fn record_group_full_sequences_by_ids_preserve_duplicates_missing_and_order()
{
    let fixture = RecordGroupFixture::new();
    let ids = [
        fixture.records[14].id.as_str(),
        "definitely_missing",
        fixture.records[3].id.as_str(),
        fixture.records[14].id.as_str(),
        fixture.records[0].id.as_str(),
        fixture.records[9].id.as_str(),
    ];
    let expected = [Some(14usize), None, Some(3), Some(14), Some(0), Some(9)];

    let mut sfasta = SfastaParser::open(&fixture.path).expect("open fixture");
    let actual = sfasta
        .get_sequence_by_ids(&ids)
        .expect("batch full sequences by ID");

    assert_eq!(actual.len(), expected.len());
    for (actual, expected_ordinal) in actual.iter().zip(expected) {
        match (actual, expected_ordinal) {
            (Some(actual), Some(ordinal)) => {
                assert_record_matches(actual, &fixture.records[ordinal]);
                assert_eq!(actual.scores, None);
                assert_eq!(actual.offset, 0);
            }
            (None, None) => {}
            _ => panic!("record presence did not match the ID query"),
        }
    }
}

#[test]
fn record_group_full_ordinal_and_id_batches_include_fastq_scores()
{
    let fixture = RecordGroupFastqFixture::new();
    let ordinals = [11, 0, 11, u32::MAX, 4, 15, 2];
    let expected = [
        Some(11usize),
        Some(0),
        Some(11),
        None,
        Some(4),
        Some(15),
        Some(2),
    ];

    let mut sfasta = SfastaParser::open(&fixture.path).expect("open fixture");
    let actual = sfasta
        .get_sequence_by_ordinals(&ordinals)
        .expect("batch full sequences by ordinal");
    assert_eq!(actual.len(), expected.len());
    for (actual, expected_ordinal) in actual.iter().zip(expected) {
        match (actual, expected_ordinal) {
            (Some(actual), Some(ordinal)) => {
                assert_fastq_record_matches(actual, &fixture.records[ordinal]);
            }
            (None, None) => {}
            _ => panic!("record presence did not match the ordinal query"),
        }
    }
    assert!(
        sfasta
            .get_sequence_by_ordinals(&[])
            .expect("empty ordinal batch")
            .is_empty()
    );

    let ids = (0..64usize)
        .map(|query_idx| {
            fixture.records[(query_idx * 7) % fixture.records.len()]
                .id
                .clone()
        })
        .collect::<Vec<_>>();
    let borrowed = ids.iter().map(String::as_str).collect::<Vec<_>>();
    let sync = sfasta
        .get_sequence_by_ids(&borrowed)
        .expect("sync full FASTQ ID batch");
    for (query_idx, sequence) in sync.iter().enumerate() {
        let ordinal = (query_idx * 7) % fixture.records.len();
        assert_fastq_record_matches(
            sequence.as_ref().expect("known FASTQ ID"),
            &fixture.records[ordinal],
        );
    }
    let parallel = SfastaParser::get_sequence_by_ids_parallel(
        &fixture.path,
        &ids,
        4,
        false,
    )
    .expect("parallel full FASTQ ID batch");
    assert_eq!(parallel, sync);
}

#[test]
fn record_group_parallel_full_id_batches_are_correct_at_threshold_boundaries()
{
    const SHUFFLED_ORDINALS: [usize; 18] =
        [13, 1, 17, 4, 9, 0, 15, 6, 11, 3, 8, 16, 2, 14, 5, 10, 7, 12];

    let fixture = RecordGroupFixture::new();
    let mut sfasta = SfastaParser::open(&fixture.path).expect("open fixture");

    for batch_size in [63usize, 64, 65] {
        let ids = (0..batch_size)
            .map(|query_idx| {
                if query_idx % 11 == 5 {
                    "definitely_missing".to_string()
                } else {
                    let ordinal =
                        SHUFFLED_ORDINALS[query_idx % SHUFFLED_ORDINALS.len()];
                    fixture.records[ordinal].id.clone()
                }
            })
            .collect::<Vec<_>>();
        let borrowed = ids.iter().map(String::as_str).collect::<Vec<_>>();

        let expected = sfasta
            .get_sequence_by_ids(&borrowed)
            .expect("native full-ID batch");
        for (id, sequence) in ids.iter().zip(&expected) {
            if id == "definitely_missing" {
                assert!(
                    sequence.is_none(),
                    "missing ID resolved in size {batch_size}"
                );
            } else {
                let expected_record = fixture
                    .records
                    .iter()
                    .find(|record| record.id == *id)
                    .expect("valid fixture ID");
                assert_record_matches(
                    sequence.as_ref().expect("valid ID was not resolved"),
                    expected_record,
                );
            }
        }

        let parallel = SfastaParser::get_sequence_by_ids_parallel(
            &fixture.path,
            &ids,
            4,
            false,
        )
        .expect("parallel full-ID batch");
        assert_eq!(
            parallel, expected,
            "parallel/native mismatch for batch size {batch_size}"
        );

        let parallel_async = SfastaParser::get_sequence_by_ids_parallel(
            &fixture.path,
            &ids,
            4,
            true,
        )
        .expect("parallel full-ID batch with async flag");
        assert_eq!(
            parallel_async, expected,
            "async-flag/native mismatch for batch size {batch_size}"
        );
    }
}

#[test]
fn record_group_parallel_id_slices_match_sync_across_groups_and_chunks()
{
    let fixture = RecordGroupFixture::new();
    let requests = [
        SequenceSliceRequest {
            id: &fixture.records[13].id,
            start: 7,
            end: 81,
        },
        SequenceSliceRequest {
            id: &fixture.records[1].id,
            start: 21,
            end: 74,
        },
        SequenceSliceRequest {
            id: "definitely_missing",
            start: 0,
            end: 25,
        },
        SequenceSliceRequest {
            id: &fixture.records[5].id,
            start: 0,
            end: u32::MAX,
        },
        SequenceSliceRequest {
            id: &fixture.records[13].id,
            start: 48,
            end: 52,
        },
    ];
    let expected = vec![
        expected_slice(&fixture.records, 13, 7, 81),
        expected_slice(&fixture.records, 1, 21, 74),
        None,
        expected_slice(&fixture.records, 5, 0, u32::MAX),
        expected_slice(&fixture.records, 13, 48, 52),
    ];

    let mut sfasta = SfastaParser::open(&fixture.path).expect("open fixture");
    let sync = sfasta
        .get_sequence_slices_by_ids(&requests)
        .expect("sync ID slices");
    assert_eq!(sync, expected);

    let parallel = SfastaParser::get_sequence_slices_by_ids_parallel(
        &fixture.path,
        &requests,
        4,
        false,
    )
    .expect("parallel sync-mode ID slices");
    assert_eq!(parallel, expected);

    let parallel_async = SfastaParser::get_sequence_slices_by_ids_parallel(
        &fixture.path,
        &requests,
        4,
        true,
    )
    .expect("parallel async-mode ID slices");
    assert_eq!(parallel_async, expected);
}

#[test]
fn record_group_ordinal_slices_cover_cross_group_chunk_and_range_edges()
{
    let fixture = RecordGroupFixture::new();
    let requests = [
        OrdinalSequenceSliceRequest {
            ordinal: 17,
            start: 19,
            end: 86,
        },
        OrdinalSequenceSliceRequest {
            ordinal: 0,
            start: 20,
            end: 77,
        },
        OrdinalSequenceSliceRequest {
            ordinal: 7,
            start: 40,
            end: 500,
        },
        OrdinalSequenceSliceRequest {
            ordinal: 2,
            start: 75,
            end: 26,
        },
        OrdinalSequenceSliceRequest {
            ordinal: 999,
            start: 0,
            end: 20,
        },
        OrdinalSequenceSliceRequest {
            ordinal: 17,
            start: 0,
            end: 60,
        },
    ];
    let expected = requests
        .iter()
        .map(|request| {
            expected_slice(
                &fixture.records,
                request.ordinal,
                request.start,
                request.end,
            )
        })
        .collect::<Vec<_>>();

    let mut sfasta = SfastaParser::open(&fixture.path).expect("open fixture");
    let sync = sfasta
        .get_sequence_slices_by_ordinals(&requests)
        .expect("sync ordinal slices");
    assert_eq!(sync, expected);

    let parallel = SfastaParser::get_sequence_slices_by_ordinals_parallel(
        &fixture.path,
        &requests,
        4,
    )
    .expect("parallel ordinal slices");
    assert_eq!(parallel, expected);
}

#[test]
fn fixed_ordinal_windows_are_contiguous_padded_and_ordered()
{
    let fixture = RecordGroupFixture::new();
    let window_len = 8u32;
    let requests = vec![
        (7, 5),
        (0, fixture.records[0].sequence.len() as u32 - window_len),
        (7, 5),
        (1, fixture.records[1].sequence.len() as u32 - window_len + 1),
        (999, 0),
        (2, u32::MAX),
    ];
    let mut expected_bytes = vec![b'?'; requests.len() * window_len as usize];
    let mut expected_valid = vec![false; requests.len()];
    for (query_idx, &(ordinal, start)) in requests.iter().enumerate() {
        let Some(record) = fixture.records.get(ordinal as usize) else {
            continue;
        };
        let Some(end) = start.checked_add(window_len) else {
            continue;
        };
        if end as usize > record.sequence.len() {
            continue;
        }
        let row_start = query_idx * window_len as usize;
        expected_bytes[row_start..row_start + window_len as usize]
            .copy_from_slice(&record.sequence[start as usize..end as usize]);
        expected_valid[query_idx] = true;
    }

    let mut sfasta = SfastaParser::open(&fixture.path).expect("open fixture");
    let batch = sfasta
        .get_fixed_sequence_windows_by_ordinals(&requests, window_len, b'?')
        .expect("fixed ordinal windows");
    assert_eq!(batch.window_len, window_len);
    assert_eq!(batch.len(), requests.len());
    assert!(!batch.is_empty());
    assert_eq!(batch.bytes, expected_bytes);
    assert_eq!(batch.valid, expected_valid);
    assert_eq!(
        &batch.bytes[..window_len as usize],
        &batch.bytes[2 * window_len as usize..3 * window_len as usize],
        "duplicate requests must preserve duplicate rows"
    );

    let physical = sfasta
        .get_fixed_sequence_windows_by_ordinals_physical(
            &requests, window_len, b'?',
        )
        .expect("physical fixed ordinal windows");
    let mut expected_physical_to_input =
        (0..requests.len()).collect::<Vec<_>>();
    expected_physical_to_input.sort_unstable_by_key(|&input_row| {
        let (ordinal, start) = requests[input_row];
        (ordinal, start, input_row)
    });
    assert_eq!(physical.window_len, window_len);
    assert_eq!(physical.len(), requests.len());
    assert!(!physical.is_empty());
    assert_eq!(physical.physical_to_input, expected_physical_to_input);

    let row_len = window_len as usize;
    let mut reconstructed_bytes = vec![0; physical.bytes.len()];
    let mut reconstructed_valid = vec![false; physical.valid.len()];
    for (physical_row, &input_row) in
        physical.physical_to_input.iter().enumerate()
    {
        reconstructed_bytes[input_row * row_len..(input_row + 1) * row_len]
            .copy_from_slice(
                &physical.bytes
                    [physical_row * row_len..(physical_row + 1) * row_len],
            );
        reconstructed_valid[input_row] = physical.valid[physical_row];
    }
    assert_eq!(reconstructed_bytes, batch.bytes);
    assert_eq!(reconstructed_valid, batch.valid);

    let sequence_len = fixture.records[0].sequence.len() as u32;
    let empty = sfasta
        .get_fixed_sequence_windows_by_ordinals(
            &[(0, sequence_len), (0, sequence_len + 1), (999, 0)],
            0,
            b'N',
        )
        .expect("zero-width fixed windows");
    assert!(empty.bytes.is_empty());
    assert_eq!(empty.valid, vec![true, false, false]);
}

#[test]
fn semantic_dna_batches_preserve_order_strand_ambiguity_and_tail_bits()
{
    let fixture = RecordGroupFixture::new();
    let window_len = 21u32;
    let requests = vec![
        (0, 0),
        (0, 0),
        (7, 5),
        (999, 0),
        (1, fixture.records[1].sequence.len() as u32 - window_len + 1),
        (2, u32::MAX),
    ];
    let reverse_complement = vec![false, true, true, false, false, true];
    let row_len = window_len as usize;

    let token = |byte| match byte {
        b'A' | b'a' => 0,
        b'C' | b'c' => 1,
        b'G' | b'g' => 2,
        b'T' | b't' => 3,
        _ => 4,
    };
    let mut expected_tokens = vec![4; requests.len() * row_len];
    let mut expected_valid = vec![false; requests.len()];
    for (row_index, &(ordinal, start)) in requests.iter().enumerate() {
        let Some(record) = fixture.records.get(ordinal as usize) else {
            continue;
        };
        let Some(end) = start.checked_add(window_len) else {
            continue;
        };
        if end as usize > record.sequence.len() {
            continue;
        }
        let sequence = &record.sequence[start as usize..end as usize];
        let row = &mut expected_tokens
            [row_index * row_len..(row_index + 1) * row_len];
        if reverse_complement[row_index] {
            for (output, &byte) in row.iter_mut().zip(sequence.iter().rev()) {
                let value = token(byte);
                *output = if value < 4 { 3 - value } else { 4 };
            }
        } else {
            for (output, &byte) in row.iter_mut().zip(sequence) {
                *output = token(byte);
            }
        }
        expected_valid[row_index] = true;
    }

    let mut sfasta = SfastaParser::open(&fixture.path).expect("open fixture");
    let dna5 = sfasta
        .get_dna5_sequence_windows_by_ordinals(
            &requests,
            window_len,
            Some(&reverse_complement),
        )
        .expect("DNA5 windows");
    assert_eq!(dna5.window_len, window_len);
    assert_eq!(dna5.len(), requests.len());
    assert!(!dna5.is_empty());
    assert_eq!(dna5.tokens, expected_tokens);
    assert_eq!(dna5.valid, expected_valid);
    assert!(
        dna5.tokens[..row_len].contains(&4),
        "U, N, and IUPAC symbols must canonicalize to unknown"
    );
    assert_ne!(
        &dna5.tokens[..row_len],
        &dna5.tokens[row_len..2 * row_len],
        "duplicate coordinates may carry different strand flags"
    );
    assert!(
        sfasta
            .get_dna5_sequence_windows_by_ordinals(
                &requests,
                window_len,
                Some(&[true]),
            )
            .is_err()
    );

    let physical_dna5 = sfasta
        .get_dna5_sequence_windows_by_ordinals_physical(
            &requests,
            window_len,
            Some(&reverse_complement),
        )
        .expect("physical DNA5 windows");
    assert_eq!(physical_dna5.len(), requests.len());
    assert!(!physical_dna5.is_empty());
    let mut reconstructed_tokens = vec![0; dna5.tokens.len()];
    let mut reconstructed_valid = vec![false; dna5.valid.len()];
    for (physical_row, &input_row) in
        physical_dna5.physical_to_input.iter().enumerate()
    {
        reconstructed_tokens[input_row * row_len..(input_row + 1) * row_len]
            .copy_from_slice(
                &physical_dna5.tokens
                    [physical_row * row_len..(physical_row + 1) * row_len],
            );
        reconstructed_valid[input_row] = physical_dna5.valid[physical_row];
    }
    assert_eq!(reconstructed_tokens, dna5.tokens);
    assert_eq!(reconstructed_valid, dna5.valid);

    let packed = sfasta
        .get_packed_dna_sequence_windows_by_ordinals(
            &requests,
            window_len,
            Some(&reverse_complement),
        )
        .expect("packed DNA windows");
    assert_eq!(packed.window_len, window_len);
    assert_eq!(packed.packed_stride, window_len.div_ceil(4));
    assert_eq!(packed.ambiguity_stride, window_len.div_ceil(8));
    assert_eq!(packed.len(), requests.len());
    assert!(!packed.is_empty());
    assert_eq!(packed.valid, dna5.valid);

    let packed_stride = packed.packed_stride as usize;
    let ambiguity_stride = packed.ambiguity_stride as usize;
    let mut unpacked_tokens = Vec::with_capacity(dna5.tokens.len());
    for row_index in 0..packed.len() {
        let packed_row = &packed.packed_bases
            [row_index * packed_stride..(row_index + 1) * packed_stride];
        let ambiguity_row = &packed.ambiguity
            [row_index * ambiguity_stride..(row_index + 1) * ambiguity_stride];
        for position in 0..row_len {
            let ambiguous =
                ambiguity_row[position / 8] & (1 << (7 - position % 8)) != 0;
            let code =
                (packed_row[position / 4] >> (6 - (position % 4) * 2)) & 3;
            unpacked_tokens.push(if ambiguous { 4 } else { code });
        }
        let packed_remainder = row_len % 4;
        if packed_remainder != 0 {
            let unused = (4 - packed_remainder) * 2;
            assert_eq!(packed_row[packed_stride - 1] & ((1 << unused) - 1), 0);
        }
        let ambiguity_remainder = row_len % 8;
        if ambiguity_remainder != 0 {
            let unused = 8 - ambiguity_remainder;
            assert_eq!(
                ambiguity_row[ambiguity_stride - 1] & ((1 << unused) - 1),
                0
            );
        }
    }
    assert_eq!(unpacked_tokens, dna5.tokens);

    let physical_packed = sfasta
        .get_packed_dna_sequence_windows_by_ordinals_physical(
            &requests,
            window_len,
            Some(&reverse_complement),
        )
        .expect("physical packed DNA windows");
    assert_eq!(physical_packed.len(), requests.len());
    assert!(!physical_packed.is_empty());
    assert_eq!(
        physical_packed.physical_to_input,
        physical_dna5.physical_to_input
    );
    let mut reconstructed_bases = vec![0; packed.packed_bases.len()];
    let mut reconstructed_ambiguity = vec![0; packed.ambiguity.len()];
    for (physical_row, &input_row) in
        physical_packed.physical_to_input.iter().enumerate()
    {
        reconstructed_bases
            [input_row * packed_stride..(input_row + 1) * packed_stride]
            .copy_from_slice(
                &physical_packed.packed_bases[physical_row * packed_stride
                    ..(physical_row + 1) * packed_stride],
            );
        reconstructed_ambiguity
            [input_row * ambiguity_stride..(input_row + 1) * ambiguity_stride]
            .copy_from_slice(
                &physical_packed.ambiguity[physical_row * ambiguity_stride
                    ..(physical_row + 1) * ambiguity_stride],
            );
    }
    assert_eq!(reconstructed_bases, packed.packed_bases);
    assert_eq!(reconstructed_ambiguity, packed.ambiguity);

    let zero = sfasta
        .get_packed_dna_sequence_windows_by_ordinals(&[(0, 0)], 0, None)
        .expect("zero-width packed DNA window");
    assert!(zero.packed_bases.is_empty());
    assert!(zero.ambiguity.is_empty());
    assert_eq!(zero.valid, vec![true]);
}

#[test]
fn record_group_grouped_kmers_cover_boundaries_and_invalid_requests()
{
    let fixture = RecordGroupFixture::new();
    let requests = vec![
        OrdinalKmerGroupRequest {
            ordinal: 0,
            starts: vec![0, 22, 84, 90, u32::MAX],
            k: 8,
        },
        OrdinalKmerGroupRequest {
            ordinal: 13,
            starts: vec![3, 23, 47, 79],
            k: 24,
        },
        OrdinalKmerGroupRequest {
            ordinal: 6,
            starts: vec![0, 100, u32::MAX],
            k: 0,
        },
        OrdinalKmerGroupRequest {
            ordinal: 999,
            starts: vec![0, 10],
            k: 5,
        },
    ];
    let expected = requests
        .iter()
        .map(|request| expected_kmers(&fixture.records, request))
        .collect::<Vec<_>>();

    let mut sfasta = SfastaParser::open(&fixture.path).expect("open fixture");
    let sync = sfasta
        .get_kmers_by_ordinals_grouped(&requests)
        .expect("sync grouped k-mers");
    assert_eq!(sync, expected);

    let parallel = SfastaParser::get_kmers_by_ordinals_grouped_parallel(
        &fixture.path,
        &requests,
        3,
    )
    .expect("parallel grouped k-mers");
    assert_eq!(parallel, expected);
}

#[test]
fn fast_random_long_record_windows_match_across_sync_and_parallel_paths()
{
    let sequence = (0..2_100_000usize)
        .map(|offset| b"ACGTN"[(offset * 7 + offset / 31) % 5])
        .collect::<Vec<_>>();
    let mut fasta = b">chromosome\n".to_vec();
    fasta.extend_from_slice(&sequence);
    fasta.push(b'\n');

    let mut profile = CompressionProfile::preset_default();
    profile.record_groups = RecordGroupCompressionProfile::fast_random();
    profile.record_groups.sequence_chunk_bytes = 16 * 1024;
    let mut converter = Converter::default();
    converter
        .with_threads(1)
        .with_compression_profile(profile)
        .with_index();
    let output = converter
        .convert(&mut Cursor::new(fasta), Box::new(Cursor::new(Vec::new())));

    let nonce = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before Unix epoch")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "sfasta-fast-random-long-record-{}-{now}-{nonce}.sfasta",
        std::process::id()
    ));
    fs::write(&path, output.into_inner()).expect("write long-record fixture");

    let requests = (0..100usize)
        .rev()
        .map(|query_idx| {
            let start = (query_idx * 20_000) as u32;
            OrdinalSequenceSliceRequest {
                ordinal: 0,
                start,
                end: start + 1000,
            }
        })
        .collect::<Vec<_>>();
    let expected = requests
        .iter()
        .map(|request| {
            Some(
                sequence[request.start as usize..request.end as usize].to_vec(),
            )
        })
        .collect::<Vec<_>>();

    let mut sfasta = SfastaParser::open(&path).expect("open long fixture");
    assert_eq!(
        sfasta
            .get_sequence_slices_by_ordinals(&requests)
            .expect("sync long-record windows"),
        expected
    );
    assert_eq!(
        SfastaParser::get_sequence_slices_by_ordinals_parallel(
            &path, &requests, 4,
        )
        .expect("parallel ordinal long-record windows"),
        expected
    );

    let id_requests = requests
        .iter()
        .map(|request| SequenceSliceRequest {
            id: "chromosome",
            start: request.start,
            end: request.end,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        SfastaParser::get_sequence_slices_by_ids_parallel(
            &path,
            &id_requests,
            4,
            false,
        )
        .expect("parallel ID long-record windows"),
        expected
    );

    let kmer_starts = requests
        .iter()
        .map(|request| request.start)
        .chain([u32::MAX])
        .collect::<Vec<_>>();
    let mut expected_kmers = expected.clone();
    expected_kmers.push(None);
    assert_eq!(
        SfastaParser::get_kmers_by_ordinals_grouped_parallel(
            &path,
            &[OrdinalKmerGroupRequest {
                ordinal: 0,
                starts: kmer_starts,
                k: 1000,
            }],
            4,
        )
        .expect("parallel grouped long-record k-mers"),
        vec![expected_kmers]
    );

    fs::remove_file(path).expect("remove long-record fixture");
}
