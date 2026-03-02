pub mod build;
pub mod codec;
pub mod compression;
pub mod fixed_width;
pub mod libcompression;
pub mod paged_array;
pub mod search;
use std::io;

pub trait Key:
    'static + PartialOrd + PartialEq + Ord + Eq + std::fmt::Debug + Clone + Default
{
    fn encode_to_le(&self, out: &mut Vec<u8>) -> io::Result<()>;

    fn decode_from_le(bytes: &[u8], cursor: &mut usize) -> io::Result<Self>
    where
        Self: Sized;
}

pub trait Value: 'static + std::fmt::Debug + Clone
{
    fn encode_to_le(&self, out: &mut Vec<u8>) -> io::Result<()>;

    fn decode_from_le(bytes: &[u8], cursor: &mut usize) -> io::Result<Self>
    where
        Self: Sized;
}

impl Key for u32
{
    fn encode_to_le(&self, out: &mut Vec<u8>) -> io::Result<()>
    {
        out.extend_from_slice(&self.to_le_bytes());
        Ok(())
    }

    fn decode_from_le(bytes: &[u8], cursor: &mut usize) -> io::Result<Self>
    {
        read_u32(bytes, cursor).map(u32::from_le_bytes)
    }
}

impl Value for u32
{
    fn encode_to_le(&self, out: &mut Vec<u8>) -> io::Result<()>
    {
        out.extend_from_slice(&self.to_le_bytes());
        Ok(())
    }

    fn decode_from_le(bytes: &[u8], cursor: &mut usize) -> io::Result<Self>
    {
        read_u32(bytes, cursor).map(u32::from_le_bytes)
    }
}

impl Key for u64
{
    fn encode_to_le(&self, out: &mut Vec<u8>) -> io::Result<()>
    {
        out.extend_from_slice(&self.to_le_bytes());
        Ok(())
    }

    fn decode_from_le(bytes: &[u8], cursor: &mut usize) -> io::Result<Self>
    {
        read_u64(bytes, cursor).map(u64::from_le_bytes)
    }
}

impl Value for u64
{
    fn encode_to_le(&self, out: &mut Vec<u8>) -> io::Result<()>
    {
        out.extend_from_slice(&self.to_le_bytes());
        Ok(())
    }

    fn decode_from_le(bytes: &[u8], cursor: &mut usize) -> io::Result<Self>
    {
        read_u64(bytes, cursor).map(u64::from_le_bytes)
    }
}

impl Key for Vec<u8>
{
    fn encode_to_le(&self, out: &mut Vec<u8>) -> io::Result<()>
    {
        let len = u32::try_from(self.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "key length overflows u32",
            )
        })?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(self.as_slice());
        Ok(())
    }

    fn decode_from_le(bytes: &[u8], cursor: &mut usize) -> io::Result<Self>
    {
        let len = usize::try_from(u32::from_le_bytes(read_u32(bytes, cursor)?))
            .map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "u32 too large")
            })?;
        let end = cursor.checked_add(len).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "cursor overflow")
        })?;
        if end > bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "key data truncated",
            ));
        }
        let key = bytes[*cursor..end].to_vec();
        *cursor = end;
        Ok(key)
    }
}

pub use build::{
    BPlusPageMeta, BPlusTreeBuilder, BPlusTreeMeta, DuplicatePolicy,
};
pub use codec::{
    encode_front_coded_string_u32, encode_front_coded_string_u32_with_restart,
    find_front_coded_string_u32_value, FrontCodedStringU32PageDecoder,
};
pub use compression::*;
pub use search::{search_with_loader, SearchCursor, SearchFrame, SearchState};

pub(crate) fn read_u32(
    bytes: &[u8],
    cursor: &mut usize,
) -> io::Result<[u8; std::mem::size_of::<u32>()]>
{
    let end =
        cursor
            .checked_add(std::mem::size_of::<u32>())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "cursor overflow")
            })?;
    let slice = bytes.get(*cursor..end).ok_or_else(|| {
        io::Error::new(io::ErrorKind::UnexpectedEof, "buffer too short")
    })?;
    let mut out = [0u8; std::mem::size_of::<u32>()];
    out.copy_from_slice(slice);
    *cursor = end;
    Ok(out)
}

pub(crate) fn read_u64(
    bytes: &[u8],
    cursor: &mut usize,
) -> io::Result<[u8; std::mem::size_of::<u64>()]>
{
    let end =
        cursor
            .checked_add(std::mem::size_of::<u64>())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "cursor overflow")
            })?;
    let slice = bytes.get(*cursor..end).ok_or_else(|| {
        io::Error::new(io::ErrorKind::UnexpectedEof, "buffer too short")
    })?;
    let mut out = [0u8; std::mem::size_of::<u64>()];
    out.copy_from_slice(slice);
    *cursor = end;
    Ok(out)
}
