use std::{
    io::{BufRead, Read, Seek, Write},
    sync::Arc,
};

use simdutf8::basic::from_utf8;

use super::Builder;
use crate::{
    datatypes::{
        BlockStoreError, BytesBlockStore, BytesBlockStoreBuilder, Loc,
    },
    index::{
        fixed_width::OffsetOnly,
        paged_array::{PagedArray, PagedArrayBuilder},
    },
    libcompression::*,
};

const STRING_RECORD_INDEX_PAGE_ITEMS: usize = 1024;
const INLINE_COMPRESSION_HEADER: u8 = 0xFF;

fn read_u8_le<R: Read>(input: &mut R) -> std::io::Result<u8>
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

fn logical_offset_len_from_locs(locs: &[Loc], block_size: u32) -> (u64, u32)
{
    assert!(!locs.is_empty(), "string locs must not be empty");

    let logical_offset = (u64::from(locs[0].block) * u64::from(block_size))
        .saturating_add(u64::from(locs[0].start));
    let logical_len = locs
        .iter()
        .fold(0u64, |acc, loc| acc.saturating_add(u64::from(loc.len)));

    (
        logical_offset,
        u32::try_from(logical_len).expect("string length exceeds u32"),
    )
}

fn logical_offset_len_to_locs(
    logical_offset: u64,
    logical_len: u32,
    block_size: u32,
) -> Vec<Loc>
{
    if logical_len == 0 {
        return Vec::new();
    }

    let mut remaining = logical_len;
    let mut offset = logical_offset;
    let block_size_u64 = u64::from(block_size);
    let mut out = Vec::new();

    while remaining > 0 {
        let block =
            u32::try_from(offset / block_size_u64).expect("block overflow");
        let start =
            u32::try_from(offset % block_size_u64).expect("start overflow");
        let available = block_size.saturating_sub(start);
        let take = remaining.min(available);
        out.push(Loc::new(block, start, take));
        remaining -= take;
        offset = offset.saturating_add(u64::from(take));
    }

    out
}

/// Builder for block-compressed string payload stores.
pub struct StringBlockStoreBuilder
{
    inner: BytesBlockStoreBuilder,
    record_index: Vec<u64>,
    logical_end_offset: u64,
    record_index_pos: u64,
    build_record_index: bool,
}

impl Default for StringBlockStoreBuilder
{
    fn default() -> Self
    {
        StringBlockStoreBuilder {
            inner: BytesBlockStoreBuilder::default()
                .with_block_size(512 * 1024)
                .with_compression(CompressionConfig {
                    compression_type: CompressionType::ZSTD,
                    compression_level: 6,
                    pre_compression_transform: CompressionTransform::None,
                    compression_dict: None,
                }),
            record_index: Vec::new(),
            logical_end_offset: 0,
            record_index_pos: 0,
            build_record_index: true,
        }
    }
}

impl Builder<Vec<u8>> for StringBlockStoreBuilder
{
    fn add(&mut self, input: Vec<u8>) -> Result<Vec<Loc>, &str>
    {
        Ok(self
            .inner
            .add(input)
            .expect("Failed to add string to block store"))
    }

    fn finalize(&mut self) -> Result<(), &str>
    {
        match self.inner.finalize() {
            Ok(_) => Ok(()),
            Err(_e) => Err("Unable to finalize string block store"),
        }
    }
}

impl StringBlockStoreBuilder
{
    pub fn with_dict(mut self) -> Self
    {
        self.inner = self.inner.with_dict();
        self
    }

    pub fn with_dict_size(mut self, dict_size: u64) -> Self
    {
        self.inner = self.inner.with_dict_size(dict_size);
        self
    }

    pub fn with_dict_samples(mut self, dict_samples: u64) -> Self
    {
        self.inner = self.inner.with_dict_samples(dict_samples);
        self
    }

    pub fn with_compression(mut self, config: CompressionConfig) -> Self
    {
        self.inner = self.inner.with_compression(config);
        self
    }

    pub fn with_tree_compression(
        mut self,
        tree_compression: CompressionConfig,
    ) -> Self
    {
        self.inner = self.inner.with_tree_compression(tree_compression);
        self
    }

    pub fn with_compression_worker(
        mut self,
        compression_worker: Arc<CompressionWorker>,
    ) -> Self
    {
        self.inner = self.inner.with_compression_worker(compression_worker);
        self
    }

    /// Writes the string-store header and records the ordinal index
    /// location. Writes the store header using profile id `0`.
    pub fn write_header<W>(&mut self, pos: u64, mut out_buf: &mut W)
    where
        W: Write + Seek,
    {
        self.write_header_with_profile_id(pos, &mut out_buf, 0);
    }

    /// Writes the header with an explicit profile id.
    pub fn write_header_with_profile_id<W>(
        &mut self,
        pos: u64,
        mut out_buf: &mut W,
        profile_id: u8,
    ) where
        W: Write + Seek,
    {
        self.inner.write_header_with_profile_id(
            pos,
            &mut out_buf,
            Some(profile_id),
        );
        out_buf
            .write_all(&self.record_index_pos.to_le_bytes())
            .expect("Unable to write string record index location");
    }

    /// Flushes block locations and, when enabled, the ordinal record
    /// index.
    pub fn write_block_locations<W>(
        &mut self,
        mut out_buf: W,
    ) -> Result<(), BlockStoreError>
    where
        W: Write + Seek,
    {
        self.inner.write_block_locations(&mut out_buf)?;

        if !self.build_record_index {
            self.record_index_pos = 0;
            return Ok(());
        }

        let mut record_index = PagedArrayBuilder::<OffsetOnly>::new(
            STRING_RECORD_INDEX_PAGE_ITEMS,
        );
        for offset in &self.record_index {
            record_index.push(OffsetOnly::new(*offset));
        }
        record_index.push(OffsetOnly::new(self.logical_end_offset));
        self.record_index_pos =
            record_index.write_to_disk(&mut out_buf).map_err(|_| {
                BlockStoreError::Other("Unable to write string record index")
            })?;
        Ok(())
    }

    pub fn block_len(&self) -> usize
    {
        self.inner.block_len()
    }

    pub fn finalize(&mut self)
    {
        let _ = self.inner.finalize();
    }

    pub fn with_block_size(mut self, block_size: usize) -> Self
    {
        self.inner = self.inner.with_block_size(block_size);
        self
    }

    /// Disables the optional ordinal record index for stores accessed
    /// only through external locators.
    pub fn without_record_index(mut self) -> Self
    {
        self.build_record_index = false;
        self.record_index.clear();
        self.logical_end_offset = 0;
        self
    }

    pub fn add(&mut self, input: Vec<u8>) -> Vec<Loc>
    {
        let locs = self
            .inner
            .add(input)
            .expect("Failed to add string to block store");
        if self.build_record_index {
            let (offset, len) = logical_offset_len_from_locs(
                &locs,
                self.inner.block_size as u32,
            );
            self.record_index.push(offset);
            self.logical_end_offset = offset.saturating_add(u64::from(len));
        }
        locs
    }

    pub fn add_bytes(&mut self, input: &[u8]) -> Vec<Loc>
    {
        let locs = self
            .inner
            .add_bytes(input)
            .expect("Failed to add string to block store");
        if self.build_record_index {
            let (offset, len) = logical_offset_len_from_locs(
                &locs,
                self.inner.block_size as u32,
            );
            self.record_index.push(offset);
            self.logical_end_offset = offset.saturating_add(u64::from(len));
        }
        locs
    }
}

/// Reader for block-compressed string payload stores.
pub struct StringBlockStore
{
    inner: BytesBlockStore,
    record_index: Option<PagedArray<OffsetOnly>>,
    record_index_pos: u64,
}

impl StringBlockStore
{
    /// Loads a `StringBlockStore` from a seekable reader.
    pub fn from_buffer<R>(
        mut in_buf: &mut R,
        starting_pos: u64,
    ) -> Result<Self, String>
    where
        R: Read + Seek + Send + Sync + BufRead,
    {
        Self::from_buffer_with_compression_config(
            &mut in_buf,
            starting_pos,
            None,
        )
    }

    /// Loads a store while overriding the stream compression
    /// metadata.
    pub fn from_buffer_with_compression_config<R>(
        mut in_buf: &mut R,
        starting_pos: u64,
        stream_compression: Option<&crate::libcompression::CompressionConfig>,
    ) -> Result<Self, String>
    where
        R: Read + Seek + Send + Sync + BufRead,
    {
        let inner = match BytesBlockStore::from_buffer_with_compression_config(
            &mut in_buf,
            starting_pos,
            stream_compression,
        ) {
            Ok(inner) => inner,
            Err(e) => return Err(e),
        };

        in_buf.seek(std::io::SeekFrom::Start(starting_pos)).unwrap();
        let profile_id = read_u8_le(&mut in_buf).map_err(|e| {
            format!("Error decoding string store profile id: {e}")
        })?;
        if profile_id == INLINE_COMPRESSION_HEADER {
            read_compression_config(&mut in_buf).map_err(|e| {
                format!("Error decoding inline string store config: {e}")
            })?;
        }
        read_u64_le(&mut in_buf).map_err(|e| {
            format!("Error decoding string block location: {e}")
        })?;
        read_u32_le(&mut in_buf)
            .map_err(|e| format!("Error decoding string block size: {e}"))?;

        let record_index_pos = match read_u64_le(&mut in_buf) {
            Ok(pos) => pos,
            Err(_) => 0,
        };
        let record_index = if record_index_pos > 0 {
            Some(
                PagedArray::from_buffer(&mut in_buf, record_index_pos)
                    .map_err(|e| {
                        format!("Error decoding string record index: {e}")
                    })?,
            )
        } else {
            None
        };

        let store = StringBlockStore {
            inner,
            record_index,
            record_index_pos,
        };
        Ok(store)
    }

    /// Reads an entire block by block index.
    pub fn get_block<R>(&mut self, in_buf: &mut R, block: u32) -> Vec<u8>
    where
        R: Read + Seek + Send + Sync,
    {
        self.inner.get_block(in_buf, block)
    }

    /// Reads a block into the provided scratch buffer.
    pub fn get_block_uncached<R>(
        &mut self,
        mut in_buf: &mut R,
        block: u32,
        buffer: &mut [u8],
    ) where
        R: Read + Seek + Send + Sync,
    {
        self.inner.get_block_uncached(&mut in_buf, block, buffer)
    }

    /// Reads a location range and decodes it as UTF-8.
    pub fn get<R>(&mut self, in_buf: &mut R, loc: &[Loc]) -> String
    where
        R: Read + Seek + Send + Sync,
    {
        let string_as_bytes = self.inner.get(in_buf, loc);
        from_utf8(&string_as_bytes).unwrap().to_string()
    }

    pub fn append<R>(
        &mut self,
        in_buf: &mut R,
        loc: &[Loc],
        out: &mut Vec<u8>,
    ) where
        R: Read + Seek + Send + Sync,
    {
        for locator in loc {
            self.inner.append_loc(in_buf, locator, out);
        }
    }

    pub fn get_loaded(&self, loc: &[Loc]) -> String
    {
        let string_as_bytes = self.inner.get_loaded(loc);
        from_utf8(&string_as_bytes).unwrap().to_string()
    }

    /// Returns a string by ordinal when the optional record index is
    /// present.
    pub fn get_by_ordinal<R>(
        &mut self,
        in_buf: &mut R,
        ordinal: u32,
    ) -> Result<String, &'static str>
    where
        R: Read + Seek + Send + Sync,
    {
        let record_index = self
            .record_index
            .as_ref()
            .ok_or("String store record index not available")?;
        let locator = record_index
            .lookup(u64::from(ordinal))
            .ok_or("String store ordinal out of bounds")?;
        let next = record_index
            .lookup(u64::from(ordinal) + 1)
            .ok_or("String store ordinal sentinel missing")?;
        let locs = logical_offset_len_to_locs(
            locator.offset(),
            u32::try_from(next.offset().saturating_sub(locator.offset()))
                .map_err(|_| "String length overflow")?,
            self.inner.block_size,
        );
        Ok(self.get(in_buf, &locs))
    }

    pub fn record_index_pos(&self) -> u64
    {
        self.record_index_pos
    }
}

#[cfg(test)]
mod tests
{
    use super::*;
    #[test]
    fn test_add_id()
    {
        let mut store = StringBlockStoreBuilder {
            ..Default::default()
        };

        let test_ids = vec![
            "Medtr5g026775.t1",
            "ARABIDOPSIS_SUPER_COOL_GENE",
            "ID WITH A SPACE EVEN THOUGH ITS INVALID",
            "same, but lowercase....",
        ];

        let mut locs = Vec::new();

        for id in test_ids.iter() {
            locs.push(store.add(id.as_bytes().to_vec()));
        }
    }
}
