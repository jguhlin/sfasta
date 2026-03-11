#![no_main]
use libfuzzer_sys::fuzz_target;

extern crate libsfasta;

use libsfasta::prelude::{
    CompressionConfig, CompressionTransform, CompressionType,
};

fn choose_codec(tag: u8) -> CompressionType
{
    match tag % 8 {
        0 => CompressionType::NONE,
        1 => CompressionType::ZSTD,
        2 => CompressionType::LZ4,
        3 => CompressionType::SNAPPY,
        4 => CompressionType::GZIP,
        5 => CompressionType::BROTLI,
        6 => CompressionType::BZIP2,
        _ => CompressionType::XZ,
    }
}

fn choose_transform(tag: u8, payload: &[u8]) -> CompressionTransform
{
    match tag % 4 {
        0 => CompressionTransform::None,
        1 if payload
            .iter()
            .all(|b| matches!(*b, b'A' | b'C' | b'G' | b'T')) =>
        {
            CompressionTransform::Pack2Bit
        }
        2 if payload
            .iter()
            .all(|b| matches!(*b, b'A' | b'C' | b'G' | b'T' | b'N')) =>
        {
            CompressionTransform::Pack3Bit
        }
        3 if payload
            .iter()
            .all(|b| matches!(*b, b'A' | b'C' | b'G' | b'T' | b'N')) =>
        {
            CompressionTransform::Pack2BitMasked
        }
        _ => CompressionTransform::None,
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 2 {
        return;
    }

    let codec = choose_codec(data[0]);
    let payload_len = usize::from(data[1]).min(192);
    let payload_end = 2 + payload_len.min(data.len().saturating_sub(2));
    let payload = &data[2..payload_end];

    let transform = choose_transform(data[0].wrapping_add(data[1]), payload);
    let config = CompressionConfig::new()
        .with_compression_type(codec)
        .with_pre_compression_transform(transform);

    let compressed = match config.compress(payload) {
        Ok(bytes) => bytes,
        Err(_) => return,
    };
    let decompressed = match config.decompress(&compressed) {
        Ok(bytes) => bytes,
        Err(_) => return,
    };

    assert_eq!(decompressed, payload);
});
