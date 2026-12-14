// NOTE: kept small notes for bytes crate dependency alignment.

use crate::libcompression::compression::legacy;
use std::{
    collections::VecDeque,
    io::{BufRead, Read, Seek, SeekFrom, Write},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use crossbeam::utils::Backoff;

use super::Builder;
use crate::{
    datatypes::Loc,
    index::{
        fixed_width::OffsetOnly,
        paged_array::{PagedArray, PagedArrayBuilder},
    },
    libcompression::{
        CompressionConfig, CompressionWorker, read_compression_config,
        write_compression_config,
    },
};

#[inline]
fn write_u32_le<W: Write>(out_buf: &mut W, value: u32)
{
    out_buf.write_all(&value.to_le_bytes()).unwrap();
}

#[inline]
fn write_u64_le<W: Write>(out_buf: &mut W, value: u64)
{
    out_buf.write_all(&value.to_le_bytes()).unwrap();
}

#[inline]
fn read_u32_le<R: Read>(in_buf: &mut R) -> std::io::Result<u32>
{
    let mut buf = [0u8; 4];
    in_buf.read_exact(&mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

#[inline]
fn read_u64_le<R: Read>(in_buf: &mut R) -> std::io::Result<u64>
{
    let mut buf = [0u8; 8];
    in_buf.read_exact(&mut buf)?;
    Ok(u64::from_le_bytes(buf))
}

#[inline]
fn read_u8_le<R: Read>(in_buf: &mut R) -> std::io::Result<u8>
{
    let mut buf = [0u8; 1];
    in_buf.read_exact(&mut buf)?;
    Ok(buf[0])
}

const INLINE_COMPRESSION_HEADER: u8 = 0xFF;
const DECODED_BLOCK_CACHE_CAPACITY: usize = 4;
const BLOCK_CACHE_MAX_RETAINED_BYTES: usize = 8 * 1024 * 1024;

fn decoded_block_cache_capacity(block_size: usize) -> usize
{
    (BLOCK_CACHE_MAX_RETAINED_BYTES / block_size.max(1))
        .clamp(1, DECODED_BLOCK_CACHE_CAPACITY)
}

// Implement some custom errors to return
#[derive(Debug)]
/// Errors returned while finalizing or loading a block store.
pub enum BlockStoreError
{
    Empty,
    Other(&'static str),
}

/// This underlies most storage. It is a block store that stores bytes
/// of any type and compresses them Typically not used directly, but
/// used by sequence_block_store and string_block_store
// NOTE: This could be split into an already-compressed path to
// reduce worker-related overhead in specific pipelines.
/// Builder for compressed fixed-size byte blocks.
pub struct BytesBlockStoreBuilder
{
    /// Locations of the blocks in the file
    pub block_locations: Vec<Arc<AtomicU64>>,

    /// Locations of the block index (Where the serialized
    /// block_locations are stored)
    pub block_locations_pos: u64,

    /// Maximum block size
    pub block_size: u32,

    /// Data, typically a temporary store
    pub data: Vec<u8>, // Used for writing and reading...

    /// Tree Compression configuration
    pub tree_compression_config: CompressionConfig,

    /// Compression config for the block store
    pub compression_config: Arc<CompressionConfig>,

    /// Compression worker. Enables multithreading for compression.
    pub compression_worker: Option<Arc<CompressionWorker>>,

    /// Whether the block store is finalized
    pub finalized: bool,

    create_dict: bool,
    dict_data: Vec<Vec<u8>>,
    dict_size: u64,
    dict_samples: u64,
}

unsafe impl Send for BytesBlockStoreBuilder {}
unsafe impl Sync for BytesBlockStoreBuilder {}

// The generic here is Vec<u8>
impl Builder<Vec<u8>> for BytesBlockStoreBuilder
{
    fn add(&mut self, input: Vec<u8>) -> Result<Vec<Loc>, &str>
    {
        self.add_bytes(&input)
    }

    fn finalize(&mut self) -> Result<(), &str>
    {
        match self.finalize() {
            Ok(_) => Ok(()),
            Err(_) => Err("Unable to finalize block store"),
        }
    }
}

impl Default for BytesBlockStoreBuilder
{
    fn default() -> Self
    {
        BytesBlockStoreBuilder {
            block_locations_pos: 0,
            block_locations: Vec::new(),
            block_size: 8 * 1024,
            data: Vec::new(),
            tree_compression_config: CompressionConfig::default(),
            compression_config: Arc::new(CompressionConfig::default()),
            compression_worker: None,
            finalized: false,
            create_dict: false,
            dict_data: Vec::new(),
            dict_size: 64 * 1024,
            dict_samples: 128,
        }
    }
}

impl BytesBlockStoreBuilder
{
    pub fn with_dict(mut self) -> Self
    {
        self.create_dict = true;
        self
    }

    pub fn with_dict_samples(mut self, dict_samples: u64) -> Self
    {
        self.dict_samples = dict_samples;
        self
    }

    pub fn with_dict_size(mut self, dict_size: u64) -> Self
    {
        self.dict_size = dict_size;
        self
    }

    /// Configuration. Set the block size
    pub fn with_block_size(mut self, block_size: usize) -> Self
    {
        self.block_size = block_size as u32;
        self.data = Vec::with_capacity(self.block_size as usize);
        self
    }

    /// Configuration. Set the compression config.
    pub fn with_tree_compression(
        mut self,
        compression: CompressionConfig,
    ) -> Self
    {
        self.tree_compression_config = compression;
        self
    }

    /// Configuration. Set the compression config.
    pub fn with_compression(mut self, compression: CompressionConfig) -> Self
    {
        self.compression_config = Arc::new(compression);
        self
    }

    /// Set the compression worker.
    pub fn with_compression_worker(
        mut self,
        compression_worker: Arc<CompressionWorker>,
    ) -> Self
    {
        self.compression_worker = Some(compression_worker);
        self
    }

    /// Compress the current block
    fn compress_block(&mut self)
    {
        debug_assert!(self.compression_worker.is_some());

        let mut data = Vec::with_capacity(self.block_size as usize);
        std::mem::swap(&mut self.data, &mut data);

        if self.create_dict {
            self.dict_data.push(data.clone());
            // Sum all the data for the dictionary
            let sum: usize = self.dict_data.iter().map(|x| x.len()).sum();

            // Std dict size is 100kb, they recommend at least 100x samples to
            // train
            if sum >= (self.dict_samples * self.dict_size) as usize {
                // Create the dict with the data we have...
                self.create_dict();
            }
        } else {
            let worker = self.compression_worker.as_ref().unwrap();
            let loc =
                worker.compress(data, Arc::clone(&self.compression_config));
            self.block_locations.push(loc);
        }
    }

    fn compress_final_block(&mut self)
    {
        assert!(self.compression_worker.is_some());

        if self.create_dict {
            self.create_dict();
        }

        self.compress_block();

        // Final block, so can be empty vec
        let mut data = Vec::new();
        std::mem::swap(&mut self.data, &mut data);

        let worker = self.compression_worker.as_ref().unwrap();
        let loc = worker.compress(data, Arc::clone(&self.compression_config));
        self.block_locations.push(loc);
    }

    pub fn create_dict(&mut self)
    {
        let dict =
            zstd::dict::from_samples(&self.dict_data, self.dict_size as usize);
        match dict {
            Ok(v) => {
                log::info!("Dict Size: {}", v.len());
                let mut cc = (*self.compression_config).clone();
                cc.compression_dict = Some(v);
                self.compression_config = Arc::new(cc);
            }
            Err(e) => {
                log::error!("Error creating dictionary: {}", e);
            }
        };

        self.create_dict = false;

        // Compress the data we have
        for data in self.dict_data.iter() {
            let worker = self.compression_worker.as_ref().unwrap();
            let loc = worker
                .compress(data.clone(), Arc::clone(&self.compression_config));
            self.block_locations.push(loc);
        }
    }

    /// Get number of blocks
    pub fn block_len(&self) -> usize
    {
        self.block_locations.len()
    }

    pub fn block_size(&self) -> usize
    {
        self.block_size as usize
    }

    /// Check that all block locations are not 0
    pub fn check_complete(&self)
    {
        // If we aren't using a compression worker, don't need to check that
        // anything is complete
        if self.compression_worker.is_none() {
            return;
        }

        // Check that all block_locations are not 0, or backoff if any are
        let block_locations = &self.block_locations;
        let backoff = Backoff::new();
        let mut all_nonzero = false;

        while !all_nonzero {
            all_nonzero = true;
            for loc in block_locations.iter() {
                if loc.load(Ordering::Relaxed) == 0 {
                    all_nonzero = false;
                    break;
                }
            }

            if !all_nonzero {
                backoff.snooze();
            }
        }
    }

    /// Add a sequence of bytes to the block store
    /// Returns a vector of Loc's that point to the location of the
    /// bytes in the block store (can span multiple blocks)
    pub fn add(&mut self, input: Vec<u8>) -> Result<Vec<Loc>, &str>
    {
        self.add_bytes(&input)
    }

    /// Add borrowed bytes to the block store without allocating an
    /// intermediate Vec.
    pub fn add_bytes(&mut self, input: &[u8]) -> Result<Vec<Loc>, &str>
    {
        if self.finalized {
            panic!("Cannot add to finalized block store.");
        }

        let mut current_block = self.block_locations.len();
        let mut locs = Vec::with_capacity(8);

        let mut written = 0usize;
        let mut start_position = self.data.len();

        while written < input.len() {
            // How many bytes can we write to the current block?
            let remaining = self.block_size as usize - self.data.len();

            let write_size = if input.len() - written <= remaining {
                input.len() - written
            } else {
                remaining
            };
            let chunk = &input[written..written + write_size];
            written += write_size;

            self.data.extend_from_slice(chunk);

            // len is how many bytes are copied from the slice
            let len = (self.data.len() - start_position) as u32;

            locs.push(Loc {
                block: current_block as u32,
                start: start_position as u32,
                len,
            });

            debug_assert!(self.data.len() <= self.block_size as usize);
            if self.data.len() == self.block_size as usize {
                self.compress_block();
                current_block += 1;
                start_position = self.data.len();
            }
        }

        Ok(locs)
    }

    /// Add borrowed bytes and uppercase them while copying.
    pub fn add_ascii_uppercase_bytes(
        &mut self,
        input: &[u8],
    ) -> Result<Vec<Loc>, &str>
    {
        if self.finalized {
            panic!("Cannot add to finalized block store.");
        }

        let mut current_block = self.block_locations.len();
        let mut locs = Vec::with_capacity(8);

        let mut written = 0usize;
        let mut start_position = self.data.len();

        while written < input.len() {
            // How many bytes can we write to the current block?
            let remaining = self.block_size as usize - self.data.len();

            let write_size = if input.len() - written <= remaining {
                input.len() - written
            } else {
                remaining
            };
            let chunk = &input[written..written + write_size];
            written += write_size;

            self.data.extend(chunk.iter().copied().map(|byte| {
                if byte.is_ascii_lowercase() {
                    byte.to_ascii_uppercase()
                } else {
                    byte
                }
            }));

            // len is how many bytes are copied from the slice
            let len = (self.data.len() - start_position) as u32;

            locs.push(Loc {
                block: current_block as u32,
                start: start_position as u32,
                len,
            });

            debug_assert!(self.data.len() <= self.block_size as usize);
            if self.data.len() == self.block_size as usize {
                self.compress_block();
                current_block += 1;
                start_position = self.data.len();
            }
        }

        Ok(locs)
    }

    // let mut start = data.len();
    // data.extend_from_slice(input);
    // let end = data.len().saturating_sub(1);
    //
    // let compressed_blocks_count = self.block_locations.len();
    //
    // let starting_block = (start / self.block_size) +
    // compressed_blocks_count; let ending_block = (end /
    // self.block_size) + compressed_blocks_count;
    //
    // let mut locs = Vec::with_capacity((input.len() /
    // self.block_size).saturating_add(1));
    //
    // Process at block boundaries...
    // for block in starting_block..=ending_block {
    // let block_start = start % self.block_size;
    // let block_end = if block == ending_block {
    // (end % self.block_size).saturating_add(1)
    // } else {
    // self.block_size
    // };
    // start = block_end;
    //
    // let len = match block_end.checked_sub(block_start) {
    // Some(v) => v,
    // None => return Err("Block end < block start"),
    // };
    //
    // locs.push(Loc {
    // block: block as u32,
    // start: block_start as u32,
    // len: len as u32,
    // });
    // }
    //
    // Ok(locs)

    /// Write out the header for BytesBlockStore
    pub fn write_header<W>(&mut self, pos: u64, mut out_buf: &mut W)
    where
        W: Write + Seek,
    {
        self.write_header_with_profile_id(pos, &mut out_buf, None)
    }

    pub fn write_header_with_profile_id<W>(
        &mut self,
        pos: u64,
        mut out_buf: &mut W,
        profile_id: Option<u8>,
    ) where
        W: Write + Seek,
    {
        out_buf.seek(SeekFrom::Start(pos)).unwrap();
        match profile_id {
            Some(profile_id) => {
                out_buf.write_all(&[profile_id]).unwrap();
            }
            None => {
                out_buf.write_all(&[INLINE_COMPRESSION_HEADER]).unwrap();
                write_compression_config(
                    &mut out_buf,
                    self.compression_config.as_ref(),
                )
                .expect("Unable to write compression config");
            }
        }
        write_u64_le(&mut out_buf, self.block_locations_pos);
        write_u32_le(&mut out_buf, self.block_size);
    }

    /// Writes the locations of each block. This is used for finding
    /// the start of each block.
    ///
    /// Splits the block locations into chunks of 1024 to create an
    /// fixed-width index of block locations.
    pub fn write_block_locations<W>(
        &mut self,
        mut out_buf: W,
    ) -> Result<(), BlockStoreError>
    where
        W: Write + Seek,
    {
        if !self.finalized {
            self.finalize()?;
        }

        self.check_complete();

        // No blocks, no data, exit out of this function.
        if self.block_locations.is_empty() {
            return Err(BlockStoreError::Empty);
        }

        let mut block_locations_table =
            PagedArrayBuilder::<OffsetOnly>::new(1024);
        assert!(self.block_locations.len() < u32::MAX as usize);
        for loc in self.block_locations.iter() {
            let loc = loc.load(Ordering::Relaxed);
            block_locations_table.push(OffsetOnly::new(loc));
        }

        let block_locations_pos =
            block_locations_table.write_to_disk(&mut out_buf).unwrap();

        self.block_locations_pos = block_locations_pos;

        Ok(())
    }

    // Push the last block into the compression queue
    pub fn finalize(&mut self) -> Result<(), BlockStoreError>
    {
        assert!(self.compression_worker.is_some());

        if self.data.is_empty() {
            return Ok(());
        }

        self.compress_block();
        self.compress_final_block();

        self.check_complete();

        self.finalized = true;
        Ok(())
    }
}

/// This struct is for reading (and once finalized, writing)
#[derive(Debug)]
/// Reader for block-compressed byte payloads.
pub struct BytesBlockStore
{
    /// Locations of the blocks in the file
    pub block_locations: PagedArray<OffsetOnly>,

    /// Locations of the block index (Where the serialized
    /// block_locations is stored)
    pub block_locations_pos: u64,

    /// Maximum block size
    pub block_size: u32,

    pub compression_config: CompressionConfig,

    /// Data, typically a temporary store
    pub data: Option<Vec<u8>>, // Used for writing and reading...

    /// Small decoded-block LRU for repeated and boundary-spanning
    /// reads.
    cache: VecDeque<(u32, Vec<u8>)>,

    /// Scratch storage for compressed on-disk block bytes.
    compressed_scratch: Vec<u8>,
}

impl BytesBlockStore
{
    pub fn get_block<R>(&mut self, in_buf: &mut R, block: u32) -> Vec<u8>
    where
        R: Read + Seek + Send + Sync,
    {
        self.ensure_block_cached(in_buf, block).to_vec()
    }

    fn ensure_block_cached<R>(&mut self, in_buf: &mut R, block: u32) -> &[u8]
    where
        R: Read + Seek + Send + Sync,
    {
        if let Some(hit_idx) = self
            .cache
            .iter()
            .position(|(cached_block, _)| *cached_block == block)
        {
            let entry = self.cache.remove(hit_idx).expect("cache hit exists");
            self.cache.push_back(entry);
            return self.cache.back().unwrap().1.as_slice();
        }

        let cache_capacity =
            decoded_block_cache_capacity(self.block_size as usize);
        let mut decoded = if self.cache.len() >= cache_capacity {
            self.cache.pop_front().unwrap().1
        } else {
            Vec::with_capacity(self.block_size as usize)
        };
        self.read_block_uncached_into_vec(in_buf, block, &mut decoded);
        self.cache.push_back((block, decoded));
        self.cache.back().unwrap().1.as_slice()
    }

    fn read_block_uncached_into_vec<R>(
        &mut self,
        in_buf: &mut R,
        block: u32,
        buffer: &mut Vec<u8>,
    ) where
        R: Read + Seek + Send + Sync,
    {
        let block_location =
            self.block_locations.lookup(block as u64).unwrap().offset();

        in_buf.seek(SeekFrom::Start(block_location)).unwrap();
        let compressed_len = read_u32_le(in_buf).unwrap() as usize;
        self.compressed_scratch.resize(compressed_len, 0);
        in_buf
            .read_exact(&mut self.compressed_scratch[..compressed_len])
            .unwrap();
        legacy::decompress_into(
            &self.compression_config,
            &self.compressed_scratch[..compressed_len],
            buffer,
        )
            .unwrap();
        if self.compressed_scratch.capacity() > BLOCK_CACHE_MAX_RETAINED_BYTES {
            self.compressed_scratch = Vec::new();
        }
    }

    pub fn get_block_uncached_vec<R>(
        &mut self,
        mut in_buf: &mut R,
        block: u32,
        buffer: &mut Vec<u8>,
    ) where
        R: Read + Seek + Send + Sync,
    {
        self.read_block_uncached_into_vec(&mut in_buf, block, buffer);
    }

    pub fn get_block_uncached<R>(
        &mut self,
        mut in_buf: &mut R,
        block: u32,
        buffer: &mut [u8],
    ) where
        R: Read + Seek + Send + Sync,
    {
        let mut scratch = Vec::with_capacity(buffer.len());
        self.read_block_uncached_into_vec(&mut in_buf, block, &mut scratch);
        debug_assert!(scratch.len() <= buffer.len());
        buffer[..scratch.len()].copy_from_slice(&scratch);
    }

    pub fn append_loc<R>(
        &mut self,
        in_buf: &mut R,
        loc: &Loc,
        out: &mut Vec<u8>,
    ) where
        R: Read + Seek + Send + Sync,
    {
        let block = self.ensure_block_cached(in_buf, loc.block);
        let end = loc.start as usize + loc.len as usize;
        out.extend_from_slice(&block[loc.start as usize..end]);
    }

    /// Reads and concatenates all bytes covered by the provided
    /// locators.
    pub fn get<R>(&mut self, in_buf: &mut R, loc: &[Loc]) -> Vec<u8>
    where
        R: Read + Seek + Send + Sync,
    {
        let block_size = self.block_size;

        // Calculate length from Loc
        // NOTE: This can under-estimate in some edge cases; keep as-is
        // until a dedicated length estimator is added.
        // let len = loc.iter().fold(0, |acc, x| acc + x.len as usize);

        let total_len =
            loc.iter().fold(0usize, |acc, item| acc + item.len as usize);
        let mut result = Vec::with_capacity(total_len);

        if let Some(data) = self.data.as_ref() {
            let loc0 = &loc[0];
            let loc1 = &loc[loc.len() - 1];

            let start =
                loc0.block as usize * block_size as usize + loc0.start as usize;
            let end = loc1.block as usize * block_size as usize
                + loc1.start as usize
                + loc1.len as usize;

            debug_assert!(end > start);
            debug_assert!(start + loc1.len as usize <= block_size as usize);
            debug_assert!(start + end <= block_size as usize);

            result.extend_from_slice(&data[start..end]);
        } else {
            for l in loc.iter() {
                #[cfg(test)]
                assert!(l.start + l.len <= block_size);
                self.append_loc(in_buf, l, &mut result);
            }
        }

        result
    }

    pub fn get_loaded(&self, loc: &[Loc]) -> Vec<u8>
    {
        let mut result = Vec::with_capacity(64);

        let block_size = self.block_size;

        if let Some(data) = self.data.as_ref() {
            let loc0 = &loc[0];
            let loc1 = &loc[loc.len() - 1];

            let start =
                loc0.block as usize * block_size as usize + loc0.start as usize;
            let end = loc1.block as usize * block_size as usize
                + loc1.start as usize
                + loc1.len as usize;
            result.extend(&data[start..=end]);
        } else {
            panic!("Data not loaded");
        }

        result
    }

    /// Loads a `BytesBlockStore` from a seekable reader.
    pub fn from_buffer<R>(
        in_buf: &mut R,
        starting_pos: u64,
    ) -> Result<Self, String>
    where
        R: Read + Seek + Send + Sync + BufRead,
    {
        Self::from_buffer_with_compression_config::<R>(
            in_buf,
            starting_pos,
            None,
        )
    }

    pub fn from_buffer_with_compression_config<R>(
        mut in_buf: &mut R,
        starting_pos: u64,
        stream_compression: Option<&CompressionConfig>,
    ) -> Result<Self, String>
    where
        R: Read + Seek + Send + Sync + BufRead,
    {
        in_buf.seek(SeekFrom::Start(starting_pos)).unwrap();
        let profile_id = read_u8_le(&mut in_buf).map_err(|e| {
            format!("Error decoding stream compression profile id: {e}")
        })?;

        let compression_config = if profile_id == INLINE_COMPRESSION_HEADER {
            read_compression_config(&mut in_buf).map_err(|e| {
                format!("Error decoding inline compression config: {e}")
            })?
        } else {
            let stream_compression = stream_compression.ok_or_else(|| {
                "Compression profile table not available for stream config"
                    .to_string()
            })?;
            stream_compression.clone()
        };
        let block_locations_pos = read_u64_le(&mut in_buf)
            .map_err(|e| format!("Error decoding block location: {e}"))?;
        let block_size = read_u32_le(&mut in_buf)
            .map_err(|e| format!("Error decoding block size: {e}"))?;

        // assert!(block_locations_pos > 0);

        let block_locations =
            PagedArray::from_buffer(&mut in_buf, block_locations_pos)
                .map_err(|x| format!("Error decoding block locations: {x}"))?;

        Ok(BytesBlockStore {
            block_locations,
            block_locations_pos,
            block_size,
            data: None,
            cache: VecDeque::new(),
            compressed_scratch: Vec::new(),
            compression_config,
        })
    }

    pub fn block_size(&self) -> usize
    {
        self.block_size as usize
    }
}

// NOTE: expand tests for random writes and partial reads.
#[cfg(test)]
mod tests
{
    use super::*;
    use crate::libcompression::{CompressionTransform, CompressionType};

    #[test]
    fn test_add_id()
    {
        let output_buffer = Arc::new(std::sync::Mutex::new(Box::new(
            std::io::Cursor::new(Vec::with_capacity(1024 * 1024)),
        )));

        let mut output_worker = crate::io::worker::Worker::new(output_buffer)
            .with_buffer_size(1024);
        output_worker.start();

        let output_queue = output_worker.get_queue();

        let mut compression_workers = CompressionWorker::new()
            .with_buffer_size(16)
            .with_threads(1_u16)
            .with_output_queue(Arc::clone(&output_queue));

        compression_workers.start();
        let compression_workers = Arc::new(compression_workers);

        let mut store = BytesBlockStoreBuilder {
            block_size: 10,
            compression_config: Arc::new(CompressionConfig {
                compression_type: CompressionType::NONE,
                compression_level: 0,
                pre_compression_transform: CompressionTransform::None,
                compression_dict: None,
            }),
            compression_worker: Some(Arc::clone(&compression_workers)),
            ..Default::default()
        };

        let loc = store.add(b"Medtr5g026775.t1".to_vec()).unwrap();
        println!("{:?}", loc);
        assert!(
            loc == vec![
                Loc {
                    block: 0,
                    start: 0,
                    len: 10
                },
                Loc {
                    block: 1,
                    start: 0,
                    len: 6
                }
            ]
        );

        let mut store = BytesBlockStoreBuilder {
            block_size: 10,
            compression_worker: Some(Arc::clone(&compression_workers)),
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
            locs.push(store.add(id.as_bytes().to_vec()).unwrap());
        }
    }

    #[test]
    fn test_constructor()
    {
        let mut store = BytesBlockStoreBuilder::default();
        store.block_size = 10;
        store = store
            .with_dict()
            .with_dict_samples(128)
            .with_dict_size(64 * 1024);
        assert!(store.create_dict);
        assert!(store.dict_samples == 128);
        assert!(store.dict_size == 64 * 1024);
        assert!(store.block_size == 10);
    }

    #[test]
    fn test_add_bytes_matches_owned()
    {
        let mut store_owned = BytesBlockStoreBuilder::default();
        let mut store_borrowed = BytesBlockStoreBuilder::default();

        store_owned.block_size = 64;
        store_borrowed.block_size = 64;

        let input = b"alpha_beta_gamma";
        let loc_owned = store_owned
            .add(input.to_vec())
            .expect("Owned add should work");
        let loc_borrowed = store_borrowed
            .add_bytes(input)
            .expect("Borrowed add should work");

        assert_eq!(loc_owned, loc_borrowed);
    }

    #[test]
    fn test_add_ascii_uppercase_bytes()
    {
        let mut store = BytesBlockStoreBuilder::default();
        store.block_size = 16;
        let locs = store
            .add_ascii_uppercase_bytes(b"acgtNnXx")
            .expect("Uppercase add should work");

        assert_eq!(store.data, b"ACGTNNXX".to_vec());

        let loc = &locs[0];

        assert_eq!(locs.len(), 1);
        assert_eq!(loc.block, 0);
        assert_eq!(loc.start, 0);
        assert_eq!(loc.len, 8);

        assert!(store.block_locations.is_empty());
    }

    #[test]
    fn decoded_block_cache_is_count_and_byte_bounded()
    {
        assert_eq!(decoded_block_cache_capacity(512 * 1024), 4);
        assert_eq!(decoded_block_cache_capacity(4 * 1024 * 1024), 2);
        assert_eq!(decoded_block_cache_capacity(64 * 1024 * 1024), 1);
    }
}
