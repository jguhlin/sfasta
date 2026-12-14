extern crate core_affinity;

use serde::{Deserialize, Serialize};

#[cfg(feature = "openzl")]
use std::ffi::CStr;
use std::{
    borrow::Cow,
    io::{self, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    thread::JoinHandle,
    time::Duration,
};

use lz4_flex::block::{
    compress_prepend_size, decompress_into as lz4_decompress_into,
    decompress_size_prepended, uncompressed_size as lz4_uncompressed_size,
};

use liblzma::read::{XzDecoder, XzEncoder};

mod dna_runs;
#[cfg(all(
    feature = "simd",
    any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
))]
mod unpack_quads;

pub(crate) use dna_runs::sample_dna_edits;
use dna_runs::{pack_2bit_runs, unpack_2bit_runs_range};

pub const MAX_DECOMPRESS_SIZE: usize = 1024 * 1024 * 1024; // 1GB

use std::cell::RefCell;

mod rans;

struct ZstdCompressorState
{
    level: i32,
    dict: Option<Vec<u8>>,
    compressor: zstd::bulk::Compressor<'static>,
}

struct ZstdDecompressorState
{
    dict: Option<Vec<u8>>,
    decompressor: zstd::bulk::Decompressor<'static>,
    #[cfg(test)]
    dictionary_loads: usize,
}

thread_local! {
    static ZSTD_COMPRESSOR: RefCell<ZstdCompressorState> = RefCell::new(
        ZstdCompressorState {
            level: 3,
            dict: None,
            compressor: zstd_encoder(3, &None),
        }
    );
    static ZSTD_DECOMPRESSOR: RefCell<ZstdDecompressorState> = RefCell::new(
        ZstdDecompressorState {
            dict: None,
            decompressor: zstd_decompressor(None),
            #[cfg(test)]
            dictionary_loads: 0,
        }
    );

    // NOTE: add local pool entries for additional codec backends as needed.
}

fn with_zstd_decompressor<T>(
    dictionary: Option<&[u8]>,
    operation: impl FnOnce(&mut zstd::bulk::Decompressor<'static>) -> io::Result<T>,
) -> io::Result<T>
{
    ZSTD_DECOMPRESSOR.with_borrow_mut(|state| {
        if state.dict.as_deref() != dictionary {
            state
                .decompressor
                .set_dictionary(dictionary.unwrap_or_default())?;
            state.dict = dictionary.map(<[u8]>::to_vec);
            #[cfg(test)]
            {
                state.dictionary_loads =
                    state.dictionary_loads.saturating_add(1);
            }
        }
        operation(&mut state.decompressor)
    })
}

fn read_decompressor_into<R: Read>(
    mut decoder: R,
    output: &mut Vec<u8>,
    maximum_output_len: Option<usize>,
    codec_name: &str,
) -> io::Result<()>
{
    output.clear();
    if let Some(maximum) = maximum_output_len {
        let read_limit = maximum.checked_add(1).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "decompression output limit overflow",
            )
        })?;
        if let Err(error) = decoder
            .by_ref()
            .take(u64::try_from(read_limit).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "decompression output limit does not fit u64",
                )
            })?)
            .read_to_end(output)
        {
            output.clear();
            return Err(error);
        }
        if output.len() > maximum {
            output.clear();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{codec_name} output exceeds its expected bound"),
            ));
        }
    } else {
        if let Err(error) = decoder.read_to_end(output) {
            output.clear();
            return Err(error);
        }
    }
    Ok(())
}

use crossbeam::{queue::ArrayQueue, utils::Backoff};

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
    Rans,     // First-order rANS 4x16
    RansOrder2, // Experimental record-group quality codec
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
    /// Pack A/C/G/U densely and store `T`, lowercase, and ambiguous
    /// bases separately. This is the RNA counterpart of
    /// [`Self::Pack2BitMasked`].
    Pack2BitMaskedRna,
    /// Pack A/C/G/T densely and store sparse `N` positions
    /// separately.
    Pack2BitNpos,
    /// Pack A/C/G/T/N/U into 3 bits.
    Pack3Bit,
    /// Two-bit DNA with intervals for lowercase bases and repeated
    /// literals.
    Pack2BitRuns,
}

impl CompressionTransform
{
    /// Bytes scanned for escapes on every range read of a validated
    /// frame.
    pub(crate) fn masked_escape_payload_len(
        self,
        transformed_len: usize,
        decoded_len: usize,
    ) -> usize
    {
        match self {
            // Raw frames have no edit intervals to scan.
            Self::Pack2BitRuns
                if transformed_len == decoded_len.saturating_add(8) =>
            {
                0
            }
            Self::Pack2BitMasked
            | Self::Pack2BitMaskedRna
            | Self::Pack2BitRuns => {
                // Exclude the packed bases and the two u32 fields.
                transformed_len.saturating_sub(8 + decoded_len.div_ceil(4))
            }
            _ => 0,
        }
    }

    /// Returns the stable on-disk transform identifier.
    pub fn code(self) -> u8
    {
        match self {
            CompressionTransform::None => 0,
            CompressionTransform::Pack2Bit => 1,
            CompressionTransform::Pack3Bit => 2,
            CompressionTransform::Pack2BitMasked => 3,
            CompressionTransform::Pack2BitNpos => 4,
            CompressionTransform::Pack2BitMaskedRna => 5,
            CompressionTransform::Pack2BitRuns => 6,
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
            5 => Self::Pack2BitMaskedRna,
            6 => Self::Pack2BitRuns,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "unknown compression transform (legacy pack-RLE transforms removed)",
                ));
            }
        })
    }

    fn apply<'a>(
        &self,
        input: &'a [u8],
    ) -> Result<Cow<'a, [u8]>, std::io::Error>
    {
        match self {
            Self::None => Ok(Cow::Borrowed(input)),
            Self::Pack2Bit => pack_nucleotides_2bit(input).map(Cow::Owned),
            Self::Pack2BitRuns => pack_2bit_runs(input).map(Cow::Owned),
            Self::Pack2BitMasked => {
                pack_nucleotides_2bit_masked(input).map(Cow::Owned)
            }
            Self::Pack2BitMaskedRna => {
                pack_nucleotides_2bit_masked_rna(input).map(Cow::Owned)
            }
            Self::Pack2BitNpos => {
                pack_nucleotides_2bit_npos(input).map(Cow::Owned)
            }
            Self::Pack3Bit => pack_nucleotides_3bit(input).map(Cow::Owned),
        }
    }

    fn reverse(&self, input: &[u8]) -> Result<Vec<u8>, std::io::Error>
    {
        match self {
            Self::None => Ok(input.to_vec()),
            Self::Pack2Bit => unpack_nucleotides_2bit(input),
            Self::Pack2BitRuns => {
                let len = read_transform_decoded_len(input, "2-bit runs")?;
                let mut output = Vec::new();
                unpack_2bit_runs_range(input, len, 0, len, &mut output)?;
                Ok(output)
            }
            Self::Pack2BitMasked => unpack_nucleotides_2bit_masked(input),
            Self::Pack2BitMaskedRna => {
                unpack_nucleotides_2bit_masked_rna(input)
            }
            Self::Pack2BitNpos => unpack_nucleotides_2bit_npos(input),
            Self::Pack3Bit => unpack_nucleotides_3bit(input),
        }
    }

    fn reverse_owned(&self, input: Vec<u8>) -> Result<Vec<u8>, std::io::Error>
    {
        match self {
            Self::None => Ok(input),
            _ => self.reverse(&input),
        }
    }
}

impl CompressionType
{
    /// Whether this build supports the first-order rANS codec.
    pub const fn rans_available() -> bool
    {
        cfg!(all(unix, feature = "rans"))
    }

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
            CompressionType::Rans => 11,
            CompressionType::RansOrder2 => 253,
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
            11 => CompressionType::Rans,
            253 => CompressionType::RansOrder2,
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
    match value {
        b'A' => Ok(0),
        b'C' => Ok(1),
        b'G' => Ok(2),
        b'T' => Ok(3),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "2-bit pack requires uppercase A/C/G/T input",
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

// The low bits hold the packed code. Bit 7 marks a byte to restore verbatim.
const PACK2_ESCAPE: u8 = 0x80;

const fn build_pack2_masked_table(fourth: u8) -> [u8; 256]
{
    let mut table = [0u8; 256];
    let mut idx = 0usize;
    while idx < 256 {
        let base = idx as u8;
        let code = match ascii_upper_byte(base) {
            b'C' => 1,
            b'G' => 2,
            b'T' | b'U' => 3,
            _ => 0,
        };
        table[idx] = if matches!(base, b'A' | b'C' | b'G') || base == fourth {
            code
        } else {
            code | PACK2_ESCAPE
        };
        idx += 1;
    }
    table
}

const fn unpack_nucleotide_2bit_with_fourth(value: u8, fourth: u8) -> u8
{
    match value {
        0 => b'A',
        1 => b'C',
        2 => b'G',
        _ => fourth,
    }
}

const fn build_unpack2_quad_table(fourth: u8) -> [[u8; 4]; 256]
{
    let mut table = [[b'A'; 4]; 256];
    let mut idx = 0usize;
    while idx < 256 {
        let byte = idx as u8;
        table[idx] = [
            unpack_nucleotide_2bit_with_fourth((byte >> 6) & 0x03, fourth),
            unpack_nucleotide_2bit_with_fourth((byte >> 4) & 0x03, fourth),
            unpack_nucleotide_2bit_with_fourth((byte >> 2) & 0x03, fourth),
            unpack_nucleotide_2bit_with_fourth(byte & 0x03, fourth),
        ];
        idx += 1;
    }
    table
}

const PACK2_DNA_TABLE: [u8; 256] = build_pack2_masked_table(b'T');
const PACK2_RNA_TABLE: [u8; 256] = build_pack2_masked_table(b'U');
const UNPACK2_QUAD_TABLE: [[u8; 4]; 256] = build_unpack2_quad_table(b'T');
const UNPACK2_RNA_QUAD_TABLE: [[u8; 4]; 256] = build_unpack2_quad_table(b'U');

#[cfg(test)]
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
    match value {
        b'A' => Ok(0),
        b'C' => Ok(1),
        b'G' => Ok(2),
        b'T' => Ok(3),
        b'N' => Ok(4),
        b'U' => Ok(5),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "3-bit pack requires uppercase A/C/G/T/N/U input",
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
        4 => b'N',
        5 => b'U',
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
    unpack_nucleotides_2bit_with_table(input, &UNPACK2_QUAD_TABLE)
}

fn pack_nucleotides_2bit_masked(input: &[u8])
-> Result<Vec<u8>, std::io::Error>
{
    pack_nucleotides_2bit_masked_with_table(input, &PACK2_DNA_TABLE)
}

fn pack_nucleotides_2bit_masked_rna(
    input: &[u8],
) -> Result<Vec<u8>, std::io::Error>
{
    pack_nucleotides_2bit_masked_with_table(input, &PACK2_RNA_TABLE)
}

fn pack_nucleotides_2bit_masked_with_table(
    input: &[u8],
    table: &[u8; 256],
) -> io::Result<Vec<u8>>
{
    let len = u32::try_from(input.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "input too long for masked 2-bit packing",
        )
    })?;
    let mut output = Vec::with_capacity(8 + input.len().div_ceil(4));
    output.extend_from_slice(&len.to_le_bytes());
    let mut escapes = Vec::new();
    let mut escape_count = 0u32;
    let mut previous = 0u32;
    let mut pack_quad = |index: usize, bases: [u8; 4]| {
        let codes = bases.map(|base| table[base as usize]);
        let [first, second, third, fourth] = codes;
        output.push((first << 6) | (second << 4) | (third << 2) | (fourth & 3));
        if (first | second | third | fourth) & PACK2_ESCAPE != 0 {
            for (lane, code) in codes.iter().enumerate() {
                if code & PACK2_ESCAPE != 0 {
                    // Each escape belongs to a real input byte; len fits u32.
                    let position = (index * 4 + lane) as u32;
                    encode_varint_u64(
                        u64::from(position - previous),
                        &mut escapes,
                    );
                    escapes.push(bases[lane]);
                    escape_count += 1;
                    previous = position;
                }
            }
        }
    };
    let (quads, tail) = input.as_chunks::<4>();
    for (index, &quad) in quads.iter().enumerate() {
        pack_quad(index, quad);
    }
    if !tail.is_empty() {
        let mut quad = [b'A'; 4]; // zero padding in either alphabet
        quad[..tail.len()].copy_from_slice(tail);
        pack_quad(quads.len(), quad);
    }
    output.extend_from_slice(&escape_count.to_le_bytes());
    output.extend_from_slice(&escapes);
    Ok(output)
}

fn unpack_nucleotides_2bit_masked(
    input: &[u8],
) -> Result<Vec<u8>, std::io::Error>
{
    unpack_nucleotides_2bit_masked_with_table(input, &UNPACK2_QUAD_TABLE)
}

fn unpack_nucleotides_2bit_masked_rna(
    input: &[u8],
) -> Result<Vec<u8>, std::io::Error>
{
    unpack_nucleotides_2bit_masked_with_table(input, &UNPACK2_RNA_QUAD_TABLE)
}

fn unpack_nucleotides_2bit_masked_with_table(
    input: &[u8],
    unpack_table: &[[u8; 4]; 256],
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

    let mut output =
        unpack_nucleotides_2bit_with_table(&input[..packed_end], unpack_table)?;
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

fn unpack_nucleotides_2bit_with_table(
    input: &[u8],
    unpack_table: &[[u8; 4]; 256],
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

    let packed = input[4..].get(..len.div_ceil(4)).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "2-bit packed stream truncated",
        )
    })?;
    let mut output = Vec::new();
    unpack_nucleotides_2bit_base_range_into_with_table(
        packed,
        0,
        len,
        &mut output,
        unpack_table,
    );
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
            let code = match value {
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
                        "N-position 2-bit pack requires uppercase A/C/G/T/N input",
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

    let mut output = unpack_nucleotides_2bit(&input[..packed_end])?;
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

fn read_transform_decoded_len(
    input: &[u8],
    transform_name: &str,
) -> io::Result<usize>
{
    let prefix = input.get(..4).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{transform_name} stream missing length prefix"),
        )
    })?;
    let prefix: [u8; 4] = prefix.try_into().unwrap();
    usize::try_from(u32::from_le_bytes(prefix)).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{transform_name} decoded length does not fit usize"),
        )
    })
}

fn validate_transform_range(
    actual_decoded_len: usize,
    expected_decoded_len: usize,
    decoded_start: usize,
    decoded_len: usize,
    transform_name: &str,
) -> io::Result<usize>
{
    if actual_decoded_len != expected_decoded_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{transform_name} decoded length mismatch"),
        ));
    }
    let decoded_end =
        decoded_start.checked_add(decoded_len).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "decoded range overflow",
            )
        })?;
    if decoded_end > actual_decoded_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "decoded range exceeds the transformed block",
        ));
    }
    Ok(decoded_end)
}

fn packed_payload_end(
    decoded_len: usize,
    bits_per_base: usize,
    transform_name: &str,
) -> io::Result<usize>
{
    decoded_len
        .checked_mul(bits_per_base)
        .map(|bits| bits.div_ceil(8))
        .and_then(|packed_len| packed_len.checked_add(4))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{transform_name} packed length overflow"),
            )
        })
}

fn unpack_nucleotides_2bit_range_into(
    input: &[u8],
    expected_decoded_len: usize,
    decoded_start: usize,
    decoded_len: usize,
    output: &mut Vec<u8>,
) -> io::Result<()>
{
    let total = read_transform_decoded_len(input, "2-bit")?;
    let decoded_end = validate_transform_range(
        total,
        expected_decoded_len,
        decoded_start,
        decoded_len,
        "2-bit",
    )?;
    let packed_end = packed_payload_end(total, 2, "2-bit")?;
    if input.len() != packed_end {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "2-bit packed stream length mismatch",
        ));
    }

    output.clear();
    output.reserve(decoded_len);
    let packed = &input[4..packed_end];
    unpack_nucleotides_2bit_base_range_into(
        packed,
        decoded_start,
        decoded_end,
        output,
    );
    Ok(())
}

fn unpack_nucleotides_2bit_base_range_into(
    packed: &[u8],
    decoded_start: usize,
    decoded_end: usize,
    output: &mut Vec<u8>,
)
{
    unpack_nucleotides_2bit_base_range_into_with_table(
        packed,
        decoded_start,
        decoded_end,
        output,
        &UNPACK2_QUAD_TABLE,
    );
}

fn unpack_nucleotides_2bit_base_range_into_with_table(
    packed: &[u8],
    decoded_start: usize,
    decoded_end: usize,
    output: &mut Vec<u8>,
    unpack_table: &[[u8; 4]; 256],
)
{
    output.resize(decoded_end - decoded_start, 0);
    let offset = decoded_start % 4;
    let head_len = ((4 - offset) % 4).min(output.len());
    let (head, rest) = output.split_at_mut(head_len);
    if !head.is_empty() {
        let quad = &unpack_table[packed[decoded_start / 4] as usize];
        head.copy_from_slice(&quad[offset..offset + head_len]);
    }

    let (quads, tail) = rest.as_chunks_mut::<4>();
    let packed_start = (decoded_start + head_len) / 4;
    let packed_end = packed_start + quads.len();
    let bytes = &packed[packed_start..packed_end];
    #[cfg(all(
        feature = "simd",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "aarch64"
        )
    ))]
    let (bytes, quads) = {
        // 0xff encodes four copies of the alphabet's fourth base (T or U).
        let done =
            unpack_quads::unpack_prefix(bytes, quads, unpack_table[0xff][0]);
        (&bytes[done..], &mut quads[done..])
    };
    let (packed_groups, packed_tail) = bytes.as_chunks::<8>();
    let (output_groups, output_tail) = quads.as_chunks_mut::<8>();
    for (group, bytes) in output_groups.iter_mut().zip(packed_groups) {
        *group = bytes.map(|byte| unpack_table[byte as usize]);
    }
    for (quad, &byte) in output_tail.iter_mut().zip(packed_tail) {
        *quad = unpack_table[byte as usize];
    }
    if !tail.is_empty() {
        let quad = &unpack_table[packed[packed_end] as usize];
        tail.copy_from_slice(&quad[..tail.len()]);
    }
}

#[cfg(test)]
fn unpack_nucleotides_2bit_base_range_into_scalar(
    packed: &[u8],
    decoded_start: usize,
    decoded_end: usize,
    output: &mut Vec<u8>,
)
{
    output.clear();
    output.reserve(decoded_end.saturating_sub(decoded_start));
    for position in decoded_start..decoded_end {
        let byte = packed[position / 4];
        let shift = 6 - ((position % 4) * 2);
        output.push(unpack_nucleotide_2bit((byte >> shift) & 0x03));
    }
}

fn unpack_nucleotides_2bit_masked_range_into(
    input: &[u8],
    expected_decoded_len: usize,
    decoded_start: usize,
    decoded_len: usize,
    output: &mut Vec<u8>,
) -> io::Result<()>
{
    unpack_nucleotides_2bit_masked_range_into_with_table(
        input,
        expected_decoded_len,
        decoded_start,
        decoded_len,
        output,
        &UNPACK2_QUAD_TABLE,
        "masked 2-bit",
    )
}

fn unpack_nucleotides_2bit_masked_rna_range_into(
    input: &[u8],
    expected_decoded_len: usize,
    decoded_start: usize,
    decoded_len: usize,
    output: &mut Vec<u8>,
) -> io::Result<()>
{
    unpack_nucleotides_2bit_masked_range_into_with_table(
        input,
        expected_decoded_len,
        decoded_start,
        decoded_len,
        output,
        &UNPACK2_RNA_QUAD_TABLE,
        "RNA masked 2-bit",
    )
}

#[inline]
fn read_masked_escape(input: &[u8], cursor: &mut usize)
-> io::Result<(u32, u8)>
{
    // Deltas below 16,384 need at most two bytes. Read the literal in the
    // same bounds check. Longer deltas use the general varint decoder.
    match input[*cursor..] {
        [delta @ 0..=127, base, ..] => {
            *cursor += 2;
            Ok((u32::from(delta), base))
        }
        [low, high @ 0..=127, base, ..] => {
            *cursor += 3;
            Ok((u32::from(low & 127) | (u32::from(high) << 7), base))
        }
        _ => {
            let delta = u32::try_from(decode_varint_u64(input, cursor)?)
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "masked 2-bit escape delta overflow",
                    )
                })?;
            let base = *input.get(*cursor).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "masked 2-bit escape base truncated",
                )
            })?;
            *cursor += 1;
            Ok((delta, base))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn unpack_nucleotides_2bit_masked_range_into_with_table(
    input: &[u8],
    expected_decoded_len: usize,
    decoded_start: usize,
    decoded_len: usize,
    output: &mut Vec<u8>,
    unpack_table: &[[u8; 4]; 256],
    transform_name: &str,
) -> io::Result<()>
{
    let total = read_transform_decoded_len(input, transform_name)?;
    let decoded_end = validate_transform_range(
        total,
        expected_decoded_len,
        decoded_start,
        decoded_len,
        transform_name,
    )?;
    let packed_end = packed_payload_end(total, 2, transform_name)?;
    let escape_count_end = packed_end.checked_add(4).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "masked 2-bit escape-count offset overflow",
        )
    })?;
    if escape_count_end > input.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "masked 2-bit stream truncated",
        ));
    }
    unpack_nucleotides_2bit_base_range_into_with_table(
        &input[4..packed_end],
        decoded_start,
        decoded_end,
        output,
        unpack_table,
    );

    let escape_count = usize::try_from(u32::from_le_bytes(
        input[packed_end..escape_count_end].try_into().unwrap(),
    ))
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "masked 2-bit escape count does not fit usize",
        )
    })?;
    let mut cursor = escape_count_end;
    let mut absolute_index = 0u32;
    // Softmasked runs encode adjacent positions as (1, original byte).
    // Validate one run at a time, even when it is outside the requested
    // slice.
    const RUN: usize = 16;
    let mut remaining = escape_count;
    while remaining != 0 {
        let (delta, escaped) = read_masked_escape(input, &mut cursor)?;
        absolute_index =
            absolute_index.checked_add(delta).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "masked 2-bit escape index overflow",
                )
            })?;
        if delta == 0 && remaining != escape_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "masked 2-bit escape indexes are not strictly increasing",
            ));
        }
        let absolute_index_usize =
            usize::try_from(absolute_index).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "masked 2-bit escape index does not fit usize",
                )
            })?;
        if absolute_index_usize >= total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "masked 2-bit escape index out of bounds",
            ));
        }
        if (decoded_start..decoded_end).contains(&absolute_index_usize) {
            output[absolute_index_usize - decoded_start] = escaped;
        }
        remaining -= 1;

        while delta == 1
            && remaining >= RUN
            && let Some(pairs) =
                input[cursor..].as_chunks::<2>().0.first_chunk::<RUN>()
            && pairs.map(|[delta, _]| delta) == [1; RUN]
        {
            let last_index =
                absolute_index.checked_add(RUN as u32).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "masked 2-bit escape index overflow",
                    )
                })?;
            if u64::from(last_index) >= total as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "masked 2-bit escape index out of bounds",
                ));
            }
            let run_end = last_index as usize + 1;
            let run_start = run_end - RUN;
            if run_start >= decoded_start && run_end <= decoded_end {
                let start = run_start - decoded_start;
                output[start..start + RUN]
                    .copy_from_slice(&pairs.map(|[_, base]| base));
            } else if run_start < decoded_end && run_end > decoded_start {
                // The requested slice clips this run. Let the scalar path
                // restore the edge without writing outside the output.
                break;
            }
            absolute_index = last_index;
            cursor += 2 * RUN;
            remaining -= RUN;
        }
    }
    if cursor != input.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "masked 2-bit stream has trailing bytes",
        ));
    }
    Ok(())
}

fn unpack_nucleotides_2bit_npos_range_into(
    input: &[u8],
    expected_decoded_len: usize,
    decoded_start: usize,
    decoded_len: usize,
    output: &mut Vec<u8>,
) -> io::Result<()>
{
    let total = read_transform_decoded_len(input, "N-position 2-bit")?;
    let decoded_end = validate_transform_range(
        total,
        expected_decoded_len,
        decoded_start,
        decoded_len,
        "N-position 2-bit",
    )?;
    let packed_end = packed_payload_end(total, 2, "N-position 2-bit")?;
    let count_end = packed_end.checked_add(4).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "N-position count offset overflow",
        )
    })?;
    if count_end > input.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "N-position 2-bit stream truncated",
        ));
    }
    unpack_nucleotides_2bit_base_range_into(
        &input[4..packed_end],
        decoded_start,
        decoded_end,
        output,
    );

    let n_count = usize::try_from(u32::from_le_bytes(
        input[packed_end..count_end].try_into().unwrap(),
    ))
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "N-position count does not fit usize",
        )
    })?;
    let mut cursor = count_end;
    let mut absolute_index = 0u32;
    let mut previous_index = None;
    for _ in 0..n_count {
        let delta = u32::try_from(decode_varint_u64(input, &mut cursor)?)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "N-position delta overflow",
                )
            })?;
        absolute_index =
            absolute_index.checked_add(delta).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "N-position index overflow",
                )
            })?;
        if previous_index.is_some_and(|previous| absolute_index <= previous) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "N-position indexes are not strictly increasing",
            ));
        }
        let absolute_index_usize =
            usize::try_from(absolute_index).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "N-position index does not fit usize",
                )
            })?;
        if absolute_index_usize >= total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "N-position index out of bounds",
            ));
        }
        if (decoded_start..decoded_end).contains(&absolute_index_usize) {
            output[absolute_index_usize - decoded_start] = b'N';
        }
        previous_index = Some(absolute_index);
    }
    if cursor != input.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "N-position 2-bit stream has trailing bytes",
        ));
    }
    Ok(())
}

fn unpack_nucleotides_3bit_range_into(
    input: &[u8],
    expected_decoded_len: usize,
    decoded_start: usize,
    decoded_len: usize,
    output: &mut Vec<u8>,
) -> io::Result<()>
{
    let total = read_transform_decoded_len(input, "3-bit")?;
    let decoded_end = validate_transform_range(
        total,
        expected_decoded_len,
        decoded_start,
        decoded_len,
        "3-bit",
    )?;
    let packed_end = packed_payload_end(total, 3, "3-bit")?;
    if input.len() != packed_end {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "3-bit packed stream length mismatch",
        ));
    }

    output.clear();
    output.reserve(decoded_len);
    let packed = &input[4..packed_end];
    for position in decoded_start..decoded_end {
        let bit_offset = position.checked_mul(3).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "3-bit position overflow",
            )
        })?;
        let byte_index = bit_offset / 8;
        let bit_in_byte = bit_offset % 8;
        let word = u16::from(packed[byte_index]) << 8
            | u16::from(packed.get(byte_index + 1).copied().unwrap_or(0));
        let code = ((word >> (13 - bit_in_byte)) & 0x07) as u8;
        let base = match code {
            0 => b'A',
            1 => b'C',
            2 => b'G',
            3 => b'T',
            4 => b'N',
            5 => b'U',
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "3-bit packed stream contains an invalid base code",
                ));
            }
        };
        output.push(base);
    }
    Ok(())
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
fn openzl_decompressed_size(bytes: &[u8]) -> io::Result<usize>
{
    let report = unsafe {
        openzl_sys::ZL_getDecompressedSize(
            bytes.as_ptr().cast::<std::ffi::c_void>(),
            bytes.len(),
        )
    };
    if openzl_sys::report_is_error(report) {
        let code = openzl_sys::report_code(report);
        let name = unsafe {
            CStr::from_ptr(openzl_sys::openzl_error_code_to_string(code))
        }
        .to_string_lossy();
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("OpenZL decompression size error {code}: {name}"),
        ));
    }
    usize::try_from(openzl_sys::report_value(report)).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "OpenZL decompressed size does not fit usize",
        )
    })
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
    decompress_rle_into(input, &mut output, None)?;
    Ok(output)
}

fn decompress_rle_into(
    input: &[u8],
    output: &mut Vec<u8>,
    maximum_output_len: Option<usize>,
) -> io::Result<()>
{
    output.clear();
    let result = (|| {
        let mut pos = 0usize;
        while pos < input.len() {
            let header = input[pos];
            pos += 1;
            let len = (header as usize & 0x7f) + 1;
            let output_end =
                output.len().checked_add(len).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "RLE output overflow",
                    )
                })?;
            if maximum_output_len.is_some_and(|maximum| output_end > maximum) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "RLE output exceeds its expected bound",
                ));
            }
            output.try_reserve(len).map_err(|reason| {
                io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    format!("unable to reserve RLE output: {reason}"),
                )
            })?;

            if header & 0x80 == 0 {
                let literal_end = pos.checked_add(len).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "RLE literal offset overflow",
                    )
                })?;
                if literal_end > input.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated RLE literal block",
                    ));
                }
                output.extend_from_slice(&input[pos..literal_end]);
                pos = literal_end;
            } else {
                let byte = *input.get(pos).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated RLE run block",
                    )
                })?;
                pos += 1;
                output.extend(std::iter::repeat_n(byte, len));
            }
        }
        Ok(())
    })();
    if result.is_err() {
        output.clear();
    }
    result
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
    let mut out = Vec::new();
    decompress_delta_u32_into(input, &mut out, None)?;
    Ok(out)
}

fn decompress_delta_u32_into(
    input: &[u8],
    output: &mut Vec<u8>,
    maximum_output_len: Option<usize>,
) -> io::Result<()>
{
    output.clear();
    if input.is_empty() {
        return Ok(());
    }

    let result = (|| {
        let mut cursor = 0usize;

        let first = decode_varint_u64(input, &mut cursor)?;
        if first > u32::MAX as u64 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "DeltaU32 first value exceeds u32",
            ));
        }
        append_delta_u32_value(output, first as u32, maximum_output_len)?;
        let mut previous = first as i64;

        while cursor < input.len() {
            let delta =
                zigzag_decode_u64(decode_varint_u64(input, &mut cursor)?);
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
            append_delta_u32_value(output, current as u32, maximum_output_len)?;
        }
        Ok(())
    })();
    if result.is_err() {
        output.clear();
    }
    result
}

fn append_delta_u32_value(
    output: &mut Vec<u8>,
    value: u32,
    maximum_output_len: Option<usize>,
) -> io::Result<()>
{
    let output_end = output.len().checked_add(4).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "DeltaU32 output overflow")
    })?;
    if maximum_output_len.is_some_and(|maximum| output_end > maximum) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "DeltaU32 output exceeds its expected bound",
        ));
    }
    output.try_reserve(4).map_err(|reason| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            format!("unable to reserve DeltaU32 output: {reason}"),
        )
    })?;
    output.extend_from_slice(&value.to_le_bytes());
    Ok(())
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
                state.compressor.compress(transformed.as_ref())
            }),
            CompressionType::LZ4 => {
                Ok(compress_prepend_size(transformed.as_ref()))
            }
            CompressionType::NONE => {
                log::debug!(
                    "Compress called for none, which involes copying bytes. Prefer not to use it!"
                );
                Ok(transformed.into_owned())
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
                    .write_all(transformed.as_ref())
                    .expect("Unable to compress with Brotli");
                compressor.flush().expect("Unable to flush Brotli");
                drop(compressor);
                Ok(output)
            }
            CompressionType::XZ => {
                let mut output = Vec::with_capacity(transformed.len());
                let mut compressor = XzEncoder::new(
                    std::io::Cursor::new(transformed.as_ref()),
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
                    .write_all(transformed.as_ref())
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
                    .write_all(transformed.as_ref())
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
                compressor.write_all(transformed.as_ref()).map_err(|err| {
                    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
                })?;
                compressor.finish().map_err(|err| {
                    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
                })?;
                Ok(output)
            }
            #[cfg(feature = "openzl")]
            CompressionType::OpenZL => compress_with_openzl_level(
                transformed.as_ref(),
                self.compression_level as i32,
            ),
            #[cfg(not(feature = "openzl"))]
            CompressionType::OpenZL => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "OpenZL compression requires the `openzl` feature",
            )),
            CompressionType::Rans => rans::compress(transformed.as_ref()),
            CompressionType::RansOrder2 => Err(order2_lane_required()),
            CompressionType::RLE => Ok(compress_rle(transformed.as_ref())),
            CompressionType::DeltaU32 => {
                compress_delta_u32(transformed.as_ref())
            }
        }
    }

    /// Decodes an encoded block into a freshly allocated buffer.
    pub fn decompress(&self, bytes: &[u8]) -> Result<Vec<u8>, std::io::Error>
    {
        let decompressed = match self.compression_type {
            CompressionType::ZSTD => with_zstd_decompressor(
                self.compression_dict.as_deref(),
                |decompressor| {
                    decompressor.decompress(bytes, MAX_DECOMPRESS_SIZE)
                },
            ),
            CompressionType::LZ4 => decompress_size_prepended(bytes)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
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
                decompressor.read_to_end(&mut output)?;
                Ok(output)
            }
            CompressionType::XZ => {
                let mut output = Vec::with_capacity(bytes.len());
                let mut decompressor = XzDecoder::new(bytes);
                decompressor.read_to_end(&mut output)?;
                Ok(output)
            }
            CompressionType::SNAPPY => {
                let mut output = Vec::with_capacity(bytes.len());
                let mut decompressor = snap::read::FrameDecoder::new(bytes);
                decompressor.read_to_end(&mut output)?;
                Ok(output)
            }
            CompressionType::GZIP => {
                let mut output = Vec::with_capacity(bytes.len());
                let mut decompressor = flate2::read::GzDecoder::new(bytes);
                decompressor.read_to_end(&mut output)?;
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
            CompressionType::OpenZL => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "OpenZL decompression requires the `openzl` feature",
            )),
            CompressionType::Rans => {
                rans::decompress(bytes, MAX_DECOMPRESS_SIZE)
            }
            CompressionType::RansOrder2 => Err(order2_lane_required()),
            CompressionType::RLE => decompress_rle(bytes),
            CompressionType::DeltaU32 => decompress_delta_u32(bytes),
        }?;

        self.pre_compression_transform.reverse_owned(decompressed)
    }

    fn decompress_codec_into(
        &self,
        bytes: &[u8],
        output: &mut Vec<u8>,
        maximum_output_len: Option<usize>,
    ) -> Result<(), std::io::Error>
    {
        match self.compression_type {
            CompressionType::ZSTD => {
                output.clear();
                if let Some(maximum) = maximum_output_len {
                    if output.capacity() > maximum {
                        *output = Vec::with_capacity(maximum);
                    } else if output.capacity() < maximum {
                        output.try_reserve_exact(maximum).map_err(|reason| {
                            io::Error::new(
                                io::ErrorKind::OutOfMemory,
                                format!(
                                    "unable to reserve bounded Zstd output: {reason}"
                                ),
                            )
                        })?;
                    }
                }
                with_zstd_decompressor(
                    self.compression_dict.as_deref(),
                    |decompressor| {
                        decompressor
                            .decompress_to_buffer(bytes, output)
                            .map(|_| ())
                    },
                )?;
            }
            CompressionType::NONE => {
                if maximum_output_len
                    .is_some_and(|maximum| bytes.len() > maximum)
                {
                    output.clear();
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "uncompressed output exceeds its expected bound",
                    ));
                }
                output.clear();
                output.extend_from_slice(bytes);
            }
            CompressionType::LZ4 => {
                let (uncompressed_size, payload) = lz4_uncompressed_size(bytes)
                    .map_err(|err| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid LZ4 size prefix: {err}"),
                        )
                    })?;
                if uncompressed_size > MAX_DECOMPRESS_SIZE {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "LZ4 block exceeds the decompression safety limit",
                    ));
                }
                if maximum_output_len
                    .is_some_and(|maximum| uncompressed_size > maximum)
                {
                    output.clear();
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "LZ4 output exceeds its expected bound",
                    ));
                }

                output.clear();
                output.resize(uncompressed_size, 0);
                let decoded_len =
                    match lz4_decompress_into(payload, output.as_mut_slice()) {
                        Ok(decoded_len) => decoded_len,
                        Err(err) => {
                            output.clear();
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "unable to decompress LZ4 block: {err}"
                                ),
                            ));
                        }
                    };
                if decoded_len != uncompressed_size {
                    output.clear();
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "LZ4 decoded length does not match its size prefix",
                    ));
                }
            }
            CompressionType::BROTLI => {
                read_decompressor_into(
                    brotli::Decompressor::new(bytes, bytes.len()),
                    output,
                    maximum_output_len,
                    "Brotli",
                )?;
            }
            CompressionType::XZ => {
                read_decompressor_into(
                    XzDecoder::new(bytes),
                    output,
                    maximum_output_len,
                    "XZ",
                )?;
            }
            CompressionType::SNAPPY => {
                read_decompressor_into(
                    snap::read::FrameDecoder::new(bytes),
                    output,
                    maximum_output_len,
                    "Snappy",
                )?;
            }
            CompressionType::GZIP => {
                read_decompressor_into(
                    flate2::read::GzDecoder::new(bytes),
                    output,
                    maximum_output_len,
                    "Gzip",
                )?;
            }
            CompressionType::BZIP2 => {
                read_decompressor_into(
                    bzip2::read::BzDecoder::new(bytes),
                    output,
                    maximum_output_len,
                    "Bzip2",
                )?;
            }
            #[cfg(feature = "openzl")]
            CompressionType::OpenZL => {
                if let Some(maximum) = maximum_output_len
                    && openzl_decompressed_size(bytes)? > maximum
                {
                    output.clear();
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "OpenZL output exceeds its expected bound",
                    ));
                }
                *output =
                    rust_openzl::decompress_serial(bytes).map_err(|err| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            err.to_string(),
                        )
                    })?;
            }
            #[cfg(not(feature = "openzl"))]
            CompressionType::OpenZL => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "OpenZL decompression requires the `openzl` feature",
                ));
            }
            CompressionType::RansOrder2 => return Err(order2_lane_required()),
            CompressionType::Rans => {
                *output = rans::decompress(
                    bytes,
                    maximum_output_len.unwrap_or(MAX_DECOMPRESS_SIZE),
                )?;
            }
            CompressionType::RLE => {
                decompress_rle_into(bytes, output, maximum_output_len)?;
            }
            CompressionType::DeltaU32 => {
                decompress_delta_u32_into(bytes, output, maximum_output_len)?;
            }
        }

        if maximum_output_len.is_some_and(|maximum| output.len() > maximum) {
            output.clear();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "decompressed output exceeds its expected bound",
            ));
        }

        Ok(())
    }

    fn maximum_pre_transform_len(
        &self,
        expected_decoded_len: usize,
    ) -> io::Result<usize>
    {
        let maximum = match self.pre_compression_transform {
            CompressionTransform::None => Some(expected_decoded_len),
            CompressionTransform::Pack2Bit => {
                expected_decoded_len.div_ceil(4).checked_add(4)
            }
            CompressionTransform::Pack3Bit => expected_decoded_len
                .checked_mul(3)
                .map(|bits| bits.div_ceil(8))
                .and_then(|len| len.checked_add(4)),
            CompressionTransform::Pack2BitMasked
            | CompressionTransform::Pack2BitMaskedRna => expected_decoded_len
                .checked_mul(2)
                .and_then(|escapes| {
                    escapes.checked_add(expected_decoded_len.div_ceil(4))
                })
                .and_then(|len| len.checked_add(8)),
            CompressionTransform::Pack2BitRuns => {
                expected_decoded_len.checked_add(8)
            }
            CompressionTransform::Pack2BitNpos => expected_decoded_len
                .checked_add(expected_decoded_len.div_ceil(4))
                .and_then(|len| len.checked_add(8)),
        }
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "pre-transform block length overflow",
            )
        })?;
        if maximum > MAX_DECOMPRESS_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pre-transform block exceeds the decompression safety limit",
            ));
        }
        Ok(maximum)
    }

    /// Decodes a codec frame but leaves its reversible nucleotide
    /// transform packed. The expected final decoded length bounds
    /// allocation and is validated exactly for untransformed
    /// blocks.
    pub(crate) fn decompress_pre_transform_into(
        &self,
        bytes: &[u8],
        expected_decoded_len: usize,
        output: &mut Vec<u8>,
    ) -> io::Result<()>
    {
        let maximum = self.maximum_pre_transform_len(expected_decoded_len)?;
        let initial_capacity = match self.compression_type {
            CompressionType::ZSTD => maximum,
            CompressionType::LZ4 => {
                let (lz4_len, _) =
                    lz4_uncompressed_size(bytes).map_err(|err| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid LZ4 size prefix: {err}"),
                        )
                    })?;
                if lz4_len > maximum {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "LZ4 pre-transform block exceeds its expected bound",
                    ));
                }
                lz4_len
            }
            CompressionType::NONE => {
                if bytes.len() > maximum {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "uncompressed pre-transform block exceeds its expected bound",
                    ));
                }
                bytes.len()
            }
            _ => 0,
        };

        output.clear();
        if output.capacity() < initial_capacity {
            output
                .try_reserve_exact(initial_capacity)
                .map_err(|reason| {
                    io::Error::new(
                        io::ErrorKind::OutOfMemory,
                        format!(
                            "unable to reserve pre-transform buffer: {reason}"
                        ),
                    )
                })?;
        }
        self.decompress_codec_into(bytes, output, Some(maximum))?;
        if output.len() > maximum {
            output.clear();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pre-transform block exceeds its expected bound",
            ));
        }
        if self.pre_compression_transform == CompressionTransform::None
            && output.len() != expected_decoded_len
        {
            output.clear();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "untransformed block length mismatch",
            ));
        }
        Ok(())
    }

    /// Decodes a complete block whose final length is known from the
    /// surrounding format. Both the codec output and transformed
    /// result are bounded by that declared length before allocation.
    pub(crate) fn decompress_known_len_into(
        &self,
        bytes: &[u8],
        expected_decoded_len: usize,
        output: &mut Vec<u8>,
    ) -> io::Result<()>
    {
        self.decompress_pre_transform_into(
            bytes,
            expected_decoded_len,
            output,
        )?;
        if self.pre_compression_transform == CompressionTransform::None {
            return Ok(());
        }

        let transformed = std::mem::take(output);
        if let Err(error) = self.reverse_range_into(
            &transformed,
            expected_decoded_len,
            0,
            expected_decoded_len,
            output,
        ) {
            output.clear();
            return Err(error);
        }
        Ok(())
    }

    /// Reverses only one final decoded range from a previously
    /// decompressed pre-transform block.
    pub(crate) fn reverse_range_into(
        &self,
        transformed: &[u8],
        expected_decoded_len: usize,
        decoded_start: usize,
        decoded_len: usize,
        output: &mut Vec<u8>,
    ) -> io::Result<()>
    {
        match self.pre_compression_transform {
            CompressionTransform::None => {
                let decoded_end = validate_transform_range(
                    transformed.len(),
                    expected_decoded_len,
                    decoded_start,
                    decoded_len,
                    "untransformed",
                )?;
                output.clear();
                output.extend_from_slice(
                    &transformed[decoded_start..decoded_end],
                );
                Ok(())
            }
            CompressionTransform::Pack2Bit => {
                unpack_nucleotides_2bit_range_into(
                    transformed,
                    expected_decoded_len,
                    decoded_start,
                    decoded_len,
                    output,
                )
            }
            CompressionTransform::Pack2BitMasked => {
                unpack_nucleotides_2bit_masked_range_into(
                    transformed,
                    expected_decoded_len,
                    decoded_start,
                    decoded_len,
                    output,
                )
            }
            CompressionTransform::Pack2BitMaskedRna => {
                unpack_nucleotides_2bit_masked_rna_range_into(
                    transformed,
                    expected_decoded_len,
                    decoded_start,
                    decoded_len,
                    output,
                )
            }
            CompressionTransform::Pack2BitRuns => unpack_2bit_runs_range(
                transformed,
                expected_decoded_len,
                decoded_start,
                decoded_len,
                output,
            ),
            CompressionTransform::Pack2BitNpos => {
                unpack_nucleotides_2bit_npos_range_into(
                    transformed,
                    expected_decoded_len,
                    decoded_start,
                    decoded_len,
                    output,
                )
            }
            CompressionTransform::Pack3Bit => {
                unpack_nucleotides_3bit_range_into(
                    transformed,
                    expected_decoded_len,
                    decoded_start,
                    decoded_len,
                    output,
                )
            }
        }
    }

    /// Decodes one codec frame and materializes only the requested
    /// final decoded range. `transformed_scratch` is retained
    /// across calls.
    #[cfg(test)]
    pub(crate) fn decompress_range_into(
        &self,
        bytes: &[u8],
        expected_decoded_len: usize,
        decoded_start: usize,
        decoded_len: usize,
        transformed_scratch: &mut Vec<u8>,
        output: &mut Vec<u8>,
    ) -> io::Result<()>
    {
        self.decompress_pre_transform_into(
            bytes,
            expected_decoded_len,
            transformed_scratch,
        )?;
        self.reverse_range_into(
            transformed_scratch,
            expected_decoded_len,
            decoded_start,
            decoded_len,
            output,
        )
    }

    /// Decodes an encoded block into a caller-provided buffer.
    pub fn decompress_into(
        &self,
        bytes: &[u8],
        output: &mut Vec<u8>,
    ) -> Result<(), std::io::Error>
    {
        self.decompress_codec_into(bytes, output, None)?;

        if !matches!(self.pre_compression_transform, CompressionTransform::None)
        {
            let reversed = self.pre_compression_transform.reverse(output)?;
            *output = reversed;
        }
        Ok(())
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

fn order2_lane_required() -> io::Error
{
    io::Error::new(
        io::ErrorKind::Unsupported,
        "previous-two rANS requires a record-group quality lane",
    )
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
    if compression_type == CompressionType::Rans
        && !CompressionType::rans_available()
    {
        return Err(rans::unsupported_error());
    }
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

    if compression_type == CompressionType::RansOrder2
        && compression_dict_len > crate::record_group::MAX_ORDER2_MODEL_BYTES
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "previous-two quality model exceeds its size bound",
        ));
    }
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
            CompressionType::Rans | CompressionType::RansOrder2 => 1,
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
            CompressionType::Rans | CompressionType::RansOrder2 => (1, 1),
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

    fn reset_zstd_decompressor_state()
    {
        ZSTD_DECOMPRESSOR.with_borrow_mut(|state| {
            state.dict = None;
            state.decompressor = zstd_decompressor(None);
            state.dictionary_loads = 0;
        });
    }

    fn zstd_dictionary_loads() -> usize
    {
        ZSTD_DECOMPRESSOR.with_borrow(|state| state.dictionary_loads)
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
            CompressionType::Rans,
            CompressionType::RansOrder2,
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
            CompressionTransform::Pack2BitMaskedRna,
            CompressionTransform::Pack2BitNpos,
            CompressionTransform::Pack3Bit,
            CompressionTransform::Pack2BitRuns,
        ];

        for transform in transforms {
            let code = transform.code();
            let roundtrip = CompressionTransform::from_code(code)
                .expect("invalid transform code");
            assert_eq!(transform, roundtrip);
        }
    }

    #[test]
    fn no_transform_reverse_owned_reuses_decoded_allocation()
    {
        let decoded = b"decoded block contents".to_vec();
        let decoded_ptr = decoded.as_ptr();

        let output = CompressionTransform::None
            .reverse_owned(decoded)
            .expect("no-transform reverse");

        assert_eq!(output.as_ptr(), decoded_ptr);
        assert_eq!(output, b"decoded block contents");
    }

    #[test]
    fn lz4_decompress_into_reuses_caller_allocation()
    {
        let input = b"ACGTN0123456789".repeat(4096);
        let config = CompressionConfig::new()
            .with_compression_type(CompressionType::LZ4)
            .with_compression_level(0);
        let compressed = config.compress(&input).expect("compress LZ4");
        let mut output = Vec::with_capacity(input.len());
        let output_ptr = output.as_ptr();

        config
            .decompress_into(&compressed, &mut output)
            .expect("decompress LZ4 into caller buffer");

        assert_eq!(output.as_ptr(), output_ptr);
        assert_eq!(output, input);
    }

    #[test]
    fn zstd_dictionary_decompressor_is_reused_by_dictionary_content()
    {
        let dictionary_a = b"ACGTN reference dictionary alpha ".repeat(64);
        let dictionary_b = b"protein dictionary beta MTEYKLVVVG ".repeat(64);
        let payload_a =
            b"ACGTN reference dictionary alpha sequence payload ".repeat(512);
        let payload_b =
            b"protein dictionary beta MTEYKLVVVG payload ".repeat(512);
        let config_a = CompressionConfig::new()
            .with_compression_level(3)
            .with_compression_dict(Some(dictionary_a.clone()));
        let same_content_a = CompressionConfig::new()
            .with_compression_level(3)
            .with_compression_dict(Some(dictionary_a));
        let config_b = CompressionConfig::new()
            .with_compression_level(3)
            .with_compression_dict(Some(dictionary_b));
        let no_dictionary = CompressionConfig::new().with_compression_level(3);
        let compressed_a = config_a.compress(&payload_a).expect("compress A");
        let compressed_b = config_b.compress(&payload_b).expect("compress B");
        let compressed_plain =
            no_dictionary.compress(&payload_a).expect("compress plain");

        reset_zstd_decompressor_state();
        assert_eq!(zstd_dictionary_loads(), 0);

        assert_eq!(
            config_a.decompress(&compressed_a).expect("decode A"),
            payload_a
        );
        assert_eq!(zstd_dictionary_loads(), 1);

        let mut output = Vec::with_capacity(payload_a.len());
        same_content_a
            .decompress_into(&compressed_a, &mut output)
            .expect("decode same-content A");
        assert_eq!(output, payload_a);
        assert_eq!(zstd_dictionary_loads(), 1);

        output.clear();
        output.reserve(payload_b.len());
        config_b
            .decompress_into(&compressed_b, &mut output)
            .expect("decode B");
        assert_eq!(output, payload_b);
        assert_eq!(zstd_dictionary_loads(), 2);

        assert_eq!(
            config_a
                .decompress(&compressed_a)
                .expect("switch back to A"),
            payload_a
        );
        assert_eq!(zstd_dictionary_loads(), 3);

        assert_eq!(
            no_dictionary
                .decompress(&compressed_plain)
                .expect("decode without dictionary"),
            payload_a
        );
        assert_eq!(zstd_dictionary_loads(), 4);
        assert_eq!(
            no_dictionary
                .decompress(&compressed_plain)
                .expect("reuse no-dictionary decoder"),
            payload_a
        );
        assert_eq!(zstd_dictionary_loads(), 4);
    }

    #[test]
    fn zstd_dictionary_decompressor_remains_usable_after_corrupt_input()
    {
        let dictionary = b"dictionary recovery ACGTN ".repeat(64);
        let payload = b"dictionary recovery ACGTN payload ".repeat(256);
        let config = CompressionConfig::new()
            .with_compression_level(3)
            .with_compression_dict(Some(dictionary));
        let compressed = config.compress(&payload).expect("compress payload");
        reset_zstd_decompressor_state();

        assert_eq!(
            config.decompress(&compressed).expect("initial decode"),
            payload
        );
        assert_eq!(zstd_dictionary_loads(), 1);
        assert!(config.decompress(&[0xff, 0x00, 0x7f]).is_err());
        assert_eq!(zstd_dictionary_loads(), 1);
        assert_eq!(
            config.decompress(&compressed).expect("decode after error"),
            payload
        );
        assert_eq!(zstd_dictionary_loads(), 1);
    }

    #[test]
    fn lz4_decompress_into_supports_dna_transforms()
    {
        let input = b"ACGTNNRYMKSWBDHVacgtn".repeat(2048);
        let config = CompressionConfig::new()
            .with_compression_type(CompressionType::LZ4)
            .with_compression_level(0)
            .with_pre_compression_transform(
                CompressionTransform::Pack2BitMasked,
            );
        let compressed = config.compress(&input).expect("compress LZ4 DNA");
        let mut output = Vec::new();

        config
            .decompress_into(&compressed, &mut output)
            .expect("decompress transformed LZ4");

        assert_eq!(output, input);
    }

    #[test]
    fn lz4_decompress_into_rejects_corrupt_frames_without_panicking()
    {
        let config = CompressionConfig::new()
            .with_compression_type(CompressionType::LZ4)
            .with_compression_level(0);
        let mut output = b"stale output".to_vec();

        assert!(config.decompress_into(&[1, 2, 3], &mut output).is_err());
        assert!(
            config
                .decompress_into(&u32::MAX.to_le_bytes(), &mut output)
                .is_err()
        );
        assert!(
            config
                .decompress_into(&[4, 0, 0, 0, 0], &mut output)
                .is_err()
        );
        assert!(output.is_empty());
    }

    #[test]
    fn streaming_codecs_decompress_into_reuse_caller_capacity()
    {
        let input =
            b"ACGTN-quality-and-header-like-data-0123456789".repeat(512);
        for compression_type in [
            CompressionType::BROTLI,
            CompressionType::XZ,
            CompressionType::SNAPPY,
            CompressionType::GZIP,
            CompressionType::BZIP2,
        ] {
            let config = CompressionConfig::new()
                .with_compression_type(compression_type)
                .with_compression_level(
                    compression_type.default_compression_level(),
                );
            let compressed = config.compress(&input).expect("compress block");
            let mut output = Vec::with_capacity(input.len() + 1024);
            let output_ptr = output.as_ptr();

            config
                .decompress_into(&compressed, &mut output)
                .expect("decompress block into caller buffer");

            assert_eq!(output.as_ptr(), output_ptr, "{compression_type:?}");
            assert_eq!(output, input, "{compression_type:?}");
        }
    }

    #[test]
    fn known_length_streaming_decode_rejects_expansion_past_bound()
    {
        let payload = vec![b'A'; 256 * 1024];
        let compression_types = vec![
            CompressionType::BROTLI,
            CompressionType::XZ,
            CompressionType::SNAPPY,
            CompressionType::GZIP,
            CompressionType::BZIP2,
            CompressionType::RLE,
            CompressionType::DeltaU32,
        ];
        #[cfg(feature = "openzl")]
        let compression_types = {
            let mut compression_types = compression_types;
            compression_types.push(CompressionType::OpenZL);
            compression_types
        };

        for compression_type in compression_types {
            let level = match compression_type {
                CompressionType::BROTLI
                | CompressionType::XZ
                | CompressionType::GZIP
                | CompressionType::BZIP2 => 1,
                _ => compression_type.default_compression_level(),
            };
            let config = CompressionConfig::new()
                .with_compression_type(compression_type)
                .with_compression_level(level);
            let compressed = config.compress(&payload).expect("compress bomb");
            let mut output = Vec::new();

            let error = config
                .decompress_pre_transform_into(&compressed, 1024, &mut output)
                .expect_err("known-length decode must reject expansion");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(output.is_empty(), "{compression_type:?}");
            assert!(output.capacity() < payload.len(), "{compression_type:?}");

            config
                .decompress_into(&compressed, &mut output)
                .expect("generic decode remains unbounded");
            assert_eq!(output, payload, "{compression_type:?}");
        }
    }

    #[test]
    fn bounded_streaming_decode_clears_partial_output_after_corruption()
    {
        struct PartialThenCorrupt
        {
            emitted_partial_output: bool,
        }

        impl Read for PartialThenCorrupt
        {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize>
            {
                if self.emitted_partial_output {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "corrupt compressed frame",
                    ));
                }

                self.emitted_partial_output = true;
                let partial = b"partially decoded bytes";
                let copied = partial.len().min(buffer.len());
                buffer[..copied].copy_from_slice(&partial[..copied]);
                Ok(copied)
            }
        }

        let mut output = b"stale caller output".to_vec();
        let error = read_decompressor_into(
            PartialThenCorrupt {
                emitted_partial_output: false,
            },
            &mut output,
            Some(1024),
            "test codec",
        )
        .expect_err("corrupt decoder must fail");

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(output.is_empty());
    }

    #[test]
    fn bounded_streaming_decode_reuses_capacity_for_valid_blocks()
    {
        let payload = b"bounded streaming output payload ".repeat(256);
        for compression_type in [
            CompressionType::BROTLI,
            CompressionType::XZ,
            CompressionType::SNAPPY,
            CompressionType::GZIP,
            CompressionType::BZIP2,
        ] {
            let config = CompressionConfig::new()
                .with_compression_type(compression_type)
                .with_compression_level(match compression_type {
                    CompressionType::BROTLI
                    | CompressionType::XZ
                    | CompressionType::GZIP
                    | CompressionType::BZIP2 => 1,
                    _ => compression_type.default_compression_level(),
                });
            let compressed = config.compress(&payload).expect("compress");
            let mut output = Vec::with_capacity(payload.len() + 64);
            let output_ptr = output.as_ptr();

            config
                .decompress_pre_transform_into(
                    &compressed,
                    payload.len(),
                    &mut output,
                )
                .expect("bounded exact decode");

            assert_eq!(output.as_ptr(), output_ptr, "{compression_type:?}");
            assert_eq!(output, payload, "{compression_type:?}");
        }
    }

    #[test]
    fn transformed_range_decode_matches_full_decode()
    {
        let cases = [
            (
                CompressionTransform::None,
                b"arbitrary sequence bytes including Uu and symbols".repeat(17),
            ),
            (CompressionTransform::Pack2Bit, b"ACGT".repeat(193)),
            (
                CompressionTransform::Pack2BitMasked,
                b"ACGTUuacgtNRYMKSWBDHV".repeat(67),
            ),
            (
                CompressionTransform::Pack2BitMaskedRna,
                b"ACGUTtacguNRYMKSWBDHV".repeat(67),
            ),
            (
                CompressionTransform::Pack2BitNpos,
                b"ACGTNNACGTNACGT".repeat(73),
            ),
            (CompressionTransform::Pack3Bit, b"ACGTNU".repeat(131)),
        ];

        for (transform, input) in cases {
            let config = CompressionConfig::new()
                .with_compression_type(CompressionType::ZSTD)
                .with_compression_level(1)
                .with_pre_compression_transform(transform);
            let compressed = config.compress(&input).expect("compress range");
            let mut transformed = Vec::new();
            config
                .decompress_pre_transform_into(
                    &compressed,
                    input.len(),
                    &mut transformed,
                )
                .expect("decompress pre-transform block");

            let mut full_output = Vec::new();
            config
                .decompress_known_len_into(
                    &compressed,
                    input.len(),
                    &mut full_output,
                )
                .expect("decompress complete known-length block");
            assert_eq!(full_output, input, "{transform:?} full decode");

            let ranges = [
                (0, 0),
                (0, 1),
                (1, 31),
                (input.len() / 3, 257),
                (input.len() - 37, 37),
                (input.len(), 0),
            ];
            for (start, len) in ranges {
                let mut output = Vec::new();
                config
                    .reverse_range_into(
                        &transformed,
                        input.len(),
                        start,
                        len,
                        &mut output,
                    )
                    .expect("reverse decoded range");
                assert_eq!(
                    output,
                    input[start..start + len],
                    "{transform:?} range {start}..{}",
                    start + len
                );
            }

            let mut one_shot_scratch = Vec::new();
            let mut one_shot_output = Vec::new();
            config
                .decompress_range_into(
                    &compressed,
                    input.len(),
                    19,
                    101,
                    &mut one_shot_scratch,
                    &mut one_shot_output,
                )
                .expect("one-shot range decode");
            assert_eq!(one_shot_output, input[19..120], "{transform:?}");
        }
    }

    #[test]
    fn packed_dna_range_decode_materializes_only_the_requested_bases()
    {
        let input = b"ACGT".repeat(32 * 1024);
        let config = CompressionConfig::new()
            .with_compression_type(CompressionType::LZ4)
            .with_compression_level(0)
            .with_pre_compression_transform(CompressionTransform::Pack2Bit);
        let compressed = config.compress(&input).expect("compress packed DNA");
        let mut transformed = Vec::new();
        let mut output = Vec::new();

        config
            .decompress_range_into(
                &compressed,
                input.len(),
                65_123,
                1_000,
                &mut transformed,
                &mut output,
            )
            .expect("decode 1kb packed-DNA window");

        assert_eq!(output, input[65_123..66_123]);
        assert_eq!(output.len(), 1_000);
        assert_eq!(transformed.len(), 4 + input.len().div_ceil(4));
        assert!(transformed.len() < input.len() / 3);
    }

    #[test]
    fn two_bit_blocks_preserve_all_codes_and_partial_quads_for_both_alphabets()
    {
        let packed: Vec<_> = (0..=255u8).cycle().take(512).collect();
        for (table, fourth) in
            [(&UNPACK2_QUAD_TABLE, b'T'), (&UNPACK2_RNA_QUAD_TABLE, b'U')]
        {
            let alphabet = [b'A', b'C', b'G', fourth];
            let expected: Vec<_> = packed
                .iter()
                .flat_map(|byte| {
                    [6, 4, 2, 0]
                        .map(|shift| alphabet[((byte >> shift) & 3) as usize])
                })
                .collect();
            let mut output = Vec::new();
            for start in 0..4 {
                for len in
                    [0, 1, 63, 64, 127, 128, 129, 193, expected.len() - start]
                {
                    unpack_nucleotides_2bit_base_range_into_with_table(
                        &packed,
                        start,
                        start + len,
                        &mut output,
                        table,
                    );
                    assert_eq!(output, expected[start..start + len]);
                }
            }
        }
    }

    #[test]
    fn two_bit_quad_range_decode_covers_every_edge_alignment()
    {
        let input = b"ACGTTGCAACGTGATTACACCGGTACGTACGTTGCACAGTACGTACCA";
        let transformed = pack_nucleotides_2bit(input).expect("pack 2-bit");
        let packed = &transformed[4..];
        let mut quad_output = Vec::new();
        let mut scalar_output = Vec::new();

        for start in 0..=input.len() {
            for end in start..=input.len() {
                unpack_nucleotides_2bit_base_range_into(
                    packed,
                    start,
                    end,
                    &mut quad_output,
                );
                unpack_nucleotides_2bit_base_range_into_scalar(
                    packed,
                    start,
                    end,
                    &mut scalar_output,
                );
                assert_eq!(quad_output, input[start..end]);
                assert_eq!(quad_output, scalar_output);
            }
        }
    }

    #[test]
    fn masked_escape_delta_widths_preserve_the_literal_and_cursor()
    {
        for delta in [0, 1, 127, 128, 16_383, 16_384, 1 << 21, u32::MAX] {
            let mut input = vec![0xff];
            encode_varint_u64(u64::from(delta), &mut input);
            let literal = input.len();
            input.extend_from_slice(&[0xfa, 0x00]);
            let mut cursor = 1;
            assert_eq!(
                read_masked_escape(&input, &mut cursor).unwrap(),
                (delta, 0xfa)
            );
            assert_eq!(cursor, literal + 1);
            let mut truncated_cursor = 1;
            assert!(
                read_masked_escape(&input[..literal], &mut truncated_cursor)
                    .is_err()
            );
        }
    }

    #[test]
    fn masked_escape_runs_restore_only_the_requested_interval()
    {
        for transform in [
            CompressionTransform::Pack2BitMasked,
            CompressionTransform::Pack2BitMaskedRna,
        ] {
            let config = CompressionConfig::new()
                .with_compression_type(CompressionType::NONE)
                .with_pre_compression_transform(transform);
            for run_len in [0, 1, 15, 16, 17, 31, 32, 33] {
                // Escape at zero, a multibyte delta, then consecutive literals.
                let mut source = vec![b'A'; 180];
                source[0] = b'N';
                for (i, base) in
                    source[130..130 + run_len].iter_mut().enumerate()
                {
                    *base = b"acu?ng"[i % 6];
                }
                let encoded = config.compress(&source).unwrap();
                let mut out = Vec::new();
                for start in [0, 1, 127, 130, 131, 145, 146, 162, 179, 180] {
                    for end in start..=source.len() {
                        config
                            .reverse_range_into(
                                &encoded,
                                source.len(),
                                start,
                                end - start,
                                &mut out,
                            )
                            .unwrap();
                        assert_eq!(out, source[start..end]);
                    }
                }
            }
        }
    }

    #[test]
    fn masked_escape_runs_validate_positions_outside_the_requested_interval()
    {
        let config = CompressionConfig::new()
            .with_compression_type(CompressionType::NONE)
            .with_pre_compression_transform(
                CompressionTransform::Pack2BitMasked,
            );
        let source = [b'n'; 33];
        let encoded = config.compress(&source).unwrap();
        let payload = 4 + source.len().div_ceil(4) + 4;
        let reject = |input: &[u8]| {
            let err = config
                .reverse_range_into(input, source.len(), 0, 1, &mut Vec::new())
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        };

        let mut past_end = encoded.clone();
        past_end[payload] = 1; // The final run ends one past the last valid index.
        reject(&past_end);
        for i in 1..source.len() {
            let mut duplicate = encoded.clone();
            duplicate[payload + 2 * i] = 0;
            reject(&duplicate);
        }
        reject(&encoded[..encoded.len() - 1]);
        let mut trailing = encoded;
        trailing.push(1);
        reject(&trailing);
    }

    #[test]
    fn transformed_range_decode_rejects_corrupt_layouts()
    {
        let masked_config = CompressionConfig::new()
            .with_compression_type(CompressionType::NONE)
            .with_pre_compression_transform(
                CompressionTransform::Pack2BitMasked,
            );
        let input = b"ACGTUuacgtNRYMKSWBDHV";
        let mut masked = masked_config.compress(input).expect("pack masked");
        masked.push(0);
        assert!(
            masked_config
                .reverse_range_into(
                    &masked,
                    input.len(),
                    0,
                    input.len(),
                    &mut Vec::new(),
                )
                .is_err()
        );

        let pack2_config = CompressionConfig::new()
            .with_compression_type(CompressionType::NONE)
            .with_pre_compression_transform(CompressionTransform::Pack2Bit);
        let mut pack2 = pack2_config.compress(b"ACGT").expect("pack 2-bit");
        pack2.push(0);
        assert!(
            pack2_config
                .reverse_range_into(&pack2, 4, 0, 4, &mut Vec::new())
                .is_err()
        );

        let pack3_config = CompressionConfig::new()
            .with_compression_type(CompressionType::NONE)
            .with_pre_compression_transform(CompressionTransform::Pack3Bit);
        let mut pack3 = pack3_config.compress(b"AAA").expect("pack 3-bit");
        pack3[4] = 0b1100_0000;
        assert!(
            pack3_config
                .reverse_range_into(&pack3, 3, 0, 3, &mut Vec::new())
                .is_err()
        );

        assert!(
            pack2_config
                .reverse_range_into(
                    &pack2[..pack2.len() - 1],
                    5,
                    0,
                    4,
                    &mut Vec::new()
                )
                .is_err()
        );
        assert!(
            pack2_config
                .reverse_range_into(
                    &pack2[..pack2.len() - 1],
                    4,
                    usize::MAX,
                    2,
                    &mut Vec::new(),
                )
                .is_err()
        );
    }

    #[cfg(not(feature = "openzl"))]
    #[test]
    fn openzl_without_feature_returns_unsupported_errors()
    {
        let config = CompressionConfig::new()
            .with_compression_type(CompressionType::OpenZL);
        let mut output = Vec::new();

        assert_eq!(
            config.compress(b"payload").unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            config.decompress(b"payload").unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            config
                .decompress_into(b"payload", &mut output)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn compression_transform_yaml_name_parse()
    {
        let parsed: CompressionConfig = yaml_serde::from_str(
            "compression_type: ZSTD\ncompression_level: 3\npre_compression_transform: pack2_bit_masked\n",
        )
        .expect("yaml parse");
        assert_eq!(
            parsed.pre_compression_transform,
            CompressionTransform::Pack2BitMasked
        );

        let parsed: CompressionConfig = yaml_serde::from_str(
            "compression_type: ZSTD\ncompression_level: 3\npre_compression_transform: pack2_bit_npos\n",
        )
        .expect("yaml parse");
        assert_eq!(
            parsed.pre_compression_transform,
            CompressionTransform::Pack2BitNpos
        );

        let parsed: CompressionConfig = yaml_serde::from_str(
            "compression_type: ZSTD\ncompression_level: 3\npre_compression_transform: pack2_bit_masked_rna\n",
        )
        .expect("RNA YAML parse");
        assert_eq!(
            parsed.pre_compression_transform,
            CompressionTransform::Pack2BitMaskedRna
        );
    }

    #[test]
    fn masked_pack_preserves_payload_padding_and_escape_deltas()
    {
        let input = b"AcgUTn";
        let prefix = [6, 0, 0, 0, 0x1b, 0xc0, 4, 0, 0, 0];
        let dna = [1, b'c', 1, b'g', 1, b'U', 2, b'n'];
        let rna = [1, b'c', 1, b'g', 2, b'T', 1, b'n'];
        assert_eq!(
            pack_nucleotides_2bit_masked(input).unwrap(),
            [prefix.as_slice(), &dna].concat()
        );
        assert_eq!(
            pack_nucleotides_2bit_masked_rna(input).unwrap(),
            [prefix.as_slice(), &rna].concat()
        );
    }

    #[test]
    fn roundtrip_pack2bit_masked_with_ambiguity()
    {
        let input = b"ACGTUNRYMKSWBDHVacgtunrymkswbdhv".to_vec();
        let encoded =
            pack_nucleotides_2bit_masked(&input).expect("masked 2-bit encode");
        let decoded = unpack_nucleotides_2bit_masked(&encoded)
            .expect("masked 2-bit decode");
        assert_eq!(decoded, input);
    }

    #[test]
    fn roundtrip_rna_masked_2bit_preserves_t_u_case_and_ambiguity()
    {
        let input = b"ACGUTNRYMKSWBDHVacgutnrymkswbdhv".to_vec();
        let encoded = pack_nucleotides_2bit_masked_rna(&input)
            .expect("RNA masked 2-bit encode");
        let decoded = unpack_nucleotides_2bit_masked_rna(&encoded)
            .expect("RNA masked 2-bit decode");
        assert_eq!(decoded, input);
    }

    #[test]
    fn rna_masked_2bit_avoids_u_escape_overhead()
    {
        let input = b"ACGU".repeat(4096);
        let dna = pack_nucleotides_2bit_masked(&input)
            .expect("DNA masked transform accepts U as escapes");
        let rna = pack_nucleotides_2bit_masked_rna(&input)
            .expect("RNA masked transform");
        assert!(rna.len() * 2 < dna.len());
        assert_eq!(unpack_nucleotides_2bit_masked_rna(&rna).unwrap(), input);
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
        assert_eq!(roundtrip, input);
    }

    #[test]
    fn pack2bit_rejects_rna_and_softmasked_input()
    {
        assert!(pack_nucleotides_2bit(b"ACGU").is_err());
        assert!(pack_nucleotides_2bit(b"acgt").is_err());
    }

    #[test]
    fn roundtrip_pack3bit_preserves_rna_u()
    {
        let input = b"ACGTNUNUT".to_vec();
        let encoded =
            pack_nucleotides_3bit(&input).expect("3-bit encode with RNA");
        let decoded =
            unpack_nucleotides_3bit(&encoded).expect("3-bit decode with RNA");
        assert_eq!(decoded, input);
        assert!(pack_nucleotides_3bit(b"acgt").is_err());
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
        assert!(pack_nucleotides_2bit_npos(b"acgtn").is_err());
    }
}
