use super::{
    Key, Value,
    codec::encode_front_coded_string_u32_with_restart,
    compression::{CompressionConfig, CompressionTransform, CompressionType},
};
use std::{
    borrow::Cow,
    cmp::Ordering,
    io,
    io::{Read, Seek, SeekFrom, Write},
};

const MAGIC: u32 = 0x4250_4c43;
const TREE_HEADER_BYTES: usize = 4 + 9 * 8;
const TREE_PAGE_ROW_BYTES: usize = 4 + 4 + 8 + 8 + 4 + 8 + 8;

#[derive(Debug, Clone, PartialEq, Eq)]
/// Summary metadata for a serialized bulk-built B+ tree.
pub struct BPlusTreeMeta
{
    pub order: usize,
    pub branch_factor: usize,
    pub entries: usize,
    pub leaf_pages: usize,
    pub internal_pages: usize,
    pub root_page: u64,
    pub duplicate_policy: DuplicatePolicy,
    pub pages_sorted_by_id: bool,
    pub page_ids_contiguous: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicatePolicy
{
    /// Allow repeated keys in non-decreasing order.
    ///
    /// Searches for repeated keys may return any matching value.
    Allow,
    /// Reject repeated keys.
    Reject,
}

#[derive(Debug, Clone, Copy)]
/// On-disk directory entry for one serialized B+ tree page.
pub struct BPlusPageMeta
{
    pub level: u32,
    pub page_id: u64,
    pub is_leaf: bool,
    pub front_coded_leaf: bool,
    pub byte_offset: u64,
    pub byte_len: u64,
    pub compression_marker: u32,
}

impl BPlusPageMeta
{
    fn encode(&self, output: &mut impl Write) -> io::Result<()>
    {
        let mut row = [0; TREE_PAGE_ROW_BYTES];
        let flags =
            u64::from(self.is_leaf) | (u64::from(self.front_coded_leaf) << 1);
        row[..4].copy_from_slice(&self.level.to_le_bytes());
        row[8..16].copy_from_slice(&self.page_id.to_le_bytes());
        row[16..24].copy_from_slice(&flags.to_le_bytes());
        row[24..28].copy_from_slice(&self.compression_marker.to_le_bytes());
        row[28..36].copy_from_slice(&self.byte_offset.to_le_bytes());
        row[36..44].copy_from_slice(&self.byte_len.to_le_bytes());
        output.write_all(&row)
    }

    fn decode(input: &mut impl Read) -> io::Result<Self>
    {
        let mut row = [0; TREE_PAGE_ROW_BYTES];
        input.read_exact(&mut row)?;
        let read_u32 = |start| {
            u32::from_le_bytes(row[start..start + 4].try_into().unwrap())
        };
        let read_u64 = |start| {
            u64::from_le_bytes(row[start..start + 8].try_into().unwrap())
        };
        let flags = read_u64(16);
        Ok(Self {
            level: read_u32(0),
            page_id: read_u64(8),
            is_leaf: flags & 1 != 0,
            front_coded_leaf: flags & 2 != 0,
            compression_marker: read_u32(24),
            byte_offset: read_u64(28),
            byte_len: read_u64(36),
        })
    }

    /// Decodes the page compression marker into a concrete
    /// compression config.
    pub fn tree_compression(&self) -> io::Result<Option<CompressionConfig>>
    {
        compression_config_from_marker(self.compression_marker)
    }
}

enum LeafSerializer<K, V>
{
    Binary,
    FrontCodedStringU32(Box<FrontCodedLeafSerializer<K, V>>),
}

type FrontCodedLeafSerializer<K, V> =
    dyn Fn(&[K], &[V]) -> io::Result<Vec<u8>> + 'static;

#[derive(Debug, Clone)]
struct PromotedPage<K>
{
    first_key: K,
    child_page: u64,
}

#[derive(Debug)]
struct StoredPage
{
    level: u32,
    page_id: u64,
    is_leaf: bool,
    bytes: Vec<u8>,
}

struct PreparedPage<'a>
{
    meta: BPlusPageMeta,
    payload: Cow<'a, [u8]>,
}

#[derive(Debug)]
enum ActiveLevel<K, V>
{
    Leaf
    {
        keys: Vec<K>, values: Vec<V>
    },
    Internal
    {
        first_key: Option<K>,
        keys: Vec<K>,
        children: Vec<u64>,
    },
}

impl<K, V> Default for ActiveLevel<K, V>
{
    fn default() -> Self
    {
        ActiveLevel::Leaf {
            keys: Vec::new(),
            values: Vec::new(),
        }
    }
}

impl<K: Clone, V> ActiveLevel<K, V>
{
    fn is_empty(&self) -> bool
    {
        match self {
            ActiveLevel::Leaf { keys, .. } => keys.is_empty(),
            ActiveLevel::Internal { children, .. } => children.is_empty(),
        }
    }
}

/// Bottom-up builder for immutable B+ trees over sorted key/value
/// pairs.
pub struct BPlusTreeBuilder<K, V>
where
    K: Key + 'static,
    V: Value + 'static,
{
    order: usize,
    branch_factor: usize,
    last_key: Option<K>,
    entry_count: usize,
    levels: Vec<ActiveLevel<K, V>>,
    page_id_next: u64,
    stored_pages: Vec<StoredPage>,
    leaf_serializer: LeafSerializer<K, V>,
    front_coded_leaves: bool,
    page_compression: Option<CompressionConfig>,
    finished: bool,
    meta: Option<BPlusTreeMeta>,
    duplicate_policy: DuplicatePolicy,
}

impl<K, V> BPlusTreeBuilder<K, V>
where
    K: Key,
    V: Value,
{
    /// Creates an empty builder with the given leaf order and branch
    /// factor.
    pub fn new(order: usize, branch_factor: usize) -> Self
    {
        assert!(order > 0, "order must be greater than zero");
        assert!(branch_factor > 1, "branch_factor must be at least two");

        Self {
            order,
            branch_factor,
            last_key: None,
            entry_count: 0,
            levels: vec![ActiveLevel::default()],
            page_id_next: 0,
            stored_pages: Vec::new(),
            leaf_serializer: LeafSerializer::Binary,
            front_coded_leaves: false,
            page_compression: None,
            finished: false,
            meta: None,
            duplicate_policy: DuplicatePolicy::Allow,
        }
    }

    /// Configure duplicate-key handling for builder insertion.
    ///
    /// The default behavior matches prior semantics and allows
    /// repeated keys. The `Reject` policy returns an error at
    /// insertion time for duplicates.
    pub fn with_duplicate_policy(mut self, policy: DuplicatePolicy) -> Self
    {
        self.duplicate_policy = policy;
        self
    }

    /// Enables front-coded leaf pages for `Vec<u8> -> u32` mappings.
    pub fn with_front_coded_string_u32_leaves(self) -> Self
    where
        K: AsRef<[u8]>,
        V: Into<u32> + Copy,
    {
        self.with_front_coded_string_u32_leaves_with_restart(0)
    }

    /// Enables front-coded leaf pages with a custom restart interval.
    pub fn with_front_coded_string_u32_leaves_with_restart(
        mut self,
        interval: usize,
    ) -> Self
    where
        K: AsRef<[u8]>,
        V: Into<u32> + Copy,
    {
        let serializer = move |keys: &[K], values: &[V]| {
            if keys.len() != values.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "leaf key/value length mismatch",
                ));
            }

            let pairs = keys
                .iter()
                .zip(values)
                .map(|(key, value)| (key.as_ref(), (*value).into()));
            let mut buf = encode_front_coded_string_u32_with_restart(
                pairs,
                Some(interval),
            )?;
            buf.insert(0, 0x46);
            Ok(buf)
        };

        self.leaf_serializer =
            LeafSerializer::FrontCodedStringU32(Box::new(serializer));
        self.front_coded_leaves = true;
        self
    }

    /// Enables page compression for serialized B+ tree pages.
    pub fn with_tree_compression(
        mut self,
        compression: CompressionConfig,
    ) -> Self
    {
        self.page_compression = Some(compression);
        self
    }

    /// Appends one sorted key/value pair to the builder.
    pub fn append_sorted(&mut self, key: K, value: V) -> io::Result<()>
    {
        if self.finished {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "builder already finished",
            ));
        }

        if let Some(last_key) = self.last_key.as_ref() {
            match key.cmp(last_key) {
                Ordering::Less => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "keys must be non-decreasing",
                    ));
                }
                Ordering::Equal => {
                    if self.duplicate_policy == DuplicatePolicy::Reject {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "duplicate key rejected by builder policy",
                        ));
                    }
                }
                Ordering::Greater => {}
            }
        }

        if let ActiveLevel::Leaf { keys, .. } = &mut self.levels[0] {
            keys.push(key.clone());
            if let ActiveLevel::Leaf { values, .. } = &mut self.levels[0] {
                values.push(value);
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "leaf level is missing",
                ));
            }
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "leaf level is missing",
            ));
        }

        self.entry_count =
            self.entry_count.checked_add(1).ok_or_else(|| {
                io::Error::new(io::ErrorKind::OutOfMemory, "too many entries")
            })?;
        self.last_key = Some(key);

        let level0_full = match self.levels[0] {
            ActiveLevel::Leaf { ref keys, .. } => {
                keys.len() >= self.leaf_capacity()
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "leaf level has invalid type",
                ));
            }
        };

        if level0_full {
            let promoted = self.flush_level(0, true)?;
            if let Some(promoted) = promoted {
                self.append_internal(1, promoted)?;
            }
        }

        Ok(())
    }

    /// Appends a batch of sorted key/value pairs.
    pub fn append_sorted_batch<I>(&mut self, iter: I) -> io::Result<()>
    where
        I: IntoIterator<Item = (K, V)>,
    {
        for (key, value) in iter {
            self.append_sorted(key, value)?;
        }
        Ok(())
    }

    /// Finalizes the tree and returns its summary metadata.
    pub fn finish(&mut self) -> io::Result<BPlusTreeMeta>
    {
        if self.finished {
            return self
                .meta
                .clone()
                .ok_or_else(|| io::Error::other("builder never initialized"));
        }

        if self.entry_count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no entries to build",
            ));
        }

        let mut level = 0usize;
        while let Some(highest_non_empty) = self.highest_non_empty_level() {
            if level >= highest_non_empty {
                break;
            }

            if let Some(promoted) = self.flush_level(level, true)? {
                self.append_internal(level + 1, promoted)?;
            }
            level = level.saturating_add(1);
        }

        let highest = self.highest_non_empty_level().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "builder has no non-empty levels after flush",
            )
        })?;
        let root_page = self.flush_root(highest)?;

        let mut leaf_pages = 0usize;
        let mut internal_pages = 0usize;
        for page in &self.stored_pages {
            if page.is_leaf {
                leaf_pages = leaf_pages.saturating_add(1);
            } else {
                internal_pages = internal_pages.saturating_add(1);
            }
        }

        let meta = BPlusTreeMeta {
            order: self.order,
            branch_factor: self.branch_factor,
            entries: self.entry_count,
            leaf_pages,
            internal_pages,
            root_page,
            duplicate_policy: self.duplicate_policy,
            pages_sorted_by_id: self
                .stored_pages
                .iter()
                .enumerate()
                .all(|(idx, page)| page.page_id == idx as u64),
            page_ids_contiguous: self.stored_pages.len() as u64
                == self.page_id_next,
        };

        self.meta = Some(meta.clone());
        self.finished = true;
        Ok(meta)
    }

    /// Serializes the tree to a seekable writer and returns the start
    /// offset.
    pub fn write_to_buffer<W>(&mut self, out: &mut W) -> io::Result<u64>
    where
        W: std::io::Write + std::io::Seek,
    {
        let meta = self.finish()?;
        let start = out.stream_position()?;
        if let Some(codec) = &self.page_compression
            && codec.compression_type == CompressionType::ZSTD
        {
            let (directory, payload) = self.prepare_zstd_pages(codec, start)?;
            meta.encode(out)?;
            for page in directory {
                page.encode(out)?;
            }
            out.write_all(&payload)?;
            return Ok(start);
        }
        let pages = self.prepare_pages(start)?;
        meta.encode(out)?;
        for page in &pages {
            page.meta.encode(out)?;
        }
        for page in pages {
            out.write_all(&page.payload)?;
        }
        Ok(start)
    }

    fn prepare_pages(&self, start: u64) -> io::Result<Vec<PreparedPage<'_>>>
    {
        let mut offset = payload_start(start, self.stored_pages.len())?;
        let marker = page_compression_marker(self.page_compression.as_ref());
        let mut pages = Vec::with_capacity(self.stored_pages.len());
        for page in &self.stored_pages {
            let payload = match &self.page_compression {
                Some(codec) => {
                    Cow::Owned(codec.compress(&page.bytes).map_err(|_| {
                        invalid_tree("unable to compress page payload")
                    })?)
                }
                None => Cow::Borrowed(page.bytes.as_slice()),
            };
            let meta =
                self.page_metadata(page, marker, &mut offset, payload.len())?;
            pages.push(PreparedPage { meta, payload });
        }
        Ok(pages)
    }

    fn prepare_zstd_pages(
        &self,
        codec: &CompressionConfig,
        start: u64,
    ) -> io::Result<(Vec<BPlusPageMeta>, Vec<u8>)>
    {
        let mut offset = payload_start(start, self.stored_pages.len())?;
        let marker = page_compression_marker(Some(codec));
        let mut pages = Vec::with_capacity(self.stored_pages.len());
        let mut payload = Vec::new();
        for page in &self.stored_pages {
            let len = codec
                .append_zstd_frame(&page.bytes, &mut payload)
                .map_err(|_| invalid_tree("unable to compress page payload"))?;
            let meta = self.page_metadata(page, marker, &mut offset, len)?;
            pages.push(meta);
        }
        Ok((pages, payload))
    }

    fn page_metadata(
        &self,
        page: &StoredPage,
        marker: u32,
        offset: &mut u64,
        len: usize,
    ) -> io::Result<BPlusPageMeta>
    {
        let byte_len = u64::try_from(len)
            .map_err(|_| invalid_tree("page byte length overflow"))?;
        let byte_offset = *offset;
        *offset = byte_offset
            .checked_add(byte_len)
            .ok_or_else(|| invalid_tree("page payload offset overflow"))?;
        Ok(BPlusPageMeta {
            level: page.level,
            page_id: page.page_id,
            is_leaf: page.is_leaf,
            front_coded_leaf: self.front_coded_leaves && page.is_leaf,
            compression_marker: marker,
            byte_offset,
            byte_len,
        })
    }

    fn leaf_capacity(&self) -> usize
    {
        self.order
    }

    fn internal_capacity(&self) -> usize
    {
        self.branch_factor
    }

    fn ensure_internal_level(&mut self, level: usize)
    {
        while self.levels.len() <= level {
            self.levels.push(ActiveLevel::Internal {
                first_key: None,
                keys: Vec::new(),
                children: Vec::new(),
            });
        }
    }

    fn append_internal(
        &mut self,
        level: usize,
        mut promoted: PromotedPage<K>,
    ) -> io::Result<()>
    {
        let mut current_level = level;

        loop {
            self.ensure_internal_level(current_level);

            let (first_key, child_page) =
                (promoted.first_key.clone(), promoted.child_page);
            match &mut self.levels[current_level] {
                ActiveLevel::Internal {
                    first_key: first_key_buf,
                    keys,
                    children,
                } => {
                    if children.is_empty() {
                        *first_key_buf = Some(first_key.clone());
                    } else {
                        keys.push(first_key.clone());
                    }
                    children.push(child_page);

                    if children.len() >= self.internal_capacity() {
                        let next = self.flush_level(current_level, true)?;
                        let Some(next_promoted) = next else {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "internal page is unexpectedly not promotable",
                            ));
                        };
                        promoted = next_promoted;
                        current_level = current_level.saturating_add(1);
                        continue;
                    }

                    return Ok(());
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expected internal level",
                    ));
                }
            }
        }
    }

    fn flush_root(&mut self, level: usize) -> io::Result<u64>
    {
        let level_root = self.levels.get(level).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid root level")
        })?;
        if level_root.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "root level is empty",
            ));
        }

        let _ = self.flush_level(level, false)?;
        let root_page = self
            .stored_pages
            .iter()
            .rev()
            .find(|page| page.level == u32::try_from(level).unwrap_or(u32::MAX))
            .map(|page| page.page_id)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "root missing")
            })?;
        Ok(root_page)
    }

    fn flush_level(
        &mut self,
        level: usize,
        promote: bool,
    ) -> io::Result<Option<PromotedPage<K>>>
    {
        let buffer = std::mem::replace(
            &mut self.levels[level],
            ActiveLevel::Leaf {
                keys: Vec::new(),
                values: Vec::new(),
            },
        );

        match buffer {
            ActiveLevel::Leaf {
                mut keys,
                mut values,
            } => {
                if keys.is_empty() {
                    self.levels[level] = ActiveLevel::Leaf {
                        keys: Vec::new(),
                        values: Vec::new(),
                    };
                    return Ok(None);
                }
                let first_key = keys.first().cloned().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid leaf state",
                    )
                })?;
                let bytes = self.serialize_leaf(&keys, &values)?;
                keys.clear();
                values.clear();
                self.levels[level] = ActiveLevel::Leaf {
                    keys: Vec::new(),
                    values: Vec::new(),
                };

                let page_id = self.next_page_id()?;
                self.stored_pages.push(StoredPage {
                    level: u32::try_from(level).map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "level overflow",
                        )
                    })?,
                    page_id,
                    is_leaf: true,
                    bytes,
                });

                if promote {
                    Ok(Some(PromotedPage {
                        first_key,
                        child_page: page_id,
                    }))
                } else {
                    Ok(None)
                }
            }
            ActiveLevel::Internal {
                first_key,
                keys,
                children,
            } => {
                if children.is_empty() {
                    self.levels[level] = ActiveLevel::Internal {
                        first_key: None,
                        keys: Vec::new(),
                        children: Vec::new(),
                    };
                    return Ok(None);
                }

                let Some(first_key_value) = first_key else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "internal page missing first key",
                    ));
                };

                let bytes = Self::serialize_internal(&keys, &children)?;
                let page_id = self.next_page_id()?;
                self.stored_pages.push(StoredPage {
                    level: u32::try_from(level).map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "level overflow",
                        )
                    })?,
                    page_id,
                    is_leaf: false,
                    bytes,
                });

                self.levels[level] = ActiveLevel::Internal {
                    first_key: None,
                    keys: Vec::new(),
                    children: Vec::new(),
                };

                if promote {
                    Ok(Some(PromotedPage {
                        first_key: first_key_value,
                        child_page: page_id,
                    }))
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn highest_non_empty_level(&self) -> Option<usize>
    {
        self.levels
            .iter()
            .enumerate()
            .rev()
            .find_map(
                |(idx, level)| {
                    if level.is_empty() { None } else { Some(idx) }
                },
            )
    }

    fn next_page_id(&mut self) -> io::Result<u64>
    {
        let page_id = self.page_id_next;
        self.page_id_next =
            self.page_id_next.checked_add(1).ok_or_else(|| {
                io::Error::new(io::ErrorKind::OutOfMemory, "page id overflow")
            })?;
        Ok(page_id)
    }

    fn serialize_leaf(&self, keys: &[K], values: &[V]) -> io::Result<Vec<u8>>
    where
        K: Key,
        V: Value,
    {
        match &self.leaf_serializer {
            LeafSerializer::Binary => self.serialize_leaf_binary(keys, values),
            LeafSerializer::FrontCodedStringU32(serialize_fn) => {
                serialize_fn(keys, values)
            }
        }
    }

    fn serialize_leaf_binary(
        &self,
        keys: &[K],
        values: &[V],
    ) -> io::Result<Vec<u8>>
    where
        K: Key,
        V: Value,
    {
        let mut buf = Vec::new();
        buf.push(0x4c_u8);
        buf.extend_from_slice(
            &u64::try_from(keys.len())
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "leaf key count",
                    )
                })?
                .to_le_bytes(),
        );

        if keys.len() != values.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "leaf key/value length mismatch",
            ));
        }

        for (key, value) in keys.iter().zip(values.iter()) {
            key.encode_to_le(&mut buf)?;
            value.encode_to_le(&mut buf)?;
        }

        Ok(buf)
    }

    fn serialize_internal(keys: &[K], children: &[u64]) -> io::Result<Vec<u8>>
    where
        K: Key,
    {
        let mut buf = Vec::new();
        buf.push(0x49_u8);
        buf.extend_from_slice(
            &u64::try_from(keys.len())
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "internal key count",
                    )
                })?
                .to_le_bytes(),
        );

        for key in keys {
            key.encode_to_le(&mut buf)?;
        }

        for child in children {
            buf.extend_from_slice(&child.to_le_bytes());
        }

        Ok(buf)
    }
}

fn payload_start(start: u64, page_count: usize) -> io::Result<u64>
{
    let directory_bytes = u64::try_from(page_count)
        .ok()
        .and_then(|count| count.checked_mul(TREE_PAGE_ROW_BYTES as u64))
        .ok_or_else(|| invalid_tree("directory size overflow"))?;
    start
        .checked_add(TREE_HEADER_BYTES as u64)
        .and_then(|end| end.checked_add(directory_bytes))
        .ok_or_else(|| invalid_tree("page payload offset overflow"))
}

fn invalid_tree(message: &'static str) -> io::Error
{
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn compression_type_from_code(code: u8) -> io::Result<CompressionType>
{
    CompressionType::from_code(code)
}

fn page_compression_marker(compression: Option<&CompressionConfig>) -> u32
{
    match compression {
        Some(compression) => {
            let code = compression.compression_type.code();
            let level = compression.compression_level.to_le_bytes()[0];
            (u32::from(code) << 24) | (u32::from(level) << 16)
        }
        None => 0,
    }
}

fn compression_config_from_marker(
    marker: u32,
) -> io::Result<Option<CompressionConfig>>
{
    if marker == 0 {
        return Ok(None);
    }

    let code = u8::try_from(marker >> 24).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "invalid compression marker")
    })?;
    let level = i8::from_le_bytes([u8::try_from((marker >> 16) & 0xFF)
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid compression marker level",
            )
        })?]);

    Ok(Some(CompressionConfig {
        compression_type: compression_type_from_code(code)?,
        compression_level: level,
        pre_compression_transform: CompressionTransform::None,
        compression_dict: None,
    }))
}

impl BPlusTreeMeta
{
    fn encode(&self, output: &mut impl Write) -> io::Result<()>
    {
        let size = |value| {
            u64::try_from(value)
                .map_err(|_| invalid_tree("tree header size overflow"))
        };
        let fields = [
            size(self.order)?,
            size(self.branch_factor)?,
            size(self.entries)?,
            size(self.leaf_pages)?,
            size(self.internal_pages)?,
            self.root_page,
            u64::from(self.duplicate_policy == DuplicatePolicy::Reject),
            u64::from(self.pages_sorted_by_id),
            u64::from(self.page_ids_contiguous),
        ];

        let mut header = [0; TREE_HEADER_BYTES];
        header[..4].copy_from_slice(&MAGIC.to_le_bytes());
        for (target, value) in header[4..].chunks_exact_mut(8).zip(fields) {
            target.copy_from_slice(&value.to_le_bytes());
        }
        output.write_all(&header)
    }

    pub fn pages(&self) -> usize
    {
        self.leaf_pages.saturating_add(self.internal_pages)
    }

    pub fn is_layout_contiguous(&self) -> bool
    {
        self.page_ids_contiguous && self.pages_sorted_by_id
    }

    pub fn decode_from_reader<R>(
        input: &mut R,
        pos: u64,
    ) -> io::Result<(Self, Vec<BPlusPageMeta>)>
    where
        R: Read + Seek,
    {
        input.seek(SeekFrom::Start(pos))?;
        let meta = Self::decode_header(input)?;
        let page_count = meta
            .leaf_pages
            .checked_add(meta.internal_pages)
            .ok_or_else(|| invalid_tree("page count overflow"))?;
        let mut pages = Vec::new();
        for _ in 0..page_count {
            let page = BPlusPageMeta::decode(input)?;
            pages.try_reserve(1).map_err(io::Error::other)?;
            pages.push(page);
        }
        Ok((meta, pages))
    }

    fn decode_header(input: &mut impl Read) -> io::Result<Self>
    {
        let mut header = [0; TREE_HEADER_BYTES];
        input.read_exact(&mut header)?;
        if u32::from_le_bytes(header[..4].try_into().unwrap()) != MAGIC {
            return Err(invalid_tree("invalid B+ tree magic"));
        }
        let [
            order,
            branch_factor,
            entries,
            leaf_pages,
            internal_pages,
            root_page,
            duplicate_policy,
            sorted,
            contiguous,
        ] = std::array::from_fn(|index| {
            let start = 4 + index * 8;
            u64::from_le_bytes(header[start..start + 8].try_into().unwrap())
        });
        let size = |field| {
            usize::try_from(field)
                .map_err(|_| invalid_tree("tree header size exceeds usize"))
        };
        let flag = |value, message| match value {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(invalid_tree(message)),
        };
        Ok(Self {
            order: size(order)?,
            branch_factor: size(branch_factor)?,
            entries: size(entries)?,
            leaf_pages: size(leaf_pages)?,
            internal_pages: size(internal_pages)?,
            root_page,
            duplicate_policy: if flag(
                duplicate_policy,
                "invalid duplicate policy",
            )? {
                DuplicatePolicy::Reject
            } else {
                DuplicatePolicy::Allow
            },
            pages_sorted_by_id: flag(sorted, "invalid page order flag")?,
            page_ids_contiguous: flag(contiguous, "invalid page id flag")?,
        })
    }
}

#[cfg(test)]
mod tests
{
    use super::*;
    use crate::index::{SearchFrame, find_front_coded_string_u32_value};
    use std::io::{Cursor, Read, Seek, SeekFrom};

    #[test]
    fn bplus_tree_rejects_truncated_metadata()
    {
        let mut tree = BPlusTreeBuilder::<u32, u32>::new(4, 4);
        tree.append_sorted(1, 2).unwrap();
        let mut buffer = Cursor::new(Vec::new());
        tree.write_to_buffer(&mut buffer).unwrap();
        let bytes = buffer.into_inner();

        for end in [
            TREE_HEADER_BYTES - 1,
            TREE_HEADER_BYTES + TREE_PAGE_ROW_BYTES - 1,
        ] {
            let error = BPlusTreeMeta::decode_from_reader(
                &mut Cursor::new(&bytes[..end]),
                0,
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        }
    }

    #[test]
    fn bplus_tree_builder_allows_equal_keys()
    {
        let mut builder = BPlusTreeBuilder::<u32, u32>::new(4, 4);
        builder
            .append_sorted_batch([(1, 10), (2, 20), (2, 30)].into_iter())
            .unwrap();

        assert!(builder.append_sorted(3, 40).is_ok());
    }

    #[test]
    fn bplus_tree_builder_rejects_duplicate_keys_by_policy()
    {
        let mut builder = BPlusTreeBuilder::<u32, u32>::new(4, 4)
            .with_duplicate_policy(DuplicatePolicy::Reject);
        builder
            .append_sorted_batch([(1, 10), (2, 20), (2, 30)].into_iter())
            .unwrap_err();
    }

    #[test]
    fn bplus_tree_builder_bottom_up_flush_order_is_stable()
    {
        let mut builder = BPlusTreeBuilder::<u32, u32>::new(3, 3);
        for i in 0..10 {
            builder.append_sorted(i, i as u32).unwrap();
        }

        let meta = builder.finish().unwrap();
        assert_eq!(meta.entries, 10);
        assert_eq!(meta.duplicate_policy, DuplicatePolicy::Allow);
        assert!(meta.is_layout_contiguous());
        assert!(meta.pages_sorted_by_id);
        assert!(meta.page_ids_contiguous);
        assert!(meta.root_page < 11);
    }

    #[test]
    fn bplus_tree_builder_front_coded_leaf_payload_is_marked()
    {
        let mut builder = BPlusTreeBuilder::<Vec<u8>, u32>::new(4, 4)
            .with_front_coded_string_u32_leaves();
        builder
            .append_sorted_batch(vec![
                (b"chr1".to_vec(), 10u32),
                (b"chr2".to_vec(), 20u32),
            ])
            .unwrap();

        let mut out = Cursor::new(Vec::new());
        let start = builder.write_to_buffer(&mut out).unwrap();

        out.rewind().unwrap();
        let (_, pages) =
            BPlusTreeMeta::decode_from_reader(&mut out, start).unwrap();

        assert!(
            pages
                .iter()
                .any(|page| page.is_leaf && page.front_coded_leaf)
        );
        let leaf = pages.iter().find(|page| page.is_leaf).unwrap();
        assert!(leaf.front_coded_leaf);

        out.seek(SeekFrom::Start(leaf.byte_offset)).unwrap();
        let mut bytes = vec![0u8; leaf.byte_len as usize];
        out.read_exact(&mut bytes).unwrap();
        assert_eq!(bytes.first().copied(), Some(0x46));

        let frame =
            SearchFrame::from_front_coded_leaf(leaf.page_id, &bytes).unwrap();
        assert_eq!(frame.keys, vec![b"chr1".to_vec(), b"chr2".to_vec()]);
        assert_eq!(frame.values, vec![10u32, 20u32]);
    }

    #[test]
    fn bplus_tree_writes_pages_at_nonzero_offsets()
    {
        let mut builder = BPlusTreeBuilder::<u32, u32>::new(2, 2);
        for key in 0..5 {
            builder.append_sorted(key, key * 2).unwrap();
        }
        let prefix = b"existing bytes";
        let mut output = Cursor::new(prefix.to_vec());
        output.set_position(prefix.len() as u64);
        let start = builder.write_to_buffer(&mut output).unwrap();
        assert_eq!(start, prefix.len() as u64);
        assert!(output.get_ref().starts_with(prefix));
        let (tree, pages) =
            BPlusTreeMeta::decode_from_reader(&mut output, start).unwrap();
        assert_eq!(tree.entries, 5);
        let first_payload = start
            + TREE_HEADER_BYTES as u64
            + (pages.len() * TREE_PAGE_ROW_BYTES) as u64;
        let mut next = first_payload;
        for page in pages {
            assert_eq!(page.byte_offset, next);
            next += page.byte_len;
        }
        assert_eq!(next, output.get_ref().len() as u64);
    }

    #[test]
    fn bplus_tree_offset_overflow_fails_before_writing()
    {
        struct FarWriter
        {
            offset: u64,
            bytes_written: usize,
        }

        impl Seek for FarWriter
        {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64>
            {
                assert_eq!(position, SeekFrom::Current(0));
                Ok(self.offset)
            }
        }

        impl Write for FarWriter
        {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize>
            {
                self.bytes_written += bytes.len();
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()>
            {
                Ok(())
            }
        }

        let mut builder = BPlusTreeBuilder::<u32, u32>::new(2, 2);
        builder.append_sorted(1, 2).unwrap();
        for offset in [
            u64::MAX,
            u64::MAX - (TREE_HEADER_BYTES + TREE_PAGE_ROW_BYTES) as u64,
        ] {
            let mut output = FarWriter {
                offset,
                bytes_written: 0,
            };
            let error = builder.write_to_buffer(&mut output).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(output.bytes_written, 0);
        }
    }

    #[test]
    fn bplus_tree_builder_front_coded_leaf_payload_has_restart_table()
    {
        let mut builder = BPlusTreeBuilder::<Vec<u8>, u32>::new(4, 4)
            .with_front_coded_string_u32_leaves_with_restart(2);
        builder
            .append_sorted_batch(vec![
                (b"chr1".to_vec(), 10u32),
                (b"chr2".to_vec(), 20u32),
                (b"chr3".to_vec(), 30u32),
                (b"chr4".to_vec(), 40u32),
            ])
            .unwrap();

        let mut out = Cursor::new(Vec::new());
        let start = builder.write_to_buffer(&mut out).unwrap();

        out.rewind().unwrap();
        let (_, pages) =
            BPlusTreeMeta::decode_from_reader(&mut out, start).unwrap();

        let leaf = pages.iter().find(|page| page.is_leaf).unwrap();
        out.seek(SeekFrom::Start(leaf.byte_offset)).unwrap();
        let mut bytes = vec![0u8; leaf.byte_len as usize];
        out.read_exact(&mut bytes).unwrap();
        assert!(leaf.front_coded_leaf);
        assert_eq!(bytes[0], 0x46);

        let value =
            find_front_coded_string_u32_value(&bytes[1..], b"chr3").unwrap();
        assert_eq!(value, Some(30u32));
    }
}
