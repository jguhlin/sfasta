use std::io;

pub(super) fn unsupported_error() -> io::Error
{
    io::Error::new(
        io::ErrorKind::Unsupported,
        "rANS compression requires a Unix build with the rans feature",
    )
}

#[cfg(all(unix, feature = "rans"))]
pub(super) fn compress(input: &[u8]) -> io::Result<Vec<u8>>
{
    if input.is_empty() {
        return Ok(vec![0x20, 0]);
    }
    let mut compressed = htscodecs_wrapper::rans_compress(
        input,
        htscodecs_wrapper::RANSFlags::first_order(),
    )
    .map_err(io::Error::other)?;
    // The wrapper reserves the worst case, including a full coding table,
    // even for tiny payloads. Keep only the encoded bytes in each group.
    compressed.shrink_to_fit();
    Ok(compressed)
}

#[cfg(all(unix, feature = "rans"))]
pub(super) fn decompress(input: &[u8], maximum: usize) -> io::Result<Vec<u8>>
{
    let invalid_frame = || {
        io::Error::new(io::ErrorKind::InvalidData, "invalid rANS 4x16 frame")
    };
    let (&flags, encoded) = input.split_first().ok_or_else(invalid_frame)?;
    // Nx16 flags other than ORDER and CAT are outside this codec.
    if flags & !0x21 != 0 {
        return Err(invalid_frame());
    }
    let (size, prefix_len) = read_size(encoded).ok_or_else(invalid_frame)?;
    if size > maximum {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "rANS block exceeds its expected decoded length",
        ));
    }
    if flags & 0x20 != 0 {
        let payload = &encoded[prefix_len..];
        return if payload.len() == size {
            Ok(payload.to_vec())
        } else {
            Err(invalid_frame())
        };
    }
    if size == 0 || encoded.len() == prefix_len {
        return Err(invalid_frame());
    }

    // Always pass the validated output size so the native decoder writes
    // into a Rust-owned, bounded buffer.
    let decoded = htscodecs_wrapper::rans_decompress(input, Some(size))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if decoded.len() != size {
        return Err(invalid_frame());
    }
    Ok(decoded)
}

#[cfg(all(unix, feature = "rans"))]
fn read_size(input: &[u8]) -> Option<(usize, usize)>
{
    let mut size = 0u32;
    for (index, &byte) in input.iter().take(5).enumerate() {
        size = size.checked_mul(128)?.checked_add(u32::from(byte & 0x7f))?;
        if byte & 0x80 == 0 {
            return Some((size as usize, index + 1));
        }
    }
    None
}

#[cfg(not(all(unix, feature = "rans")))]
pub(super) fn compress(_input: &[u8]) -> io::Result<Vec<u8>>
{
    Err(unsupported_error())
}

#[cfg(not(all(unix, feature = "rans")))]
pub(super) fn decompress(_input: &[u8], _maximum: usize)
-> io::Result<Vec<u8>>
{
    Err(unsupported_error())
}

#[cfg(all(test, unix, feature = "rans"))]
mod tests
{
    use super::*;

    #[test]
    fn roundtrip_empty_raw_and_coded_frames()
    {
        let coded = b"!!##ABBCDDEIIIII".repeat(512);
        for input in [b"".as_slice(), b"AB", coded.as_slice()] {
            let payload = compress(input).unwrap();
            assert_eq!(decompress(&payload, input.len()).unwrap(), input);
            if !input.is_empty() {
                assert!(decompress(&payload, input.len() - 1).is_err());
            }
        }
    }

    #[test]
    fn rejects_unsupported_flags_and_invalid_sizes()
    {
        for frame in [
            &[][..],
            &[0x08, 0x01, 1],
            &[0x10, 0x01, 1],
            &[0x01, 0x80],
            &[0x01, 0x90, 0x80, 0x80, 0x80, 0],
            &[0x20, 0x02, 1],
            &[0x21, 0x01, 1, 2],
            &[0x01, 0x01],
        ] {
            assert!(decompress(frame, 1024).is_err(), "{frame:?}");
        }
    }
}
