//! I/O-free tree traversal helpers.
//!
//! `SearchCursor` keeps only application state; it never reads from
//! disk. Callers fetch page bytes and provide the decoded frame back
//! to the cursor.
//!
//! # Sync usage
//! ```
//! # use libsfasta::prelude::*;
//! # use std::io;
//! let root = SearchFrame::leaf(10, vec![1u64, 3, 7], vec![101u64, 102, 103]);
//! let mut cursor = SearchCursor::<u64, u64>::new();
//! let mut state = cursor.start_search(3, 10);
//! while let SearchState::NeedPage(page_id) = state {
//!     state = if page_id == 10 { cursor.resume(root.clone()) } else {
//!         panic!("unexpected page");
//!     };
//! }
//! assert!(matches!(state, SearchState::Found(102)));
//! ```
//!
//! # Async usage pattern
//! ```
//! use libsfasta::prelude::*;
//! use std::future::Future;
//!
//! # async fn example() {
//! let root = SearchFrame::leaf(10, vec![1u64, 3, 7], vec![101u64, 102, 103]);
//! let mut cursor = SearchCursor::<u64, u64>::new();
//! let mut state = cursor.start_search(3, 10);
//! while let SearchState::NeedPage(page_id) = state {
//!     let _page = fetch_page(page_id).await;
//!     state = if page_id == 10 {
//!         cursor.resume(root.clone())
//!     } else {
//!         panic!("unexpected page")
//!     };
//! }
//! let _ = cursor.result();
//! # async fn fetch_page(_page_id: u64) -> SearchFrame<u64,u64> { SearchFrame::leaf(10, vec![], vec![]) }
//! # }
//! # let _ = example();
//! ```
use super::{Key, Value, codec::FrontCodedStringU32PageDecoder, read_u64};
use std::{future::Future, io};

/// Asynchronous, I/O-agnostic search helper built on
/// [`SearchCursor`].
///
/// The caller provides an async page loader keyed by page id. This
/// keeps the search algorithm independent of sync/async runtime
/// details.
pub async fn search_with_loader<K, V, F, Fut>(
    target: K,
    root_page: u64,
    mut load_page: F,
) -> io::Result<Option<V>>
where
    K: Ord + Clone,
    V: Clone,
    F: FnMut(u64) -> Fut,
    Fut: Future<Output = io::Result<SearchFrame<K, V>>>,
{
    let mut cursor = SearchCursor::<K, V>::new();
    let mut state = cursor.start_search(target, root_page);

    loop {
        state = match state {
            SearchState::NeedPage(page_id) => {
                let frame = load_page(page_id).await?;
                cursor.resume(frame)
            }
            SearchState::Found(value) => return Ok(Some(value)),
            SearchState::NotFound => return Ok(None),
            SearchState::Error(err) => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, err));
            }
        };
    }
}

#[derive(Debug, Clone)]
pub enum SearchState<V>
{
    NeedPage(u64),
    Found(V),
    NotFound,
    Error(&'static str),
}

/// Minimal in-memory snapshot of one B+ node/page needed by the
/// search state machine. This keeps the search API free from disk
/// I/O.
#[derive(Debug, Clone)]
pub struct SearchFrame<K, V>
{
    /// Logical page identifier for this node.
    pub page_id: u64,
    /// Sorted keys stored in the node.
    pub keys: Vec<K>,
    /// Child page ids for internal frames (`keys.len() + 1` entries).
    pub children: Vec<u64>,
    /// Value payloads for leaf frames (`values.len() == keys.len()`).
    pub values: Vec<V>,
    /// Whether this frame is a leaf.
    pub is_leaf: bool,
}

impl<K, V> SearchFrame<K, V>
{
    pub fn internal(page_id: u64, keys: Vec<K>, children: Vec<u64>) -> Self
    {
        Self {
            page_id,
            keys,
            children,
            values: Vec::new(),
            is_leaf: false,
        }
    }

    pub fn leaf(page_id: u64, keys: Vec<K>, values: Vec<V>) -> Self
    {
        Self {
            page_id,
            keys,
            children: Vec::new(),
            values,
            is_leaf: true,
        }
    }
}

impl<K, V> SearchFrame<K, V>
where
    K: Key,
    V: Value,
{
    pub fn from_leaf_page(page_id: u64, bytes: &[u8]) -> io::Result<Self>
    {
        let mut cursor = 0usize;
        let tag = bytes.get(cursor).copied().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "leaf page tag missing",
            )
        })?;
        cursor = cursor.saturating_add(1);

        if tag != b'L' {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected leaf page tag",
            ));
        }

        let key_count =
            u64::from_le_bytes(read_u64(bytes, &mut cursor).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "id index key count decode failed",
                )
            })?);
        let key_count = usize::try_from(key_count).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "id index key count overflow",
            )
        })?;

        let mut keys = Vec::with_capacity(key_count);
        let mut values = Vec::with_capacity(key_count);
        for _ in 0..key_count {
            let key = K::decode_from_le(bytes, &mut cursor).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "id index leaf key decode failed",
                )
            })?;
            let value =
                V::decode_from_le(bytes, &mut cursor).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "id index leaf value decode failed",
                    )
                })?;
            keys.push(key);
            values.push(value);
        }

        Ok(Self::leaf(page_id, keys, values))
    }

    pub fn from_internal_page(page_id: u64, bytes: &[u8]) -> io::Result<Self>
    {
        let mut cursor = 0usize;
        let tag = bytes.get(cursor).copied().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "internal page tag missing",
            )
        })?;
        cursor = cursor.saturating_add(1);

        if tag != b'I' {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected internal page tag",
            ));
        }

        let key_count =
            u64::from_le_bytes(read_u64(bytes, &mut cursor).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "id index key count decode failed",
                )
            })?);
        let key_count = usize::try_from(key_count).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "id index key count overflow",
            )
        })?;

        let mut keys = Vec::with_capacity(key_count);
        for _ in 0..key_count {
            let key = K::decode_from_le(bytes, &mut cursor).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "id index internal key decode failed",
                )
            })?;
            keys.push(key);
        }

        let mut children = Vec::with_capacity(key_count.saturating_add(1));
        for _ in 0..=key_count {
            let child = u64::from_le_bytes(
                read_u64(bytes, &mut cursor).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "id index child decode failed",
                    )
                })?,
            );
            children.push(child);
        }

        Ok(Self::internal(page_id, keys, children))
    }
}

impl SearchFrame<Vec<u8>, u32>
{
    pub fn from_front_coded_leaf(page_id: u64, bytes: &[u8])
    -> io::Result<Self>
    {
        if bytes.first().copied() != Some(0x46) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected front-coded leaf page tag",
            ));
        }

        let mut decoder = FrontCodedStringU32PageDecoder::new(&bytes[1..])
            .map_err(|err| {
                io::Error::new(io::ErrorKind::InvalidData, err.to_string())
            })?;

        let mut keys = Vec::new();
        let mut values = Vec::new();

        while let Some(item) = decoder.next() {
            let (key, value) = item.map_err(|err| {
                io::Error::new(io::ErrorKind::InvalidData, err.to_string())
            })?;
            keys.push(key.into_bytes());
            values.push(value);
        }

        Ok(Self::leaf(page_id, keys, values))
    }
}

#[derive(Debug)]
pub struct SearchCursor<K, V>
{
    target: Option<K>,
    next_page: Option<u64>,
    result: Option<V>,
    active: bool,
}

impl<K, V> SearchCursor<K, V>
{
    pub fn new() -> Self
    {
        Self {
            target: None,
            next_page: None,
            result: None,
            active: false,
        }
    }

    pub fn start_search(&mut self, target: K, root_page: u64)
    -> SearchState<V>
    {
        self.target = Some(target);
        self.next_page = Some(root_page);
        self.result = None;
        self.active = true;
        SearchState::NeedPage(root_page)
    }

    pub fn resume(&mut self, frame: SearchFrame<K, V>) -> SearchState<V>
    where
        K: Ord,
        V: Clone,
    {
        self.resume_ref(&frame)
    }

    pub fn resume_ref(&mut self, frame: &SearchFrame<K, V>) -> SearchState<V>
    where
        K: Ord,
        V: Clone,
    {
        if !self.active {
            return SearchState::Error("search not started");
        }

        let target = match self.target.as_ref() {
            Some(v) => v,
            None => return SearchState::Error("invalid cursor state"),
        };

        let current_page = match self.next_page {
            Some(page) => page,
            None => return SearchState::Error("search is already complete"),
        };

        if frame.page_id != current_page {
            return SearchState::Error(
                "frame page id does not match expected page",
            );
        }

        if frame.is_leaf {
            self.active = false;
            self.next_page = None;

            let found_idx = match frame.keys.binary_search(target) {
                Ok(i) => i,
                Err(_) => {
                    return SearchState::NotFound;
                }
            };

            let found = match frame.values.get(found_idx) {
                Some(value) => value.clone(),
                None => {
                    return SearchState::Error(
                        "leaf frame has missing value for found key",
                    );
                }
            };

            self.result = Some(found.clone());
            return SearchState::Found(found);
        }

        let child_idx = match frame.keys.binary_search(target) {
            Ok(i) => i + 1,
            Err(i) => i,
        };

        let next = match frame.children.get(child_idx) {
            Some(page) => *page,
            None => {
                self.active = false;
                self.next_page = None;
                return SearchState::Error("internal frame missing child page");
            }
        };

        self.next_page = Some(next);
        SearchState::NeedPage(next)
    }

    pub fn finalize(&mut self) -> SearchState<V>
    where
        V: Clone,
    {
        match self.next_page {
            Some(page) if self.active => SearchState::NeedPage(page),
            Some(_) => SearchState::Error("invalid cursor state"),
            None => match (self.active, self.result.as_ref()) {
                (true, Some(value)) => {
                    self.active = false;
                    SearchState::Found(value.clone())
                }
                (true, None) => {
                    self.active = false;
                    SearchState::NotFound
                }
                (false, Some(value)) => SearchState::Found(value.clone()),
                (false, None) => SearchState::NotFound,
            },
        }
    }

    pub fn result(&self) -> Option<&V>
    {
        self.result.as_ref()
    }
}

impl<K, V> Default for SearchCursor<K, V>
{
    fn default() -> Self
    {
        Self::new()
    }
}

#[cfg(test)]
mod tests
{
    use super::super::{codec::encode_front_coded_string_u32, *};
    use futures::executor::block_on;

    #[test]
    fn search_state_machine_finds_leaf_value()
    {
        let root = SearchFrame::internal(10, vec![8], vec![20, 30]);
        let left = SearchFrame::leaf(20, vec![1, 3, 7], vec![101, 102, 103]);
        let right =
            SearchFrame::leaf(30, vec![10, 13, 17], vec![201, 202, 203]);

        let mut cursor: SearchCursor<u64, u64> = SearchCursor::new();
        let mut state = cursor.start_search(10, root.page_id);

        while let SearchState::NeedPage(page_id) = state {
            state = if page_id == root.page_id {
                cursor.resume(root.clone())
            } else if page_id == left.page_id {
                cursor.resume(left.clone())
            } else if page_id == right.page_id {
                cursor.resume(right.clone())
            } else {
                panic!("unexpected page request: {}", page_id);
            };
        }

        assert!(matches!(state, SearchState::Found(201)));
        assert_eq!(cursor.result(), Some(&201));
        assert!(matches!(cursor.finalize(), SearchState::Found(201)));
    }

    #[test]
    fn search_state_machine_reports_not_found()
    {
        let root = SearchFrame::internal(10, vec![8], vec![20, 30]);
        let left = SearchFrame::leaf(20, vec![1, 3, 7], vec![101, 102, 103]);
        let right =
            SearchFrame::leaf(30, vec![10, 13, 17], vec![201, 202, 203]);

        let mut cursor: SearchCursor<u64, u64> = SearchCursor::new();
        let mut state = cursor.start_search(9, root.page_id);

        while let SearchState::NeedPage(page_id) = state {
            state = if page_id == root.page_id {
                cursor.resume(root.clone())
            } else if page_id == left.page_id {
                cursor.resume(left.clone())
            } else if page_id == right.page_id {
                cursor.resume(right.clone())
            } else {
                panic!("unexpected page request: {}", page_id);
            };
        }

        assert!(matches!(state, SearchState::NotFound));
        assert_eq!(cursor.result(), None);
        assert!(matches!(cursor.finalize(), SearchState::NotFound));
    }

    #[test]
    fn search_state_machine_async_doc_pattern_is_covered()
    {
        let root = SearchFrame::internal(10, vec![8], vec![20, 30]);
        let left = SearchFrame::leaf(20, vec![1, 3, 7], vec![101, 102, 103]);
        let right =
            SearchFrame::leaf(30, vec![10, 13, 17], vec![201, 202, 203]);

        let mut cursor: SearchCursor<u64, u64> = SearchCursor::new();

        async fn fetch_page(
            page_id: u64,
            root: SearchFrame<u64, u64>,
            left: SearchFrame<u64, u64>,
            right: SearchFrame<u64, u64>,
        ) -> SearchFrame<u64, u64>
        {
            if page_id == root.page_id {
                root
            } else if page_id == left.page_id {
                left
            } else {
                right
            }
        }

        let result = block_on(async {
            let mut state = cursor.start_search(10, root.page_id);
            while let SearchState::NeedPage(page_id) = state {
                state = cursor.resume(
                    fetch_page(
                        page_id,
                        root.clone(),
                        left.clone(),
                        right.clone(),
                    )
                    .await,
                );
            }
            state
        });

        assert!(matches!(result, SearchState::Found(201)));
    }

    #[test]
    fn search_state_machine_finds_front_coded_leaf_value()
    {
        let mut bytes = vec![0x46];
        bytes.extend(
            encode_front_coded_string_u32(vec![("aa", 10u32), ("ab", 20u32)])
                .unwrap(),
        );
        let frame = SearchFrame::from_front_coded_leaf(1, &bytes).unwrap();

        let mut cursor = SearchCursor::<Vec<u8>, u32>::new();
        let _state = cursor.start_search(b"ab".to_vec(), frame.page_id);
        let state = cursor.resume(frame);
        assert!(matches!(state, SearchState::Found(20)));
    }

    #[test]
    fn search_with_loader_works_for_sync_encoded_frames()
    {
        let root = SearchFrame::internal(10, vec![8], vec![20, 30]);
        let left = SearchFrame::leaf(20, vec![1u64, 3, 7], vec![101, 102, 103]);
        let right =
            SearchFrame::leaf(30, vec![10, 13, 17], vec![201, 202, 203]);

        let loader = |page_id: u64| {
            let root = root.clone();
            let left = left.clone();
            let right = right.clone();

            async move {
                if page_id == root.page_id {
                    Ok(root)
                } else if page_id == left.page_id {
                    Ok(left)
                } else if page_id == right.page_id {
                    Ok(right)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected page",
                    ))
                }
            }
        };

        let result = block_on(async {
            search_with_loader(10u64, root.page_id, loader).await
        });

        assert!(matches!(result, Ok(Some(201))));
    }

    #[test]
    fn search_with_loader_returns_none_on_miss()
    {
        let root = SearchFrame::internal(10, vec![8], vec![20, 30]);
        let left = SearchFrame::leaf(20, vec![1u64, 3, 7], vec![101, 102, 103]);
        let right =
            SearchFrame::leaf(30, vec![10, 13, 17], vec![201, 202, 203]);

        let loader = |page_id: u64| {
            let root = root.clone();
            let left = left.clone();
            let right = right.clone();

            async move {
                if page_id == root.page_id {
                    Ok(root)
                } else if page_id == left.page_id {
                    Ok(left)
                } else if page_id == right.page_id {
                    Ok(right)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected page",
                    ))
                }
            }
        };

        let result = block_on(async {
            search_with_loader(9u64, root.page_id, loader).await
        });

        assert!(matches!(result, Ok(None)));
    }
}
