use criterion::{
    black_box, criterion_group, criterion_main, BenchmarkId, Criterion,
    Throughput,
};
use sfasta_index::{
    encode_front_coded_string_u32, encode_front_coded_string_u32_with_restart,
    find_front_coded_string_u32_value,
};

fn build_ids(count: usize) -> Vec<(Vec<u8>, u32)>
{
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let chr = i % 32;
        out.push((
            format!("chr{chr:02}_contig_{i:08}").into_bytes(),
            u32::try_from(i).unwrap_or(u32::MAX),
        ));
    }
    out
}

fn front_coded_lookup_benchmarks(c: &mut Criterion)
{
    let entries = build_ids(8_192);
    let plain = encode_front_coded_string_u32(entries.clone()).unwrap();
    let restart =
        encode_front_coded_string_u32_with_restart(entries.clone(), Some(16))
            .unwrap();

    let mut group = c.benchmark_group("front_coded_lookup");
    group.throughput(Throughput::Elements(entries.len() as u64));
    let hit = b"chr07_contig_00001024";
    let miss = b"chr99_contig_99999999";

    group.bench_with_input(
        BenchmarkId::new("plain_legacy", "front_coded"),
        &plain,
        |b, payload| {
            b.iter(|| {
                black_box(
                    find_front_coded_string_u32_value(
                        black_box(payload),
                        black_box(hit),
                    )
                    .unwrap(),
                )
            });
        },
    );

    group.bench_with_input(
        BenchmarkId::new("restart_16", "front_coded"),
        &restart,
        |b, payload| {
            b.iter(|| {
                black_box(
                    find_front_coded_string_u32_value(
                        black_box(payload),
                        black_box(hit),
                    )
                    .unwrap(),
                )
            });
        },
    );

    group.bench_with_input(
        BenchmarkId::new("restart_16_missing", "front_coded"),
        &restart,
        |b, payload| {
            b.iter(|| {
                black_box(
                    find_front_coded_string_u32_value(
                        black_box(payload),
                        black_box(miss),
                    )
                    .unwrap(),
                )
            });
        },
    );

    group.finish();
}

criterion_group!(
    name = front_coded;
    config = Criterion::default().measurement_time(std::time::Duration::from_secs(5));
    targets = front_coded_lookup_benchmarks
);
criterion_main!(front_coded);
