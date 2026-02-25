use crate::fixed_width::FixedWidthValue;
use libcompression::{CompressionConfig, CompressionType};
use std::{
    io::{self, Read, Seek, SeekFrom, Write},
    mem::size_of,
};

const PAGED_ARRAY_MAGIC: u32 = 0x5041_4745;
const PAGED_ARRAY_VERSION: u32 = 2;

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
    page_compression: Option<CompressionConfig>,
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
            page_compression: None,
        }
    }

    pub fn with_page_compression(
        mut self,
        compression: CompressionConfig,
    ) -> Self
    {
        self.page_compression = Some(compression);
        self
    }

    pub fn with_page_zstd_compression(mut self, level: i8) -> Self
    {
        self.page_compression = Some(
            CompressionConfig::new()
                .with_compression_type(CompressionType::ZSTD)
                .with_compression_level(level),
        );
        self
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

            let payload = match &self.page_compression {
                Some(compression) => compression.compress(&encoded_page)?,
                None => encoded_page.clone(),
            };

            out.write_all(&payload)?;

            page_meta.push(PageMeta {
                page_index: page_index as u64,
                start_key: (page_index * self.logical_items_per_page) as u64,
                item_count: item_count as u32,
                byte_offset,
                byte_len: u32::try_from(payload.len()).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "encoded page length exceeds u32::MAX",
                    )
                })?,
            });

            byte_offset += u64::try_from(payload.len()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "encoded page length exceeds u64::MAX",
                )
            })?;
            page_data.extend_from_slice(&payload);
        }

        let len = self.values.len();

        Ok(PagedArray {
            logical_items_per_page: self.logical_items_per_page,
            len,
            page_meta,
            page_data,
            page_compression: self.page_compression.clone(),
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
    page_compression: Option<CompressionConfig>,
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

        match &self.page_compression {
            Some(config) => {
                out.write_all(&[1u8])?;
                out.write_all(&[compression_type_code(
                    config.compression_type,
                )])?;
                out.write_all(&config.compression_level.to_le_bytes())?;
            }
            None => {
                out.write_all(&[0u8])?;
            }
        }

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
        if !(version == 1 || version == PAGED_ARRAY_VERSION) {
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

        let page_compression = if version == PAGED_ARRAY_VERSION {
            match read_u8(input)? {
                0 => None,
                1 => Some(CompressionConfig {
                    compression_type: compression_type_from_code(read_u8(
                        input,
                    )?)?,
                    compression_level: read_i8(input)?,
                    compression_dict: None,
                }),
                marker => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                        "unsupported paged array compression marker: {marker}"
                    ),
                    ))
                }
            }
        } else {
            None
        };

        let logical_items_per_page_u64 = u64::try_from(logical_items_per_page)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "logical_items_per_page exceeds u64",
                )
            })?;

        let mut raw_page_meta = Vec::with_capacity(page_count);
        for page_index in 0..page_count {
            let meta = PageMeta::decode(input)?;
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

            raw_page_meta.push(meta);
        }

        let mut page_meta = Vec::with_capacity(raw_page_meta.len());
        let mut page_data = Vec::new();
        let mut page_offset = 0u64;

        for mut meta in raw_page_meta {
            let mut page_payload =
                vec![
                    0u8;
                    usize::try_from(meta.byte_len).map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "page byte length exceeds usize",
                        )
                    })?
                ];
            input.read_exact(&mut page_payload)?;

            let decoded_page = match &page_compression {
                Some(compression) => compression.decompress(&page_payload)?,
                None => page_payload,
            };

            let expected_len = usize::try_from(meta.item_count)
                .ok()
                .and_then(|item_count| item_count.checked_mul(T::BYTE_LEN))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "page item count overflow",
                    )
                })?;

            if decoded_page.len() != expected_len {
                eprintln!(
                    "page_id={} item_count={} expected_len={} decoded_len={}",
                    meta.page_index,
                    meta.item_count,
                    expected_len,
                    decoded_page.len()
                );
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "decompressed page payload length does not match item_count",
                ));
            }

            let decoded_len =
                u64::try_from(decoded_page.len()).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "decoded page length exceeds u64::MAX",
                    )
                })?;
            meta.byte_offset = page_offset;
            meta.byte_len =
                u32::try_from(decoded_page.len()).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "decoded page length exceeds u32::MAX",
                    )
                })?;
            page_offset = page_offset.saturating_add(decoded_len);
            page_data.extend_from_slice(&decoded_page);
            page_meta.push(meta);
        }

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
            page_compression,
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

fn compression_type_code(compression_type: CompressionType) -> u8
{
    match compression_type {
        CompressionType::ZSTD => 1,
        CompressionType::LZ4 => 2,
        CompressionType::SNAPPY => 3,
        CompressionType::GZIP => 4,
        CompressionType::NONE => 5,
        CompressionType::XZ => 6,
        CompressionType::BROTLI => 7,
        CompressionType::BZIP2 => 8,
        _ => 0,
    }
}

fn compression_type_from_code(code: u8) -> io::Result<CompressionType>
{
    match code {
        1 => Ok(CompressionType::ZSTD),
        2 => Ok(CompressionType::LZ4),
        3 => Ok(CompressionType::SNAPPY),
        4 => Ok(CompressionType::GZIP),
        5 => Ok(CompressionType::NONE),
        6 => Ok(CompressionType::XZ),
        7 => Ok(CompressionType::BROTLI),
        8 => Ok(CompressionType::BZIP2),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported paged array compression type",
        )),
    }
}

fn read_u8(input: &mut impl Read) -> io::Result<u8>
{
    let mut bytes = [0u8; size_of::<u8>()];
    input.read_exact(&mut bytes)?;
    Ok(bytes[0])
}

fn read_i8(input: &mut impl Read) -> io::Result<i8>
{
    let mut bytes = [0u8; size_of::<i8>()];
    input.read_exact(&mut bytes)?;
    Ok(i8::from_le_bytes(bytes))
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

    #[test]
    fn paged_array_disk_roundtrip_with_page_compression()
    {
        let mut builder = PagedArrayBuilder::<OffsetOnly>::new(2)
            .with_page_compression(
                CompressionConfig::new()
                    .with_compression_type(CompressionType::LZ4)
                    .with_compression_level(0),
            );
        builder.extend([
            OffsetOnly::new(10),
            OffsetOnly::new(20),
            OffsetOnly::new(30),
            OffsetOnly::new(40),
            OffsetOnly::new(50),
        ]);

        let mut output = Vec::new();
        let mut cursor = Cursor::new(&mut output);
        let array_pos = builder.write_to_disk(&mut cursor).unwrap();
        let mut read_cursor = Cursor::new(output);
        let page_array =
            PagedArray::<OffsetOnly>::from_buffer(&mut read_cursor, array_pos)
                .unwrap();

        assert_eq!(page_array.len(), 5);
        assert_eq!(page_array.lookup(0), Some(OffsetOnly::new(10)));
        assert_eq!(page_array.lookup(1), Some(OffsetOnly::new(20)));
        assert_eq!(page_array.lookup(2), Some(OffsetOnly::new(30)));
        assert_eq!(page_array.lookup(3), Some(OffsetOnly::new(40)));
        assert_eq!(page_array.lookup(4), Some(OffsetOnly::new(50)));
        assert_eq!(page_array.lookup(5), None);
    }

    #[test]
    fn paged_array_reads_legacy_v1()
    {
        let mut bytes = Vec::new();

        let append_offset_only = |buffer: &mut Vec<u8>, value: u64| {
            let mut item = [0u8; OffsetOnly::BYTE_LEN];
            OffsetOnly::new(value).write_to_le(&mut item);
            buffer.extend_from_slice(&item);
        };

        bytes.extend_from_slice(&PAGED_ARRAY_MAGIC.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&2u64.to_le_bytes());
        bytes.extend_from_slice(&3u64.to_le_bytes());
        bytes.extend_from_slice(&2u64.to_le_bytes());

        let mut page0 = Vec::new();
        append_offset_only(&mut page0, 10);
        append_offset_only(&mut page0, 20);
        let mut page1 = Vec::new();
        append_offset_only(&mut page1, 30);

        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(
            &(u32::try_from(page0.len()).unwrap()).to_le_bytes(),
        );

        bytes.extend_from_slice(&1u64.to_le_bytes());
        bytes.extend_from_slice(&2u64.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&(16u64).to_le_bytes());
        bytes.extend_from_slice(
            &(u32::try_from(page1.len()).unwrap()).to_le_bytes(),
        );

        bytes.extend_from_slice(&page0);
        bytes.extend_from_slice(&page1);

        let mut read_cursor = Cursor::new(bytes);
        let array =
            PagedArray::<OffsetOnly>::from_buffer(&mut read_cursor, 0).unwrap();

        assert_eq!(array.len(), 3);
        assert_eq!(array.lookup(0), Some(OffsetOnly::new(10)));
        assert_eq!(array.lookup(1), Some(OffsetOnly::new(20)));
        assert_eq!(array.lookup(2), Some(OffsetOnly::new(30)));
        assert_eq!(array.lookup(3), None);
    }
}
