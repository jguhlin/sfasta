use crate::CliResult;
use libsfasta::prelude::{
    inspect_sfasta_file, inspect_sfasta_file_exact, BlockStoreStats,
    SeqLocStoreStats, SfastaFileStats,
};

pub(crate) fn run(input: &str, exact: bool) -> CliResult {
    let stats = if exact {
        inspect_sfasta_file_exact(input)
    } else {
        inspect_sfasta_file(input)
    }
    .map_err(|reason| format!("Unable to inspect {input}: {reason}"))?;

    println!("file: {input}");
    println!("version: {}", stats.version);
    println!(
        "compression profile: {}",
        stats.compression_profile.short_name()
    );
    println!(
        "size: {} ({})",
        format_bytes(stats.file_bytes),
        stats.file_bytes
    );
    println!();
    print_line("header", stats.header_bytes, stats.file_bytes, None);
    println!("Accounted bytes");

    print_legacy_sections(&stats);
    print_record_groups(&stats);
    print_line("accounted", stats.accounted_bytes, stats.file_bytes, None);
    print_nonzero("residual", stats.residual_bytes, stats.file_bytes);
    Ok(())
}

fn print_legacy_sections(stats: &SfastaFileStats) {
    let total = stats.file_bytes;
    for (label, store) in [
        ("sequence", &stats.sequences),
        ("scores", &stats.scores),
        ("headers", &stats.headers),
        ("masking", &stats.masking),
    ] {
        if let Some(store) = store {
            print_block_store(label, store, total);
        }
    }
    if let Some(store) = &stats.ids {
        let detail = format!(
            "entries={} pages={} page_target={} restart={}",
            store.entries,
            store.page_count,
            store.page_target_records,
            store.restart_interval,
        );
        print_line("ids", store.total_bytes, total, Some(&detail));
    }
    if let Some(store) = &stats.seqlocs {
        print_seqlocs(store, total);
    }
    if let Some(index) = &stats.id_index {
        let detail =
            format!("entries={} pages={}", index.entries, index.page_count);
        print_line("id_index", index.total_bytes, total, Some(&detail));
        print_rows(
            index.total_bytes,
            &[
                ("  pages", index.page_bytes),
                ("  metadata", index.metadata_bytes),
            ],
        );
    }
}

fn print_block_store(label: &str, store: &BlockStoreStats, file_bytes: u64) {
    let detail = format!(
        "blocks={} block_size={} compression={:?}",
        store.block_count, store.block_size, store.compression.compression_type,
    );
    let total = store.total_bytes;
    print_line(label, total, file_bytes, Some(&detail));
    print_rows(
        total,
        &[
            ("  header", store.header_bytes),
            ("  payload", store.block_data_bytes),
            ("  blk_index", store.block_index_bytes),
        ],
    );
    print_nonzero("  rec_index", store.record_index_bytes, total);
    print_nonzero("  trailing", store.trailing_bytes, total);
}

fn print_seqlocs(store: &SeqLocStoreStats, file_bytes: u64) {
    let detail = format!(
        "entries={} pages={} page_target={} restart={} compression={:?} fixed_layouts={} covered={}",
        store.entries, store.page_count, store.page_target_records, store.restart_interval,
        store.compression.compression_type, store.fixed_layouts.layout_count, store.fixed_layouts.records_covered,
    );
    let total = store.total_bytes;
    print_line("seqlocs", total, file_bytes, Some(&detail));
    print_line("  len_prefix", store.length_prefix_bytes, total, None);
    print_nonzero("  comp_meta", store.compression_metadata_bytes, total);
    print_nonzero("  fixed_tbl", store.fixed_layout_table_bytes, total);
    print_rows(
        total,
        &[
            ("  payload", store.payload_bytes),
            ("  index", store.index_bytes),
        ],
    );
    if store.fixed_layouts.layout_count > 0 {
        print_line(
            "  fixed_ref",
            store.fixed_layouts.ref_bytes,
            total,
            Some("stored in payload"),
        );
        print_line(
            "  avoided_locs",
            store.fixed_layouts.avoided_loc_bytes,
            total,
            Some("explicit seq/score loc bytes avoided"),
        );
    }
}

fn print_record_groups(stats: &SfastaFileStats) {
    let Some(store) = &stats.record_groups else {
        return;
    };
    let total = store.total_bytes;
    let detail = format!(
        "entries={} groups={} hash_entries={} hash_buckets={}",
        store.entries, store.groups, store.hash_entries, store.hash_buckets,
    );
    print_line("record_groups", total, stats.file_bytes, Some(&detail));
    print_line("  section_hdr", store.section_header_bytes, total, None);
    print_nonzero("  dictionaries", store.dictionary_bytes, total);
    print_line("  payload", store.group_payload_bytes, total, None);
    print_rows(
        store.group_payload_bytes,
        &[
            ("    group_hdr", store.group_header_bytes),
            ("    id_lane", store.ids_bytes),
            ("    header_lane", store.headers_bytes),
            ("    record_meta", store.record_metadata_bytes),
            ("    seq_meta", store.sequence_metadata_bytes),
            ("    seq_chunk_tbl", store.sequence_chunk_metadata_bytes),
            ("    seq_payload", store.sequence_payload_bytes),
        ],
    );
    if store.quality_chunk_metadata_bytes > 0 || store.quality_payload_bytes > 0
    {
        print_rows(
            store.group_payload_bytes,
            &[
                ("    qual_chunk_tbl", store.quality_chunk_metadata_bytes),
                ("    qual_payload", store.quality_payload_bytes),
            ],
        );
    }
    if store.ordinal_length_index_bytes > 0 {
        let detail = format!(
            "logical={} fixed_pages={} packed_pages={}",
            store.ordinal_length_logical_bytes,
            store.ordinal_length_fixed_pages,
            store.ordinal_length_packed_pages,
        );
        print_line(
            "  ordinal_lens",
            store.ordinal_length_index_bytes,
            total,
            Some(&detail),
        );
        print_rows(
            store.ordinal_length_index_bytes,
            &[
                ("    payload", store.ordinal_length_payload_bytes),
                ("    directory", store.ordinal_length_directory_bytes),
                ("    footer", store.ordinal_length_footer_bytes),
            ],
        );
    }
    print_rows(
        total,
        &[
            ("  group_table", store.group_table_bytes),
            ("  hash_header", store.hash_header_bytes),
            ("  hash_buckets", store.hash_bucket_bytes),
            ("  hash_entries", store.hash_entry_bytes),
        ],
    );
    print_nonzero("  accounting", store.accounting_footer_bytes, total);
    print_nonzero("  residual", store.residual_bytes, total);
}

fn print_rows(total: u64, rows: &[(&str, u64)]) {
    for &(label, bytes) in rows {
        print_line(label, bytes, total, None);
    }
}

fn print_nonzero(label: &str, bytes: u64, total: u64) {
    if bytes != 0 {
        print_line(label, bytes, total, None);
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

fn format_ratio(part: u64, total: u64) -> String {
    if total == 0 {
        return "0.00%".to_string();
    }
    format!("{:.2}%", (part as f64 / total as f64) * 100.0)
}

fn print_line(label: &str, bytes: u64, total: u64, detail: Option<&str>) {
    if let Some(detail) = detail {
        println!(
            "{label:>14}  {:>10}  {:>12}  {:>7}  {}",
            format_bytes(bytes),
            bytes,
            format_ratio(bytes, total),
            detail,
        );
    } else {
        println!(
            "{label:>14}  {:>10}  {:>12}  {:>7}",
            format_bytes(bytes),
            bytes,
            format_ratio(bytes, total),
        );
    }
}
