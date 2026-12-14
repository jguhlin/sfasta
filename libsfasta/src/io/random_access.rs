//! Owning random-access readers for persistent `.sfasta` queries.
//!
//! [`MmapReader`] provides zero-copy buffered reads from one shared
//! mapping. Its default constructors retain the operating system's
//! normal access policy, while [`MmapReader::open_random`] opts
//! random query workloads into `MADV_RANDOM` on Unix. [`PreadReader`]
//! keeps an independent logical cursor while using positional file
//! reads, avoiding shared descriptor seek state on Unix. On platforms
//! without a true positional `FileExt` operation, file access is
//! serialized behind a mutex and implemented with an ordinary
//! seek/read pair.

use std::{
    fs::File,
    io::{self, BufRead, Read, Seek, SeekFrom},
    path::Path,
    sync::Arc,
};

#[cfg(not(unix))]
use std::sync::Mutex;

const DEFAULT_PREAD_BUFFER_BYTES: usize = 8 * 1024;

/// Optional read-ahead on the already-open file or mapping. A hint
/// never changes the reader's cursor and is not required for
/// correctness.
#[derive(Debug, Clone)]
pub(crate) enum ReadAhead
{
    #[cfg(target_os = "linux")]
    File(Arc<File>),
    #[cfg(unix)]
    Map(Arc<memmap2::Mmap>),
}

impl ReadAhead
{
    pub(crate) fn for_file(file: &Arc<File>) -> Option<Self>
    {
        #[cfg(target_os = "linux")]
        {
            Some(Self::File(Arc::clone(file)))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = file;
            None
        }
    }

    pub(crate) fn request_dense_ranges(
        &self,
        ranges: impl Iterator<Item = std::ops::Range<u64>>,
        max_bytes_per_request: u64,
    )
    {
        advise_dense_ranges(ranges, max_bytes_per_request, |start, len| {
            self.request(start, len)
        });
    }

    fn request(&self, start: u64, len: u64)
    {
        match self {
            #[cfg(target_os = "linux")]
            Self::File(file) => {
                if let (Ok(offset), Ok(length)) =
                    (i64::try_from(start), i64::try_from(len))
                {
                    let _ = nix::fcntl::posix_fadvise(
                        file,
                        offset,
                        length,
                        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_WILLNEED,
                    );
                }
            }
            #[cfg(unix)]
            Self::Map(map) => {
                if let (Ok(offset), Ok(length)) =
                    (usize::try_from(start), usize::try_from(len))
                    && offset
                        .checked_add(length)
                        .is_some_and(|end| end <= map.len())
                {
                    let _ = map.advise_range(
                        memmap2::Advice::WillNeed,
                        offset,
                        length,
                    );
                }
            }
            #[cfg(not(unix))]
            _ => {
                let _ = start;
            }
        }
    }
}

// Group nearby, ordered requests before issuing hints. Cap both the
// acceptable gap and the average bytes per request to avoid
// speculative I/O for scattered hits. The per-call budget also bounds
// cache pressure.
fn advise_dense_ranges(
    ranges: impl Iterator<Item = std::ops::Range<u64>>,
    max_bytes_per_request: u64,
    mut advise: impl FnMut(u64, u64),
)
{
    let mut ranges = ranges.filter(|r| !r.is_empty()).peekable();
    let mut budget = 32 * 1024 * 1024u64;
    while let Some(mut range) = ranges.next() {
        let mut count = 1;
        while let Some(next) = ranges.next_if(|next| {
            next.start >= range.start
                && next.start.saturating_sub(range.end)
                    <= 4 * max_bytes_per_request
                && next.end - range.start <= 8 * 1024 * 1024
        }) {
            range.end = range.end.max(next.end);
            count += 1;
        }
        let span = range.end - range.start;
        if count >= 8 && span <= count * max_bytes_per_request {
            let bytes = span.min(budget);
            // Kernels may cap a single WILLNEED request. Submit bounded
            // pieces so later parts of a dense range can start in parallel.
            let limit = range.start + bytes;
            while range.start < limit {
                let len = (limit - range.start).min(512 * 1024);
                advise(range.start, len);
                range.start += len;
            }
            budget -= bytes;
            if budget == 0 {
                break;
            }
        }
    }
}

fn resolve_seek(current: u64, len: u64, seek: SeekFrom) -> io::Result<u64>
{
    let (base, offset) = match seek {
        SeekFrom::Start(position) => return Ok(position),
        SeekFrom::End(offset) => (len, offset),
        SeekFrom::Current(offset) => (current, offset),
    };
    let position = if offset >= 0 {
        base.checked_add(offset as u64)
    } else {
        base.checked_sub(offset.unsigned_abs())
    };
    position.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid seek to a negative or overflowing position",
        )
    })
}

/// An owning cursor over a shared, read-only file mapping.
///
/// Clones share the same mapping but keep independent cursor
/// positions, so a caller can cheaply open multiple parsers over one
/// persistent mapping.
///
/// # File stability
///
/// The mapped file must be treated as immutable for the lifetime of
/// every reader. Modifying it concurrently can make subsequent
/// mapped access undefined behavior; truncation commonly manifests
/// as a process-terminating `SIGBUS` on Unix. Prefer [`PreadReader`]
/// when that invariant cannot be guaranteed.
#[derive(Clone, Debug)]
pub struct MmapReader
{
    mapping: Arc<memmap2::Mmap>,
    position: u64,
}

impl MmapReader
{
    pub(crate) fn read_ahead(&self) -> Option<ReadAhead>
    {
        #[cfg(unix)]
        {
            Some(ReadAhead::Map(self.mapping.clone()))
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Map a file with the operating system's normal access policy
    /// and create a cursor positioned at byte zero.
    ///
    /// Prefer [`Self::open_random`] for sparse, non-sequential
    /// queries.
    pub fn open<P>(path: P) -> io::Result<Self>
    where
        P: AsRef<Path>,
    {
        let file = File::open(path)?;
        Self::from_file(&file)
    }

    /// Map a file for sparse, non-sequential queries and create a
    /// cursor positioned at byte zero.
    ///
    /// On Unix this applies `MADV_RANDOM`, which tells the kernel
    /// that read-ahead is unlikely to help. On other platforms
    /// this is a portable fallback to [`Self::open`] semantics.
    pub fn open_random<P>(path: P) -> io::Result<Self>
    where
        P: AsRef<Path>,
    {
        let file = File::open(path)?;
        Self::from_file_random(&file)
    }

    /// Map an already-open file with the operating system's normal
    /// access policy and create a cursor positioned at byte zero.
    ///
    /// Prefer [`Self::from_file_random`] for sparse, non-sequential
    /// queries.
    pub fn from_file(file: &File) -> io::Result<Self>
    {
        if file.metadata()?.len() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot memory-map an empty file",
            ));
        }

        // SAFETY: the mapping is read-only and owns its OS mapping handle.
        // Rust cannot prevent another process (or another handle) from
        // mutating/truncating the file, so that required lifetime invariant
        // is documented on `MmapReader` and
        // `SfastaParser::open_mmap`.
        let mapping = unsafe { memmap2::MmapOptions::new().map(file)? };
        Ok(Self {
            mapping: Arc::new(mapping),
            position: 0,
        })
    }

    /// Map an already-open file for sparse, non-sequential queries
    /// and create a cursor positioned at byte zero.
    ///
    /// On Unix this applies `MADV_RANDOM` to the whole mapping and
    /// returns an error if the advice cannot be applied. On other
    /// platforms this is a portable fallback to [`Self::from_file`]
    /// semantics.
    pub fn from_file_random(file: &File) -> io::Result<Self>
    {
        let reader = Self::from_file(file)?;
        #[cfg(unix)]
        reader.mapping.advise(memmap2::Advice::Random)?;
        Ok(reader)
    }

    /// Length of the mapped file in bytes.
    pub fn len(&self) -> usize
    {
        self.mapping.len()
    }

    /// Whether the mapped file is empty.
    pub fn is_empty(&self) -> bool
    {
        self.mapping.is_empty()
    }

    /// Current logical cursor position.
    pub fn position(&self) -> u64
    {
        self.position
    }

    fn slice_from_position(&self) -> &[u8]
    {
        let Ok(position) = usize::try_from(self.position) else {
            return &[];
        };
        self.mapping.get(position..).unwrap_or_default()
    }
}

impl Read for MmapReader
{
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize>
    {
        let available = self.slice_from_position();
        let read_len = output.len().min(available.len());
        output[..read_len].copy_from_slice(&available[..read_len]);
        self.position = self.position.saturating_add(read_len as u64);
        Ok(read_len)
    }
}

impl BufRead for MmapReader
{
    fn fill_buf(&mut self) -> io::Result<&[u8]>
    {
        Ok(self.slice_from_position())
    }

    fn consume(&mut self, amount: usize)
    {
        let amount = amount.min(self.slice_from_position().len());
        self.position = self.position.saturating_add(amount as u64);
    }
}

impl Seek for MmapReader
{
    fn seek(&mut self, seek: SeekFrom) -> io::Result<u64>
    {
        let position =
            resolve_seek(self.position, self.mapping.len() as u64, seek)?;
        self.position = position;
        Ok(position)
    }
}

#[cfg(unix)]
type SharedFile = Arc<File>;

#[cfg(not(unix))]
type SharedFile = Arc<Mutex<File>>;

#[cfg(unix)]
fn shared_file(file: File) -> SharedFile
{
    Arc::new(file)
}

#[cfg(not(unix))]
fn shared_file(file: File) -> SharedFile
{
    Arc::new(Mutex::new(file))
}

#[cfg(unix)]
fn read_file_at(
    file: &SharedFile,
    output: &mut [u8],
    offset: u64,
) -> io::Result<usize>
{
    use std::os::unix::fs::FileExt;
    file.read_at(output, offset)
}

#[cfg(windows)]
fn read_file_at(
    file: &SharedFile,
    output: &mut [u8],
    offset: u64,
) -> io::Result<usize>
{
    use std::os::windows::fs::FileExt;
    let file = file
        .lock()
        .map_err(|_| io::Error::other("positional file lock is poisoned"))?;
    file.seek_read(output, offset)
}

#[cfg(not(any(unix, windows)))]
fn read_file_at(
    file: &SharedFile,
    output: &mut [u8],
    offset: u64,
) -> io::Result<usize>
{
    let mut file = file
        .lock()
        .map_err(|_| io::Error::other("random-access file lock is poisoned"))?;
    file.seek(SeekFrom::Start(offset))?;
    file.read(output)
}

/// An owning buffered cursor backed by positional file reads.
///
/// Each clone has independent logical position and buffering. Unix
/// uses `FileExt::read_at`; Windows uses `FileExt::seek_read` under a
/// lock because that API changes the OS file cursor. Other targets
/// use a locked normal seek/read fallback.
#[derive(Debug)]
pub struct PreadReader
{
    file: SharedFile,
    position: u64,
    len: u64,
    buffer: Vec<u8>,
    buffer_start: u64,
    buffer_bytes: usize,
}

impl Clone for PreadReader
{
    fn clone(&self) -> Self
    {
        Self {
            file: Arc::clone(&self.file),
            position: self.position,
            len: self.len,
            buffer: Vec::with_capacity(self.buffer_bytes),
            buffer_start: 0,
            buffer_bytes: self.buffer_bytes,
        }
    }
}

impl PreadReader
{
    pub(crate) fn read_ahead(&self) -> Option<ReadAhead>
    {
        #[cfg(target_os = "linux")]
        {
            ReadAhead::for_file(&self.file)
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    /// Open a file using an 8 KiB read-ahead buffer.
    pub fn open<P>(path: P) -> io::Result<Self>
    where
        P: AsRef<Path>,
    {
        Self::from_file(File::open(path)?)
    }

    /// Build a positional reader from an already-open file.
    pub fn from_file(file: File) -> io::Result<Self>
    {
        Self::from_file_with_capacity(file, DEFAULT_PREAD_BUFFER_BYTES)
    }

    /// Build a positional reader with a caller-selected read-ahead
    /// size.
    pub fn from_file_with_capacity(
        file: File,
        buffer_bytes: usize,
    ) -> io::Result<Self>
    {
        let len = file.metadata()?.len();
        let buffer_bytes = buffer_bytes.max(1);
        Ok(Self {
            file: shared_file(file),
            position: 0,
            len,
            buffer: Vec::with_capacity(buffer_bytes),
            buffer_start: 0,
            buffer_bytes,
        })
    }

    /// Snapshot length observed when the file was opened.
    pub fn len(&self) -> u64
    {
        self.len
    }

    /// Whether the file was empty when opened.
    pub fn is_empty(&self) -> bool
    {
        self.len == 0
    }

    /// Current logical cursor position.
    pub fn position(&self) -> u64
    {
        self.position
    }

    fn buffered_offset(&self) -> Option<usize>
    {
        let offset = self.position.checked_sub(self.buffer_start)?;
        let offset = usize::try_from(offset).ok()?;
        (offset < self.buffer.len()).then_some(offset)
    }
}

impl Read for PreadReader
{
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize>
    {
        if output.is_empty() || self.position >= self.len {
            return Ok(0);
        }

        if let Some(buffered_offset) = self.buffered_offset() {
            let read_len = output
                .len()
                .min(self.buffer.len().saturating_sub(buffered_offset));
            output[..read_len].copy_from_slice(
                &self.buffer[buffered_offset..buffered_offset + read_len],
            );
            self.position = self.position.saturating_add(read_len as u64);
            return Ok(read_len);
        }

        let remaining = usize::try_from(
            self.len
                .saturating_sub(self.position)
                .min(output.len() as u64),
        )
        .unwrap_or(output.len());
        if output.len() >= self.buffer_bytes {
            let read_len = read_file_at(
                &self.file,
                &mut output[..remaining],
                self.position,
            )?;
            self.position = self.position.saturating_add(read_len as u64);
            return Ok(read_len);
        }

        let available = self.fill_buf()?;
        let read_len = output.len().min(available.len());
        output[..read_len].copy_from_slice(&available[..read_len]);
        self.consume(read_len);
        Ok(read_len)
    }
}

impl BufRead for PreadReader
{
    fn fill_buf(&mut self) -> io::Result<&[u8]>
    {
        if self.position >= self.len {
            self.buffer.clear();
            self.buffer_start = self.position;
            return Ok(&self.buffer);
        }
        if let Some(buffered_offset) = self.buffered_offset() {
            return Ok(&self.buffer[buffered_offset..]);
        }

        let read_len = self
            .len
            .saturating_sub(self.position)
            .min(self.buffer_bytes as u64) as usize;
        self.buffer.resize(read_len, 0);
        self.buffer_start = self.position;
        match read_file_at(&self.file, &mut self.buffer, self.position) {
            Ok(actual_len) => self.buffer.truncate(actual_len),
            Err(error) => {
                self.buffer.clear();
                return Err(error);
            }
        }
        Ok(&self.buffer)
    }

    fn consume(&mut self, amount: usize)
    {
        let available = self
            .buffered_offset()
            .map_or(0, |offset| self.buffer.len().saturating_sub(offset));
        self.position =
            self.position.saturating_add(amount.min(available) as u64);
    }
}

impl Seek for PreadReader
{
    fn seek(&mut self, seek: SeekFrom) -> io::Result<u64>
    {
        let position = resolve_seek(self.position, self.len, seek)?;
        self.position = position;
        Ok(position)
    }
}

#[cfg(test)]
mod tests
{
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

    fn test_file(contents: &[u8]) -> PathBuf
    {
        let id = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "sfasta_random_access_reader_{}_{}.bin",
            std::process::id(),
            id,
        ));
        fs::write(&path, contents).expect("write random-access test file");
        path
    }

    fn assert_reader_contract<R>(mut reader: R)
    where
        R: Read + Seek + BufRead,
    {
        assert_eq!(reader.stream_position().unwrap(), 0);
        let mut first = [0u8; 3];
        reader.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"abc");

        assert_eq!(reader.fill_buf().unwrap().first(), Some(&b'd'));
        let mut consume_remaining = 2;
        while consume_remaining > 0 {
            let available = reader.fill_buf().unwrap().len();
            assert!(available > 0);
            let consumed = available.min(consume_remaining);
            reader.consume(consumed);
            consume_remaining -= consumed;
        }
        assert_eq!(reader.stream_position().unwrap(), 5);
        let mut middle = [0u8; 2];
        reader.read_exact(&mut middle).unwrap();
        assert_eq!(&middle, b"fg");

        assert_eq!(reader.seek(SeekFrom::Current(-3)).unwrap(), 4);
        let mut one = [0u8; 1];
        reader.read_exact(&mut one).unwrap();
        assert_eq!(&one, b"e");

        assert_eq!(reader.seek(SeekFrom::End(-2)).unwrap(), 8);
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, b"ij");

        assert_eq!(reader.seek(SeekFrom::Start(15)).unwrap(), 15);
        assert!(reader.fill_buf().unwrap().is_empty());
        assert_eq!(reader.read(&mut one).unwrap(), 0);
        let error = reader
            .seek(SeekFrom::Current(i64::MIN))
            .expect_err("negative seek must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(reader.stream_position().unwrap(), 15);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn dense_hints_skip_sparse_ranges_and_bound_speculative_io()
    {
        let mut hints = Vec::new();
        let stride = 64 * 1024u64;
        advise_dense_ranges(
            (0..8192).map(|i| i * stride..i * stride + 100),
            stride,
            |offset, len| hints.push(offset..offset + len),
        );
        assert_eq!(
            hints.iter().map(|r| r.end - r.start).sum::<u64>(),
            32 * 1024 * 1024
        );
        assert!(
            hints
                .iter()
                .all(|r| r.start < r.end && r.end - r.start <= 512 * 1024)
        );
        assert!(hints.windows(2).all(|r| r[0].end <= r[1].start));

        hints.clear();
        advise_dense_ranges(
            (0..128).map(|i| i * stride..i * stride + 100),
            1024,
            |start, len| hints.push(start..start + len),
        );
        assert!(hints.is_empty());
    }

    #[test]
    fn mmap_reader_supports_read_seek_bufread_and_independent_clones()
    {
        let path = test_file(b"abcdefghij");
        let reader = MmapReader::open(&path).expect("map test file");
        assert_eq!(reader.len(), 10);
        assert!(!reader.is_empty());
        assert_reader_contract(reader.clone());

        let mut first = reader.clone();
        let mut second = reader;
        first.seek(SeekFrom::Start(7)).unwrap();
        assert_eq!(first.position(), 7);
        assert_eq!(second.position(), 0);
        let mut byte = [0u8; 1];
        second.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"a");
        drop(first);
        drop(second);
        fs::remove_file(path).expect("remove mmap test file");
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn mmap_reader_random_constructors_preserve_reader_contract()
    {
        let path = test_file(b"abcdefghij");
        let reader = MmapReader::open_random(&path)
            .expect("map test file with random advice");
        assert_reader_contract(reader);

        let file = File::open(&path).expect("open mmap test file");
        let reader = MmapReader::from_file_random(&file)
            .expect("map open file with random advice");
        assert_reader_contract(reader);

        drop(file);
        fs::remove_file(path).expect("remove mmap test file");
    }

    #[test]
    fn pread_reader_supports_read_seek_bufread_and_independent_clones()
    {
        let path = test_file(b"abcdefghij");
        let file = File::open(&path).expect("open pread test file");
        let reader = PreadReader::from_file_with_capacity(file, 4)
            .expect("create pread reader");
        assert_eq!(reader.len(), 10);
        assert!(!reader.is_empty());
        assert_reader_contract(reader.clone());

        let mut first = reader.clone();
        let mut second = reader;
        first.seek(SeekFrom::Start(7)).unwrap();
        assert_eq!(first.position(), 7);
        assert_eq!(second.position(), 0);
        let mut byte = [0u8; 1];
        second.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"a");
        drop(first);
        drop(second);
        fs::remove_file(path).expect("remove pread test file");
    }

    #[test]
    fn mmap_reader_rejects_empty_files_but_pread_handles_eof()
    {
        let path = test_file(&[]);
        let error = MmapReader::open(&path).expect_err("empty mmap must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        let error = MmapReader::open_random(&path)
            .expect_err("empty random-advice mmap must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        let mut pread = PreadReader::open(&path).expect("open empty file");
        assert!(pread.is_empty());
        assert!(pread.fill_buf().unwrap().is_empty());
        drop(pread);
        fs::remove_file(path).expect("remove empty test file");
    }
}
