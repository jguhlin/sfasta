use crate::fixed_width::FixedWidthValue;
use std::{
    io::{self, Read, Seek, SeekFrom, Write},
    mem::size_of,
};

const PAGED_ARRAY_MAGIC: u32 = 0x5041_4745;
const PAGED_ARRAY_VERSION: u32 = 1;

/// Metadata for one packed page in a `PagedArray`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PageMeta
{
    pub page_index: u64,
    pub start_key: u64,
    pub item_count: u32,
    pub byte_offset: u64,
    pub byte_len: u32,
}

impl PageMeta
{
    pub fn end_key(&self) -> u64
    {
        self.start_key + u64::from(self.item_count)
    }

    fn encode(self, out: &mut impl Write) -> io::Result<()>
    {
        out.write_all(&self.page_index.to_le_bytes())?;
        out.write_all(&self.start_key.to_le_bytes())?;
        out.write_all(&self.item_count.to_le_bytes())?;
        out.write_all(&self.byte_offset.to_le_bytes())?;
        out.write_all(&self.byte_len.to_le_bytes())?;
        Ok(())
    }

    fn decode(input: &mut impl Read) -> io::Result<Self>
    {
        let page_index = read_u64(input)?;
        let start_key = read_u64(input)?;
        let item_count = read_u32(input)?;
        let byte_offset = read_u64(input)?;
        let byte_len = read_u32(input)?;

        Ok(Self {
            page_index,
            start_key,
            item_count,
            byte_offset,
            byte_len,
        })
    }
}

#[derive(Debug)]
pub struct PagedArrayBuilder<T>
where
    T: FixedWidthValue,
{
    logical_items_per_page: usize,
    values: Vec<T>,
}

impl<T: FixedWidthValue> PagedArrayBuilder<T>
{
    pub fn new(logical_items_per_page: usize) -> Self
    {
        assert!(
            logical_items_per_page > 0,
            "items per page must be greater than zero"
        );
        Self {
            logical_items_per_page,
            values: Vec::new(),
        }
    }

    pub fn push(&mut self, value: T)
    {
        self.values.push(value);
    }

    pub fn extend<I>(&mut self, values: I)
    where
        I: IntoIterator<Item = T>,
    {
        self.values.extend(values);
    }

    pub fn reserve(&mut self, additional: usize)
    {
        self.values.reserve(additional);
    }

    pub fn len(&self) -> usize
    {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool
    {
        self.values.is_empty()
    }

    pub fn clear(&mut self)
    {
        self.values.clear();
    }

    /// Build the packed array and write compressed page-by-page bytes
    /// to `out`.
    ///
    /// This retains the existing API used by tests while writing only
    /// the raw packed page payload data to the provided writer.
    pub fn finish<W>(&mut self, out: &mut W) -> io::Result<PagedArray<T>>
    where
        W: Write,
    {
        let mut page_meta = Vec::new();
        let mut page_data = Vec::new();
        let mut byte_offset = 0u64;

        for (page_index, page_values) in
            self.values.chunks(self.logical_items_per_page).enumerate()
        {
            let item_count = page_values.len();
            if item_count == 0 {
                continue;
            }

            let mut encoded_page = vec![0u8; item_count * T::BYTE_LEN];

            for (slot, value) in page_values.iter().enumerate() {
                let start = slot * T::BYTE_LEN;
                let end = start + T::BYTE_LEN;
                value.write_to_le(&mut encoded_page[start..end]);
            }

            out.write_all(&encoded_page)?;

            page_meta.push(PageMeta {
                page_index: page_index as u64,
                start_key: (page_index * self.logical_items_per_page) as u64,
                item_count: item_count as u32,
                byte_offset,
                byte_len: encoded_page.len() as u32,
            });

            byte_offset += encoded_page.len() as u64;
            page_data.extend_from_slice(&encoded_page);
        }

        let len = self.values.len();

        Ok(PagedArray {
            logical_items_per_page: self.logical_items_per_page,
            len,
            page_meta,
            page_data,
            _phantom: std::marker::PhantomData,
        })
    }

    pub fn write_to_disk<W>(&mut self, out: &mut W) -> io::Result<u64>
    where
        W: Write + Seek,
    {
        let mut sink = std::io::sink();
        let array = self.finish(&mut sink)?;
        array.write_to_buffer(out)
    }
}

#[derive(Debug)]
pub struct PagedArray<T>
where
    T: FixedWidthValue,
{
    logical_items_per_page: usize,
    len: usize,
    page_meta: Vec<PageMeta>,
    page_data: Vec<u8>,
    _phantom: std::marker::PhantomData<T>,
}

impl<T: FixedWidthValue> PagedArray<T>
{
    pub fn len(&self) -> usize
    {
        self.len
    }

    pub fn logical_items_per_page(&self) -> usize
    {
        self.logical_items_per_page
    }

    pub fn page_count(&self) -> usize
    {
        self.page_meta.len()
    }

    pub fn is_empty(&self) -> bool
    {
        self.len == 0
    }

    pub fn page_meta(&self, key: u64) -> Option<PageMeta>
    {
        let page_index = self.page_for_key(key)?;
        self.page_meta.get(page_index).copied()
    }

    pub fn lookup(&self, key: u64) -> Option<T>
    {
        let page = self.page_for_key(key)?;
        let slot = (key as usize) - (self.page_meta[page].start_key as usize);
        if slot >= self.page_meta[page].item_count as usize {
            return None;
        }

        let page_offset = self.page_meta[page].byte_offset as usize;
        let start = page_offset + slot * T::BYTE_LEN;
        let end = start + T::BYTE_LEN;
        Some(T::read_from_le(&self.page_data[start..end]))
    }

    /// Lookup metadata-driven page bytes for a key.
    pub fn read_page_unchecked(&self, key: u64) -> &[u8]
    {
        let page = self.page_meta(key).expect("key must be in bounds");
        self.read_page_by_meta(page)
    }

    pub fn write_to_buffer<W>(&self, out: &mut W) -> io::Result<u64>
    where
        W: Write + Seek,
    {
        let start_pos = out.stream_position()?;
        out.write_all(&PAGED_ARRAY_MAGIC.to_le_bytes())?;
        out.write_all(&PAGED_ARRAY_VERSION.to_le_bytes())?;
        out.write_all(
            &u64::try_from(self.logical_items_per_page)
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "logical_items_per_page exceeds u64::MAX",
                    )
                })?
                .to_le_bytes(),
        )?;
        out.write_all(
            &u64::try_from(self.len)
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "paged array length exceeds u64::MAX",
                    )
                })?
                .to_le_bytes(),
        )?;
        out.write_all(
            &u64::try_from(self.page_meta.len())
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "page count exceeds u64::MAX",
                    )
                })?
                .to_le_bytes(),
        )?;

        for page in &self.page_meta {
            page.encode(out)?;
        }

        out.write_all(&self.page_data)?;

        Ok(start_pos)
    }

    pub fn from_buffer<R>(input: &mut R, pos: u64) -> io::Result<Self>
    where
        R: Read + Seek,
    {
        input.seek(SeekFrom::Start(pos))?;

        let magic = read_u32(input)?;
        if magic != PAGED_ARRAY_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid paged array magic",
            ));
        }

        let version = read_u32(input)?;
        if version != PAGED_ARRAY_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported paged array version",
            ));
        }

        let logical_items_per_page = usize::try_from(read_u64(input)?)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "logical_items_per_page exceeds usize",
                )
            })?;

        let len = usize::try_from(read_u64(input)?).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "length exceeds usize")
        })?;

        let page_count = usize::try_from(read_u64(input)?).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "page count exceeds usize",
            )
        })?;

        let logical_items_per_page_u64 = u64::try_from(logical_items_per_page)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "logical_items_per_page exceeds u64",
                )
            })?;

        let mut page_meta = Vec::with_capacity(page_count);
        for page_index in 0..page_count {
            let meta = PageMeta::decode(input)?;
            let item_count =
                usize::try_from(meta.item_count).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "item_count exceeds usize",
                    )
                })?;

            let expected_len =
                item_count.checked_mul(T::BYTE_LEN).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "page item count overflow",
                    )
                })?;
            if expected_len
                != usize::try_from(meta.byte_len).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "page byte length exceeds usize",
                    )
                })?
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "page payload length does not match item_count",
                ));
            }

            if meta.page_index != page_index as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "paged array pages are not contiguous",
                ));
            }
            if meta.start_key
                != (page_index as u64) * logical_items_per_page_u64
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "paged array start_key is invalid",
                ));
            }

            page_meta.push(meta);
        }

        let mut page_data = vec![0u8; total_page_bytes(&page_meta)?];
        input.read_exact(&mut page_data)?;

        let expected_len = u64::try_from(len).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "length exceeds u64")
        })?;
        if len > 0 && page_meta.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "paged array has no page metadata",
            ));
        }
        match page_meta.last() {
            Some(last_page) => {
                if last_page.end_key() != expected_len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "paged array length does not match page metadata",
                    ));
                }
            }
            None => {}
        }

        Ok(PagedArray {
            logical_items_per_page,
            len,
            page_meta,
            page_data,
            _phantom: std::marker::PhantomData,
        })
    }

    fn read_page_by_meta(&self, meta: PageMeta) -> &[u8]
    {
        let start = meta.byte_offset as usize;
        let end = start + meta.byte_len as usize;
        &self.page_data[start..end]
    }

    fn page_for_key(&self, key: u64) -> Option<usize>
    {
        if key >= self.len as u64 {
            return None;
        }
        if self.page_meta.is_empty() {
            return None;
        }

        let page = (key as usize) / self.logical_items_per_page;
        Some(page)
    }
}

fn total_page_bytes(page_meta: &[PageMeta]) -> io::Result<usize>
{
    page_meta.iter().try_fold(0usize, |total, meta| {
        total.checked_add(meta.byte_len as usize).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "paged array page bytes overflow",
            )
        })
    })
}

fn read_u32(input: &mut impl Read) -> io::Result<u32>
{
    let mut bytes = [0u8; size_of::<u32>()];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(input: &mut impl Read) -> io::Result<u64>
{
    let mut bytes = [0u8; size_of::<u64>()];
    input.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests
{
    use super::*;
    use crate::fixed_width::OffsetOnly;
    use std::io::Cursor;

    #[test]
    fn paged_array_builder_and_lookup()
    {
        let mut builder = PagedArrayBuilder::<OffsetOnly>::new(4);
        builder.extend([
            OffsetOnly::new(10),
            OffsetOnly::new(20),
            OffsetOnly::new(30),
            OffsetOnly::new(40),
            OffsetOnly::new(50),
            OffsetOnly::new(60),
            OffsetOnly::new(70),
        ]);

        let mut out = Cursor::new(Vec::new());
        let page_array = builder.finish(&mut out).unwrap();

        assert_eq!(page_array.page_count(), 2);
        assert_eq!(page_array.logical_items_per_page(), 4);
        assert_eq!(page_array.lookup(0), Some(OffsetOnly::new(10)));
        assert_eq!(page_array.lookup(4), Some(OffsetOnly::new(50)));
        assert_eq!(page_array.lookup(6), Some(OffsetOnly::new(70)));
        assert_eq!(page_array.lookup(7), None);

        let meta = page_array.page_meta(5).unwrap();
        assert_eq!(meta.page_index, 1);
        assert_eq!(meta.start_key, 4);
        let first_page = page_array.read_page_unchecked(5);
        assert_eq!(first_page.len(), 24);
    }

    #[test]
    fn page_payload_is_written()
    {
        let mut builder = PagedArrayBuilder::<OffsetOnly>::new(2);
        builder.extend([
            OffsetOnly::new(1),
            OffsetOnly::new(2),
            OffsetOnly::new(3),
        ]);

        let mut output = Vec::new();
        {
            let mut cursor = Cursor::new(&mut output);
            let page_array = builder.finish(&mut cursor).unwrap();
            assert_eq!(page_array.len(), 3);
            let first_page_len = 2 * OffsetOnly::BYTE_LEN;
            let second_page_len = 1 * OffsetOnly::BYTE_LEN;
            assert_eq!(page_array.read_page_unchecked(1).len(), first_page_len);
            assert_eq!(
                page_array.read_page_unchecked(2).len(),
                second_page_len
            );
            let expected = 3 * OffsetOnly::BYTE_LEN;
            assert_eq!(cursor.into_inner().len(), expected);
        }
        assert_eq!(output.len(), 3 * OffsetOnly::BYTE_LEN);
    }

    #[test]
    fn paged_array_disk_roundtrip()
    {
        let mut builder = PagedArrayBuilder::<OffsetOnly>::new(2);
        builder.extend([
            OffsetOnly::new(10),
            OffsetOnly::new(20),
            OffsetOnly::new(30),
            OffsetOnly::new(40),
        ]);

        let mut output = Vec::new();
        let mut cursor = Cursor::new(&mut output);
        let array_pos = builder.write_to_disk(&mut cursor).unwrap();
        let mut read_cursor = Cursor::new(output);
        let page_array =
            PagedArray::<OffsetOnly>::from_buffer(&mut read_cursor, array_pos)
                .unwrap();

        assert_eq!(page_array.len(), 4);
        assert_eq!(page_array.lookup(0), Some(OffsetOnly::new(10)));
        assert_eq!(page_array.lookup(1), Some(OffsetOnly::new(20)));
        assert_eq!(page_array.lookup(2), Some(OffsetOnly::new(30)));
        assert_eq!(page_array.lookup(3), Some(OffsetOnly::new(40)));
        assert_eq!(page_array.lookup(4), None);
    }
}
