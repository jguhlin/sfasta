use super::*;
use crate::{
    conversion::Converter,
    index::compression::CompressionTransform,
    record_group::{RecordGroupRecord, RecordGroupWriter},
};
use std::{
    env, fs,
    fs::File,
    io::{BufReader, Cursor},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) fn persist_temp_sfasta(bytes: &[u8], prefix: &str) -> PathBuf
{
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = env::temp_dir()
        .join(format!("{prefix}-{now}-{}.sfasta", std::process::id()));
    fs::write(&path, bytes).expect("Unable to persist temporary sfasta");
    path
}

#[test]
fn metadata_string_boundary_and_truncation()
{
    let mut encoded = Vec::new();
    write_optional_string(&mut encoded, &Some("metadata".into())).unwrap();
    write_optional_string(&mut encoded, &None).unwrap();
    let mut input = Cursor::new(encoded);
    assert_eq!(
        read_optional_string(&mut input).unwrap().as_deref(),
        Some("metadata"),
    );
    assert_eq!(read_optional_string(&mut input).unwrap(), None);

    let mut input = Cursor::new([1, 255, 255, 255, 255, b'a']);
    let error = read_optional_string(&mut input).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn buffered_open_reports_missing_files()
{
    let path = persist_temp_sfasta(b"", "sfasta-missing");
    fs::remove_file(&path).unwrap();
    let Err(error) = SfastaParser::open(&path) else {
        panic!("opened a missing file");
    };
    assert!(error.contains(&path.display().to_string()));
}

#[test]
fn parser_reports_failed_seeks()
{
    struct FailingSeek(SeekFrom);

    impl Read for FailingSeek
    {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize>
        {
            panic!("parser should stop after a failed seek")
        }
    }

    impl Seek for FailingSeek
    {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64>
        {
            if position == self.0 {
                Err(io::Error::other("fixture seek failed"))
            } else {
                Ok(128)
            }
        }
    }

    for seek in [SeekFrom::End(0), SeekFrom::Start(0)] {
        let input = BufReader::new(FailingSeek(seek));
        let Err(error) = SfastaParser::open_from_buffer(input) else {
            panic!("opened a file after a failed seek");
        };
        assert!(error.contains("fixture seek failed"));
    }
}

fn build_session_fastq_fixture(
    id_prefix: &str,
    count: usize,
    seed: usize,
) -> (Vec<u8>, Vec<String>)
{
    let alphabet = b"ACGTNRY";
    let mut source = Vec::new();
    let mut ids = Vec::with_capacity(count);
    for ordinal in 0..count {
        let id = format!("{id_prefix}-{ordinal:03}");
        let sequence_len = 80 + (ordinal * 7 + seed) % 41;
        let sequence = (0..sequence_len)
            .map(|position| {
                alphabet[(position * 3 + ordinal + seed) % alphabet.len()]
            })
            .collect::<Vec<_>>();
        let quality = (0..sequence_len)
            .map(|position| b'!' + ((position + ordinal + seed) % 40) as u8)
            .collect::<Vec<_>>();
        source.push(b'@');
        source.extend_from_slice(id.as_bytes());
        source.extend_from_slice(b" synthetic fixture\n");
        source.extend_from_slice(&sequence);
        source.extend_from_slice(b"\n+\n");
        source.extend_from_slice(&quality);
        source.push(b'\n');
        ids.push(id);
    }

    let mut profile = CompressionProfile::preset_default();
    profile.record_groups.group_target_bytes = 512;
    profile.record_groups.sequence_chunk_bytes = 31;
    profile.record_groups.quality_chunk_bytes = 29;
    profile.record_groups.random_access_layout =
        RecordGroupRandomAccessLayout::ByteChunks;
    let mut converter = Converter::default();
    converter
        .with_threads(1)
        .with_index()
        .with_compression_profile(profile);
    let encoded = converter
        .convert(
            &mut BufReader::new(Cursor::new(source)),
            Box::new(Cursor::new(Vec::new())),
        )
        .into_inner();
    (encoded, ids)
}

struct SessionParityFile(PathBuf);

impl Drop for SessionParityFile
{
    fn drop(&mut self)
    {
        let _ = fs::remove_file(&self.0);
    }
}

fn assert_session_backend_parity(
    open_sessions: impl FnOnce(&std::path::Path)
        -> Vec<(&'static str, SfastaReadSession)>,
)
{
    let (encoded, ids) = build_session_fastq_fixture("session", 96, 11);
    let file = SessionParityFile(persist_temp_sfasta(
        &encoded,
        "sfasta-read-session-parity",
    ));
    let queries = session_parity_queries(&ids);
    let expected =
        SessionParityBatch::from_archive(encoded, &queries, ids.len());
    for (backend, mut session) in open_sessions(&file.0) {
        expected.assert_repeated_reads(backend, &mut session, ids.len());
    }
}

fn session_parity_queries(ids: &[String]) -> Vec<String>
{
    // A coprime stride produces a deliberately non-physical request
    // order.
    let mut queries = (0..ids.len())
        .map(|index| ids[(index * 37) % ids.len()].clone())
        .collect::<Vec<_>>();
    queries.insert(7, "missing-session-record".to_string());
    queries.insert(29, ids[17].clone());
    queries.push(ids[17].clone());
    queries.push("missing-session-record".to_string());
    assert!(queries.len() >= PARALLEL_ID_MIN_BATCH);
    queries
}

struct SessionParityBatch<'a>
{
    queries: &'a [String],
    id_slices: Vec<SequenceSliceRequest<'a>>,
    ordinal_slices: Vec<OrdinalSequenceSliceRequest>,
    expected_bytes: Vec<Option<Vec<u8>>>,
    expected_sequences: Vec<Option<Sequence>>,
    expected_id_slices: Vec<Option<Vec<u8>>>,
    expected_ordinal_slices: Vec<Option<Vec<u8>>>,
}

impl<'a> SessionParityBatch<'a>
{
    fn from_archive(
        encoded: Vec<u8>,
        queries: &'a [String],
        record_count: usize,
    ) -> Self
    {
        let id_slices = queries
            .iter()
            .enumerate()
            .map(|(index, id)| SequenceSliceRequest {
                id,
                start: (index % 23) as u32,
                end: (index % 23 + 43) as u32,
            })
            .collect::<Vec<_>>();
        let mut ordinal_slices = (0..record_count as u32)
            .rev()
            .map(|ordinal| OrdinalSequenceSliceRequest {
                ordinal,
                start: ordinal % 19,
                end: ordinal % 19 + 47,
            })
            .collect::<Vec<_>>();
        ordinal_slices.push(OrdinalSequenceSliceRequest {
            ordinal: 17,
            start: 9,
            end: 42,
        });
        ordinal_slices.push(OrdinalSequenceSliceRequest {
            ordinal: u32::MAX,
            start: 0,
            end: 12,
        });

        let borrowed_ids =
            queries.iter().map(String::as_str).collect::<Vec<_>>();
        let mut baseline =
            SfastaParser::open_from_buffer(Cursor::new(encoded))
                .expect("open session baseline");
        let expected_bytes = baseline
            .get_sequence_bytes_by_ids(&borrowed_ids)
            .expect("baseline ID bytes");
        let expected_sequences = baseline
            .get_sequence_by_ids(&borrowed_ids)
            .expect("baseline full records");
        let expected_id_slices = baseline
            .get_sequence_slices_by_ids(&id_slices)
            .expect("baseline ID windows");
        let expected_ordinal_slices = baseline
            .get_sequence_slices_by_ordinals(&ordinal_slices)
            .expect("baseline ordinal windows");

        Self {
            queries,
            id_slices,
            ordinal_slices,
            expected_bytes,
            expected_sequences,
            expected_id_slices,
            expected_ordinal_slices,
        }
    }

    fn assert_repeated_reads(
        &self,
        backend: &str,
        session: &mut SfastaReadSession,
        record_count: usize,
    )
    {
        assert_eq!(session.len(), record_count, "{backend} length");
        assert!(!session.is_empty(), "{backend} unexpectedly empty");
        assert!(session.has_quality_scores(), "{backend} qualities");
        assert!(
            session.fresh_worker_shares_metadata(),
            "{backend} worker metadata Arc"
        );
        session.set_decoded_lane_cache_max_bytes(12_345);
        assert_eq!(
            session.decoded_lane_cache_max_bytes(),
            12_345,
            "{backend} cache limit"
        );

        for pass in 0..2 {
            assert_eq!(
                session
                    .get_sequence_bytes_by_ids_parallel(self.queries, 4)
                    .unwrap_or_else(|why| panic!(
                        "{backend} ID bytes pass {pass}: {why}"
                    )),
                self.expected_bytes,
            );
            assert_eq!(
                session
                    .get_sequence_by_ids_parallel(self.queries, 4)
                    .unwrap_or_else(|why| panic!(
                        "{backend} records pass {pass}: {why}"
                    )),
                self.expected_sequences,
            );
            assert_eq!(
                session
                    .get_sequence_slices_by_ids_parallel(&self.id_slices, 4)
                    .unwrap_or_else(|why| panic!(
                        "{backend} ID windows pass {pass}: {why}"
                    )),
                self.expected_id_slices,
            );
            assert_eq!(
                session
                    .get_sequence_slices_by_ordinals_parallel(
                        &self.ordinal_slices,
                        4,
                    )
                    .unwrap_or_else(|why| panic!(
                        "{backend} ordinal windows pass {pass}: {why}"
                    )),
                self.expected_ordinal_slices,
            );
        }
    }
}

fn pread_parity_session(path: &std::path::Path) -> SfastaReadSession
{
    let shared_pread = PreadReader::open(path).expect("shared pread");
    assert!(
        SfastaReadSession::try_from_pread_reader(shared_pread.clone())
            .expect("detect record groups through pread")
            .is_some()
    );
    let parsed_pread = SfastaParser::open_from_buffer(shared_pread.clone())
        .expect("parse shared pread once");
    let shared_pread_session =
        SfastaReadSession::try_from_pread_reader_and_sfasta(
            shared_pread.clone(),
            &parsed_pread,
        )
        .expect("build zero-I/O pread session");
    assert!(
        parsed_pread
            .record_groups
            .as_ref()
            .unwrap()
            .shares_static_metadata_with(
                &shared_pread_session.coordinator,
            )
    );
    shared_pread_session
}

fn mmap_parity_session(path: &std::path::Path) -> SfastaReadSession
{
    let shared_mmap = MmapReader::open(path).expect("shared mmap");
    assert!(
        SfastaReadSession::try_from_mmap_reader(shared_mmap.clone())
            .expect("detect record groups through mmap")
            .is_some()
    );
    let parsed_mmap = SfastaParser::open_from_buffer(shared_mmap.clone())
        .expect("parse shared mmap once");
    let shared_mmap_session =
        SfastaReadSession::try_from_mmap_reader_and_sfasta(
            shared_mmap.clone(),
            &parsed_mmap,
        )
        .expect("build zero-I/O mmap session");
    assert!(
        parsed_mmap
            .record_groups
            .as_ref()
            .unwrap()
            .shares_static_metadata_with(&shared_mmap_session.coordinator)
    );
    shared_mmap_session
}

#[test]
fn path_read_sessions_match_repeated_batches()
{
    assert_session_backend_parity(|path| {
        vec![
            (
                "pread",
                SfastaReadSession::open_pread(path).expect("pread session"),
            ),
            (
                "mmap",
                SfastaReadSession::open_mmap(path).expect("mmap session"),
            ),
            (
                "mmap-random",
                SfastaReadSession::open_mmap_random(path)
                    .expect("random mmap session"),
            ),
        ]
    });
}

#[test]
fn shared_reader_sessions_match_repeated_batches()
{
    assert_session_backend_parity(|path| {
        vec![
            ("pread-shared-metadata", pread_parity_session(path)),
            ("mmap-shared-metadata", mmap_parity_session(path)),
        ]
    });
}

#[test]
fn id_batches_match_across_worker_threshold()
{
    let (encoded, ids) = build_session_fastq_fixture("threshold", 96, 7);
    let path = persist_temp_sfasta(&encoded, "sfasta-id-worker-threshold");
    let mut session = SfastaReadSession::open_pread(&path).unwrap();
    for count in [63, 64, 65] {
        let mut queries = ids[..count - 1]
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        queries.extend([ids[0].as_str(), "missing"]);
        let windows = queries
            .iter()
            .enumerate()
            .map(|(index, id)| SequenceSliceRequest {
                id,
                start: (index % 16) as u32,
                end: (index % 16 + 7) as u32,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            session.get_sequence_by_ids_parallel(&queries, 4).unwrap(),
            session.get_sequence_by_ids_parallel(&queries, 1).unwrap(),
        );
        assert_eq!(
            session.get_sequence_bytes_by_ids_parallel(&queries, 4).unwrap(),
            session.get_sequence_bytes_by_ids_parallel(&queries, 1).unwrap(),
        );
        assert_eq!(
            session.get_sequence_slices_by_ids_parallel(&windows, 4).unwrap(),
            session.get_sequence_slices_by_ids_parallel(&windows, 1).unwrap(),
        );
    }
    fs::remove_file(path).unwrap();
}

#[test]
fn read_session_bounds_duplicate_archive_id_candidate_amplification()
{
    const UNIQUE_IDS: usize = PARALLEL_ID_MIN_BATCH;
    const COPIES_PER_ID: usize =
        PARALLEL_ID_CANDIDATE_AMPLIFICATION_LIMIT + 2;
    let mut source = Vec::new();
    let ids = (0..UNIQUE_IDS)
        .map(|index| format!("duplicate-{index:03}"))
        .collect::<Vec<_>>();
    for copy in 0..COPIES_PER_ID {
        for (index, id) in ids.iter().enumerate() {
            let sequence = (0..96)
                .map(|position| b"ACGT"[(position + index + copy) % 4])
                .collect::<Vec<_>>();
            source.push(b'>');
            source.extend_from_slice(id.as_bytes());
            source.extend_from_slice(b" duplicate archive ID\n");
            source.extend_from_slice(&sequence);
            source.push(b'\n');
        }
    }

    let mut profile = CompressionProfile::preset_default();
    profile.record_groups.group_target_bytes = 512;
    profile.record_groups.sequence_chunk_bytes = 64;
    let mut converter = Converter::default();
    converter
        .with_threads(1)
        .with_index()
        .with_compression_profile(profile);
    let encoded = converter
        .convert(
            &mut BufReader::new(Cursor::new(source)),
            Box::new(Cursor::new(Vec::new())),
        )
        .into_inner();
    let path = persist_temp_sfasta(
        &encoded,
        "sfasta-session-duplicate-archive-ids",
    );
    let borrowed = ids.iter().map(String::as_str).collect::<Vec<_>>();
    let mut baseline = SfastaParser::open_from_buffer(Cursor::new(encoded))
        .expect("open duplicate-ID baseline");
    let expected = baseline
        .get_sequence_by_ids(&borrowed)
        .expect("read duplicate-ID baseline");
    let slice_requests = ids
        .iter()
        .enumerate()
        .map(|(index, id)| SequenceSliceRequest {
            id,
            start: (index % 11) as u32,
            end: (index % 11 + 37) as u32,
        })
        .collect::<Vec<_>>();
    let expected_slices = baseline
        .get_sequence_slices_by_ids(&slice_requests)
        .expect("read duplicate-ID baseline slices");

    let mut session =
        SfastaReadSession::open_pread(&path).expect("open ID session");
    assert_eq!(
        session
            .get_sequence_by_ids_parallel(&ids, 4)
            .expect("parallel duplicate-ID records"),
        expected,
    );
    assert_eq!(
        session
            .get_sequence_slices_by_ids_parallel(&slice_requests, 4)
            .expect("parallel duplicate-ID slices"),
        expected_slices,
    );

    fs::remove_file(path).expect("remove duplicate-ID fixture");
}

#[cfg(unix)]
#[test]
fn read_session_workers_keep_the_open_file_across_path_replacement()
{
    let (old_encoded, old_ids) =
        build_session_fastq_fixture("old-session", 96, 3);
    let (new_encoded, new_ids) =
        build_session_fastq_fixture("new-session", 96, 29);
    let path = persist_temp_sfasta(
        &old_encoded,
        "sfasta-read-session-atomic-replacement",
    );
    let replacement = persist_temp_sfasta(
        &new_encoded,
        "sfasta-read-session-atomic-replacement-new",
    );

    let queries = old_ids[..48]
        .iter()
        .chain(new_ids[..48].iter())
        .cloned()
        .collect::<Vec<_>>();
    assert!(queries.len() >= PARALLEL_ID_MIN_BATCH);
    let borrowed = queries.iter().map(String::as_str).collect::<Vec<_>>();
    let mut old_baseline =
        SfastaParser::open_from_buffer(Cursor::new(old_encoded))
            .expect("old replacement baseline");
    let expected_old = old_baseline
        .get_sequence_bytes_by_ids(&borrowed)
        .expect("old replacement results");
    let mut new_baseline =
        SfastaParser::open_from_buffer(Cursor::new(new_encoded))
            .expect("new replacement baseline");
    let expected_new = new_baseline
        .get_sequence_bytes_by_ids(&borrowed)
        .expect("new replacement results");
    assert_ne!(expected_old, expected_new);

    let mut old_sessions = vec![
        (
            "pread",
            SfastaReadSession::open_pread(&path).expect("old pread"),
        ),
        (
            "mmap",
            SfastaReadSession::open_mmap(&path).expect("old mmap"),
        ),
        (
            "mmap-random",
            SfastaReadSession::open_mmap_random(&path)
                .expect("old random mmap"),
        ),
    ];

    fs::rename(&replacement, &path)
        .expect("atomically replace session pathname");

    for (backend, session) in &mut old_sessions {
        assert_eq!(
            session
                .get_sequence_bytes_by_ids_parallel(&queries, 4)
                .unwrap_or_else(|why| panic!(
                    "old {backend} session after rename: {why}"
                )),
            expected_old,
        );
    }
    let mut new_session =
        SfastaReadSession::open_pread(&path).expect("replacement pread");
    assert_eq!(
        new_session
            .get_sequence_bytes_by_ids_parallel(&queries, 4)
            .expect("replacement results"),
        expected_new,
    );

    drop(new_session);
    drop(old_sessions);
    fs::remove_file(path).expect("remove replacement fixture");
}

#[cfg(unix)]
#[test]
fn inspection_uses_the_open_archive_across_path_replacement() {
    let (original, _) = build_session_fastq_fixture("stats", 16, 7);
    let path = persist_temp_sfasta(&original, "sfasta-stats-original");
    let file = File::open(&path).unwrap();
    let replacement =
        persist_temp_sfasta(b"replacement", "sfasta-stats-replacement");
    fs::rename(replacement, &path).unwrap();

    let stats = inspect_open_sfasta(file, true).unwrap();
    assert_eq!(stats.file_bytes, original.len() as u64);
    assert_eq!(stats.record_groups.unwrap().entries, 16);
    fs::remove_file(path).unwrap();
}

#[test]
fn inspect_record_group_lane_accounting_reconciles_with_file_size()
{
    let source = b"@read-0 sample=a\nACGTACGTACGT\n+\nIIIIIIIIIIII\n\
@read-1 sample=b\nAACCGGTTAACCGGT\n+\nJJJJJJJJJJJJJJJ\n\
@read-2 sample=a\nTGCATGCATG\n+\nHHHHHHHHHH\n\
@read-3 sample=b\nGATTACAGATTACAGAT\n+\nFFFFFFFFFFFFFFFFF\n";
    let mut input = BufReader::new(Cursor::new(source));
    let mut profile = CompressionProfile::preset_default();
    profile.record_groups.group_target_bytes = 55;
    profile.record_groups.sequence_chunk_bytes = 4;
    profile.record_groups.quality_chunk_bytes = 4;
    profile.record_groups.random_access_layout =
        RecordGroupRandomAccessLayout::ByteChunks;
    let mut converter = Converter::default();
    converter
        .with_threads(1)
        .with_index()
        .with_compression_profile(profile);
    let encoded = converter
        .convert(&mut input, Box::new(Cursor::new(Vec::new())))
        .into_inner();
    let path = persist_temp_sfasta(
        &encoded,
        "sfasta-record-group-size-accounting",
    );
    let stats = inspect_sfasta_file(&path).expect("inspect synthetic file");
    let exact_stats = inspect_sfasta_file_exact(&path)
        .expect("exactly inspect synthetic file");
    let _ = fs::remove_file(&path);
    let store = stats
        .record_groups
        .as_ref()
        .expect("record-group accounting");
    let exact_store = exact_stats
        .record_groups
        .as_ref()
        .expect("exact record-group accounting");
    assert_eq!(store.accounted_bytes, exact_store.accounted_bytes);
    assert_eq!(store.group_payload_bytes, exact_store.group_payload_bytes);
    assert_eq!(
        store.sequence_payload_bytes,
        exact_store.sequence_payload_bytes
    );
    assert_eq!(store.hash_entry_bytes, exact_store.hash_entry_bytes);

    let payload_components = [
        store.group_header_bytes,
        store.ids_bytes,
        store.headers_bytes,
        store.record_metadata_bytes,
        store.sequence_metadata_bytes,
        store.sequence_chunk_metadata_bytes,
        store.sequence_payload_bytes,
        store.quality_chunk_metadata_bytes,
        store.quality_payload_bytes,
    ]
    .into_iter()
    .sum::<u64>();
    let section_components = [
        store.section_header_bytes,
        store.dictionary_bytes,
        store.group_payload_bytes,
        store.group_table_bytes,
        store.hash_header_bytes,
        store.hash_bucket_bytes,
        store.hash_entry_bytes,
        store.accounting_footer_bytes,
    ]
    .into_iter()
    .sum::<u64>();

    assert!(store.groups > 1);
    assert!(store.sequence_chunk_metadata_bytes > 0);
    assert!(store.sequence_payload_bytes > 0);
    assert!(store.quality_chunk_metadata_bytes > 0);
    assert!(store.quality_payload_bytes > 0);
    assert!(store.hash_entry_bytes > 0);
    assert_eq!(payload_components, store.group_payload_bytes);
    assert_eq!(section_components, store.accounted_bytes);
    assert_eq!(store.accounted_bytes, store.total_bytes);
    assert_eq!(store.residual_bytes, 0);
    assert_eq!(stats.accounted_bytes, stats.file_bytes);
    assert_eq!(stats.residual_bytes, 0);
    assert_eq!(stats.file_bytes, encoded.len() as u64);
}

#[test]
fn profile_inspection_reads_only_the_fixed_prefix()
{
    let mut prefix = Vec::new();
    prefix.extend_from_slice(b"sfasta");
    prefix.extend_from_slice(&SFASTA_FORMAT_VERSION.to_le_bytes());
    prefix.push(CompressionProfileKind::ArchiveDna.to_u8());
    // A full parser would reject this truncated buffer. Prefix
    // inspection must not need the directory or record-group table.
    assert_eq!(
        SfastaParser::inspect_compression_profile_from_reader(Cursor::new(
            prefix
        ),)
        .unwrap(),
        CompressionProfileKind::ArchiveDna,
    );
}

#[test]
fn profile_inspection_accepts_explicit_custom_and_rejects_unknown_ids()
{
    let prefix = |profile_id| {
        let mut prefix = Vec::new();
        prefix.extend_from_slice(b"sfasta");
        prefix.extend_from_slice(&SFASTA_FORMAT_VERSION.to_le_bytes());
        prefix.push(profile_id);
        prefix
    };

    assert_eq!(
        SfastaParser::inspect_compression_profile_from_reader(Cursor::new(
            prefix(255)
        ))
        .unwrap(),
        CompressionProfileKind::Custom,
    );

    let error = SfastaParser::inspect_compression_profile_from_reader(
        Cursor::new(prefix(10)),
    )
    .expect_err("unassigned future profile IDs must not decode as custom");
    assert!(
        error.contains("Unknown SFASTA compression profile ID: 10"),
        "unexpected error: {error}"
    );

    let mut full_sized_unknown = vec![0u8; 128];
    full_sized_unknown[..15].copy_from_slice(&prefix(10));
    let error =
        SfastaParser::open_from_buffer(Cursor::new(full_sized_unknown))
            .err()
            .expect("the full parser must reject an unassigned profile ID");
    assert!(
        error.contains("Unknown SFASTA compression profile ID: 10"),
        "unexpected error: {error}"
    );
}

#[test]
fn standard_zstd_legacy_archive_matches_reference_fasta()
{
    const ARCHIVE: &[u8] =
        include_bytes!("../../../test_data/test_sequence_conversion.sfasta");
    const FASTA: &[u8] =
        include_bytes!("../../../test_data/test_sequence_conversion.fasta");
    let mut archive = SfastaParser::open_from_buffer(Cursor::new(ARCHIVE))
        .expect("open legacy archive");
    let mut actual = Vec::new();
    archive.write_fasta(&mut actual, usize::MAX).unwrap();
    let mut expected = Vec::new();
    for line in FASTA.split(|&byte| byte == b'\n').filter(|line| !line.is_empty()) {
        if line.starts_with(b">") {
            if !expected.is_empty() {
                expected.push(b'\n');
            }
            expected.extend_from_slice(line);
            expected.push(b'\n');
        } else {
            expected.extend_from_slice(line);
        }
    }
    expected.push(b'\n');
    assert_eq!(actual, expected);

    let path = persist_temp_sfasta(ARCHIVE, "sfasta-standard-zstd");
    let ids = ["test3", "definitely-missing"];
    let sync = SfastaParser::get_sequence_by_ids_parallel(&path, &ids, 1, false).unwrap();
    let asynchronous = SfastaParser::get_sequence_by_ids_parallel(&path, &ids, 1, true).unwrap();
    assert_eq!(sync, asynchronous);
    assert_eq!(sync[0].as_ref().unwrap().id.as_deref(), Some(b"test3".as_slice()));
    assert!(sync[1].is_none());
    fs::remove_file(path).unwrap();
}

#[test]
fn explicit_custom_profile_keeps_legacy_block_layout_parseable()
{
    const PROFILE_ID_OFFSET: usize = 6 + std::mem::size_of::<u64>();
    let mut encoded =
        include_bytes!("../../../test_data/test_sequence_conversion.sfasta")
            .to_vec();
    encoded[PROFILE_ID_OFFSET] = CompressionProfileKind::Custom.to_u8();

    let sfasta =
        SfastaParser::open_from_buffer(Cursor::new(encoded)).unwrap();
    assert_eq!(sfasta.compression_profile, CompressionProfileKind::Custom);
    assert!(sfasta.record_groups.is_none());
    assert!(sfasta.compression_profile.is_supported());
}

#[test]
fn profile_inspection_rejects_bad_magic_and_version()
{
    let mut bad_magic = Vec::new();
    bad_magic.extend_from_slice(b"sfastx");
    bad_magic.extend_from_slice(&SFASTA_FORMAT_VERSION.to_le_bytes());
    bad_magic.push(CompressionProfileKind::Default.to_u8());
    assert!(
        SfastaParser::inspect_compression_profile_from_reader(Cursor::new(
            bad_magic
        ),)
        .is_err()
    );

    let mut bad_version = Vec::new();
    bad_version.extend_from_slice(b"sfasta");
    bad_version
        .extend_from_slice(&(SFASTA_FORMAT_VERSION + 1).to_le_bytes());
    bad_version.push(CompressionProfileKind::Default.to_u8());
    assert!(
        SfastaParser::inspect_compression_profile_from_reader(Cursor::new(
            bad_version
        ),)
        .is_err()
    );
}

#[test]
fn semantic_packing_covers_all_small_tail_alignments()
{
    let alphabet = b"AaCcGgTtUNRysX-";
    for window_len in 0..=33u32 {
        let rows = 5usize;
        let bytes = (0..rows * window_len as usize)
            .map(|index| alphabet[index % alphabet.len()])
            .collect::<Vec<_>>();
        let reverse = [false, true, false, true, false];
        let expected = encode_dna5_rows(
            bytes.clone(),
            rows,
            window_len,
            Some(&reverse),
        );
        let (packed, ambiguity, packed_stride, ambiguity_stride) =
            encode_packed_dna_rows(bytes, rows, window_len, Some(&reverse))
                .expect("pack semantic DNA");
        assert_eq!(packed.len(), rows * packed_stride as usize);
        assert_eq!(ambiguity.len(), rows * ambiguity_stride as usize);

        let row_len = window_len as usize;
        for row in 0..rows {
            for position in 0..row_len {
                let packed_row = row * packed_stride as usize;
                let ambiguity_row = row * ambiguity_stride as usize;
                let ambiguous = ambiguity[ambiguity_row + position / 8]
                    & (1 << (7 - position % 8))
                    != 0;
                let code = (packed[packed_row + position / 4]
                    >> (6 - (position % 4) * 2))
                    & 3;
                assert_eq!(
                    if ambiguous { 4 } else { code },
                    expected[row * row_len + position],
                    "width={window_len} row={row} position={position}"
                );
            }
            if row_len % 4 != 0 {
                let unused = (4 - row_len % 4) * 2;
                let last = packed[(row + 1) * packed_stride as usize - 1];
                assert_eq!(last & ((1 << unused) - 1), 0);
            }
            if row_len % 8 != 0 {
                let unused = 8 - row_len % 8;
                let last =
                    ambiguity[(row + 1) * ambiguity_stride as usize - 1];
                assert_eq!(last & ((1 << unused) - 1), 0);
            }
        }
    }
}

#[test]
fn mmap_and_pread_openers_match_buffered_random_access()
{
    let source = b">alpha first\nACGTACGTACGT\n>beta second\nTTGGCCAATT\n";
    let mut input = BufReader::new(Cursor::new(source));
    let mut converter = Converter::default();
    converter.with_threads(1).with_index();
    let encoded = converter
        .convert(&mut input, Box::new(Cursor::new(Vec::new())))
        .into_inner();
    let path =
        persist_temp_sfasta(&encoded, "sfasta-reader-backend-parity");

    let requests = [
        OrdinalSequenceSliceRequest {
            ordinal: 0,
            start: 1,
            end: 8,
        },
        OrdinalSequenceSliceRequest {
            ordinal: 1,
            start: 2,
            end: 9,
        },
        OrdinalSequenceSliceRequest {
            ordinal: 99,
            start: 0,
            end: 4,
        },
    ];
    let ids = ["alpha", "missing", "beta"];

    let mut buffered = SfastaParser::open(&path).expect("buffered open");
    let expected_windows = buffered
        .get_sequence_slices_by_ordinals(&requests)
        .expect("buffered windows");
    let expected_sequences = buffered
        .get_sequence_bytes_by_ids(&ids)
        .expect("buffered ID reads");

    let mut mapped = SfastaParser::open_mmap(&path).expect("mmap open");
    assert_eq!(
        mapped
            .get_sequence_slices_by_ordinals(&requests)
            .expect("mmap windows"),
        expected_windows,
    );
    assert_eq!(
        mapped
            .get_sequence_bytes_by_ids(&ids)
            .expect("mmap ID reads"),
        expected_sequences,
    );

    let mut random_mapped =
        SfastaParser::open_mmap_random(&path).expect("random mmap open");
    assert_eq!(
        random_mapped
            .get_sequence_slices_by_ordinals(&requests)
            .expect("random mmap windows"),
        expected_windows,
    );
    assert_eq!(
        random_mapped
            .get_sequence_bytes_by_ids(&ids)
            .expect("random mmap ID reads"),
        expected_sequences,
    );

    let mut pread = SfastaParser::open_pread(&path).expect("pread open");
    assert_eq!(
        pread
            .get_sequence_slices_by_ordinals(&requests)
            .expect("pread windows"),
        expected_windows,
    );
    assert_eq!(
        pread
            .get_sequence_bytes_by_ids(&ids)
            .expect("pread ID reads"),
        expected_sequences,
    );

    #[cfg(any(unix, windows))]
    {
        // Fresh parsers can cheaply share one persistent mapping while
        // their cursors and parser caches remain independent.
        let persistent_mapping =
            crate::io::MmapReader::open(&path).expect("persistent mmap");
        let mut mapped_a =
            SfastaParser::open_from_buffer(persistent_mapping.clone())
                .expect("first parser from persistent mmap");
        let mut mapped_b =
            SfastaParser::open_from_buffer(persistent_mapping.clone())
                .expect("second parser from persistent mmap");
        assert_eq!(
            mapped_a
                .get_sequence_slices_by_ordinals(&requests)
                .expect("first shared-map windows"),
            expected_windows,
        );
        assert_eq!(
            mapped_b
                .get_sequence_bytes_by_ids(&ids)
                .expect("second shared-map ID reads"),
            expected_sequences,
        );
    }

    drop(pread);
    drop(random_mapped);
    drop(mapped);
    drop(buffered);
    fs::remove_file(path).expect("remove reader parity file");
}

#[test]
fn exact_candidate_merge_prefers_lowest_matching_ordinal()
{
    let merged = merge_exact_candidate_results(vec![
        (0, 9, Some("later")),
        (1, 3, None),
        (0, 2, None),
        (2, 8, Some("only")),
        (0, 5, Some("first")),
        (2, 12, Some("ignored")),
    ]);

    assert_eq!(merged, vec![(0, Some("first")), (2, Some("only"))]);
}

#[test]
fn broad_single_ordinal_windows_are_sharded_across_workers()
{
    let requests = (0..100usize)
        .map(|query_idx| {
            let start = (query_idx as u32) * 64 * 1024;
            (
                query_idx,
                OrdinalSequenceSliceRequest {
                    ordinal: 7,
                    start,
                    end: start + 1000,
                },
            )
        })
        .collect::<Vec<_>>();
    let chunks = partition_ordinal_slice_requests(requests, 4);

    assert_eq!(chunks.iter().filter(|chunk| !chunk.is_empty()).count(), 4);
    let mut output_indices = chunks
        .into_iter()
        .flatten()
        .map(|(query_idx, _)| query_idx)
        .collect::<Vec<_>>();
    output_indices.sort_unstable();
    assert_eq!(output_indices, (0..100usize).collect::<Vec<_>>());
}

#[test]
fn localized_single_ordinal_windows_stay_on_one_worker()
{
    let requests = (0..100usize)
        .map(|query_idx| {
            (
                query_idx,
                OrdinalSequenceSliceRequest {
                    ordinal: 7,
                    start: query_idx as u32,
                    end: query_idx as u32 + 1000,
                },
            )
        })
        .collect::<Vec<_>>();
    let chunks = partition_ordinal_slice_requests(requests, 4);

    assert_eq!(chunks.iter().filter(|chunk| !chunk.is_empty()).count(), 1);
}

#[test]
fn ordinal_window_workers_receive_contiguous_ordinal_ranges()
{
    let requests = (0..100usize)
        .map(|query_idx| {
            (
                query_idx,
                OrdinalSequenceSliceRequest {
                    ordinal: query_idx as u32,
                    start: 0,
                    end: 1000,
                },
            )
        })
        .collect::<Vec<_>>();
    let chunks = partition_ordinal_slice_requests(requests, 4);

    let ranges = chunks
        .iter()
        .filter(|chunk| !chunk.is_empty())
        .map(|chunk| {
            let first = chunk.first().unwrap().1.ordinal;
            let last = chunk.last().unwrap().1.ordinal;
            assert!(
                chunk
                    .windows(2)
                    .all(|pair| pair[0].1.ordinal <= pair[1].1.ordinal)
            );
            (first, last)
        })
        .collect::<Vec<_>>();
    assert_eq!(ranges.len(), 4);
    assert!(ranges.windows(2).all(|pair| pair[0].1 < pair[1].0));
}

#[test]
fn broad_id_candidate_windows_are_rebalanced_by_coordinate()
{
    let windows = (0..100u32)
        .map(|index| {
            let start = index * 64 * 1024;
            SequenceSliceRequest {
                id: "chromosome",
                start,
                end: start + 1000,
            }
        })
        .collect::<Vec<_>>();
    let queries = (0..windows.len())
        .map(|output_index| RecordGroupCandidateQuery { output_index, group_index: 0, ordinal: 3 })
        .collect();
    let chunks = rebalance_record_group_slice_chunks(vec![queries], &windows, 4);

    assert_eq!(chunks.len(), 4);
    let mut output_indices = chunks
        .into_iter()
        .flatten()
        .map(|query| query.output_index)
        .collect::<Vec<_>>();
    output_indices.sort_unstable();
    assert_eq!(output_indices, (0..100usize).collect::<Vec<_>>());
}

#[test]
fn legacy_window_ranges_clamp_before_block_lookup()
{
    assert_eq!(clamp_window_to_sequence_len(437, 0, u32::MAX), (0, 437));
    assert_eq!(
        clamp_window_to_sequence_len(437, 1000, u32::MAX),
        (437, 437)
    );
    assert_eq!(clamp_window_to_sequence_len(437, 10, 2), (10, 10));
}

#[test]
pub fn test_sfasta_find_and_retrieve_sequence()
{
    let _ = env_logger::builder().is_test(true).try_init();
    let out_buf = Box::new(Cursor::new(Vec::new()));

    println!("1...");

    let mut in_buf = BufReader::new(
        File::open("test_data/test_convert.fasta")
            .expect("Unable to open testing file"),
    );

    let mut converter = Converter::default();
    converter
        .with_threads(6)
        .with_block_size(8 * 1024)
        .with_index();

    let mut out_buf = converter.convert(&mut in_buf, out_buf);

    println!("2...");

    if let Err(x) = out_buf.seek(SeekFrom::Start(0)) {
        panic!("Unable to seek to start of file, {x:#?}")
    };

    println!("3...");

    let mut sfasta = SfastaParser::open_from_buffer(out_buf).unwrap();
    println!("4...");
    sfasta.index_load().expect("Unable to load index");
    println!("5...");

    assert_eq!(sfasta.index_len(), Ok(3001));

    println!("Got here");

    assert_eq!(sfasta.lookup_ordinal("does-not-exist").unwrap(), None);

    assert!(
        sfasta
            .get_sequence_by_id("needle")
            .expect("Unable to find-0")
            .is_some()
    );

    let sequence = sfasta
        .get_sequence_by_id("needle_last")
        .unwrap()
        .unwrap()
        .sequence
        .unwrap();
    let sequence = std::str::from_utf8(&sequence).unwrap();
    assert!(
        "ACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATA"
            == sequence
    );
}

#[test]
pub fn test_sfasta_find_async_matches_find()
{
    let mut in_buf = BufReader::new(
        File::open("test_data/test_convert.fasta")
            .expect("Unable to open testing file"),
    );

    let mut converter = Converter::default();
    converter
        .with_threads(6)
        .with_block_size(8 * 1024)
        .with_index();

    let out_buf =
        converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
    let bytes = out_buf.into_inner();

    let mut sfasta =
        SfastaParser::open_from_buffer(Cursor::new(bytes.clone())).unwrap();
    sfasta.index_load().expect("Unable to load index");

    let sync_result = sfasta
        .get_sequence_by_id("needle")
        .expect("Unable to find needle sync");

    let path = persist_temp_sfasta(&bytes, "sfasta-find-async-parity");
    let async_result = SfastaParser::get_sequence_by_ids_parallel(
        &path,
        &["needle"],
        2,
        true,
    )
    .expect("parallel async-like lookup failed")
    .into_iter()
    .next()
    .unwrap();
    let _ = fs::remove_file(&path);

    assert_eq!(sync_result, async_result);
}

#[test]
pub fn test_sfasta_find_many_matches_find()
{
    let mut in_buf = BufReader::new(
        File::open("test_data/test_convert.fasta")
            .expect("Unable to open testing file"),
    );

    let mut converter = Converter::default();
    converter
        .with_threads(6)
        .with_block_size(8 * 1024)
        .with_index();

    let out_buf =
        converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
    let bytes = out_buf.into_inner();

    let mut sfasta =
        SfastaParser::open_from_buffer(Cursor::new(bytes.clone())).unwrap();
    sfasta.index_load().expect("Unable to load index");

    let ids = ["needle", "does-not-exist", "needle_last"];
    let results = sfasta
        .get_sequence_by_ids(&ids)
        .expect("batch lookup failed");

    let sync_needle = sfasta
        .get_sequence_by_id("needle")
        .expect("Unable to find-needle");
    let sync_last = sfasta
        .get_sequence_by_id("needle_last")
        .expect("Unable to find-needle_last");

    assert_eq!(results[0], sync_needle);
    assert!(results[1].is_none());
    assert_eq!(results[2], sync_last);
}

#[test]
pub fn test_sfasta_find_many_async_matches_find()
{
    let mut in_buf = BufReader::new(
        File::open("test_data/test_convert.fasta")
            .expect("Unable to open testing file"),
    );

    let mut converter = Converter::default();
    converter
        .with_threads(6)
        .with_block_size(8 * 1024)
        .with_index();

    let out_buf =
        converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
    let bytes = out_buf.into_inner();

    let mut sfasta =
        SfastaParser::open_from_buffer(Cursor::new(bytes.clone())).unwrap();
    sfasta.index_load().expect("Unable to load index");

    let ids = ["needle", "does-not-exist", "needle_last"];
    let path = persist_temp_sfasta(&bytes, "sfasta-find-many-async-parity");
    let async_results =
        SfastaParser::get_sequence_by_ids_parallel(&path, &ids, 2, true)
            .expect("parallel async-like lookup failed");
    let _ = fs::remove_file(&path);

    let sync_results = sfasta
        .get_sequence_by_ids(&ids)
        .expect("sync lookup failed");

    assert_eq!(async_results.len(), sync_results.len());
    assert_eq!(async_results[0].as_ref(), sync_results[0].as_ref());
    assert_eq!(async_results[1], sync_results[1]);
    assert_eq!(async_results[2].as_ref(), sync_results[2].as_ref());
}

#[test]
pub fn test_sfasta_get_sequence_by_ids_matches_find()
{
    let mut in_buf = BufReader::new(
        File::open("test_data/test_convert.fasta")
            .expect("Unable to open testing file"),
    );

    let mut converter = Converter::default();
    converter
        .with_threads(6)
        .with_block_size(8 * 1024)
        .with_index();

    let out_buf =
        converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
    let bytes = out_buf.into_inner();

    let mut sfasta =
        SfastaParser::open_from_buffer(Cursor::new(bytes.clone())).unwrap();
    sfasta.index_load().expect("Unable to load index");

    let ids = ["needle", "does-not-exist", "needle_last"];
    let batch = sfasta.get_sequence_by_ids(&ids).expect("batch failed");

    let expected = ids
        .iter()
        .map(|id| sfasta.get_sequence_by_id(id).expect("lookup failed"))
        .collect::<Vec<_>>();

    assert_eq!(batch, expected);
}

#[test]
pub fn test_sfasta_sequence_batch_and_slice_helpers()
{
    let mut in_buf = BufReader::new(
        File::open("test_data/test_convert.fasta")
            .expect("Unable to open testing file"),
    );

    let mut converter = Converter::default();
    converter
        .with_threads(4)
        .with_block_size(8 * 1024)
        .with_index();

    let out_buf =
        converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
    let bytes = out_buf.into_inner();

    let mut sfasta =
        SfastaParser::open_from_buffer(Cursor::new(bytes)).unwrap();
    sfasta.index_load().expect("Unable to load index");

    let ids = ["needle", "does-not-exist", "needle_last"];
    let batch = sfasta
        .get_sequence_bytes_by_ids(&ids)
        .expect("sequence-only batch failed");

    let needle = sfasta
        .get_sequence_by_id("needle")
        .expect("needle lookup failed")
        .expect("needle missing")
        .sequence
        .expect("needle missing sequence");
    let last = sfasta
        .get_sequence_by_id("needle_last")
        .expect("needle_last lookup failed")
        .expect("needle_last missing")
        .sequence
        .expect("needle_last missing sequence");

    assert_eq!(batch[0].as_deref(), Some(needle.as_slice()));
    assert!(batch[1].is_none());
    assert_eq!(batch[2].as_deref(), Some(last.as_slice()));

    let slices = sfasta
        .get_sequence_slices_by_ids(&[
            SequenceSliceRequest {
                id: "needle",
                start: 1,
                end: 4,
            },
            SequenceSliceRequest {
                id: "needle_last",
                start: 2,
                end: 5,
            },
            SequenceSliceRequest {
                id: "does-not-exist",
                start: 0,
                end: 3,
            },
        ])
        .expect("slice batch failed");

    assert_eq!(slices[0].as_deref(), Some(&needle[1..4]));
    assert_eq!(slices[1].as_deref(), Some(&last[2..5]));
    assert!(slices[2].is_none());
}

#[test]
pub fn test_sfasta_get_sequence_by_ids_async_matches_get_sequence_by_ids()
{
    let mut in_buf = BufReader::new(
        File::open("test_data/test_convert.fasta")
            .expect("Unable to open testing file"),
    );

    let mut converter = Converter::default();
    converter
        .with_threads(6)
        .with_block_size(8 * 1024)
        .with_index();

    let out_buf =
        converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
    let bytes = out_buf.into_inner();

    let mut sfasta =
        SfastaParser::open_from_buffer(Cursor::new(bytes.clone())).unwrap();
    sfasta.index_load().expect("Unable to load index");

    let ids = ["needle", "does-not-exist", "needle_last"];
    let path = persist_temp_sfasta(&bytes, "sfasta-sequence-async-parity");
    let batch_async =
        SfastaParser::get_sequence_by_ids_parallel(&path, &ids, 2, true)
            .expect("parallel async-like batch failed");
    let _ = fs::remove_file(&path);
    let batch_sync =
        sfasta.get_sequence_by_ids(&ids).expect("batch sync failed");

    assert_eq!(batch_async, batch_sync);
}

#[test]
pub fn test_sync_async_lookup_and_window_paths_stay_in_parity()
{
    let mut in_buf = BufReader::new(
        File::open("test_data/test_convert.fasta")
            .expect("Unable to open testing file"),
    );

    let mut converter = Converter::default();
    converter
        .with_threads(4)
        .with_block_size(8 * 1024)
        .with_index();

    let out_buf =
        converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
    let bytes = out_buf.into_inner();

    let mut sfasta =
        SfastaParser::open_from_buffer(Cursor::new(bytes.clone())).unwrap();
    sfasta.index_load().expect("Unable to load index");

    let ids = ["needle", "needle_last", "does-not-exist"];
    let sync_ordinals =
        sfasta.lookup_ordinals(&ids).expect("sync ordinals");
    let path = persist_temp_sfasta(&bytes, "sfasta-lookup-parity");
    let async_records =
        SfastaParser::get_sequence_by_ids_parallel(&path, &ids, 2, true)
            .expect("parallel async-like lookup failed");
    let _ = fs::remove_file(&path);
    let async_ordinals = async_records
        .iter()
        .zip(ids)
        .map(|(record, id)| {
            if record.is_some() {
                sfasta.lookup_ordinal(id)
            } else {
                Ok(None)
            }
        })
        .collect::<Result<Vec<_>, _>>()
        .expect("async-like ordinals");
    assert_eq!(sync_ordinals, async_ordinals);

    let sync_bytes =
        sfasta.get_sequence_bytes_by_ids(&ids).expect("sync bytes");
    let async_bytes = async_records
        .into_iter()
        .map(|record| record.and_then(|record| record.sequence))
        .collect::<Vec<_>>();
    assert_eq!(sync_bytes, async_bytes);

    let ordinals: Vec<u32> =
        sync_ordinals.iter().flatten().copied().collect();
    let requests: Vec<OrdinalSequenceSliceRequest> = ordinals
        .iter()
        .map(|ordinal| OrdinalSequenceSliceRequest {
            ordinal: *ordinal,
            start: 2,
            end: 13,
        })
        .collect();
    let sync_windows = sfasta
        .get_sequence_slices_by_ordinals(&requests)
        .expect("sync windows");
    let path = persist_temp_sfasta(&bytes, "sfasta-sync-async-parity");
    let parallel_windows =
        SfastaParser::get_sequence_slices_by_ordinals_parallel(
            &path, &requests, 2,
        )
        .expect("parallel windows");
    let _ = fs::remove_file(&path);
    assert_eq!(sync_windows, parallel_windows);
}

#[test]
pub fn test_sfasta_get_sequence_by_ids_parallel()
{
    let mut in_buf = BufReader::new(
        File::open("test_data/test_convert.fasta")
            .expect("Unable to open testing file"),
    );

    let mut converter = Converter::default();
    converter
        .with_threads(6)
        .with_block_size(8 * 1024)
        .with_index();

    let out_buf =
        converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
    let bytes = out_buf.into_inner();
    let ids = ["needle", "does-not-exist", "needle_last", "needle"];

    let mut expected_sfasta =
        SfastaParser::open_from_buffer(Cursor::new(bytes.clone())).unwrap();
    let expected = expected_sfasta
        .get_sequence_by_ids(&ids)
        .expect("Unable to compute expected");

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = env::temp_dir()
        .join(format!("sfasta-parallel-api-{now}-{}", std::process::id()));
    fs::write(&path, bytes).expect("Unable to persist temporary sfasta");

    let parallel =
        SfastaParser::get_sequence_by_ids_parallel(&path, &ids, 3, false)
            .expect("Parallel lookup failed");
    let parallel_async =
        SfastaParser::get_sequence_by_ids_parallel(&path, &ids, 4, true)
            .expect("Parallel async-like lookup failed");

    let _ = fs::remove_file(&path);

    assert_eq!(expected, parallel);
    assert_eq!(expected, parallel_async);
}

#[test]
fn record_group_parallel_workers_share_directory_and_match_sync_bytes()
{
    let mut source = Vec::new();
    let mut ids = Vec::new();
    for ordinal in 0..96usize {
        let id = format!("record-{ordinal:03}");
        let sequence = (0..96 + ordinal % 23)
            .map(|index| b"ACGTN"[(index + ordinal) % 5])
            .collect::<Vec<_>>();
        source.extend_from_slice(b">");
        source.extend_from_slice(id.as_bytes());
        source.extend_from_slice(b" synthetic\n");
        source.extend_from_slice(&sequence);
        source.push(b'\n');
        ids.push(id);
    }

    let mut profile = CompressionProfile::preset_default();
    profile.record_groups.group_target_bytes = 512;
    profile.record_groups.sequence_chunk_bytes = 64;
    let mut converter = Converter::default();
    converter
        .with_threads(1)
        .with_index()
        .with_compression_profile(profile);
    let encoded = converter
        .convert(
            &mut BufReader::new(Cursor::new(source)),
            Box::new(Cursor::new(Vec::new())),
        )
        .into_inner();
    let path = persist_temp_sfasta(
        &encoded,
        "sfasta-shared-record-group-directory",
    );

    let mut queries = ids.clone();
    queries.push("missing-record".to_string());
    queries.extend(ids[..8].iter().cloned());
    assert!(queries.len() >= PARALLEL_ID_MIN_BATCH);

    let mut session = SfastaReadSession::open_pread(&path).unwrap();
    assert!(session.fresh_worker_shares_metadata());
    let borrowed = queries.iter().map(String::as_str).collect::<Vec<_>>();
    let chunks = plan_record_group_id_chunks(
        &mut session.coordinator,
        &mut session.coordinator_reader,
        &borrowed,
        4,
    )
    .expect("plan record-group parallel work");
    assert!(chunks.iter().any(|chunk| !chunk.is_empty()));

    let mut sync =
        SfastaParser::open_from_buffer(Cursor::new(encoded.clone()))
            .expect("open synchronous fixture");
    let expected = sync
        .get_sequence_bytes_by_ids(&borrowed)
        .expect("synchronous ID bytes");
    let parallel = SfastaParser::get_sequence_bytes_by_ids_parallel(
        &path, &queries, 4, false,
    )
    .expect("parallel ID bytes");
    assert_eq!(parallel, expected);

    let ordinal_requests = (0..96u32)
        .map(|ordinal| OrdinalSequenceSliceRequest {
            ordinal,
            start: ordinal % 11,
            end: ordinal % 11 + 37,
        })
        .collect::<Vec<_>>();
    let expected_windows = sync
        .get_sequence_slices_by_ordinals(&ordinal_requests)
        .expect("synchronous ordinal windows");
    let parallel_windows =
        SfastaParser::get_sequence_slices_by_ordinals_parallel(
            &path,
            &ordinal_requests,
            4,
        )
        .expect("parallel ordinal windows");
    assert_eq!(parallel_windows, expected_windows);

    let _ = fs::remove_file(&path);
}

#[test]
pub fn test_parse_multiple_blocks()
{
    let _ = env_logger::builder().is_test(true).try_init();
    let out_buf = Box::new(Cursor::new(Vec::new()));

    let mut in_buf = BufReader::new(
        File::open("test_data/test_sequence_conversion.fasta")
            .expect("Unable to open testing file"),
    );

    let mut converter = Converter::default();
    converter.with_threads(6).with_block_size(512).with_index();

    let mut out_buf = converter.convert(&mut in_buf, out_buf);

    if let Err(x) = out_buf.seek(SeekFrom::Start(0)) {
        panic!("Unable to seek to start of file, {x:#?}")
    };

    // NOTE: benchmark async + sync sequence loading paths with both
    // prefetch settings.
    let mut sfasta = SfastaParser::open_from_buffer(out_buf).unwrap();
    sfasta.index_load().expect("Unable to load index");
    assert!(sfasta.index_len() == Ok(10));

    let sequence = sfasta
        .get_sequence_by_id("test")
        .unwrap()
        .unwrap()
        .sequence
        .unwrap();
    println!("'test' Sequence length: {}", sequence.len());

    let sequence = sfasta
        .get_sequence_by_id("test3")
        .unwrap()
        .unwrap()
        .sequence
        .unwrap();
    let sequence = std::str::from_utf8(&sequence).unwrap();

    let sequence = sequence.trim();

    println!("'test3' Sequence length: {}", sequence.len());
    let last_ten = sequence.len() - 10;
    // println!("{:#?}", &sequence[last_ten..].as_bytes());
    println!("{:#?}", &sequence[last_ten..]);

    println!("{:#?}", &sequence[0..100]);
    assert!(
        &sequence[0..100]
            == "ATGCGATCCGCCCTTTCATGACTCGGGTCATCCAGCTCAATAACACAGACTATTTTATTGTTCTTCTTTGAAACCAGAACATAATCCATTGCCATGCCAT"
    );
    assert!(
        &sequence[48000..48100]
            == "AACCGGCAGGTTGAATACCAGTATGACTGTTGGTTATTACTGTTGAAATTCTCATGCTTACCACCGCGGAATAACACTGGCGGTATCATGACCTGCCGGT"
    );
    // Last 10

    assert!(&sequence[last_ten..] == "ATGTACAGCG");
    assert_eq!(sequence.len(), 48598);
}

#[test]
pub fn test_find_does_not_trigger_infinite_loops()
{
    let out_buf = Box::new(Cursor::new(Vec::new()));

    let mut in_buf = BufReader::new(
        File::open("test_data/test_sequence_conversion.fasta")
            .expect("Unable to open testing file"),
    );

    let mut converter = Converter::default();
    converter.with_block_size(512).with_threads(1);

    let mut out_buf = converter.convert(&mut in_buf, out_buf);

    if let Err(x) = out_buf.seek(SeekFrom::Start(0)) {
        panic!("Unable to seek to start of file, {x:#?}")
    };

    let mut sfasta = SfastaParser::open_from_buffer(out_buf).unwrap();
    sfasta.index_load().expect("Unable to load index");
    println!("Index len: {:#?}", sfasta.index_len());
    assert!(sfasta.index_len() == Ok(10));

    assert!(sfasta.get_sequence_by_id("test3").unwrap().is_some());

    assert!(sfasta.get_sequence_by_id("test").unwrap().is_some());
    assert!(sfasta.get_sequence_by_id("test2").unwrap().is_some());
    assert!(sfasta.get_sequence_by_id("test3").unwrap().is_some());
    assert!(sfasta.get_sequence_by_id("test4").unwrap().is_some());
    assert!(sfasta.get_sequence_by_id("test5").unwrap().is_some());
}

#[test]
pub fn test_read_metadata_rejects_legacy_marker()
{
    let mut input = Cursor::new(vec![0]);
    let err = read_metadata(&mut input).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn compact_length_sampler_matches_expanded_seeded_sampling()
{
    let mut compact = CompactOrdinalLengths::new();
    compact
        .push_fixed(0, 3, 8)
        .expect("append fixed eligible run");
    compact
        .push_explicit(vec![(3, 5), (5, 11)])
        .expect("append variable eligible records");
    compact
        .push_fixed(7, 2, 9)
        .expect("append second fixed eligible run");
    let expanded = (0..compact.len())
        .map(|index| {
            let (ordinal, len) =
                compact.get(index).expect("eligible record");
            OrdinalLength { ordinal, len }
        })
        .collect::<Vec<_>>();

    let expanded_sample =
        sample_windows_from_eligible_lengths(&expanded, 512, 4, 91)
            .expect("sample expanded pool");
    let compact_sample =
        sample_windows_from_compact_eligible_lengths(&compact, 512, 4, 91)
            .expect("sample compact pool");

    assert_eq!(compact_sample, expanded_sample);
}

#[test]
fn indexed_length_sampler_matches_expanded_seeded_sampling()
{
    const RECORDS: u32 = 65_537;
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
    .with_hash_index(false);
    let mut lengths = Vec::with_capacity(RECORDS as usize);
    let mut encoded = Cursor::new(Vec::new());
    for ordinal in 0..RECORDS {
        let len = 3 + ordinal.wrapping_mul(37) % 97;
        lengths.push(len);
        writer
            .push(
                &mut encoded,
                RecordGroupRecord {
                    sequence: vec![b'A'; len as usize],
                    ..RecordGroupRecord::default()
                },
            )
            .expect("write indexed length fixture");
    }
    let section_offset = writer
        .finish(&mut encoded)
        .expect("finish indexed length fixture");
    let encoded = encoded.into_inner();
    let mut metadata_reader = Cursor::new(encoded.clone());
    let store =
        RecordGroupStore::from_reader(&mut metadata_reader, section_offset)
            .expect("open indexed length fixture");
    assert!(store.has_ordinal_length_index());

    let mut sfasta = Sfasta {
        buf: Some(RwLock::new(Box::new(BufReader::new(Cursor::new(
            encoded,
        ))))),
        record_groups: Some(store),
        ..Sfasta::default()
    };
    let requested = [RECORDS - 1, 0, 1024, 1023, RECORDS];
    let expected_lens = requested
        .iter()
        .map(|&ordinal| {
            lengths.get(ordinal as usize).map(|&len| len as usize)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        sfasta
            .sequence_lens_by_ordinals(&requested)
            .expect("batch indexed lengths"),
        expected_lens,
    );

    for required_len in [0, 3, 17, 73, 99, 100] {
        let eligible = lengths
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, len)| *len >= required_len)
            .map(|(ordinal, len)| OrdinalLength {
                ordinal: ordinal as u32,
                len,
            })
            .collect::<Vec<_>>();
        for seed in [0, 1, 91, u64::MAX] {
            let expected = sample_windows_from_eligible_lengths(
                &eligible, 257, 3, seed,
            )
            .expect("sample expanded length pool");
            let actual = sfasta
                .sample_windows_by_length(257, 3, required_len, seed)
                .expect("sample indexed length pool");
            assert_eq!(actual, expected);
        }
    }
    assert!(
        sfasta
            .sample_windows_by_length(0, 7, 5, 11)
            .unwrap()
            .is_empty()
    );
    sfasta
        .validate_ordinal_length_index()
        .expect("validate indexed lengths");
}

#[test]
fn test_ordinal_metadata_accessors()
{
    let source =
        b">test alpha header\nACGTACGTACGT\n>test2 beta header\nGGGTTTAAA\n"
            .to_vec();
    let mut in_buf =
        std::io::BufReader::new(std::io::Cursor::new(source.clone()));
    let mut converter = crate::conversion::Converter::default();
    converter.with_threads(1).with_index();
    let mut out_buf = converter
        .convert(&mut in_buf, Box::new(std::io::Cursor::new(Vec::new())));
    out_buf
        .seek(std::io::SeekFrom::Start(0))
        .expect("Unable to rewind converted buffer");
    let mut sfasta = SfastaParser::open_from_buffer(out_buf)
        .expect("Unable to open converted sfasta");
    sfasta.index_load().expect("Unable to load index");

    assert_eq!(sfasta.sequence_count(), 2);
    assert_eq!(sfasta.sequence_len_by_ordinal(0).unwrap(), Some(12));
    assert_eq!(sfasta.sequence_len_by_ordinal(999).unwrap(), None);

    let lens = sfasta.sequence_lens_by_ordinals(&[0, 1, 999]).unwrap();
    assert_eq!(lens[0], Some(12));
    assert_eq!(lens[1], Some(9));
    assert_eq!(lens[2], None);

    let ids = sfasta.get_ids_by_ordinals(&[0, 1, 999]).unwrap();
    assert_eq!(ids[0].as_deref(), Some("test"));
    assert_eq!(ids[1].as_deref(), Some("test2"));
    assert_eq!(ids[2], None);

    let window = sfasta
        .get_sequence_window_by_ordinal(0, 1, 5)
        .expect("window lookup failed")
        .expect("missing ordinal 0");
    let full = sfasta
        .get_sequence_by_index(0)
        .expect("sequence lookup failed")
        .expect("missing sequence")
        .sequence
        .expect("missing sequence payload");
    assert_eq!(window, full[1..5].to_vec());

    let eligible = sfasta.eligible_ordinals_by_min_len(10).unwrap();
    assert_eq!(eligible, vec![0]);

    let sampled = sfasta.sample_windows_by_length(4, 4, 8, 7).unwrap();
    assert_eq!(sampled.len(), 4);
    for request in sampled {
        let len = sfasta
            .sequence_len_by_ordinal(request.ordinal)
            .unwrap()
            .unwrap() as u32;
        assert_eq!(request.end - request.start, 4);
        assert!(request.end <= len);
    }

    let path =
        std::env::temp_dir().join("sfasta_ml_sampling_roundtrip.sfasta");
    let mut in_buf =
        std::io::BufReader::new(std::io::Cursor::new(source.clone()));
    let mut converter = crate::conversion::Converter::default();
    converter.with_threads(1).with_index();
    let out_buf = converter
        .convert(&mut in_buf, Box::new(std::io::Cursor::new(Vec::new())));
    std::fs::write(&path, out_buf.into_inner())
        .expect("Unable to persist temporary sfasta");
    let sampled_parallel =
        SfastaParser::sample_sequence_windows_by_length_parallel(
            &path, 4, 4, 8, 7, 2,
        )
        .expect("parallel sample+fetch failed");
    assert_eq!(sampled_parallel.len(), 4);
    for (request, sequence) in sampled_parallel {
        let seq = sequence.expect("missing sampled sequence");
        assert_eq!(seq.len(), (request.end - request.start) as usize);
    }
    let _ = std::fs::remove_file(path);
}
