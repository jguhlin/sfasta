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
    libcompression::*,
};

pub struct StringBlockStoreBuilder
{
    inner: BytesBlockStoreBuilder,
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

    pub fn write_header<W>(&mut self, pos: u64, mut out_buf: &mut W)
    where
        W: Write + Seek,
    {
        self.inner.write_header(pos, &mut out_buf);
    }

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
    }

    pub fn write_block_locations<W>(
        &mut self,
        mut out_buf: W,
    ) -> Result<(), BlockStoreError>
    where
        W: Write + Seek,
    {
        self.inner.write_block_locations(&mut out_buf)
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

    pub fn add(&mut self, input: Vec<u8>) -> Vec<Loc>
    {
        self.inner
            .add(input)
            .expect("Failed to add string to block store")
    }

    pub fn add_bytes(&mut self, input: &[u8]) -> Vec<Loc>
    {
        self.inner
            .add_bytes(input)
            .expect("Failed to add string to block store")
    }
}

pub struct StringBlockStore
{
    inner: BytesBlockStore,
}

impl StringBlockStore
{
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

        let store = StringBlockStore { inner };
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

    /// Converts a location range into a UTF-8 string.
    pub fn get<R>(&mut self, in_buf: &mut R, loc: &[Loc]) -> String
    where
        R: Read + Seek + Send + Sync,
    {
        let string_as_bytes = self.inner.get(in_buf, loc);
        from_utf8(&string_as_bytes).unwrap().to_string()
    }

    pub fn get_loaded(&self, loc: &[Loc]) -> String
    {
        let string_as_bytes = self.inner.get_loaded(loc);
        from_utf8(&string_as_bytes).unwrap().to_string()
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
