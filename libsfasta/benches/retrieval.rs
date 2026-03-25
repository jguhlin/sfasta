use criterion::{
    BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
};
use libsfasta::prelude::*;
use std::{
    fs::File,
    hint::black_box,
    io::{BufReader, Write},
    path::PathBuf,
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

fn fixture_path() -> &'static PathBuf
{
    static FIXTURE: OnceLock<PathBuf> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time before epoch")
            .as_nanos();
        let dir = std::env::temp_dir()
            .join(format!("sfasta-bench-{}-{now}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp fixture dir");

        let fasta = dir.join("fixture.fasta");
        let sfasta = dir.join("fixture.sfasta");

        let mut records = Vec::new();
        for i in 0..1024usize {
            writeln!(records, ">seq_{i:04}\n{}", "ACGT".repeat(128 + (i % 8)))
                .expect("write synthetic fasta");
        }

        std::fs::write(&fasta, records).expect("write fixture fasta");

        let input = File::open(&fasta).expect("open fixture fasta");
        let output = File::create(&sfasta).expect("create fixture sfasta");
        let mut converter = Converter::default();
        converter.with_threads(1);
        converter.convert(
            &mut BufReader::new(input),
            Box::new(std::io::BufWriter::new(output)),
        );

        sfasta
    })
}

fn benchmark_sequence_byte_retrieval(c: &mut Criterion)
{
    let path = fixture_path().clone();
    let ids = (0..256usize)
        .map(|i| format!("seq_{:04}", i % 1024))
        .collect::<Vec<_>>();

    let mut group = c.benchmark_group("sequence_bytes_by_ids_parallel");
    group.throughput(Throughput::Elements(ids.len() as u64));

    for async_mode in [false, true] {
        group.bench_with_input(
            BenchmarkId::new("threads_1", format!("async_{async_mode}")),
            &async_mode,
            |b, async_mode| {
                b.iter(|| {
                    let result =
                        SfastaParser::get_sequence_bytes_by_ids_parallel(
                            path.clone(),
                            &ids,
                            1,
                            *async_mode,
                        )
                        .expect("lookup");
                    black_box(result);
                });
            },
        );
    }

    group.finish();
}

criterion_group!(retrieval, benchmark_sequence_byte_retrieval);
criterion_main!(retrieval);
