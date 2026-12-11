use super::{
    BytesBlockStore, Masking, OrdinalIdStore, SeqLoc, SeqLocsStore, Sfasta,
    StringBlockStore, legacy_windows::append_fixed_span,
};
use std::io::{Read, Seek, Write};

const FLUSH_BYTES: usize = 1 << 20;

#[derive(Clone, Copy)]
pub(super) enum LegacyTextFormat
{
    Fasta(usize),
    Fastq,
}

impl LegacyTextFormat
{
    fn write_error(self) -> &'static str
    {
        match self {
            Self::Fasta(_) => "Unable to write FASTA output",
            Self::Fastq => "Unable to write FASTQ output",
        }
    }
}

pub(super) fn write_range<W: Write>(
    store: &mut Sfasta<'_>,
    writer: &mut W,
    start: usize,
    end: usize,
    format: LegacyTextFormat,
) -> Result<(), &'static str>
{
    if matches!(format, LegacyTextFormat::Fastq) && store.scoresblocks.is_none()
    {
        return Err("FASTQ output requires quality scores");
    }
    let block_size = store.get_block_size();
    let mut input = store
        .buf
        .as_ref()
        .ok_or("Missing archive reader")?
        .write()
        .map_err(|_| "Unable to lock archive reader")?;
    let seqlocs = store.seqlocs.as_mut().ok_or("Missing seqloc store")?;
    let end = end.min(seqlocs.len(&mut *input));
    if start >= end {
        return Ok(());
    }
    let start = u32::try_from(start).map_err(|_| "Start ordinal overflow")?;
    let end = u32::try_from(end).map_err(|_| "End ordinal overflow")?;
    let ids = store.ids.as_mut().ok_or("Missing id store")?;
    let sequences = store
        .sequenceblocks
        .as_mut()
        .ok_or("Missing sequence store")?;
    let capacity = match format {
        LegacyTextFormat::Fasta(_) => FLUSH_BYTES,
        LegacyTextFormat::Fastq => 1 << 23,
    };
    let mut output = LegacyTextOutput {
        format,
        block_size,
        sequences,
        scores: store.scoresblocks.as_mut(),
        headers: store.headers.as_mut(),
        masking: store.masking.as_mut(),
        bytes: Vec::with_capacity(capacity),
        sequence: Vec::new(),
    };
    for_each_record(
        &mut *input,
        seqlocs,
        ids,
        start,
        end,
        |input, seqloc, id| {
            output.append_record(input, seqloc, id)?;
            if output.bytes.len() >= FLUSH_BYTES {
                output.flush(writer)?;
            }
            Ok(())
        },
    )?;
    output.flush(writer)
}

// SeqLoc and ID pages can end at different ordinals, so advance to
// the first boundary shared by the requested range and both current
// slices.
fn for_each_record<R: Read + Seek>(
    input: &mut R,
    seqlocs: &mut SeqLocsStore,
    ids: &mut OrdinalIdStore,
    mut ordinal: u32,
    end: u32,
    mut visit: impl FnMut(&mut R, &SeqLoc, &[u8]) -> Result<(), &'static str>,
) -> Result<(), &'static str>
{
    while ordinal < end {
        let (seqloc_first, seqloc_page) = seqlocs
            .page_records_from_ordinal(input, ordinal)?
            .ok_or("Missing seqloc page")?;
        let (id_first, id_bytes, id_ranges) =
            ids.page_records_from_ordinal(input, ordinal)?;
        let page_offset = |first| {
            ordinal
                .checked_sub(first)
                .map(|offset| offset as usize)
                .ok_or("Page starts after requested ordinal")
        };
        let seqloc_skip = page_offset(seqloc_first)?;
        let id_skip = page_offset(id_first)?;
        let take = ((end - ordinal) as usize)
            .min(seqloc_page.len().saturating_sub(seqloc_skip))
            .min(id_ranges.len().saturating_sub(id_skip));
        if take == 0 {
            return Err("Archive pages do not cover the requested ordinal");
        }
        for (seqloc, &(id_start, id_len)) in seqloc_page
            [seqloc_skip..seqloc_skip + take]
            .iter()
            .zip(&id_ranges[id_skip..id_skip + take])
        {
            let id_start = id_start as usize;
            visit(
                input,
                seqloc,
                &id_bytes[id_start..id_start + id_len as usize],
            )?;
        }
        ordinal += take as u32;
    }
    Ok(())
}

struct LegacyTextOutput<'a>
{
    format: LegacyTextFormat,
    block_size: u32,
    sequences: &'a mut BytesBlockStore,
    scores: Option<&'a mut BytesBlockStore>,
    headers: Option<&'a mut StringBlockStore>,
    masking: Option<&'a mut Masking>,
    bytes: Vec<u8>,
    sequence: Vec<u8>,
}

impl LegacyTextOutput<'_>
{
    fn append_record<R: Read + Seek + Send + Sync>(
        &mut self,
        input: &mut R,
        seqloc: &SeqLoc,
        id: &[u8],
    ) -> Result<(), &'static str>
    {
        self.bytes.push(match self.format {
            LegacyTextFormat::Fasta(_) => b'>',
            LegacyTextFormat::Fastq => b'@',
        });
        self.bytes.extend_from_slice(id);
        if seqloc.has_headers() {
            self.bytes.push(b' ');
            self.headers
                .as_deref_mut()
                .ok_or("Missing header store")?
                .append(input, seqloc.get_headers(), &mut self.bytes);
        }
        self.bytes.push(b'\n');

        match self.format {
            LegacyTextFormat::Fasta(line_length) => {
                self.sequence.clear();
                append_sequence_from_seqloc_parts(
                    self.sequences,
                    self.masking.as_deref_mut(),
                    input,
                    self.block_size,
                    seqloc,
                    &mut self.sequence,
                )?;
                if self.sequence.is_empty() {
                    self.bytes.push(b'\n');
                }
                for line in self.sequence.chunks(line_length) {
                    self.bytes.extend_from_slice(line);
                    self.bytes.push(b'\n');
                }
            }
            LegacyTextFormat::Fastq => {
                if !seqloc.has_scores() {
                    return Err("FASTQ output requires quality scores");
                }
                append_sequence_from_seqloc_parts(
                    self.sequences,
                    self.masking.as_deref_mut(),
                    input,
                    self.block_size,
                    seqloc,
                    &mut self.bytes,
                )?;
                self.bytes.extend_from_slice(b"\n+\n");
                append_scores_from_seqloc_parts(
                    self.scores.as_deref_mut().ok_or("Missing score store")?,
                    input,
                    self.block_size,
                    seqloc,
                    &mut self.bytes,
                )?;
                self.bytes.push(b'\n');
            }
        }
        Ok(())
    }

    fn flush<W: Write>(&mut self, writer: &mut W) -> Result<(), &'static str>
    {
        if !self.bytes.is_empty() {
            writer
                .write_all(&self.bytes)
                .map_err(|_| self.format.write_error())?;
            self.bytes.clear();
        }
        Ok(())
    }
}

fn append_sequence_from_seqloc_parts<R>(
    store: &mut BytesBlockStore,
    masking: Option<&mut Masking>,
    input: &mut R,
    block_size: u32,
    seqloc: &SeqLoc,
    out: &mut Vec<u8>,
) -> Result<(), &'static str>
where
    R: Read + Seek + Send + Sync,
{
    if !seqloc.has_sequence() {
        return Ok(());
    }

    let sequence_start = out.len();
    if seqloc.has_fixed_sequence() {
        let logical_offset = seqloc.fixed_sequence_base_offset
            + (u64::from(seqloc.fixed_record_index)
                * u64::from(seqloc.fixed_sequence_len));
        append_fixed_span(
            store,
            input,
            block_size,
            logical_offset,
            seqloc.fixed_sequence_len,
            out,
        )?;
    } else {
        for loc in seqloc.get_sequence() {
            store.append_loc(input, loc, out);
        }
    }

    if seqloc.has_masking()
        && let Some(masking) = masking
    {
        masking.mask_sequence(
            input,
            seqloc.get_masking(),
            &mut out[sequence_start..],
        );
    }
    Ok(())
}

fn append_scores_from_seqloc_parts<R>(
    store: &mut BytesBlockStore,
    input: &mut R,
    block_size: u32,
    seqloc: &SeqLoc,
    out: &mut Vec<u8>,
) -> Result<(), &'static str>
where
    R: Read + Seek + Send + Sync,
{
    if !seqloc.has_scores() {
        return Ok(());
    }

    if seqloc.has_fixed_scores() {
        let logical_offset = seqloc.fixed_scores_base_offset
            + (u64::from(seqloc.fixed_record_index)
                * u64::from(seqloc.fixed_scores_len));
        append_fixed_span(
            store,
            input,
            block_size,
            logical_offset,
            seqloc.fixed_scores_len,
            out,
        )?;
    } else {
        for loc in seqloc.get_scores() {
            store.append_loc(input, loc, out);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests
{
    use super::*;
    use crate::{
        datatypes::{Loc, OrdinalIdStoreBuilder, SeqLocsStoreBuilder},
        index::{fixed_width::OffsetOnly, paged_array::PagedArrayBuilder},
        libcompression::{
            CompressionConfig, CompressionType, write_compression_config,
        },
    };
    use std::io::Cursor;

    fn legacy_reads() -> Sfasta<'static>
    {
        // One raw block reused for sequence, scores, headers, and masking.
        // The dense mask restores lowercase at the first and last bases.
        let payload = b"ACGTN!#%')Description\x00\x01\x00\x00\x00\x01";
        let mut input = Cursor::new(Vec::new());
        input
            .write_all(&(payload.len() as u32).to_le_bytes())
            .unwrap();
        input.write_all(payload).unwrap();
        let second_block = input.position();
        input
            .write_all(&(payload.len() as u32).to_le_bytes())
            .unwrap();
        input.write_all(payload).unwrap();
        let mut offsets = PagedArrayBuilder::<OffsetOnly>::new(2);
        offsets.push(OffsetOnly::new(0));
        offsets.push(OffsetOnly::new(second_block));
        let offsets_pos = offsets.write_to_disk(&mut input).unwrap();
        let block_header = input.position();
        let codec = CompressionConfig::new()
            .with_compression_type(CompressionType::NONE);
        input.write_all(&[0xff]).unwrap();
        write_compression_config(&mut input, &codec).unwrap();
        input.write_all(&offsets_pos.to_le_bytes()).unwrap();
        input.write_all(&1024u32.to_le_bytes()).unwrap();
        input.write_all(&0u64.to_le_bytes()).unwrap(); // Optional string record index.

        let mut seqlocs =
            SeqLocsStoreBuilder::new().with_page_target_records(2);
        let mut ids = OrdinalIdStoreBuilder::new().with_page_target_records(3);
        for id in ["READ0", "READ1", "READ2", "READ3", "READ4"] {
            let mut loc = SeqLoc::new();
            loc.add_locs(
                &[],
                &[Loc::new(0, 0, 5)],
                &[Loc::new(0, 21, 6)],
                &[Loc::new(0, 5, 5)],
                &[Loc::new(0, 10, 11)],
                &[],
                &[],
            );
            seqlocs.add_to_index(loc);
            ids.add_bytes(id.as_bytes());
        }
        let seqloc_pos = seqlocs.write_to_buffer(&mut input).unwrap();
        let id_pos = ids.write_to_buffer(&mut input).unwrap();
        let mut store = Sfasta::default().conversion().block_size(1);
        store.seqlocs =
            Some(SeqLocsStore::from_existing(seqloc_pos, &mut input).unwrap());
        store.ids =
            Some(OrdinalIdStore::from_buffer(id_pos, &mut input).unwrap());
        store.sequenceblocks = Some(
            BytesBlockStore::from_buffer(&mut input, block_header).unwrap(),
        );
        store.scoresblocks = Some(
            BytesBlockStore::from_buffer(&mut input, block_header).unwrap(),
        );
        store.headers = Some(
            StringBlockStore::from_buffer(&mut input, block_header).unwrap(),
        );
        store.masking =
            Some(Masking::from_buffer(&mut input, block_header).unwrap());
        store.with_buffer(input)
    }

    #[test]
    fn legacy_text_ranges_cross_different_page_boundaries()
    {
        let mut store = legacy_reads();
        let mut fasta = Vec::new();
        store.write_fasta_range(&mut fasta, 1, 4, 2).unwrap();
        assert_eq!(
            fasta,
            b">READ1 Description\naC\nGT\nn\n>READ2 Description\naC\nGT\nn\n>READ3 Description\naC\nGT\nn\n",
        );

        let mut fastq = Vec::new();
        store.write_fastq_range(&mut fastq, 1, 4).unwrap();
        assert_eq!(
            fastq,
            b"@READ1 Description\naCGTn\n+\n!#%')\n@READ2 Description\naCGTn\n+\n!#%')\n@READ3 Description\naCGTn\n+\n!#%')\n",
        );
    }

    #[test]
    fn legacy_text_ranges_clamp_before_narrowing_ordinals()
    {
        let mut store = legacy_reads();
        let mut expected = Vec::new();
        store
            .write_fasta_range(&mut expected, 3, 5, usize::MAX)
            .unwrap();
        assert!(!expected.is_empty());
        let mut actual = Vec::new();
        store
            .write_fasta_range(&mut actual, 3, usize::MAX, usize::MAX)
            .unwrap();
        assert_eq!(actual, expected);

        if let Some(wrapped_to_one) = (u32::MAX as usize).checked_add(2) {
            actual.clear();
            store
                .write_fasta_range(&mut actual, 3, wrapped_to_one, usize::MAX)
                .unwrap();
            assert_eq!(actual, expected);

            actual.clear();
            store
                .write_fastq_range(&mut actual, wrapped_to_one, usize::MAX)
                .unwrap();
            assert!(actual.is_empty());
        }

        actual.clear();
        store.write_fastq_range(&mut actual, 4, 2).unwrap();
        assert!(actual.is_empty());
        assert_eq!(
            store.write_fasta_range(&mut actual, 5, 5, 0),
            Err("line length must be greater than 0"),
        );
    }

    #[test]
    fn legacy_subsequences_span_fixed_blocks_and_variable_locations()
    {
        let mut store = legacy_reads();
        let mut variable = SeqLoc::new();
        variable.add_locs(
            &[],
            &[Loc::new(0, 0, 2), Loc::new(1, 2, 3)],
            &[Loc::new(0, 21, 6)],
            &[],
            &[],
            &[],
            &[],
        );
        assert_eq!(
            store
                .sequence_slice_bytes_from_seqloc(&variable, 1, 7)
                .unwrap()
                .unwrap(),
            b"CGTn"
        );

        let mut fixed = SeqLoc::new();
        fixed.set_fixed_layout(0, 0, 0, 10, 0, 0);
        let mut input = store.buf.as_ref().unwrap().write().unwrap();
        let mut bytes = Vec::new();
        super::super::legacy_windows::append_sequence_window(
            store.sequenceblocks.as_mut().unwrap(),
            &mut *input,
            5,
            &fixed,
            3,
            8,
            &mut bytes,
        )
        .unwrap();
        assert_eq!(bytes, b"TNACG");
    }
}
