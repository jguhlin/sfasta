use crate::libcompression::compression::legacy;
use crate::{
    datatypes::IdIndexCompressionProfile,
    libcompression::{
        BPlusTreeBuilder, BPlusTreeMeta, CompressionConfig, SearchCursor,
        SearchFrame, SearchState, find_front_coded_string_u32_value,
    },
};
use std::{
    collections::HashMap,
    io::{self, BufRead, Read, Seek, SeekFrom, Write},
};

const BPLUS_MAGIC_U32: u32 = 0x4250_4c43;

#[derive(Debug, Clone)]
enum IdIndexStorage
{
    Pending(Vec<(Vec<u8>, u32)>),
    OnDisk
    {
        root_page: u64,
        entries: usize,
        pages: Vec<IdIndexPageIndex>,
        page_ids_contiguous: bool,
    },
}

#[derive(Debug, Clone)]
struct IdIndexPageIndex
{
    page_id: u64,
    is_leaf: bool,
    front_coded_leaf: bool,
    tree_compression: Option<CompressionConfig>,
    byte_offset: u64,
    byte_len: usize,
}

/// In-memory or on-disk ID index used for sequence lookup.
#[derive(Debug, Clone)]
pub struct IdIndex
{
    storage: IdIndexStorage,
}

impl Default for IdIndex
{
    fn default() -> Self
    {
        Self {
            storage: IdIndexStorage::Pending(Vec::new()),
        }
    }
}

impl IdIndex
{
    /// Build an in-memory index from sorted or unsorted `(id,
    /// ordinal)` pairs.
    pub fn from_records(entries: Vec<(Vec<u8>, u32)>) -> Self
    {
        Self {
            storage: IdIndexStorage::Pending(entries),
        }
    }

    /// Sort pending in-memory records by ID bytes.
    pub fn sort_by_id(&mut self)
    {
        if let IdIndexStorage::Pending(entries) = &mut self.storage {
            entries.sort_by(|a, b| a.0.cmp(&b.0));
        }
    }

    /// Return the number of indexed records.
    pub fn len(&self) -> usize
    {
        match &self.storage {
            IdIndexStorage::Pending(entries) => entries.len(),
            IdIndexStorage::OnDisk { entries, .. } => *entries,
        }
    }

    pub fn is_empty(&self) -> bool
    {
        self.len() == 0
    }

    fn find_bytes(&self, key: &[u8]) -> Option<u32>
    {
        match &self.storage {
            IdIndexStorage::Pending(entries) => entries
                .binary_search_by(|(id, _)| id.as_slice().cmp(key))
                .ok()
                .map(|idx| entries[idx].1),
            IdIndexStorage::OnDisk { .. } => None,
        }
    }

    /// Look up an ID in the in-memory form of the index.
    pub fn find(&self, key: &str) -> Option<u32>
    {
        self.find_bytes(key.as_bytes())
    }

    /// Look up a single ID in the on-disk form of the index.
    pub fn find_in_buffer<R>(&self, input: &mut R, key: &str) -> Option<u32>
    where
        R: Read + Seek,
    {
        self.find_many_in_buffer(input, &[key])
            .first()
            .copied()
            .flatten()
    }

    /// Look up many IDs in the on-disk form of the index.
    ///
    /// Results are returned in the same order as `keys`.
    pub fn find_many_in_buffer<R>(
        &self,
        input: &mut R,
        keys: &[&str],
    ) -> Vec<Option<u32>>
    where
        R: Read + Seek,
    {
        let Some(mut batch) = self.disk_lookup() else {
            return self.find_pending(keys);
        };
        keys.iter()
            .map(|key| {
                let (mut cursor, mut state) = batch.start(key);
                loop {
                    match batch.advance(&mut cursor, state) {
                        LookupStep::Done(result) => return result,
                        LookupStep::Fetch(page) => {
                            let mut bytes = vec![0; page.byte_len];
                            input
                                .seek(SeekFrom::Start(page.byte_offset))
                                .ok()?;
                            input.read_exact(&mut bytes).ok()?;
                            state = batch
                                .resume(
                                    &mut cursor,
                                    page,
                                    bytes,
                                    key.as_bytes(),
                                )
                                .ok()?;
                        }
                    }
                }
            })
            .collect()
    }

    pub async fn find_in_buffer_async<F, Fut>(
        &self,
        key: &str,
        fetch_page: &mut F,
    ) -> Option<u32>
    where
        F: FnMut(u64) -> Fut,
        Fut: std::future::Future<Output = io::Result<Vec<u8>>>,
    {
        self.find_many_in_buffer_async(&[key], fetch_page)
            .await
            .first()
            .copied()
            .flatten()
    }

    pub async fn find_many_in_buffer_async<F, Fut>(
        &self,
        keys: &[&str],
        fetch_page: &mut F,
    ) -> Vec<Option<u32>>
    where
        F: FnMut(u64) -> Fut,
        Fut: std::future::Future<Output = io::Result<Vec<u8>>>,
    {
        let Some(mut batch) = self.disk_lookup() else {
            return self.find_pending(keys);
        };
        let mut results = Vec::with_capacity(keys.len());
        for key in keys {
            let (mut cursor, mut state) = batch.start(key);
            let result = loop {
                match batch.advance(&mut cursor, state) {
                    LookupStep::Done(result) => break result,
                    LookupStep::Fetch(page) => {
                        let Ok(bytes) = fetch_page(page.page_id).await else {
                            break None;
                        };
                        let Ok(next) = batch.resume(
                            &mut cursor,
                            page,
                            bytes,
                            key.as_bytes(),
                        ) else {
                            break None;
                        };
                        state = next;
                    }
                }
            };
            results.push(result);
        }
        results
    }

    fn find_pending(&self, keys: &[&str]) -> Vec<Option<u32>>
    {
        keys.iter()
            .map(|key| self.find_bytes(key.as_bytes()))
            .collect()
    }

    fn disk_lookup(&self) -> Option<BatchLookup<'_>>
    {
        match &self.storage {
            IdIndexStorage::Pending(_) => None,
            IdIndexStorage::OnDisk {
                root_page,
                pages,
                page_ids_contiguous,
                ..
            } => Some(BatchLookup {
                root_page: *root_page,
                pages,
                page_ids_contiguous: *page_ids_contiguous,
                frames: HashMap::new(),
            }),
        }
    }

    pub(super) fn page_locations(&self) -> Option<Vec<(u64, u64, usize)>>
    {
        match &self.storage {
            IdIndexStorage::Pending(_) => None,
            IdIndexStorage::OnDisk { pages, .. } => Some(
                pages
                    .iter()
                    .map(|page| (page.page_id, page.byte_offset, page.byte_len))
                    .collect(),
            ),
        }
    }

    pub(super) fn page_stats(&self) -> (usize, u64)
    {
        match &self.storage {
            IdIndexStorage::Pending(_) => (0, 0),
            IdIndexStorage::OnDisk { pages, .. } => (
                pages.len(),
                pages
                    .iter()
                    .map(|page| u64::try_from(page.byte_len).unwrap_or(0))
                    .sum(),
            ),
        }
    }

    fn write_sorted_pairs_bplus<I, W>(
        out: &mut W,
        count: u64,
        records: I,
        profile: &IdIndexCompressionProfile,
    ) -> Result<u64, &'static str>
    where
        I: Iterator<Item = (Vec<u8>, u32)>,
        W: Write + Seek,
    {
        let mut records: Vec<(Vec<u8>, u32)> = records.collect();
        let expected =
            usize::try_from(count).map_err(|_| "id index count too large")?;
        if records.len() != expected {
            return Err("id index count mismatch");
        }

        records.sort_by(|a, b| a.0.cmp(&b.0));

        let mut builder = BPlusTreeBuilder::<Vec<u8>, u32>::new(
            profile.order,
            profile.branch_factor,
        )
        .with_front_coded_string_u32_leaves_with_restart(
            profile.front_coded_restart,
        )
        .with_tree_compression(profile.compression.clone());
        let mut prev: Option<Vec<u8>> = None;

        for (id, loc) in records {
            if let Some(prev_key) = prev.as_deref()
                && prev_key > id.as_slice()
            {
                return Err("id index keys must be sorted");
            }

            builder
                .append_sorted(id.clone(), loc)
                .map_err(|_| "id index insertion failed")?;
            prev = Some(id);
        }

        builder
            .write_to_buffer(out)
            .map_err(|_| "unable to write id index bplus tree")
    }

    pub fn write_sorted_pairs<I, W>(
        out: &mut W,
        count: u64,
        records: I,
        profile: &IdIndexCompressionProfile,
    ) -> Result<u64, &'static str>
    where
        I: Iterator<Item = (Vec<u8>, u32)>,
        W: Write + Seek,
    {
        Self::write_sorted_pairs_bplus(out, count, records, profile)
    }

    pub fn write_to_buffer<W>(&self, out: &mut W) -> Result<u64, &'static str>
    where
        W: Write + Seek,
    {
        let mut sorted = self.clone();
        sorted.sort_by_id();

        match sorted.storage {
            IdIndexStorage::Pending(entries) => Self::write_sorted_pairs(
                out,
                entries.len() as u64,
                entries.into_iter(),
                &IdIndexCompressionProfile::default(),
            ),
            IdIndexStorage::OnDisk { .. } => {
                Err("Cannot serialize in-memory on-disk index state")
            }
        }
    }

    pub fn from_buffer<R>(mut in_buf: &mut R, pos: u64) -> Result<Self, String>
    where
        R: Read + Seek + BufRead,
    {
        let mut magic = [0u8; 4];
        in_buf
            .seek(SeekFrom::Start(pos))
            .map_err(|x| format!("Unable to seek id index: {x}"))?;
        in_buf
            .read_exact(&mut magic)
            .map_err(|x| format!("Unable to read id index magic: {x}"))?;

        if u32::from_le_bytes(magic) == BPLUS_MAGIC_U32 {
            let (meta, pages) =
                BPlusTreeMeta::decode_from_reader(&mut in_buf, pos).map_err(
                    |x| format!("Unable to read id index tree metadata: {x}"),
                )?;

            let mut page_index = pages
                .into_iter()
                .map(|page| {
                    let byte_len = usize::try_from(page.byte_len)
                        .map_err(|_| "id index page too large")?;

                    let tree_compression = match page.tree_compression() {
                        Ok(tree_compression) => tree_compression,
                        Err(err) => {
                            return Err(format!(
                                "invalid id index page compression: {err}"
                            ));
                        }
                    };

                    Ok(IdIndexPageIndex {
                        page_id: page.page_id,
                        is_leaf: page.is_leaf,
                        front_coded_leaf: page.front_coded_leaf,
                        tree_compression,
                        byte_offset: page.byte_offset,
                        byte_len,
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;

            page_index.sort_unstable_by_key(|page| page.page_id);

            return Ok(Self {
                storage: IdIndexStorage::OnDisk {
                    root_page: meta.root_page,
                    entries: meta.entries,
                    pages: page_index,
                    page_ids_contiguous: meta.page_ids_contiguous,
                },
            });
        }

        Err(
            "Unsupported id index format: expected B+ index magic header"
                .into(),
        )
    }
}

type IdCursor = SearchCursor<Vec<u8>, u32>;
type IdFrame = SearchFrame<Vec<u8>, u32>;

enum LookupStep<'a>
{
    Fetch(&'a IdIndexPageIndex),
    Done(Option<u32>),
}

struct BatchLookup<'a>
{
    root_page: u64,
    pages: &'a [IdIndexPageIndex],
    page_ids_contiguous: bool,
    frames: HashMap<u64, IdFrame>,
}

impl<'a> BatchLookup<'a>
{
    fn start(&self, key: &str) -> (IdCursor, SearchState<u32>)
    {
        let mut cursor = IdCursor::new();
        let state =
            cursor.start_search(key.as_bytes().to_vec(), self.root_page);
        (cursor, state)
    }

    fn advance(
        &self,
        cursor: &mut IdCursor,
        mut state: SearchState<u32>,
    ) -> LookupStep<'a>
    {
        loop {
            match state {
                SearchState::NeedPage(page_id) => {
                    if let Some(frame) = self.frames.get(&page_id) {
                        state = cursor.resume_ref(frame);
                    } else {
                        return self
                            .page_meta_by_id(page_id)
                            .map_or(LookupStep::Done(None), LookupStep::Fetch);
                    }
                }
                SearchState::Found(value) => {
                    return LookupStep::Done(Some(value));
                }
                SearchState::NotFound | SearchState::Error(_) => {
                    return LookupStep::Done(None);
                }
            }
        }
    }

    fn resume(
        &mut self,
        cursor: &mut IdCursor,
        page: &IdIndexPageIndex,
        bytes: Vec<u8>,
        target: &[u8],
    ) -> io::Result<SearchState<u32>>
    {
        let bytes = match &page.tree_compression {
            Some(compression) => legacy::decompress(compression, &bytes)?,
            None => bytes,
        };
        if page.is_leaf && page.front_coded_leaf {
            let Some((&0x46, payload)) = bytes.split_first() else {
                return Ok(SearchState::NotFound);
            };
            return Ok(find_front_coded_string_u32_value(payload, target)?
                .map_or(SearchState::NotFound, SearchState::Found));
        }
        let frame = if page.is_leaf {
            IdFrame::from_leaf_page(page.page_id, &bytes)?
        } else {
            IdFrame::from_internal_page(page.page_id, &bytes)?
        };
        let state = cursor.resume_ref(&frame);
        self.frames.insert(page.page_id, frame);
        Ok(state)
    }

    #[inline]
    fn page_meta_by_id(&self, page_id: u64) -> Option<&'a IdIndexPageIndex>
    {
        if self.page_ids_contiguous {
            let idx = usize::try_from(page_id).ok()?;
            let page = self.pages.get(idx)?;
            if page.page_id == page_id {
                return Some(page);
            }
        }

        self.pages
            .binary_search_by_key(&page_id, |entry| entry.page_id)
            .ok()
            .and_then(|idx| self.pages.get(idx))
    }
}

#[cfg(test)]
mod tests
{
    use super::*;
    use futures::executor::block_on;
    use std::io::{BufReader, Cursor};

    #[test]
    pub fn test_id_index_from_buffer_bplus()
    {
        let mut out = Cursor::new(Vec::new());
        let mut builder =
            crate::libcompression::BPlusTreeBuilder::<Vec<u8>, u32>::new(
                256, 256,
            );
        builder
            .append_sorted(b"bar".to_vec(), 7)
            .expect("Unable to write B+ leaf");
        builder
            .append_sorted(b"foo".to_vec(), 5)
            .expect("Unable to write B+ leaf");
        let index_pos = builder
            .write_to_buffer(&mut out)
            .expect("Unable to write B+ id index");

        let mut input = BufReader::new(Cursor::new(out.into_inner()));
        let index = IdIndex::from_buffer(&mut input, index_pos)
            .expect("Unable to read B+ id index");

        assert_eq!(index.len(), 2);
        assert_eq!(
            index
                .find_in_buffer(&mut input, "bar")
                .expect("missing bar"),
            7
        );
        assert_eq!(
            index
                .find_in_buffer(&mut input, "foo")
                .expect("missing foo"),
            5
        );
        assert!(index.find_in_buffer(&mut input, "baz").is_none());
    }

    #[test]
    pub fn test_id_index_from_buffer_invalid_format()
    {
        let mut input = BufReader::new(Cursor::new(vec![0u8; 4]));
        let err = IdIndex::from_buffer(&mut input, 0).unwrap_err();

        assert!(err.contains("Unsupported id index format"));
    }

    #[test]
    pub fn test_id_index_async_lookup_matches_sync()
    {
        let mut out = Cursor::new(Vec::new());
        let mut builder =
            crate::libcompression::BPlusTreeBuilder::<Vec<u8>, u32>::new(
                256, 256,
            );
        builder
            .append_sorted(b"bar".to_vec(), 7)
            .expect("Unable to write B+ leaf");
        builder
            .append_sorted(b"baz".to_vec(), 8)
            .expect("Unable to write B+ leaf");
        builder
            .append_sorted(b"foo".to_vec(), 5)
            .expect("Unable to write B+ leaf");
        let index_pos = builder
            .write_to_buffer(&mut out)
            .expect("Unable to write B+ id index");

        let data = out.into_inner();
        let mut sync_input = BufReader::new(Cursor::new(data.clone()));
        let index = IdIndex::from_buffer(&mut sync_input, index_pos)
            .expect("Unable to read B+ id index");

        assert_eq!(
            index
                .find_in_buffer(&mut sync_input, "bar")
                .expect("missing bar"),
            7
        );
        assert_eq!(
            index
                .find_in_buffer(&mut sync_input, "foo")
                .expect("missing foo"),
            5
        );
        assert!(index.find_in_buffer(&mut sync_input, "qux").is_none());

        let pages = match &index.storage {
            IdIndexStorage::OnDisk { pages, .. } => pages.clone(),
            _ => panic!("expected on-disk index"),
        };

        let data: std::sync::Arc<Vec<u8>> = std::sync::Arc::new(data);
        let async_pages = pages.clone();
        let mut loader = {
            let data = std::sync::Arc::clone(&data);
            let async_pages = async_pages.clone();
            move |page_id| {
                let data = std::sync::Arc::clone(&data);
                let async_pages = async_pages.clone();
                async move {
                    let Some(page_meta) = async_pages
                        .iter()
                        .find(|entry| entry.page_id == page_id)
                    else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "unknown page id",
                        ));
                    };

                    let start = page_meta.byte_offset as usize;
                    let end = start.saturating_add(page_meta.byte_len);
                    if end > data.len() {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "page bytes out of bounds",
                        ));
                    }

                    Ok(data[start..end].to_vec())
                }
            }
        };

        let mut async_batch = block_on(
            index
                .find_many_in_buffer_async(&["bar", "foo", "qux"], &mut loader),
        );

        assert_eq!(async_batch.remove(0), Some(7));
        assert_eq!(async_batch.remove(0), Some(5));
        assert_eq!(async_batch.remove(0), None);
    }

    #[test]
    fn multi_page_lookup_preserves_order_and_failed_reads()
    {
        for front_coded in [false, true] {
            let mut builder = BPlusTreeBuilder::<Vec<u8>, u32>::new(8, 8);
            if front_coded {
                builder =
                    builder.with_front_coded_string_u32_leaves_with_restart(4);
            }
            let mut input = Cursor::new(Vec::new());
            for ordinal in 0..128 {
                builder
                    .append_sorted(
                        format!("read-{ordinal:03}").into_bytes(),
                        ordinal,
                    )
                    .unwrap();
            }
            let offset = builder.write_to_buffer(&mut input).unwrap();
            let index = IdIndex::from_buffer(&mut input, offset).unwrap();
            let pages = index.page_locations().unwrap();
            assert!(pages.len() > 1);
            let keys =
                ["read-127", "missing", "read-031", "read-000", "read-127"];
            let expected = [Some(127), None, Some(31), Some(0), Some(127)];
            assert_eq!(index.find_many_in_buffer(&mut input, &keys), expected);
            let data = input.into_inner();
            let mut fetch = |page_id| {
                let (_, offset, len) = pages[page_id as usize];
                std::future::ready(Ok(data
                    [offset as usize..offset as usize + len]
                    .to_vec()))
            };
            assert_eq!(
                block_on(index.find_many_in_buffer_async(&keys, &mut fetch)),
                expected
            );

            let mut empty = Cursor::new(Vec::<u8>::new());
            let mut fail = |_| {
                std::future::ready(Err(io::ErrorKind::UnexpectedEof.into()))
            };
            assert_eq!(index.find_many_in_buffer(&mut empty, &keys), [None; 5]);
            assert_eq!(
                block_on(index.find_many_in_buffer_async(&keys, &mut fail)),
                [None; 5]
            );
        }
    }
}
