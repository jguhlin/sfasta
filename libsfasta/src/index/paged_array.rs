use crate::{
    index::{
        compression::{
            CompressionConfig, CompressionTransform, CompressionType,
        },
        fixed_width::FixedWidthValue,
    },
    libcompression::compression::legacy,
};
use std::io::{self, Read, Seek, SeekFrom, Write};

const PAGED_ARRAY_MAGIC: u32 = 0x5041_4745;
const PAGE_META_BYTES: usize = 8 + 8 + 4 + 8 + 4;

struct PageArrayHeader
{
    logical_items_per_page: usize,
    len: usize,
    page_count: usize,
    compression: Option<CompressionConfig>,
}

impl PageArrayHeader
{
    fn read(input: &mut impl Read) -> io::Result<Self>
    {
        let mut header = [0; 4 + 8 + 8 + 8 + 1];
        input.read_exact(&mut header)?;
        if u32::from_le_bytes(header[..4].try_into().unwrap())
            != PAGED_ARRAY_MAGIC
        {
            return Err(invalid_array("invalid paged array magic"));
        }
        let read_size = |bytes: &[u8]| {
            usize::try_from(u64::from_le_bytes(bytes.try_into().unwrap()))
                .map_err(|_| invalid_array("paged array size exceeds usize"))
        };
        let logical_items_per_page = read_size(&header[4..12])?;
        let len = read_size(&header[12..20])?;
        let page_count = read_size(&header[20..28])?;
        if logical_items_per_page == 0
            || page_count != len.div_ceil(logical_items_per_page)
        {
            return Err(invalid_array(
                "invalid paged array page size or count",
            ));
        }

        let compression = match header[28] {
            0 => None,
            1 => {
                let mut codec = [0; 2];
                input.read_exact(&mut codec)?;
                Some(CompressionConfig {
                    compression_type: CompressionType::from_code(codec[0])?,
                    compression_level: i8::from_le_bytes([codec[1]]),
                    pre_compression_transform: CompressionTransform::None,
                    compression_dict: None,
                })
            }
            _ => {
                return Err(invalid_array(
                    "invalid paged array compression marker",
                ));
            }
        };
        Ok(Self {
            logical_items_per_page,
            len,
            page_count,
            compression,
        })
    }
}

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
        let mut row = [0; PAGE_META_BYTES];
        input.read_exact(&mut row)?;
        Ok(Self {
            page_index: u64::from_le_bytes(row[..8].try_into().unwrap()),
            start_key: u64::from_le_bytes(row[8..16].try_into().unwrap()),
            item_count: u32::from_le_bytes(row[16..20].try_into().unwrap()),
            byte_offset: u64::from_le_bytes(row[20..28].try_into().unwrap()),
            byte_len: u32::from_le_bytes(row[28..32].try_into().unwrap()),
        })
    }
}

#[derive(Debug)]
/// Builder for dense ordinal-addressed paged arrays.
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
    /// Creates an empty builder with the given logical page size.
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

    /// Enables page-level compression.
    pub fn with_page_compression(
        mut self,
        compression: CompressionConfig,
    ) -> Self
    {
        self.page_compression = Some(compression);
        self
    }

    /// Enables zstd page compression with the given level.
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

    /// Builds the packed array and writes page payload bytes to
    /// `out`.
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

    /// Serializes the paged array and returns its start offset.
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
/// Dense ordinal-addressed array stored as compressed fixed-width
/// pages.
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
    const HEADER_LEN_NO_COMPRESSION: u64 = 4 + 8 + 8 + 8 + 1;
    const HEADER_LEN_WITH_COMPRESSION: u64 =
        Self::HEADER_LEN_NO_COMPRESSION + 1 + 1;
    const PAGE_META_ENCODED_LEN: u64 = PAGE_META_BYTES as u64;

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

    pub fn encoded_header_len(&self) -> u64
    {
        if self.page_compression.is_some() {
            Self::HEADER_LEN_WITH_COMPRESSION
        } else {
            Self::HEADER_LEN_NO_COMPRESSION
        }
    }

    pub fn encoded_page_meta_len(&self) -> u64
    {
        u64::try_from(self.page_meta.len()).unwrap_or(u64::MAX)
            * Self::PAGE_META_ENCODED_LEN
    }

    pub fn encoded_page_bytes_len(&self) -> u64
    {
        self.page_meta
            .iter()
            .map(|meta| u64::from(meta.byte_len))
            .sum()
    }

    pub fn encoded_total_len(&self) -> u64
    {
        self.encoded_header_len()
            .saturating_add(self.encoded_page_meta_len())
            .saturating_add(self.encoded_page_bytes_len())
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

    /// Returns the decoded page bytes for the page covering `key`.
    pub fn read_page_unchecked(&self, key: u64) -> &[u8]
    {
        let page = self.page_meta(key).expect("key must be in bounds");
        self.read_page_by_meta(page)
    }

    /// Serializes the array to a seekable writer and returns the
    /// start offset.
    pub fn write_to_buffer<W>(&self, out: &mut W) -> io::Result<u64>
    where
        W: Write + Seek,
    {
        let start_pos = out.stream_position()?;
        out.write_all(&PAGED_ARRAY_MAGIC.to_le_bytes())?;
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
                out.write_all(&[config.compression_type.code()])?;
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

    /// Loads a paged array from a seekable reader.
    pub fn from_buffer<R>(input: &mut R, pos: u64) -> io::Result<Self>
    where
        R: Read + Seek,
    {
        input.seek(SeekFrom::Start(pos))?;
        let header = PageArrayHeader::read(input)?;
        let (mut page_meta, encoded_len) =
            read_page_directory::<T>(input, &header)?;
        let page_data = match &header.compression {
            Some(codec) => {
                decode_page_payloads::<T>(input, codec, &mut page_meta)?
            }
            None => {
                let mut bytes = Vec::new();
                read_payload(input, encoded_len, &mut bytes)?;
                bytes
            }
        };

        Ok(Self {
            logical_items_per_page: header.logical_items_per_page,
            len: header.len,
            page_meta,
            page_data,
            page_compression: header.compression,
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

fn read_page_directory<T: FixedWidthValue>(
    input: &mut impl Read,
    header: &PageArrayHeader,
) -> io::Result<(Vec<PageMeta>, u64)>
{
    let mut pages = Vec::<PageMeta>::new();
    let mut start_key = 0;
    let mut encoded_len = 0u64;
    for index in 0..header.page_count {
        let row = PageMeta::decode(input)?;
        let count = (header.len - start_key).min(header.logical_items_per_page);
        if row.page_index != index as u64
            || row.start_key != start_key as u64
            || row.item_count as usize != count
            || row.byte_offset != encoded_len
        {
            return Err(invalid_array(
                "inconsistent paged array directory row",
            ));
        }
        let decoded_len = page_bytes::<T>(row.item_count)?;
        if header.compression.is_none() && decoded_len != row.byte_len {
            return Err(invalid_array("invalid raw page payload length"));
        }
        encoded_len = encoded_len
            .checked_add(u64::from(row.byte_len))
            .ok_or_else(|| {
                invalid_array("paged array payload size overflow")
            })?;
        start_key += count;
        pages
            .try_reserve(1)
            .map_err(|e| io::Error::new(io::ErrorKind::OutOfMemory, e))?;
        pages.push(row);
    }
    Ok((pages, encoded_len))
}

fn decode_page_payloads<T: FixedWidthValue>(
    input: &mut impl Read,
    codec: &CompressionConfig,
    metadata: &mut [PageMeta],
) -> io::Result<Vec<u8>>
{
    let mut compressed = Vec::new();
    let mut decoded = Vec::new();
    let mut data = Vec::new();
    for row in metadata {
        compressed.clear();
        read_payload(input, u64::from(row.byte_len), &mut compressed)?;
        let expected = page_bytes::<T>(row.item_count)?;
        legacy::decompress_fixed_width_into(
            codec,
            &compressed,
            expected as usize,
            &mut decoded,
        )?;
        row.byte_offset = data.len() as u64;
        row.byte_len = expected;
        data.try_reserve(decoded.len())
            .map_err(|e| io::Error::new(io::ErrorKind::OutOfMemory, e))?;
        data.extend_from_slice(&decoded);
    }
    Ok(data)
}

fn page_bytes<T: FixedWidthValue>(count: u32) -> io::Result<u32>
{
    (count as usize)
        .checked_mul(T::BYTE_LEN)
        .and_then(|size| u32::try_from(size).ok())
        .ok_or_else(|| invalid_array("decoded page length exceeds its bounds"))
}

fn read_payload(
    input: &mut impl Read,
    len: u64,
    out: &mut Vec<u8>,
) -> io::Result<()>
{
    // Read small payloads directly while bounding any allocation made
    // before the reader has supplied their bytes.
    if len <= 8192 {
        let additional = len as usize;
        let start = out.len();
        out.try_reserve(additional)
            .map_err(|e| io::Error::new(io::ErrorKind::OutOfMemory, e))?;
        out.resize(start + additional, 0);
        return input.read_exact(&mut out[start..]);
    }

    let mut limited = input.take(len);
    limited.read_to_end(out)?;
    if limited.limit() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated paged array payload",
        ));
    }
    Ok(())
}

fn invalid_array(message: &'static str) -> io::Error
{
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests
{
    use super::{super::fixed_width::OffsetOnly, *};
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

    fn serialized_offsets(count: u64) -> Vec<u8>
    {
        let mut builder = PagedArrayBuilder::new(2);
        builder.extend((0..count).map(OffsetOnly::new));
        let mut output = Cursor::new(Vec::new());
        builder.write_to_disk(&mut output).unwrap();
        output.into_inner()
    }

    #[test]
    fn paged_array_empty_header_and_partial_payload()
    {
        let bytes = serialized_offsets(0);
        let empty =
            PagedArray::<OffsetOnly>::from_buffer(&mut Cursor::new(&bytes), 0)
                .unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.page_count(), 0);

        let bytes = serialized_offsets(3);
        let truncated_at = [12, 29 + PAGE_META_BYTES + 5, bytes.len() - 1];
        for offset in truncated_at {
            let error = PagedArray::<OffsetOnly>::from_buffer(
                &mut Cursor::new(&bytes[..offset]),
                0,
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        }
    }

    #[test]
    fn paged_array_rejects_inconsistent_metadata()
    {
        let original = serialized_offsets(3);
        for offset in [4, 20, 29, 29 + 8, 29 + 16, 29 + 20, 29 + 28] {
            let mut bytes = original.clone();
            bytes[offset] ^= if offset == 4 { 2 } else { 1 };
            let error = PagedArray::<OffsetOnly>::from_buffer(
                &mut Cursor::new(bytes),
                0,
            )
            .unwrap_err();
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidData,
                "offset {offset}"
            );
        }
    }

    #[test]
    fn paged_array_reads_standard_zstd_and_rejects_wrong_decoded_length()
    {
        let mut builder =
            PagedArrayBuilder::new(2).with_page_zstd_compression(1);
        builder.extend([OffsetOnly::new(7), OffsetOnly::new(11)]);
        let mut output = Cursor::new(Vec::new());
        builder.write_to_disk(&mut output).unwrap();
        let magicless = output.into_inner();
        let mut plain = 7u64.to_le_bytes().to_vec();
        plain.extend_from_slice(&11u64.to_le_bytes());

        let body_start = 31 + PAGE_META_BYTES;
        let make_standard = |payload: &[u8]| {
            let compressed = zstd::bulk::compress(payload, 1).unwrap();
            let mut bytes = magicless[..body_start].to_vec();
            bytes[body_start - 4..]
                .copy_from_slice(&(compressed.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&compressed);
            bytes
        };
        for bytes in [magicless.clone(), make_standard(&plain)] {
            let mut input = Cursor::new(bytes);
            let expected_position = input.get_ref().len() as u64;
            input.get_mut().extend_from_slice(b"next section");
            let read =
                PagedArray::<OffsetOnly>::from_buffer(&mut input, 0).unwrap();
            assert_eq!(read.lookup(1), Some(OffsetOnly::new(11)));
            assert_eq!(input.position(), expected_position);
        }

        for payload in [&plain[..8], &[0; 24][..]] {
            assert!(
                PagedArray::<OffsetOnly>::from_buffer(
                    &mut Cursor::new(make_standard(payload)),
                    0,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn paged_array_reads_v2_bytes()
    {
        let mut bytes = Vec::new();

        let append_offset_only = |buffer: &mut Vec<u8>, value: u64| {
            let mut item = [0u8; OffsetOnly::BYTE_LEN];
            OffsetOnly::new(value).write_to_le(&mut item);
            buffer.extend_from_slice(&item);
        };

        bytes.extend_from_slice(&PAGED_ARRAY_MAGIC.to_le_bytes());
        bytes.extend_from_slice(&2u64.to_le_bytes());
        bytes.extend_from_slice(&3u64.to_le_bytes());
        bytes.extend_from_slice(&2u64.to_le_bytes());
        bytes.push(0u8);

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
