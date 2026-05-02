use std::{
    fs,
    hint::black_box,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
};

use libsfasta::prelude::SfastaParser;

fn main()
{
    if let Err(err) = real_main() {
        eprintln!("sfasta_random_fetch: {err}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<(), String>
{
    let mut args = std::env::args().skip(1);
    let file = args.next().ok_or_else(|| usage().to_string())?;
    let ordinals = args.next().ok_or_else(|| usage().to_string())?;
    let threads = args
        .next()
        .map(|s| s.parse::<usize>().map_err(|e| e.to_string()))
        .transpose()?
        .unwrap_or(8);

    let ordinals = load_ordinals(Path::new(&ordinals))?;
    let threads = threads.max(1).min(ordinals.len().max(1));
    let path = Arc::new(PathBuf::from(file));
    let chunks = split_evenly(&ordinals, threads);

    let mut handles = Vec::new();
    for chunk in chunks {
        let path = Arc::clone(&path);
        let chunk = chunk.to_vec();
        handles.push(thread::spawn(move || -> Result<usize, String> {
            let mut reader = SfastaParser::open(path.as_path())?;
            let mut total = 0usize;
            if reader.record_groups.is_some() {
                let ordinals = chunk
                    .iter()
                    .map(|ordinal| {
                        u32::try_from(*ordinal).map_err(|_| {
                            format!("ordinal {ordinal} exceeds u32")
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let sequences =
                    reader.get_sequence_bytes_by_ordinals(&ordinals)?;
                for (ordinal, seq) in chunk.iter().zip(sequences) {
                    let seq = seq
                        .ok_or_else(|| format!("missing ordinal {ordinal}"))?;
                    total = total.wrapping_add(seq.len());
                    black_box(&seq);
                }
            } else {
                for ordinal in chunk {
                    let len = reader
                        .sequence_len_by_ordinal(ordinal as u32)?
                        .ok_or_else(|| {
                        format!("missing ordinal {ordinal}")
                    })?;
                    let seq = reader
                        .get_sequence_window_by_ordinal(
                            ordinal as u32,
                            0,
                            len as u32,
                        )?
                        .ok_or_else(|| {
                            format!("missing window for ordinal {ordinal}")
                        })?;
                    total = total.wrapping_add(seq.len());
                    black_box(&seq);
                }
            }
            Ok(total)
        }));
    }

    let mut total = 0usize;
    for handle in handles {
        total = total.wrapping_add(
            handle.join().map_err(|_| "worker panicked".to_string())??,
        );
    }
    black_box(total);
    Ok(())
}

fn usage() -> &'static str
{
    "usage: sfasta_random_fetch <file.sfasta> <ordinals.txt> [threads]"
}

fn load_ordinals(path: &Path) -> Result<Vec<usize>, String>
{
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

fn split_evenly<'a, T>(items: &'a [T], parts: usize) -> Vec<&'a [T]>
{
    let mut out = Vec::new();
    let base = items.len() / parts;
    let extra = items.len() % parts;
    let mut start = 0usize;
    for i in 0..parts {
        let len = base + usize::from(i < extra);
        let end = start + len;
        out.push(&items[start..end]);
        start = end;
    }
    out
}
