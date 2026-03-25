use std::{
    env,
    fs::File,
    io::{BufRead, BufReader},
};

use libsfasta::index::compression::{
    CompressionConfig, CompressionTransform, CompressionType,
};

fn load_fasta_sequence_bytes(path: &str) -> Vec<u8>
{
    let file = File::open(path).expect("open fasta");
    let reader = BufReader::new(file);
    let mut seq = Vec::new();
    for line in reader.lines() {
        let line = line.expect("read line");
        if line.starts_with('>') {
            continue;
        }
        seq.extend_from_slice(line.as_bytes());
    }
    seq
}

fn main()
{
    let path = env::args()
        .nth(1)
        .expect("usage: bench_dna_transforms <fasta>");
    let seq = load_fasta_sequence_bytes(&path);
    let configs = [
        ("none", CompressionTransform::None),
        ("pack2_bit_masked", CompressionTransform::Pack2BitMasked),
        ("pack2_bit_npos", CompressionTransform::Pack2BitNpos),
    ];

    println!("input_bases\t{}", seq.len());
    for (name, transform) in configs {
        let config = CompressionConfig::new()
            .with_compression_type(CompressionType::ZSTD)
            .with_compression_level(9)
            .with_pre_compression_transform(transform);
        let compressed = config.compress(&seq).expect("compress");
        println!("{name}\t{}", compressed.len());
    }
}
