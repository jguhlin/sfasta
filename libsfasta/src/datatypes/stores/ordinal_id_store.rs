use crate::libcompression::compression::legacy;
use std::io::{BufRead, Read, Seek, SeekFrom, Write};

use simdutf8::basic::from_utf8;

use crate::libcompression::{
    CompressionConfig, CompressionTransform, CompressionType,
};

const ORDINAL_ID_STORE_MAGIC: u32 = 0x5349_444f; // "SIDO"
const ORDINAL_ID_PAGE_MAGIC: u32 = 0x5349_4450; // "SIDP"
const LENGTH_PREFIX_BYTES: usize = 8;
const COMPRESSION_METADATA_BYTES: usize = 6;
const PAGE_DIR_HEADER_BYTES: usize = 16;
const PAGE_DIR_ENTRY_BYTES: usize = 20;
const PAGE_HEADER_BYTES: usize = 16;
const DEFAULT_PAGE_TARGET_RECORDS: usize = 256;
const DEFAULT_RESTART_INTERVAL: usize = 16;

type DecodedOrdinalIdPage<'a> = (u32, &'a [u8], &'a [(u32, u32)]);
type DecodedOrdinalIdPageOwned = (Vec<u8>, Vec<(u32, u32)>);

#[derive(Debug, Clone)]
struct OrdinalIdPageMeta
{
    first_ordinal: u32,
    record_count: u32,
    page_offset: u64,
    page_len: u32,
}

#[derive(Debug, Clone)]
/// Builder for the paged ordinal-to-ID string store.
pub struct OrdinalIdStoreBuilder
{
    page_data: Vec<u8>,
    pages: Vec<OrdinalIdPageMeta>,
    current_page_records: Vec<Vec<u8>>,
    compression: CompressionConfig,
    page_target_records: usize,
    restart_interval: usize,
    count: usize,
    location: u64,
}

impl Default for OrdinalIdStoreBuilder
{
    fn default() -> Self
    {
        Self {
            page_data: Vec::new(),
            pages: Vec::new(),
            current_page_records: Vec::new(),
            compression: CompressionConfig {
                compression_type: CompressionType::ZSTD,
                compression_level: 6,
                pre_compression_transform: CompressionTransform::None,
                compression_dict: None,
            },
            page_target_records: DEFAULT_PAGE_TARGET_RECORDS,
            restart_interval: DEFAULT_RESTART_INTERVAL,
            count: 0,
            location: 0,
        }
    }
}

impl OrdinalIdStoreBuilder
{
    /// Creates an empty builder.
    pub fn new() -> Self
    {
        Self::default()
    }

    /// Sets the page compression config.
    pub fn with_compression(mut self, compression: CompressionConfig) -> Self
    {
        self.compression = compression;
        self
    }

    /// Sets the target record count for each page.
    pub fn with_page_target_records(
        mut self,
        page_target_records: usize,
    ) -> Self
    {
        self.page_target_records = page_target_records.max(1);
        self
    }

    /// Sets the restart spacing used inside each page.
    pub fn with_restart_interval(mut self, restart_interval: usize) -> Self
    {
        self.restart_interval = restart_interval.max(1);
        self
    }

    /// Appends one identifier and returns its assigned ordinal.
    pub fn add_bytes(&mut self, input: &[u8]) -> u32
    {
        self.current_page_records.push(input.to_vec());
        self.count += 1;
        if self.current_page_records.len() >= self.page_target_records {
            self.flush_page().expect("Unable to flush ordinal id page");
        }
        (self.count - 1) as u32
    }

    pub fn count(&self) -> usize
    {
        self.count
    }

    fn flush_page(&mut self) -> Result<(), &'static str>
    {
        if self.current_page_records.is_empty() {
            return Ok(());
        }

        let page = encode_page(
            &self.current_page_records,
            &self.compression,
            self.restart_interval as u32,
        )?;
        let page_offset = u64::try_from(self.page_data.len())
            .map_err(|_| "page data too large")?;
        let page_len =
            u32::try_from(page.len()).map_err(|_| "page too large")?;
        let first_ordinal = u32::try_from(
            self.count.saturating_sub(self.current_page_records.len()),
        )
        .map_err(|_| "too many ids")?;
        let record_count = u32::try_from(self.current_page_records.len())
            .map_err(|_| "too many ids in page")?;

        self.page_data.extend_from_slice(&page);
        self.pages.push(OrdinalIdPageMeta {
            first_ordinal,
            record_count,
            page_offset,
            page_len,
        });
        self.current_page_records.clear();
        Ok(())
    }

    /// Serializes the store to a seekable writer and returns the
    /// start offset.
    pub fn write_to_buffer<W>(
        mut self,
        out: &mut W,
    ) -> Result<u64, &'static str>
    where
        W: Write + Seek,
    {
        self.location = out
            .stream_position()
            .map_err(|_| "Unable to get position")?;
        self.flush_page()?;

        let page_dir_len =
            PAGE_DIR_HEADER_BYTES + (self.pages.len() * PAGE_DIR_ENTRY_BYTES);
        let total_payload_len =
            u64::try_from(COMPRESSION_METADATA_BYTES + page_dir_len)
                .unwrap()
                .saturating_add(u64::try_from(self.page_data.len()).unwrap());

        out.write_all(&total_payload_len.to_le_bytes())
            .map_err(|_| "Unable to write ordinal id length")?;
        out.write_all(&ORDINAL_ID_STORE_MAGIC.to_le_bytes())
            .map_err(|_| "Unable to write ordinal id magic")?;
        out.write_all(&[self.compression.compression_type.code()])
            .map_err(|_| "Unable to write ordinal id compression type")?;
        out.write_all(&[self.compression.compression_level.to_le_bytes()[0]])
            .map_err(|_| "Unable to write ordinal id compression level")?;
        out.write_all(
            &u32::try_from(self.pages.len())
                .map_err(|_| "Too many id pages")?
                .to_le_bytes(),
        )
        .map_err(|_| "Unable to write id page count")?;
        out.write_all(
            &u32::try_from(self.count)
                .map_err(|_| "Too many ids")?
                .to_le_bytes(),
        )
        .map_err(|_| "Unable to write id count")?;
        out.write_all(&(self.page_target_records as u32).to_le_bytes())
            .map_err(|_| "Unable to write id page target")?;
        out.write_all(&(self.restart_interval as u32).to_le_bytes())
            .map_err(|_| "Unable to write id restart interval")?;

        for page in &self.pages {
            out.write_all(&page.first_ordinal.to_le_bytes())
                .map_err(|_| "Unable to write id page first ordinal")?;
            out.write_all(&page.record_count.to_le_bytes())
                .map_err(|_| "Unable to write id page record count")?;
            out.write_all(&page.page_offset.to_le_bytes())
                .map_err(|_| "Unable to write id page offset")?;
            out.write_all(&page.page_len.to_le_bytes())
                .map_err(|_| "Unable to write id page len")?;
        }

        out.write_all(&self.page_data)
            .map_err(|_| "Unable to write ordinal id pages")?;
        Ok(self.location)
    }
}

/// Reader for the paged ordinal-to-ID string store.
pub struct OrdinalIdStore
{
    pages: Vec<OrdinalIdPageMeta>,
    page_data_start: u64,
    page_data_len: u64,
    page_target_records: usize,
    restart_interval: usize,
    compression: CompressionConfig,
    location: u64,
    count: usize,
    cached_page_index: Option<usize>,
    cached_page_bytes: Vec<u8>,
    cached_page_ranges: Vec<(u32, u32)>,
}

impl OrdinalIdStore
{
    /// Loads an `OrdinalIdStore` from a seekable reader.
    pub fn from_buffer<R>(pos: u64, input: &mut R) -> Result<Self, String>
    where
        R: Read + Seek + BufRead,
    {
        input
            .seek(SeekFrom::Start(pos))
            .map_err(|e| e.to_string())?;
        let mut length = [0u8; LENGTH_PREFIX_BYTES];
        input.read_exact(&mut length).map_err(|e| e.to_string())?;
        let payload_len = u64::from_le_bytes(length);

        let magic = read_u32_le(input).map_err(|e| e.to_string())?;
        if magic != ORDINAL_ID_STORE_MAGIC {
            return Err("Invalid ordinal id store magic".to_string());
        }
        let compression = CompressionConfig {
            compression_type: CompressionType::from_code(
                read_u8(input).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?,
            compression_level: i8::from_le_bytes([
                read_u8(input).map_err(|e| e.to_string())?
            ]),
            pre_compression_transform: CompressionTransform::None,
            compression_dict: None,
        };
        let page_count = read_u32_le(input).map_err(|e| e.to_string())?;
        let count = read_u32_le(input).map_err(|e| e.to_string())?;
        let page_target_records =
            read_u32_le(input).map_err(|e| e.to_string())? as usize;
        let restart_interval =
            read_u32_le(input).map_err(|e| e.to_string())? as usize;

        let mut pages = Vec::with_capacity(page_count as usize);
        for _ in 0..page_count {
            pages.push(OrdinalIdPageMeta {
                first_ordinal: read_u32_le(input).map_err(|e| e.to_string())?,
                record_count: read_u32_le(input).map_err(|e| e.to_string())?,
                page_offset: read_u64_le(input).map_err(|e| e.to_string())?,
                page_len: read_u32_le(input).map_err(|e| e.to_string())?,
            });
        }

        let page_dir_len = u64::try_from(PAGE_DIR_HEADER_BYTES).unwrap()
            + (u64::from(page_count)
                * u64::try_from(PAGE_DIR_ENTRY_BYTES).unwrap());
        let page_data_start = pos
            .saturating_add(u64::try_from(LENGTH_PREFIX_BYTES).unwrap())
            .saturating_add(
                u64::try_from(COMPRESSION_METADATA_BYTES)
                    .unwrap()
                    .saturating_add(page_dir_len),
            );
        let page_data_len = payload_len.saturating_sub(
            u64::try_from(COMPRESSION_METADATA_BYTES)
                .unwrap()
                .saturating_add(page_dir_len),
        );

        Ok(Self {
            pages,
            page_data_start,
            page_data_len,
            page_target_records: page_target_records.max(1),
            restart_interval: restart_interval.max(1),
            compression,
            location: pos,
            count: count as usize,
            cached_page_index: None,
            cached_page_bytes: Vec::new(),
            cached_page_ranges: Vec::new(),
        })
    }

    fn page_index_for_ordinal(
        &self,
        ordinal: u32,
    ) -> Result<usize, &'static str>
    {
        let page_index = self.pages.partition_point(|page| {
            page.first_ordinal.saturating_add(page.record_count) <= ordinal
        });
        let page = self
            .pages
            .get(page_index)
            .ok_or("Ordinal id out of bounds")?;
        let start = page.first_ordinal;
        let end = start.saturating_add(page.record_count);
        if ordinal < start || ordinal >= end {
            return Err("Ordinal id out of bounds");
        }
        Ok(page_index)
    }

    fn ensure_page_cached<R>(
        &mut self,
        input: &mut R,
        page_index: usize,
    ) -> Result<(), &'static str>
    where
        R: Read + Seek,
    {
        if self.cached_page_index == Some(page_index) {
            return Ok(());
        }
        let page = self
            .pages
            .get(page_index)
            .ok_or("Ordinal id out of bounds")?;
        let mut page_bytes = vec![0u8; page.page_len as usize];
        input
            .seek(SeekFrom::Start(self.page_data_start + page.page_offset))
            .map_err(|_| "Unable to seek ordinal id page")?;
        input
            .read_exact(&mut page_bytes)
            .map_err(|_| "Unable to read ordinal id page")?;
        let (decoded, ranges) = decode_page(&page_bytes, &self.compression)
            .map_err(|_| "Unable to decode ordinal id page")?;
        self.cached_page_bytes = decoded;
        self.cached_page_ranges = ranges;
        self.cached_page_index = Some(page_index);
        Ok(())
    }

    pub fn page_records_from_ordinal<R>(
        &mut self,
        input: &mut R,
        ordinal: u32,
    ) -> Result<DecodedOrdinalIdPage<'_>, &'static str>
    where
        R: Read + Seek,
    {
        let page_index = self.page_index_for_ordinal(ordinal)?;
        self.ensure_page_cached(input, page_index)?;
        Ok((
            self.pages[page_index].first_ordinal,
            &self.cached_page_bytes,
            &self.cached_page_ranges,
        ))
    }

    /// Returns the ID string for one ordinal.
    pub fn get_by_ordinal<R>(
        &mut self,
        input: &mut R,
        ordinal: u32,
    ) -> Result<String, &'static str>
    where
        R: Read + Seek,
    {
        let page_index = self.page_index_for_ordinal(ordinal)?;
        let page = &self.pages[page_index];
        let idx = usize::try_from(ordinal.saturating_sub(page.first_ordinal))
            .map_err(|_| "Ordinal page index overflow")?;
        self.ensure_page_cached(input, page_index)?;

        let &(start, len) = self
            .cached_page_ranges
            .get(idx)
            .ok_or("Missing ordinal id")?;
        let start = start as usize;
        let end = start + len as usize;
        let value = &self.cached_page_bytes[start..end];
        Ok(from_utf8(value)
            .map_err(|_| "Invalid UTF-8 in ordinal id")?
            .to_string())
    }

    pub fn append_by_ordinal<R>(
        &mut self,
        input: &mut R,
        ordinal: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), &'static str>
    where
        R: Read + Seek,
    {
        let page_index = self.page_index_for_ordinal(ordinal)?;
        let page = &self.pages[page_index];
        let idx = usize::try_from(ordinal.saturating_sub(page.first_ordinal))
            .map_err(|_| "Ordinal page index overflow")?;
        self.ensure_page_cached(input, page_index)?;

        let &(start, len) = self
            .cached_page_ranges
            .get(idx)
            .ok_or("Missing ordinal id")?;
        let start = start as usize;
        let end = start + len as usize;
        let value = &self.cached_page_bytes[start..end];
        out.extend_from_slice(value);
        Ok(())
    }

    pub fn encoded_total_len(&self) -> u64
    {
        (LENGTH_PREFIX_BYTES as u64)
            .saturating_add(COMPRESSION_METADATA_BYTES as u64)
            .saturating_add(PAGE_DIR_HEADER_BYTES as u64)
            .saturating_add(
                u64::try_from(self.pages.len()).unwrap()
                    * u64::try_from(PAGE_DIR_ENTRY_BYTES).unwrap(),
            )
            .saturating_add(self.page_data_len)
    }

    pub fn page_count(&self) -> usize
    {
        self.pages.len()
    }

    pub fn page_target_records(&self) -> usize
    {
        self.page_target_records
    }

    pub fn restart_interval(&self) -> usize
    {
        self.restart_interval
    }

    pub fn count(&self) -> usize
    {
        self.count
    }

    pub fn location(&self) -> u64
    {
        self.location
    }
}

fn encode_page(
    records: &[Vec<u8>],
    compression: &CompressionConfig,
    restart_interval: u32,
) -> Result<Vec<u8>, &'static str>
{
    let mut raw = Vec::new();
    raw.extend_from_slice(&ORDINAL_ID_PAGE_MAGIC.to_le_bytes());
    raw.extend_from_slice(
        &u32::try_from(records.len())
            .map_err(|_| "Too many id records in page")?
            .to_le_bytes(),
    );
    raw.extend_from_slice(&restart_interval.to_le_bytes());
    raw.extend_from_slice(
        &u32::try_from(records.len().div_ceil(restart_interval as usize))
            .map_err(|_| "Too many id restarts")?
            .to_le_bytes(),
    );

    let mut restart_meta = Vec::new();
    let mut encoded_records = Vec::new();
    let mut last = Vec::<u8>::new();
    let mut current_offset = 0u32;
    for (idx, record) in records.iter().enumerate() {
        let restart = idx % restart_interval as usize == 0;
        if restart {
            restart_meta.extend_from_slice(&(idx as u32).to_le_bytes());
            restart_meta.extend_from_slice(&current_offset.to_le_bytes());
            last.clear();
        }

        let prefix = if restart {
            0
        } else {
            common_prefix_len(&last, record)
        };
        let suffix = &record[prefix..];
        encoded_records.extend_from_slice(
            &u16::try_from(prefix)
                .map_err(|_| "id prefix too long")?
                .to_le_bytes(),
        );
        encoded_records.extend_from_slice(
            &u16::try_from(suffix.len())
                .map_err(|_| "id suffix too long")?
                .to_le_bytes(),
        );
        encoded_records.extend_from_slice(suffix);
        current_offset = u32::try_from(encoded_records.len())
            .map_err(|_| "id page too large")?;
        last = record.clone();
    }

    raw.extend_from_slice(&restart_meta);
    raw.extend_from_slice(&encoded_records);

    let compressed = compression
        .compress(&raw)
        .map_err(|_| "Unable to compress ordinal id page")?;
    let mut out = Vec::with_capacity(4 + compressed.len());
    out.extend_from_slice(
        &u32::try_from(compressed.len())
            .map_err(|_| "ordinal id compressed page too large")?
            .to_le_bytes(),
    );
    out.extend_from_slice(&compressed);
    Ok(out)
}

fn decode_page(
    page_bytes: &[u8],
    compression: &CompressionConfig,
) -> Result<DecodedOrdinalIdPageOwned, &'static str>
{
    if page_bytes.len() < 4 {
        return Err("ordinal id page too small");
    }
    let compressed_len = decode_u32_le(page_bytes, 0) as usize;
    if page_bytes.len() != compressed_len + 4 {
        return Err("ordinal id page length mismatch");
    }
    let raw = legacy::decompress(compression, &page_bytes[4..])
        .map_err(|_| "Unable to decompress ordinal id page")?;
    if raw.len() < PAGE_HEADER_BYTES {
        return Err("ordinal id page header too small");
    }
    if decode_u32_le(&raw, 0) != ORDINAL_ID_PAGE_MAGIC {
        return Err("invalid ordinal id page magic");
    }
    let record_count = decode_u32_le(&raw, 4) as usize;
    let restart_interval = decode_u32_le(&raw, 8).max(1) as usize;
    let restart_count = decode_u32_le(&raw, 12) as usize;
    let restart_meta_len = restart_count * 8;
    let records_start = PAGE_HEADER_BYTES + restart_meta_len;
    if raw.len() < records_start {
        return Err("ordinal id page truncated");
    }

    let mut decoded = Vec::new();
    let mut ranges = Vec::with_capacity(record_count);
    let mut cursor = records_start;
    let mut last = Vec::<u8>::new();
    for idx in 0..record_count {
        if idx % restart_interval == 0 {
            last.clear();
        }
        if cursor + 4 > raw.len() {
            return Err("ordinal id record header truncated");
        }
        let prefix = decode_u16_le(&raw, cursor) as usize;
        cursor += 2;
        let suffix_len = decode_u16_le(&raw, cursor) as usize;
        cursor += 2;
        if cursor + suffix_len > raw.len() {
            return Err("ordinal id record truncated");
        }
        let decoded_start = u32::try_from(decoded.len())
            .map_err(|_| "ordinal id page too large")?;
        decoded.extend_from_slice(&last[..prefix]);
        decoded.extend_from_slice(&raw[cursor..cursor + suffix_len]);
        let decoded_len = u32::try_from(decoded.len())
            .map_err(|_| "ordinal id page too large")?
            .saturating_sub(decoded_start);
        cursor += suffix_len;
        last.clear();
        last.extend_from_slice(
            &decoded[decoded_start as usize
                ..(decoded_start + decoded_len) as usize],
        );
        ranges.push((decoded_start, decoded_len));
    }
    Ok((decoded, ranges))
}

fn common_prefix_len(left: &[u8], right: &[u8]) -> usize
{
    left.iter()
        .zip(right.iter())
        .take_while(|(a, b)| a == b)
        .count()
}

fn read_u8<R: Read>(input: &mut R) -> std::io::Result<u8>
{
    let mut value = [0u8; 1];
    input.read_exact(&mut value)?;
    Ok(value[0])
}

fn read_u32_le<R: Read>(input: &mut R) -> std::io::Result<u32>
{
    let mut value = [0u8; 4];
    input.read_exact(&mut value)?;
    Ok(u32::from_le_bytes(value))
}

fn read_u64_le<R: Read>(input: &mut R) -> std::io::Result<u64>
{
    let mut value = [0u8; 8];
    input.read_exact(&mut value)?;
    Ok(u64::from_le_bytes(value))
}

fn decode_u16_le(bytes: &[u8], offset: usize) -> u16
{
    let mut value = [0u8; 2];
    value.copy_from_slice(&bytes[offset..offset + 2]);
    u16::from_le_bytes(value)
}

fn decode_u32_le(bytes: &[u8], offset: usize) -> u32
{
    let mut value = [0u8; 4];
    value.copy_from_slice(&bytes[offset..offset + 4]);
    u32::from_le_bytes(value)
}

#[cfg(test)]
mod tests
{
    use super::*;

    #[test]
    fn ordinal_id_store_roundtrip()
    {
        let mut builder = OrdinalIdStoreBuilder::new();
        builder.add_bytes(b"read0001");
        builder.add_bytes(b"read0002");
        builder.add_bytes(b"read1000");

        let mut buf = std::io::Cursor::new(Vec::new());
        builder.write_to_buffer(&mut buf).unwrap();
        buf.seek(SeekFrom::Start(0)).unwrap();

        let mut store = OrdinalIdStore::from_buffer(0, &mut buf).unwrap();
        assert_eq!(store.get_by_ordinal(&mut buf, 0).unwrap(), "read0001");
        assert_eq!(store.get_by_ordinal(&mut buf, 1).unwrap(), "read0002");
        assert_eq!(store.get_by_ordinal(&mut buf, 2).unwrap(), "read1000");
    }
}
