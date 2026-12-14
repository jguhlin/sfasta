use std::{
    ffi::OsStr,
    fs::File,
    io::{self, IoSliceMut, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            fs::MetadataExt,
            net::{UnixListener, UnixStream},
        },
    },
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
        Arc, Mutex,
    },
    time::{Duration, SystemTime},
};

use fuser::{
    FileAttr, FileType, Filesystem, ReplyAttr, ReplyData, ReplyEntry,
    ReplyOpen, Request, FUSE_ROOT_ID,
};
use nix::sys::socket::{
    getsockopt, recvmsg, sockopt, ControlMessageOwned, MsgFlags,
};

use super::archive::{Archive, Format};

pub(super) const ABI: u8 = 1;
const TTL: Duration = Duration::from_secs(1);

type ArchiveKey = (u64, u64, i64, i64, Format);

struct Entry {
    key: ArchiveKey,
    attributes: FileAttr,
    archive: Mutex<Archive>,
}

#[derive(Clone)]
pub(super) struct Mount {
    entries: Arc<Mutex<Vec<Arc<Entry>>>>,
    first_error: Arc<Mutex<Option<String>>>,
    pub(super) cancelled: Arc<AtomicBool>,
    root: FileAttr,
}

fn attributes(
    ino: u64,
    size: u64,
    kind: FileType,
    uid: u32,
    gid: u32,
    time: SystemTime,
) -> FileAttr {
    let directory = kind == FileType::Directory;
    FileAttr {
        ino,
        size,
        kind,
        uid,
        gid,
        blocks: size.div_ceil(512),
        atime: time,
        mtime: time,
        ctime: time,
        crtime: time,
        perm: if directory { 0o700 } else { 0o400 },
        nlink: if directory { 2 } else { 1 },
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

impl Mount {
    pub(super) fn new() -> Self {
        Self {
            entries: Arc::default(),
            first_error: Arc::default(),
            cancelled: Arc::default(),
            root: attributes(
                FUSE_ROOT_ID,
                0,
                FileType::Directory,
                unsafe { libc::geteuid() },
                unsafe { libc::getegid() },
                SystemTime::now(),
            ),
        }
    }

    pub(super) fn failure(&self) -> Option<String> {
        self.first_error.lock().unwrap().clone()
    }

    fn remember(&self, error: impl std::fmt::Display) {
        if !self.cancelled.load(Ordering::Relaxed) {
            self.first_error
                .lock()
                .unwrap()
                .get_or_insert_with(|| error.to_string());
        }
    }

    fn entry(&self, inode: u64) -> Option<Arc<Entry>> {
        let index =
            usize::try_from(inode.checked_sub(FUSE_ROOT_ID + 1)?).ok()?;
        self.entries.lock().unwrap().get(index).cloned()
    }

    fn register(&self, source: File, format: Format) -> io::Result<u64> {
        let metadata = source.metadata()?;
        let key = (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
            format,
        );
        {
            let entries = self.entries.lock().unwrap();
            if let Some(entry) = entries.iter().find(|entry| entry.key == key) {
                return Ok(entry.attributes.ino);
            }
        }
        let archive = decode(|| {
            Archive::open(source, format, Arc::clone(&self.cancelled))
        })?;
        let mut entries = self.entries.lock().unwrap();
        let inode = entries.len() as u64 + FUSE_ROOT_ID + 1;
        let attributes = attributes(
            inode,
            archive.size(),
            FileType::RegularFile,
            self.root.uid,
            self.root.gid,
            metadata.modified()?,
        );
        entries.push(Arc::new(Entry {
            key,
            attributes,
            archive: Mutex::new(archive),
        }));
        Ok(inode)
    }

    pub(super) fn serve(&self, listener: UnixListener, hello: Sender<u32>) {
        while !self.cancelled.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    if self.cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Err(error) = self.handle(stream, &hello) {
                        log::debug!("SFASTA registration socket: {error}");
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    self.remember(format_args!("mount broker: {error}"));
                    break;
                }
            }
        }
    }

    fn handle(
        &self,
        mut stream: UnixStream,
        hello: &Sender<u32>,
    ) -> io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let peer = getsockopt(&stream, sockopt::PeerCredentials)?;
        let mut request = [0u8; 4];
        let mut ancillary = nix::cmsg_space!([RawFd; 1]);
        let mut vector = [IoSliceMut::new(&mut request)];
        let message = recvmsg::<()>(
            stream.as_raw_fd(),
            &mut vector,
            Some(&mut ancillary),
            MsgFlags::MSG_CMSG_CLOEXEC | MsgFlags::MSG_WAITALL,
        )?;
        let mut descriptors = Vec::new();
        for item in message.cmsgs()? {
            if let ControlMessageOwned::ScmRights(fds) = item {
                descriptors.extend(
                    fds.into_iter()
                        .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }),
                );
            }
        }
        let valid = message.bytes == 4
            && !message.flags.contains(MsgFlags::MSG_CTRUNC)
            && request[0] == ABI
            && request[3] == 0
            && peer.uid() == self.root.uid;
        let (errno, inode) =
            match (valid, request[1], request[2], descriptors.len()) {
                (true, 1, 0, 0) => {
                    let _ = hello.send(peer.pid() as u32);
                    (0, 0)
                }
                (true, 2, format, 1) => {
                    if let Some(format) = Format::from_byte(format) {
                        match self.register(
                            File::from(descriptors.pop().unwrap()),
                            format,
                        ) {
                            Ok(inode) => (0, inode),
                            Err(error) => {
                                self.remember(format_args!(
                                    "archive open: {error}"
                                ));
                                let errno = match error.kind() {
                                    io::ErrorKind::InvalidInput => libc::EINVAL,
                                    io::ErrorKind::Interrupted => libc::EINTR,
                                    _ => libc::EIO,
                                };
                                (errno, 0)
                            }
                        }
                    } else {
                        (libc::EINVAL, 0)
                    }
                }
                _ => (libc::EPROTO, 0),
            };
        let mut response = [0; 16];
        response[..4].copy_from_slice(&errno.to_ne_bytes());
        response[8..].copy_from_slice(&inode.to_ne_bytes());
        stream.write_all(&response)
    }
}

fn decode<T>(operation: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    catch_unwind(AssertUnwindSafe(operation)).unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "archive decoder panicked",
        ))
    })
}

impl Filesystem for Mount {
    fn lookup(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        reply: ReplyEntry,
    ) {
        if let Some(entry) = (parent == FUSE_ROOT_ID)
            .then(|| {
                name.to_str()?
                    .parse::<u64>()
                    .ok()
                    .and_then(|inode| self.entry(inode))
            })
            .flatten()
        {
            reply.entry(&TTL, &entry.attributes, 0);
        } else {
            reply.error(libc::ENOENT);
        }
    }

    fn getattr(
        &mut self,
        _req: &Request<'_>,
        inode: u64,
        _handle: Option<u64>,
        reply: ReplyAttr,
    ) {
        if inode == FUSE_ROOT_ID {
            reply.attr(&TTL, &self.root);
        } else if let Some(entry) = self.entry(inode) {
            reply.attr(&TTL, &entry.attributes);
        } else {
            reply.error(libc::ENOENT);
        }
    }

    fn open(
        &mut self,
        _req: &Request<'_>,
        inode: u64,
        flags: i32,
        reply: ReplyOpen,
    ) {
        if flags & libc::O_ACCMODE != libc::O_RDONLY {
            reply.error(libc::EROFS);
        } else if self.entry(inode).is_some() {
            reply.opened(inode, 0);
        } else {
            reply.error(libc::ENOENT);
        }
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        inode: u64,
        _handle: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _owner: Option<u64>,
        reply: ReplyData,
    ) {
        if offset < 0 {
            reply.error(libc::EINVAL);
        } else if let Some(entry) = self.entry(inode) {
            let result = decode(|| {
                entry
                    .archive
                    .lock()
                    .map_err(|_| {
                        io::Error::other("archive decoder unavailable")
                    })?
                    .read(offset as u64, size)
            });
            match result {
                Ok(bytes) => reply.data(&bytes),
                Err(error) => {
                    self.remember(format_args!(
                        "archive read at byte {offset}: {error}"
                    ));
                    reply.error(libc::EIO);
                }
            }
        } else {
            reply.error(libc::ENOENT);
        }
    }
}
