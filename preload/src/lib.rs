#![allow(clippy::missing_safety_doc, clippy::not_unsafe_ptr_arg_deref)]

use mimalloc::MiMalloc;
use std::{
    collections::BTreeMap,
    ffi::{CStr, CString},
    io::{self, Read, Write},
    os::fd::FromRawFd,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender},
        Arc, OnceLock,
    },
    thread::{self, JoinHandle},
};

#[cfg(feature = "binseq-backend")]
use binseq::{BinseqReader, BinseqRecord, ParallelProcessor};
use libc::{c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void};
use libsfasta::prelude::*;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[cfg(unix)]
use nix::fcntl::{self, PosixFadviseAdvice};

type RawGzFile = *mut c_void;
type GzOpenFn = unsafe extern "C" fn(*const c_char, *const c_char) -> RawGzFile;
type GzReadFn = unsafe extern "C" fn(RawGzFile, *mut c_void, c_uint) -> c_int;
type GzWriteFn =
    unsafe extern "C" fn(RawGzFile, *const c_void, c_uint) -> c_int;
type GzCloseFn = unsafe extern "C" fn(RawGzFile) -> c_int;
type GzSeekFn = unsafe extern "C" fn(RawGzFile, c_long, c_int) -> c_long;
type GzTellFn = unsafe extern "C" fn(RawGzFile) -> c_long;
type GzRewindFn = unsafe extern "C" fn(RawGzFile) -> c_int;
type GzOffsetFn = unsafe extern "C" fn(RawGzFile) -> c_long;
type GzDopenFn = unsafe extern "C" fn(c_int, *const c_char) -> RawGzFile;
type GzBufferFn = unsafe extern "C" fn(RawGzFile, c_uint) -> c_int;
type GzSetParamsFn = unsafe extern "C" fn(RawGzFile, c_int, c_int) -> c_int;
type GzGetsFn =
    unsafe extern "C" fn(RawGzFile, *mut c_char, c_int) -> *mut c_char;
type GzPutCFn = unsafe extern "C" fn(RawGzFile, c_int) -> c_int;
type GzGetCFn = unsafe extern "C" fn(RawGzFile) -> c_int;
type GzUngetCFn = unsafe extern "C" fn(c_int, RawGzFile) -> c_int;
type GzEOF = unsafe extern "C" fn(RawGzFile) -> c_int;
type GzPutsFn = unsafe extern "C" fn(RawGzFile, *const c_char) -> c_int;
type GzErrorFn = unsafe extern "C" fn(RawGzFile, *mut c_int) -> *const c_char;
type GzClearErrFn = unsafe extern "C" fn(RawGzFile);
type BgzfDopenFn = unsafe extern "C" fn(c_int, *const c_char) -> RawGzFile;
type BgzfReadFn =
    unsafe extern "C" fn(RawGzFile, *mut c_void, libc::size_t) -> libc::ssize_t;
type BgzfWriteFn = unsafe extern "C" fn(
    RawGzFile,
    *const c_void,
    libc::size_t,
) -> libc::ssize_t;
type BgzfCloseFn = unsafe extern "C" fn(RawGzFile) -> c_int;
type BgzfSeekFn = unsafe extern "C" fn(RawGzFile, i64, c_int) -> i64;
type BgzfTellFn = unsafe extern "C" fn(RawGzFile) -> i64;
type BgzfFlushFn = unsafe extern "C" fn(RawGzFile) -> c_int;
type UncompressFn = unsafe extern "C" fn(
    *mut c_uchar,
    *mut c_ulong,
    *const c_uchar,
    c_ulong,
) -> c_int;
type ZlibVersionFn = unsafe extern "C" fn() -> *const c_char;
type MMapFn = unsafe extern "C" fn(
    *mut c_void,
    libc::size_t,
    c_int,
    c_int,
    c_int,
    c_long,
) -> *mut c_void;
type MUnmapFn = unsafe extern "C" fn(*mut c_void, libc::size_t) -> c_int;
type FOpenFn =
    unsafe extern "C" fn(*const c_char, *const c_char) -> *mut libc::FILE;
type AccessFn = unsafe extern "C" fn(*const c_char, c_int) -> c_int;
type FAccessAtFn =
    unsafe extern "C" fn(c_int, *const c_char, c_int, c_int) -> c_int;
type NewFStatAtFn =
    unsafe extern "C" fn(c_int, *const c_char, *mut libc::stat, c_int) -> c_int;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GzMode
{
    Virtual,
    Passthrough,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VirtualFormat
{
    Sfasta,
    #[cfg(feature = "binseq-backend")]
    Binseq,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VirtualOutputMode
{
    Fasta,
    Fastq,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FadviseMode
{
    Random,
    Sequential,
    Off,
}

#[derive(Clone, Debug)]
struct PreloadConfig
{
    decode_threads: usize,
    prefetch_records: usize,
    path_fallback: bool,
    plain_hooks: bool,
    fadvise: FadviseMode,
}

impl Default for PreloadConfig
{
    fn default() -> Self
    {
        Self {
            decode_threads: 4,
            prefetch_records: 16,
            path_fallback: true,
            plain_hooks: true,
            fadvise: FadviseMode::Random,
        }
    }
}

#[derive(Debug)]
struct PrefetchedRecord
{
    index: usize,
    payload: io::Result<Vec<u8>>,
}

enum ReaderBackend
{
    DirectSfasta(Box<Sfasta<'static>>),
    Parallel
    {
        next_fetch_index: usize,
        receiver: Receiver<PrefetchedRecord>,
        pending: BTreeMap<usize, io::Result<Vec<u8>>>,
        handles: Vec<JoinHandle<()>>,
    },
}

struct VirtualReader
{
    backend: ReaderBackend,
    output_mode: VirtualOutputMode,
    next_index: usize,
    total: usize,
    cursor: usize,
    buffer: Vec<u8>,
    exhausted: bool,
}

thread_local! {
    static INTERNAL_PLAIN_HOOK_GUARD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

static INTERNAL_PLAIN_HOOK_BYPASS: AtomicUsize = AtomicUsize::new(0);

struct PlainHookGuard;
struct PlainHookBypass;

impl PlainHookGuard
{
    fn enter() -> Option<Self>
    {
        let mut acquired = false;
        INTERNAL_PLAIN_HOOK_GUARD.with(|guard| {
            if !guard.get() {
                guard.set(true);
                acquired = true;
            }
        });
        acquired.then_some(Self)
    }
}

fn plain_hook_reentry_active() -> bool
{
    INTERNAL_PLAIN_HOOK_GUARD.with(|guard| guard.get())
        || INTERNAL_PLAIN_HOOK_BYPASS.load(Ordering::Relaxed) != 0
}

fn is_read_only_open_flags(flags: c_int) -> bool
{
    let accmode = flags & libc::O_ACCMODE;
    accmode == libc::O_RDONLY
        && (flags & (libc::O_CREAT | libc::O_TRUNC | libc::O_APPEND)) == 0
}

impl Drop for PlainHookGuard
{
    fn drop(&mut self)
    {
        INTERNAL_PLAIN_HOOK_GUARD.with(|guard| guard.set(false));
    }
}

impl PlainHookBypass
{
    fn enter() -> Self
    {
        INTERNAL_PLAIN_HOOK_BYPASS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for PlainHookBypass
{
    fn drop(&mut self)
    {
        INTERNAL_PLAIN_HOOK_BYPASS.fetch_sub(1, Ordering::Relaxed);
    }
}

impl VirtualReader
{
    fn open(
        path: &str,
        format: VirtualFormat,
        output_mode: VirtualOutputMode,
    ) -> io::Result<Self>
    {
        let (backend, total) =
            open_virtual_backend(path, format, output_mode)?;

        Ok(Self {
            backend,
            output_mode,
            next_index: 0,
            total,
            cursor: 0,
            buffer: Vec::new(),
            exhausted: false,
        })
    }

    fn push_next_record(&mut self) -> io::Result<bool>
    {
        if self.exhausted {
            return Ok(false);
        }

        if let ReaderBackend::DirectSfasta(sfasta) = &mut self.backend {
            if self.next_index >= self.total {
                self.exhausted = true;
                return Ok(false);
            }
            let chunk_len = preload_config().prefetch_records.max(1);
            let end = self.next_index.saturating_add(chunk_len).min(self.total);
            self.buffer.clear();
            match self.output_mode {
                VirtualOutputMode::Fasta => sfasta
                    .write_fasta_range(
                        &mut self.buffer,
                        self.next_index,
                        end,
                        usize::MAX,
                    )
                    .map_err(|err| {
                        io::Error::new(io::ErrorKind::InvalidData, err)
                    })?,
                VirtualOutputMode::Fastq => sfasta
                    .write_fastq_range(&mut self.buffer, self.next_index, end)
                    .map_err(|err| {
                        io::Error::new(io::ErrorKind::InvalidData, err)
                    })?,
            }
            self.next_index = end;
            if self.buffer.is_empty() {
                self.exhausted = true;
                return Ok(false);
            }
            return Ok(true);
        }

        while self.next_index < self.total {
            let idx = self.next_index;
            self.next_index = self.next_index.saturating_add(1);
            self.buffer = match self.fetch_record(idx)? {
                Some(record) => record,
                None => continue,
            };
            return Ok(true);
        }

        self.exhausted = true;
        Ok(false)
    }

    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize>
    {
        let mut filled = 0usize;
        while filled < dst.len() {
            if self.cursor >= self.buffer.len() {
                self.buffer.clear();
                self.cursor = 0;
                let has_more = self.push_next_record()?;
                if !has_more {
                    break;
                }
            }

            let chunk = &self.buffer[self.cursor..];
            let n = std::cmp::min(dst.len() - filled, chunk.len());
            if n == 0 {
                break;
            }
            dst[filled..filled + n].copy_from_slice(&chunk[..n]);
            filled += n;
            self.cursor += n;
        }

        Ok(filled)
    }

    fn fetch_record(&mut self, idx: usize) -> io::Result<Option<Vec<u8>>>
    {
        match &mut self.backend {
            ReaderBackend::DirectSfasta(sfasta) => {
                format_sfasta_record(sfasta, idx, self.output_mode)
            }
            ReaderBackend::Parallel {
                next_fetch_index,
                receiver,
                pending,
                ..
            } => loop {
                if let Some(result) = pending.remove(next_fetch_index) {
                    *next_fetch_index = next_fetch_index.saturating_add(1);
                    return result.map(Some);
                }

                match receiver.recv() {
                    Ok(record) => {
                        if record.index == usize::MAX {
                            return record.payload.map(Some);
                        }
                        pending.insert(record.index, record.payload);
                    }
                    Err(_) => {
                        return Ok(None);
                    }
                }
            },
        }
    }
}

impl Drop for VirtualReader
{
    fn drop(&mut self)
    {
        if let ReaderBackend::Parallel { handles, .. } = &mut self.backend {
            for handle in handles.drain(..) {
                let _ = handle.join();
            }
        }
    }
}

pub struct GzFile
{
    mode: GzMode,
    passthrough_handle: Option<RawGzFile>,
    virtual_reader: Option<VirtualReader>,
    pushback: Option<u8>,
}

impl GzFile
{
    pub fn open(path: *const c_char, mode: *const c_char) -> *mut Self
    {
        if path.is_null() || mode.is_null() {
            return core::ptr::null_mut();
        }

        let path_str = unsafe { CStr::from_ptr(path).to_string_lossy() };
        let mode_str = unsafe { CStr::from_ptr(mode).to_string_lossy() };
        let resolved_path = resolve_virtual_path(&path_str, &mode_str);
        let output_mode = output_mode_for_path(&path_str);
        let Ok(fallback_path) = CString::new(resolved_path.clone()) else {
            return core::ptr::null_mut();
        };

        let is_read = is_read_mode(&mode_str);
        let format = detect_virtual_format(&resolved_path);

        let file = if is_read {
            if let Some(format) = format {
                match VirtualReader::open(&resolved_path, format, output_mode) {
                    Ok(reader) => {
                        let _guard = PlainHookGuard::enter();
                        if let Ok(file) = std::fs::File::open(&*resolved_path) {
                            let _ = apply_fadvise(&file);
                        }

                        GzFile {
                            mode: GzMode::Virtual,
                            passthrough_handle: None,
                            virtual_reader: Some(reader),
                            pushback: None,
                        }
                    }
                    Err(_) => {
                        return core::ptr::null_mut();
                    }
                }
            } else {
                GzFile::fallback_passthrough(fallback_path.as_ptr(), mode)
            }
        } else {
            GzFile::fallback_passthrough(fallback_path.as_ptr(), mode)
        };

        Box::into_raw(Box::new(file))
    }

    fn fallback_passthrough(path: *const c_char, mode: *const c_char) -> Self
    {
        let fallback = unsafe {
            real_gzopen()
                .map(|gzopen| gzopen(path, mode))
                .unwrap_or(core::ptr::null_mut())
        };
        GzFile {
            mode: GzMode::Passthrough,
            passthrough_handle: Some(fallback),
            virtual_reader: None,
            pushback: None,
        }
    }

    fn read_impl_pass_through(&mut self, buf: &mut [u8]) -> io::Result<usize>
    {
        let handle = self.passthrough_handle.unwrap_or(core::ptr::null_mut());
        let read_len = c_uint::try_from(buf.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "buffer too large")
        })?;
        let n = if buf.is_empty() {
            0
        } else {
            unsafe {
                real_gzread()
                    .map(|gzread| {
                        gzread(handle, buf.as_mut_ptr() as *mut _, read_len)
                    })
                    .unwrap_or(-1)
            }
        };

        if n < 0 {
            return Err(io::Error::other("gzread failed"));
        }
        usize::try_from(n).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "read size overflow")
        })
    }

    pub fn read(&mut self, buf: &mut [u8]) -> c_int
    {
        match self.mode {
            GzMode::Passthrough => match self.read_impl_pass_through(buf) {
                Ok(size) => c_int::try_from(size).unwrap_or(c_int::MAX),
                Err(_) => -1,
            },
            GzMode::Virtual => {
                if let Some(byte) = self.pushback.take() {
                    if buf.is_empty() {
                        return 0;
                    }
                    buf[0] = byte;
                    return 1;
                }

                match self.virtual_reader.as_mut() {
                    Some(reader) => match reader.read(buf) {
                        Ok(size) => c_int::try_from(size).unwrap_or(c_int::MAX),
                        Err(_) => -1,
                    },
                    None => -1,
                }
            }
        }
    }

    pub fn write(&mut self, buf: &[u8]) -> c_int
    {
        match self.mode {
            GzMode::Passthrough => {
                let handle =
                    self.passthrough_handle.unwrap_or(core::ptr::null_mut());
                unsafe {
                    real_gzwrite()
                        .map(|gzwrite| {
                            gzwrite(
                                handle,
                                buf.as_ptr() as *const c_void,
                                c_uint::try_from(buf.len())
                                    .unwrap_or(c_uint::MAX),
                            )
                        })
                        .unwrap_or(-1)
                }
            }
            GzMode::Virtual => {
                // Writing to sfasta-backed virtual streams is intentionally not
                // supported.
                -1
            }
        }
    }

    pub fn close(self) -> c_int
    {
        match self.mode {
            GzMode::Passthrough => {
                let handle =
                    self.passthrough_handle.unwrap_or(core::ptr::null_mut());
                if handle.is_null() {
                    0
                } else {
                    unsafe {
                        real_gzclose()
                            .map(|gzclose| gzclose(handle))
                            .unwrap_or(-1)
                    }
                }
            }
            GzMode::Virtual => 0,
        }
    }

    pub fn seek(&mut self, offset: c_long, whence: c_int) -> c_long
    {
        match self.mode {
            GzMode::Passthrough => {
                let handle =
                    self.passthrough_handle.unwrap_or(core::ptr::null_mut());
                unsafe {
                    real_gzseek()
                        .map(|gzseek| gzseek(handle, offset, whence))
                        .unwrap_or(-1)
                }
            }
            GzMode::Virtual => -1,
        }
    }

    pub fn tell(&mut self) -> c_long
    {
        match self.mode {
            GzMode::Passthrough => {
                let handle =
                    self.passthrough_handle.unwrap_or(core::ptr::null_mut());
                unsafe {
                    real_gztell().map(|gztell| gztell(handle)).unwrap_or(-1)
                }
            }
            GzMode::Virtual => -1,
        }
    }

    pub fn rewind(&mut self) -> c_int
    {
        match self.mode {
            GzMode::Passthrough => {
                let handle =
                    self.passthrough_handle.unwrap_or(core::ptr::null_mut());
                unsafe {
                    real_gzrewind()
                        .map(|gzrewind| gzrewind(handle))
                        .unwrap_or(-1)
                }
            }
            GzMode::Virtual => -1,
        }
    }

    pub fn gets(&mut self, buf: *mut c_char, len: c_int) -> *mut c_char
    {
        if buf.is_null() || len <= 1 {
            return core::ptr::null_mut();
        }

        let max_len = match usize::try_from(len) {
            Ok(v) => v,
            Err(_) => return core::ptr::null_mut(),
        };

        match self.mode {
            GzMode::Passthrough => {
                let handle =
                    self.passthrough_handle.unwrap_or(core::ptr::null_mut());
                unsafe {
                    real_gzgets()
                        .map(|gzgets| gzgets(handle, buf, len))
                        .unwrap_or(core::ptr::null_mut())
                }
            }
            GzMode::Virtual => {
                if max_len == 0 {
                    return core::ptr::null_mut();
                }

                let mut count = 0usize;
                while count + 1 < max_len {
                    let c = match self.read_one() {
                        Ok(Some(v)) => v,
                        Ok(None) => break,
                        Err(_) => return core::ptr::null_mut(),
                    };

                    unsafe {
                        buf.add(count).write(c as c_char);
                    }
                    count += 1;
                    if c == b'\n' {
                        break;
                    }
                }

                if count == 0 {
                    return core::ptr::null_mut();
                }

                unsafe {
                    buf.add(count).write(b'\0' as c_char);
                }
                buf
            }
        }
    }

    pub fn putc(&mut self, c: c_int) -> c_int
    {
        match self.mode {
            GzMode::Passthrough => {
                let handle =
                    self.passthrough_handle.unwrap_or(core::ptr::null_mut());
                unsafe {
                    real_gzputc().map(|gzputc| gzputc(handle, c)).unwrap_or(-1)
                }
            }
            GzMode::Virtual => -1,
        }
    }

    pub fn puts(&mut self, s: *const c_char) -> c_int
    {
        match self.mode {
            GzMode::Passthrough => {
                let handle =
                    self.passthrough_handle.unwrap_or(core::ptr::null_mut());
                unsafe {
                    real_gzputs().map(|gzputs| gzputs(handle, s)).unwrap_or(-1)
                }
            }
            GzMode::Virtual => -1,
        }
    }

    pub fn getc(&mut self) -> c_int
    {
        match self.mode {
            GzMode::Passthrough => {
                let handle =
                    self.passthrough_handle.unwrap_or(core::ptr::null_mut());
                unsafe {
                    real_gzgetc().map(|gzgetc| gzgetc(handle)).unwrap_or(-1)
                }
            }
            GzMode::Virtual => match self.read_one() {
                Ok(Some(v)) => c_int::from(v),
                Ok(None) => -1,
                Err(_) => -1,
            },
        }
    }

    pub fn ungetc(&mut self, c: c_int) -> c_int
    {
        match self.mode {
            GzMode::Passthrough => {
                let handle =
                    self.passthrough_handle.unwrap_or(core::ptr::null_mut());
                unsafe {
                    real_gzungetc()
                        .map(|gzungetc| gzungetc(c, handle))
                        .unwrap_or(-1)
                }
            }
            GzMode::Virtual => {
                let byte = u8::try_from(c).unwrap_or_default();
                self.pushback = Some(byte);
                c
            }
        }
    }

    pub fn eof(&mut self) -> c_int
    {
        match self.mode {
            GzMode::Passthrough => {
                if let Some(handle) = self.passthrough_handle {
                    unsafe {
                        real_gzeof().map(|gzeof| gzeof(handle)).unwrap_or(1)
                    }
                } else {
                    1
                }
            }
            GzMode::Virtual => {
                if self.pushback.is_some() {
                    0
                } else {
                    match self.read_one() {
                        Ok(Some(v)) => {
                            self.pushback = Some(v);
                            0
                        }
                        Ok(None) => 1,
                        Err(_) => 1,
                    }
                }
            }
        }
    }

    pub fn error(&mut self, errnum: *mut c_int) -> *const c_char
    {
        match self.mode {
            GzMode::Passthrough => {
                if let Some(handle) = self.passthrough_handle {
                    unsafe {
                        real_gzerror()
                            .map(|gzerror| gzerror(handle, errnum))
                            .unwrap_or_else(|| {
                                if !errnum.is_null() {
                                    *errnum = libc::EINVAL;
                                }
                                core::ptr::null()
                            })
                    }
                } else {
                    core::ptr::null()
                }
            }
            GzMode::Virtual => {
                if !errnum.is_null() {
                    unsafe {
                        *errnum = 0;
                    }
                }
                c"".as_ptr()
            }
        }
    }

    pub fn clear_err(&mut self)
    {
        if let Some(handle) = self.passthrough_handle {
            unsafe {
                if let Some(gzclearerr) = real_gzclearerr() {
                    gzclearerr(handle);
                }
            };
        }
    }

    pub fn setparams(&mut self, level: c_int, strategy: c_int) -> c_int
    {
        match self.mode {
            GzMode::Passthrough => {
                let handle =
                    self.passthrough_handle.unwrap_or(core::ptr::null_mut());
                unsafe {
                    real_gzsetparams()
                        .map(|gzsetparams| gzsetparams(handle, level, strategy))
                        .unwrap_or(-1)
                }
            }
            GzMode::Virtual => -1,
        }
    }

    pub fn buffer(&mut self, size: c_int) -> c_int
    {
        match self.mode {
            GzMode::Passthrough => {
                let size = match c_uint::try_from(size) {
                    Ok(v) => v,
                    Err(_) => c_uint::MAX,
                };
                let handle =
                    self.passthrough_handle.unwrap_or(core::ptr::null_mut());
                unsafe {
                    real_gzbuffer()
                        .map(|gzbuffer| gzbuffer(handle, size))
                        .unwrap_or(-1)
                }
            }
            GzMode::Virtual => -1,
        }
    }

    pub fn offset(&self) -> c_long
    {
        match self.mode {
            GzMode::Passthrough => {
                if let Some(handle) = self.passthrough_handle {
                    unsafe {
                        real_gzoffset()
                            .map(|gzoffset| gzoffset(handle))
                            .unwrap_or(-1)
                    }
                } else {
                    -1
                }
            }
            GzMode::Virtual => -1,
        }
    }

    pub fn read_one(&mut self) -> io::Result<Option<u8>>
    {
        if let Some(byte) = self.pushback.take() {
            return Ok(Some(byte));
        }

        match self.mode {
            GzMode::Passthrough => {
                let mut one = [0u8; 1];
                let n = self.read_impl_pass_through(&mut one)?;
                if n == 0 {
                    Ok(None)
                } else {
                    Ok(Some(one[0]))
                }
            }
            GzMode::Virtual => {
                let mut one = [0u8; 1];
                if let Some(reader) = self.virtual_reader.as_mut() {
                    match reader.read(&mut one) {
                        Ok(0) => Ok(None),
                        Ok(_) => Ok(Some(one[0])),
                        Err(_) => Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "read failed",
                        )),
                    }
                } else {
                    Ok(None)
                }
            }
        }
    }
}

fn should_treat_as_sfasta(path: &str) -> bool
{
    if path.ends_with(".sfasta") || path.ends_with(".sfa") {
        return true;
    }

    if let Ok(mut file) = std::fs::File::open(path) {
        let mut header = [0u8; 6];
        if file.read_exact(&mut header).is_ok() {
            return header == *b"sfasta";
        }
    }
    false
}

#[cfg(feature = "binseq-backend")]
fn should_treat_as_binseq(path: &str) -> bool
{
    matches!(
        std::path::Path::new(path)
            .extension()
            .and_then(|ext| ext.to_str()),
        Some("cbq" | "vbq" | "bq")
    )
}

#[cfg(not(feature = "binseq-backend"))]
fn should_treat_as_binseq(_: &str) -> bool
{
    false
}

fn detect_virtual_format(path: &str) -> Option<VirtualFormat>
{
    if should_treat_as_sfasta(path) {
        return Some(VirtualFormat::Sfasta);
    }
    if should_treat_as_binseq(path) {
        #[cfg(feature = "binseq-backend")]
        {
            return Some(VirtualFormat::Binseq);
        }
    }
    None
}

fn detect_direct_virtual_format(path: &str) -> Option<VirtualFormat>
{
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".sfasta") || lower.ends_with(".sfa") {
        return Some(VirtualFormat::Sfasta);
    }
    #[cfg(feature = "binseq-backend")]
    {
        if lower.ends_with(".cbq")
            || lower.ends_with(".vbq")
            || lower.ends_with(".bq")
        {
            return Some(VirtualFormat::Binseq);
        }
    }
    None
}

fn output_mode_for_path(path: &str) -> VirtualOutputMode
{
    if is_fastq_like_path(path) {
        VirtualOutputMode::Fastq
    } else {
        VirtualOutputMode::Fasta
    }
}

fn is_fastq_like_path(path: &str) -> bool
{
    let mut lower = path.to_ascii_lowercase();
    for suffix in [".sfasta", ".sfa"] {
        if lower.ends_with(suffix) {
            lower.truncate(lower.len() - suffix.len());
            break;
        }
    }
    for suffix in [".bgz", ".fgz", ".gz"] {
        if lower.ends_with(suffix) {
            lower.truncate(lower.len() - suffix.len());
            break;
        }
    }
    lower.ends_with(".fastq") || lower.ends_with(".fq")
}

fn is_read_mode(mode: &str) -> bool
{
    mode.contains('r') && !mode.contains('w')
}

const COMPRESSED_FASTA_SUFFIXES: &[&str] = &[".bgz", ".fgz", ".gz"];

fn fallback_sfasta_path(path: &str) -> Option<String>
{
    let lower = path.to_ascii_lowercase();
    let mut mapped = None;
    for suffix in COMPRESSED_FASTA_SUFFIXES {
        if lower.ends_with(suffix) {
            let idx = path.len() - suffix.len();
            mapped = Some(&path[..idx]);
            break;
        }
    }

    let mapped = mapped?;
    if mapped.is_empty() {
        return None;
    }

    let candidate = format!("{}.sfasta", mapped);
    if std::path::Path::new(&candidate).exists() {
        Some(candidate)
    } else {
        None
    }
}

#[cfg(feature = "binseq-backend")]
fn fallback_binseq_path(path: &str) -> Option<String>
{
    let lower = path.to_ascii_lowercase();
    let mut mapped = None;
    for suffix in COMPRESSED_FASTA_SUFFIXES {
        if lower.ends_with(suffix) {
            let idx = path.len() - suffix.len();
            mapped = Some(&path[..idx]);
            break;
        }
    }

    let mapped = mapped?;
    for ext in ["cbq", "vbq", "bq"] {
        let candidate = format!("{}.{}", mapped, ext);
        if std::path::Path::new(&candidate).exists() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(not(feature = "binseq-backend"))]
fn fallback_binseq_path(_: &str) -> Option<String>
{
    None
}

fn fallback_virtual_path(path: &str) -> Option<String>
{
    fallback_sfasta_path(path).or_else(|| fallback_binseq_path(path))
}

fn resolve_virtual_path(original: &str, mode: &str) -> String
{
    if !is_read_mode(mode) {
        return original.to_string();
    }

    if std::path::Path::new(original).exists() {
        return original.to_string();
    }

    if preload_config().path_fallback {
        fallback_virtual_path(original).unwrap_or_else(|| original.to_string())
    } else {
        original.to_string()
    }
}

#[cfg(unix)]
fn apply_fadvise(file: &std::fs::File) -> io::Result<()>
{
    let advice = match preload_config().fadvise {
        FadviseMode::Random => PosixFadviseAdvice::POSIX_FADV_RANDOM,
        FadviseMode::Sequential => PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
        FadviseMode::Off => return Ok(()),
    };
    fcntl::posix_fadvise(file, 0, 0, advice)
        .map(|_| ())
        .map_err(io::Error::other)
}

#[cfg(not(unix))]
fn apply_fadvise(_: &std::fs::File) -> io::Result<()>
{
    Ok(())
}

fn parse_bool_value(value: Option<String>, default: bool) -> bool
{
    match value {
        Some(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        None => default,
    }
}

fn parse_usize_value(
    value: Option<String>,
    default: usize,
    min: usize,
    max: usize,
) -> usize
{
    value
        .and_then(|value| value.trim().parse::<usize>().ok())
        .map(|value| value.clamp(min, max))
        .unwrap_or(default)
}

fn parse_fadvise_value(value: Option<String>) -> FadviseMode
{
    match value
        .unwrap_or_else(|| "random".to_string())
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "off" | "none" | "0" => FadviseMode::Off,
        "sequential" | "seq" => FadviseMode::Sequential,
        _ => FadviseMode::Random,
    }
}

fn build_preload_config<F>(mut get: F) -> PreloadConfig
where
    F: FnMut(&str) -> Option<String>,
{
    PreloadConfig {
        decode_threads: parse_usize_value(
            get("SFASTA_PRELOAD_THREADS"),
            4,
            1,
            64,
        ),
        prefetch_records: parse_usize_value(
            get("SFASTA_PRELOAD_PREFETCH_RECORDS"),
            16,
            1,
            1024,
        ),
        path_fallback: !parse_bool_value(
            get("SFASTA_PRELOAD_DISABLE_FALLBACK"),
            false,
        ),
        plain_hooks: !parse_bool_value(
            get("SFASTA_PRELOAD_DISABLE_PLAIN_HOOKS"),
            false,
        ),
        fadvise: parse_fadvise_value(get("SFASTA_PRELOAD_FADVISE")),
    }
}

fn preload_config() -> &'static PreloadConfig
{
    static CONFIG: OnceLock<PreloadConfig> = OnceLock::new();
    CONFIG.get_or_init(|| build_preload_config(|key| std::env::var(key).ok()))
}

fn plain_hooks_enabled() -> bool
{
    preload_config().plain_hooks
        && std::env::var("LD_PRELOAD")
            .ok()
            .map(|value| value.contains("libsfasta_translator.so"))
            .unwrap_or(false)
}

fn open_virtual_backend(
    path: &str,
    format: VirtualFormat,
    output_mode: VirtualOutputMode,
) -> io::Result<(ReaderBackend, usize)>
{
    match format {
        VirtualFormat::Sfasta => open_sfasta_backend(path, output_mode),
        #[cfg(feature = "binseq-backend")]
        VirtualFormat::Binseq => open_binseq_backend(path),
    }
}

fn direct_plain_virtual_backend(
    path: &str,
) -> Option<(String, VirtualFormat, VirtualOutputMode)>
{
    if !plain_hooks_enabled() {
        return None;
    }
    let _guard = PlainHookGuard::enter()?;
    detect_direct_virtual_format(path)
        .map(|format| (path.to_string(), format, output_mode_for_path(path)))
}

fn direct_plain_virtual_path(path: &str) -> Option<String>
{
    direct_plain_virtual_backend(path).map(|(path, _, _)| path)
}

fn spawn_plain_virtual_fd(
    path: &str,
    format: VirtualFormat,
    output_mode: VirtualOutputMode,
) -> io::Result<c_int>
{
    let mut fds = [0; 2];
    let pipe_result = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if pipe_result != 0 {
        return Err(io::Error::last_os_error());
    }

    let read_fd = fds[0];
    let write_fd = fds[1];
    let path = path.to_string();
    thread::spawn(move || {
        let Some(_guard) = PlainHookGuard::enter() else {
            unsafe {
                libc::close(write_fd);
            }
            return;
        };
        let _bypass = PlainHookBypass::enter();
        let mut file = unsafe { std::fs::File::from_raw_fd(write_fd) };
        let mut reader = match VirtualReader::open(&path, format, output_mode) {
            Ok(reader) => reader,
            Err(_) => return,
        };
        let mut buffer = vec![0u8; 1 << 20];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if file.write_all(&buffer[..n]).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    Ok(read_fd)
}

fn open_plain_virtual_fd(path: &str) -> io::Result<Option<c_int>>
{
    let Some((resolved, format, output_mode)) = direct_plain_virtual_backend(path)
    else {
        return Ok(None);
    };
    spawn_plain_virtual_fd(&resolved, format, output_mode).map(Some)
}

fn plain_virtual_metadata_path(path: &str) -> Option<String>
{
    direct_plain_virtual_path(path)
}

fn open_real_readonly_file(path: &str) -> io::Result<std::fs::File>
{
    let c_path = CString::new(path).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "invalid path")
    })?;
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat,
            libc::AT_FDCWD,
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
            0,
        ) as c_int
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

fn open_sfasta_backend(
    path: &str,
    output_mode: VirtualOutputMode,
) -> io::Result<(ReaderBackend, usize)>
{
    let _guard = PlainHookGuard::enter();
    let file = open_real_readonly_file(path)?;
    let metadata = file.metadata()?;
    if metadata.len() < 128 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file too small to be a valid SFASTA",
        ));
    }
    let reader = std::io::BufReader::new(file);
    let mut sfasta = SfastaParser::open_from_buffer(reader)
        .map_err(|x| io::Error::new(io::ErrorKind::InvalidData, x))?;
    if output_mode == VirtualOutputMode::Fastq && !sfasta.has_quality_scores() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "FASTQ virtual output requires quality scores",
        ));
    }
    let total = sfasta.len();
    Ok((ReaderBackend::DirectSfasta(Box::new(sfasta)), total))
}

#[cfg(feature = "binseq-backend")]
fn open_binseq_backend(path: &str) -> io::Result<(ReaderBackend, usize)>
{
    let _guard = PlainHookGuard::enter();
    let reader = BinseqReader::new(path).map_err(|err| {
        io::Error::new(io::ErrorKind::InvalidData, err.to_string())
    })?;
    let total = reader.num_records().map_err(|err| {
        io::Error::new(io::ErrorKind::InvalidData, err.to_string())
    })?;
    let config = preload_config();
    let (sender, receiver) = mpsc::sync_channel(config.prefetch_records.max(1));
    let worker_count = config.decode_threads.min(total.max(1));
    let mut handles = Vec::with_capacity(worker_count);
    let path = Arc::new(path.to_string());
    for range in split_ranges(total, worker_count) {
        let sender = sender.clone();
        let path = Arc::clone(&path);
        handles.push(thread::spawn(move || {
            worker_decode_loop_binseq(path, range, sender);
        }));
    }
    drop(sender);
    Ok((
        ReaderBackend::Parallel {
            next_fetch_index: 0,
            receiver,
            pending: BTreeMap::new(),
            handles,
        },
        total,
    ))
}

fn format_sfasta_record(
    sfasta: &mut Sfasta<'static>,
    idx: usize,
    output_mode: VirtualOutputMode,
) -> io::Result<Option<Vec<u8>>>
{
    if output_mode == VirtualOutputMode::Fastq {
        let mut out = Vec::new();
        sfasta
            .write_fastq_range(&mut out, idx, idx.saturating_add(1))
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        return Ok(Some(out));
    }

    let sequence = match sfasta.get_sequence_by_index(idx) {
        Ok(Some(v)) => v,
        Ok(None) => return Ok(None),
        Err(x) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Error reading sequence #{idx}: {x}"),
            ))
        }
    };

    let mut out = Vec::new();
    let id = sequence
        .id
        .unwrap_or_else(|| format!("seq{idx}").into_bytes());
    out.extend_from_slice(b">");
    out.extend_from_slice(&id);

    if let Some(header) = sequence.header {
        if !header.is_empty() {
            out.extend_from_slice(b" ");
            out.extend_from_slice(&header);
        }
    }

    out.push(b'\n');

    if let Some(seq) = sequence.sequence {
        out.extend_from_slice(&seq);
        if !seq.ends_with(b"\n") {
            out.push(b'\n');
        }
    } else {
        out.push(b'\n');
    }

    Ok(Some(out))
}

#[cfg(feature = "binseq-backend")]
fn format_binseq_record<R: BinseqRecord>(record: &R) -> io::Result<Vec<u8>>
{
    let mut out = Vec::new();
    out.push(b'>');
    let header = record.sheader();
    if header.is_empty() {
        let fallback = record.index().to_string();
        out.extend_from_slice(fallback.as_bytes());
    } else {
        out.extend_from_slice(header);
    }
    out.push(b'\n');
    out.extend_from_slice(record.sseq());
    if !record.sseq().ends_with(b"\n") {
        out.push(b'\n');
    }
    Ok(out)
}

#[cfg(feature = "binseq-backend")]
#[derive(Clone)]
struct BinseqSender
{
    sender: SyncSender<PrefetchedRecord>,
}

#[cfg(feature = "binseq-backend")]
impl ParallelProcessor for BinseqSender
{
    fn process_record<R: BinseqRecord>(
        &mut self,
        record: R,
    ) -> binseq::Result<()>
    {
        let index = record.index() as usize;
        let payload =
            format_binseq_record(&record).map_err(binseq::Error::from)?;
        self.sender
            .send(PrefetchedRecord {
                index,
                payload: Ok(payload),
            })
            .map_err(|_| {
                binseq::Error::from(io::Error::other("receiver dropped"))
            })?;
        Ok(())
    }
}

#[cfg(feature = "binseq-backend")]
fn worker_decode_loop_binseq(
    path: Arc<String>,
    range: std::ops::Range<usize>,
    sender: SyncSender<PrefetchedRecord>,
)
{
    let reader = match BinseqReader::new(path.as_str()) {
        Ok(reader) => reader,
        Err(err) => {
            let _ = sender.send(PrefetchedRecord {
                index: usize::MAX,
                payload: Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    err.to_string(),
                )),
            });
            return;
        }
    };

    let processor = BinseqSender {
        sender: sender.clone(),
    };
    if let Err(err) = reader.process_parallel_range(processor, 1, range) {
        let _ = sender.send(PrefetchedRecord {
            index: usize::MAX,
            payload: Err(io::Error::new(
                io::ErrorKind::InvalidData,
                err.to_string(),
            )),
        });
    }
}

#[cfg(feature = "binseq-backend")]
fn split_ranges(total: usize, parts: usize) -> Vec<std::ops::Range<usize>>
{
    if total == 0 || parts == 0 {
        return Vec::new();
    }

    let base = total / parts;
    let extra = total % parts;
    let mut start = 0usize;
    let mut out = Vec::with_capacity(parts);
    for i in 0..parts {
        let len = base + usize::from(i < extra);
        if len == 0 {
            continue;
        }
        let end = start + len;
        out.push(start..end);
        start = end;
    }
    out
}

fn resolve_gzopen() -> Option<GzOpenFn>
{
    static SYMBOL: OnceLock<Option<GzOpenFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"gzopen".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzOpenFn>(sym))
    })
}

fn resolve_gzread() -> Option<GzReadFn>
{
    static SYMBOL: OnceLock<Option<GzReadFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"gzread".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzReadFn>(sym))
    })
}

fn resolve_gzwrite() -> Option<GzWriteFn>
{
    static SYMBOL: OnceLock<Option<GzWriteFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"gzwrite".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzWriteFn>(sym))
    })
}

fn resolve_gzclose() -> Option<GzCloseFn>
{
    static SYMBOL: OnceLock<Option<GzCloseFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"gzclose".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzCloseFn>(sym))
    })
}

fn resolve_gzseek() -> Option<GzSeekFn>
{
    static SYMBOL: OnceLock<Option<GzSeekFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"gzseek".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzSeekFn>(sym))
    })
}

fn resolve_gztell() -> Option<GzTellFn>
{
    static SYMBOL: OnceLock<Option<GzTellFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"gztell".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzTellFn>(sym))
    })
}

fn resolve_gzrewind() -> Option<GzRewindFn>
{
    static SYMBOL: OnceLock<Option<GzRewindFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"gzrewind".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzRewindFn>(sym))
    })
}

fn resolve_gzoffset() -> Option<GzOffsetFn>
{
    static SYMBOL: OnceLock<Option<GzOffsetFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"gzoffset".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzOffsetFn>(sym))
    })
}

fn resolve_gzdopen() -> Option<GzDopenFn>
{
    static SYMBOL: OnceLock<Option<GzDopenFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"gzdopen".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzDopenFn>(sym))
    })
}

fn resolve_gzclose_r() -> Option<GzCloseFn>
{
    static SYMBOL: OnceLock<Option<GzCloseFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"gzclose_r".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzCloseFn>(sym))
    })
}

fn resolve_gzclose_w() -> Option<GzCloseFn>
{
    static SYMBOL: OnceLock<Option<GzCloseFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"gzclose_w".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzCloseFn>(sym))
    })
}

fn resolve_gzgets() -> Option<GzGetsFn>
{
    static SYMBOL: OnceLock<Option<GzGetsFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"gzgets".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzGetsFn>(sym))
    })
}

fn resolve_gzputc() -> Option<GzPutCFn>
{
    static SYMBOL: OnceLock<Option<GzPutCFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"gzputc".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzPutCFn>(sym))
    })
}

fn resolve_gzgetc() -> Option<GzGetCFn>
{
    static SYMBOL: OnceLock<Option<GzGetCFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"gzgetc".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzGetCFn>(sym))
    })
}

fn resolve_gzungetc() -> Option<GzUngetCFn>
{
    static SYMBOL: OnceLock<Option<GzUngetCFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"gzungetc".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzUngetCFn>(sym))
    })
}

fn resolve_gzeof() -> Option<GzEOF>
{
    static SYMBOL: OnceLock<Option<GzEOF>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"gzeof".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzEOF>(sym))
    })
}

fn resolve_gzputs() -> Option<GzPutsFn>
{
    static SYMBOL: OnceLock<Option<GzPutsFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"gzputs".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzPutsFn>(sym))
    })
}

fn resolve_gzerror() -> Option<GzErrorFn>
{
    static SYMBOL: OnceLock<Option<GzErrorFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"gzerror".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzErrorFn>(sym))
    })
}

fn resolve_gzclearerr() -> Option<GzClearErrFn>
{
    static SYMBOL: OnceLock<Option<GzClearErrFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"gzclearerr".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzClearErrFn>(sym))
    })
}

fn resolve_bgzf_dopen() -> Option<BgzfDopenFn>
{
    static SYMBOL: OnceLock<Option<BgzfDopenFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"bgzf_dopen".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, BgzfDopenFn>(sym))
    })
}

fn resolve_bgzf_read() -> Option<BgzfReadFn>
{
    static SYMBOL: OnceLock<Option<BgzfReadFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"bgzf_read".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, BgzfReadFn>(sym))
    })
}

fn resolve_bgzf_write() -> Option<BgzfWriteFn>
{
    static SYMBOL: OnceLock<Option<BgzfWriteFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"bgzf_write".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, BgzfWriteFn>(sym))
    })
}

fn resolve_bgzf_close() -> Option<BgzfCloseFn>
{
    static SYMBOL: OnceLock<Option<BgzfCloseFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"bgzf_close".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, BgzfCloseFn>(sym))
    })
}

fn resolve_bgzf_seek() -> Option<BgzfSeekFn>
{
    static SYMBOL: OnceLock<Option<BgzfSeekFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"bgzf_seek".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, BgzfSeekFn>(sym))
    })
}

fn resolve_bgzf_tell() -> Option<BgzfTellFn>
{
    static SYMBOL: OnceLock<Option<BgzfTellFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"bgzf_tell".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, BgzfTellFn>(sym))
    })
}

fn resolve_bgzf_flush() -> Option<BgzfFlushFn>
{
    static SYMBOL: OnceLock<Option<BgzfFlushFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"bgzf_flush".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, BgzfFlushFn>(sym))
    })
}

fn resolve_gzbuffer() -> Option<GzBufferFn>
{
    static SYMBOL: OnceLock<Option<GzBufferFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"gzbuffer".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzBufferFn>(sym))
    })
}

fn resolve_gzsetparams() -> Option<GzSetParamsFn>
{
    static SYMBOL: OnceLock<Option<GzSetParamsFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"gzsetparams".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, GzSetParamsFn>(sym))
    })
}

fn resolve_mmap() -> Option<MMapFn>
{
    static SYMBOL: OnceLock<Option<MMapFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"mmap".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, MMapFn>(sym))
    })
}

fn resolve_munmap() -> Option<MUnmapFn>
{
    static SYMBOL: OnceLock<Option<MUnmapFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"munmap".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, MUnmapFn>(sym))
    })
}

fn resolve_fopen() -> Option<FOpenFn>
{
    unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"fopen".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut libc::c_void, FOpenFn>(sym))
    }
}

fn resolve_fopen64() -> Option<FOpenFn>
{
    unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"fopen64".as_ptr() as *const _);
        if sym.is_null() {
            return resolve_fopen();
        }
        Some(std::mem::transmute::<*mut libc::c_void, FOpenFn>(sym))
    }
}

fn resolve_access() -> Option<AccessFn>
{
    unsafe {
        let sym = libc::dlsym(libc::RTLD_NEXT, c"access".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut libc::c_void, AccessFn>(sym))
    }
}

fn resolve_faccessat() -> Option<FAccessAtFn>
{
    unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"faccessat".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut libc::c_void, FAccessAtFn>(sym))
    }
}

fn resolve_newfstatat() -> Option<NewFStatAtFn>
{
    unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"newfstatat".as_ptr() as *const _);
        if !sym.is_null() {
            return Some(
                std::mem::transmute::<*mut libc::c_void, NewFStatAtFn>(sym),
            );
        }
        let fallback =
            libc::dlsym(libc::RTLD_NEXT, c"fstatat".as_ptr() as *const _);
        if fallback.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut libc::c_void, NewFStatAtFn>(
            fallback,
        ))
    }
}

fn resolve_uncompress() -> Option<UncompressFn>
{
    static SYMBOL: OnceLock<Option<UncompressFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"uncompress".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, UncompressFn>(sym))
    })
}

fn resolve_zlib_version() -> Option<ZlibVersionFn>
{
    static SYMBOL: OnceLock<Option<ZlibVersionFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, c"zlibVersion".as_ptr() as *const _);
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, ZlibVersionFn>(sym))
    })
}

fn real_gzopen() -> Option<GzOpenFn>
{
    resolve_gzopen()
}

fn real_fopen() -> Option<FOpenFn>
{
    resolve_fopen()
}

fn real_fopen64() -> Option<FOpenFn>
{
    resolve_fopen64()
}

fn real_access() -> Option<AccessFn>
{
    resolve_access()
}

fn real_faccessat() -> Option<FAccessAtFn>
{
    resolve_faccessat()
}

fn real_newfstatat() -> Option<NewFStatAtFn>
{
    resolve_newfstatat()
}

fn real_gzread() -> Option<GzReadFn>
{
    resolve_gzread()
}

fn real_gzwrite() -> Option<GzWriteFn>
{
    resolve_gzwrite()
}

fn real_gzclose() -> Option<GzCloseFn>
{
    resolve_gzclose()
}

fn real_gzseek() -> Option<GzSeekFn>
{
    resolve_gzseek()
}

fn real_gztell() -> Option<GzTellFn>
{
    resolve_gztell()
}

fn real_gzrewind() -> Option<GzRewindFn>
{
    resolve_gzrewind()
}

fn real_gzoffset() -> Option<GzOffsetFn>
{
    resolve_gzoffset()
}

fn real_gzdopen() -> Option<GzDopenFn>
{
    resolve_gzdopen()
}

fn real_gzclose_r() -> Option<GzCloseFn>
{
    resolve_gzclose_r()
}

fn real_gzclose_w() -> Option<GzCloseFn>
{
    resolve_gzclose_w()
}

fn real_gzgets() -> Option<GzGetsFn>
{
    resolve_gzgets()
}

fn real_gzputc() -> Option<GzPutCFn>
{
    resolve_gzputc()
}

fn real_gzgetc() -> Option<GzGetCFn>
{
    resolve_gzgetc()
}

fn real_gzungetc() -> Option<GzUngetCFn>
{
    resolve_gzungetc()
}

fn real_gzeof() -> Option<GzEOF>
{
    resolve_gzeof()
}

fn real_gzputs() -> Option<GzPutsFn>
{
    resolve_gzputs()
}

fn real_gzerror() -> Option<GzErrorFn>
{
    resolve_gzerror()
}

fn real_gzclearerr() -> Option<GzClearErrFn>
{
    resolve_gzclearerr()
}

fn real_bgzf_dopen() -> Option<BgzfDopenFn>
{
    resolve_bgzf_dopen()
}

fn real_bgzf_read() -> Option<BgzfReadFn>
{
    resolve_bgzf_read()
}

fn real_bgzf_write() -> Option<BgzfWriteFn>
{
    resolve_bgzf_write()
}

fn real_bgzf_close() -> Option<BgzfCloseFn>
{
    resolve_bgzf_close()
}

fn real_bgzf_seek() -> Option<BgzfSeekFn>
{
    resolve_bgzf_seek()
}

fn real_bgzf_tell() -> Option<BgzfTellFn>
{
    resolve_bgzf_tell()
}

fn real_bgzf_flush() -> Option<BgzfFlushFn>
{
    resolve_bgzf_flush()
}

fn real_gzbuffer() -> Option<GzBufferFn>
{
    resolve_gzbuffer()
}

fn real_gzsetparams() -> Option<GzSetParamsFn>
{
    resolve_gzsetparams()
}

fn real_mmap() -> Option<MMapFn>
{
    resolve_mmap()
}

fn real_munmap() -> Option<MUnmapFn>
{
    resolve_munmap()
}

fn real_uncompress() -> Option<UncompressFn>
{
    resolve_uncompress()
}

fn real_zlib_version() -> Option<ZlibVersionFn>
{
    resolve_zlib_version()
}

#[no_mangle]
pub extern "C" fn bgzf_open(
    path: *const c_char,
    mode: *const c_char,
) -> *mut GzFile
{
    GzFile::open(path, mode)
}

#[no_mangle]
pub extern "C" fn bgzf_dopen(fd: c_int, mode: *const c_char) -> *mut GzFile
{
    let handle = unsafe {
        real_bgzf_dopen()
            .map(|bgzf_dopen| bgzf_dopen(fd, mode))
            .unwrap_or(core::ptr::null_mut())
    };
    if handle.is_null() {
        return core::ptr::null_mut();
    }

    let file = GzFile {
        mode: GzMode::Passthrough,
        passthrough_handle: Some(handle),
        virtual_reader: None,
        pushback: None,
    };
    Box::into_raw(Box::new(file))
}

#[no_mangle]
pub extern "C" fn bgzf_read(
    file: *mut GzFile,
    buf: *mut c_void,
    len: libc::size_t,
) -> libc::ssize_t
{
    if file.is_null() || (buf.is_null() && len != 0) {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    match gz_file.mode {
        GzMode::Passthrough => {
            let handle =
                gz_file.passthrough_handle.unwrap_or(core::ptr::null_mut());
            if handle.is_null() {
                return -1;
            }

            unsafe {
                real_bgzf_read()
                    .map(|bgzf_read| bgzf_read(handle, buf, len))
                    .unwrap_or(-1)
            }
        }
        GzMode::Virtual => {
            let buffer =
                unsafe { std::slice::from_raw_parts_mut(buf as *mut u8, len) };
            gz_file.read(buffer) as libc::ssize_t
        }
    }
}

#[no_mangle]
pub extern "C" fn bgzf_write(
    file: *mut GzFile,
    buf: *const c_void,
    len: libc::size_t,
) -> libc::ssize_t
{
    if file.is_null() || (buf.is_null() && len != 0) {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    match gz_file.mode {
        GzMode::Passthrough => {
            let handle =
                gz_file.passthrough_handle.unwrap_or(core::ptr::null_mut());
            if handle.is_null() {
                return -1;
            }

            unsafe {
                real_bgzf_write()
                    .map(|bgzf_write| bgzf_write(handle, buf, len))
                    .unwrap_or(-1)
            }
        }
        GzMode::Virtual => -1,
    }
}

#[no_mangle]
pub extern "C" fn bgzf_close(file: *mut GzFile) -> c_int
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { Box::from_raw(file) };
    match gz_file.mode {
        GzMode::Passthrough => {
            let handle =
                gz_file.passthrough_handle.unwrap_or(core::ptr::null_mut());
            if handle.is_null() {
                0
            } else {
                unsafe {
                    real_bgzf_close()
                        .map(|bgzf_close| bgzf_close(handle))
                        .unwrap_or(-1)
                }
            }
        }
        GzMode::Virtual => 0,
    }
}

#[no_mangle]
pub extern "C" fn bgzf_seek(
    file: *mut GzFile,
    offset: i64,
    whence: c_int,
) -> i64
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    if let GzMode::Passthrough = gz_file.mode {
        if let Some(handle) = gz_file.passthrough_handle {
            return unsafe {
                real_bgzf_seek()
                    .map(|bgzf_seek| bgzf_seek(handle, offset, whence))
                    .unwrap_or(-1)
            };
        }
    }
    -1
}

#[no_mangle]
pub extern "C" fn bgzf_tell(file: *mut GzFile) -> i64
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    if let GzMode::Passthrough = gz_file.mode {
        if let Some(handle) = gz_file.passthrough_handle {
            if let Some(tell_impl) = real_bgzf_tell() {
                return unsafe { tell_impl(handle) };
            }
            return -1;
        }
    }
    -1
}

#[no_mangle]
pub extern "C" fn bgzf_flush(file: *mut GzFile) -> c_int
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    match gz_file.mode {
        GzMode::Passthrough => {
            let handle =
                gz_file.passthrough_handle.unwrap_or(core::ptr::null_mut());
            if handle.is_null() {
                -1
            } else {
                unsafe {
                    real_bgzf_flush()
                        .map(|bgzf_flush| bgzf_flush(handle))
                        .unwrap_or(-1)
                }
            }
        }
        GzMode::Virtual => 0,
    }
}

#[no_mangle]
pub extern "C" fn gzopen(
    path: *const c_char,
    mode: *const c_char,
) -> *mut GzFile
{
    GzFile::open(path, mode)
}

#[no_mangle]
pub extern "C" fn gzread(
    file: *mut GzFile,
    buf: *mut c_void,
    len: c_uint,
) -> c_int
{
    if file.is_null() || (buf.is_null() && len != 0) {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    let buffer =
        unsafe { std::slice::from_raw_parts_mut(buf as *mut u8, len as usize) };
    gz_file.read(buffer)
}

#[no_mangle]
pub extern "C" fn gzwrite(
    file: *mut GzFile,
    buf: *const c_void,
    len: c_uint,
) -> c_int
{
    if file.is_null() || (buf.is_null() && len != 0) {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    let buffer =
        unsafe { std::slice::from_raw_parts(buf as *const u8, len as usize) };
    gz_file.write(buffer)
}

#[no_mangle]
pub extern "C" fn gzclose(file: *mut GzFile) -> c_int
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { Box::from_raw(file) };
    gz_file.close()
}

#[no_mangle]
pub extern "C" fn gzseek(
    file: *mut GzFile,
    offset: c_long,
    whence: c_int,
) -> c_long
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    gz_file.seek(offset, whence)
}

#[no_mangle]
pub extern "C" fn gztell(file: *mut GzFile) -> c_long
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    gz_file.tell()
}

#[no_mangle]
pub extern "C" fn gzrewind(file: *mut GzFile) -> c_int
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    gz_file.rewind()
}

#[no_mangle]
pub extern "C" fn gzgets(
    file: *mut GzFile,
    buf: *mut c_char,
    len: c_int,
) -> *mut c_char
{
    if file.is_null() {
        return core::ptr::null_mut();
    }
    let gz_file = unsafe { &mut *file };
    gz_file.gets(buf, len)
}

#[no_mangle]
pub extern "C" fn gzputc(file: *mut GzFile, c: c_int) -> c_int
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    gz_file.putc(c)
}

#[no_mangle]
pub extern "C" fn gzputs(file: *mut GzFile, s: *const c_char) -> c_int
{
    if file.is_null() || s.is_null() {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    gz_file.puts(s)
}

#[no_mangle]
pub extern "C" fn gzgetc(file: *mut GzFile) -> c_int
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    gz_file.getc()
}

#[no_mangle]
pub extern "C" fn gzungetc(c: c_int, file: *mut GzFile) -> c_int
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    gz_file.ungetc(c)
}

#[no_mangle]
pub extern "C" fn gzeof(file: *mut GzFile) -> c_int
{
    if file.is_null() {
        return 1;
    }
    let gz_file = unsafe { &mut *file };
    gz_file.eof()
}

#[no_mangle]
pub extern "C" fn gzerror(
    file: *mut GzFile,
    errnum: *mut c_int,
) -> *const c_char
{
    if file.is_null() {
        if !errnum.is_null() {
            unsafe {
                *errnum = libc::EINVAL;
            }
        }
        return core::ptr::null();
    }
    let gz_file = unsafe { &mut *file };
    gz_file.error(errnum)
}

#[no_mangle]
pub extern "C" fn gzclearerr(file: *mut GzFile)
{
    if file.is_null() {
        return;
    }
    let gz_file = unsafe { &mut *file };
    gz_file.clear_err();
}

#[no_mangle]
pub extern "C" fn gzoffset(file: *mut GzFile) -> c_long
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    gz_file.offset()
}

#[no_mangle]
pub extern "C" fn gzbuffer(file: *mut GzFile, size: c_uint) -> c_int
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    gz_file.buffer(size.try_into().unwrap_or(c_int::MAX))
}

#[no_mangle]
pub extern "C" fn gzsetparams(
    file: *mut GzFile,
    level: c_int,
    strategy: c_int,
) -> c_int
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { &mut *file };
    gz_file.setparams(level, strategy)
}

#[no_mangle]
pub extern "C" fn uncompress(
    dest: *mut c_uchar,
    dest_len: *mut c_ulong,
    source: *const c_uchar,
    source_len: c_ulong,
) -> c_int
{
    unsafe {
        real_uncompress()
            .map(|uncompress| uncompress(dest, dest_len, source, source_len))
            .unwrap_or(-1)
    }
}

#[no_mangle]
pub extern "C" fn zlibVersion() -> *const c_char
{
    static UNKNOWN_ZLIB: &[u8] = b"unknown\0";
    unsafe {
        real_zlib_version()
            .map(|zlib_version| zlib_version())
            .unwrap_or(UNKNOWN_ZLIB.as_ptr().cast())
    }
}

#[no_mangle]
pub unsafe extern "C" fn sfasta_fopen_impl(
    pathname: *const c_char,
    mode: *const c_char,
    use_fopen64: c_int,
) -> *mut libc::FILE
{
    let passthrough = || {
        if use_fopen64 != 0 {
            real_fopen64()
                .map(|fopen| fopen(pathname, mode))
                .unwrap_or(core::ptr::null_mut())
        } else {
            real_fopen()
                .map(|fopen| fopen(pathname, mode))
                .unwrap_or(core::ptr::null_mut())
        }
    };

    if pathname.is_null() || mode.is_null() || plain_hook_reentry_active() {
        return passthrough();
    }

    let Some(mode_str) = unsafe { CStr::from_ptr(mode) }.to_str().ok() else {
        return passthrough();
    };
    if !is_read_mode(mode_str) {
        return passthrough();
    }

    let Some(path_str) = unsafe { CStr::from_ptr(pathname) }.to_str().ok()
    else {
        return passthrough();
    };

    match open_plain_virtual_fd(path_str) {
        Ok(Some(fd)) => {
            let file = libc::fdopen(fd, mode);
            if file.is_null() {
                let _ = libc::close(fd);
            }
            file
        }
        Ok(None) | Err(_) => passthrough(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn open(
    pathname: *const c_char,
    flags: c_int,
    mode: libc::mode_t,
) -> c_int
{
    openat(libc::AT_FDCWD, pathname, flags, mode)
}

#[no_mangle]
pub unsafe extern "C" fn open64(
    pathname: *const c_char,
    flags: c_int,
    mode: libc::mode_t,
) -> c_int
{
    openat(libc::AT_FDCWD, pathname, flags, mode)
}

#[no_mangle]
pub unsafe extern "C" fn openat(
    dirfd: c_int,
    pathname: *const c_char,
    flags: c_int,
    mode: libc::mode_t,
) -> c_int
{
    let passthrough = || {
        libc::syscall(libc::SYS_openat, dirfd, pathname, flags, mode) as c_int
    };

    if pathname.is_null()
        || plain_hook_reentry_active()
        || !is_read_only_open_flags(flags)
    {
        return passthrough();
    }

    let Some(path_str) = unsafe { CStr::from_ptr(pathname) }.to_str().ok()
    else {
        return passthrough();
    };

    match open_plain_virtual_fd(path_str) {
        Ok(Some(fd)) => fd,
        Ok(None) | Err(_) => passthrough(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn openat64(
    dirfd: c_int,
    pathname: *const c_char,
    flags: c_int,
    mode: libc::mode_t,
) -> c_int
{
    openat(dirfd, pathname, flags, mode)
}

#[no_mangle]
pub unsafe extern "C" fn access(pathname: *const c_char, mode: c_int) -> c_int
{
    let passthrough = || {
        real_access()
            .map(|access| access(pathname, mode))
            .unwrap_or(-1)
    };

    if pathname.is_null() || plain_hook_reentry_active() {
        return passthrough();
    }
    let Some(path_str) = unsafe { CStr::from_ptr(pathname) }.to_str().ok()
    else {
        return passthrough();
    };
    if let Some(redirected) = plain_virtual_metadata_path(path_str) {
        if let Ok(c_redirected) = CString::new(redirected) {
            return real_access()
                .map(|access| access(c_redirected.as_ptr(), mode))
                .unwrap_or(-1);
        }
    }
    passthrough()
}

#[no_mangle]
pub unsafe extern "C" fn faccessat(
    dirfd: c_int,
    pathname: *const c_char,
    mode: c_int,
    flags: c_int,
) -> c_int
{
    let passthrough = || {
        real_faccessat()
            .map(|faccessat| faccessat(dirfd, pathname, mode, flags))
            .unwrap_or(-1)
    };

    if pathname.is_null() || plain_hook_reentry_active() {
        return passthrough();
    }
    let Some(path_str) = unsafe { CStr::from_ptr(pathname) }.to_str().ok()
    else {
        return passthrough();
    };
    if let Some(redirected) = plain_virtual_metadata_path(path_str) {
        if let Ok(c_redirected) = CString::new(redirected) {
            return real_faccessat()
                .map(|faccessat| {
                    faccessat(dirfd, c_redirected.as_ptr(), mode, flags)
                })
                .unwrap_or(-1);
        }
    }
    passthrough()
}

#[no_mangle]
pub unsafe extern "C" fn newfstatat(
    dirfd: c_int,
    pathname: *const c_char,
    statbuf: *mut libc::stat,
    flags: c_int,
) -> c_int
{
    let passthrough = || {
        real_newfstatat()
            .map(|newfstatat| newfstatat(dirfd, pathname, statbuf, flags))
            .unwrap_or(-1)
    };

    if pathname.is_null() || plain_hook_reentry_active() {
        return passthrough();
    }
    let Some(path_str) = unsafe { CStr::from_ptr(pathname) }.to_str().ok()
    else {
        return passthrough();
    };
    if let Some(redirected) = plain_virtual_metadata_path(path_str) {
        if let Ok(c_redirected) = CString::new(redirected) {
            return real_newfstatat()
                .map(|newfstatat| {
                    newfstatat(dirfd, c_redirected.as_ptr(), statbuf, flags)
                })
                .unwrap_or(-1);
        }
    }
    passthrough()
}

#[no_mangle]
pub unsafe extern "C" fn stat(
    pathname: *const c_char,
    statbuf: *mut libc::stat,
) -> c_int
{
    newfstatat(libc::AT_FDCWD, pathname, statbuf, 0)
}

#[no_mangle]
pub unsafe extern "C" fn lstat(
    pathname: *const c_char,
    statbuf: *mut libc::stat,
) -> c_int
{
    newfstatat(libc::AT_FDCWD, pathname, statbuf, libc::AT_SYMLINK_NOFOLLOW)
}

#[no_mangle]
pub unsafe extern "C" fn fopen(
    pathname: *const c_char,
    mode: *const c_char,
) -> *mut libc::FILE
{
    sfasta_fopen_impl(pathname, mode, 0)
}

#[no_mangle]
pub unsafe extern "C" fn fopen64(
    pathname: *const c_char,
    mode: *const c_char,
) -> *mut libc::FILE
{
    sfasta_fopen_impl(pathname, mode, 1)
}

#[no_mangle]
pub extern "C" fn gzopen64(
    path: *const c_char,
    mode: *const c_char,
) -> *mut GzFile
{
    GzFile::open(path, mode)
}

#[no_mangle]
pub extern "C" fn gzdopen(fd: c_int, mode: *const c_char) -> *mut GzFile
{
    let handle = unsafe {
        real_gzdopen()
            .map(|gzdopen| gzdopen(fd, mode))
            .unwrap_or(core::ptr::null_mut())
    };
    if handle.is_null() {
        return core::ptr::null_mut();
    }

    let file = GzFile {
        mode: GzMode::Passthrough,
        passthrough_handle: Some(handle),
        virtual_reader: None,
        pushback: None,
    };
    Box::into_raw(Box::new(file))
}

#[no_mangle]
pub extern "C" fn gzclose_r(file: *mut GzFile) -> c_int
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { Box::from_raw(file) };
    match gz_file.mode {
        GzMode::Passthrough => {
            if let Some(handle) = gz_file.passthrough_handle {
                unsafe {
                    real_gzclose_r()
                        .map(|gzclose_r| gzclose_r(handle))
                        .unwrap_or(-1)
                }
            } else {
                0
            }
        }
        GzMode::Virtual => -1,
    }
}

#[no_mangle]
pub extern "C" fn gzclose_w(file: *mut GzFile) -> c_int
{
    if file.is_null() {
        return -1;
    }
    let gz_file = unsafe { Box::from_raw(file) };
    match gz_file.mode {
        GzMode::Passthrough => {
            if let Some(handle) = gz_file.passthrough_handle {
                unsafe {
                    real_gzclose_w()
                        .map(|gzclose_w| gzclose_w(handle))
                        .unwrap_or(-1)
                }
            } else {
                0
            }
        }
        GzMode::Virtual => -1,
    }
}

#[no_mangle]
pub extern "C" fn mmap(
    addr: *mut c_void,
    length: libc::size_t,
    prot: c_int,
    flags: c_int,
    fd: c_int,
    offset: c_long,
) -> *mut c_void
{
    unsafe {
        real_mmap()
            .map(|mmap| mmap(addr, length, prot, flags, fd, offset))
            .unwrap_or(libc::MAP_FAILED)
    }
}

#[no_mangle]
pub extern "C" fn munmap(addr: *mut c_void, length: libc::size_t) -> c_int
{
    unsafe {
        real_munmap()
            .map(|munmap| munmap(addr, length))
            .unwrap_or(-1)
    }
}

#[cfg(test)]
mod tests
{
    use super::*;
    use std::{fs, path::PathBuf};

    #[test]
    fn detect_sfasta_magic()
    {
        assert!(should_treat_as_sfasta("sample.sfasta"));
        assert!(should_treat_as_sfasta("sample.sfa"));
    }

    #[cfg(feature = "binseq-backend")]
    #[test]
    fn detect_binseq_extension()
    {
        assert_eq!(
            detect_virtual_format("sample.cbq"),
            Some(VirtualFormat::Binseq)
        );
        assert_eq!(
            detect_virtual_format("sample.vbq"),
            Some(VirtualFormat::Binseq)
        );
    }

    #[test]
    fn detect_direct_virtual_sfasta_extension()
    {
        assert_eq!(
            detect_direct_virtual_format("sample.sfasta"),
            Some(VirtualFormat::Sfasta)
        );
        assert_eq!(
            detect_direct_virtual_format("sample.sfa"),
            Some(VirtualFormat::Sfasta)
        );
    }

    #[test]
    fn classifies_fastq_requested_names()
    {
        for path in [
            "reads.fastq",
            "reads.fq",
            "reads.fastq.gz",
            "reads.fq.bgz",
            "reads.fastq.sfasta",
            "reads.fq.sfa",
            "READS.FASTQ.GZ",
        ] {
            assert_eq!(output_mode_for_path(path), VirtualOutputMode::Fastq);
        }
        for path in [
            "ref.fa",
            "ref.fasta.gz",
            "ref.fna.bgz",
            "ref.sfasta",
            "reads.fastq.txt",
        ] {
            assert_eq!(output_mode_for_path(path), VirtualOutputMode::Fasta);
        }
    }

    fn mk_temp_dir() -> PathBuf
    {
        let pid = std::process::id();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time before epoch")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("preload-test-{}-{}", pid, now));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn resolves_missing_compressed_path_to_sfasta_if_present()
    {
        let dir = mk_temp_dir();
        for name in [
            "assembly.fa.gz",
            "assembly.fa.bgz",
            "assembly.fna.gz",
            "assembly.fasta.gz",
            "assembly.fasta.bgz",
            "assembly.fna.bgz",
            "assembly.fgz",
        ] {
            let path = dir.join(name);
            let sfasta = path.with_extension("sfasta");
            fs::write(&sfasta, b"").expect("write sfasta");
            let resolved =
                resolve_virtual_path(path.to_str().expect("path"), "r");
            assert_eq!(resolved, sfasta.to_str().expect("path"));
            fs::write(&path, b"").expect("write compressed");
            let resolved_existing =
                resolve_virtual_path(path.to_str().expect("path"), "r");
            assert_eq!(resolved_existing, path.to_str().expect("path"));
            fs::remove_file(&path).ok();
            fs::remove_file(&sfasta).ok();
        }

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn does_not_resolve_non_read_mode()
    {
        let dir = mk_temp_dir();
        let gz = dir.join("assembly.fa.gz");
        let sfasta = dir.join("assembly.fa.sfasta");
        fs::write(&sfasta, b"").expect("write sfasta");

        let resolved = resolve_virtual_path(gz.to_str().expect("path"), "w");
        assert_eq!(resolved, gz.to_str().expect("path"));

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn resolves_bgzf_variants_to_sfasta_if_missing()
    {
        let dir = mk_temp_dir();
        let gz = dir.join("assembly.fna.bgz");
        let sfasta = dir.join("assembly.fna.sfasta");
        fs::write(&sfasta, b"").expect("write sfasta");
        let resolved = resolve_virtual_path(gz.to_str().expect("path"), "rb");
        assert_eq!(resolved, sfasta.to_str().expect("path"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn respects_original_bgz_path_if_present()
    {
        let dir = mk_temp_dir();
        let bgz = dir.join("assembly.fasta.bgz");
        let sfasta = dir.join("assembly.fasta.sfasta");
        fs::write(&bgz, b"").expect("write original bgz");
        fs::write(&sfasta, b"").expect("write sfasta");
        let resolved = resolve_virtual_path(bgz.to_str().expect("path"), "rb");
        assert_eq!(resolved, bgz.to_str().expect("path"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn resolves_fgz_variant_to_sfasta_if_missing()
    {
        let dir = mk_temp_dir();
        let fgz = dir.join("assembly.fgz");
        let sfasta = dir.join("assembly.sfasta");
        fs::write(&sfasta, b"").expect("write sfasta");
        let resolved = resolve_virtual_path(fgz.to_str().expect("path"), "rb");
        assert_eq!(resolved, sfasta.to_str().expect("path"));
        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(feature = "binseq-backend")]
    #[test]
    fn resolves_missing_compressed_path_to_cbq_if_present()
    {
        let dir = mk_temp_dir();
        let gz = dir.join("assembly.fa.gz");
        let cbq = dir.join("assembly.fa.cbq");
        fs::write(&cbq, b"").expect("write cbq");

        let resolved = resolve_virtual_path(gz.to_str().expect("path"), "rb");
        assert_eq!(resolved, cbq.to_str().expect("path"));

        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(feature = "binseq-backend")]
    #[test]
    fn prefers_sfasta_over_cbq_when_both_exist()
    {
        let dir = mk_temp_dir();
        let gz = dir.join("assembly.fa.gz");
        let sfasta = dir.join("assembly.fa.sfasta");
        let cbq = dir.join("assembly.fa.cbq");
        fs::write(&sfasta, b"").expect("write sfasta");
        fs::write(&cbq, b"").expect("write cbq");

        let resolved = resolve_virtual_path(gz.to_str().expect("path"), "rb");
        assert_eq!(resolved, sfasta.to_str().expect("path"));

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn preload_config_parsing_clamps_and_defaults()
    {
        let config = build_preload_config(|key| match key {
            "SFASTA_PRELOAD_THREADS" => Some("999".to_string()),
            "SFASTA_PRELOAD_PREFETCH_RECORDS" => Some("0".to_string()),
            "SFASTA_PRELOAD_DISABLE_FALLBACK" => Some("true".to_string()),
            "SFASTA_PRELOAD_DISABLE_PLAIN_HOOKS" => Some("true".to_string()),
            "SFASTA_PRELOAD_FADVISE" => Some("sequential".to_string()),
            _ => None,
        });

        assert_eq!(config.decode_threads, 64);
        assert_eq!(config.prefetch_records, 1);
        assert!(!config.path_fallback);
        assert!(!config.plain_hooks);
        assert_eq!(config.fadvise, FadviseMode::Sequential);
    }

    #[test]
    fn null_gz_pointers_fail_closed()
    {
        assert!(gzopen(core::ptr::null(), core::ptr::null()).is_null());
        assert_eq!(gzread(core::ptr::null_mut(), core::ptr::null_mut(), 0), -1);
        assert_eq!(gzclose(core::ptr::null_mut()), -1);
        assert_eq!(bgzf_close(core::ptr::null_mut()), -1);
    }
}
