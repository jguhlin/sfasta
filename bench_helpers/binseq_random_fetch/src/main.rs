use std::{cmp::Reverse, collections::BinaryHeap, fs, hint::black_box, path::Path, sync::Arc, thread};

use binseq::{BinseqRecord, cbq};
use memmap2::Mmap;

fn main() {
    if let Err(err) = real_main() {
        eprintln!("binseq_random_fetch: {err}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let file = args.next().ok_or_else(|| usage().to_string())?;
    let ordinals = args.next().ok_or_else(|| usage().to_string())?;
    let threads = args
        .next()
        .map(|s| s.parse::<usize>().map_err(|e| e.to_string()))
        .transpose()?
        .unwrap_or(8);

    let ordinals = load_ordinals(Path::new(&ordinals))?;
    let reader = cbq::MmapReader::new(&file).map_err(|e| e.to_string())?;
    let entries = parse_cbq_index_entries(&reader);
    let num_records = reader.num_records();
    let file = fs::File::open(&file).map_err(|e| e.to_string())?;
    let mmap = unsafe { Mmap::map(&file).map_err(|e| e.to_string())? };
    let header_len = std::mem::size_of::<cbq::FileHeader>();
    let mut file_header_buf = vec![0u8; header_len];
    file_header_buf.copy_from_slice(&mmap[..header_len]);
    let file_header = cbq::FileHeader::from_bytes(&file_header_buf).map_err(|e| e.to_string())?;

    let mut block_targets: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
    for &ordinal in &ordinals {
        if ordinal >= num_records {
            return Err(format!("ordinal {ordinal} out of range for {} records", num_records));
        }
        let block_idx = find_block(&entries, ordinal);
        block_targets[block_idx].push(ordinal);
    }

    let mut tasks = Vec::new();
    for (block_idx, mut targets) in block_targets.into_iter().enumerate() {
        if targets.is_empty() {
            continue;
        }
        targets.sort_unstable();
        tasks.push(CbqBlockTask {
            offset: entries[block_idx].offset,
            cumulative_records: entries[block_idx].cumulative_records,
            targets,
        });
    }
    tasks.sort_by_key(|task| Reverse(task.targets.len()));

    let threads = threads.max(1).min(tasks.len().max(1));
    let mut assignments: Vec<Vec<CbqBlockTask>> = vec![Vec::new(); threads];
    let mut loads = BinaryHeap::new();
    for tid in 0..threads {
        loads.push((Reverse(0usize), tid));
    }
    for task in tasks {
        let (Reverse(load), tid) = loads.pop().unwrap();
        let new_load = load + task.targets.len();
        assignments[tid].push(task);
        loads.push((Reverse(new_load), tid));
    }

    let mmap = Arc::new(mmap);
    let mut handles = Vec::new();
    for tasks in assignments {
        let mmap = Arc::clone(&mmap);
        handles.push(thread::spawn(move || -> Result<usize, String> {
            let mut block = cbq::ColumnarBlock::new(file_header);
            let mut dctx = zstd_safe::DCtx::create();
            let mut total = 0usize;
            for task in tasks {
                let header_start = task.offset as usize;
                let header_end = header_start + std::mem::size_of::<cbq::BlockHeader>();
                let mut block_header_buf = vec![0u8; std::mem::size_of::<cbq::BlockHeader>()];
                block_header_buf.copy_from_slice(&mmap[header_start..header_end]);
                let block_header = cbq::BlockHeader::from_bytes(&block_header_buf)
                    .map_err(|e| e.to_string())?;
                let data_end = header_end + block_header.block_len();
                block
                    .decompress_from_bytes(&mmap[header_end..data_end], block_header, &mut dctx)
                    .map_err(|e| e.to_string())?;
                let range = cbq::BlockRange::new(task.offset, task.cumulative_records);
                let mut targets = task.targets.into_iter().peekable();
                for record in block.iter_records(range) {
                    let Some(target) = targets.peek().copied() else { break; };
                    let idx = record.index() as usize;
                    if idx < target {
                        continue;
                    }
                    if idx == target {
                        let seq = record.sseq();
                        total = total.wrapping_add(seq.len());
                        black_box(seq);
                        targets.next();
                    }
                }
            }
            Ok(total)
        }));
    }

    let mut total = 0usize;
    for handle in handles {
        total = total.wrapping_add(handle.join().map_err(|_| "worker panicked".to_string())??);
    }
    black_box(total);
    Ok(())
}

#[derive(Clone, Copy)]
struct CbqIndexEntry {
    offset: u64,
    cumulative_records: u64,
}

#[derive(Clone)]
struct CbqBlockTask {
    offset: u64,
    cumulative_records: u64,
    targets: Vec<usize>,
}

fn usage() -> &'static str {
    "usage: binseq_random_fetch <file.cbq> <ordinals.txt> [threads]"
}

fn load_ordinals(path: &Path) -> Result<Vec<usize>, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut ordinals = Vec::new();
    for (lineno, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ordinal = trimmed.parse::<usize>().map_err(|e| {
            format!("invalid ordinal at {}:{}: {e}", path.display(), lineno + 1)
        })?;
        ordinals.push(ordinal);
    }
    Ok(ordinals)
}

fn parse_cbq_index_entries(reader: &cbq::MmapReader) -> Vec<CbqIndexEntry> {
    reader.index().as_bytes().chunks_exact(16).map(|chunk| {
        let mut a = [0u8; 8];
        let mut b = [0u8; 8];
        a.copy_from_slice(&chunk[..8]);
        b.copy_from_slice(&chunk[8..16]);
        CbqIndexEntry { offset: u64::from_ne_bytes(a), cumulative_records: u64::from_ne_bytes(b) }
    }).collect()
}

fn find_block(entries: &[CbqIndexEntry], ordinal: usize) -> usize {
    let target = ordinal as u64;
    entries.partition_point(|entry| entry.cumulative_records <= target)
}
