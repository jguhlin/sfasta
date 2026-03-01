use mimalloc::MiMalloc;
use std::{
    ffi::CStr,
    io::{self, Read},
    sync::OnceLock,
};

use libc::{c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void};
use libsfasta::prelude::*;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[cfg(unix)]
use std::os::fd::AsRawFd;

#[cfg(unix)]
use nix::fcntl::{self, PosixFadviseAdvice};

type RawGzFile = *mut c_void;
type GzOpenFn = unsafe extern "C" fn(*const c_char, *const c_char) -> RawGzFile;
type GzReadFn = unsafe extern "C" fn(RawGzFile, *mut c_void, c_uint) -> c_int;
type GzWriteFn =
    unsafe extern "C" fn(RawGzFile, *const c_void, c_uint) -> c_int;
type GzCloseFn = unsafe extern "C" fn(RawGzFile) -> c_int;
type GzSeekFn = unsafe extern "C" fn(RawGzFile, c_long, c_int) -> c_long;
type UncompressFn = unsafe extern "C" fn(
    *mut c_uchar,
    *mut c_ulong,
    *const c_uchar,
    c_ulong,
) -> c_int;
type ZlibVersionFn = unsafe extern "C" fn() -> *const c_char;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GzMode
{
    Sfasta,
    Passthrough,
}

struct SfastaVirtualReader
{
    sfasta: Sfasta<'static>,
    next_index: usize,
    total: usize,
    cursor: usize,
    buffer: Vec<u8>,
    exhausted: bool,
}

impl SfastaVirtualReader
{
    fn open(path: &str) -> io::Result<Self>
    {
        let mut sfasta = SfastaParser::open(path)
            .map_err(|x| io::Error::new(io::ErrorKind::InvalidData, x))?;
        let total = sfasta.len();

        Ok(Self {
            sfasta,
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

        while self.next_index < self.total {
            let idx = self.next_index;
            self.next_index = self.next_index.saturating_add(1);

            let sequence = match self.sfasta.get_sequence_by_index(idx) {
                Ok(Some(v)) => v,
                Ok(None) => continue,
                Err(x) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Error reading sequence #{idx}: {x}"),
                    ))
                }
            };

            let id = sequence
                .id
                .unwrap_or_else(|| format!("seq{idx}").into_bytes());
            self.buffer.extend_from_slice(b">");
            self.buffer.extend_from_slice(&id);

            if let Some(header) = sequence.header {
                if !header.is_empty() {
                    self.buffer.extend_from_slice(b" ");
                    self.buffer.extend_from_slice(&header);
                }
            }

            self.buffer.push(b'\n');

            if let Some(seq) = sequence.sequence {
                self.buffer.extend_from_slice(&seq);
                if !seq.ends_with(b"\n") {
                    self.buffer.push(b'\n');
                }
            } else {
                self.buffer.push(b'\n');
            }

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
}

pub struct GzFile
{
    mode: GzMode,
    passthrough_handle: Option<RawGzFile>,
    sfasta_reader: Option<SfastaVirtualReader>,
}

impl GzFile
{
    pub fn open(path: *const c_char, mode: *const c_char) -> *mut Self
    {
        let path_str = unsafe { CStr::from_ptr(path).to_string_lossy() };
        let mode_str = unsafe { CStr::from_ptr(mode).to_string_lossy() };

        // We only intercept read-like calls; writes keep the existing
        // behavior.
        let is_read = mode_str.contains('r') && !mode_str.contains('w');
        let is_sfasta = should_treat_as_sfasta(&path_str);

        let file = if is_read && is_sfasta {
            match SfastaVirtualReader::open(&path_str) {
                Ok(reader) => {
                    #[cfg(unix)]
                    {
                        if let Ok(file) = std::fs::File::open(&*path_str) {
                            let _ = fadvise_random(&file);
                        }
                    }

                    GzFile {
                        mode: GzMode::Sfasta,
                        passthrough_handle: None,
                        sfasta_reader: Some(reader),
                    }
                }
                Err(_) => GzFile::fallback_passthrough(path, mode),
            }
        } else {
            GzFile::fallback_passthrough(path, mode)
        };

        Box::into_raw(Box::new(file))
    }

    fn fallback_passthrough(path: *const c_char, mode: *const c_char) -> Self
    {
        let fallback = unsafe { real_gzopen()(path, mode) };
        GzFile {
            mode: GzMode::Passthrough,
            passthrough_handle: Some(fallback),
            sfasta_reader: None,
        }
    }

    pub fn read(&mut self, buf: &mut [u8]) -> c_int
    {
        match self.mode {
            GzMode::Passthrough => {
                let handle =
                    self.passthrough_handle.unwrap_or(core::ptr::null_mut());
                unsafe {
                    real_gzread()(
                        handle,
                        buf.as_mut_ptr() as _,
                        buf.len() as c_uint,
                    )
                }
            }
            GzMode::Sfasta => match self.sfasta_reader.as_mut() {
                Some(reader) => match reader.read(buf) {
                    Ok(size) => c_int::try_from(size).unwrap_or(c_int::MAX),
                    Err(_) => -1,
                },
                None => -1,
            },
        }
    }

    pub fn write(&mut self, buf: &[u8]) -> c_int
    {
        match self.mode {
            GzMode::Passthrough => {
                let handle =
                    self.passthrough_handle.unwrap_or(core::ptr::null_mut());
                unsafe {
                    real_gzwrite()(
                        handle,
                        buf.as_ptr() as *const c_void,
                        buf.len() as c_uint,
                    )
                }
            }
            GzMode::Sfasta => {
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
                    unsafe { real_gzclose()(handle) }
                }
            }
            GzMode::Sfasta => 0,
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

#[cfg(unix)]
fn fadvise_random(file: &std::fs::File) -> io::Result<()>
{
    fcntl::posix_fadvise(
        file.as_raw_fd(),
        0,
        0,
        PosixFadviseAdvice::POSIX_FADV_RANDOM,
    )
    .map(|_| ())
    .map_err(io::Error::other)
}

#[cfg(not(unix))]
fn fadvise_random(_: &std::fs::File) -> io::Result<()>
{
    Ok(())
}

fn resolve_gzopen() -> GzOpenFn
{
    static SYMBOL: OnceLock<GzOpenFn> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, b"gzopen\0".as_ptr() as *const _);
        if sym.is_null() {
            panic!("preload: unable to resolve symbol gzopen");
        }
        std::mem::transmute::<*mut c_void, GzOpenFn>(sym)
    })
}

fn resolve_gzread() -> GzReadFn
{
    static SYMBOL: OnceLock<GzReadFn> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, b"gzread\0".as_ptr() as *const _);
        if sym.is_null() {
            panic!("preload: unable to resolve symbol gzread");
        }
        std::mem::transmute::<*mut c_void, GzReadFn>(sym)
    })
}

fn resolve_gzwrite() -> GzWriteFn
{
    static SYMBOL: OnceLock<GzWriteFn> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, b"gzwrite\0".as_ptr() as *const _);
        if sym.is_null() {
            panic!("preload: unable to resolve symbol gzwrite");
        }
        std::mem::transmute::<*mut c_void, GzWriteFn>(sym)
    })
}

fn resolve_gzclose() -> GzCloseFn
{
    static SYMBOL: OnceLock<GzCloseFn> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, b"gzclose\0".as_ptr() as *const _);
        if sym.is_null() {
            panic!("preload: unable to resolve symbol gzclose");
        }
        std::mem::transmute::<*mut c_void, GzCloseFn>(sym)
    })
}

fn resolve_gzseek() -> GzSeekFn
{
    static SYMBOL: OnceLock<GzSeekFn> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, b"gzseek\0".as_ptr() as *const _);
        if sym.is_null() {
            panic!("preload: unable to resolve symbol gzseek");
        }
        std::mem::transmute::<*mut c_void, GzSeekFn>(sym)
    })
}

fn resolve_uncompress() -> UncompressFn
{
    static SYMBOL: OnceLock<UncompressFn> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, b"uncompress\0".as_ptr() as *const _);
        if sym.is_null() {
            panic!("preload: unable to resolve symbol uncompress");
        }
        std::mem::transmute::<*mut c_void, UncompressFn>(sym)
    })
}

fn resolve_zlib_version() -> ZlibVersionFn
{
    static SYMBOL: OnceLock<ZlibVersionFn> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let sym =
            libc::dlsym(libc::RTLD_NEXT, b"zlibVersion\0".as_ptr() as *const _);
        if sym.is_null() {
            panic!("preload: unable to resolve symbol zlibVersion");
        }
        std::mem::transmute::<*mut c_void, ZlibVersionFn>(sym)
    })
}

fn real_gzopen() -> GzOpenFn
{
    resolve_gzopen()
}

fn real_gzread() -> GzReadFn
{
    resolve_gzread()
}

fn real_gzwrite() -> GzWriteFn
{
    resolve_gzwrite()
}

fn real_gzclose() -> GzCloseFn
{
    resolve_gzclose()
}

fn real_gzseek() -> GzSeekFn
{
    resolve_gzseek()
}

fn real_uncompress() -> UncompressFn
{
    resolve_uncompress()
}

fn real_zlib_version() -> ZlibVersionFn
{
    resolve_zlib_version()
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
    let gz_file = unsafe { &mut *file };
    let buffer =
        unsafe { std::slice::from_raw_parts(buf as *const u8, len as usize) };
    gz_file.write(buffer)
}

#[no_mangle]
pub extern "C" fn gzclose(file: *mut GzFile) -> c_int
{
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
    let gz_file = unsafe { &mut *file };
    match gz_file.mode {
        GzMode::Passthrough => {
            let handle =
                gz_file.passthrough_handle.unwrap_or(core::ptr::null_mut());
            unsafe { real_gzseek()(handle, offset, whence) }
        }
        GzMode::Sfasta => -1,
    }
}

#[no_mangle]
pub extern "C" fn uncompress(
    dest: *mut c_uchar,
    dest_len: *mut c_ulong,
    source: *const c_uchar,
    source_len: c_ulong,
) -> c_int
{
    unsafe { real_uncompress()(dest, dest_len, source, source_len) }
}

#[no_mangle]
pub extern "C" fn zlibVersion() -> *const c_char
{
    unsafe { real_zlib_version()() }
}

#[no_mangle]
pub extern "C" fn gzopen64(
    path: *const c_char,
    mode: *const c_char,
) -> *mut GzFile
{
    GzFile::open(path, mode)
}

#[cfg(test)]
mod tests
{
    use super::*;

    #[test]
    fn detect_sfasta_magic()
    {
        assert!(should_treat_as_sfasta("sample.sfasta"));
        assert!(should_treat_as_sfasta("sample.sfa"));
    }
}
