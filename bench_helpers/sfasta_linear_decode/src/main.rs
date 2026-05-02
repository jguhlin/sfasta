use std::{hint::black_box, path::Path};
use libsfasta::prelude::SfastaParser;
fn main() {
    if let Err(err) = real_main() {
        eprintln!("sfasta_linear_decode: {err}");
        std::process::exit(1);
    }
}
fn real_main() -> Result<(), String> {
    let path = std::env::args().nth(1).ok_or_else(|| "usage: sfasta_linear_decode <file.sfasta>".to_string())?;
    let mut reader = SfastaParser::open(Path::new(&path))?;
    let total = reader.sequence_count();
    let mut seq = Vec::new();
    let mut total_bases = 0usize;
    for ordinal in 0..total {
        seq.clear();
        if reader.record_groups.is_some() {
            let Some(record) = reader.get_sequence_by_index(ordinal)? else { continue; };
            if let Some(sequence) = record.sequence {
                seq.extend_from_slice(&sequence);
            }
        } else {
            let Some(seqloc) = reader.get_seqloc(ordinal)? else { continue; };
            reader.get_sequence_from_seqloc_into(&seqloc, &mut seq)?;
        }
        total_bases = total_bases.wrapping_add(seq.len());
        black_box(&seq);
    }
    black_box(total_bases);
    Ok(())
}
