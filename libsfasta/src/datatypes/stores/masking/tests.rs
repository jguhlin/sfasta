use super::*;

use std::sync::Arc;

#[test]
fn test_masking_basics()
{
    let seq = b"actgACTG";
    let value: Vec<bool> = seq.iter().map(|x| x >= &b'Z').collect();
    assert!(
        value == vec![true, true, true, true, false, false, false, false]
    );
}

#[test]
fn test_mask_encoding_prefers_intervals_for_runs()
{
    let seq = b"AAAAaaaaAAAAaaaaAAAA";
    let payload = encode_mask_payload(seq).expect("mask payload");
    assert_eq!(payload[0], MASK_ENCODING_INTERVALS);
}

#[test]
fn test_mask_encoding_dense_roundtrip()
{
    let seq = b"aAaAaAaA";
    let payload = encode_mask_payload(seq).expect("mask payload");
    assert_eq!(payload[0], MASK_ENCODING_DENSE);
}

#[test]
fn parsed_interval_window_handles_run_boundaries()
{
    let intervals = [(4, 8), (16, 20)];

    let mut before = *b"AAAA";
    apply_interval_window(24, &intervals, 0, &mut before);
    assert_eq!(&before, b"AAAA");

    let mut first_overlap = *b"AAAAAA";
    apply_interval_window(24, &intervals, 3, &mut first_overlap);
    assert_eq!(&first_overlap, b"AaaaaA");

    let mut both_runs = *b"AAAAAAAAAAAA";
    apply_interval_window(24, &intervals, 6, &mut both_runs);
    assert_eq!(&both_runs, b"aaAAAAAAAAaa");

    let mut between = *b"AAAAAAAA";
    apply_interval_window(24, &intervals, 8, &mut between);
    assert_eq!(&between, b"AAAAAAAA");

    let mut after = *b"AAAA";
    apply_interval_window(24, &intervals, 20, &mut after);
    assert_eq!(&after, b"AAAA");
}

fn interval_cache_entry(block: u32) -> IntervalMaskCacheEntry
{
    IntervalMaskCacheEntry {
        loc: vec![Loc::new(block, 0, 8)],
        seq_len: 32,
        intervals: vec![(4, 8)],
    }
}

#[test]
fn interval_cache_enforces_entry_and_byte_bounds()
{
    let mut entry_limited = IntervalMaskCache::new(2, usize::MAX);
    for block in 1..=3 {
        entry_limited.insert(interval_cache_entry(block));
    }
    assert_eq!(entry_limited.entries.len(), 2);
    assert_eq!(entry_limited.entries[0].loc[0].block, 2);
    assert_eq!(entry_limited.entries[1].loc[0].block, 3);

    let entry_bytes = interval_cache_entry(1).accounted_bytes();
    let byte_limit = entry_bytes * 2;
    let mut byte_limited = IntervalMaskCache::new(8, byte_limit);
    for block in 1..=3 {
        byte_limited.insert(interval_cache_entry(block));
    }
    assert_eq!(byte_limited.entries.len(), 2);
    assert!(byte_limited.accounted_bytes <= byte_limit);
    assert_eq!(byte_limited.entries[0].loc[0].block, 2);

    let mut rejects_oversize = IntervalMaskCache::new(8, entry_bytes - 1);
    rejects_oversize.insert(interval_cache_entry(1));
    assert!(rejects_oversize.entries.is_empty());
    assert_eq!(rejects_oversize.accounted_bytes, 0);
}

#[test]
fn test_masking()
{
    let mut buffer = vec![0x0];
    buffer.reserve(64 * 1024);
    let output_buffer = Arc::new(std::sync::Mutex::new(Box::new(
        std::io::Cursor::new(buffer),
    )));

    // Move cursor to 1
    output_buffer
        .lock()
        .unwrap()
        .seek(std::io::SeekFrom::Start(1))
        .unwrap();

    let mut output_worker = crate::io::worker::Worker::new(output_buffer)
        .with_buffer_size(1024);
    output_worker.start();

    let output_queue = output_worker.get_queue();

    let mut compression_workers = CompressionWorker::new()
        .with_buffer_size(16)
        .with_threads(1_u16)
        .with_output_queue(Arc::clone(&output_queue));

    compression_workers.start();
    let compression_workers = Arc::new(compression_workers);

    let mut masking = MaskingStoreBuilder::default()
        .with_compression_worker(Arc::clone(&compression_workers));
    let test_seqs = vec![
        "ATCGGGGCAACTACTACGATCAcccccccccaccatgcacatcatctacAAAActcgacaAcatcgacgactacgaa",
        "aaaaaaaaaaaaTACTACGATCAcccccccccaccatgcacatcatctacAAAActcgacaAcatcgacgactACGA",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAaaaaaaaaaaaaaAAAAAAAAAAAAAAAAA",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaTAa",
    ];

    let seq = test_seqs[0].as_bytes();
    let loc = masking.add(seq.to_vec());

    for _ in 0..1000 {
        (0..test_seqs.len()).for_each(|i| {
            let seq = test_seqs[i].as_bytes();
            masking.add(seq.to_vec());
        });
    }

    let seq = test_seqs[0].as_bytes();
    let _loc2 = masking.add(seq.to_vec());

    let seq = test_seqs[3].as_bytes();
    let loc3 = masking.add(seq.to_vec());
    assert!(loc3 != vec![]);

    for _ in 0..1000 {
        (0..test_seqs.len()).for_each(|i| {
            let seq = test_seqs[i].as_bytes();
            masking.add(seq.to_vec());
        });
    }

    // compression_workers.shutdown();
    println!("Finalizing masking store...");
    masking
        .finalize()
        .expect("Failed to finalize masking store");
    std::thread::sleep(std::time::Duration::from_millis(500));

    println!("Masking store finalized, now doing output worker...");
    output_worker.shutdown();

    // NOTE: This pause was previously used as a temporary async delay.
    std::thread::sleep(std::time::Duration::from_millis(500));

    let mut output_buffer = output_worker.into_inner();

    masking
        .write_block_locations(&mut output_buffer)
        .expect("Failed to write block locations");
    let pos = output_buffer.stream_position().unwrap();
    masking.write_header(pos, &mut output_buffer);

    println!("Got it opening now");

    let mut masking =
        Masking::from_buffer(&mut output_buffer, pos).unwrap();

    let mut seq = test_seqs[0].as_bytes().to_vec();
    masking.mask_sequence(&mut output_buffer, &loc, &mut seq);
    // Print out as text
    println!("{}", std::str::from_utf8(&seq).unwrap());
    assert!(seq == test_seqs[0].as_bytes());
}

#[test]
fn test_mask_sequence_slice_dense()
{
    let mut buffer = vec![0x0];
    buffer.reserve(64 * 1024);
    let output_buffer = Arc::new(std::sync::Mutex::new(Box::new(
        std::io::Cursor::new(buffer),
    )));

    output_buffer
        .lock()
        .unwrap()
        .seek(std::io::SeekFrom::Start(1))
        .unwrap();

    let mut output_worker = crate::io::worker::Worker::new(output_buffer)
        .with_buffer_size(1024);
    output_worker.start();

    let output_queue = output_worker.get_queue();
    let mut compression_workers = CompressionWorker::new()
        .with_buffer_size(16)
        .with_threads(1_u16)
        .with_output_queue(Arc::clone(&output_queue));
    compression_workers.start();
    let compression_workers = Arc::new(compression_workers);

    let mut masking = MaskingStoreBuilder::default()
        .with_compression_worker(Arc::clone(&compression_workers));
    let loc = masking.add(b"AaAaAaAaAaAa".to_vec());
    masking
        .finalize()
        .expect("Failed to finalize masking store");
    output_worker.shutdown();
    let mut output_buffer = output_worker.into_inner();
    masking
        .write_block_locations(&mut output_buffer)
        .expect("Failed to write block locations");
    let pos = output_buffer.stream_position().unwrap();
    masking.write_header(pos, &mut output_buffer);

    let mut masking =
        Masking::from_buffer(&mut output_buffer, pos).unwrap();
    let mut seq = b"AAAAAAAA".to_vec();
    masking.mask_sequence_slice(&mut output_buffer, &loc, 2, &mut seq);
    assert_eq!(seq, b"AaAaAaAa");
}

#[test]
fn test_mask_sequence_slice_reuses_parsed_intervals()
{
    let mut buffer = vec![0x0];
    buffer.reserve(64 * 1024);
    let output_buffer = Arc::new(std::sync::Mutex::new(Box::new(
        std::io::Cursor::new(buffer),
    )));

    output_buffer
        .lock()
        .unwrap()
        .seek(std::io::SeekFrom::Start(1))
        .unwrap();

    let mut output_worker = crate::io::worker::Worker::new(output_buffer)
        .with_buffer_size(1024);
    output_worker.start();

    let output_queue = output_worker.get_queue();
    let mut compression_workers = CompressionWorker::new()
        .with_buffer_size(16)
        .with_threads(1_u16)
        .with_output_queue(Arc::clone(&output_queue));
    compression_workers.start();
    let compression_workers = Arc::new(compression_workers);

    let source = b"AAAAaaaaAAAAAAAAaaaaAAAA";
    let mut builder = MaskingStoreBuilder::default()
        .with_compression_worker(Arc::clone(&compression_workers));
    let loc = builder.add(source.to_vec());
    builder
        .finalize()
        .expect("Failed to finalize masking store");
    output_worker.shutdown();
    let mut output_buffer = output_worker.into_inner();
    builder
        .write_block_locations(&mut output_buffer)
        .expect("Failed to write block locations");
    let pos = output_buffer.stream_position().unwrap();
    builder.write_header(pos, &mut output_buffer);

    let mut masking =
        Masking::from_buffer(&mut output_buffer, pos).unwrap();
    let mut first = vec![b'A'; 18];
    masking.mask_sequence_slice(&mut output_buffer, &loc, 3, &mut first);
    assert_eq!(first.as_slice(), &source[3..21]);
    assert_eq!(masking.interval_cache.entries.len(), 1);

    let mut second = vec![b'A'; 6];
    masking.mask_sequence_slice(&mut output_buffer, &loc, 15, &mut second);
    assert_eq!(second.as_slice(), &source[15..21]);
    assert_eq!(masking.interval_cache.entries.len(), 1);
    assert!(
        masking.interval_cache.accounted_bytes
            <= INTERVAL_MASK_CACHE_MAX_BYTES
    );
}

#[test]
fn slice_locs_spans_only_the_requested_logical_range()
{
    let loc = [Loc::new(3, 10, 4), Loc::new(4, 0, 5), Loc::new(5, 0, 6)];
    let sliced = slice_locs(&loc, 2, 9);
    assert_eq!(
        sliced,
        vec![Loc::new(3, 12, 2), Loc::new(4, 0, 5), Loc::new(5, 0, 2),]
    );
}
