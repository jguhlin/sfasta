use super::{
    CompressionConfig, CompressionType, MAX_DECOMPRESS_SIZE,
    decompress_delta_u32_into, decompress_rle_into, order2_lane_required, rans,
    with_zstd_decompressor,
};
use liblzma::read::XzDecoder;
use lz4_flex::block::{
    decompress_into as lz4_decompress_into, decompress_size_prepended,
    uncompressed_size as lz4_uncompressed_size,
};
use std::io::{self, Read};

pub(super) fn decode_owned(
    config: &CompressionConfig,
    bytes: &[u8],
) -> io::Result<Vec<u8>>
{
    // These codecs have allocating APIs with their own sizing policies.
    let capacity = match config.compression_type {
        CompressionType::ZSTD => {
            return with_zstd_decompressor(
                config.compression_dict.as_deref(),
                |decoder| decoder.decompress(bytes, MAX_DECOMPRESS_SIZE),
            );
        }
        CompressionType::LZ4 => {
            return decompress_size_prepended(bytes).map_err(|error| {
                io::Error::new(io::ErrorKind::InvalidData, error)
            });
        }
        CompressionType::NONE => return Ok(bytes.to_vec()),
        CompressionType::BZIP2 => bytes.len() * 8,
        CompressionType::BROTLI
        | CompressionType::XZ
        | CompressionType::SNAPPY
        | CompressionType::GZIP => bytes.len(),
        _ => 0,
    };
    let mut output = Vec::with_capacity(capacity);
    decode_into(config, bytes, &mut output, None).map_err(|error| {
        if config.compression_type == CompressionType::BZIP2 {
            io::Error::new(io::ErrorKind::InvalidData, error.to_string())
        } else {
            error
        }
    })?;
    Ok(output)
}

pub(super) fn decode_into(
    config: &CompressionConfig,
    bytes: &[u8],
    output: &mut Vec<u8>,
    maximum: Option<usize>,
) -> io::Result<()>
{
    match config.compression_type {
        CompressionType::ZSTD => decode_zstd(config, bytes, output, maximum),
        CompressionType::LZ4 => decode_lz4(bytes, output, maximum),
        CompressionType::NONE => decode_raw(bytes, output, maximum),
        CompressionType::BROTLI => read_decompressor_into(
            brotli::Decompressor::new(bytes, bytes.len()),
            output,
            maximum,
            "Brotli",
        ),
        CompressionType::XZ => {
            read_decompressor_into(XzDecoder::new(bytes), output, maximum, "XZ")
        }
        CompressionType::SNAPPY => read_decompressor_into(
            snap::read::FrameDecoder::new(bytes),
            output,
            maximum,
            "Snappy",
        ),
        CompressionType::GZIP => read_decompressor_into(
            flate2::read::GzDecoder::new(bytes),
            output,
            maximum,
            "Gzip",
        ),
        CompressionType::BZIP2 => read_decompressor_into(
            bzip2::read::BzDecoder::new(bytes),
            output,
            maximum,
            "Bzip2",
        ),
        CompressionType::OpenZL => decode_openzl(bytes, output, maximum),
        CompressionType::RansOrder2 => Err(order2_lane_required()),
        CompressionType::Rans => {
            *output = rans::decompress(
                bytes,
                maximum.unwrap_or(MAX_DECOMPRESS_SIZE),
            )?;
            Ok(())
        }
        CompressionType::RLE => decompress_rle_into(bytes, output, maximum),
        CompressionType::DeltaU32 => {
            decompress_delta_u32_into(bytes, output, maximum)
        }
    }?;
    validate_bound(output, output.len(), maximum, "decompressed")
}

fn validate_bound(
    output: &mut Vec<u8>,
    len: usize,
    maximum: Option<usize>,
    codec_name: &str,
) -> io::Result<()>
{
    if maximum.is_some_and(|limit| len > limit) {
        output.clear();
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{codec_name} output exceeds its expected bound"),
        ));
    }
    Ok(())
}

fn reserve_bounded_output(output: &mut Vec<u8>, len: usize) -> io::Result<()>
{
    output.try_reserve_exact(len).map_err(|reason| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            format!("unable to reserve bounded decompression output: {reason}"),
        )
    })
}

fn decode_raw(
    bytes: &[u8],
    output: &mut Vec<u8>,
    maximum: Option<usize>,
) -> io::Result<()>
{
    validate_bound(output, bytes.len(), maximum, "uncompressed")?;
    output.clear();
    if maximum.is_some() {
        reserve_bounded_output(output, bytes.len())?;
    }
    output.extend_from_slice(bytes);
    Ok(())
}

fn decode_zstd(
    config: &CompressionConfig,
    bytes: &[u8],
    output: &mut Vec<u8>,
    maximum: Option<usize>,
) -> io::Result<()>
{
    output.clear();
    if let Some(limit) = maximum {
        if output.capacity() > limit {
            *output = Vec::new();
        }
        reserve_bounded_output(output, limit)?;
    }
    with_zstd_decompressor(config.compression_dict.as_deref(), |decoder| {
        decoder.decompress_to_buffer(bytes, output).map(|_| ())
    })
}

fn decode_lz4(
    bytes: &[u8],
    output: &mut Vec<u8>,
    maximum: Option<usize>,
) -> io::Result<()>
{
    let (size, payload) = lz4_uncompressed_size(bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid LZ4 size prefix: {error}"),
        )
    })?;
    if size > MAX_DECOMPRESS_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "LZ4 block exceeds the decompression safety limit",
        ));
    }
    validate_bound(output, size, maximum, "LZ4")?;
    output.clear();
    if maximum.is_some() {
        reserve_bounded_output(output, size)?;
    }
    output.resize(size, 0);
    let len = lz4_decompress_into(payload, output.as_mut_slice()).map_err(
        |error| {
            output.clear();
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unable to decompress LZ4 block: {error}"),
            )
        },
    )?;
    if len != size {
        output.clear();
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "LZ4 decoded length does not match its size prefix",
        ));
    }
    Ok(())
}

#[cfg(feature = "openzl")]
fn decode_openzl(
    bytes: &[u8],
    output: &mut Vec<u8>,
    maximum: Option<usize>,
) -> io::Result<()>
{
    if maximum.is_some() {
        let len = super::openzl_decompressed_size(bytes)?;
        validate_bound(output, len, maximum, "OpenZL")?;
    }
    *output = rust_openzl::decompress_serial(bytes).map_err(|error| {
        io::Error::new(io::ErrorKind::InvalidData, error.to_string())
    })?;
    Ok(())
}

#[cfg(not(feature = "openzl"))]
fn decode_openzl(_: &[u8], _: &mut Vec<u8>, _: Option<usize>)
-> io::Result<()>
{
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "OpenZL decompression requires the `openzl` feature",
    ))
}

pub(super) fn read_decompressor_into<R: Read>(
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
        validate_bound(output, output.len(), Some(maximum), codec_name)?;
    } else {
        if let Err(error) = decoder.read_to_end(output) {
            output.clear();
            return Err(error);
        }
    }
    Ok(())
}
