use criterion::{
    BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
};
use libsfasta::index::{
    BPlusPageMeta, BPlusTreeBuilder, BPlusTreeMeta, SearchCursor, SearchFrame,
    SearchState, encode_front_coded_string_u32,
    encode_front_coded_string_u32_with_restart,
    find_front_coded_string_u32_value,
};
use std::{
    hint::black_box,
    io::{Cursor, Seek, SeekFrom},
    time::Duration,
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
    out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    out
}

fn build_sorted_ids(count: usize) -> Vec<(Vec<u8>, u32)>
{
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        out.push((
            format!("seq_{i:09}").into_bytes(),
            u32::try_from(i).unwrap_or(u32::MAX),
        ));
    }
    out
}

fn build_binary_leaf_page(count: usize) -> Vec<u8>
{
    let mut out = Vec::new();
    out.push(0x4c);
    out.extend_from_slice(&(count as u64).to_le_bytes());

    for i in 0..count {
        let key = u32::try_from(i).unwrap_or(u32::MAX);
        let value = key.saturating_mul(7);
        out.extend_from_slice(&key.to_le_bytes());
        out.extend_from_slice(&value.to_le_bytes());
    }

    out
}

fn build_internal_page() -> Vec<u8>
{
    let mut out = Vec::new();
    out.push(0x49);
    out.extend_from_slice(&(2u64).to_le_bytes());
    out.extend_from_slice(&(10u32).to_le_bytes());
    out.extend_from_slice(&(20u32).to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(&1u64.to_le_bytes());
    out.extend_from_slice(&2u64.to_le_bytes());
    out
}

fn build_front_coded_index(
    entries: usize,
    restart_interval: usize,
) -> (BPlusTreeMeta, Vec<BPlusPageMeta>, Vec<u8>)
{
    let mut builder = BPlusTreeBuilder::<Vec<u8>, u32>::new(128, 128)
        .with_front_coded_string_u32_leaves_with_restart(restart_interval);

    for (key, value) in build_sorted_ids(entries) {
        builder.append_sorted(key, value).unwrap();
    }

    let mut out = Cursor::new(Vec::<u8>::new());
    let start = out.stream_position().unwrap();
    builder.write_to_buffer(&mut out).unwrap();

    out.seek(SeekFrom::Start(start)).unwrap();
    let (meta, pages) =
        BPlusTreeMeta::decode_from_reader(&mut out, start).unwrap();
    (meta, pages, out.into_inner())
}

fn page_index_map(pages: &[BPlusPageMeta]) -> Vec<usize>
{
    let max_page =
        pages.iter().map(|page| page.page_id).max().unwrap_or(0) as usize;
    let mut map = vec![usize::MAX; max_page.saturating_add(1)];

    for (idx, page) in pages.iter().enumerate() {
        map[page.page_id as usize] = idx;
    }

    map
}

fn search_front_coded_index(
    target: &[u8],
    meta: &BPlusTreeMeta,
    pages: &[BPlusPageMeta],
    page_map: &[usize],
    data: &[u8],
) -> Option<u32>
{
    let mut cursor = SearchCursor::<Vec<u8>, u32>::new();
    let mut state = cursor.start_search(target.to_vec(), meta.root_page);

    loop {
        state = match state {
            SearchState::NeedPage(page_id) => {
                let index = *page_map.get(page_id as usize)?;
                if index == usize::MAX {
                    return None;
                }
                let page = &pages[index];
                let start = page.byte_offset as usize;
                let end = start + page.byte_len as usize;
                let page_bytes = &data[start..end];

                let frame = if page.is_leaf {
                    if page.front_coded_leaf {
                        return find_front_coded_string_u32_value(
                            page_bytes.strip_prefix(&[0x46])?,
                            target,
                        )
                        .ok()
                        .flatten();
                    } else {
                        SearchFrame::from_leaf_page(page_id, page_bytes).ok()?
                    }
                } else {
                    SearchFrame::from_internal_page(page_id, page_bytes).ok()?
                };

                cursor.resume(frame)
            }
            SearchState::Found(value) => return Some(value),
            SearchState::NotFound => return None,
            SearchState::Error(_) => return None,
        };
    }
}

fn front_coded_lookup_benchmarks(c: &mut Criterion)
{
    let entries = build_ids(8_192);
    let plain = encode_front_coded_string_u32(entries.clone()).unwrap();
    let restart =
        encode_front_coded_string_u32_with_restart(entries.clone(), Some(16))
            .unwrap();

    let mut group = c.benchmark_group("front_coded_lookup");
    group.throughput(Throughput::Elements(1));
    let (hit, value) = &entries[entries.len() / 2];
    let hit = hit.as_slice();
    let miss = b"chr99_contig_99999999";
    for payload in [&plain, &restart] {
        assert_eq!(
            find_front_coded_string_u32_value(payload, hit).unwrap(),
            Some(*value)
        );
        assert_eq!(
            find_front_coded_string_u32_value(payload, miss).unwrap(),
            None
        );
    }

    group.bench_with_input(
        BenchmarkId::new("plain", "front_coded"),
        &plain,
        |b, payload| {
            b.iter(|| {
                black_box(
                    find_front_coded_string_u32_value(
                        black_box(payload),
                        black_box(hit),
                    )
                    .unwrap(),
                );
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
                );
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
                    .unwrap()
                    .unwrap_or(u32::MAX),
                );
            });
        },
    );

    group.finish();
}

fn page_decoder_benchmarks(c: &mut Criterion)
{
    let ids = build_ids(8_192);
    let front_encoded = encode_front_coded_string_u32(ids.clone()).unwrap();
    let mut front_leaf = Vec::with_capacity(front_encoded.len() + 1);
    front_leaf.push(0x46);
    front_leaf.extend_from_slice(&front_encoded);
    let binary_leaf = build_binary_leaf_page(8_192);
    let internal_page = build_internal_page();

    let mut group = c.benchmark_group("id_index_page_decode");
    group.throughput(Throughput::Elements(ids.len() as u64));

    group.bench_function("front_coded_leaf_decode", |b| {
        b.iter(|| {
            black_box(
                SearchFrame::from_front_coded_leaf(
                    1u64,
                    black_box(&front_leaf),
                )
                .unwrap(),
            );
        });
    });

    group.bench_function("binary_leaf_decode", |b| {
        b.iter(|| {
            black_box(
                SearchFrame::<u32, u32>::from_leaf_page(
                    1u64,
                    black_box(&binary_leaf),
                )
                .unwrap(),
            );
        });
    });

    group.bench_function("internal_decode", |b| {
        b.iter(|| {
            black_box(
                SearchFrame::<u32, u32>::from_internal_page(
                    1u64,
                    black_box(&internal_page),
                )
                .unwrap(),
            );
        });
    });

    group.finish();
}

fn tree_search_benchmarks(c: &mut Criterion)
{
    let entries = 32_768;
    let (meta, pages, data) = build_front_coded_index(entries, 16);
    let page_map = page_index_map(&pages);
    let hit = format!("seq_{:09}", entries.saturating_sub(1)).into_bytes();
    let miss = b"zzz_0000000000".to_vec();

    let mut group = c.benchmark_group("id_index_tree_search");
    group.throughput(Throughput::Elements(1));
    assert_eq!(
        search_front_coded_index(&hit, &meta, &pages, &page_map, &data),
        Some((entries - 1) as u32),
    );
    assert_eq!(
        search_front_coded_index(&miss, &meta, &pages, &page_map, &data),
        None
    );

    group.bench_with_input(
        BenchmarkId::new("search_hit", "front_coded"),
        &hit,
        |b, target| {
            b.iter(|| {
                black_box(
                    search_front_coded_index(
                        black_box(target),
                        &meta,
                        &pages,
                        &page_map,
                        &data,
                    )
                    .is_some(),
                );
            });
        },
    );

    group.bench_with_input(
        BenchmarkId::new("search_miss", "front_coded"),
        &miss,
        |b, target| {
            b.iter(|| {
                black_box(
                    search_front_coded_index(
                        black_box(target),
                        &meta,
                        &pages,
                        &page_map,
                        &data,
                    )
                    .is_none(),
                );
            });
        },
    );

    group.finish();
}

criterion_group!(
    name = front_coded;
    config = Criterion::default().measurement_time(Duration::from_secs(5));
    targets = front_coded_lookup_benchmarks,
    page_decoder_benchmarks,
    tree_search_benchmarks
);

criterion_main!(front_coded);
