//! Zstd framing compatibility for block-layout archives.

use super::{
    CompressionConfig, CompressionType, MAX_DECOMPRESS_SIZE,
    ZstdDecompressorState, reverse_buffer,
};
use std::{cell::RefCell, io};

thread_local! {
    static ZSTD_STANDARD_DECOMPRESSOR: RefCell<ZstdDecompressorState> = RefCell::new(
        ZstdDecompressorState {
            dict: None,
            decompressor: zstd::bulk::Decompressor::new()
                .expect("Unable to initialize standard Zstd decoder"),
            #[cfg(test)]
            dictionary_loads: 0,
        }
    );

}

fn is_standard_zstd(config: &CompressionConfig, bytes: &[u8]) -> bool
{
    config.compression_type == CompressionType::ZSTD
        && bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
}

pub(crate) fn decompress(
    config: &CompressionConfig,
    bytes: &[u8],
) -> io::Result<Vec<u8>>
{
    if !is_standard_zstd(config, bytes) {
        return config.decompress(bytes);
    }
    let decoded = ZSTD_STANDARD_DECOMPRESSOR.with_borrow_mut(|state| {
        state.decode_with_dictionary(
            config.compression_dict.as_deref(),
            |decoder| decoder.decompress(bytes, MAX_DECOMPRESS_SIZE),
        )
    })?;
    config.pre_compression_transform.reverse_owned(decoded)
}

pub(crate) fn decompress_into(
    config: &CompressionConfig,
    bytes: &[u8],
    output: &mut Vec<u8>,
) -> io::Result<()>
{
    if !is_standard_zstd(config, bytes) {
        return config.decompress_into(bytes, output);
    }
    output.clear();
    ZSTD_STANDARD_DECOMPRESSOR.with_borrow_mut(|state| {
        state.decode_with_dictionary(
            config.compression_dict.as_deref(),
            |decoder| decoder.decompress_to_buffer(bytes, output).map(|_| ()),
        )
    })?;
    reverse_buffer(config.pre_compression_transform, output)
}

/// Decode a fixed-width page whose configuration carries no
/// transform.
pub(crate) fn decompress_fixed_width_into(
    config: &CompressionConfig,
    bytes: &[u8],
    expected_len: usize,
    output: &mut Vec<u8>,
) -> io::Result<()>
{
    debug_assert_eq!(
        config.pre_compression_transform,
        super::CompressionTransform::None,
    );
    if !is_standard_zstd(config, bytes) {
        return config.decompress_known_len_into(bytes, expected_len, output);
    }

    config.maximum_pre_transform_len(expected_len)?;
    output.clear();
    output
        .try_reserve_exact(expected_len)
        .map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error))?;
    output.resize(expected_len, 0);
    let decoded_len = ZSTD_STANDARD_DECOMPRESSOR.with_borrow_mut(|state| {
        state.decode_with_dictionary(
            config.compression_dict.as_deref(),
            |decoder| decoder.decompress_to_buffer(bytes, &mut output[..]),
        )
    })?;
    if decoded_len != expected_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "decompressed page payload length does not match item_count",
        ));
    }
    Ok(())
}
