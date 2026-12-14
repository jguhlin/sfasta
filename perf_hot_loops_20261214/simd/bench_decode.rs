// Run against each release libsfasta. Measure the public block
// decoder, including allocation, with no underlying compression
// codec.
use libsfasta::prelude::{
    CompressionConfig, CompressionTransform, CompressionType,
};
use std::{hint::black_box, time::Instant};

fn main()
{
    println!("transform,bases,round,ns_per_block");
    for (label, transform, alphabet) in [
        ("dna", CompressionTransform::Pack2BitMasked, b"ACGT"),
        ("rna", CompressionTransform::Pack2BitMaskedRna, b"ACGU"),
        ("runs", CompressionTransform::Pack2BitRuns, b"ACGT"),
    ] {
        for size in [256, 1024, 131072] {
            let mut state = 45u32;
            let source: Vec<_> = (0..size)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    alphabet[(state & 3) as usize]
                })
                .collect();
            let mut config = CompressionConfig::new()
                .with_compression_type(CompressionType::NONE);
            config.pre_compression_transform = transform;
            let encoded = config.compress(&source).unwrap();
            assert_eq!(config.decompress(&encoded).unwrap(), source);
            let iterations = (4 * 1024 * 1024 / size) as u32;
            for round in 0..8 {
                let start = Instant::now();
                for _ in 0..iterations {
                    black_box(config.decompress(black_box(&encoded)).unwrap());
                }
                let ns =
                    start.elapsed().as_nanos() as f64 / f64::from(iterations);
                println!("{label},{size},{round},{ns:.3}");
            }
        }
    }
}
