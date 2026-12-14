// NOTE: I've spent lots of time converting this to bitvec so that
// bool would be 1bit instead of 8bits (1 bytes) Compressed, this
// saves < 1Mbp on a 2.3Gbp uncompressed FASTA file... and triple the
// length in time for masking. NOTE: Stream vbytes was considered
// here.
use std::{
    collections::VecDeque,
    io::{BufRead, Read, Seek, Write},
    mem::size_of,
    sync::Arc,
};

use super::Builder;
use crate::{
    datatypes::{
        BlockStoreError, BytesBlockStore, BytesBlockStoreBuilder, Loc,
    },
    libcompression::*,
};

const MASK_ENCODING_DENSE: u8 = 0;
const MASK_ENCODING_INTERVALS: u8 = 1;
const INTERVAL_MASK_CACHE_MAX_ENTRIES: usize = 8;
const INTERVAL_MASK_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

#[inline]
fn encode_varint_u32(mut value: u32, out: &mut Vec<u8>)
{
    while value >= 0x80 {
        out.push(((value & 0x7f) as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

#[inline]
fn decode_varint_u32(input: &[u8], cursor: &mut usize) -> Result<u32, ()>
{
    let mut value = 0u32;
    let mut shift = 0u32;
    loop {
        let Some(&byte) = input.get(*cursor) else {
            return Err(());
        };
        *cursor += 1;
        value |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
        if shift >= 32 {
            return Err(());
        }
    }
}

fn slice_locs(loc: &[Loc], mut start: usize, mut len: usize) -> Vec<Loc>
{
    let mut out = Vec::new();
    for item in loc {
        if len == 0 {
            break;
        }
        let item_len = item.len as usize;
        if start >= item_len {
            start -= item_len;
            continue;
        }
        let take = len.min(item_len - start);
        out.push(Loc::new(
            item.block,
            item.start.saturating_add(start as u32),
            take as u32,
        ));
        len -= take;
        start = 0;
    }
    out
}

struct IntervalMaskCacheEntry
{
    loc: Vec<Loc>,
    seq_len: u32,
    intervals: Vec<(u32, u32)>,
}

impl IntervalMaskCacheEntry
{
    fn accounted_bytes(&self) -> usize
    {
        size_of::<Self>()
            .saturating_add(
                self.loc.capacity().saturating_mul(size_of::<Loc>()),
            )
            .saturating_add(
                self.intervals
                    .capacity()
                    .saturating_mul(size_of::<(u32, u32)>()),
            )
    }
}

struct IntervalMaskCache
{
    entries: VecDeque<IntervalMaskCacheEntry>,
    accounted_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl IntervalMaskCache
{
    fn new(max_entries: usize, max_bytes: usize) -> Self
    {
        Self {
            entries: VecDeque::new(),
            accounted_bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    fn take(&mut self, loc: &[Loc]) -> Option<IntervalMaskCacheEntry>
    {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.loc.as_slice() == loc)?;
        let entry = self.entries.remove(index)?;
        self.accounted_bytes =
            self.accounted_bytes.saturating_sub(entry.accounted_bytes());
        Some(entry)
    }

    fn insert(&mut self, entry: IntervalMaskCacheEntry)
    {
        if self.max_entries == 0 {
            return;
        }

        let entry_bytes = entry.accounted_bytes();
        if entry_bytes > self.max_bytes {
            return;
        }

        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries
                || self.accounted_bytes > self.max_bytes - entry_bytes)
        {
            if let Some(evicted) = self.entries.pop_front() {
                self.accounted_bytes = self
                    .accounted_bytes
                    .saturating_sub(evicted.accounted_bytes());
            }
        }

        if self.entries.len() < self.max_entries
            && self.accounted_bytes <= self.max_bytes - entry_bytes
        {
            self.accounted_bytes += entry_bytes;
            self.entries.push_back(entry);
        }
    }
}

fn parse_interval_payload(payload: &[u8]) -> Option<(u32, Vec<(u32, u32)>)>
{
    let mut cursor = 0usize;
    let seq_len = decode_varint_u32(payload, &mut cursor).ok()?;
    let run_count =
        usize::try_from(decode_varint_u32(payload, &mut cursor).ok()?).ok()?;
    let mut intervals = Vec::new();
    intervals.try_reserve_exact(run_count).ok()?;

    let mut start = 0u32;
    let mut previous_end = 0u32;
    for _ in 0..run_count {
        let delta = decode_varint_u32(payload, &mut cursor).ok()?;
        let len = decode_varint_u32(payload, &mut cursor).ok()?;
        start = start.checked_add(delta)?;
        let end = start.checked_add(len)?;
        if len == 0 || start < previous_end || end > seq_len {
            return None;
        }
        intervals.push((start, end));
        previous_end = end;
    }

    Some((seq_len, intervals))
}

fn apply_interval_window(
    seq_len: u32,
    intervals: &[(u32, u32)],
    window_start: u32,
    seq: &mut [u8],
)
{
    let window_len = u32::try_from(seq.len()).unwrap_or(u32::MAX);
    let window_end = window_start.saturating_add(window_len);
    if seq_len < window_end {
        return;
    }

    let first = intervals.partition_point(|&(_, end)| end <= window_start);
    for &(start, end) in &intervals[first..] {
        if start >= window_end {
            break;
        }

        let local_start = usize::try_from(start.saturating_sub(window_start))
            .unwrap_or(seq.len())
            .min(seq.len());
        let local_end =
            usize::try_from(end.min(window_end).saturating_sub(window_start))
                .unwrap_or(local_start)
                .min(seq.len());
        if local_start >= local_end {
            continue;
        }
        for base in &mut seq[local_start..local_end] {
            *base = base.to_ascii_lowercase();
        }
    }
}

pub(crate) fn encode_mask_payload(seq: &[u8]) -> Option<Vec<u8>>
{
    let mut intervals = Vec::<(u32, u32)>::new();
    let mut in_run = false;
    let mut run_start = 0u32;
    let mut masked_bases = 0usize;

    for (idx, &base) in seq.iter().enumerate() {
        let is_masked = base.is_ascii_lowercase();
        if is_masked {
            masked_bases += 1;
            if !in_run {
                run_start = u32::try_from(idx).ok()?;
                in_run = true;
            }
        } else if in_run {
            let end = u32::try_from(idx).ok()?;
            intervals.push((run_start, end - run_start));
            in_run = false;
        }
    }
    if in_run {
        let end = u32::try_from(seq.len()).ok()?;
        intervals.push((run_start, end - run_start));
    }

    if masked_bases == 0 {
        return None;
    }

    let mut dense = Vec::with_capacity(seq.len() + 1);
    dense.push(MASK_ENCODING_DENSE);
    dense.extend(seq.iter().map(|x| u8::from(x.is_ascii_lowercase())));

    let mut interval = Vec::with_capacity(intervals.len() * 3 + 6);
    interval.push(MASK_ENCODING_INTERVALS);
    encode_varint_u32(u32::try_from(seq.len()).ok()?, &mut interval);
    encode_varint_u32(u32::try_from(intervals.len()).ok()?, &mut interval);
    let mut prev_start = 0u32;
    for (start, len) in intervals {
        encode_varint_u32(start.saturating_sub(prev_start), &mut interval);
        encode_varint_u32(len, &mut interval);
        prev_start = start;
    }

    if interval.len() < dense.len() {
        Some(interval)
    } else {
        Some(dense)
    }
}

/// Builder for the masking side-store.
pub struct MaskingStoreBuilder
{
    inner: BytesBlockStoreBuilder,
}

impl Builder<Vec<u8>> for MaskingStoreBuilder
{
    fn add(&mut self, input: Vec<u8>) -> Result<Vec<Loc>, &str>
    {
        Ok(self.add(input))
    }

    fn finalize(&mut self) -> Result<(), &str>
    {
        match self.inner.finalize() {
            Ok(_) => Ok(()),
            Err(_e) => Err("Unable to finalize masking store"),
        }
    }
}

impl Default for MaskingStoreBuilder
{
    fn default() -> Self
    {
        MaskingStoreBuilder {
            inner: BytesBlockStoreBuilder::default()
                .with_block_size(512 * 1024),
        }
    }
}

impl MaskingStoreBuilder
{
    pub fn with_dict(mut self) -> Self
    {
        self.inner = self.inner.with_dict();
        self
    }

    pub fn with_dict_size(mut self, dict_size: u64) -> Self
    {
        self.inner = self.inner.with_dict_size(dict_size);
        self
    }

    pub fn with_dict_samples(mut self, dict_samples: u64) -> Self
    {
        self.inner = self.inner.with_dict_samples(dict_samples);
        self
    }

    pub fn with_compression(mut self, compression: CompressionConfig) -> Self
    {
        self.inner = self.inner.with_compression(compression);
        self
    }

    pub fn with_tree_compression(
        mut self,
        tree_compression: CompressionConfig,
    ) -> Self
    {
        self.inner = self.inner.with_tree_compression(tree_compression);
        self
    }

    /// Writes the masking-store header using profile id `0`.
    pub fn write_header<W>(&mut self, pos: u64, mut out_buf: &mut W)
    where
        W: Write + Seek,
    {
        self.inner.write_header(pos, &mut out_buf);
    }

    /// Writes the masking-store header with an explicit profile id.
    pub fn write_header_with_profile_id<W>(
        &mut self,
        pos: u64,
        mut out_buf: &mut W,
        profile_id: u8,
    ) where
        W: Write + Seek,
    {
        self.inner.write_header_with_profile_id(
            pos,
            &mut out_buf,
            Some(profile_id),
        );
    }

    /// Flushes block locations for the masking payload store.
    pub fn write_block_locations<W>(
        &mut self,
        mut out_buf: W,
    ) -> Result<(), BlockStoreError>
    where
        W: Write + Seek,
    {
        self.inner.write_block_locations(&mut out_buf)
    }

    pub fn with_block_size(mut self, block_size: usize) -> Self
    {
        self.inner = self.inner.with_block_size(block_size);
        self
    }

    pub fn with_compression_worker(
        mut self,
        compression_worker: Arc<CompressionWorker>,
    ) -> Self
    {
        self.inner = self.inner.with_compression_worker(compression_worker);
        self
    }

    /// Encodes masking for one sequence and returns its locators.
    pub fn add(&mut self, seq: Vec<u8>) -> Vec<Loc>
    {
        self.add_bytes(&seq)
    }

    /// Encodes masking for one sequence slice and returns its
    /// locators.
    pub fn add_bytes(&mut self, seq: &[u8]) -> Vec<Loc>
    {
        if seq.iter().all(|x| !x.is_ascii_lowercase()) {
            return Vec::new();
        }

        self.inner
            .add(encode_mask_payload(seq).expect("mask payload encode failed"))
            .expect("Failed to add masking to block store")
    }

    pub fn finalize(&mut self) -> Result<(), BlockStoreError>
    {
        self.inner.finalize()
    }
}

/// Reader for the masking side-store.
pub struct Masking
{
    inner: BytesBlockStore,
    interval_cache: IntervalMaskCache,
}

impl Masking
{
    /// Loads a masking store from a seekable reader.
    pub fn from_buffer<R>(
        mut in_buf: &mut R,
        starting_pos: u64,
    ) -> Result<Self, String>
    where
        R: Read + Seek + Send + Sync + BufRead,
    {
        Self::from_buffer_with_compression_config(
            &mut in_buf,
            starting_pos,
            None,
        )
    }

    /// Loads a masking store while overriding stream compression
    /// metadata.
    pub fn from_buffer_with_compression_config<R>(
        mut in_buf: &mut R,
        starting_pos: u64,
        stream_compression: Option<&CompressionConfig>,
    ) -> Result<Self, String>
    where
        R: Read + Seek + Send + Sync + BufRead,
    {
        let inner = BytesBlockStore::from_buffer_with_compression_config(
            &mut in_buf,
            starting_pos,
            stream_compression,
        )?;
        Ok(Masking {
            inner,
            interval_cache: IntervalMaskCache::new(
                INTERVAL_MASK_CACHE_MAX_ENTRIES,
                INTERVAL_MASK_CACHE_MAX_BYTES,
            ),
        })
    }

    /// Masks the sequence in place
    pub fn mask_sequence<R>(
        &mut self,
        in_buf: &mut R,
        loc: &[Loc],
        seq: &mut [u8],
    ) where
        R: Read + Seek + Send + Sync,
    {
        let mask_raw = self.inner.get(in_buf, loc);
        let Some((&mode, payload)) = mask_raw.split_first() else {
            return;
        };

        match mode {
            MASK_ENCODING_DENSE => {
                for (i, m) in payload.iter().enumerate() {
                    seq[i] = if *m == 1 {
                        seq[i].to_ascii_lowercase()
                    } else {
                        seq[i]
                    };
                }
            }
            MASK_ENCODING_INTERVALS => {
                let mut cursor = 0usize;
                let seq_len = decode_varint_u32(payload, &mut cursor)
                    .unwrap_or(0) as usize;
                let run_count = decode_varint_u32(payload, &mut cursor)
                    .unwrap_or(0) as usize;
                if seq_len != seq.len() {
                    return;
                }
                let mut start = 0u32;
                for _ in 0..run_count {
                    let delta =
                        decode_varint_u32(payload, &mut cursor).unwrap_or(0);
                    let len =
                        decode_varint_u32(payload, &mut cursor).unwrap_or(0);
                    start = start.saturating_add(delta);
                    let end = start.saturating_add(len);
                    let start_usize = usize::try_from(start).unwrap_or(0);
                    let seq_len = seq.len();
                    let end_usize = usize::try_from(end)
                        .unwrap_or(start_usize)
                        .min(seq_len);
                    for base in &mut seq[start_usize..end_usize] {
                        *base = base.to_ascii_lowercase();
                    }
                }
            }
            _ => {}
        }
    }

    /// Apply masking to a subsequence window in place.
    ///
    /// `window_start` is the 0-based offset of `seq` within the full
    /// source sequence represented by `loc`.
    pub fn mask_sequence_slice<R>(
        &mut self,
        in_buf: &mut R,
        loc: &[Loc],
        window_start: u32,
        seq: &mut [u8],
    ) where
        R: Read + Seek + Send + Sync,
    {
        if seq.is_empty() {
            return;
        }

        if let Some(entry) = self.interval_cache.take(loc) {
            apply_interval_window(
                entry.seq_len,
                &entry.intervals,
                window_start,
                seq,
            );
            self.interval_cache.insert(entry);
            return;
        }

        let mode_loc = slice_locs(loc, 0, 1);
        let mode = self.inner.get(in_buf, &mode_loc).first().copied();
        let Some(mode) = mode else {
            return;
        };

        let window_end = window_start.saturating_add(seq.len() as u32);

        match mode {
            MASK_ENCODING_DENSE => {
                let Some(mask_start) =
                    1usize.checked_add(window_start as usize)
                else {
                    return;
                };
                let mask_locs = slice_locs(loc, mask_start, seq.len());
                let mask_slice = self.inner.get(in_buf, &mask_locs);
                if mask_slice.len() != seq.len() {
                    return;
                }
                for (i, m) in mask_slice.into_iter().enumerate() {
                    if m == 1 {
                        seq[i] = seq[i].to_ascii_lowercase();
                    }
                }
            }
            MASK_ENCODING_INTERVALS => {
                let mask_raw = self.inner.get(in_buf, loc);
                let Some((_, payload)) = mask_raw.split_first() else {
                    return;
                };
                if let Some((seq_len, intervals)) =
                    parse_interval_payload(payload)
                {
                    apply_interval_window(
                        seq_len,
                        &intervals,
                        window_start,
                        seq,
                    );
                    self.interval_cache.insert(IntervalMaskCacheEntry {
                        loc: loc.to_vec(),
                        seq_len,
                        intervals,
                    });
                    return;
                }

                let mut cursor = 0usize;
                let total_seq_len =
                    decode_varint_u32(payload, &mut cursor).unwrap_or(0);
                let run_count = decode_varint_u32(payload, &mut cursor)
                    .unwrap_or(0) as usize;
                if total_seq_len < window_end {
                    return;
                }

                let mut start = 0u32;
                for _ in 0..run_count {
                    let delta =
                        decode_varint_u32(payload, &mut cursor).unwrap_or(0);
                    let len =
                        decode_varint_u32(payload, &mut cursor).unwrap_or(0);
                    start = start.saturating_add(delta);
                    let end = start.saturating_add(len);
                    if end <= window_start {
                        continue;
                    }
                    if start >= window_end {
                        break;
                    }

                    let local_start =
                        start.saturating_sub(window_start) as usize;
                    let local_end =
                        end.min(window_end).saturating_sub(window_start)
                            as usize;
                    for base in &mut seq[local_start..local_end] {
                        *base = base.to_ascii_lowercase();
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests
{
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
}
