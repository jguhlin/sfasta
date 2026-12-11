use std::{
    cmp::Ordering,
    io::{self, Write},
};

const MAX_PREFIX_LEN: usize = u16::MAX as usize;
const FRONT_CODED_RESTART_MAGIC: &[u8; 4] = b"FRSC";
const FRONT_CODED_RESTART_FOOTER_LEN: usize =
    FRONT_CODED_RESTART_MAGIC.len() + 4;

const PAGE_COUNT_BYTES: usize = size_of::<u32>();
const RESTART_ROW_BYTES: usize = 2 * size_of::<u32>() + size_of::<u16>();

#[derive(Debug)]
pub struct FrontCodedStringU32PageDecoder<'a>
{
    page: FrontCodedPage<'a>,
    offset: usize,
    entry_index: usize,
    last_key: Vec<u8>,
    failed: bool,
}

impl<'a> FrontCodedStringU32PageDecoder<'a>
{
    pub fn new(bytes: &'a [u8]) -> io::Result<Self>
    {
        FrontCodedPage::parse(bytes).map(Self::from_page)
    }

    pub fn with_count(bytes: &'a [u8], count: u32) -> Self
    {
        Self::from_page(FrontCodedPage {
            entries: bytes,
            count: count as usize,
            restart: None,
        })
    }

    fn from_page(page: FrontCodedPage<'a>) -> Self
    {
        Self {
            page,
            offset: 0,
            entry_index: 0,
            last_key: Vec::new(),
            failed: false,
        }
    }

    pub fn reset(&mut self)
    {
        self.offset = 0;
        self.entry_index = 0;
        self.last_key.clear();
        self.failed = false;
    }

    fn decode_next(&mut self) -> io::Result<(String, u32)>
    {
        let (entries, first, run_end) =
            self.page.entry_span(self.entry_index, self.offset)?;
        let value = decode_front_coded_entry_in_place(
            entries,
            &mut self.offset,
            first,
            &mut self.last_key,
        )?;
        if run_end && self.offset != entries.len() {
            return Err(invalid_page(
                "front-coded restart run has trailing bytes",
            ));
        }
        let key = String::from_utf8(self.last_key.clone())
            .map_err(|_| invalid_page("front-coded key is not UTF-8"))?;
        self.entry_index += 1;
        Ok((key, value))
    }
}

impl Iterator for FrontCodedStringU32PageDecoder<'_>
{
    type Item = io::Result<(String, u32)>;

    fn next(&mut self) -> Option<Self::Item>
    {
        if self.failed || self.entry_index == self.page.count {
            return None;
        }
        let entry = self.decode_next();
        self.failed = entry.is_err();
        Some(entry)
    }
}

#[derive(Debug)]
struct RestartPoint<'a>
{
    offset: usize,
    key: &'a [u8],
}

#[derive(Debug)]
struct RestartTable<'a>
{
    interval: usize,
    points: Vec<RestartPoint<'a>>,
    ordered: bool,
}

#[derive(Debug)]
struct FrontCodedPage<'a>
{
    entries: &'a [u8],
    count: usize,
    restart: Option<RestartTable<'a>>,
}

impl<'a> FrontCodedPage<'a>
{
    fn parse(bytes: &'a [u8]) -> io::Result<Self>
    {
        let mut cursor = 0;
        let count = read_u32(&mut cursor, bytes).ok_or_else(|| {
            truncated_page("front-coded page missing entry count")
        })? as usize;
        let entries = &bytes[cursor..];
        let footer = entries
            .len()
            .checked_sub(FRONT_CODED_RESTART_FOOTER_LEN)
            .and_then(|start| {
                entries[start..].strip_prefix(FRONT_CODED_RESTART_MAGIC)
            });
        let Some(length) = footer else {
            return Ok(Self {
                entries,
                count,
                restart: None,
            });
        };
        let length = read_u32(&mut 0, length).ok_or_else(|| {
            truncated_page("front-coded restart footer truncated")
        })?;
        match Self::with_restart(entries, count, length as usize) {
            Ok(page) => Ok(page),
            Err(_) if is_complete_plain_page(entries, count) => Ok(Self {
                entries,
                count,
                restart: None,
            }),
            Err(error) => Err(error),
        }
    }

    fn with_restart(
        bytes: &'a [u8],
        count: usize,
        metadata_len: usize,
    ) -> io::Result<Self>
    {
        let end = bytes
            .len()
            .checked_sub(FRONT_CODED_RESTART_FOOTER_LEN)
            .and_then(|end| end.checked_sub(metadata_len))
            .ok_or_else(|| {
                invalid_page("front-coded restart metadata exceeds its page")
            })?;
        let (entries, metadata) = bytes.split_at(end);
        let metadata = &metadata[..metadata_len];
        let restart = parse_restart_table(metadata, entries, count)?;
        Ok(Self {
            entries,
            count,
            restart: Some(restart),
        })
    }

    fn entry_span(
        &self,
        index: usize,
        offset: usize,
    ) -> io::Result<(&'a [u8], bool, bool)>
    {
        let Some(restart) = &self.restart else {
            return Ok((self.entries, index == 0, false));
        };
        let run_index = index / restart.interval;
        let first = index.is_multiple_of(restart.interval);
        if first && offset != restart.points[run_index].offset {
            return Err(invalid_page(
                "front-coded restart is not at its run boundary",
            ));
        }
        let end = restart.run_end(run_index, self.entries.len());
        let last = (index + 1).is_multiple_of(restart.interval)
            || index + 1 == self.count;
        Ok((&self.entries[..end], first, last))
    }
}

impl RestartTable<'_>
{
    fn run_end(&self, run_index: usize, entries_len: usize) -> usize
    {
        self.points
            .get(run_index + 1)
            .map_or(entries_len, |point| point.offset)
    }
}

fn parse_restart_table<'a>(
    metadata: &'a [u8],
    entries: &[u8],
    count: usize,
) -> io::Result<RestartTable<'a>>
{
    let mut cursor = 0;
    let interval =
        usize::from(read_u16(&mut cursor, metadata).ok_or_else(|| {
            truncated_page("front-coded restart metadata missing interval")
        })?);
    let row_count = read_u32(&mut cursor, metadata).ok_or_else(|| {
        truncated_page("front-coded restart metadata missing count")
    })? as usize;
    if interval < 2
        || row_count == 0
        || row_count != count.div_ceil(interval)
        || row_count > (metadata.len() - cursor) / RESTART_ROW_BYTES
    {
        return Err(invalid_page(
            "invalid front-coded restart interval or row count",
        ));
    }

    let mut points = Vec::new();
    points
        .try_reserve_exact(row_count)
        .map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error))?;
    let mut minimum_offset = 0;
    let mut ordered = true;
    let mut previous_key = &[][..];
    for row in 0..row_count {
        let point = read_restart_point(metadata, &mut cursor, row * interval)?;
        minimum_offset =
            validate_restart_point(&point, entries, minimum_offset, row == 0)?;
        ordered &= previous_key <= point.key;
        previous_key = point.key;
        points.push(point);
    }
    if cursor != metadata.len() {
        return Err(invalid_page(
            "front-coded restart table has trailing bytes",
        ));
    }
    Ok(RestartTable {
        interval,
        points,
        ordered,
    })
}

fn read_restart_point<'a>(
    metadata: &'a [u8],
    cursor: &mut usize,
    expected_index: usize,
) -> io::Result<RestartPoint<'a>>
{
    let index = read_u32(cursor, metadata).ok_or_else(|| {
        truncated_page("front-coded restart row missing index")
    })? as usize;
    if index != expected_index {
        return Err(invalid_page(
            "front-coded restart row has an invalid entry index",
        ));
    }
    let offset = read_u32(cursor, metadata).ok_or_else(|| {
        truncated_page("front-coded restart row missing offset")
    })? as usize;
    let offset = offset.checked_sub(PAGE_COUNT_BYTES).ok_or_else(|| {
        invalid_page("front-coded restart offset precedes its entries")
    })?;
    let key = read_full_key(metadata, cursor)?;
    Ok(RestartPoint { offset, key })
}

fn validate_restart_point(
    point: &RestartPoint<'_>,
    entries: &[u8],
    minimum_offset: usize,
    first: bool,
) -> io::Result<usize>
{
    if point.offset < minimum_offset || (first && point.offset != 0) {
        return Err(invalid_page(
            "front-coded restart offsets are not in entry order",
        ));
    }
    let mut cursor = point.offset;
    if read_full_key(entries, &mut cursor)? != point.key {
        return Err(invalid_page(
            "front-coded restart key does not match its entry",
        ));
    }
    read_u32(&mut cursor, entries).ok_or_else(|| {
        truncated_page("front-coded restart entry missing value")
    })?;
    Ok(cursor)
}

// A plain page can end with FRSC in its final key followed by its
// final value. Only fall back when there is a complete plain page.
fn is_complete_plain_page(entries: &[u8], count: usize) -> bool
{
    let mut offset = 0;
    let mut key = Vec::new();
    (0..count).all(|index| {
        decode_front_coded_entry_in_place(
            entries,
            &mut offset,
            index == 0,
            &mut key,
        )
        .is_ok()
    }) && offset == entries.len()
}

/// Find a value by key directly against a sorted front-coded page.
pub fn find_front_coded_string_u32_value(
    bytes: &[u8],
    target: &[u8],
) -> io::Result<Option<u32>>
{
    let page = FrontCodedPage::parse(bytes)?;
    let Some(restart) = &page.restart else {
        return search_entries(page.entries, page.count, target);
    };
    if !restart.ordered {
        return Err(invalid_page("front-coded restart keys are out of order"));
    }
    let index = restart
        .points
        .partition_point(|point| point.key <= target)
        .saturating_sub(1);
    let start = restart.points[index].offset;
    let end = restart.run_end(index, page.entries.len());
    let count = restart.interval.min(page.count - index * restart.interval);
    search_entries(&page.entries[start..end], count, target)
}

fn search_entries(
    bytes: &[u8],
    count: usize,
    target: &[u8],
) -> io::Result<Option<u32>>
{
    let mut cursor = 0;
    let mut key = Vec::new();
    for index in 0..count {
        let value = decode_front_coded_entry_in_place(
            bytes,
            &mut cursor,
            index == 0,
            &mut key,
        )?;
        match key.as_slice().cmp(target) {
            Ordering::Equal => return Ok(Some(value)),
            Ordering::Greater => break,
            Ordering::Less => {}
        }
    }
    Ok(None)
}

fn invalid_page(message: &'static str) -> io::Error
{
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn truncated_page(message: &'static str) -> io::Error
{
    io::Error::new(io::ErrorKind::UnexpectedEof, message)
}

fn read_full_key<'a>(
    bytes: &'a [u8],
    cursor: &mut usize,
) -> io::Result<&'a [u8]>
{
    let len = usize::from(read_u16(cursor, bytes).ok_or_else(|| {
        truncated_page("front-coded page missing key length")
    })?);
    let end = cursor.saturating_add(len);
    let key = bytes
        .get(*cursor..end)
        .ok_or_else(|| truncated_page("front-coded page missing key bytes"))?;
    *cursor = end;
    Ok(key)
}

// The encoder owns these rows until it writes the footer.
struct FrontCodedRestartPoint
{
    entry_index: u32,
    entry_offset: u32,
    key: Vec<u8>,
}

fn decode_front_coded_entry_in_place(
    bytes: &[u8],
    cursor: &mut usize,
    is_first: bool,
    prev_key: &mut Vec<u8>,
) -> io::Result<u32>
{
    if is_first {
        let key = read_full_key(bytes, cursor)?;
        prev_key.clear();
        prev_key.extend_from_slice(key);
    } else {
        let prefix_len = read_u16(cursor, bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "front-coded restart entry missing prefix length",
            )
        })?;
        let suffix_len = read_u16(cursor, bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "front-coded restart entry missing suffix length",
            )
        })?;
        let prefix_len = usize::from(prefix_len);
        let suffix_len = usize::from(suffix_len);

        if prefix_len > prev_key.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "front-coded prefix exceeds previous key length",
            ));
        }

        let suffix = bytes
            .get(*cursor..cursor.saturating_add(suffix_len))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "front-coded restart entry missing suffix bytes",
                )
            })?;
        *cursor = cursor.saturating_add(suffix_len);
        prev_key.truncate(prefix_len);
        prev_key.extend_from_slice(suffix);
    }
    let value = read_u32(cursor, bytes).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "front-coded entry missing value",
        )
    })?;
    Ok(value)
}

pub fn encode_front_coded_string_u32<I, K>(entries: I) -> io::Result<Vec<u8>>
where
    I: IntoIterator<Item = (K, u32)>,
    K: AsRef<[u8]>,
{
    encode_front_coded_string_u32_with_restart(entries, None)
}

pub fn encode_front_coded_string_u32_with_restart<I, K>(
    entries: I,
    restart_interval: Option<usize>,
) -> io::Result<Vec<u8>>
where
    I: IntoIterator<Item = (K, u32)>,
    K: AsRef<[u8]>,
{
    let mut out = Vec::new();
    let pairs: Vec<(Vec<u8>, u32)> = entries
        .into_iter()
        .map(|(k, v)| (k.as_ref().to_vec(), v))
        .collect();

    write_u32(
        &mut out,
        u32::try_from(pairs.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "front-coded page has too many entries",
            )
        })?,
    )?;
    let mut first = true;
    let mut entry_index = 0u32;
    let mut prev: Vec<u8> = Vec::new();
    let mut restart_points: Vec<FrontCodedRestartPoint> = Vec::new();

    let interval = restart_interval.filter(|x| *x > 0);
    for (key_bytes, value) in pairs {
        let force_full = interval.as_ref().is_some_and(|interval| {
            (entry_index as usize).is_multiple_of(*interval)
        });
        let write_full = first || force_full;

        if write_full {
            let len = u16::try_from(key_bytes.len()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "front-coded key too long",
                )
            })?;
            if write_full {
                restart_points.push(FrontCodedRestartPoint {
                    entry_index,
                    entry_offset: u32::try_from(out.len()).map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "front-coded restart offset overflow",
                        )
                    })?,
                    key: key_bytes.clone(),
                });
                write_u16(&mut out, len)?;
                out.extend_from_slice(&key_bytes);
            }
        } else {
            let prefix_len =
                common_prefix_len(&prev, &key_bytes).min(MAX_PREFIX_LEN);
            let suffix_len = key_bytes.len().saturating_sub(prefix_len);

            write_u16(
                &mut out,
                u16::try_from(prefix_len).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "front-coded prefix too large",
                    )
                })?,
            )?;
            write_u16(
                &mut out,
                u16::try_from(suffix_len).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "front-coded suffix too large",
                    )
                })?,
            )?;
            out.extend_from_slice(&key_bytes[prefix_len..]);
        }

        write_u32(&mut out, value)?;
        prev = key_bytes;
        entry_index = entry_index.saturating_add(1);
        first = false;
    }

    if let Some(interval) = interval
        && !restart_points.is_empty()
    {
        if interval <= 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "front-coded restart interval must be >= 2",
            ));
        }

        let mut meta = Vec::new();
        write_u16(
            &mut meta,
            u16::try_from(interval).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "front-coded restart interval too large",
                )
            })?,
        )?;
        write_u32(
            &mut meta,
            u32::try_from(restart_points.len()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "front-coded restart count too large",
                )
            })?,
        )?;
        for point in &restart_points {
            write_u32(&mut meta, point.entry_index)?;
            write_u32(&mut meta, point.entry_offset)?;
            write_u16(
                &mut meta,
                u16::try_from(point.key.len()).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "front-coded restart key too long",
                    )
                })?,
            )?;
            meta.extend_from_slice(&point.key);
        }

        out.write_all(&meta)?;
        out.write_all(FRONT_CODED_RESTART_MAGIC)?;
        out.extend_from_slice(
            &u32::try_from(meta.len())
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "front-coded restart metadata too large",
                    )
                })?
                .to_le_bytes(),
        );
    }

    Ok(out)
}

fn common_prefix_len(a: &[u8], b: &[u8]) -> usize
{
    let mut i = 0usize;
    let max = std::cmp::min(a.len(), b.len());
    while i < max && a[i] == b[i] {
        i += 1;
    }
    i
}

fn write_u16(out: &mut Vec<u8>, value: u16) -> io::Result<()>
{
    out.extend_from_slice(&value.to_le_bytes());
    Ok(())
}

fn write_u32(out: &mut Vec<u8>, value: u32) -> io::Result<()>
{
    out.extend_from_slice(&value.to_le_bytes());
    Ok(())
}

fn read_u16(offset: &mut usize, bytes: &[u8]) -> Option<u16>
{
    let value = *bytes.get(*offset..)?.first_chunk::<2>()?;
    *offset += 2;
    Some(u16::from_le_bytes(value))
}

fn read_u32(offset: &mut usize, bytes: &[u8]) -> Option<u32>
{
    let value = *bytes.get(*offset..)?.first_chunk::<4>()?;
    *offset += 4;
    Some(u32::from_le_bytes(value))
}

#[cfg(test)]
mod tests
{
    use super::*;

    #[test]
    fn front_coded_string_u32_roundtrip()
    {
        let input = vec![
            ("chr1_contigA".to_string(), 1u32),
            ("chr1_contigB".to_string(), 2u32),
            ("chr1_contigC".to_string(), 3u32),
            ("chr2_contigA".to_string(), 4u32),
        ];
        let bytes = encode_front_coded_string_u32(input.clone()).unwrap();
        let decoder = FrontCodedStringU32PageDecoder::new(&bytes).unwrap();

        let output: Result<Vec<_>, _> = decoder.collect();
        let output = output.unwrap();
        assert_eq!(output.len(), 4);
        assert_eq!(output[0].0, "chr1_contigA");
        assert_eq!(output[1].0, "chr1_contigB");
        assert_eq!(output[2].1, 3);
        assert_eq!(output[3].0, "chr2_contigA");
    }

    #[test]
    fn front_coded_string_u32_prefix_shrinks()
    {
        let input = vec![
            ("abcdefgh".to_string(), 9u32),
            ("abcdefgz".to_string(), 10u32),
            ("abcdefhzz".to_string(), 11u32),
        ];
        let bytes = encode_front_coded_string_u32(input.clone()).unwrap();

        let first_key_len = input[0].0.len() as u16;
        assert!(
            bytes.len() < (first_key_len as usize + 2 + 2 + 3) * input.len()
        );
    }

    #[test]
    fn front_coded_find_with_restart_points()
    {
        let input = vec![
            (b"chr1_contigA".to_vec(), 10u32),
            (b"chr1_contigB".to_vec(), 20u32),
            (b"chr1_contigC".to_vec(), 30u32),
            (b"chr1_contigD".to_vec(), 40u32),
            (b"chr2_contigA".to_vec(), 50u32),
        ];

        let bytes =
            encode_front_coded_string_u32_with_restart(input.clone(), Some(2))
                .unwrap();
        assert_eq!(
            find_front_coded_string_u32_value(&bytes, b"chr1_contigC").unwrap(),
            Some(30u32)
        );
        assert_eq!(
            find_front_coded_string_u32_value(&bytes, b"chr9_missing").unwrap(),
            None
        );
    }

    #[test]
    fn full_decode_handles_empty_keys_and_restarts()
    {
        let rows = [("", 1), ("aa", 2), ("aa", 3), ("ab", 4), ("b", 5)];
        for interval in [None, Some(2), Some(16)] {
            let bytes =
                encode_front_coded_string_u32_with_restart(rows, interval)
                    .unwrap();
            let mut entries =
                FrontCodedStringU32PageDecoder::new(&bytes).unwrap();
            let expected = rows.map(|(key, value)| (key.to_string(), value));
            for _ in 0..2 {
                assert_eq!(
                    entries.by_ref().collect::<io::Result<Vec<_>>>().unwrap(),
                    expected
                );
                entries.reset();
            }
            let duplicate = if interval == Some(2) { 3 } else { 2 };
            for (key, expected) in [
                (b"".as_slice(), Some(1)),
                (b"a", None),
                (b"aa", Some(duplicate)),
                (b"aac", None),
                (b"b", Some(5)),
                (b"c", None),
            ] {
                assert_eq!(
                    find_front_coded_string_u32_value(&bytes, key).unwrap(),
                    expected
                );
            }
        }
    }

    #[test]
    fn plain_pages_can_end_with_a_restart_marker()
    {
        let bytes = encode_front_coded_string_u32([("prefixFRSC", 6)]).unwrap();
        assert_eq!(
            find_front_coded_string_u32_value(&bytes, b"prefixFRSC").unwrap(),
            Some(6)
        );
        let mut entries = FrontCodedStringU32PageDecoder::new(&bytes).unwrap();
        assert_eq!(entries.next().unwrap().unwrap(), ("prefixFRSC".into(), 6));
        assert!(entries.next().is_none());
    }

    #[test]
    fn malformed_restart_metadata_fails_during_page_validation()
    {
        let bytes = encode_front_coded_string_u32_with_restart(
            [("aa", 1), ("bb", 2), ("cc", 3), ("dd", 4)],
            Some(2),
        )
        .unwrap();
        let footer_start = bytes.len() - FRONT_CODED_RESTART_FOOTER_LEN;
        let metadata_len =
            read_u32(&mut (footer_start + 4), &bytes).unwrap() as usize;
        let table = footer_start - metadata_len;
        let first_row = table + 6;
        for index in [
            table + 2,
            first_row + 4,
            first_row + RESTART_ROW_BYTES,
            footer_start + 4,
        ] {
            let mut malformed = bytes.clone();
            malformed[index] ^= 1;
            assert!(FrontCodedStringU32PageDecoder::new(&malformed).is_err());
            assert!(
                find_front_coded_string_u32_value(&malformed, b"dd").is_err()
            );
        }
    }

    #[test]
    fn payload_only_iterator_reports_truncation_once()
    {
        let bytes = encode_front_coded_string_u32([("", 1)]).unwrap();
        let mut entries = FrontCodedStringU32PageDecoder::with_count(
            &bytes[PAGE_COUNT_BYTES..],
            2,
        );
        assert_eq!(entries.next().unwrap().unwrap(), (String::new(), 1));
        assert_eq!(
            entries.next().unwrap().unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert!(entries.next().is_none());
    }

    #[test]
    fn lookup_does_not_read_past_the_selected_restart_run()
    {
        let mut bytes = encode_front_coded_string_u32_with_restart(
            [("aa", 1), ("ab", 2), ("cc", 3)],
            Some(2),
        )
        .unwrap();
        // The second entry of the first run now claims more suffix bytes
        // than are available in that run.
        let suffix_len = PAGE_COUNT_BYTES + 2 + 2 + 4 + 2;
        bytes[suffix_len] = 8;
        assert!(find_front_coded_string_u32_value(&bytes, b"ab").is_err());
        assert_eq!(
            find_front_coded_string_u32_value(&bytes, b"cc").unwrap(),
            Some(3)
        );
    }

    #[test]
    fn front_coded_restart_table_roundtrip()
    {
        let input = vec![
            (b"aa".to_vec(), 10u32),
            (b"ab".to_vec(), 20u32),
            (b"ac".to_vec(), 30u32),
            (b"ad".to_vec(), 40u32),
        ];
        let bytes =
            encode_front_coded_string_u32_with_restart(input.clone(), Some(2))
                .unwrap();
        let page = FrontCodedPage::parse(&bytes).unwrap();
        let table = page.restart.expect("restart table");
        assert_eq!(table.points.len(), 2);
        assert_eq!(table.points[0].offset, 0);
        assert_eq!(table.points[1].key, b"ac");
    }
}
