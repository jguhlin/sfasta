// Input TSV: ordinal, ID, zero-based start, exclusive end.
// Report query time on stderr. Frame each stdout row with its length
// so the caller can verify order, missing rows, empty rows, and every
// returned byte.
use libsfasta::prelude::{
    OrdinalSequenceSliceRequest, SequenceSliceRequest, SfastaParser,
};
use std::{
    env, fs,
    io::{self, Write},
    time::Instant,
};

fn main() -> Result<(), Box<dyn std::error::Error>>
{
    let args: Vec<_> = env::args().collect();
    if !(4..=5).contains(&args.len()) {
        return Err(
            "usage: query_ranges ARCHIVE id|ordinal|index|scalar-index MANIFEST [pread|buffered|mmap]".into()
        );
    }
    let manifest = fs::read_to_string(&args[3])?;
    let mut by_id = Vec::new();
    let mut by_ordinal = Vec::new();
    for line in manifest.lines() {
        let mut cells = line.split('\t');
        let ordinal = cells.next().ok_or("missing ordinal")?.parse()?;
        let id = cells.next().ok_or("missing ID")?;
        let start = cells.next().ok_or("missing start")?.parse()?;
        let end = cells.next().ok_or("missing end")?.parse()?;
        by_id.push(SequenceSliceRequest { id, start, end });
        by_ordinal.push(OrdinalSequenceSliceRequest {
            ordinal,
            start,
            end,
        });
    }
    let ids: Vec<_> = by_id.iter().map(|request| request.id).collect();
    let opening = Instant::now();
    let mut reader = match args.get(4).map(String::as_str) {
        None | Some("pread") => SfastaParser::open_pread(&args[1])?,
        Some("buffered") => SfastaParser::open(&args[1])?,
        Some("mmap") => SfastaParser::open_mmap(&args[1])?,
        _ => return Err("unknown reader".into()),
    };
    let open_ns = opening.elapsed().as_nanos();
    let start = Instant::now();
    let mut output = io::BufWriter::new(io::stdout().lock());
    let report = || {
        let query_ns = start.elapsed().as_nanos();
        if args.len() == 5 {
            eprintln!("{open_ns} {query_ns}");
        } else {
            eprintln!("{query_ns}");
        }
    };
    if matches!(args[2].as_str(), "index" | "scalar-index") {
        let rows = if args[2] == "scalar-index" {
            ids.iter()
                .map(|id| reader.lookup_ordinal(id))
                .collect::<Result<Vec<_>, _>>()?
        } else {
            reader.lookup_ordinals(&ids)?
        };
        report();
        for row in rows {
            output.write_all(&row.unwrap_or(u32::MAX).to_le_bytes())?;
        }
    } else {
        let rows = match args[2].as_str() {
            "id" => reader.get_sequence_slices_by_ids(&by_id)?,
            "ordinal" => reader.get_sequence_slices_by_ordinals(&by_ordinal)?,
            _ => return Err("unknown query mode".into()),
        };
        report();
        for row in rows {
            match row {
                Some(bytes) => {
                    output.write_all(
                        &u32::try_from(bytes.len())?.to_le_bytes(),
                    )?;
                    output.write_all(&bytes)?;
                }
                None => output.write_all(&u32::MAX.to_le_bytes())?,
            }
        }
    }
    output.flush()?;
    Ok(())
}
