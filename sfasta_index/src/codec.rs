use std::{
    cmp::Ordering,
    io::{self, Write},
};

const MAX_PREFIX_LEN: usize = u16::MAX as usize;
const FRONT_CODED_RESTART_MAGIC: &[u8; 4] = b"FRSC";
const FRONT_CODED_RESTART_VERSION: u16 = 1;
const FRONT_CODED_RESTART_FOOTER_LEN: usize =
    FRONT_CODED_RESTART_MAGIC.len() + 4;

#[derive(Debug)]
pub struct FrontCodedStringU32PageDecoder<'a>
{
    bytes: &'a [u8],
    offset: usize,
    total: u32,
    remaining: u32,
    last_key: Vec<u8>,
    done: bool,
}

impl<'a> FrontCodedStringU32PageDecoder<'a>
{
    pub fn new(mut bytes: &'a [u8]) -> io::Result<Self>
    {
        let mut cursor = 0usize;
        let count = read_u32(&mut cursor, bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "front-coded page missing entry count",
            )
        })?;

        if cursor > bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "front-coded page missing payload",
            ));
        }

        bytes = &bytes[cursor..];

        Ok(Self {
            bytes,
            offset: 0,
            total: count,
            remaining: count,
            last_key: Vec::new(),
            done: false,
        })
    }

    pub fn with_count(bytes: &'a [u8], count: u32) -> Self
    {
        Self {
            bytes,
            offset: 0,
            total: count,
            remaining: count,
            last_key: Vec::new(),
            done: false,
        }
    }

    pub fn reset(&mut self)
    {
        self.offset = 0;
        self.remaining = self.total;
        self.last_key.clear();
        self.done = false;
    }
}

impl<'a> Iterator for FrontCodedStringU32PageDecoder<'a>
{
    type Item = io::Result<(String, u32)>;

    fn next(&mut self) -> Option<Self::Item>
    {
        if self.done || self.remaining == 0 {
            return None;
        }

        let is_first = self.last_key.is_empty();
        let key = if is_first {
            let key_len = match read_u16(&mut self.offset, self.bytes) {
                Some(x) => usize::from(x),
                None => {
                    self.done = true;
                    return Some(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "front-coded page missing first key length",
                    )));
                }
            };
            let mut key = vec![0u8; key_len];
            if self
                .bytes
                .get(self.offset..self.offset.saturating_add(key_len))
                .is_none()
            {
                self.done = true;
                return Some(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "front-coded page missing first key bytes",
                )));
            }
            key.copy_from_slice(
                &self.bytes[self.offset..self.offset + key_len],
            );
            self.offset += key_len;
            key
        } else {
            let prefix_len = match read_u16(&mut self.offset, self.bytes) {
                Some(x) => usize::from(x),
                None => {
                    self.done = true;
                    return Some(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "front-coded page missing prefix length",
                    )));
                }
            };
            let suffix_len = match read_u16(&mut self.offset, self.bytes) {
                Some(x) => usize::from(x),
                None => {
                    self.done = true;
                    return Some(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "front-coded page missing suffix length",
                    )));
                }
            };

            if prefix_len > self.last_key.len() {
                self.done = true;
                return Some(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "front-coded prefix exceeds previous key length",
                )));
            }

            let suffix =
                match self.bytes.get(self.offset..self.offset + suffix_len) {
                    Some(bytes) => bytes,
                    None => {
                        self.done = true;
                        return Some(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "front-coded page missing key suffix bytes",
                        )));
                    }
                };

            let mut key = self.last_key[..prefix_len].to_vec();
            key.extend_from_slice(suffix);
            self.offset += suffix_len;
            key
        };

        let value = match read_u32(&mut self.offset, self.bytes) {
            Some(v) => v,
            None => {
                self.done = true;
                return Some(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "front-coded page missing value",
                )));
            }
        };

        self.last_key = key.clone();
        self.remaining = self.remaining.saturating_sub(1);
        self.done = self.offset >= self.bytes.len() && self.remaining > 0;

        let key = match String::from_utf8(key) {
            Ok(key) => key,
            Err(_) => {
                self.done = true;
                return Some(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "front-coded key is not UTF-8",
                )));
            }
        };

        Some(Ok((key, value)))
    }
}

#[derive(Debug)]
pub struct FrontCodedRestartPoint
{
    pub entry_index: u32,
    pub entry_offset: u32,
    pub key: Vec<u8>,
}

#[derive(Debug)]
pub struct FrontCodedRestartTable
{
    pub restart_interval: u16,
    pub points: Vec<FrontCodedRestartPoint>,
}

/// Find a value by key directly against a front-coded UTF-8 key page.
///
/// This supports both legacy and restart-accelerated front-coded
/// layouts.
pub fn find_front_coded_string_u32_value(
    bytes: &[u8],
    target: &[u8],
) -> io::Result<Option<u32>>
{
    let mut cursor = 0usize;
    let count = read_u32(&mut cursor, bytes).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "front-coded page missing entry count",
        )
    })?;
    let count = usize::try_from(count).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "entry count overflow")
    })?;
    if count == 0 {
        return Ok(None);
    }

    let body = &bytes[cursor..];
    let mut table = parse_front_coded_restart_table(bytes, count)?;
    if let Some((restart_table, restart_table_len)) = table.take() {
        let bytes_for_entries = &bytes[..bytes.len()
            - FRONT_CODED_RESTART_FOOTER_LEN
            - restart_table_len];

        return find_with_restart_points(
            bytes_for_entries,
            target,
            &restart_table,
        );
    }

    let decoder =
        FrontCodedStringU32PageDecoder::with_count(body, count as u32);
    for item in decoder {
        let (key, value) = item?;
        match key.as_bytes().cmp(target) {
            Ordering::Equal => return Ok(Some(value)),
            Ordering::Greater => return Ok(None),
            Ordering::Less => {}
        }
    }

    Ok(None)
}

/// Parse a restart index from a front-coded page if present.
fn parse_front_coded_restart_table(
    bytes: &[u8],
    count: usize,
) -> io::Result<Option<(FrontCodedRestartTable, usize)>>
{
    if bytes.len() < FRONT_CODED_RESTART_FOOTER_LEN + 2 + 2 + 4 {
        return Ok(None);
    }

    let footer_start = bytes.len().saturating_sub(4);
    let mut footer_cursor = footer_start;
    let meta_len = read_u32(&mut footer_cursor, bytes).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "front-coded restart footer missing",
        )
    })?;
    if meta_len == 0 {
        return Ok(None);
    }
    let meta_len = usize::try_from(meta_len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "front-coded restart size overflow",
        )
    })?;
    if bytes.len() < meta_len.saturating_add(FRONT_CODED_RESTART_FOOTER_LEN) {
        return Ok(None);
    }

    let magic_start =
        bytes.len().saturating_sub(FRONT_CODED_RESTART_FOOTER_LEN);
    if &bytes[magic_start..magic_start + FRONT_CODED_RESTART_MAGIC.len()]
        != FRONT_CODED_RESTART_MAGIC
    {
        return Ok(None);
    }

    let meta_start = magic_start - meta_len;
    let mut cursor = meta_start;
    let version = read_u16(&mut cursor, bytes).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "front-coded restart metadata missing version",
        )
    })?;
    if version != FRONT_CODED_RESTART_VERSION {
        return Ok(None);
    }

    let restart_interval = read_u16(&mut cursor, bytes).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "front-coded restart metadata missing interval",
        )
    })?;
    if restart_interval == 0 || restart_interval as usize > count {
        return Ok(None);
    }

    let count_points =
        usize::try_from(read_u32(&mut cursor, bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "front-coded restart metadata missing count",
            )
        })?)
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "front-coded restart count overflow",
            )
        })?;
    if count_points == 0 || bytes.get(cursor).is_none() {
        return Ok(None);
    }
    let restart_interval_usize = usize::from(restart_interval);
    let expected_points = count.div_ceil(restart_interval_usize.max(1));
    if count_points != expected_points {
        return Ok(None);
    }

    let mut points = Vec::with_capacity(count_points);
    for _ in 0..count_points {
        let entry_index = read_u32(&mut cursor, bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "front-coded restart entry missing index",
            )
        })?;
        let entry_offset = read_u32(&mut cursor, bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "front-coded restart entry missing offset",
            )
        })?;
        let key_len =
            usize::from(read_u16(&mut cursor, bytes).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "front-coded restart entry missing key length",
                )
            })?);
        let Some(key_bytes) = bytes.get(cursor..cursor + key_len) else {
            return Ok(None);
        };
        let key = key_bytes.to_vec();
        cursor += key_len;
        points.push(FrontCodedRestartPoint {
            entry_index,
            entry_offset,
            key,
        });
    }

    if points.first().is_none_or(|point| point.entry_index != 0) {
        return Ok(None);
    }
    for i in 0..points.len() {
        if points[i].entry_index as usize >= count {
            return Ok(None);
        }
        if points[i].entry_index % (restart_interval as u32) != 0 {
            return Ok(None);
        }
        if (i + 1) < points.len()
            && points[i].entry_offset >= points[i + 1].entry_offset
        {
            return Ok(None);
        }
    }

    let table = FrontCodedRestartTable {
        restart_interval,
        points,
    };
    let meta_len = cursor.saturating_sub(meta_start);
    Ok(Some((table, meta_len)))
}

fn find_with_restart_points(
    bytes: &[u8],
    target: &[u8],
    table: &FrontCodedRestartTable,
) -> io::Result<Option<u32>>
{
    let mut left = 0usize;
    let mut right = table.points.len();
    while left < right {
        let mid = (left + right) / 2;
        match table.points[mid].key.as_slice().cmp(target) {
            Ordering::Less | Ordering::Equal => left = mid + 1,
            Ordering::Greater => right = mid,
        }
    }
    let point_index = if left == 0 { 0 } else { left - 1 };
    let point = &table.points[point_index];

    let start_entry = point.entry_index as usize;
    let next_entry = if point_index + 1 < table.points.len() {
        table.points[point_index + 1].entry_index as usize
    } else {
        usize::MAX
    };
    let total_count = bytes.len();
    let mut cursor = usize::try_from(point.entry_offset).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "front-coded restart offset")
    })?;
    let mut prev = point.key.clone();
    let mut value = None;

    let mut current = start_entry;
    let mut cursor_local = cursor;
    let mut read_first = true;
    while cursor_local < total_count {
        if current
            >= start_entry.saturating_add(table.restart_interval as usize)
            || (next_entry != usize::MAX && current >= next_entry)
        {
            break;
        }

        let (key, next_value, next_offset) = decode_front_coded_entry(
            bytes,
            cursor_local,
            read_first,
            &mut prev,
        )?;
        cursor_local = next_offset;
        match key.as_slice().cmp(target) {
            Ordering::Equal => {
                value = Some(next_value);
                break;
            }
            Ordering::Greater => {
                return Ok(None);
            }
            Ordering::Less => {}
        }
        current = current.saturating_add(1);
        read_first = false;
    }

    Ok(value)
}

fn decode_front_coded_entry(
    bytes: &[u8],
    offset: usize,
    is_first: bool,
    prev_key: &mut Vec<u8>,
) -> io::Result<(Vec<u8>, u32, usize)>
{
    let mut cursor = offset;
    let key = if is_first {
        let key_len = read_u16(&mut cursor, bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "front-coded restart entry missing first key length",
            )
        })?;
        let key_len = usize::from(key_len);
        let key_bytes = bytes
            .get(cursor..cursor.saturating_add(key_len))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "front-coded restart entry missing first key bytes",
                )
            })?;
        cursor = cursor.saturating_add(key_len);
        let mut key = Vec::with_capacity(key_len);
        key.extend_from_slice(key_bytes);
        key
    } else {
        let prefix_len = read_u16(&mut cursor, bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "front-coded restart entry missing prefix length",
            )
        })?;
        let suffix_len = read_u16(&mut cursor, bytes).ok_or_else(|| {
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
            .get(cursor..cursor.saturating_add(suffix_len))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "front-coded restart entry missing suffix bytes",
                )
            })?;
        cursor = cursor.saturating_add(suffix_len);
        let mut key = prev_key[..prefix_len].to_vec();
        key.extend_from_slice(suffix);
        key
    };
    let value = read_u32(&mut cursor, bytes).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "front-coded entry missing value",
        )
    })?;
    *prev_key = key.clone();
    Ok((key, value, cursor))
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
        let force_full = interval
            .as_ref()
            .is_some_and(|interval| (entry_index as usize) % interval == 0);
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

    if let Some(interval) = interval {
        if !restart_points.is_empty() {
            if interval <= 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "front-coded restart interval must be >= 2",
                ));
            }

            let mut meta = Vec::new();
            write_u16(&mut meta, FRONT_CODED_RESTART_VERSION)?;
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
    if *offset + std::mem::size_of::<u16>() > bytes.len() {
        return None;
    }
    let mut value = [0u8; 2];
    value.copy_from_slice(&bytes[*offset..*offset + 2]);
    *offset += 2;
    Some(u16::from_le_bytes(value))
}

fn read_u32(offset: &mut usize, bytes: &[u8]) -> Option<u32>
{
    if *offset + std::mem::size_of::<u32>() > bytes.len() {
        return None;
    }
    let mut value = [0u8; 4];
    value.copy_from_slice(&bytes[*offset..*offset + 4]);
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
        let table =
            parse_front_coded_restart_table(&bytes, input.len()).unwrap();
        let Some((table, _)) = table else {
            panic!("expected restart table");
        };
        assert_eq!(table.points.len(), 2);
        assert_eq!(table.points[0].entry_index, 0);
        assert_eq!(table.points[1].entry_index, 2);
    }
}
