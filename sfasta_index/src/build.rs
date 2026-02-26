use crate::{
    codec::{
        encode_front_coded_string_u32,
        encode_front_coded_string_u32_with_restart,
    },
    Key, Value,
};
use libcompression::{CompressionConfig, CompressionType};
use std::{
    cmp::Ordering,
    io,
    io::{Read, Seek, SeekFrom},
};

const MAGIC: u32 = 0x4250_4c43;

#[derive(Debug, Clone, PartialEq, Eq)]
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
    pub fn tree_compression(&self) -> io::Result<Option<CompressionConfig>>
    {
        compression_config_from_marker(self.compression_marker)
    }
}

enum LeafSerializer<K, V>
{
    Binary,
    FrontCodedStringU32(
        Box<dyn Fn(&[K], &[V]) -> io::Result<Vec<u8>> + 'static>,
    ),
}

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

    pub fn with_front_coded_string_u32_leaves(mut self) -> Self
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

            let mut pairs = Vec::with_capacity(keys.len());
            for (key, value) in keys.iter().zip(values.iter()) {
                pairs.push((key.as_ref().to_vec(), (*value).into()));
            }

            let mut buf = encode_front_coded_string_u32(pairs)?;
            buf.insert(0, 0x46);
            Ok(buf)
        };

        self.leaf_serializer =
            LeafSerializer::FrontCodedStringU32(Box::new(serializer));
        self.front_coded_leaves = true;
        self
    }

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

            let mut pairs = Vec::with_capacity(keys.len());
            for (key, value) in keys.iter().zip(values.iter()) {
                pairs.push((key.as_ref().to_vec(), (*value).into()));
            }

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

    pub fn with_tree_compression(
        mut self,
        compression: CompressionConfig,
    ) -> Self
    {
        self.page_compression = Some(compression);
        self
    }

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
                ))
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

    pub fn append_sorted_batch<I>(&mut self, iter: I) -> io::Result<()>
    where
        I: IntoIterator<Item = (K, V)>,
    {
        for (key, value) in iter {
            self.append_sorted(key, value)?;
        }
        Ok(())
    }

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

    pub fn write_to_buffer<W>(&mut self, out: &mut W) -> io::Result<u64>
    where
        W: std::io::Write + std::io::Seek,
    {
        let meta = self.finish()?;
        let start = out.stream_position()?;

        const MAGIC_LEN: usize = 4;
        const HEADER_LEN: usize = 9 * 8;
        const DIRECTORY_ENTRY_LEN: usize = 4 + 4 + 8 + 8 + 8 + 8 + 4;
        let header_len =
            u64::try_from(MAGIC_LEN + HEADER_LEN).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "header len")
            })?;
        let directory_len = u64::try_from(
            self.stored_pages.len().saturating_mul(DIRECTORY_ENTRY_LEN),
        )
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "directory size overflow",
            )
        })?;
        let mut current_data_offset = start + header_len + directory_len;
        let mut page_dirs: Vec<(u32, u64, bool, bool, u32, u64, u64)> =
            Vec::with_capacity(self.stored_pages.len());
        let mut page_payloads: Vec<Vec<u8>> =
            Vec::with_capacity(self.stored_pages.len());
        for page in &self.stored_pages {
            let page_payload: Vec<u8> = match &self.page_compression {
                Some(compression) => {
                    compression.compress(&page.bytes).map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unable to compress page payload",
                        )
                    })?
                }
                None => page.bytes.clone(),
            };

            let byte_len = u64::try_from(page_payload.len()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "page byte length overflow",
                )
            })?;

            let compression_marker =
                page_compression_marker(self.page_compression.as_ref());

            page_dirs.push((
                page.level,
                page.page_id,
                page.is_leaf,
                self.front_coded_leaves && page.is_leaf,
                compression_marker,
                current_data_offset,
                byte_len,
            ));
            page_payloads.push(page_payload);
            current_data_offset =
                current_data_offset.checked_add(byte_len).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "page payload offset overflow",
                    )
                })?;
        }

        out.write_all(&MAGIC.to_le_bytes())?;
        out.write_all(
            &u64::try_from(meta.order)
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "order overflow")
                })?
                .to_le_bytes(),
        )?;
        out.write_all(
            &u64::try_from(meta.branch_factor)
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "branch_factor overflow",
                    )
                })?
                .to_le_bytes(),
        )?;
        out.write_all(
            &u64::try_from(meta.entries)
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "entry count overflow",
                    )
                })?
                .to_le_bytes(),
        )?;
        out.write_all(
            &u64::try_from(meta.leaf_pages)
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "leaf page count overflow",
                    )
                })?
                .to_le_bytes(),
        )?;
        out.write_all(
            &u64::try_from(meta.internal_pages)
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "internal page count overflow",
                    )
                })?
                .to_le_bytes(),
        )?;
        out.write_all(&meta.root_page.to_le_bytes())?;
        out.write_all(
            &u64::from(meta.duplicate_policy == DuplicatePolicy::Reject)
                .to_le_bytes(),
        )?;
        out.write_all(&u64::from(meta.pages_sorted_by_id).to_le_bytes())?;
        out.write_all(&u64::from(meta.page_ids_contiguous).to_le_bytes())?;

        for (
            level,
            page_id,
            is_leaf,
            front_coded_leaf,
            compression_marker,
            byte_offset,
            byte_len,
        ) in page_dirs
        {
            out.write_all(&level.to_le_bytes())?;
            out.write_all(&0u32.to_le_bytes())?;
            out.write_all(&page_id.to_le_bytes())?;
            let mut flags = 0u64;
            if is_leaf {
                flags |= 1u64;
                if front_coded_leaf {
                    flags |= 2u64;
                }
            }
            out.write_all(&flags.to_le_bytes())?;
            out.write_all(&compression_marker.to_le_bytes())?;
            out.write_all(&byte_offset.to_le_bytes())?;
            out.write_all(&byte_len.to_le_bytes())?;
        }

        for payload in page_payloads {
            out.write_all(&payload)?;
        }

        Ok(start)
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
                    if level.is_empty() {
                        None
                    } else {
                        Some(idx)
                    }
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

fn read_u32(input: &mut impl Read) -> io::Result<u32>
{
    let mut bytes = [0u8; std::mem::size_of::<u32>()];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(input: &mut impl Read) -> io::Result<u64>
{
    let mut bytes = [0u8; std::mem::size_of::<u64>()];
    input.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn compression_type_to_code(compression_type: CompressionType) -> u8
{
    match compression_type {
        CompressionType::NONE => 0,
        CompressionType::ZSTD => 1,
        CompressionType::LZ4 => 2,
        CompressionType::SNAPPY => 3,
        CompressionType::GZIP => 4,
        CompressionType::XZ => 5,
        CompressionType::BROTLI => 6,
        CompressionType::BZIP2 => 7,
        CompressionType::RLE => 8,
        CompressionType::DeltaU32 => 9,
        CompressionType::OpenZL => 10,
        _ => 255,
    }
}

fn compression_type_from_code(code: u8) -> io::Result<CompressionType>
{
    Ok(match code {
        0 => CompressionType::NONE,
        1 => CompressionType::ZSTD,
        2 => CompressionType::LZ4,
        3 => CompressionType::SNAPPY,
        4 => CompressionType::GZIP,
        5 => CompressionType::XZ,
        6 => CompressionType::BROTLI,
        7 => CompressionType::BZIP2,
        8 => CompressionType::RLE,
        9 => CompressionType::DeltaU32,
        10 => CompressionType::OpenZL,
        255 => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported compression marker",
            ))
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported compression marker: {other}"),
            ))
        }
    })
}

fn page_compression_marker(compression: Option<&CompressionConfig>) -> u32
{
    match compression {
        Some(compression) => {
            let code = compression_type_to_code(compression.compression_type);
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
        compression_dict: None,
    }))
}

impl BPlusTreeMeta
{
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
        let magic = read_u32(input)?;
        if magic != MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid B+ tree magic",
            ));
        }

        let order = usize::try_from(read_u64(input)?).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "order exceeds usize")
        })?;
        let branch_factor =
            usize::try_from(read_u64(input)?).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "branch_factor exceeds usize",
                )
            })?;
        let entries = usize::try_from(read_u64(input)?).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "entries exceed usize")
        })?;
        let leaf_pages = usize::try_from(read_u64(input)?).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "leaf page count exceeds usize",
            )
        })?;
        let internal_pages =
            usize::try_from(read_u64(input)?).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "internal page count exceeds usize",
                )
            })?;
        let root_page = read_u64(input)?;
        let duplicate_policy = match read_u64(input)? {
            0 => DuplicatePolicy::Allow,
            1 => DuplicatePolicy::Reject,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid duplicate policy",
                ));
            }
        };
        let pages_sorted_by_id = match read_u64(input)? {
            0 => false,
            1 => true,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid page order flag",
                ));
            }
        };
        let page_ids_contiguous = match read_u64(input)? {
            0 => false,
            1 => true,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid page id flag",
                ));
            }
        };

        let page_count = leaf_pages.saturating_add(internal_pages);
        let mut pages = Vec::with_capacity(page_count);

        for _ in 0..page_count {
            let level = read_u32(input)?;
            let _reserved = read_u32(input)?;
            let page_id = read_u64(input)?;
            let flags = read_u64(input)?;
            let compression_marker = read_u32(input)?;
            let byte_offset = read_u64(input)?;
            let byte_len = read_u64(input)?;

            pages.push(BPlusPageMeta {
                level,
                page_id,
                is_leaf: (flags & 1) != 0,
                front_coded_leaf: (flags & 2) != 0,
                compression_marker,
                byte_offset,
                byte_len,
            });
        }

        let meta = BPlusTreeMeta {
            order,
            branch_factor,
            entries,
            leaf_pages,
            internal_pages,
            root_page,
            duplicate_policy,
            pages_sorted_by_id,
            page_ids_contiguous,
        };

        Ok((meta, pages))
    }
}

#[cfg(test)]
mod tests
{
    use super::*;
    use crate::SearchFrame;
    use std::io::{Cursor, Read, Seek, SeekFrom};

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

        assert!(pages
            .iter()
            .any(|page| page.is_leaf && page.front_coded_leaf));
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
            crate::find_front_coded_string_u32_value(&bytes[1..], b"chr3")
                .unwrap();
        assert_eq!(value, Some(30u32));
    }
}
