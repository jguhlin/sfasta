use std::{
    io::{self, BufRead, Read, Seek, SeekFrom, Write},
    ops::SubAssign,
};

use pulp::Arch;

use crate::*;
use libcompression::*;

// todo: load_all use decompression
// todo: in bytes block store and seqlocs make this into a different
// thread (not a here todo, but elsewhere) todo: speed would come here
// from batch inserts! todo: test out simd search instead of binary
// search (use pulp arch)

/// This is the on-disk version of the FractalTree
///
/// The root node is loaded with the fractal tree, but children are
/// loaded on demand
#[derive(Debug, Clone)]
pub struct FractalTreeDisk<K: Key, V: Value>
{
    pub root: NodeDisk<K, V>,
    pub start: u64, /* On disk position of the fractal tree, such that
                     * all locations are start + offset */
    pub compression: Option<CompressionConfig>,
}

fn write_u8<W>(out_buf: &mut W, value: u8) -> io::Result<()>
where
    W: Write,
{
    out_buf.write_all(&[value])
}

fn write_i8<W>(out_buf: &mut W, value: i8) -> io::Result<()>
where
    W: Write,
{
    out_buf.write_all(&value.to_le_bytes())
}

fn write_u32<W>(out_buf: &mut W, value: u32) -> io::Result<()>
where
    W: Write,
{
    out_buf.write_all(&value.to_le_bytes())
}

fn write_u64<W>(out_buf: &mut W, value: u64) -> io::Result<()>
where
    W: Write,
{
    out_buf.write_all(&value.to_le_bytes())
}

fn read_u8<R>(in_buf: &mut R) -> io::Result<u8>
where
    R: Read,
{
    let mut bytes = [0u8; 1];
    in_buf.read_exact(&mut bytes)?;
    Ok(bytes[0])
}

fn read_i8<R>(in_buf: &mut R) -> io::Result<i8>
where
    R: Read,
{
    let mut bytes = [0u8; 1];
    in_buf.read_exact(&mut bytes)?;
    Ok(i8::from_le_bytes(bytes))
}

fn read_u32<R>(in_buf: &mut R) -> io::Result<u32>
where
    R: Read,
{
    let mut bytes = [0u8; 4];
    in_buf.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64<R>(in_buf: &mut R) -> io::Result<u64>
where
    R: Read,
{
    let mut bytes = [0u8; 8];
    in_buf.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_u8_len_vec<R>(in_buf: &mut R) -> io::Result<Vec<u8>>
where
    R: Read,
{
    let size = read_u32(in_buf)? as usize;
    let mut data = vec![0; size];
    in_buf.read_exact(&mut data)?;
    Ok(data)
}

fn write_u8_len_vec<W>(out_buf: &mut W, values: &[u8]) -> io::Result<()>
where
    W: Write,
{
    write_u32(out_buf, values.len() as u32)?;
    out_buf.write_all(values)
}

fn payload_config() -> bincode::config::Configuration
{
    bincode::config::standard().with_variable_int_encoding()
}

fn encode_compression_type(compression_type: &CompressionType) -> u8
{
    match compression_type {
        CompressionType::ZSTD => 0,
        CompressionType::LZ4 => 1,
        CompressionType::SNAPPY => 2,
        CompressionType::GZIP => 3,
        CompressionType::NONE => 4,
        CompressionType::XZ => 5,
        CompressionType::BROTLI => 6,
        CompressionType::BZIP2 => 7,
        CompressionType::BIT2 => 8,
        CompressionType::BIT4 => 9,
        _ => 255,
    }
}

fn decode_compression_type(value: u8) -> io::Result<CompressionType>
{
    Ok(match value {
        0 => CompressionType::ZSTD,
        1 => CompressionType::LZ4,
        2 => CompressionType::SNAPPY,
        3 => CompressionType::GZIP,
        4 => CompressionType::NONE,
        5 => CompressionType::XZ,
        6 => CompressionType::BROTLI,
        7 => CompressionType::BZIP2,
        8 => CompressionType::BIT2,
        9 => CompressionType::BIT4,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid compression type",
            ))
        }
    })
}

fn write_compression<W>(
    out_buf: &mut W,
    compression: &Option<CompressionConfig>,
) -> io::Result<()>
where
    W: Write,
{
    match compression {
        Some(compression) => {
            write_u8(out_buf, 1)?;
            write_u8(
                out_buf,
                encode_compression_type(&compression.compression_type),
            )?;
            write_i8(out_buf, compression.compression_level)?;
            match &compression.compression_dict {
                Some(dict) => {
                    write_u8(out_buf, 1)?;
                    write_u8_len_vec(out_buf, dict)?;
                }
                None => {
                    write_u8(out_buf, 0)?;
                }
            }
        }
        None => {
            write_u8(out_buf, 0)?;
        }
    }

    Ok(())
}

fn read_compression<R>(in_buf: &mut R) -> io::Result<Option<CompressionConfig>>
where
    R: Read,
{
    let has_compression = read_u8(in_buf)?;
    if has_compression == 0 {
        return Ok(None);
    }

    let compression_type = decode_compression_type(read_u8(in_buf)?)?;
    let compression_level = read_i8(in_buf)?;
    let has_dict = read_u8(in_buf)?;
    let compression_dict = if has_dict == 0 {
        None
    } else {
        Some(read_u8_len_vec(in_buf)?)
    };

    Ok(Some(CompressionConfig {
        compression_type,
        compression_level,
        compression_dict,
    }))
}

impl<K: Key, V: Value> Default for FractalTreeDisk<K, V>
{
    fn default() -> Self
    {
        FractalTreeDisk {
            root: NodeDisk {
                is_root: true,
                state: NodeState::InMemory,
                is_leaf: true,
                keys: Vec::new(),
                children: None,
                values: None,
            },
            start: 0,
            compression: None, // Default to no compression
        }
    }
}

impl<K: Key, V: Value> FractalTreeDisk<K, V>
{
    pub fn load_tree<R>(&mut self, in_buf: &mut R) -> Result<(), &'static str>
    where
        R: Read + Seek + BufRead,
    {
        self.root.load_all(in_buf, &self.compression, self.start);
        Ok(())
    }

    pub fn len(&self) -> Result<usize, &'static str>
    {
        self.root.len()
    }

    pub fn set_compression(&mut self, compression: CompressionConfig)
    {
        self.compression = Some(compression);
    }

    pub fn create_zstd_dict(&mut self) -> Vec<u8>
    {
        let out_buf = Vec::new();
        let mut out_buf = std::io::Cursor::new(out_buf);

        let mut sample_sizes = Vec::new();

        let mut new_root = self.root.clone();
        new_root.store_dummy(&mut out_buf, &mut sample_sizes);

        log::info!(
            "Average Size: {}",
            sample_sizes.iter().sum::<usize>() / sample_sizes.len()
        );

        let buf = out_buf.into_inner();

        // First 128 bytes

        match zstd::dict::from_continuous(&buf, &sample_sizes, 32 * 1024) {
            Ok(dict) => dict,
            Err(e) => {
                panic!("Error creating zstd dict: {:?}", e);
            }
        }
    }

    pub fn search<R>(&mut self, in_buf: &mut R, key: &K) -> Option<V>
    where
        R: Read + Seek + Send + Sync,
    {
        self.root.is_root = true; // TODO: Move this to custom decode
        self.root.search(in_buf, &self.compression, self.start, key)
    }

    pub fn write_to_buffer<W>(
        &mut self,
        mut out_buf: W,
    ) -> Result<u64, &'static str>
    where
        W: Write + Seek,
    {
        let start_pos = out_buf.seek(SeekFrom::Current(0)).unwrap();
        self.start = start_pos;

        self.root.store(&mut out_buf, &self.compression, start_pos);

        let tree_location = out_buf.seek(SeekFrom::Current(0)).unwrap();

        write_u64(&mut out_buf, self.start).unwrap();
        write_compression(&mut out_buf, &self.compression).unwrap();

        if self.compression.is_some() {
            let mut encoded_root = Vec::new();
            self.root
                .encode_payload_to_writer(&mut encoded_root)
                .unwrap();
            let compressed = self
                .compression
                .as_ref()
                .unwrap()
                .compress(&encoded_root)
                .unwrap();
            write_u32(&mut out_buf, compressed.len() as u32).unwrap();
            out_buf.write_all(&compressed).unwrap();
        } else {
            self.root.encode_payload_to_writer(&mut out_buf).unwrap();
        }

        Ok(tree_location)
    }

    pub fn from_buffer<R>(mut in_buf: R, pos: u64) -> Result<Self, &'static str>
    where
        R: Read + Seek + BufRead,
    {
        in_buf.seek(SeekFrom::Start(pos)).unwrap();
        let start = read_u64(&mut in_buf).unwrap();
        let compression = read_compression(&mut in_buf).unwrap();
        let root = if compression.is_some() {
            let mut root = NodeDisk::from_reader_compressed(
                &mut in_buf,
                compression.as_ref().unwrap(),
                false,
            )
            .unwrap();
            root.state = NodeState::InMemory;
            root
        } else {
            NodeDisk::from_reader_uncompressed(&mut in_buf, false).unwrap()
        };
        let mut root = root;
        root.is_root = true;

        Ok(FractalTreeDisk {
            root,
            start,
            compression,
        })
    }
}

#[derive(Debug, Clone)]
pub enum NodeState
{
    InMemory,
    Compressed(Vec<u8>),
    OnDisk(u32),
}

impl NodeState
{
    pub fn as_ref(&self) -> Option<u32>
    {
        match self {
            NodeState::OnDisk(x) => Some(*x),
            _ => None,
        }
    }

    pub fn on_disk(&self) -> bool
    {
        match self {
            NodeState::OnDisk(_) => true,
            _ => false,
        }
    }

    pub fn compressed(&self) -> bool
    {
        match self {
            NodeState::Compressed(_) => true,
            _ => false,
        }
    }

    pub fn in_memory(&self) -> bool
    {
        match self {
            NodeState::InMemory => true,
            _ => false,
        }
    }

    pub fn loc(&self) -> u32
    {
        match self {
            NodeState::OnDisk(x) => *x,
            _ => panic!("Node not on disk"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NodeDisk<K, V>
{
    pub is_root: bool,
    pub is_leaf: bool,
    pub state: NodeState,
    pub keys: Vec<K>,
    pub children: Option<Vec<Box<NodeDisk<K, V>>>>,
    pub values: Option<Vec<V>>,
}

impl<K: Key, V: Value> NodeDisk<K, V>
{
    fn encode_payload_to_writer<W>(&self, out_buf: &mut W) -> io::Result<()>
    where
        W: Write,
    {
        write_u8(out_buf, u8::from(self.is_leaf))?;

        let keys = bincode::encode_to_vec(&self.keys, payload_config())
            .map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "encode keys failed")
            })?;
        write_u8_len_vec(out_buf, &keys)?;

        if self.is_leaf {
            let values = bincode::encode_to_vec(
                self.values.as_ref().unwrap(),
                payload_config(),
            )
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "encode values failed",
                )
            })?;
            write_u8_len_vec(out_buf, &values)?;
            return Ok(());
        }

        let children = self.children.as_ref().unwrap();
        write_u32(out_buf, children.len() as u32)?;
        for child in children.iter() {
            write_u32(out_buf, child.state.as_ref().unwrap())?;
        }

        Ok(())
    }

    fn decode_payload_from_reader<R>(
        in_buf: &mut R,
        decode_delta: bool,
    ) -> io::Result<Self>
    where
        R: Read,
    {
        let is_leaf = read_u8(in_buf)? != 0;

        let keys_buf = read_u8_len_vec(in_buf)?;
        let mut keys: Vec<K> =
            bincode::decode_from_slice(&keys_buf, payload_config())
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "decode keys failed",
                    )
                })?
                .0;
        if decode_delta {
            delta_decode(&mut keys);
        }

        if is_leaf {
            let values_buf = read_u8_len_vec(in_buf)?;
            let values: Vec<V> =
                bincode::decode_from_slice(&values_buf, payload_config())
                    .map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "decode values failed",
                        )
                    })?
                    .0;

            return Ok(NodeDisk {
                is_root: false,
                is_leaf,
                state: NodeState::InMemory,
                keys,
                children: None,
                values: Some(values),
            });
        }

        let child_count = read_u32(in_buf)? as usize;
        let mut children = Vec::with_capacity(child_count);
        for _ in 0..child_count {
            children
                .push(Box::new(NodeDisk::<K, V>::from_loc(read_u32(in_buf)?)));
        }

        Ok(NodeDisk {
            is_root: false,
            is_leaf,
            state: NodeState::InMemory,
            keys,
            children: Some(children),
            values: None,
        })
    }

    fn from_reader_uncompressed<R>(
        in_buf: &mut R,
        decode_delta: bool,
    ) -> io::Result<Self>
    where
        R: Read,
    {
        Self::decode_payload_from_reader(in_buf, decode_delta)
    }

    fn from_reader_compressed<R>(
        in_buf: &mut R,
        compression: &CompressionConfig,
        decode_delta: bool,
    ) -> io::Result<Self>
    where
        R: Read,
    {
        let compressed_len = read_u32(in_buf)? as usize;
        let mut compressed = vec![0u8; compressed_len];
        in_buf.read_exact(&mut compressed)?;
        let decompressed =
            compression.decompress(&compressed).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("node decompress failed: {e}"),
                )
            })?;

        let mut cursor = io::Cursor::new(decompressed);
        Self::from_reader_uncompressed(&mut cursor, decode_delta)
    }

    pub fn from_loc(loc: u32) -> Self
    {
        NodeDisk {
            is_root: false,
            is_leaf: false,
            state: NodeState::OnDisk(loc),
            keys: Vec::new(),
            children: None,
            values: None,
        }
    }

    pub fn load<R>(
        &mut self,
        in_buf: &mut R,
        compression: &Option<CompressionConfig>,
        start: u64,
    ) where
        R: Read + Seek,
    {
        in_buf
            .seek(SeekFrom::Start(start + self.state.loc() as u64))
            .unwrap();

        *self = if compression.is_some() {
            Self::from_reader_compressed(
                in_buf,
                compression.as_ref().unwrap(),
                true,
            )
            .unwrap()
        } else {
            Self::from_reader_uncompressed(in_buf, true).unwrap()
        };
    }

    // todo: This doesn't work, need to account for compression better
    pub fn load_all<R>(
        &mut self,
        in_buf: &mut R,
        compression: &Option<CompressionConfig>,
        start: u64,
    ) where
        R: Read + Seek,
    {
        if self.state.on_disk() {
            self.load(in_buf, compression, start);
        }

        if !self.is_leaf {
            for child in self.children.as_mut().unwrap() {
                child.load_all(in_buf, &compression, start);
            }
        }

        self.state = NodeState::InMemory;
    }

    pub fn store_dummy<W>(
        &mut self,
        out_buf: &mut W,
        sample_sizes: &mut Vec<usize>,
    ) where
        W: Write + Seek,
    {
        // Make sure all the children are stored first...
        if !self.is_leaf {
            for child in self.children.as_mut().unwrap() {
                while !child.state.on_disk() {
                    child.store_dummy(out_buf, sample_sizes);
                }
            }
        }

        let cur_pos = out_buf.seek(SeekFrom::Current(0)).unwrap();
        // Don't store the root separately...
        if !self.is_root {
            delta_encode(&mut self.keys);
            let mut encoded = Vec::new();
            self.encode_payload_to_writer(&mut encoded).unwrap();
            out_buf.write_all(&encoded).unwrap();
            sample_sizes.push(encoded.len());

            self.state = NodeState::OnDisk(cur_pos as u32);
            self.children = None;
            self.values = None;
        }
    }

    pub fn store<W>(
        &mut self,
        out_buf: &mut W,
        compression: &Option<CompressionConfig>,
        start: u64,
    ) where
        W: Write + Seek,
    {
        // Make sure all the children are stored first...
        if !self.is_leaf {
            for child in self.children.as_mut().unwrap() {
                if !child.state.on_disk() {
                    child.store(out_buf, compression, start);
                }
            }
        }

        let cur_pos = out_buf.seek(SeekFrom::Current(0)).unwrap();
        // Don't store the root separately...
        if !self.is_root {
            if compression.is_some() {
                delta_encode(&mut self.keys);
                let mut encoded = Vec::new();
                self.encode_payload_to_writer(&mut encoded).unwrap();

                let compressed =
                    compression.as_ref().unwrap().compress(&encoded).unwrap();
                write_u32(out_buf, compressed.len() as u32).unwrap();
                out_buf.write_all(&compressed).unwrap();
                // log::debug!("Compressed size of
                // NodeDisk with {:?}: {}",
                // compression.as_ref().unwrap().
                // compression_type, size),
                self.state = NodeState::OnDisk(cur_pos as u32 - start as u32);
                self.children = None;
                self.values = None;
            } else {
                delta_encode(&mut self.keys);
                self.encode_payload_to_writer(out_buf).unwrap();

                self.state = NodeState::OnDisk(cur_pos as u32 - start as u32);
                self.children = None;
                self.values = None;
            }
        }
    }

    pub fn search<R>(
        &mut self,
        in_buf: &mut R,
        compression: &Option<CompressionConfig>,
        start: u64,
        key: &K,
    ) -> Option<V>
    where
        R: Read + Seek + Send + Sync,
    {
        if self.state.on_disk() {
            self.load(in_buf, compression, start);
        }

        // Optimization notes:
        // Binary search is a bit faster than linear search (even in --release
        // mode) and equal to using pulp's automatic dispatch
        let i = self.keys.binary_search(&key);

        if self.is_leaf {
            let i = match i {
                Ok(i) => i,
                Err(_) => return None,
            };

            Some(self.values.as_ref().unwrap()[i].clone())
        } else {
            let i = match i {
                Ok(i) => i.saturating_add(1),
                Err(i) => i,
            };

            self.children.as_mut().unwrap()[i].search(
                in_buf,
                compression,
                start,
                key,
            )
        }
    }

    pub fn children_stored_on_disk(&self) -> bool
    {
        if self.is_leaf {
            true
        } else {
            self.children
                .as_ref()
                .unwrap()
                .iter()
                .all(|x| x.state.on_disk())
        }
    }

    pub fn len(&self) -> Result<usize, &'static str>
    {
        if self.is_leaf {
            Ok(self.keys.len())
        } else {
            let mut len = 0;
            if self.children.is_none() {
                return Err("Children not loaded");
            }

            for i in 0..self.children.as_ref().unwrap().len() {
                len += self.children.as_ref().unwrap()[i].len()?;
            }

            Ok(len)
        }
    }
}

pub fn delta_encode<T>(values: &mut [T])
where
    T: Default + num::traits::Unsigned + Copy + SubAssign,
{
    let arch = Arch::new();

    arch.dispatch(|| {
        let mut prev: T = Default::default();
        for i in values {
            let tmp = *i;
            *i -= prev;
            prev = tmp;
        }
    });
}

pub fn delta_decode<T>(values: &mut [T])
where
    T: Default + num::traits::Unsigned + Copy + AddAssign,
{
    let arch = Arch::new();

    arch.dispatch(|| {
        let mut prev: T = Default::default();
        for i in values {
            *i += prev;
            prev = *i;
        }
    });
}

#[cfg(test)]
mod tests
{
    use super::*;

    use human_size::SpecificSize;
    use rand::prelude::*;

    #[test]
    fn node_storage()
    {
        let rng = thread_rng();
        // Get 128 random values
        let values: Vec<u32> = rng
            .sample_iter(rand::distributions::Standard)
            .take(128)
            .collect();

        let rng = thread_rng();
        let mut keys: Vec<u32> = rng
            .sample_iter(rand::distributions::Standard)
            .take(128)
            .collect();
        keys.sort();

        let mut node = NodeDisk {
            is_root: true,
            is_leaf: true,
            state: NodeState::InMemory,
            keys,
            children: None,
            values: Some(values),
        };

        let bincode_config =
            bincode::config::standard().with_variable_int_encoding();

        let mut buf = std::io::BufWriter::new(std::io::Cursor::new(Vec::new()));
        bincode::encode_into_std_write(&node.is_leaf, &mut buf, bincode_config)
            .unwrap();
        bincode::encode_into_std_write(&node.keys, &mut buf, bincode_config)
            .unwrap();
        bincode::encode_into_std_write(
            &node.values.as_ref().unwrap(),
            &mut buf,
            bincode_config,
        )
        .unwrap();
        let no_vbyte_len = buf.into_inner().unwrap().into_inner().len();

        let mut buf = std::io::BufWriter::new(std::io::Cursor::new(Vec::new()));
        node.store(&mut buf, &None, 0);

        let len = buf.into_inner().unwrap().into_inner().len();
        let size: SpecificSize<human_size::Kilobyte> =
            format!("{} B", len).parse().unwrap();

        println!("Node size: {}", size);

        let size: SpecificSize<human_size::Kilobyte> =
            format!("{} B", no_vbyte_len).parse().unwrap();
        println!("Node size (no vbyte): {}", size);
    }

    #[test]
    fn tree_create_dict()
    {
        let mut rng = thread_rng();

        let mut tree = FractalTreeBuild::new(2048, 8192);

        // Generate 1024 * 1024 random key value pairs

        for i in 0..1024 * 1024_u32 {
            let value = rng.gen::<u32>();

            tree.insert(i, value);
        }

        tree.insert(1, 1);
        tree.insert(u32::MAX - 1, u32::MAX - 1);
        tree.insert(u32::MAX / 2, u32::MAX / 2);

        let mut tree: FractalTreeDisk<u32, u32> = tree.into();

        let dict = tree.create_zstd_dict();
        println!("Dict size: {}", dict.len());

        let mut tree_no_compression = tree.clone();
        let out_buf = Vec::new();
        let mut out_buf = std::io::Cursor::new(out_buf);
        tree_no_compression.write_to_buffer(&mut out_buf).unwrap();
        println!("Size without compression: {}", out_buf.into_inner().len());

        let mut tree_compression = tree.clone();
        tree_compression.set_compression(libcompression::CompressionConfig {
            compression_type: libcompression::CompressionType::ZSTD,
            // compression_dict: Some(std::sync::Arc::new(dict)),
            compression_dict: None,
            compression_level: -1,
        });
        let out_buf = Vec::new();
        let mut out_buf = std::io::Cursor::new(out_buf);
        tree_compression.write_to_buffer(&mut out_buf).unwrap();
        println!("Size with compression: {}", out_buf.into_inner().len());

        let mut tree_dict = tree.clone();
        tree_dict.set_compression(libcompression::CompressionConfig {
            compression_type: libcompression::CompressionType::ZSTD,
            compression_dict: Some(dict),
            // compression_dict: None,
            compression_level: -1,
        });
        let out_buf = Vec::new();
        let mut out_buf = std::io::Cursor::new(out_buf);
        tree_dict.write_to_buffer(&mut out_buf).unwrap();
        println!(
            "Size with compression + dict: {}",
            out_buf.into_inner().len()
        );
    }

    #[test]
    fn tree_storage()
    {
        let mut rng = thread_rng();

        let mut tree = FractalTreeBuild::new(128, 256);

        // Generate 1024 * 1024 random key value pairs

        for _ in 0..1024 * 1024 {
            let key = rng.gen::<u32>();
            let value = rng.gen::<u32>();

            tree.insert(key, value);
        }

        // Guaranteed insert to try and find later
        tree.insert(1, 1);
        tree.insert(u32::MAX - 1, u32::MAX - 1);
        tree.insert(u32::MAX / 2, u32::MAX / 2);

        let mut tree: FractalTreeDisk<u32, u32> = tree.into();
        let orig_root_keys = tree.root.keys.clone();
        println!("Root keys: {:?}", orig_root_keys);

        let mut buf = std::io::BufWriter::new(std::io::Cursor::new(Vec::new()));
        let tree_loc = tree.write_to_buffer(&mut buf).unwrap();

        // --------------------------------------------
        // Load up the tree now

        let raw_vec = buf.into_inner().unwrap().into_inner();

        println!("Raw Vec Len: {}", raw_vec.len());

        let mut buf = std::io::BufReader::new(std::io::Cursor::new(raw_vec));

        buf.seek(SeekFrom::Start(tree_loc)).unwrap();
        let mut tree: FractalTreeDisk<u32, u32> =
            FractalTreeDisk::from_buffer(&mut buf, tree_loc).unwrap();
        assert!(tree.root.keys == orig_root_keys);

        let result = tree.search(&mut buf, &1);
        assert!(result.is_some());
        assert!(result.unwrap() == 1);

        let result = tree.search(&mut buf, &(u32::MAX - 1));
        assert!(result.is_some());
        assert!(result.unwrap() == u32::MAX - 1);

        let result = tree.search(&mut buf, &(u32::MAX / 2));
        assert!(result.is_some());
        assert!(result.unwrap() == u32::MAX / 2);

        let mut tree: FractalTreeBuild<u32, u64> =
            FractalTreeBuild::new(128, 256);
        for i in 0..1024 * 1024 {
            tree.insert(i, i as u64);
        }

        let mut tree: FractalTreeDisk<u32, u64> = tree.into();
        tree.set_compression(libcompression::CompressionConfig::default());
        let mut buffer =
            std::io::BufWriter::new(std::io::Cursor::new(Vec::new()));
        // Push some dummy bytes at the front
        buffer.write(&[0; 1024]).unwrap();

        let tree_loc = tree.write_to_buffer(&mut buffer).unwrap();
        let raw_vec = buffer.into_inner().unwrap().into_inner();
        let mut buf = std::io::BufReader::new(std::io::Cursor::new(raw_vec));

        let mut tree: FractalTreeDisk<u32, u64> =
            FractalTreeDisk::from_buffer(&mut buf, tree_loc).unwrap();

        let result = tree.search(&mut buf, &1);
        assert!(result.is_some());
    }

    #[ignore]
    #[test]
    /// This is mostly to see how large a very large tree is (in gigs,
    /// and megabytes)
    fn tree_large_storage()
    {
        let mut rng = thread_rng();

        let mut tree = FractalTreeBuild::new(128, 256);

        // Generate 1024 * 1024 random key value pairs

        for _ in 0..160 * 1024 * 1024 {
            let key = rng.gen::<u32>();
            let value = rng.gen::<u32>();

            tree.insert(key, value);
        }

        // Guaranteed insert to try and find later
        tree.insert(1, 1);
        tree.insert(u32::MAX - 1, u32::MAX - 1);
        tree.insert(u32::MAX / 2, u32::MAX / 2);

        let mut tree: FractalTreeDisk<u32, u32> = tree.into();
        let orig_root_keys = tree.root.keys.clone();

        let mut buf = std::io::BufWriter::new(std::io::Cursor::new(Vec::new()));
        let tree_loc = tree.write_to_buffer(&mut buf).unwrap();

        // --------------------------------------------
        // Load up the tree now

        let raw_vec = buf.into_inner().unwrap().into_inner();

        println!("Raw Vec Len: {}", raw_vec.len());
        let size2: SpecificSize<human_size::multiples::Gigabyte> =
            format!("{} B", raw_vec.len()).parse().unwrap();
        println!("Raw Vec Size: {}", size2);
        let size2: SpecificSize<human_size::multiples::Megabyte> =
            format!("{} B", raw_vec.len()).parse().unwrap();
        println!("Raw Vec Size: {}", size2);

        let mut buf = std::io::BufReader::new(std::io::Cursor::new(raw_vec));

        buf.seek(SeekFrom::Start(tree_loc)).unwrap();
        let mut tree: FractalTreeDisk<u32, u32> =
            FractalTreeDisk::from_buffer(&mut buf, tree_loc).unwrap();
        assert!(tree.root.keys == orig_root_keys);

        let result = tree.search(&mut buf, &1);
        assert!(result.is_some());
        assert!(result.unwrap() == 1);

        let result = tree.search(&mut buf, &(u32::MAX - 1));
        assert!(result.is_some());
        assert!(result.unwrap() == u32::MAX - 1);

        let result = tree.search(&mut buf, &(u32::MAX / 2));
        assert!(result.is_some());
        assert!(result.unwrap() == u32::MAX / 2);

        panic!();
    }
}
