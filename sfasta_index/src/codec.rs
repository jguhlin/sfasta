use std::io::{self};

const MAX_PREFIX_LEN: usize = u16::MAX as usize;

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

pub fn encode_front_coded_string_u32<I, K>(entries: I) -> io::Result<Vec<u8>>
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
    let mut prev: Vec<u8> = Vec::new();

    for (key_bytes, value) in pairs {
        if first {
            let len = u16::try_from(key_bytes.len()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "front-coded key too long",
                )
            })?;
            write_u16(&mut out, len)?;
            out.extend_from_slice(&key_bytes);
            first = false;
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
}
