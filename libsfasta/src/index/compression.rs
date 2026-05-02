extern crate core_affinity;

use serde::{Deserialize, Serialize};

#[cfg(feature = "openzl")]
use std::ffi::CStr;
use std::{
    io::{self, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    thread::JoinHandle,
    time::Duration,
};

use lz4_flex::block::{compress_prepend_size, decompress_size_prepended};

use liblzma::read::{XzDecoder, XzEncoder};

pub const MAX_DECOMPRESS_SIZE: usize = 1024 * 1024 * 1024; // 1GB

use std::cell::RefCell;

struct ZstdCompressorState
{
    level: i32,
    dict: Option<Vec<u8>>,
    compressor: zstd::bulk::Compressor<'static>,
}

thread_local! {
    static ZSTD_COMPRESSOR: RefCell<ZstdCompressorState> = RefCell::new(
        ZstdCompressorState {
            level: 3,
            dict: None,
            compressor: zstd_encoder(3, &None),
        }
    );
    static ZSTD_DECOMPRESSOR: RefCell<zstd::bulk::Decompressor<'static>> = RefCell::new(zstd_decompressor(None));

    // NOTE: add local pool entries for additional codec backends as needed.
}

use crossbeam::{queue::ArrayQueue, utils::Backoff};
#[cfg(feature = "simd")]
use pulp::{Arch, Simd, WithSimd};

#[cfg(feature = "openzl")]
use rust_openzl_sys as openzl_sys;

#[derive(
    PartialEq,
    Eq,
    Debug,
    Clone,
    Copy,
    Default,
    bincode::Encode,
    bincode::Decode,
    Serialize,
    Deserialize,
)]
#[non_exhaustive]
/// Supported block codecs for `.sfasta` payloads and indexes.
pub enum CompressionType
{
    #[default]
    ZSTD, // 1 should be default compression ratio
    LZ4,      // 9 should be default compression ratio
    SNAPPY,   // Implemented
    GZIP,     // Implemented
    NONE,     // No Compression
    XZ,       // Implemented, 6 is default ratio
    BROTLI,   // Implemented, 6 is default
    BZIP2,    // Implemented
    OpenZL,   // OpenZL serial typed-compression graph
    RLE,      // Basic byte run-length encoding
    DeltaU32, // Delta + varint encoding for u32 streams
}

#[derive(
    PartialEq,
    Eq,
    Debug,
    Clone,
    Copy,
    Default,
    bincode::Encode,
    bincode::Decode,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
/// Optional reversible transform applied before block compression.
pub enum CompressionTransform
{
    /// No pre-compression transform.
    #[default]
    None,
    /// Pack A/C/G/T into 2 bits.
    Pack2Bit,
    /// Pack A/C/G/T densely and store sparse ambiguous bases
    /// separately.
    Pack2BitMasked,
    /// Pack A/C/G/T densely and store sparse `N` positions
    /// separately.
    Pack2BitNpos,
    /// Pack A/C/G/T/N/U into 3 bits.
    Pack3Bit,
}

impl CompressionTransform
{
    /// Returns the stable on-disk transform identifier.
    pub fn code(self) -> u8
    {
        match self {
            CompressionTransform::None => 0,
            CompressionTransform::Pack2Bit => 1,
            CompressionTransform::Pack3Bit => 2,
            CompressionTransform::Pack2BitMasked => 3,
            CompressionTransform::Pack2BitNpos => 4,
        }
    }

    /// Decodes a stored transform identifier.
    pub fn from_code(code: u8) -> std::io::Result<Self>
    {
        Ok(match code {
            0 => Self::None,
            1 => Self::Pack2Bit,
            2 => Self::Pack3Bit,
            3 => Self::Pack2BitMasked,
            4 => Self::Pack2BitNpos,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "unknown compression transform (legacy pack-RLE transforms removed)",
                ));
            }
        })
    }

    fn apply(&self, input: &[u8]) -> Result<Vec<u8>, std::io::Error>
    {
        match self {
            Self::None => Ok(input.to_vec()),
            Self::Pack2Bit => pack_nucleotides_2bit(input),
            Self::Pack2BitMasked => pack_nucleotides_2bit_masked(input),
            Self::Pack2BitNpos => pack_nucleotides_2bit_npos(input),
            Self::Pack3Bit => pack_nucleotides_3bit(input),
        }
    }

    fn reverse(&self, input: &[u8]) -> Result<Vec<u8>, std::io::Error>
    {
        match self {
            Self::None => Ok(input.to_vec()),
            Self::Pack2Bit => unpack_nucleotides_2bit(input),
            Self::Pack2BitMasked => unpack_nucleotides_2bit_masked(input),
            Self::Pack2BitNpos => unpack_nucleotides_2bit_npos(input),
            Self::Pack3Bit => unpack_nucleotides_3bit(input),
        }
    }
}

impl CompressionType
{
    /// Deterministic on-disk codec identifier.
    pub const fn code(self) -> u8
    {
        match self {
            CompressionType::NONE => 0,
            CompressionType::ZSTD => 1,
            CompressionType::LZ4 => 2,
            CompressionType::SNAPPY => 3,
            CompressionType::GZIP => 4,
            CompressionType::XZ => 5,
            CompressionType::BROTLI => 6,
            CompressionType::BZIP2 => 7,
            CompressionType::RLE => 8,
            CompressionType::DeltaU32 => 9,
            CompressionType::OpenZL => 10,
        }
    }

    /// Decode a deterministic codec identifier.
    pub fn from_code(code: u8) -> io::Result<Self>
    {
        Ok(match code {
            0 => CompressionType::NONE,
            1 => CompressionType::ZSTD,
            2 => CompressionType::LZ4,
            3 => CompressionType::SNAPPY,
            4 => CompressionType::GZIP,
            5 => CompressionType::XZ,
            6 => CompressionType::BROTLI,
            7 => CompressionType::BZIP2,
            8 => CompressionType::RLE,
            9 => CompressionType::DeltaU32,
            10 => CompressionType::OpenZL,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unsupported compression marker",
                ));
            }
        })
    }
}

fn pack_nucleotide_2bit(value: u8) -> std::io::Result<u8>
{
    match value.to_ascii_uppercase() {
        b'A' => Ok(0),
        b'C' => Ok(1),
        b'G' => Ok(2),
        b'T' => Ok(3),
        b'U' => Ok(3),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "2-bit pack requires A/C/G/T/U input",
        )),
    }
}

const fn ascii_upper_byte(value: u8) -> u8
{
    if value >= b'a' && value <= b'z' {
        value - 32
    } else {
        value
    }
}

const fn build_pack2_masked_code_table() -> [u8; 256]
{
    let mut table = [0u8; 256];
    let mut idx = 0usize;
    while idx < 256 {
        let upper = ascii_upper_byte(idx as u8);
        table[idx] = match upper {
            b'C' => 1,
            b'G' => 2,
            b'T' | b'U' => 3,
            _ => 0,
        };
        idx += 1;
    }
    table
}

const fn build_pack2_masked_upper_table() -> [u8; 256]
{
    let mut table = [0u8; 256];
    let mut idx = 0usize;
    while idx < 256 {
        table[idx] = ascii_upper_byte(idx as u8);
        idx += 1;
    }
    table
}

const fn build_pack2_masked_escape_table() -> [bool; 256]
{
    let mut table = [true; 256];
    let mut idx = 0usize;
    while idx < 256 {
        let upper = ascii_upper_byte(idx as u8);
        table[idx] = !matches!(upper, b'A' | b'C' | b'G' | b'T' | b'U');
        idx += 1;
    }
    table
}

const fn build_unpack2_quad_table() -> [[u8; 4]; 256]
{
    let mut table = [[b'A'; 4]; 256];
    let mut idx = 0usize;
    while idx < 256 {
        let byte = idx as u8;
        table[idx] = [
            unpack_nucleotide_2bit((byte >> 6) & 0x03),
            unpack_nucleotide_2bit((byte >> 4) & 0x03),
            unpack_nucleotide_2bit((byte >> 2) & 0x03),
            unpack_nucleotide_2bit(byte & 0x03),
        ];
        idx += 1;
    }
    table
}

const PACK2_MASKED_CODE_TABLE: [u8; 256] = build_pack2_masked_code_table();
const PACK2_MASKED_UPPER_TABLE: [u8; 256] = build_pack2_masked_upper_table();
const PACK2_MASKED_ESCAPE_TABLE: [bool; 256] =
    build_pack2_masked_escape_table();
const UNPACK2_QUAD_TABLE: [[u8; 4]; 256] = build_unpack2_quad_table();

const fn unpack_nucleotide_2bit(value: u8) -> u8
{
    match value {
        0 => b'A',
        1 => b'C',
        2 => b'G',
        _ => b'T',
    }
}

fn pack_nucleotide_3bit(value: u8) -> std::io::Result<u8>
{
    match value.to_ascii_uppercase() {
        b'A' => Ok(0),
        b'C' => Ok(1),
        b'G' => Ok(2),
        b'T' => Ok(3),
        b'U' => Ok(3),
        b'N' => Ok(4),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "3-bit pack requires A/C/G/T/N/U input",
        )),
    }
}

fn unpack_nucleotide_3bit(value: u8) -> u8
{
    match value {
        0 => b'A',
        1 => b'C',
        2 => b'G',
        3 => b'T',
        _ => b'N',
    }
}

fn pack_nucleotides_2bit(input: &[u8]) -> Result<Vec<u8>, std::io::Error>
{
    let mut output =
        Vec::with_capacity(4 + (input.len() / 2).saturating_add(1));
    output.extend_from_slice(
        &(u32::try_from(input.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "input too long for 2-bit packing",
            )
        })?)
        .to_le_bytes(),
    );

    if input.is_empty() {
        return Ok(output);
    }

    let mut bit_buffer: u16 = 0;
    let mut bit_count: u8 = 0;

    for &value in input.iter() {
        let code = pack_nucleotide_2bit(value)?;
        bit_buffer = (bit_buffer << 2) | u16::from(code);
        bit_count += 2;

        if bit_count >= 8 {
            let shift = bit_count - 8;
            output.push(((bit_buffer >> shift) & 0xFF) as u8);
            bit_count = 0;
            bit_buffer = 0;
        }
    }

    if bit_count > 0 {
        output.push((bit_buffer << (8 - bit_count)) as u8);
    }

    Ok(output)
}

fn unpack_nucleotides_2bit(input: &[u8]) -> Result<Vec<u8>, std::io::Error>
{
    if input.len() < std::mem::size_of::<u32>() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "2-bit packed stream missing length prefix",
        ));
    }

    let mut cursor = 0usize;
    let len = usize::try_from(u32::from_le_bytes([
        input[cursor],
        input[cursor + 1],
        input[cursor + 2],
        input[cursor + 3],
    ]))
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "2-bit packed length does not fit in usize",
        )
    })?;
    cursor += 4;

    let mut output = Vec::with_capacity(len);
    if len == 0 {
        return Ok(output);
    }

    let mut bit_buffer: u16 = 0;
    let mut bit_count: u8 = 0;

    for _ in 0..len {
        while bit_count < 2 {
            if cursor >= input.len() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "2-bit packed stream truncated",
                ));
            }

            bit_buffer = (bit_buffer << 8) | u16::from(input[cursor]);
            cursor += 1;
            bit_count = bit_count.saturating_add(8);
        }

        bit_count -= 2;
        let code = ((bit_buffer >> bit_count) & 0x03) as u8;
        output.push(unpack_nucleotide_2bit(code));
    }

    Ok(output)
}

fn pack_nucleotides_2bit_masked(input: &[u8])
-> Result<Vec<u8>, std::io::Error>
{
    let mut output =
        Vec::with_capacity(8 + (input.len() / 2).saturating_add(1));
    output.extend_from_slice(
        &(u32::try_from(input.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "input too long for masked 2-bit packing",
            )
        })?)
        .to_le_bytes(),
    );

    let mut escapes = Vec::new();
    output.reserve(input.len().div_ceil(4));
    pack_nucleotides_2bit_masked_fast(input, &mut output, &mut escapes)?;

    output.extend_from_slice(
        &(u32::try_from(escapes.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "too many masked 2-bit escapes",
            )
        })?)
        .to_le_bytes(),
    );

    let mut prev_index = 0u32;
    for (idx, base) in escapes {
        encode_varint_u64(
            u64::from(idx.saturating_sub(prev_index)),
            &mut output,
        );
        output.push(base);
        prev_index = idx;
    }

    Ok(output)
}

fn pack_nucleotides_2bit_masked_fast(
    input: &[u8],
    packed: &mut Vec<u8>,
    escapes: &mut Vec<(u32, u8)>,
) -> Result<(), std::io::Error>
{
    #[cfg(all(feature = "simd", not(target_arch = "wasm32")))]
    {
        Arch::new().dispatch(Pack2BitMaskedOp {
            input,
            packed,
            escapes,
        })
    }

    #[cfg(any(not(feature = "simd"), target_arch = "wasm32"))]
    {
        pack_nucleotides_2bit_masked_scalar(input, 0, packed, escapes)
    }
}

#[cfg(feature = "simd")]
struct Pack2BitMaskedOp<'a>
{
    input: &'a [u8],
    packed: &'a mut Vec<u8>,
    escapes: &'a mut Vec<(u32, u8)>,
}

#[cfg(feature = "simd")]
impl WithSimd for Pack2BitMaskedOp<'_>
{
    type Output = Result<(), std::io::Error>;

    fn with_simd<S: Simd>(self, _simd: S) -> Self::Output
    {
        if S::U8_LANES >= 32 {
            pack_nucleotides_2bit_masked_chunked::<32>(
                self.input,
                self.packed,
                self.escapes,
            )
        } else if S::U8_LANES >= 16 {
            pack_nucleotides_2bit_masked_chunked::<16>(
                self.input,
                self.packed,
                self.escapes,
            )
        } else if S::U8_LANES >= 8 {
            pack_nucleotides_2bit_masked_chunked::<8>(
                self.input,
                self.packed,
                self.escapes,
            )
        } else {
            pack_nucleotides_2bit_masked_scalar(
                self.input,
                0,
                self.packed,
                self.escapes,
            )
        }
    }
}

#[cfg(feature = "simd")]
fn pack_nucleotides_2bit_masked_chunked<const N: usize>(
    input: &[u8],
    packed: &mut Vec<u8>,
    escapes: &mut Vec<(u32, u8)>,
) -> Result<(), std::io::Error>
{
    let (chunks, remainder) = pulp::as_arrays::<N, _>(input);
    let mut base_index = 0usize;
    for chunk in chunks {
        pack_nucleotides_2bit_masked_scalar(
            chunk, base_index, packed, escapes,
        )?;
        base_index += N;
    }
    if !remainder.is_empty() {
        pack_nucleotides_2bit_masked_scalar(
            remainder, base_index, packed, escapes,
        )?;
    }
    Ok(())
}

fn pack_nucleotides_2bit_masked_scalar(
    input: &[u8],
    base_index: usize,
    packed: &mut Vec<u8>,
    escapes: &mut Vec<(u32, u8)>,
) -> Result<(), std::io::Error>
{
    for (group_idx, group) in input.chunks(4).enumerate() {
        let mut byte = 0u8;
        for (lane, &value) in group.iter().enumerate() {
            let index = value as usize;
            byte |= PACK2_MASKED_CODE_TABLE[index] << (6 - (lane as u8 * 2));
            if PACK2_MASKED_ESCAPE_TABLE[index] {
                let absolute_index = base_index
                    .checked_add(group_idx * 4 + lane)
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "masked 2-bit escape index overflow",
                        )
                    })?;
                escapes.push((
                    u32::try_from(absolute_index).map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "masked 2-bit escape index overflow",
                        )
                    })?,
                    PACK2_MASKED_UPPER_TABLE[index],
                ));
            }
        }
        packed.push(byte);
    }

    Ok(())
}

fn unpack_nucleotides_2bit_masked(
    input: &[u8],
) -> Result<Vec<u8>, std::io::Error>
{
    if input.len() < (std::mem::size_of::<u32>() * 2) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "masked 2-bit stream too small",
        ));
    }

    let mut cursor = 0usize;
    let len = usize::try_from(u32::from_le_bytes([
        input[cursor],
        input[cursor + 1],
        input[cursor + 2],
        input[cursor + 3],
    ]))
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "masked 2-bit length does not fit in usize",
        )
    })?;
    cursor += 4;

    let packed_len = len.div_ceil(4);
    let packed_end = cursor.checked_add(packed_len).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "masked 2-bit packed length overflow",
        )
    })?;
    if packed_end + 4 > input.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "masked 2-bit stream truncated",
        ));
    }

    let mut output = unpack_nucleotides_2bit_masked_fast(&input[..packed_end])?;
    cursor = packed_end;

    let escape_count = usize::try_from(u32::from_le_bytes([
        input[cursor],
        input[cursor + 1],
        input[cursor + 2],
        input[cursor + 3],
    ]))
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "masked 2-bit escape count does not fit in usize",
        )
    })?;
    cursor += 4;

    let mut absolute_index = 0u32;
    for _ in 0..escape_count {
        let delta = decode_varint_u64(input, &mut cursor)?;
        absolute_index = absolute_index
            .checked_add(u32::try_from(delta).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "masked 2-bit escape delta overflow",
                )
            })?)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "masked 2-bit escape index overflow",
                )
            })?;
        if cursor >= input.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "masked 2-bit escape base truncated",
            ));
        }
        let idx = usize::try_from(absolute_index).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "masked 2-bit escape index does not fit usize",
            )
        })?;
        if idx >= output.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "masked 2-bit escape index out of bounds",
            ));
        }
        output[idx] = input[cursor];
        cursor += 1;
    }

    Ok(output)
}

fn unpack_nucleotides_2bit_masked_fast(
    input: &[u8],
) -> Result<Vec<u8>, std::io::Error>
{
    if input.len() < std::mem::size_of::<u32>() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "2-bit packed stream missing length prefix",
        ));
    }

    let len = usize::try_from(u32::from_le_bytes([
        input[0], input[1], input[2], input[3],
    ]))
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "2-bit packed length does not fit in usize",
        )
    })?;

    let packed = &input[4..];
    let mut output = Vec::with_capacity(len);

    #[cfg(all(feature = "simd", not(target_arch = "wasm32")))]
    {
        Arch::new().dispatch(|| {
            let (chunks, remainder) = pulp::as_arrays::<32, _>(packed);
            for chunk in chunks {
                for &byte in chunk {
                    output
                        .extend_from_slice(&UNPACK2_QUAD_TABLE[byte as usize]);
                }
            }
            for &byte in remainder {
                output.extend_from_slice(&UNPACK2_QUAD_TABLE[byte as usize]);
            }
        });
    }

    #[cfg(any(not(feature = "simd"), target_arch = "wasm32"))]
    {
        for &byte in packed {
            output.extend_from_slice(&UNPACK2_QUAD_TABLE[byte as usize]);
        }
    }

    output.truncate(len);
    Ok(output)
}

fn pack_nucleotides_2bit_npos(input: &[u8]) -> Result<Vec<u8>, std::io::Error>
{
    let mut output =
        Vec::with_capacity(8 + (input.len() / 2).saturating_add(1));
    output.extend_from_slice(
        &(u32::try_from(input.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "input too long for N-position 2-bit packing",
            )
        })?)
        .to_le_bytes(),
    );

    let mut n_positions = Vec::new();
    output.reserve(input.len().div_ceil(4));
    for (group_idx, group) in input.chunks(4).enumerate() {
        let mut byte = 0u8;
        for (lane, &value) in group.iter().enumerate() {
            let upper = ascii_upper_byte(value);
            let code = match upper {
                b'A' => 0,
                b'C' => 1,
                b'G' => 2,
                b'T' => 3,
                b'N' => {
                    let absolute_index = group_idx
                        .checked_mul(4)
                        .and_then(|x| x.checked_add(lane))
                        .ok_or_else(|| {
                            std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                "N-position index overflow",
                            )
                        })?;
                    n_positions.push(u32::try_from(absolute_index).map_err(
                        |_| {
                            std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                "N-position index overflow",
                            )
                        },
                    )?);
                    0
                }
                b'U' => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "N-position 2-bit pack does not preserve U/RNA bases",
                    ));
                }
                _ => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "N-position 2-bit pack requires A/C/G/T/N input",
                    ));
                }
            };
            byte |= code << (6 - (lane as u8 * 2));
        }
        output.push(byte);
    }

    output.extend_from_slice(
        &(u32::try_from(n_positions.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "too many N positions",
            )
        })?)
        .to_le_bytes(),
    );

    let mut prev_index = 0u32;
    for idx in n_positions {
        encode_varint_u64(
            u64::from(idx.saturating_sub(prev_index)),
            &mut output,
        );
        prev_index = idx;
    }

    Ok(output)
}

fn unpack_nucleotides_2bit_npos(input: &[u8])
-> Result<Vec<u8>, std::io::Error>
{
    if input.len() < (std::mem::size_of::<u32>() * 2) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "N-position 2-bit stream too small",
        ));
    }

    let mut cursor = 0usize;
    let len = usize::try_from(u32::from_le_bytes([
        input[cursor],
        input[cursor + 1],
        input[cursor + 2],
        input[cursor + 3],
    ]))
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "N-position 2-bit length does not fit in usize",
        )
    })?;
    cursor += 4;

    let packed_len = len.div_ceil(4);
    let packed_end = cursor.checked_add(packed_len).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "N-position 2-bit packed length overflow",
        )
    })?;
    if packed_end + 4 > input.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "N-position 2-bit stream truncated",
        ));
    }

    let mut output = unpack_nucleotides_2bit_masked_fast(&input[..packed_end])?;
    cursor = packed_end;

    let n_count = usize::try_from(u32::from_le_bytes([
        input[cursor],
        input[cursor + 1],
        input[cursor + 2],
        input[cursor + 3],
    ]))
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "N-position count does not fit in usize",
        )
    })?;
    cursor += 4;

    let mut absolute_index = 0u32;
    for _ in 0..n_count {
        let delta = decode_varint_u64(input, &mut cursor)?;
        absolute_index = absolute_index
            .checked_add(u32::try_from(delta).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "N-position delta overflow",
                )
            })?)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "N-position index overflow",
                )
            })?;
        let idx = usize::try_from(absolute_index).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "N-position index does not fit usize",
            )
        })?;
        if idx >= output.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "N-position index out of bounds",
            ));
        }
        output[idx] = b'N';
    }

    Ok(output)
}

fn pack_nucleotides_3bit(input: &[u8]) -> Result<Vec<u8>, std::io::Error>
{
    let mut output = Vec::with_capacity(4 + (input.len() * 3).div_ceil(8));
    output.extend_from_slice(
        &(u32::try_from(input.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "input too long for 3-bit packing",
            )
        })?)
        .to_le_bytes(),
    );

    if input.is_empty() {
        return Ok(output);
    }

    let mut bit_buffer: u32 = 0;
    let mut bit_count: u8 = 0;

    for &value in input.iter() {
        let code = pack_nucleotide_3bit(value)?;
        bit_buffer = (bit_buffer << 3) | u32::from(code);
        bit_count += 3;

        while bit_count >= 8 {
            let shift = bit_count - 8;
            output.push(((bit_buffer >> shift) & 0xFF) as u8);
            bit_count -= 8;
            bit_buffer &= (1u32 << bit_count) - 1;
        }
    }

    if bit_count > 0 {
        output.push((bit_buffer << (8 - bit_count)) as u8);
    }

    Ok(output)
}

fn unpack_nucleotides_3bit(input: &[u8]) -> Result<Vec<u8>, std::io::Error>
{
    if input.len() < std::mem::size_of::<u32>() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "3-bit packed stream missing length prefix",
        ));
    }

    let mut cursor = 0usize;
    let len = usize::try_from(u32::from_le_bytes([
        input[cursor],
        input[cursor + 1],
        input[cursor + 2],
        input[cursor + 3],
    ]))
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "3-bit packed length does not fit in usize",
        )
    })?;
    cursor += 4;

    let mut output = Vec::with_capacity(len);
    if len == 0 {
        return Ok(output);
    }

    let mut bit_buffer: u32 = 0;
    let mut bit_count: u8 = 0;

    for _ in 0..len {
        while bit_count < 3 {
            if cursor >= input.len() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "3-bit packed stream truncated",
                ));
            }

            bit_buffer = (bit_buffer << 8) | u32::from(input[cursor]);
            cursor += 1;
            bit_count = bit_count.saturating_add(8);
        }

        bit_count -= 3;
        let code = ((bit_buffer >> bit_count) & 0x07) as u8;
        output.push(unpack_nucleotide_3bit(code));
    }

    Ok(output)
}

#[inline]
fn encode_varint_u64(mut value: u64, out: &mut Vec<u8>)
{
    while value >= 0x80 {
        out.push(((value & 0x7f) as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

#[inline]
fn decode_varint_u64(input: &[u8], cursor: &mut usize) -> std::io::Result<u64>
{
    let mut value = 0u64;
    let mut shift = 0u32;

    loop {
        if *cursor >= input.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "truncated varint",
            ));
        }

        let byte = input[*cursor];
        *cursor += 1;

        if shift >= 63 && byte & 0x80 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "varint overflow",
            ));
        }

        value |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

#[inline]
fn zigzag_encode_i64(value: i64) -> u64
{
    ((value << 1) ^ (value >> 63)) as u64
}

#[inline]
fn zigzag_decode_u64(value: u64) -> i64
{
    ((value >> 1) as i64) ^ -((value & 1) as i64)
}

#[cfg(feature = "openzl")]
fn openzl_report_error(
    report: openzl_sys::ZL_Report,
    cctx: *const openzl_sys::ZL_CCtx,
) -> std::io::Error
{
    let code = openzl_sys::report_code(report);
    let name = unsafe {
        CStr::from_ptr(openzl_sys::openzl_error_code_to_string(code))
            .to_string_lossy()
            .into_owned()
    };

    let mut context = String::new();
    if !cctx.is_null() {
        let ctx =
            unsafe { openzl_sys::openzl_cctx_error_context(cctx, report) };
        if !ctx.is_null() {
            let raw_context = unsafe { CStr::from_ptr(ctx) };
            context = raw_context.to_string_lossy().into_owned();
        }
    }

    if context.is_empty() {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("OpenZL compression error {code}: {name}"),
        )
    } else {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("OpenZL compression error {code}: {name}: {context}"),
        )
    }
}

#[cfg(feature = "openzl")]
fn compress_with_openzl_level(
    bytes: &[u8],
    compression_level: i32,
) -> Result<Vec<u8>, std::io::Error>
{
    let cctx = unsafe { openzl_sys::ZL_CCtx_create() };
    if cctx.is_null() {
        return Err(std::io::Error::other(
            "OpenZL compression context allocation failed",
        ));
    }

    unsafe {
        let set_format = openzl_sys::ZL_CCtx_setParameter(
            cctx,
            openzl_sys::ZL_CParam::ZL_CParam_formatVersion,
            21,
        );
        if openzl_sys::report_is_error(set_format) {
            let err = openzl_report_error(set_format, cctx);
            openzl_sys::ZL_CCtx_free(cctx);
            return Err(err);
        }

        if compression_level != 0 {
            let set_level = openzl_sys::ZL_CCtx_setParameter(
                cctx,
                openzl_sys::ZL_CParam::ZL_CParam_compressionLevel,
                compression_level,
            );
            if openzl_sys::report_is_error(set_level) {
                let err = openzl_report_error(set_level, cctx);
                openzl_sys::ZL_CCtx_free(cctx);
                return Err(err);
            }
        }

        let mut output =
            vec![0u8; openzl_sys::openzl_compress_bound(bytes.len())];

        let compressed = openzl_sys::ZL_CCtx_compress(
            cctx,
            output.as_mut_ptr() as *mut _,
            output.len(),
            bytes.as_ptr() as *const _,
            bytes.len(),
        );

        if openzl_sys::report_is_error(compressed) {
            let err = openzl_report_error(compressed, cctx);
            openzl_sys::ZL_CCtx_free(cctx);
            return Err(err);
        }

        let n = openzl_sys::report_value(compressed);
        output.truncate(n);
        openzl_sys::ZL_CCtx_free(cctx);
        Ok(output)
    }
}

fn compress_rle(input: &[u8]) -> Vec<u8>
{
    if input.is_empty() {
        return Vec::new();
    }

    let mut output = Vec::with_capacity(input.len());
    let mut pos = 0usize;

    while pos < input.len() {
        let mut run_len = 1usize;
        while pos + run_len < input.len()
            && input[pos + run_len] == input[pos]
            && run_len < 128
        {
            run_len += 1;
        }

        // Prefer RLE for runs of 4+ bytes.
        if run_len >= 4 {
            let mut remaining = run_len;
            while remaining > 0 {
                let chunk = remaining.min(128);
                output.push(0x80 | (chunk - 1) as u8);
                output.push(input[pos]);
                remaining -= chunk;
            }
            pos += run_len;
            continue;
        }

        let mut literal_len = run_len;
        pos += run_len;

        while pos < input.len() && literal_len < 128 {
            let mut next_run_len = 1usize;
            while pos + next_run_len < input.len()
                && input[pos + next_run_len] == input[pos]
                && next_run_len < 128
            {
                next_run_len += 1;
            }
            if next_run_len >= 4 {
                break;
            }
            literal_len += next_run_len;
            pos += next_run_len;
        }

        let mut written = 0usize;
        while written < literal_len {
            let chunk = (literal_len - written).min(128);
            output.push((chunk - 1) as u8);
            output.extend_from_slice(
                &input[pos - literal_len + written
                    ..pos - literal_len + written + chunk],
            );
            written += chunk;
        }
    }

    output
}

fn decompress_rle(input: &[u8]) -> std::io::Result<Vec<u8>>
{
    let mut output = Vec::new();
    let mut pos = 0usize;

    while pos < input.len() {
        let header = input[pos];
        pos += 1;
        let len = (header as usize & 0x7f) + 1;

        if header & 0x80 == 0 {
            if pos + len > input.len() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "truncated RLE literal block",
                ));
            }

            output.extend_from_slice(&input[pos..pos + len]);
            pos += len;
        } else {
            if pos >= input.len() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "truncated RLE run block",
                ));
            }

            let byte = input[pos];
            pos += 1;
            output.extend(std::iter::repeat_n(byte, len));
        }
    }

    Ok(output)
}

fn compress_delta_u32(input: &[u8]) -> std::io::Result<Vec<u8>>
{
    if !input.len().is_multiple_of(4) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "DeltaU32 input length is not a multiple of 4",
        ));
    }

    let mut out = Vec::with_capacity(input.len());
    if input.is_empty() {
        return Ok(out);
    }

    let mut first_value = [0u8; 4];
    first_value.copy_from_slice(&input[0..4]);
    let first = u32::from_le_bytes(first_value) as i64;
    encode_varint_u64(first as u64, &mut out);

    let mut previous = first;
    let mut idx = 4usize;
    while idx < input.len() {
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(&input[idx..idx + 4]);
        let current = u32::from_le_bytes(bytes) as i64;
        let delta = current - previous;
        encode_varint_u64(zigzag_encode_i64(delta), &mut out);
        previous = current;
        idx += 4;
    }

    Ok(out)
}

fn decompress_delta_u32(input: &[u8]) -> std::io::Result<Vec<u8>>
{
    if input.is_empty() {
        return Ok(Vec::new());
    }

    let mut cursor = 0usize;
    let mut out = Vec::new();

    let first = decode_varint_u64(input, &mut cursor)?;
    if first > u32::MAX as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "DeltaU32 first value exceeds u32",
        ));
    }
    let mut previous = first as i64;
    out.extend_from_slice(&(first as u32).to_le_bytes());

    while cursor < input.len() {
        let delta = zigzag_decode_u64(decode_varint_u64(input, &mut cursor)?);
        let current = previous.checked_add(delta).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "DeltaU32 overflow while reconstructing stream",
            )
        })?;
        if !(0..=u32::MAX as i64).contains(&current) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "DeltaU32 value out of range",
            ));
        }
        previous = current;
        out.extend_from_slice(&(current as u32).to_le_bytes());
    }

    Ok(out)
}

#[derive(Debug, Clone)]
/// Output produced by background compression workers.
pub struct OutputBlock
{
    /// Encoded block payload.
    pub data: Vec<u8>,
    /// Shared location slot updated when the block is written out.
    pub location: Arc<AtomicU64>,
}

#[derive(
    Debug,
    Clone,
    bincode::Encode,
    bincode::Decode,
    Serialize,
    Deserialize,
    Eq,
    PartialEq,
)]
pub struct CompressionConfig
{
    /// Compression codec used after any pre-transform.
    pub compression_type: CompressionType,
    /// Codec-specific compression level.
    pub compression_level: i8,
    /// Optional reversible transform applied before compression.
    #[serde(default)]
    pub pre_compression_transform: CompressionTransform,

    /// Optional codec dictionary bytes.
    #[serde(skip)]
    pub compression_dict: Option<Vec<u8>>,
}

impl Default for CompressionConfig
{
    fn default() -> Self
    {
        Self::new()
    }
}

impl CompressionConfig
{
    /// Returns the library default compression config.
    pub const fn new() -> Self
    {
        Self {
            compression_type: CompressionType::ZSTD,
            compression_level: 3,
            pre_compression_transform: CompressionTransform::None,
            compression_dict: None,
        }
    }

    /// Sets the codec family.
    pub const fn with_compression_type(
        mut self,
        compression_type: CompressionType,
    ) -> Self
    {
        self.compression_type = compression_type;
        self
    }

    /// Sets the codec level, clamping invalid levels to the codec
    /// range.
    pub fn with_compression_level(mut self, compression_level: i8) -> Self
    {
        self.compression_level = compression_level;
        match self.check_compression_level() {
            Ok(_) => (),
            Err(x) => {
                log::warn!(
                    "Compression level {} is out of range for {:?}. Setting to {}",
                    compression_level,
                    self.compression_type,
                    x
                );
                self.compression_level = x;
            }
        };
        self
    }

    /// Attaches an optional codec dictionary.
    pub fn with_compression_dict(
        mut self,
        compression_dict: Option<Vec<u8>>,
    ) -> Self
    {
        self.compression_dict = compression_dict;
        self
    }

    /// Sets the transform applied before compression.
    pub fn with_pre_compression_transform(
        mut self,
        pre_compression_transform: CompressionTransform,
    ) -> Self
    {
        self.pre_compression_transform = pre_compression_transform;
        self
    }

    /// Validates the configured codec level for the current codec.
    pub fn check_compression_level(&self) -> Result<(), i8>
    {
        let (min, max) = self.compression_type.compression_level_range();
        if self.compression_level < min {
            Err(min)
        } else if self.compression_level > max {
            Err(max)
        } else {
            Ok(())
        }
    }

    /// Currently used by index/store block compression paths.
    /// NOTE: transform/compression behavior is validated by caller
    /// contracts.
    ///
    /// Returns a newly allocated encoded block.
    pub fn compress(&self, bytes: &[u8]) -> Result<Vec<u8>, std::io::Error>
    {
        let transformed = self.pre_compression_transform.apply(bytes)?;

        match self.compression_type {
            CompressionType::ZSTD => ZSTD_COMPRESSOR.with_borrow_mut(|state| {
                let level = self.compression_level as i32;
                if state.level != level
                    || state.dict.as_ref() != self.compression_dict.as_ref()
                {
                    state.level = level;
                    state.dict = self.compression_dict.clone();
                    state.compressor =
                        zstd_encoder(level, &self.compression_dict);
                }
                state.compressor.compress(&transformed)
            }),
            CompressionType::LZ4 => Ok(compress_prepend_size(&transformed)),
            CompressionType::NONE => {
                log::debug!(
                    "Compress called for none, which involes copying bytes. Prefer not to use it!"
                );
                Ok(transformed.to_vec())
            }
            CompressionType::BROTLI => {
                let mut output = Vec::with_capacity(transformed.len());
                let mut compressor = brotli::CompressorWriter::new(
                    &mut output,
                    8192,
                    self.compression_level as u32,
                    22,
                );
                compressor
                    .write_all(&transformed)
                    .expect("Unable to compress with Brotli");
                compressor.flush().expect("Unable to flush Brotli");
                drop(compressor);
                Ok(output)
            }
            CompressionType::XZ => {
                let mut output = Vec::with_capacity(transformed.len());
                let mut compressor = XzEncoder::new(
                    std::io::Cursor::new(&transformed),
                    self.compression_level as u32,
                );
                compressor
                    .read_to_end(&mut output)
                    .expect("Unable to compress with XZ");
                Ok(output)
            }
            CompressionType::SNAPPY => {
                let mut output = Vec::with_capacity(transformed.len());
                let mut compressor =
                    snap::write::FrameEncoder::new(&mut output);
                compressor
                    .write_all(&transformed)
                    .expect("Unable to compress with Snappy");
                compressor.into_inner().unwrap();
                Ok(output)
            }
            CompressionType::GZIP => {
                let mut output = Vec::with_capacity(transformed.len());
                let mut compressor = flate2::write::GzEncoder::new(
                    &mut output,
                    flate2::Compression::new(self.compression_level as u32),
                );
                compressor
                    .write_all(&transformed)
                    .expect("Unable to compress with GZIP");
                compressor.finish().unwrap();
                Ok(output)
            }
            CompressionType::BZIP2 => {
                let mut output = Vec::with_capacity(transformed.len());
                let mut compressor = bzip2::write::BzEncoder::new(
                    &mut output,
                    bzip2::Compression::new(self.compression_level as u32),
                );
                compressor.write_all(&transformed).map_err(|err| {
                    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
                })?;
                compressor.finish().map_err(|err| {
                    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
                })?;
                Ok(output)
            }
            #[cfg(feature = "openzl")]
            CompressionType::OpenZL => compress_with_openzl_level(
                &transformed,
                self.compression_level as i32,
            ),
            #[cfg(not(feature = "openzl"))]
            CompressionType::OpenZL => {
                panic!("openzl compression requires the `openzl` feature");
            }
            CompressionType::RLE => Ok(compress_rle(&transformed)),
            CompressionType::DeltaU32 => compress_delta_u32(&transformed),
        }
    }

    /// Decodes an encoded block into a freshly allocated buffer.
    pub fn decompress(&self, bytes: &[u8]) -> Result<Vec<u8>, std::io::Error>
    {
        let decompressed = match self.compression_type {
            CompressionType::ZSTD => {
                if let Some(dict) = &self.compression_dict {
                    zstd_decompressor(Some(dict))
                        .decompress(bytes, MAX_DECOMPRESS_SIZE)
                } else {
                    ZSTD_DECOMPRESSOR.with_borrow_mut(|zstd_decompressor| {
                        zstd_decompressor.decompress(bytes, MAX_DECOMPRESS_SIZE)
                    })
                }
            }
            CompressionType::LZ4 => {
                Ok(decompress_size_prepended(bytes).unwrap())
            }
            CompressionType::NONE => {
                log::debug!(
                    "Decompress called for none, which involes copying bytes. Prefer not to use it!"
                );
                Ok(bytes.to_vec())
            }
            CompressionType::BROTLI => {
                let mut output = Vec::with_capacity(bytes.len());
                let mut decompressor =
                    brotli::Decompressor::new(bytes, bytes.len());
                decompressor
                    .read_to_end(&mut output)
                    .expect("Unable to decompress with Brotli");
                Ok(output)
            }
            CompressionType::XZ => {
                let mut output = Vec::with_capacity(bytes.len());
                let mut decompressor = XzDecoder::new(bytes);
                decompressor
                    .read_to_end(&mut output)
                    .expect("Unable to decompress with XZ");
                Ok(output)
            }
            CompressionType::SNAPPY => {
                let mut output = Vec::with_capacity(bytes.len());
                let mut decompressor = snap::read::FrameDecoder::new(bytes);
                decompressor
                    .read_to_end(&mut output)
                    .expect("Unable to decompress with Snappy");
                Ok(output)
            }
            CompressionType::GZIP => {
                let mut output = Vec::with_capacity(bytes.len());
                let mut decompressor = flate2::read::GzDecoder::new(bytes);
                decompressor
                    .read_to_end(&mut output)
                    .expect("Unable to decompress with GZIP");
                Ok(output)
            }
            CompressionType::BZIP2 => {
                let mut output = Vec::with_capacity(bytes.len() * 8);
                let mut decompressor = bzip2::read::BzDecoder::new(bytes);
                decompressor.read_to_end(&mut output).map_err(|err| {
                    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
                })?;
                Ok(output)
            }
            #[cfg(feature = "openzl")]
            CompressionType::OpenZL => rust_openzl::decompress_serial(bytes)
                .map_err(|err| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        err.to_string(),
                    )
                }),
            #[cfg(not(feature = "openzl"))]
            CompressionType::OpenZL => {
                panic!("openzl compression requires the `openzl` feature");
            }
            CompressionType::RLE => decompress_rle(bytes),
            CompressionType::DeltaU32 => decompress_delta_u32(bytes),
        }?;

        self.pre_compression_transform.reverse(&decompressed)
    }

    /// Decodes an encoded block into a caller-provided buffer.
    pub fn decompress_into(
        &self,
        bytes: &[u8],
        output: &mut Vec<u8>,
    ) -> Result<(), std::io::Error>
    {
        match self.compression_type {
            CompressionType::ZSTD => {
                output.clear();
                if let Some(dict) = &self.compression_dict {
                    zstd_decompressor(Some(dict))
                        .decompress_to_buffer(bytes, output)
                        .map(|_| ())?;
                } else {
                    ZSTD_DECOMPRESSOR.with_borrow_mut(|zstd_decompressor| {
                        zstd_decompressor
                            .decompress_to_buffer(bytes, output)
                            .map(|_| ())
                    })?;
                }
                if !matches!(
                    self.pre_compression_transform,
                    CompressionTransform::None
                ) {
                    let reversed =
                        self.pre_compression_transform.reverse(output)?;
                    output.clear();
                    output.extend_from_slice(&reversed);
                }
                Ok(())
            }
            CompressionType::NONE => {
                output.clear();
                output.extend_from_slice(bytes);
                if !matches!(
                    self.pre_compression_transform,
                    CompressionTransform::None
                ) {
                    let reversed =
                        self.pre_compression_transform.reverse(output)?;
                    output.clear();
                    output.extend_from_slice(&reversed);
                }
                Ok(())
            }
            _ => {
                let decompressed = self.decompress(bytes)?;
                output.clear();
                output.extend_from_slice(&decompressed);
                Ok(())
            }
        }
    }
}

pub(crate) fn write_compression_config<W>(
    out: &mut W,
    config: &CompressionConfig,
) -> io::Result<()>
where
    W: Write,
{
    out.write_all(&[config.compression_type.code()])?;
    out.write_all(&config.compression_level.to_le_bytes())?;
    out.write_all(&[config.pre_compression_transform.code()])?;

    let dict_len = u32::try_from(
        config
            .compression_dict
            .as_ref()
            .map_or(0, |dict| dict.len()),
    )
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "compression dictionary too large for u32",
        )
    })?;
    out.write_all(&dict_len.to_le_bytes())?;
    if let Some(dict) = &config.compression_dict {
        out.write_all(dict)?;
    }
    Ok(())
}

pub(crate) fn read_compression_config<R>(
    input: &mut R,
) -> io::Result<CompressionConfig>
where
    R: Read,
{
    let mut code = [0u8; 1];
    input.read_exact(&mut code)?;
    let compression_type = CompressionType::from_code(code[0])?;
    let mut level = [0u8; 1];
    input.read_exact(&mut level)?;
    let compression_level = i8::from_le_bytes(level);
    input.read_exact(&mut code)?;
    let pre_compression_transform = CompressionTransform::from_code(code[0])?;
    let compression_dict_len = {
        let mut len = [0u8; 4];
        input.read_exact(&mut len)?;
        u32::from_le_bytes(len) as usize
    };

    let mut compression_dict = vec![0u8; compression_dict_len];
    if compression_dict_len > 0 {
        input.read_exact(&mut compression_dict)?;
    }

    Ok(CompressionConfig {
        compression_type,
        compression_level,
        pre_compression_transform,
        compression_dict: if compression_dict.is_empty() {
            None
        } else {
            Some(compression_dict)
        },
    })
}

impl CompressionType
{
    pub const fn default_compression_level(&self) -> i8
    {
        match self {
            CompressionType::ZSTD => 3,
            CompressionType::LZ4 => 0, // Not applicable
            CompressionType::SNAPPY => 0, // Not applicable
            CompressionType::GZIP => 6,
            CompressionType::NONE => 0,
            CompressionType::XZ => 6,
            CompressionType::BROTLI => 9,
            CompressionType::BZIP2 => 6,
            CompressionType::OpenZL => 0,
            CompressionType::RLE => 0,
            CompressionType::DeltaU32 => 0,
        }
    }

    pub const fn compression_level_range(&self) -> (i8, i8)
    {
        match self {
            CompressionType::ZSTD => (-5, 22),
            CompressionType::LZ4 => (0, 0),
            CompressionType::SNAPPY => (0, 0),
            CompressionType::GZIP => (0, 9),
            CompressionType::NONE => (0, 0),
            CompressionType::XZ => (0, 9),
            CompressionType::BROTLI => (0, 11),
            CompressionType::BZIP2 => (0, 9),
            // OpenZL accepts a global compression level, but leaves 0 as
            // "use library default" which is useful for generic usage.
            // Using a narrow range here keeps validation useful while still
            // allowing explicit tuning.
            CompressionType::OpenZL => (-1, 22),
            CompressionType::RLE => (0, 0),
            CompressionType::DeltaU32 => (0, 0),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn zstd_encoder(
    compression_level: i32,
    dict: &Option<Vec<u8>>,
) -> zstd::bulk::Compressor<'static>
{
    let mut encoder = if let Some(dict) = dict {
        zstd::bulk::Compressor::with_dictionary(compression_level, dict)
            .unwrap()
    } else {
        zstd::bulk::Compressor::new(compression_level).unwrap()
    };
    encoder.include_checksum(false).unwrap();
    encoder.include_dictid(false).unwrap();
    encoder.include_contentsize(false).unwrap();
    if compression_level >= 19 {
        encoder
            .long_distance_matching(true)
            .expect("Unable to set long_distance_matching");
        encoder.window_log(31).expect("Unable to set window_log");
    }
    encoder
        .set_parameter(zstd::zstd_safe::CParameter::Format(
            zstd::zstd_safe::FrameFormat::Magicless,
        ))
        .expect("Unable to disable zstd frame magic");
    encoder
}

pub fn change_compression_level(compression_level: i32, dict: &Option<Vec<u8>>)
{
    ZSTD_COMPRESSOR.with(|zstd_compressor| {
        *zstd_compressor.borrow_mut() = ZstdCompressorState {
            level: compression_level,
            dict: dict.clone(),
            compressor: zstd_encoder(compression_level, dict),
        };
    });
}

pub fn zstd_decompressor<'a>(
    dict: Option<&[u8]>,
) -> zstd::bulk::Decompressor<'a>
{
    let mut zstd_decompressor = if let Some(dict) = dict {
        zstd::bulk::Decompressor::with_dictionary(dict)
    } else {
        zstd::bulk::Decompressor::new()
    }
    .unwrap();

    zstd_decompressor
        .set_parameter(zstd::zstd_safe::DParameter::Format(
            zstd::zstd_safe::FrameFormat::Magicless,
        ))
        .expect("Unable to enable magicless zstd decode");
    // zstd_decompressor.window_log_max(31);

    zstd_decompressor
}

pub enum CompressorWork
{
    /// Compress an input block and send the encoded result to the
    /// writer queue.
    Compress(CompressionBlock),
    /// Decompress an encoded block and send the decoded result to the
    /// writer queue.
    Decompress(CompressionBlock),
}

/// Unit of work submitted to the background compression worker pool.
pub struct CompressionBlock
{
    /// Input bytes to compress or decompress.
    pub input: Vec<u8>,
    /// Shared completion slot updated by the writer side.
    pub location: Arc<AtomicU64>,
    /// Codec configuration to apply.
    pub compression_config: Arc<CompressionConfig>,
}

impl CompressionBlock
{
    /// Builds a work item from input bytes and a codec configuration.
    pub fn new(
        input: Vec<u8>,
        compression_config: Arc<CompressionConfig>,
    ) -> Self
    {
        Self {
            input,
            location: Arc::new(AtomicU64::new(0)),
            compression_config,
        }
    }

    /// Returns the shared location slot for this block.
    pub fn get_location(&self) -> Arc<AtomicU64>
    {
        Arc::clone(&self.location)
    }

    /// Returns `true` once the block has been processed and assigned
    /// a location.
    pub fn is_complete(&self) -> bool
    {
        self.location.load(Ordering::Relaxed) != 0_u64
    }
}

/// Background worker pool used during conversion for block
/// compression.
pub struct CompressionWorker
{
    /// Number of worker threads to spawn.
    pub threads: u16,
    /// Bounded input queue size.
    pub buffer_size: usize,
    handles: Vec<JoinHandle<()>>,
    queue: Option<Arc<ArrayQueue<CompressorWork>>>, // Input
    writer: Option<Arc<flume::Sender<OutputBlock>>>, // Output

    shutdown_flag: Arc<AtomicBool>,
}

impl Default for CompressionWorker
{
    fn default() -> Self
    {
        Self {
            threads: 1,
            handles: Vec::new(),
            buffer_size: 128,
            queue: None,
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            writer: None,
        }
    }
}

impl CompressionWorker
{
    /// Builds a worker pool with default settings.
    pub fn new() -> Self
    {
        Self::default()
    }

    /// Sets the number of worker threads.
    pub fn with_threads(mut self, threads: u16) -> Self
    {
        self.threads = threads;
        self
    }

    /// Sets the bounded work queue capacity.
    pub fn with_buffer_size(mut self, buffer_size: usize) -> Self
    {
        self.buffer_size = buffer_size;
        self
    }

    /// Sets the output queue used to forward processed blocks.
    pub fn with_output_queue(
        mut self,
        writer: Arc<flume::Sender<OutputBlock>>,
    ) -> Self
    {
        self.writer = Some(writer);
        self
    }

    pub fn start(&mut self)
    {
        let queue =
            Arc::new(ArrayQueue::<CompressorWork>::new(self.buffer_size));
        self.queue = Some(queue);

        let mut core_ids = core_affinity::get_core_ids().unwrap();

        if self.threads as usize > core_ids.len() {
            log::debug!(
                "Detected {} Physical Cores. Setting threads to {}",
                core_ids.len(),
                core_ids.len()
            );

            self.threads = core_ids.len() as u16;
        }

        for _ in 0..self.threads {
            let id = core_ids.pop().unwrap();

            let queue = Arc::clone(self.queue.as_ref().unwrap());
            let shutdown = Arc::clone(&self.shutdown_flag);
            let output_queue = Arc::clone(self.writer.as_ref().unwrap());
            let handle = thread::spawn(move || {
                // NOTE: This shaves off a few seconds on my FASTQ example, so
                // keeping it. Could be more for even larger files, and won't
                // affect much for small files
                let res = core_affinity::set_for_current(id);
                if res {
                    compression_worker(queue, shutdown, output_queue)
                }
            });
            self.handles.push(handle);
        }
    }

    #[inline]
    pub fn submit(&self, work: CompressorWork)
    {
        let backoff = Backoff::new();

        let mut entry = work;
        while let Err(x) = self.queue.as_ref().unwrap().push(entry) {
            backoff.snooze();
            if backoff.is_completed() {
                thread::park_timeout(Duration::from_millis(10));
                backoff.reset();
            }
            entry = x;
        }
    }

    #[inline]
    pub fn compress(
        &self,
        input: Vec<u8>,
        compression_config: Arc<CompressionConfig>,
    ) -> Arc<AtomicU64>
    {
        let block = CompressionBlock::new(input, compression_config);
        let location = block.get_location();

        self.submit(CompressorWork::Compress(block));

        location
    }

    pub fn shutdown(&mut self)
    {
        self.shutdown_flag.store(true, Ordering::Relaxed);
        for handle in self.handles.drain(..) {
            handle.join().unwrap();
        }
    }

    #[inline]
    pub fn get_queue(&self) -> Arc<ArrayQueue<CompressorWork>>
    {
        Arc::clone(self.queue.as_ref().unwrap())
    }

    #[inline]
    pub fn len(&self) -> usize
    {
        self.queue.as_ref().unwrap().len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool
    {
        self.len() == 0
    }
}

fn compression_worker(
    queue: Arc<ArrayQueue<CompressorWork>>,
    shutdown: Arc<AtomicBool>,
    output_queue: Arc<flume::Sender<OutputBlock>>,
)
{
    let mut result;
    let backoff = Backoff::new();

    loop {
        result = queue.pop();
        match result {
            None => {
                if shutdown.load(Ordering::Relaxed) {
                    return;
                } else {
                    backoff.snooze();
                    if backoff.is_completed() {
                        thread::park_timeout(Duration::from_millis(1));
                        backoff.reset();
                    }
                }
            }
            Some(CompressorWork::Compress(work)) => {
                let compressed = work
                    .compression_config
                    .compress(&work.input)
                    .expect("Unable to compress with selected codec");

                let output_block = OutputBlock {
                    data: compressed,
                    location: work.location,
                };

                let mut x = output_queue.try_send(output_block);
                while let Err(y) = x {
                    log::debug!("Output queue is full");
                    backoff.snooze();
                    match y {
                        flume::TrySendError::Full(y) => {
                            x = output_queue.try_send(y);
                        }
                        flume::TrySendError::Disconnected(_) => {
                            panic!("Output queue disconnected");
                        }
                    }
                }
            }

            Some(CompressorWork::Decompress(_work)) => {
                log::warn!(
                    "Decompress worker variant is not used in this pipeline"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests
{
    use super::*;

    fn normalize_transform_output(input: &[u8]) -> Vec<u8>
    {
        input
            .iter()
            .map(|b| match b.to_ascii_uppercase() {
                b'U' => b'T',
                other => other,
            })
            .collect()
    }

    #[test]
    pub fn test_out_of_range()
    {
        let compression_config = CompressionConfig::new();
        let compression_config =
            compression_config.with_compression_type(CompressionType::ZSTD);
        let compression_config = compression_config.with_compression_level(23);
        assert_eq!(compression_config.compression_level, 22);

        // BROTLI
        let compression_config = CompressionConfig::new();
        let compression_config =
            compression_config.with_compression_type(CompressionType::BROTLI);
        let compression_config = compression_config.with_compression_level(12);
        assert_eq!(compression_config.compression_level, 11);
    }

    #[test]
    pub fn roundtrip_rle()
    {
        let input = vec![
            1u8, 1, 1, 2, 2, 2, 2, 3, 4, 4, 4, 4, 4, 5, 6, 7, 8, 8, 8, 8, 8, 8,
            9,
        ];
        let compressed = compress_rle(&input);
        let decoded = decompress_rle(&compressed).expect("RLE decode failed");
        assert_eq!(decoded, input);

        let ascii_data =
            b"ACGTNACGTNACGTNACGTNACGTNACGTNACGTNACGTNACGTN".to_vec();
        let compressed = compress_rle(&ascii_data);
        let decoded = decompress_rle(&compressed).expect("RLE decode failed");
        assert_eq!(decoded, ascii_data);
    }

    #[test]
    pub fn roundtrip_delta_u32()
    {
        let input: Vec<u8> =
            vec![10u32, 11, 15, 14, 22, 22, 19, 1000, 2_000_000]
                .into_iter()
                .flat_map(|value| value.to_le_bytes())
                .collect();

        let compressed =
            compress_delta_u32(&input).expect("DeltaU32 compress failed");
        let decoded =
            decompress_delta_u32(&compressed).expect("DeltaU32 decode failed");
        assert_eq!(decoded, input);

        let config = CompressionConfig::new()
            .with_compression_type(CompressionType::DeltaU32);
        let roundtrip = config
            .decompress(&config.compress(&input).unwrap())
            .expect("DeltaU32 config roundtrip failed");
        assert_eq!(roundtrip, input);
    }

    #[cfg(feature = "openzl")]
    #[test]
    pub fn roundtrip_openzl()
    {
        let input = b"OpenZL is useful for typed data compression experiments."
            .to_vec();

        let config = CompressionConfig::new()
            .with_compression_type(CompressionType::OpenZL);
        let roundtrip = config
            .decompress(&config.compress(&input).unwrap())
            .expect("OpenZL config roundtrip failed");
        assert_eq!(roundtrip, input);
    }

    #[cfg(feature = "openzl")]
    #[test]
    pub fn roundtrip_openzl_with_level()
    {
        let input = b"Repeated repetitive sequence for OpenZL tuning tests. "
            .repeat(4096)
            .to_vec();

        let config = CompressionConfig::new()
            .with_compression_type(CompressionType::OpenZL)
            .with_compression_level(10);

        let roundtrip = config
            .decompress(&config.compress(&input).unwrap())
            .expect("OpenZL config roundtrip with level failed");
        assert_eq!(roundtrip, input);
    }

    #[test]
    pub fn compression_type_code_roundtrip()
    {
        let codecs = [
            CompressionType::NONE,
            CompressionType::ZSTD,
            CompressionType::LZ4,
            CompressionType::SNAPPY,
            CompressionType::GZIP,
            CompressionType::XZ,
            CompressionType::BROTLI,
            CompressionType::BZIP2,
            CompressionType::OpenZL,
            CompressionType::RLE,
            CompressionType::DeltaU32,
        ];

        for codec in codecs {
            let code = codec.code();
            let roundtrip =
                CompressionType::from_code(code).expect("invalid codec code");
            assert_eq!(codec, roundtrip);
        }

        assert!(CompressionType::from_code(255).is_err());
    }

    #[test]
    fn compression_transform_code_roundtrip()
    {
        let transforms = [
            CompressionTransform::None,
            CompressionTransform::Pack2Bit,
            CompressionTransform::Pack2BitMasked,
            CompressionTransform::Pack2BitNpos,
            CompressionTransform::Pack3Bit,
        ];

        for transform in transforms {
            let code = transform.code();
            let roundtrip = CompressionTransform::from_code(code)
                .expect("invalid transform code");
            assert_eq!(transform, roundtrip);
        }
    }

    #[test]
    fn compression_transform_yaml_name_parse()
    {
        let parsed: CompressionConfig = serde_yml::from_str(
            "compression_type: ZSTD\ncompression_level: 3\npre_compression_transform: pack2_bit_masked\n",
        )
        .expect("yaml parse");
        assert_eq!(
            parsed.pre_compression_transform,
            CompressionTransform::Pack2BitMasked
        );

        let parsed: CompressionConfig = serde_yml::from_str(
            "compression_type: ZSTD\ncompression_level: 3\npre_compression_transform: pack2_bit_npos\n",
        )
        .expect("yaml parse");
        assert_eq!(
            parsed.pre_compression_transform,
            CompressionTransform::Pack2BitNpos
        );
    }

    #[test]
    fn roundtrip_pack2bit_masked_with_ambiguity()
    {
        let input = b"ACGTNNRYMKSWBDHVUacgtn".to_vec();
        let encoded =
            pack_nucleotides_2bit_masked(&input).expect("masked 2-bit encode");
        let decoded = unpack_nucleotides_2bit_masked(&encoded)
            .expect("masked 2-bit decode");
        let expected = normalize_transform_output(&input);
        assert_eq!(decoded, expected);
    }

    #[test]
    fn compression_config_roundtrip_pack2bit_masked()
    {
        let input = b"ACGTNNNNACGTYRWSKMBDHV".to_vec();
        let config = CompressionConfig::new()
            .with_compression_type(CompressionType::ZSTD)
            .with_compression_level(3)
            .with_pre_compression_transform(
                CompressionTransform::Pack2BitMasked,
            );
        let roundtrip = config
            .decompress(&config.compress(&input).expect("compress"))
            .expect("decompress");
        let expected = normalize_transform_output(&input);
        assert_eq!(roundtrip, expected);
    }

    #[test]
    fn roundtrip_pack2bit_npos_with_n_only()
    {
        let input = b"ACGTNNNNACGTNNACGT".to_vec();
        let encoded =
            pack_nucleotides_2bit_npos(&input).expect("npos 2-bit encode");
        let decoded =
            unpack_nucleotides_2bit_npos(&encoded).expect("npos 2-bit decode");
        assert_eq!(decoded, input);
    }

    #[test]
    fn pack2bit_npos_rejects_rna_u()
    {
        let input = b"AUGC".to_vec();
        assert!(pack_nucleotides_2bit_npos(&input).is_err());
    }
}
