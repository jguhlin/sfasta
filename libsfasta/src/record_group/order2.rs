//! Experimental byte-aligned rANS with a static previous-two quality
//! model. The renormalization follows Giesen's public-domain ryg_rans
//! byte coder.
use needletail::parse_fastx_reader;
use rand::{RngExt, SeedableRng, rngs::SmallRng};
use std::{collections::BTreeMap, io};

use super::write_varint_u32;
use crate::libcompression::{
    CompressionConfig, CompressionTransform, CompressionType,
};

pub(super) const CHUNK_BYTES: usize = 8192;
const SAMPLE_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_MODEL_BYTES: usize = 1024 * 1024;
const MAX_ALPHABET: usize = 64;
const MIN_CONTEXT_COUNT: u32 = 32;
const VERSION: u8 = 1;
const PRECISION: u32 = 12;
const TOTAL: u32 = 1 << PRECISION;
const RANS_L: u32 = 1 << 23;

#[derive(Debug)]
struct Table(Vec<u16>);

impl Table
{
    fn from_counts(counts: &[u32]) -> Self
    {
        let remaining = TOTAL - counts.len() as u32;
        let weights: Vec<_> = counts
            .iter()
            .map(|&count| u64::from(count) * 2 + 1)
            .collect();
        let sum: u64 = weights.iter().sum();
        let mut frequencies: Vec<_> = weights
            .iter()
            .map(|&weight| (1 + weight * u64::from(remaining) / sum) as u16)
            .collect();
        let unassigned = TOTAL as usize
            - frequencies
                .iter()
                .map(|&frequency| frequency as usize)
                .sum::<usize>();
        let mut order: Vec<_> = (0..counts.len()).collect();
        order.sort_unstable_by_key(|&i| {
            (
                std::cmp::Reverse(weights[i] * u64::from(remaining) % sum),
                i,
            )
        });
        for &i in order.iter().take(unassigned) {
            frequencies[i] += 1;
        }
        Self::from_frequencies(frequencies.into_iter()).expect("normalized quality counts")
    }

    fn from_frequencies(freq: impl ExactSizeIterator<Item = u16>)
    -> io::Result<Self>
    {
        let mut cumulative = Vec::with_capacity(freq.len() + 1);
        cumulative.push(0);
        let mut sum = 0u32;
        for value in freq {
            sum += u32::from(value);
            if value == 0 || sum > TOTAL {
                return Err(invalid("invalid quality model frequency"));
            }
            cumulative.push(sum as u16);
        }
        if sum != TOTAL {
            return Err(invalid(
                "quality model frequencies do not sum to 4096",
            ));
        }
        Ok(Self(cumulative))
    }

    fn write(&self, target: &mut Vec<u8>)
    {
        for interval in self.0.windows(2) {
            target
                .extend_from_slice(&(interval[1] - interval[0]).to_le_bytes());
        }
    }

    fn interval(&self, symbol: usize) -> (u32, u32)
    {
        let start = u32::from(self.0[symbol]);
        (start, u32::from(self.0[symbol + 1]) - start)
    }
}

#[derive(Default)]
struct SampleBlock
{
    bytes: Vec<u8>,
    ends: Vec<u16>,
}

impl SampleBlock
{
    fn fragments(&self) -> impl Iterator<Item = &[u8]>
    {
        let mut start = 0;
        self.ends.iter().map(move |&end| {
            let end = usize::from(end);
            let fragment = &self.bytes[start..end];
            start = end;
            fragment
        })
    }
}

struct QualitySample
{
    blocks: Vec<SampleBlock>,
    pending: SampleBlock,
    limit: usize,
    seen: usize,
    rng: SmallRng,
}

impl QualitySample
{
    fn new(limit: usize) -> Self
    {
        Self {
            blocks: Vec::with_capacity(limit),
            pending: SampleBlock::default(),
            limit,
            seen: 0,
            rng: SmallRng::seed_from_u64(44),
        }
    }

    fn observe_read(&mut self, mut scores: &[u8])
    {
        while !scores.is_empty() {
            let available = CHUNK_BYTES - self.pending.bytes.len();
            let (fragment, rest) = scores.split_at(scores.len().min(available));
            self.pending.bytes.extend_from_slice(fragment);
            self.pending.ends.push(self.pending.bytes.len() as u16);
            if self.pending.bytes.len() == CHUNK_BYTES {
                self.finish_block();
            }
            scores = rest;
        }
    }

    fn finish_block(&mut self)
    {
        // Reservoir sampling on byte-sized blocks weights long and short
        // reads by their number of qualities. Ends preserve read boundaries
        // within each retained block so training never crosses into a new
        // read.
        if self.pending.bytes.is_empty() {
            return;
        }
        if self.seen < self.limit {
            self.blocks.push(std::mem::take(&mut self.pending));
        } else {
            let slot = self.rng.random_range(0..=self.seen);
            if let Some(block) = self.blocks.get_mut(slot) {
                std::mem::swap(block, &mut self.pending);
            }
            self.pending.bytes.clear();
            self.pending.ends.clear();
        }
        self.seen += 1;
    }

    fn fragments(&self) -> impl Iterator<Item = &[u8]>
    {
        self.blocks.iter().flat_map(SampleBlock::fragments)
    }
}

#[derive(Debug)]
pub(crate) struct Model
{
    alphabet: Vec<u8>,
    indices: [u8; 256],
    global: Table,
    contexts: Vec<Option<Table>>,
}

impl Model
{
    pub(crate) fn train_representative(
        input: impl io::Read + Send,
    ) -> io::Result<Self>
    {
        let mut reader = parse_fastx_reader(input).map_err(io::Error::other)?;
        let mut sample = QualitySample::new(SAMPLE_BYTES / CHUNK_BYTES);
        while let Some(record) = reader.next() {
            let record = record.map_err(io::Error::other)?;
            let scores = record.qual().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "representative previous-two rANS requires FASTQ qualities",
                )
            })?;
            sample.observe_read(scores);
        }
        sample.finish_block();
        Self::train(sample.fragments())
    }

    pub(super) fn train<'a>(
        qualities: impl Iterator<Item = &'a [u8]>,
    ) -> io::Result<Self>
    {
        let mut remaining = SAMPLE_BYTES;
        let mut samples = Vec::new();
        let mut histogram = [0u32; 256];
        for scores in qualities {
            let sample = &scores[..scores.len().min(remaining)];
            for &score in sample {
                histogram[score as usize] += 1;
            }
            samples.push(sample);
            remaining -= sample.len();
            if remaining == 0 {
                break;
            }
        }
        let mut alphabet: Vec<u8> = (0..=u8::MAX)
            .filter(|&symbol| histogram[symbol as usize] != 0)
            .collect();
        if alphabet.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "experimental previous-two rANS requires FASTQ quality bytes",
            ));
        }
        alphabet.sort_unstable_by_key(|&symbol| {
            (std::cmp::Reverse(histogram[symbol as usize]), symbol)
        });
        alphabet.truncate(MAX_ALPHABET);
        alphabet.sort_unstable();
        let n = alphabet.len();
        let indices = index_alphabet(&alphabet);
        let bos = n + 1;
        let radix = n + 2;
        let mut global = vec![0; n + 1];
        let mut rows = BTreeMap::<usize, Vec<u32>>::new();
        for scores in samples {
            for fragment in scores.chunks(CHUNK_BYTES) {
                let (mut older, mut previous) = (bos, bos);
                for &score in fragment {
                    let symbol = usize::from(indices[score as usize]);
                    global[symbol] += 1;
                    if older != n && previous != n {
                        rows.entry(older * radix + previous)
                            .or_insert_with(|| vec![0; n + 1])[symbol] += 1;
                    }
                    (older, previous) = (previous, symbol);
                }
            }
        }
        let mut contexts = empty_contexts(radix);
        for (key, counts) in rows {
            if counts.iter().sum::<u32>() >= MIN_CONTEXT_COUNT {
                contexts[key] = Some(Table::from_counts(&counts));
            }
        }
        Ok(Self {
            alphabet,
            indices,
            global: Table::from_counts(&global),
            contexts,
        })
    }

    pub(super) fn to_config(&self) -> io::Result<CompressionConfig>
    {
        let mut model = vec![self.alphabet.len() as u8];
        model.extend_from_slice(&self.alphabet);
        self.global.write(&mut model);
        for (key, table) in self.contexts.iter().enumerate() {
            if let Some(table) = table {
                model.extend_from_slice(&(key as u16).to_le_bytes());
                table.write(&mut model);
            }
        }
        let mut packed = vec![VERSION];
        packed.extend(model_compression().compress(&model)?);
        Ok(CompressionConfig::new()
            .with_compression_type(CompressionType::RansOrder2)
            .with_compression_level(1)
            .with_compression_dict(Some(packed)))
    }

    pub(super) fn from_config(config: &CompressionConfig) -> io::Result<Self>
    {
        let packed = Self::model_payload(config)?;
        let mut decoded = Vec::with_capacity(MAX_MODEL_BYTES);
        model_compression().decompress_into(packed, &mut decoded)?;
        Self::read_model(&decoded)
    }

    fn model_payload(config: &CompressionConfig) -> io::Result<&[u8]>
    {
        if config.compression_level != 1
            || config.pre_compression_transform != CompressionTransform::None
        {
            return Err(invalid("unsupported previous-two rANS configuration"));
        }
        let bytes = config
            .compression_dict
            .as_deref()
            .ok_or_else(|| invalid("missing quality model"))?;
        let Some((&VERSION, packed)) = bytes.split_first() else {
            return Err(invalid("unsupported previous-two rANS model version"));
        };
        if bytes.len() > MAX_MODEL_BYTES || packed.is_empty() {
            return Err(invalid("invalid previous-two rANS model length"));
        }
        Ok(packed)
    }

    fn read_model(decoded: &[u8]) -> io::Result<Self>
    {
        let Some((&n, mut body)) = decoded.split_first() else {
            return Err(invalid("empty quality model"));
        };
        let n = usize::from(n);
        if !(1..=MAX_ALPHABET).contains(&n) {
            return Err(invalid("invalid quality model alphabet size"));
        }
        let alphabet = take(&mut body, n)?.to_vec();
        if !alphabet.windows(2).all(|pair| pair[0] < pair[1]) {
            return Err(invalid("unsorted or duplicate quality model symbols"));
        }
        let indices = index_alphabet(&alphabet);
        let radix = n + 2;
        let global = read_table(&mut body, n + 1)?;
        let mut contexts = empty_contexts(radix);
        while !body.is_empty() {
            let key = usize::from(u16::from_le_bytes(
                take(&mut body, 2)?.try_into().unwrap(),
            ));
            if key >= contexts.len()
                || key / radix == n
                || key % radix == n
                || contexts[key].is_some()
            {
                return Err(invalid(
                    "invalid or duplicate previous-two context",
                ));
            }
            contexts[key] = Some(read_table(&mut body, n + 1)?);
        }
        Ok(Self {
            alphabet,
            indices,
            global,
            contexts,
        })
    }

    fn table(&self, older: usize, previous: usize) -> &Table
    {
        self.contexts[older * (self.alphabet.len() + 2) + previous]
            .as_ref()
            .unwrap_or(&self.global)
    }

    pub(super) fn encode(&self, scores: &[u8], lengths: &[usize]) -> Vec<u8>
    {
        debug_assert!(scores.len() <= CHUNK_BYTES && !scores.is_empty());
        let mut frame = vec![1];
        let mut next = 0;
        while next < lengths.len() {
            let len = lengths[next];
            let run = lengths[next..].iter().take_while(|&&x| x == len).count();
            write_varint_u32(&mut frame, run as u32);
            write_varint_u32(&mut frame, len as u32);
            next += run;
        }
        let escape = self.alphabet.len();
        let bos = escape + 1;
        let mut literals = Vec::new();
        let symbols: Vec<_> = scores
            .iter()
            .map(|&score| {
                let symbol = usize::from(self.indices[score as usize]);
                if symbol == escape {
                    literals.push(score);
                }
                symbol
            })
            .collect();
        write_varint_u32(&mut frame, literals.len() as u32);
        frame.extend_from_slice(&literals);
        let mut state = RANS_L;
        let mut renormalized = Vec::new();
        let mut end = scores.len();
        for &len in lengths.iter().rev() {
            let start = end - len;
            let fragment = &symbols[start..end];
            for i in (0..len).rev() {
                let older = i.checked_sub(2).map_or(bos, |i| fragment[i]);
                let previous = i.checked_sub(1).map_or(bos, |i| fragment[i]);
                let (low, freq) =
                    self.table(older, previous).interval(fragment[i]);
                while state >= ((RANS_L >> PRECISION) << 8) * freq {
                    renormalized.push(state as u8);
                    state >>= 8;
                }
                state = ((state / freq) << PRECISION) + (state % freq) + low;
            }
            end = start;
        }
        debug_assert_eq!(end, 0);
        if frame.len() + 4 + renormalized.len() > scores.len() {
            let mut raw = Vec::with_capacity(scores.len() + 1);
            raw.push(0);
            raw.extend_from_slice(scores);
            return raw;
        }
        frame.extend_from_slice(&state.to_le_bytes());
        frame.extend(renormalized.into_iter().rev());
        frame
    }

    pub(super) fn decode(
        &self,
        frame: &[u8],
        expected: usize,
        output: &mut Vec<u8>,
    ) -> io::Result<()>
    {
        output.clear();
        if expected == 0 || expected > CHUNK_BYTES || frame.len() > expected + 1
        {
            return Err(invalid("invalid previous-two quality frame length"));
        }
        let Some((&mode, body)) = frame.split_first() else {
            return Err(invalid("missing previous-two quality frame tag"));
        };
        match mode {
            0 if body.len() == expected => {
                output.extend_from_slice(body);
                Ok(())
            }
            1 => self.decode_coded(CodedFrame::parse(body, expected)?, output),
            _ => Err(invalid("invalid previous-two quality frame tag")),
        }
    }

    fn decode_coded(
        &self,
        frame: CodedFrame<'_>,
        output: &mut Vec<u8>,
    ) -> io::Result<()>
    {
        let CodedFrame { runs, mut payload } = frame;
        for (run, len) in runs {
            for _ in 0..run {
                self.decode_fragment(&mut payload, len, output)?;
            }
        }
        payload.finish()
    }

    fn decode_fragment(
        &self,
        payload: &mut RansPayload<'_>,
        len: usize,
        output: &mut Vec<u8>,
    ) -> io::Result<()>
    {
        let escape = self.alphabet.len();
        let bos = escape + 1;
        let (mut older, mut previous) = (bos, bos);
        for _ in 0..len {
            let symbol = payload.decode_symbol(self.table(older, previous))?;
            let byte = if symbol == escape {
                self.decode_literal(&mut payload.literals, escape)?
            } else {
                self.alphabet[symbol]
            };
            output.push(byte);
            (older, previous) = (previous, symbol);
        }
        Ok(())
    }

    fn decode_literal(
        &self,
        literals: &mut &[u8],
        escape: usize,
    ) -> io::Result<u8>
    {
        let Some((&literal, remaining)) = literals.split_first() else {
            return Err(invalid("missing escaped quality byte"));
        };
        if usize::from(self.indices[literal as usize]) != escape {
            return Err(invalid(
                "escaped quality byte is in the model alphabet",
            ));
        }
        *literals = remaining;
        Ok(literal)
    }
}

struct CodedFrame<'a>
{
    runs: Vec<(usize, usize)>,
    payload: RansPayload<'a>,
}

impl<'a> CodedFrame<'a>
{
    fn parse(mut body: &'a [u8], expected: usize) -> io::Result<Self>
    {
        let runs = read_fragment_runs(&mut body, expected)?;
        let literal_count = read_chunk_number(&mut body)?;
        if literal_count > expected {
            return Err(invalid("invalid count of escaped quality bytes"));
        }
        let literals = take(&mut body, literal_count)?;
        let state = u32::from_le_bytes(take(&mut body, 4)?.try_into().unwrap());
        if !(RANS_L..RANS_L << 8).contains(&state) {
            return Err(invalid("invalid previous-two rANS state"));
        }

        Ok(Self {
            runs,
            payload: RansPayload {
                state,
                literals,
                renormalization: body,
            },
        })
    }
}

fn read_fragment_runs(
    body: &mut &[u8],
    mut remaining: usize,
) -> io::Result<Vec<(usize, usize)>>
{
    let mut runs = Vec::new();
    while remaining > 0 {
        let run = read_chunk_number(body)?;
        let len = read_chunk_number(body)?;
        let bytes = run
            .checked_mul(len)
            .filter(|&bytes| bytes != 0 && bytes <= remaining)
            .ok_or_else(|| invalid("invalid quality fragment lengths"))?;
        runs.push((run, len));
        remaining -= bytes;
    }
    Ok(runs)
}

struct RansPayload<'a>
{
    state: u32,
    literals: &'a [u8],
    renormalization: &'a [u8],
}

impl RansPayload<'_>
{
    #[inline]
    fn decode_symbol(&mut self, table: &Table) -> io::Result<usize>
    {
        let residue = self.state & (TOTAL - 1);
        let symbol =
            table.0[1..].partition_point(|&high| u32::from(high) <= residue);
        let (low, freq) = table.interval(symbol);
        let mut state = freq * (self.state >> PRECISION) + residue - low;
        while state < RANS_L {
            state = (state << 8)
                | u32::from(take(&mut self.renormalization, 1)?[0]);
        }
        self.state = state;
        Ok(symbol)
    }

    fn finish(self) -> io::Result<()>
    {
        if self.state != RANS_L
            || !self.renormalization.is_empty()
            || !self.literals.is_empty()
        {
            return Err(invalid(
                "invalid previous-two quality frame termination",
            ));
        }
        Ok(())
    }
}

fn empty_contexts(radix: usize) -> Vec<Option<Table>>
{
    (0..radix * radix).map(|_| None).collect()
}

fn index_alphabet(alphabet: &[u8]) -> [u8; 256]
{
    let mut indices = [alphabet.len() as u8; 256];
    for (index, &byte) in alphabet.iter().enumerate() {
        indices[byte as usize] = index as u8;
    }
    indices
}

fn read_table(body: &mut &[u8], symbols: usize) -> io::Result<Table>
{
    Table::from_frequencies(
        take(body, symbols * 2)?
            .chunks_exact(2)
            .map(|x| u16::from_le_bytes(x.try_into().unwrap())),
    )
}

fn read_chunk_number(body: &mut &[u8]) -> io::Result<usize>
{
    let first = take(body, 1)?[0];
    if first < 128 {
        return Ok(usize::from(first));
    }
    let second = take(body, 1)?[0];
    if !(1..=64).contains(&second) {
        return Err(invalid("invalid quality chunk varint"));
    }
    Ok((usize::from(second) << 7) | usize::from(first & 127))
}

fn take<'a>(body: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]>
{
    let (prefix, suffix) = body
        .split_at_checked(n)
        .ok_or_else(|| invalid("truncated previous-two quality payload"))?;
    *body = suffix;
    Ok(prefix)
}

fn model_compression() -> CompressionConfig
{
    CompressionConfig::new().with_compression_level(3)
}

fn invalid(message: &'static str) -> io::Error
{
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests
{
    use super::*;

    #[test]
    fn decoded_model_tables_reject_zero_and_incomplete_frequencies()
    {
        for frequencies in [[0, 4096], [1, 4094], [1, 4096]] {
            let mut body = frequencies.into_iter().flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>();
            assert!(read_table(&mut body.as_slice(), 2).is_err());
            body.pop();
            assert!(read_table(&mut body.as_slice(), 2).is_err());
        }
        let mut body: &[u8] = &[1, 0, 255, 15];
        let table = read_table(&mut body, 2).unwrap();
        assert_eq!(table.0, [0, 1, 4096]);
        assert!(body.is_empty());
    }

    #[test]
    fn representative_sample_preserves_boundaries_and_limits_bytes()
    {
        let mut sample = QualitySample::new(2);
        let read = vec![b'I'; CHUNK_BYTES];
        sample.observe_read(b"##");
        sample.observe_read(&read);
        sample.observe_read(b"!!");
        sample.finish_block();
        let fragments: Vec<_> = sample.fragments().collect();
        assert_eq!(
            fragments,
            [
                &b"##"[..],
                &read[..CHUNK_BYTES - 2],
                &read[CHUNK_BYTES - 2..],
                &b"!!"[..]
            ]
        );

        let collect = || {
            let mut sample = QualitySample::new(2);
            for symbol in 0..128 {
                sample.observe_read(&vec![symbol; CHUNK_BYTES]);
            }
            assert_eq!(sample.blocks.len(), 2);
            let selected: Vec<_> = sample
                .fragments()
                .map(|scores| {
                    assert_eq!(scores.len(), CHUNK_BYTES);
                    scores[0]
                })
                .collect();
            assert!(selected.iter().any(|&symbol| symbol >= 64));
            selected
        };
        assert_eq!(collect(), collect());
    }

    #[test]
    fn order2_model_roundtrips_fragments_and_unseen_bytes()
    {
        let training = b"IIIIIIIIIIA".repeat(700);
        let model = Model::train([training.as_slice()].into_iter()).unwrap();
        let model = Model::from_config(&model.to_config().unwrap()).unwrap();

        let inputs = [
            training.as_slice(),
            b"IIIIIIIIBI\x00\xff".as_slice(),
            b"IIIIIIIIIIIIII".as_slice(),
        ];
        let data = inputs.concat();
        let lens = inputs.map(<[u8]>::len);
        let frame = model.encode(&data, &lens);
        assert_eq!(frame[0], 1, "exercise the coded form");
        let mut decoded = Vec::new();
        model.decode(&frame, data.len(), &mut decoded).unwrap();
        assert_eq!(decoded, data);
        assert!(
            model
                .decode(&frame[..frame.len() - 1], data.len(), &mut decoded)
                .is_err()
        );
        let mut extra = frame.clone();
        extra.push(0);
        assert!(model.decode(&extra, data.len(), &mut decoded).is_err());
    }

    #[test]
    fn order2_single_symbol_and_raw_fallback()
    {
        let training = b"I".repeat(CHUNK_BYTES);
        let model = Model::train([training.as_slice()].into_iter()).unwrap();
        let frame = model.encode(&training, &[training.len()]);
        assert_eq!(frame[0], 1);
        let mut decoded = Vec::new();
        model.decode(&frame, training.len(), &mut decoded).unwrap();
        assert_eq!(decoded, training);

        let frame = model.encode(b"J", &[1]);
        assert_eq!(frame, [0, b'J']);
        model.decode(&frame, 1, &mut decoded).unwrap();
        assert_eq!(decoded, b"J");
        for malformed in [&[0, 1, 2][..], &[1, 0, 1], &[1, 0x80, 0], &[2]] {
            assert!(model.decode(malformed, 1, &mut decoded).is_err());
        }
    }

    #[test]
    fn order2_full_chunk_reuses_output_after_a_decode_error()
    {
        let training = b"IIAII".repeat(CHUNK_BYTES / 5);
        let model = Model::train([training.as_slice()].into_iter()).unwrap();
        let lengths = [1024, 1024, 2048, 4096];
        let mut scores = training.repeat(2);
        scores.truncate(CHUNK_BYTES);
        for ordinal in [0, 1023, 1024, CHUNK_BYTES - 1] {
            scores[ordinal] = b'J';
        }
        let frame = model.encode(&scores, &lengths);
        assert_eq!(frame[0], 1);
        let mut decoded = Vec::with_capacity(CHUNK_BYTES);
        let capacity = decoded.capacity();
        model.decode(&frame, CHUNK_BYTES, &mut decoded).unwrap();
        assert_eq!(decoded, scores);

        let mut extra = frame.clone();
        extra.push(0);
        for malformed in [&frame[..frame.len() - 1], extra.as_slice()] {
            assert_eq!(
                model
                    .decode(malformed, CHUNK_BYTES, &mut decoded)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData,
            );
            model.decode(&frame, CHUNK_BYTES, &mut decoded).unwrap();
            assert_eq!(decoded, scores);
            assert_eq!(decoded.capacity(), capacity);
        }
    }

    #[test]
    fn order2_rejects_invalid_coded_frame_metadata()
    {
        let model = Model::train([b"IIAII".as_slice()].into_iter()).unwrap();
        for frame in [
            &[1, 0, 1][..],                  // Empty run.
            &[1, 1, 0][..],                  // Empty fragment.
            &[1, 2, 0x80, 2][..],            // Run exceeds decoded length.
            &[1, 1, 0x80][..],               // Truncated length.
            &[1, 1, 0x80, 2, 0x81, 2],       // Too many literals.
            &[1, 1, 0x80, 2, 0, 0, 0, 0, 0], // Initial state below RANS_L.
        ] {
            let mut decoded = vec![0; 256];
            assert_eq!(
                model.decode(frame, 256, &mut decoded).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
            );
            assert!(decoded.is_empty());
        }
    }

    #[test]
    fn order2_rejects_corrupt_model_rows()
    {
        for raw in [
            &[0u8][..],
            &[2, b'I', b'I', 0, 0, 0, 0, 0, 0],
            &[1, b'I', 0, 0, 0, 0],
            &[1, b'I', 0, 8, 0, 8, 0, 0, 1],
        ] {
            let mut packed = vec![VERSION];
            packed.extend(model_compression().compress(raw).unwrap());
            let config = CompressionConfig::new()
                .with_compression_type(CompressionType::RansOrder2)
                .with_compression_level(1)
                .with_compression_dict(Some(packed));
            assert!(Model::from_config(&config).is_err());
        }
    }
}
