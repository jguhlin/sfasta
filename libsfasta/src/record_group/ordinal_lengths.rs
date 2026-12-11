//! Compact ordinal sequence-length sidecar for record-group archives.
//!
//! The sidecar stores lengths in fixed 1,024-record pages.  A page
//! whose lengths are all equal has no payload.  Other pages store
//! frame-of-reference deltas in a deterministic,
//! least-significant-bit-first bit stream.  Consequently, a page is
//! never larger than the equivalent little-endian `u32` array and a
//! cold point lookup reads at most 4 KiB.
//!
//! The physical layout is deliberately backwards-addressed, matching
//! the record-group section that owns it:
//!
//! ```text
//! page payloads | page directory | 64-byte SFLI footer
//! ```
//!
//! The parent record-group footer stores the absolute SFLI footer
//! offset.

use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use xxhash_rust::xxh3::{Xxh3, xxh3_64};

pub(crate) const ORDINAL_LENGTH_PAGE_RECORDS: u32 = 1024;
pub(crate) const ORDINAL_LENGTH_PAGE_ROW_BYTES: usize = 36;
pub(crate) const ORDINAL_LENGTH_FOOTER_BYTES: usize = 64;
pub(crate) const ORDINAL_LENGTH_SPILL_MEMORY_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const ORDINAL_LENGTH_CACHE_BYTES: usize = 8 * 1024 * 1024;

const MAGIC: &[u8; 4] = b"SFLI";
const VERSION: u16 = 1;
const FLAGS: u32 = 0;
const FIXED_ENCODING: u8 = 0;
const FOR_BITPACK_ENCODING: u8 = 1;
const MAX_PACKED_PAGE_BYTES: usize =
    ORDINAL_LENGTH_PAGE_RECORDS as usize * size_of::<u32>();

const _: () = assert!(
    ORDINAL_LENGTH_PAGE_ROW_BYTES
        == size_of::<u64>()
            + 4 * size_of::<u32>()
            + size_of::<u64>()
            + 2 * size_of::<u8>()
            + size_of::<u16>()
);
const _: () = assert!(
    ORDINAL_LENGTH_FOOTER_BYTES
        == 4 + 2 * size_of::<u16>()
            + 2 * size_of::<u32>()
            + size_of::<u64>()
            + 2 * size_of::<u32>()
            + 4 * size_of::<u64>()
);
const _: () = assert!(MAX_PACKED_PAGE_BYTES == 4096);

static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageEncoding
{
    Fixed,
    ForBitpack,
}

impl PageEncoding
{
    fn to_u8(self) -> u8
    {
        match self {
            Self::Fixed => FIXED_ENCODING,
            Self::ForBitpack => FOR_BITPACK_ENCODING,
        }
    }

    fn from_u8(value: u8) -> io::Result<Self>
    {
        match value {
            FIXED_ENCODING => Ok(Self::Fixed),
            FOR_BITPACK_ENCODING => Ok(Self::ForBitpack),
            _ => Err(invalid_data("unknown ordinal-length page encoding")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OrdinalLengthPageMeta
{
    payload_offset: u64,
    payload_len: u32,
    record_count: u32,
    min_len: u32,
    max_len: u32,
    payload_xxh3: u64,
    encoding: PageEncoding,
    bit_width: u8,
}

impl OrdinalLengthPageMeta
{
    fn to_bytes(self) -> [u8; ORDINAL_LENGTH_PAGE_ROW_BYTES]
    {
        let mut bytes = [0u8; ORDINAL_LENGTH_PAGE_ROW_BYTES];
        bytes[0..8].copy_from_slice(&self.payload_offset.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.record_count.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.min_len.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.max_len.to_le_bytes());
        bytes[24..32].copy_from_slice(&self.payload_xxh3.to_le_bytes());
        bytes[32] = self.encoding.to_u8();
        bytes[33] = self.bit_width;
        // bytes 34..36 are reserved and stay zero.
        bytes
    }

    fn from_bytes(
        bytes: &[u8; ORDINAL_LENGTH_PAGE_ROW_BYTES],
    ) -> io::Result<Self>
    {
        let reserved = u16::from_le_bytes(bytes[34..36].try_into().unwrap());
        if reserved != 0 {
            return Err(invalid_data(
                "ordinal-length page row has non-zero reserved fields",
            ));
        }
        Ok(Self {
            payload_offset: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
            payload_len: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            record_count: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
            min_len: u32::from_le_bytes(bytes[16..20].try_into().unwrap()),
            max_len: u32::from_le_bytes(bytes[20..24].try_into().unwrap()),
            payload_xxh3: u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
            encoding: PageEncoding::from_u8(bytes[32])?,
            bit_width: bytes[33],
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OrdinalLengthIndexFooter
{
    record_count: u64,
    page_count: u32,
    payload_offset: u64,
    payload_bytes: u64,
    directory_offset: u64,
    directory_xxh3: u64,
}

impl OrdinalLengthIndexFooter
{
    fn to_bytes(self) -> [u8; ORDINAL_LENGTH_FOOTER_BYTES]
    {
        let mut bytes = [0u8; ORDINAL_LENGTH_FOOTER_BYTES];
        bytes[0..4].copy_from_slice(MAGIC);
        bytes[4..6].copy_from_slice(&VERSION.to_le_bytes());
        bytes[6..8].copy_from_slice(
            &(ORDINAL_LENGTH_PAGE_ROW_BYTES as u16).to_le_bytes(),
        );
        bytes[8..12].copy_from_slice(&FLAGS.to_le_bytes());
        bytes[12..16]
            .copy_from_slice(&ORDINAL_LENGTH_PAGE_RECORDS.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.record_count.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.page_count.to_le_bytes());
        // bytes 28..32 are reserved and stay zero.
        bytes[32..40].copy_from_slice(&self.payload_offset.to_le_bytes());
        bytes[40..48].copy_from_slice(&self.payload_bytes.to_le_bytes());
        bytes[48..56].copy_from_slice(&self.directory_offset.to_le_bytes());
        bytes[56..64].copy_from_slice(&self.directory_xxh3.to_le_bytes());
        bytes
    }

    fn from_bytes(bytes: &[u8; ORDINAL_LENGTH_FOOTER_BYTES])
    -> io::Result<Self>
    {
        if &bytes[0..4] != MAGIC {
            return Err(invalid_data("invalid ordinal-length footer magic"));
        }
        let version = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
        if version != VERSION {
            return Err(invalid_data("unsupported ordinal-length version"));
        }
        let row_bytes = u16::from_le_bytes(bytes[6..8].try_into().unwrap());
        if usize::from(row_bytes) != ORDINAL_LENGTH_PAGE_ROW_BYTES {
            return Err(invalid_data(
                "unsupported ordinal-length directory row size",
            ));
        }
        let flags = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if flags != FLAGS {
            return Err(invalid_data(
                "unsupported ordinal-length footer flags",
            ));
        }
        let page_records =
            u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        if page_records != ORDINAL_LENGTH_PAGE_RECORDS {
            return Err(invalid_data(
                "unsupported ordinal-length page record count",
            ));
        }
        let reserved = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
        if reserved != 0 {
            return Err(invalid_data(
                "ordinal-length footer has non-zero reserved fields",
            ));
        }
        Ok(Self {
            record_count: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            page_count: u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            payload_offset: u64::from_le_bytes(
                bytes[32..40].try_into().unwrap(),
            ),
            payload_bytes: u64::from_le_bytes(
                bytes[40..48].try_into().unwrap(),
            ),
            directory_offset: u64::from_le_bytes(
                bytes[48..56].try_into().unwrap(),
            ),
            directory_xxh3: u64::from_le_bytes(
                bytes[56..64].try_into().unwrap(),
            ),
        })
    }
}

/// Exact locations and byte counts returned after writing an SFLI
/// sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WrittenOrdinalLengthIndex
{
    pub(crate) footer_offset: u64,
    pub(crate) payload_offset: u64,
    pub(crate) payload_bytes: u64,
    pub(crate) directory_offset: u64,
    pub(crate) directory_bytes: u64,
    pub(crate) record_count: u64,
    pub(crate) page_count: u32,
    pub(crate) fixed_page_count: u32,
    pub(crate) packed_page_count: u32,
}

impl WrittenOrdinalLengthIndex
{
    #[cfg(test)]
    pub(crate) fn total_bytes(self) -> io::Result<u64>
    {
        self.payload_bytes
            .checked_add(self.directory_bytes)
            .and_then(|bytes| {
                bytes.checked_add(ORDINAL_LENGTH_FOOTER_BYTES as u64)
            })
            .ok_or_else(|| invalid_data("ordinal-length byte count overflow"))
    }
}

/// A page-by-page writer that never retains the archive-wide length
/// vector.
///
/// Encoded page bytes remain in memory up to 8 MiB and then move to a
/// unique, automatically removed scratch file.  The directory itself
/// requires one small fixed-size row per 1,024 ordinals.
#[derive(Debug)]
pub(crate) struct OrdinalLengthIndexBuilder
{
    pending: Vec<u32>,
    pages: Vec<OrdinalLengthPageMeta>,
    spool: SpillBuffer,
    record_count: u64,
}

impl OrdinalLengthIndexBuilder
{
    pub(crate) fn new(scratch_dir: Option<&Path>) -> io::Result<Self>
    {
        Self::with_spill_threshold(
            scratch_dir,
            ORDINAL_LENGTH_SPILL_MEMORY_BYTES,
        )
    }

    fn with_spill_threshold(
        scratch_dir: Option<&Path>,
        spill_threshold: usize,
    ) -> io::Result<Self>
    {
        Ok(Self {
            pending: Vec::with_capacity(ORDINAL_LENGTH_PAGE_RECORDS as usize),
            pages: Vec::new(),
            spool: SpillBuffer::new(scratch_dir, spill_threshold)?,
            record_count: 0,
        })
    }

    pub(crate) fn record_count(&self) -> u64
    {
        self.record_count
    }

    pub(crate) fn push_constant(
        &mut self,
        len: u32,
        count: u32,
    ) -> io::Result<()>
    {
        let mut remaining = u64::from(count);
        while remaining != 0 {
            let available =
                ORDINAL_LENGTH_PAGE_RECORDS as usize - self.pending.len();
            let take = usize::try_from(remaining.min(available as u64))
                .map_err(|_| {
                    invalid_input("length run exceeds platform limits")
                })?;
            self.pending.resize(self.pending.len() + take, len);
            self.record_count =
                self.record_count.checked_add(take as u64).ok_or_else(
                    || invalid_input("ordinal-length record count overflow"),
                )?;
            remaining -= take as u64;
            if self.pending.len() == ORDINAL_LENGTH_PAGE_RECORDS as usize {
                self.flush_page()?;
            }
        }
        Ok(())
    }

    pub(crate) fn push_explicit(&mut self, lengths: &[u32]) -> io::Result<()>
    {
        let mut remaining = lengths;
        while !remaining.is_empty() {
            let available =
                ORDINAL_LENGTH_PAGE_RECORDS as usize - self.pending.len();
            let take = available.min(remaining.len());
            self.pending.extend_from_slice(&remaining[..take]);
            self.record_count =
                self.record_count.checked_add(take as u64).ok_or_else(
                    || invalid_input("ordinal-length record count overflow"),
                )?;
            remaining = &remaining[take..];
            if self.pending.len() == ORDINAL_LENGTH_PAGE_RECORDS as usize {
                self.flush_page()?;
            }
        }
        Ok(())
    }

    pub(crate) fn write_sidecar<W>(
        mut self,
        output: &mut W,
    ) -> io::Result<WrittenOrdinalLengthIndex>
    where
        W: Write + Seek,
    {
        self.flush_page()?;
        let expected_page_count = page_count_for(self.record_count)?;
        if self.pages.len() != expected_page_count as usize {
            return Err(invalid_data(
                "ordinal-length builder page count is inconsistent",
            ));
        }

        let payload_offset = output.stream_position()?;
        let copied = self.spool.copy_to(output)?;
        if copied != self.spool.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "unable to copy the complete ordinal-length payload",
            ));
        }
        let payload_bytes = copied;
        let expected_directory_offset =
            payload_offset.checked_add(payload_bytes).ok_or_else(|| {
                invalid_input("ordinal-length payload offset overflow")
            })?;
        let directory_offset = output.stream_position()?;
        if directory_offset != expected_directory_offset {
            return Err(invalid_data(
                "ordinal-length output position does not follow its payload",
            ));
        }

        let mut directory_hasher = Xxh3::new();
        let mut fixed_page_count = 0u32;
        let mut packed_page_count = 0u32;
        for relative in &self.pages {
            let mut absolute = *relative;
            absolute.payload_offset = payload_offset
                .checked_add(relative.payload_offset)
                .ok_or_else(|| {
                    invalid_input("ordinal-length page offset overflow")
                })?;
            match absolute.encoding {
                PageEncoding::Fixed => fixed_page_count += 1,
                PageEncoding::ForBitpack => packed_page_count += 1,
            }
            let row = absolute.to_bytes();
            directory_hasher.update(&row);
            output.write_all(&row)?;
        }
        let directory_xxh3 = directory_hasher.digest();
        let directory_bytes = u64::try_from(self.pages.len())
            .ok()
            .and_then(|count| {
                count.checked_mul(ORDINAL_LENGTH_PAGE_ROW_BYTES as u64)
            })
            .ok_or_else(|| {
                invalid_input("ordinal-length directory overflow")
            })?;
        let footer_offset = output.stream_position()?;
        let expected_footer_offset = directory_offset
            .checked_add(directory_bytes)
            .ok_or_else(|| {
                invalid_input("ordinal-length footer offset overflow")
            })?;
        if footer_offset != expected_footer_offset {
            return Err(invalid_data(
                "ordinal-length footer does not follow its directory",
            ));
        }

        let page_count = u32::try_from(self.pages.len()).map_err(|_| {
            invalid_input("ordinal-length page count exceeds u32")
        })?;
        let footer = OrdinalLengthIndexFooter {
            record_count: self.record_count,
            page_count,
            payload_offset,
            payload_bytes,
            directory_offset,
            directory_xxh3,
        };
        output.write_all(&footer.to_bytes())?;

        Ok(WrittenOrdinalLengthIndex {
            footer_offset,
            payload_offset,
            payload_bytes,
            directory_offset,
            directory_bytes,
            record_count: self.record_count,
            page_count,
            fixed_page_count,
            packed_page_count,
        })
    }

    fn flush_page(&mut self) -> io::Result<()>
    {
        if self.pending.is_empty() {
            return Ok(());
        }
        if self.pages.len() >= u32::MAX as usize {
            return Err(invalid_input("ordinal-length page count exceeds u32"));
        }

        let record_count = u32::try_from(self.pending.len()).map_err(|_| {
            invalid_input("ordinal-length page record count exceeds u32")
        })?;
        let min_len = *self.pending.iter().min().unwrap();
        let max_len = *self.pending.iter().max().unwrap();
        let relative_offset = self.spool.len();

        let meta = if min_len == max_len {
            OrdinalLengthPageMeta {
                payload_offset: relative_offset,
                payload_len: 0,
                record_count,
                min_len,
                max_len,
                payload_xxh3: 0,
                encoding: PageEncoding::Fixed,
                bit_width: 0,
            }
        } else {
            let bit_width = bits_required(max_len - min_len);
            let payload = pack_for(&self.pending, min_len, bit_width)?;
            if payload.len() > MAX_PACKED_PAGE_BYTES {
                return Err(invalid_data(
                    "ordinal-length page exceeds its raw u32 bound",
                ));
            }
            let payload_len = u32::try_from(payload.len()).map_err(|_| {
                invalid_input("ordinal-length page payload exceeds u32")
            })?;
            let payload_xxh3 = xxh3_64(&payload);
            self.spool.write_all(&payload)?;
            OrdinalLengthPageMeta {
                payload_offset: relative_offset,
                payload_len,
                record_count,
                min_len,
                max_len,
                payload_xxh3,
                encoding: PageEncoding::ForBitpack,
                bit_width,
            }
        };
        self.pages.push(meta);
        self.pending.clear();
        Ok(())
    }

    #[cfg(test)]
    fn spilled_path(&self) -> Option<&Path>
    {
        self.spool.path.as_deref()
    }
}

#[derive(Debug)]
struct SpillBuffer
{
    memory: Vec<u8>,
    writer: Option<BufWriter<File>>,
    path: Option<PathBuf>,
    scratch_dir: PathBuf,
    spill_threshold: usize,
    len: u64,
}

impl SpillBuffer
{
    fn new(
        scratch_dir: Option<&Path>,
        spill_threshold: usize,
    ) -> io::Result<Self>
    {
        let scratch_dir = scratch_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir);
        fs::create_dir_all(&scratch_dir)?;
        if !fs::metadata(&scratch_dir)?.is_dir() {
            return Err(invalid_input(
                "ordinal-length scratch path is not a directory",
            ));
        }
        Ok(Self {
            memory: Vec::new(),
            writer: None,
            path: None,
            scratch_dir,
            spill_threshold,
            len: 0,
        })
    }

    fn len(&self) -> u64
    {
        self.len
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()>
    {
        let next_len =
            self.len.checked_add(bytes.len() as u64).ok_or_else(|| {
                invalid_input("ordinal-length spill size overflow")
            })?;
        if self.writer.is_none() && next_len > self.spill_threshold as u64 {
            self.spill_to_file()?;
        }
        if let Some(writer) = &mut self.writer {
            writer.write_all(bytes)?;
        } else {
            self.memory.try_reserve(bytes.len()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "unable to reserve ordinal-length spill memory",
                )
            })?;
            self.memory.extend_from_slice(bytes);
        }
        self.len = next_len;
        Ok(())
    }

    fn copy_to<W>(&mut self, output: &mut W) -> io::Result<u64>
    where
        W: Write,
    {
        if let Some(writer) = &mut self.writer {
            writer.flush()?;
            let file = writer.get_mut();
            file.seek(SeekFrom::Start(0))?;
            let mut limited = file.take(self.len);
            let copied = io::copy(&mut limited, output)?;
            if copied != self.len {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "ordinal-length spill file is truncated",
                ));
            }
            Ok(copied)
        } else {
            output.write_all(&self.memory)?;
            Ok(self.memory.len() as u64)
        }
    }

    fn spill_to_file(&mut self) -> io::Result<()>
    {
        if self.writer.is_some() {
            return Ok(());
        }
        let (path, file) = create_unique_temp_file(&self.scratch_dir)?;
        let mut writer = BufWriter::with_capacity(1024 * 1024, file);
        if let Err(error) = writer.write_all(&self.memory) {
            drop(writer);
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        self.memory = Vec::new();
        self.path = Some(path);
        self.writer = Some(writer);
        Ok(())
    }
}

impl Drop for SpillBuffer
{
    fn drop(&mut self)
    {
        if let Some(mut writer) = self.writer.take() {
            let _ = writer.flush();
            drop(writer);
        }
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn create_unique_temp_file(directory: &Path) -> io::Result<(PathBuf, File)>
{
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for _ in 0..1024 {
        let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let path = directory
            .join(format!(".sfasta-length-index-{pid}-{nanos}-{sequence}.tmp"));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "unable to allocate a unique ordinal-length spill file",
    ))
}

#[derive(Debug, Clone)]
struct CachedLengthPage
{
    page_index: usize,
    lengths: Vec<u32>,
}

#[derive(Debug, Clone)]
struct DecodedLengthPageCache
{
    pages: VecDeque<CachedLengthPage>,
    retained_bytes: usize,
    max_bytes: usize,
}

impl DecodedLengthPageCache
{
    fn new(max_bytes: usize) -> Self
    {
        Self {
            pages: VecDeque::new(),
            retained_bytes: 0,
            max_bytes,
        }
    }

    fn promote(&mut self, page_index: usize) -> bool
    {
        let Some(position) = self
            .pages
            .iter()
            .position(|page| page.page_index == page_index)
        else {
            return false;
        };
        if position + 1 == self.pages.len() {
            return true;
        }
        let page = self.pages.remove(position).unwrap();
        self.pages.push_back(page);
        true
    }

    fn insert(&mut self, page_index: usize, lengths: Vec<u32>)
    {
        let page_bytes = lengths.len().saturating_mul(size_of::<u32>());
        self.retained_bytes = self.retained_bytes.saturating_add(page_bytes);
        self.pages.push_back(CachedLengthPage {
            page_index,
            lengths,
        });
        self.trim();
    }

    fn trim(&mut self)
    {
        // Keep the active page even when the configured budget is zero or
        // smaller than one decoded page.  This bounds retained state by
        // max(max_bytes, 4 KiB) and avoids a second scratch allocation.
        while self.pages.len() > 1 && self.retained_bytes > self.max_bytes {
            if let Some(page) = self.pages.pop_front() {
                self.retained_bytes = self.retained_bytes.saturating_sub(
                    page.lengths.len().saturating_mul(size_of::<u32>()),
                );
            }
        }
    }
}

/// Page-prefix counts used to map an eligible rank back to ordinal
/// order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EligibleOrdinalLengthRanks
{
    required_len: u32,
    cumulative: Arc<[u64]>,
    total: usize,
    record_count: u64,
}

impl EligibleOrdinalLengthRanks
{
    pub(crate) fn len(&self) -> usize
    {
        self.total
    }

    pub(crate) fn is_empty(&self) -> bool
    {
        self.total == 0
    }
}

/// Validated SFLI metadata shared by all workers reading the section.
#[derive(Debug)]
pub(super) struct OrdinalLengthDirectory
{
    footer_offset: u64,
    footer: OrdinalLengthIndexFooter,
    pages: Vec<OrdinalLengthPageMeta>,
    fixed_page_count: usize,
}

impl OrdinalLengthDirectory
{
    pub(super) fn read_from(
        input: &mut (impl Read + Seek),
        file_len: u64,
        footer_offset: u64,
        expected_record_count: u64,
    ) -> io::Result<Self>
    {
        let footer_end = footer_offset
            .checked_add(ORDINAL_LENGTH_FOOTER_BYTES as u64)
            .ok_or_else(|| {
                invalid_data("ordinal-length footer range overflow")
            })?;
        if footer_end > file_len {
            return Err(invalid_data(
                "ordinal-length footer exceeds the input length",
            ));
        }
        input.seek(SeekFrom::Start(footer_offset))?;
        let mut footer_bytes = [0u8; ORDINAL_LENGTH_FOOTER_BYTES];
        input.read_exact(&mut footer_bytes)?;
        let footer = OrdinalLengthIndexFooter::from_bytes(&footer_bytes)?;
        validate_directory_layout(
            &footer,
            footer_offset,
            expected_record_count,
        )?;
        Self::read_pages(input, footer_offset, footer)
    }

    fn read_pages(
        input: &mut (impl Read + Seek),
        footer_offset: u64,
        footer: OrdinalLengthIndexFooter,
    ) -> io::Result<Self>
    {
        input.seek(SeekFrom::Start(footer.directory_offset))?;
        let mut directory_hasher = Xxh3::new();
        let mut pages = Vec::new();
        pages
            .try_reserve_exact(footer.page_count as usize)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "unable to allocate ordinal-length directory",
                )
            })?;
        let mut expected_payload_offset = footer.payload_offset;
        let mut remaining_records = footer.record_count;
        let mut fixed_page_count = 0;
        for _ in 0..footer.page_count {
            let mut row = [0u8; ORDINAL_LENGTH_PAGE_ROW_BYTES];
            input.read_exact(&mut row)?;
            directory_hasher.update(&row);
            let meta = OrdinalLengthPageMeta::from_bytes(&row)?;
            expected_payload_offset = validate_directory_row(
                &meta,
                remaining_records,
                expected_payload_offset,
                footer.directory_offset,
            )?;
            remaining_records -= u64::from(meta.record_count);
            fixed_page_count +=
                usize::from(meta.encoding == PageEncoding::Fixed);
            pages.push(meta);
        }
        if remaining_records != 0
            || expected_payload_offset != footer.directory_offset
        {
            return Err(invalid_data(
                "ordinal-length pages do not cover their declared section",
            ));
        }
        if directory_hasher.digest() != footer.directory_xxh3 {
            return Err(invalid_data(
                "ordinal-length directory checksum mismatch",
            ));
        }

        Ok(Self {
            footer_offset,
            footer,
            pages,
            fixed_page_count,
        })
    }

    pub(super) fn footer_offset(&self) -> u64
    {
        self.footer_offset
    }

    pub(super) fn payload_offset(&self) -> u64
    {
        self.footer.payload_offset
    }

    pub(super) fn payload_bytes(&self) -> u64
    {
        self.footer.payload_bytes
    }

    pub(super) fn directory_bytes(&self) -> u64
    {
        self.pages.len() as u64 * ORDINAL_LENGTH_PAGE_ROW_BYTES as u64
    }

    pub(super) fn total_bytes(&self) -> io::Result<u64>
    {
        self.footer_offset
            .checked_add(ORDINAL_LENGTH_FOOTER_BYTES as u64)
            .and_then(|end| end.checked_sub(self.footer.payload_offset))
            .ok_or_else(|| invalid_data("ordinal-length byte range overflow"))
    }

    pub(super) fn fixed_page_count(&self) -> usize
    {
        self.fixed_page_count
    }

    pub(super) fn packed_page_count(&self) -> usize
    {
        self.pages.len() - self.fixed_page_count
    }
}

fn validate_directory_layout(
    footer: &OrdinalLengthIndexFooter,
    footer_offset: u64,
    expected_record_count: u64,
) -> io::Result<()>
{
    if footer.record_count != expected_record_count {
        return Err(invalid_data(
            "ordinal-length record count does not match record groups",
        ));
    }
    let expected_page_count = page_count_for(footer.record_count)?;
    if footer.page_count != expected_page_count {
        return Err(invalid_data(
            "ordinal-length page count does not match its record count",
        ));
    }

    let directory_bytes = u64::from(footer.page_count)
        .checked_mul(ORDINAL_LENGTH_PAGE_ROW_BYTES as u64)
        .ok_or_else(|| invalid_data("ordinal-length directory overflow"))?;
    let directory_end = footer
        .directory_offset
        .checked_add(directory_bytes)
        .ok_or_else(|| {
            invalid_data("ordinal-length directory range overflow")
        })?;
    if directory_end != footer_offset {
        return Err(invalid_data(
            "ordinal-length directory does not end at its footer",
        ));
    }
    let payload_end = footer
        .payload_offset
        .checked_add(footer.payload_bytes)
        .ok_or_else(|| {
        invalid_data("ordinal-length payload range overflow")
    })?;
    if payload_end != footer.directory_offset {
        return Err(invalid_data(
            "ordinal-length payload does not end at its directory",
        ));
    }
    Ok(())
}

fn validate_directory_row(
    meta: &OrdinalLengthPageMeta,
    remaining_records: u64,
    expected_payload_offset: u64,
    payload_end: u64,
) -> io::Result<u64>
{
    let expected_records =
        remaining_records.min(u64::from(ORDINAL_LENGTH_PAGE_RECORDS)) as u32;
    if meta.record_count != expected_records || expected_records == 0 {
        return Err(invalid_data(
            "ordinal-length page record count is inconsistent",
        ));
    }
    validate_page_meta(meta)?;
    if meta.payload_offset != expected_payload_offset {
        return Err(invalid_data(
            "ordinal-length page payloads are not contiguous",
        ));
    }
    let next_payload_offset = expected_payload_offset
        .checked_add(u64::from(meta.payload_len))
        .ok_or_else(|| {
            invalid_data("ordinal-length page payload range overflow")
        })?;
    if next_payload_offset > payload_end {
        return Err(invalid_data(
            "ordinal-length page exceeds its payload section",
        ));
    }
    Ok(next_payload_offset)
}

/// Worker-local decoded pages and eligible ranks.
#[derive(Debug)]
pub(crate) struct OrdinalLengthIndex
{
    directory: Arc<OrdinalLengthDirectory>,
    cache: DecodedLengthPageCache,
    eligible_rank_cache: Option<EligibleOrdinalLengthRanks>,
}

impl Clone for OrdinalLengthIndex
{
    fn clone(&self) -> Self
    {
        Self {
            directory: Arc::clone(&self.directory),
            cache: DecodedLengthPageCache::new(self.cache.max_bytes),
            eligible_rank_cache: None,
        }
    }
}

impl OrdinalLengthIndex
{
    pub(super) fn new(directory: Arc<OrdinalLengthDirectory>) -> Self
    {
        Self {
            directory,
            cache: DecodedLengthPageCache::new(ORDINAL_LENGTH_CACHE_BYTES),
            eligible_rank_cache: None,
        }
    }

    #[cfg(test)]
    fn read_from(
        input: &mut (impl Read + Seek),
        footer_offset: u64,
        expected_record_count: u64,
    ) -> io::Result<Self>
    {
        let file_len = input.seek(SeekFrom::End(0))?;
        OrdinalLengthDirectory::read_from(
            input,
            file_len,
            footer_offset,
            expected_record_count,
        )
        .map(|directory| Self::new(Arc::new(directory)))
    }

    #[cfg(test)]
    pub(super) fn directory(&self) -> &Arc<OrdinalLengthDirectory>
    {
        &self.directory
    }

    pub(crate) fn set_cache_max_bytes(&mut self, max_bytes: usize)
    {
        self.cache.max_bytes = max_bytes;
        self.cache.trim();
    }

    pub(crate) fn cache_max_bytes(&self) -> usize
    {
        self.cache.max_bytes
    }

    pub(crate) fn sequence_len_by_ordinal<R>(
        &mut self,
        input: &mut R,
        ordinal: u32,
    ) -> io::Result<Option<u32>>
    where
        R: Read + Seek,
    {
        if u64::from(ordinal) >= self.directory.footer.record_count {
            return Ok(None);
        }
        let page_index =
            ordinal as usize / ORDINAL_LENGTH_PAGE_RECORDS as usize;
        let local = ordinal as usize % ORDINAL_LENGTH_PAGE_RECORDS as usize;
        self.length_in_page(input, page_index, local).map(Some)
    }

    /// Resolve a shuffled ordinal batch in physical page order and
    /// scatter results back to the caller's order. Each selected
    /// packed page is loaded at most once during the call, even
    /// when the cache budget is zero or ordinals are duplicated.
    pub(crate) fn sequence_lens_by_ordinals<R>(
        &mut self,
        input: &mut R,
        ordinals: &[u32],
    ) -> io::Result<Vec<Option<u32>>>
    where
        R: Read + Seek,
    {
        let mut requests = Vec::with_capacity(ordinals.len());
        for (output_index, &ordinal) in ordinals.iter().enumerate() {
            if u64::from(ordinal) >= self.directory.footer.record_count {
                continue;
            }
            requests.push((
                ordinal as usize / ORDINAL_LENGTH_PAGE_RECORDS as usize,
                ordinal as usize % ORDINAL_LENGTH_PAGE_RECORDS as usize,
                output_index,
            ));
        }
        requests.sort_unstable_by_key(|&(page_index, local, output_index)| {
            (page_index, local, output_index)
        });

        let mut output = vec![None; ordinals.len()];
        let mut cursor = 0usize;
        while cursor < requests.len() {
            let page_index = requests[cursor].0;
            let end = requests[cursor..]
                .partition_point(|request| request.0 == page_index)
                + cursor;
            let meta = self.directory.pages[page_index];
            match meta.encoding {
                PageEncoding::Fixed => {
                    for &(_, _, output_index) in &requests[cursor..end] {
                        output[output_index] = Some(meta.min_len);
                    }
                }
                PageEncoding::ForBitpack => {
                    let lengths = self.load_page(input, page_index)?;
                    for &(_, local, output_index) in &requests[cursor..end] {
                        output[output_index] = Some(lengths[local]);
                    }
                }
            }
            cursor = end;
        }
        Ok(output)
    }

    /// Materialize all qualifying `(ordinal, length)` pairs in
    /// ascending ordinal order. Sampling should prefer the rank
    /// planner, which avoids this archive-sized allocation.
    pub(crate) fn ordinal_lengths_at_least<R>(
        &mut self,
        input: &mut R,
        min_len: u32,
    ) -> io::Result<Vec<(u32, u32)>>
    where
        R: Read + Seek,
    {
        let mut output = Vec::new();
        for page_index in 0..self.directory.pages.len() {
            let meta = self.directory.pages[page_index];
            if meta.max_len < min_len {
                continue;
            }
            output
                .try_reserve(meta.record_count as usize)
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::OutOfMemory,
                        "unable to allocate eligible ordinal lengths",
                    )
                })?;
            let first_ordinal = page_index
                .checked_mul(ORDINAL_LENGTH_PAGE_RECORDS as usize)
                .and_then(|ordinal| u32::try_from(ordinal).ok())
                .ok_or_else(|| {
                    invalid_data("ordinal-length ordinal overflow")
                })?;
            match meta.encoding {
                PageEncoding::Fixed => {
                    for local in 0..meta.record_count {
                        output.push((
                            first_ordinal.checked_add(local).ok_or_else(
                                || {
                                    invalid_data(
                                        "ordinal-length ordinal overflow",
                                    )
                                },
                            )?,
                            meta.min_len,
                        ));
                    }
                }
                PageEncoding::ForBitpack => {
                    let lengths = self.load_page(input, page_index)?;
                    for (local, &len) in lengths.iter().enumerate() {
                        if len < min_len {
                            continue;
                        }
                        output.push((
                            first_ordinal
                                .checked_add(local as u32)
                                .ok_or_else(|| {
                                    invalid_data(
                                        "ordinal-length ordinal overflow",
                                    )
                                })?,
                            len,
                        ));
                    }
                }
            }
        }
        Ok(output)
    }

    pub(crate) fn plan_eligible<R>(
        &mut self,
        input: &mut R,
        required_len: u32,
    ) -> io::Result<EligibleOrdinalLengthRanks>
    where
        R: Read + Seek,
    {
        if let Some(ranks) = self
            .eligible_rank_cache
            .as_ref()
            .filter(|ranks| ranks.required_len == required_len)
        {
            return Ok(ranks.clone());
        }

        let mut cumulative = Vec::new();
        cumulative
            .try_reserve_exact(self.directory.pages.len().saturating_add(1))
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "unable to allocate ordinal-length rank directory",
                )
            })?;
        cumulative.push(0u64);
        let mut total = 0u64;
        for page_index in 0..self.directory.pages.len() {
            let meta = self.directory.pages[page_index];
            let eligible = if meta.max_len < required_len {
                0
            } else if meta.min_len >= required_len {
                u64::from(meta.record_count)
            } else {
                self.load_page(input, page_index)?
                    .iter()
                    .filter(|&&len| len >= required_len)
                    .count() as u64
            };
            total = total.checked_add(eligible).ok_or_else(|| {
                invalid_data("ordinal-length eligible count overflow")
            })?;
            cumulative.push(total);
        }
        let total = usize::try_from(total).map_err(|_| {
            invalid_data(
                "ordinal-length eligible count exceeds platform limits",
            )
        })?;
        let ranks = EligibleOrdinalLengthRanks {
            required_len,
            cumulative: cumulative.into(),
            total,
            record_count: self.directory.footer.record_count,
        };
        self.eligible_rank_cache = Some(ranks.clone());
        Ok(ranks)
    }

    pub(crate) fn ordinal_length_at_eligible_rank<R>(
        &mut self,
        input: &mut R,
        ranks: &EligibleOrdinalLengthRanks,
        rank: usize,
    ) -> io::Result<Option<(u32, u32)>>
    where
        R: Read + Seek,
    {
        if ranks.record_count != self.directory.footer.record_count
            || ranks.cumulative.len() != self.directory.pages.len() + 1
        {
            return Err(invalid_input(
                "eligible rank directory belongs to a different length index",
            ));
        }
        if rank >= ranks.total {
            return Ok(None);
        }
        let rank = rank as u64;
        let page_after = ranks
            .cumulative
            .partition_point(|&cumulative| cumulative <= rank);
        let page_index = page_after.checked_sub(1).ok_or_else(|| {
            invalid_data("eligible rank does not map to a length page")
        })?;
        if page_index >= self.directory.pages.len() {
            return Err(invalid_data(
                "eligible rank exceeds the length page directory",
            ));
        }
        let meta = self.directory.pages[page_index];
        let local_rank = rank - ranks.cumulative[page_index];
        let local = if meta.min_len >= ranks.required_len {
            usize::try_from(local_rank).map_err(|_| {
                invalid_data("eligible local rank exceeds platform limits")
            })?
        } else {
            let lengths = self.load_page(input, page_index)?;
            let mut seen = 0u64;
            let mut found = None;
            for (local, &len) in lengths.iter().enumerate() {
                if len < ranks.required_len {
                    continue;
                }
                if seen == local_rank {
                    found = Some(local);
                    break;
                }
                seen += 1;
            }
            found.ok_or_else(|| {
                invalid_data("eligible rank is absent from its length page")
            })?
        };
        if local >= meta.record_count as usize {
            return Err(invalid_data(
                "eligible local rank exceeds its length page",
            ));
        }
        let len = self.length_in_page(input, page_index, local)?;
        let ordinal = page_index
            .checked_mul(ORDINAL_LENGTH_PAGE_RECORDS as usize)
            .and_then(|first| first.checked_add(local))
            .and_then(|ordinal| u32::try_from(ordinal).ok())
            .ok_or_else(|| invalid_data("ordinal-length ordinal overflow"))?;
        Ok(Some((ordinal, len)))
    }

    /// Verify every payload checksum, decoded value, min/max pair,
    /// and padding bit.  Structural and directory checks are
    /// already performed by [`OrdinalLengthDirectory::read_from`].
    pub(crate) fn validate_all<R>(&mut self, input: &mut R) -> io::Result<()>
    where
        R: Read + Seek,
    {
        for page_index in 0..self.directory.pages.len() {
            if self.directory.pages[page_index].encoding
                == PageEncoding::ForBitpack
            {
                self.load_page(input, page_index)?;
            }
        }
        Ok(())
    }

    fn length_in_page<R>(
        &mut self,
        input: &mut R,
        page_index: usize,
        local: usize,
    ) -> io::Result<u32>
    where
        R: Read + Seek,
    {
        let meta = *self.directory.pages.get(page_index).ok_or_else(|| {
            invalid_input("ordinal-length page index is out of range")
        })?;
        if local >= meta.record_count as usize {
            return Err(invalid_input(
                "ordinal-length local index is out of range",
            ));
        }
        match meta.encoding {
            PageEncoding::Fixed => Ok(meta.min_len),
            PageEncoding::ForBitpack => {
                Ok(self.load_page(input, page_index)?[local])
            }
        }
    }

    fn load_page<R>(
        &mut self,
        input: &mut R,
        page_index: usize,
    ) -> io::Result<&[u32]>
    where
        R: Read + Seek,
    {
        if self.cache.promote(page_index) {
            return Ok(&self.cache.pages.back().unwrap().lengths);
        }
        let meta = *self.directory.pages.get(page_index).ok_or_else(|| {
            invalid_input("ordinal-length page index is out of range")
        })?;
        if meta.encoding != PageEncoding::ForBitpack {
            return Err(invalid_input(
                "fixed ordinal-length page does not have a decoded payload",
            ));
        }
        let lengths = read_and_decode_page(input, &meta)?;
        self.cache.insert(page_index, lengths);
        Ok(&self.cache.pages.back().unwrap().lengths)
    }

    #[cfg(test)]
    fn cache_retained_bytes(&self) -> usize
    {
        self.cache.retained_bytes
    }

    #[cfg(test)]
    pub(crate) fn shares_page_metadata_with(&self, other: &Self) -> bool
    {
        Arc::ptr_eq(&self.directory, &other.directory)
    }
}

fn validate_page_meta(meta: &OrdinalLengthPageMeta) -> io::Result<()>
{
    if meta.record_count == 0 || meta.record_count > ORDINAL_LENGTH_PAGE_RECORDS
    {
        return Err(invalid_data(
            "ordinal-length page record count is invalid",
        ));
    }
    if meta.min_len > meta.max_len {
        return Err(invalid_data(
            "ordinal-length page minimum exceeds its maximum",
        ));
    }
    match meta.encoding {
        PageEncoding::Fixed => {
            if meta.min_len != meta.max_len
                || meta.bit_width != 0
                || meta.payload_len != 0
                || meta.payload_xxh3 != 0
            {
                return Err(invalid_data(
                    "fixed ordinal-length page metadata is inconsistent",
                ));
            }
        }
        PageEncoding::ForBitpack => {
            if meta.min_len == meta.max_len {
                return Err(invalid_data(
                    "packed ordinal-length page is constant",
                ));
            }
            let expected_width = bits_required(meta.max_len - meta.min_len);
            if meta.bit_width != expected_width {
                return Err(invalid_data(
                    "ordinal-length page bit width is inconsistent",
                ));
            }
            let expected_len = packed_len(meta.record_count, meta.bit_width)?;
            if u64::from(meta.payload_len) != expected_len {
                return Err(invalid_data(
                    "ordinal-length page payload size is inconsistent",
                ));
            }
            if meta.payload_len as usize > MAX_PACKED_PAGE_BYTES {
                return Err(invalid_data(
                    "ordinal-length page exceeds its raw u32 bound",
                ));
            }
        }
    }
    Ok(())
}

fn read_and_decode_page<R>(
    input: &mut R,
    meta: &OrdinalLengthPageMeta,
) -> io::Result<Vec<u32>>
where
    R: Read + Seek,
{
    input.seek(SeekFrom::Start(meta.payload_offset))?;
    let mut payload = vec![0u8; meta.payload_len as usize];
    input.read_exact(&mut payload)?;
    if xxh3_64(&payload) != meta.payload_xxh3 {
        return Err(invalid_data(
            "ordinal-length page payload checksum mismatch",
        ));
    }
    unpack_for(
        &payload,
        meta.record_count,
        meta.min_len,
        meta.max_len,
        meta.bit_width,
    )
}

fn bits_required(range: u32) -> u8
{
    (u32::BITS - range.leading_zeros()) as u8
}

fn packed_len(record_count: u32, bit_width: u8) -> io::Result<u64>
{
    if bit_width > 32 {
        return Err(invalid_data("ordinal-length page bit width exceeds 32"));
    }
    let bits = u64::from(record_count)
        .checked_mul(u64::from(bit_width))
        .ok_or_else(|| invalid_data("ordinal-length packed size overflow"))?;
    Ok(bits.div_ceil(8))
}

fn pack_for(lengths: &[u32], min_len: u32, bit_width: u8)
-> io::Result<Vec<u8>>
{
    if lengths.is_empty() || bit_width == 0 || bit_width > 32 {
        return Err(invalid_input(
            "invalid frame-of-reference ordinal-length page",
        ));
    }
    let output_len = packed_len(
        u32::try_from(lengths.len()).map_err(|_| {
            invalid_input("ordinal-length page exceeds u32 records")
        })?,
        bit_width,
    )?;
    let output_len = usize::try_from(output_len).map_err(|_| {
        invalid_input("ordinal-length page size exceeds platform limits")
    })?;
    let mut output = Vec::with_capacity(output_len);
    let mut pending = 0u64;
    let mut pending_bits = 0u8;
    let max_delta = if bit_width == 32 {
        u64::from(u32::MAX)
    } else {
        (1u64 << bit_width) - 1
    };
    for &len in lengths {
        let delta = len.checked_sub(min_len).ok_or_else(|| {
            invalid_input("ordinal length is below its page minimum")
        })?;
        if u64::from(delta) > max_delta {
            return Err(invalid_input(
                "ordinal-length delta exceeds its page bit width",
            ));
        }
        pending |= u64::from(delta) << pending_bits;
        pending_bits += bit_width;
        while pending_bits >= 8 {
            output.push(pending as u8);
            pending >>= 8;
            pending_bits -= 8;
        }
    }
    if pending_bits != 0 {
        output.push(pending as u8);
    }
    if output.len() != output_len {
        return Err(invalid_data(
            "ordinal-length packer produced an inconsistent size",
        ));
    }
    Ok(output)
}

fn unpack_for(
    payload: &[u8],
    record_count: u32,
    min_len: u32,
    max_len: u32,
    bit_width: u8,
) -> io::Result<Vec<u32>>
{
    if min_len >= max_len || bit_width == 0 || bit_width > 32 {
        return Err(invalid_data(
            "invalid packed ordinal-length page metadata",
        ));
    }
    let expected_len = packed_len(record_count, bit_width)?;
    if payload.len() as u64 != expected_len {
        return Err(invalid_data(
            "packed ordinal-length payload has the wrong size",
        ));
    }
    let used_bits = u64::from(record_count) * u64::from(bit_width);
    let bits_in_last_byte = (used_bits % 8) as u8;
    if bits_in_last_byte != 0 {
        let used_mask = (1u16 << bits_in_last_byte) - 1;
        if u16::from(*payload.last().unwrap()) & !used_mask != 0 {
            return Err(invalid_data(
                "packed ordinal-length page has non-zero padding bits",
            ));
        }
    }

    let range = max_len - min_len;
    let mask = if bit_width == 32 {
        u64::from(u32::MAX)
    } else {
        (1u64 << bit_width) - 1
    };
    let mut lengths = Vec::new();
    lengths
        .try_reserve_exact(record_count as usize)
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::OutOfMemory,
                "unable to allocate decoded ordinal-length page",
            )
        })?;
    let mut observed_min = u32::MAX;
    let mut observed_max = 0u32;
    for index in 0..record_count as usize {
        let bit_offset = index * bit_width as usize;
        let byte_offset = bit_offset / 8;
        let shift = bit_offset % 8;
        let needed = (shift + bit_width as usize).div_ceil(8);
        let end = byte_offset.checked_add(needed).ok_or_else(|| {
            invalid_data("ordinal-length packed coordinate overflow")
        })?;
        let bytes = payload.get(byte_offset..end).ok_or_else(|| {
            invalid_data("ordinal-length packed value exceeds its payload")
        })?;
        let mut word = 0u64;
        for (offset, &byte) in bytes.iter().enumerate() {
            word |= u64::from(byte) << (offset * 8);
        }
        let delta = ((word >> shift) & mask) as u32;
        if delta > range {
            return Err(invalid_data(
                "ordinal-length packed delta exceeds the page maximum",
            ));
        }
        let len = min_len.checked_add(delta).ok_or_else(|| {
            invalid_data("ordinal-length packed value overflow")
        })?;
        observed_min = observed_min.min(len);
        observed_max = observed_max.max(len);
        lengths.push(len);
    }
    if observed_min != min_len || observed_max != max_len {
        return Err(invalid_data(
            "ordinal-length page min/max does not match its payload",
        ));
    }
    Ok(lengths)
}

fn page_count_for(record_count: u64) -> io::Result<u32>
{
    let pages = record_count.div_ceil(u64::from(ORDINAL_LENGTH_PAGE_RECORDS));
    u32::try_from(pages)
        .map_err(|_| invalid_data("ordinal-length page count exceeds u32"))
}

fn invalid_data(message: &'static str) -> io::Error
{
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn invalid_input(message: &'static str) -> io::Error
{
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests
{
    use super::*;
    use std::io::Cursor;

    struct CountingCursor
    {
        inner: Cursor<Vec<u8>>,
        read_calls: usize,
        seek_starts: Vec<u64>,
    }

    impl CountingCursor
    {
        fn new(bytes: Vec<u8>) -> Self
        {
            Self {
                inner: Cursor::new(bytes),
                read_calls: 0,
                seek_starts: Vec::new(),
            }
        }

        fn reset(&mut self)
        {
            self.read_calls = 0;
            self.seek_starts.clear();
        }
    }

    impl Read for CountingCursor
    {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize>
        {
            self.read_calls += 1;
            self.inner.read(output)
        }
    }

    impl Seek for CountingCursor
    {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64>
        {
            let result = self.inner.seek(position)?;
            if matches!(position, SeekFrom::Start(_)) {
                self.seek_starts.push(result);
            }
            Ok(result)
        }
    }

    fn build_index(
        lengths: &[u32],
    ) -> (Cursor<Vec<u8>>, WrittenOrdinalLengthIndex)
    {
        let mut builder = OrdinalLengthIndexBuilder::new(None).unwrap();
        builder.push_explicit(lengths).unwrap();
        let mut output = Cursor::new(vec![0xabu8; 17]);
        output.seek(SeekFrom::End(0)).unwrap();
        let written = builder.write_sidecar(&mut output).unwrap();
        (output, written)
    }

    fn open_index(
        output: &mut Cursor<Vec<u8>>,
        written: WrittenOrdinalLengthIndex,
    ) -> OrdinalLengthIndex
    {
        OrdinalLengthIndex::read_from(
            output,
            written.footer_offset,
            written.record_count,
        )
        .unwrap()
    }

    fn rewrite_directory_hash(
        bytes: &mut [u8],
        written: WrittenOrdinalLengthIndex,
    )
    {
        let start = written.directory_offset as usize;
        let end = start + written.directory_bytes as usize;
        let hash = xxh3_64(&bytes[start..end]);
        let footer = written.footer_offset as usize;
        bytes[footer + 56..footer + 64].copy_from_slice(&hash.to_le_bytes());
    }

    #[test]
    fn on_disk_sizes_are_exact()
    {
        assert_eq!(ORDINAL_LENGTH_PAGE_ROW_BYTES, 36);
        assert_eq!(ORDINAL_LENGTH_FOOTER_BYTES, 64);
        assert_eq!(ORDINAL_LENGTH_PAGE_RECORDS, 1024);
        assert_eq!(MAX_PACKED_PAGE_BYTES, 4096);
        assert_eq!(
            OrdinalLengthPageMeta {
                payload_offset: 1,
                payload_len: 2,
                record_count: 3,
                min_len: 4,
                max_len: 5,
                payload_xxh3: 6,
                encoding: PageEncoding::ForBitpack,
                bit_width: 1,
            }
            .to_bytes()
            .len(),
            36
        );
        assert_eq!(
            OrdinalLengthIndexFooter {
                record_count: 1,
                page_count: 1,
                payload_offset: 1,
                payload_bytes: 1,
                directory_offset: 2,
                directory_xxh3: 3,
            }
            .to_bytes()
            .len(),
            64
        );
    }

    #[test]
    fn frame_of_reference_roundtrips_all_boundary_widths()
    {
        for (expected_width, maximum) in [
            (1, 1),
            (7, 1 << 6),
            (8, 1 << 7),
            (9, 1 << 8),
            (31, 1 << 30),
            (32, u32::MAX),
        ] {
            let lengths = [0, maximum, maximum / 2, 1];
            let width = bits_required(maximum);
            assert_eq!(width, expected_width);
            let payload = pack_for(&lengths, 0, width).unwrap();
            assert!(payload.len() <= lengths.len() * 4);
            assert_eq!(
                unpack_for(&payload, 4, 0, maximum, width).unwrap(),
                lengths
            );
        }
    }

    #[test]
    fn fixed_pages_have_no_payload()
    {
        let mut builder = OrdinalLengthIndexBuilder::new(None).unwrap();
        builder.push_constant(151, 2048).unwrap();
        assert_eq!(builder.record_count(), 2048);
        let mut output = Cursor::new(Vec::new());
        let written = builder.write_sidecar(&mut output).unwrap();
        assert_eq!(written.page_count, 2);
        assert_eq!(written.fixed_page_count, 2);
        assert_eq!(written.packed_page_count, 0);
        assert_eq!(written.payload_bytes, 0);
        assert_eq!(written.directory_bytes, 72);
        assert_eq!(written.total_bytes().unwrap(), 136);

        let mut index = open_index(&mut output, written);
        assert_eq!(index.directory.fixed_page_count(), 2);
        assert_eq!(index.directory.packed_page_count(), 0);
        assert_eq!(
            index.sequence_len_by_ordinal(&mut output, 1024).unwrap(),
            Some(151)
        );
        index.validate_all(&mut output).unwrap();
    }

    #[test]
    fn constant_and_explicit_feeds_cross_page_boundaries()
    {
        let mut builder = OrdinalLengthIndexBuilder::new(None).unwrap();
        builder.push_constant(7, 1000).unwrap();
        builder.push_explicit(&vec![7; 23]).unwrap();
        builder.push_explicit(&[9]).unwrap();
        let mut output = Cursor::new(Vec::new());
        let written = builder.write_sidecar(&mut output).unwrap();
        assert_eq!(written.page_count, 1);
        assert_eq!(written.fixed_page_count, 0);
        assert_eq!(written.packed_page_count, 1);
        let mut index = open_index(&mut output, written);
        assert_eq!(
            index.sequence_len_by_ordinal(&mut output, 1022).unwrap(),
            Some(7)
        );
        assert_eq!(
            index.sequence_len_by_ordinal(&mut output, 1023).unwrap(),
            Some(9)
        );
        assert_eq!(
            index.sequence_len_by_ordinal(&mut output, 1024).unwrap(),
            None
        );
    }

    #[test]
    fn rank_planner_preserves_ordinal_order()
    {
        let mut lengths = vec![5; 1024];
        lengths.extend([1, 10, 3, 10]);
        let (mut output, written) = build_index(&lengths);
        let mut index = open_index(&mut output, written);
        let ranks = index.plan_eligible(&mut output, 5).unwrap();
        assert_eq!(ranks.len(), 1026);
        assert!(!ranks.is_empty());
        assert_eq!(
            index
                .ordinal_length_at_eligible_rank(&mut output, &ranks, 0)
                .unwrap(),
            Some((0, 5))
        );
        assert_eq!(
            index
                .ordinal_length_at_eligible_rank(&mut output, &ranks, 1023)
                .unwrap(),
            Some((1023, 5))
        );
        assert_eq!(
            index
                .ordinal_length_at_eligible_rank(&mut output, &ranks, 1024)
                .unwrap(),
            Some((1025, 10))
        );
        assert_eq!(
            index
                .ordinal_length_at_eligible_rank(&mut output, &ranks, 1025)
                .unwrap(),
            Some((1027, 10))
        );
        assert_eq!(
            index
                .ordinal_length_at_eligible_rank(&mut output, &ranks, 1026)
                .unwrap(),
            None
        );
    }

    #[test]
    fn rank_planner_handles_empty_results()
    {
        let (mut output, written) = build_index(&[1, 2, 3]);
        let mut index = open_index(&mut output, written);
        let ranks = index.plan_eligible(&mut output, 4).unwrap();
        assert!(ranks.is_empty());
        assert_eq!(
            index
                .ordinal_length_at_eligible_rank(&mut output, &ranks, 0)
                .unwrap(),
            None
        );
    }

    #[test]
    fn rank_planner_reuses_only_the_last_required_length_plan()
    {
        let lengths = (0..3072)
            .map(|ordinal| (ordinal % 101) as u32)
            .collect::<Vec<_>>();
        let (output, written) = build_index(&lengths);
        let mut input = CountingCursor::new(output.into_inner());
        let mut index = OrdinalLengthIndex::read_from(
            &mut input,
            written.footer_offset,
            written.record_count,
        )
        .unwrap();
        // Retain at most one decoded page so a repeated full scan would have
        // to read payloads again. The rank-plan cache is tested independently
        // of the decoded-page cache.
        index.set_cache_max_bytes(0);
        input.reset();

        let first = index.plan_eligible(&mut input, 50).unwrap();
        assert_eq!(input.read_calls, 3);

        input.reset();
        let repeated = index.plan_eligible(&mut input, 50).unwrap();
        assert_eq!(repeated, first);
        assert_eq!(input.read_calls, 0);
        assert!(input.seek_starts.is_empty());

        input.reset();
        let different = index.plan_eligible(&mut input, 51).unwrap();
        assert_ne!(different, first);
        assert_eq!(input.read_calls, 3);

        input.reset();
        assert_eq!(index.plan_eligible(&mut input, 51).unwrap(), different);
        assert_eq!(input.read_calls, 0);
        assert!(input.seek_starts.is_empty());
    }

    #[test]
    fn every_eligible_rank_matches_an_expanded_ordinal_scan()
    {
        let lengths = (0..3500)
            .map(|ordinal| {
                if ordinal < 1024 {
                    17
                } else {
                    ((ordinal * 3571) % 211) as u32
                }
            })
            .collect::<Vec<_>>();
        let (mut output, written) = build_index(&lengths);
        let mut index = open_index(&mut output, written);

        for required_len in [0, 1, 17, 73, 210, 211, u32::MAX] {
            let expected = lengths
                .iter()
                .copied()
                .enumerate()
                .filter(|(_, len)| *len >= required_len)
                .map(|(ordinal, len)| (ordinal as u32, len))
                .collect::<Vec<_>>();
            let ranks = index.plan_eligible(&mut output, required_len).unwrap();
            assert_eq!(ranks.len(), expected.len());
            for (rank, expected) in expected.into_iter().enumerate() {
                assert_eq!(
                    index
                        .ordinal_length_at_eligible_rank(
                            &mut output,
                            &ranks,
                            rank,
                        )
                        .unwrap(),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn decoded_cache_is_bounded_to_budget_or_one_page()
    {
        let lengths = (0..3072)
            .map(|ordinal| (ordinal % 997) as u32)
            .collect::<Vec<_>>();
        let (mut output, written) = build_index(&lengths);
        let mut index = open_index(&mut output, written);
        index.set_cache_max_bytes(0);
        assert_eq!(index.cache_max_bytes(), 0);
        for ordinal in [0, 1024, 2048] {
            index.sequence_len_by_ordinal(&mut output, ordinal).unwrap();
            assert!(index.cache_retained_bytes() <= MAX_PACKED_PAGE_BYTES);
        }
        index.set_cache_max_bytes(2 * MAX_PACKED_PAGE_BYTES);
        for ordinal in [0, 1024, 2048] {
            index.sequence_len_by_ordinal(&mut output, ordinal).unwrap();
        }
        assert!(index.cache_retained_bytes() <= 2 * MAX_PACKED_PAGE_BYTES);
    }

    #[test]
    fn shuffled_batch_loads_each_page_once_in_physical_order()
    {
        let lengths = (0..3072)
            .map(|ordinal| 1 + ((ordinal * 7919) % 65_521) as u32)
            .collect::<Vec<_>>();
        let (output, written) = build_index(&lengths);
        let mut input = CountingCursor::new(output.into_inner());
        let mut index = OrdinalLengthIndex::read_from(
            &mut input,
            written.footer_offset,
            written.record_count,
        )
        .unwrap();
        index.set_cache_max_bytes(0);
        input.reset();

        let ordinals = [2048, 2, 1025, 2, 3072, 2049, 1024, 0];
        let actual = index
            .sequence_lens_by_ordinals(&mut input, &ordinals)
            .unwrap();
        let expected = ordinals
            .iter()
            .map(|&ordinal| lengths.get(ordinal as usize).copied())
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
        assert_eq!(input.read_calls, 3);
        assert_eq!(input.seek_starts.len(), 3);
        assert!(input.seek_starts.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn explicit_eligible_enumeration_uses_sfli_ordinal_order()
    {
        let mut lengths = vec![42; 1024];
        lengths.extend([3, 99, 17, 42, 100]);
        let (mut output, written) = build_index(&lengths);
        let mut index = open_index(&mut output, written);
        assert_eq!(
            index.ordinal_lengths_at_least(&mut output, 42).unwrap(),
            lengths
                .iter()
                .copied()
                .enumerate()
                .filter(|(_, len)| *len >= 42)
                .map(|(ordinal, len)| (ordinal as u32, len))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn writer_bytes_are_deterministic()
    {
        let lengths = (0..5000)
            .map(|ordinal| ((ordinal * 7919) % 100_003) as u32)
            .collect::<Vec<_>>();
        let (first, first_written) = build_index(&lengths);
        let (second, second_written) = build_index(&lengths);
        assert_eq!(first_written, second_written);
        assert_eq!(first.into_inner(), second.into_inner());
    }

    #[test]
    fn directory_corruption_is_rejected_at_open()
    {
        let (output, written) = build_index(&[1, 2, 3]);
        let mut bytes = output.into_inner();
        bytes[written.directory_offset as usize + 16] ^= 1;
        let mut corrupted = Cursor::new(bytes);
        assert!(
            OrdinalLengthIndex::read_from(
                &mut corrupted,
                written.footer_offset,
                written.record_count,
            )
            .is_err()
        );
    }

    #[test]
    fn rehashed_directory_with_invalid_payload_offset_is_rejected()
    {
        let (output, written) = build_index(&[1, 2, 3]);
        let mut bytes = output.into_inner();
        let row = written.directory_offset as usize;
        bytes[row..row + 8]
            .copy_from_slice(&(written.payload_offset + 1).to_le_bytes());
        rewrite_directory_hash(&mut bytes, written);
        let error = OrdinalLengthIndex::read_from(
            &mut Cursor::new(bytes),
            written.footer_offset,
            written.record_count,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("payloads are not contiguous"));
    }

    #[test]
    fn payload_corruption_is_rejected_when_loaded()
    {
        let (output, written) = build_index(&[1, 2, 3]);
        let mut bytes = output.into_inner();
        bytes[written.payload_offset as usize] ^= 1;
        let mut corrupted = Cursor::new(bytes);
        let mut index = open_index(&mut corrupted, written);
        assert!(index.validate_all(&mut corrupted).is_err());
    }

    #[test]
    fn non_zero_padding_is_rejected_even_with_valid_checksums()
    {
        let (output, written) = build_index(&[0, 1, 0]);
        let mut bytes = output.into_inner();
        let payload = written.payload_offset as usize;
        bytes[payload] |= 0b1000_0000;
        let payload_hash = xxh3_64(&bytes[payload..payload + 1]);
        let directory = written.directory_offset as usize;
        bytes[directory + 24..directory + 32]
            .copy_from_slice(&payload_hash.to_le_bytes());
        rewrite_directory_hash(&mut bytes, written);

        let mut corrupted = Cursor::new(bytes);
        let mut index = open_index(&mut corrupted, written);
        assert!(index.validate_all(&mut corrupted).is_err());
    }

    #[test]
    fn out_of_range_delta_is_rejected_even_with_valid_checksums()
    {
        let (output, written) = build_index(&[0, 2]);
        let mut bytes = output.into_inner();
        let payload = written.payload_offset as usize;
        // Two two-bit values are packed into the low nibble.  Change the
        // first delta from zero to three, which fits the declared width but
        // exceeds max_len - min_len.
        bytes[payload] = (bytes[payload] & !0b11) | 0b11;
        let payload_hash = xxh3_64(&bytes[payload..payload + 1]);
        let directory = written.directory_offset as usize;
        bytes[directory + 24..directory + 32]
            .copy_from_slice(&payload_hash.to_le_bytes());
        rewrite_directory_hash(&mut bytes, written);

        let mut corrupted = Cursor::new(bytes);
        let mut index = open_index(&mut corrupted, written);
        assert!(index.validate_all(&mut corrupted).is_err());
    }

    #[test]
    fn inconsistent_bit_width_is_rejected_at_open()
    {
        let (output, written) = build_index(&[1, 2, 3]);
        let mut bytes = output.into_inner();
        bytes[written.directory_offset as usize + 33] = 31;
        rewrite_directory_hash(&mut bytes, written);
        let mut corrupted = Cursor::new(bytes);
        assert!(
            OrdinalLengthIndex::read_from(
                &mut corrupted,
                written.footer_offset,
                written.record_count,
            )
            .is_err()
        );
    }

    #[test]
    fn footer_and_record_count_corruption_are_rejected()
    {
        let (output, written) = build_index(&[1, 2, 3]);
        let mut bad_magic = output.get_ref().clone();
        bad_magic[written.footer_offset as usize] = b'X';
        assert!(
            OrdinalLengthIndex::read_from(
                &mut Cursor::new(bad_magic),
                written.footer_offset,
                written.record_count,
            )
            .is_err()
        );
        assert!(
            OrdinalLengthIndex::read_from(
                &mut Cursor::new(output.into_inner()),
                written.footer_offset,
                written.record_count + 1,
            )
            .is_err()
        );
    }

    #[test]
    fn truncated_footer_is_rejected()
    {
        let (output, written) = build_index(&[1, 2, 3]);
        let mut bytes = output.into_inner();
        bytes.truncate(bytes.len() - 1);
        assert!(
            OrdinalLengthIndex::read_from(
                &mut Cursor::new(bytes),
                written.footer_offset,
                written.record_count,
            )
            .is_err()
        );
    }

    #[test]
    fn empty_sidecar_roundtrips()
    {
        let builder = OrdinalLengthIndexBuilder::new(None).unwrap();
        let mut output = Cursor::new(Vec::new());
        let written = builder.write_sidecar(&mut output).unwrap();
        assert_eq!(written.record_count, 0);
        assert_eq!(written.page_count, 0);
        assert_eq!(written.total_bytes().unwrap(), 64);
        let mut index = open_index(&mut output, written);
        assert_eq!(index.directory.footer.record_count, 0);
        assert_eq!(index.directory.footer_offset(), 0);
        assert_eq!(index.directory.payload_bytes(), 0);
        assert_eq!(index.directory.directory_bytes(), 0);
        assert_eq!(index.directory.total_bytes().unwrap(), 64);
        assert_eq!(
            index.sequence_len_by_ordinal(&mut output, 0).unwrap(),
            None
        );
    }

    #[test]
    fn spill_file_is_unique_and_removed_on_drop()
    {
        let directory = std::env::temp_dir().join(format!(
            "sfasta-length-index-test-{}-{}",
            std::process::id(),
            NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&directory).unwrap();
        let path = {
            let mut builder = OrdinalLengthIndexBuilder::with_spill_threshold(
                Some(&directory),
                8,
            )
            .unwrap();
            let lengths =
                (0..1024).map(|value| value as u32).collect::<Vec<_>>();
            builder.push_explicit(&lengths).unwrap();
            let path = builder.spilled_path().unwrap().to_path_buf();
            assert!(path.exists());
            path
        };
        assert!(!path.exists());
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
        fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn spill_file_is_removed_after_successful_sidecar_write()
    {
        let directory = std::env::temp_dir().join(format!(
            "sfasta-length-index-finish-test-{}-{}",
            std::process::id(),
            NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&directory).unwrap();
        let mut builder = OrdinalLengthIndexBuilder::with_spill_threshold(
            Some(&directory),
            8,
        )
        .unwrap();
        let lengths = (0..1024).map(|value| value as u32).collect::<Vec<_>>();
        builder.push_explicit(&lengths).unwrap();
        let path = builder.spilled_path().unwrap().to_path_buf();
        let mut output = Cursor::new(Vec::new());
        builder.write_sidecar(&mut output).unwrap();
        assert!(!path.exists());
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
        fs::remove_dir(directory).unwrap();
    }
}
