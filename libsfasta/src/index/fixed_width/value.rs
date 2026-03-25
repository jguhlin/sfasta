#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C, packed)]
pub struct OffsetOnly([u8; 8]);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C, packed)]
pub struct OffsetLen12([u8; 8]);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C, packed)]
pub struct OffsetLen24([u8; 12]);

/// Fixed-width values that can be serialized to a stable
/// little-endian byte layout.
pub trait FixedWidthValue:
    Copy + Clone + Default + Eq + std::fmt::Debug + 'static
{
    const BYTE_LEN: usize;

    fn write_to_le(self, out: &mut [u8]);

    fn read_from_le(bytes: &[u8]) -> Self;

    fn to_le_vec(self) -> Vec<u8>
    {
        let mut out = vec![0u8; Self::BYTE_LEN];
        self.write_to_le(&mut out);
        out
    }
}

impl OffsetOnly
{
    pub const BYTE_LEN: usize = 8;

    pub fn new(offset: u64) -> Self
    {
        Self(offset.to_le_bytes())
    }

    pub fn offset(&self) -> u64
    {
        self.to_le_bits()
    }

    #[allow(clippy::wrong_self_convention)]
    fn to_le_bits(&self) -> u64
    {
        u64::from_le_bytes(self.0)
    }
}

impl FixedWidthValue for OffsetOnly
{
    const BYTE_LEN: usize = 8;

    fn write_to_le(self, out: &mut [u8])
    {
        out[..8].copy_from_slice(&self.0);
    }

    fn read_from_le(bytes: &[u8]) -> Self
    {
        assert!(bytes.len() >= 8);
        let mut out = [0u8; 8];
        out.copy_from_slice(&bytes[..8]);
        Self(out)
    }
}

impl OffsetLen12
{
    pub const BYTE_LEN: usize = 8;
    pub const LEN_BITS: u64 = 12;
    pub const MAX_LEN: u16 = (1u16 << 12) - 1;
    pub const MAX_OFFSET: u64 = (1u64 << Self::OFFSET_BITS) - 1;
    pub const OFFSET_BITS: u64 = 52;

    pub fn new(offset: u64, len: u16) -> Self
    {
        assert!(
            offset <= Self::MAX_OFFSET,
            "offset overflows packed 52-bit field"
        );
        assert!(len <= Self::MAX_LEN, "len overflows packed 12-bit field");

        let packed = (offset << Self::LEN_BITS) | u64::from(len);
        Self(packed.to_le_bytes())
    }

    pub fn from_raw(raw: u64) -> Self
    {
        Self(raw.to_le_bytes())
    }

    pub fn to_raw(&self) -> u64
    {
        self.to_le_bits()
    }

    pub fn offset(&self) -> u64
    {
        self.to_le_bits() >> Self::LEN_BITS
    }

    pub fn len(&self) -> u16
    {
        let raw = self.to_le_bits();
        let len = raw & ((1u64 << Self::LEN_BITS) - 1);
        u16::try_from(len).expect("packed len should fit in u16")
    }

    pub fn is_empty(&self) -> bool
    {
        self.len() == 0
    }

    #[allow(clippy::wrong_self_convention)]
    fn to_le_bits(&self) -> u64
    {
        u64::from_le_bytes(self.0)
    }
}

impl FixedWidthValue for OffsetLen12
{
    const BYTE_LEN: usize = 8;

    fn write_to_le(self, out: &mut [u8])
    {
        out[..8].copy_from_slice(&self.0);
    }

    fn read_from_le(bytes: &[u8]) -> Self
    {
        assert!(bytes.len() >= 8);
        let mut out = [0u8; 8];
        out.copy_from_slice(&bytes[..8]);
        Self(out)
    }
}

impl OffsetLen24
{
    pub const BYTE_LEN: usize = 12;
    pub const OFFSET_BITS: u8 = 52;

    pub fn new(offset: u64, len: u32) -> Self
    {
        let mut out = [0u8; 12];
        out[..8].copy_from_slice(&offset.to_le_bytes());
        out[8..12].copy_from_slice(&len.to_le_bytes());
        Self(out)
    }

    pub fn offset(&self) -> u64
    {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&self.0[..8]);
        u64::from_le_bytes(bytes)
    }

    pub fn len(&self) -> u32
    {
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(&self.0[8..12]);
        u32::from_le_bytes(bytes)
    }

    pub fn is_empty(&self) -> bool
    {
        self.len() == 0
    }
}

impl FixedWidthValue for OffsetLen24
{
    const BYTE_LEN: usize = 12;

    fn write_to_le(self, out: &mut [u8])
    {
        out[..12].copy_from_slice(&self.0);
    }

    fn read_from_le(bytes: &[u8]) -> Self
    {
        assert!(bytes.len() >= 12);
        let mut out = [0u8; 12];
        out.copy_from_slice(&bytes[..12]);
        Self(out)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C, packed)]
pub struct BlockLocator([u8; 12]);

impl BlockLocator
{
    pub const BYTE_LEN: usize = 12;

    pub fn new(block: u32, start: u32, len: u32) -> Self
    {
        let combined = (u64::from(block) << 32) | u64::from(start);
        let mut out = [0u8; 12];
        out[..8].copy_from_slice(&combined.to_le_bytes());
        out[8..12].copy_from_slice(&len.to_le_bytes());
        Self(out)
    }

    pub fn block(self) -> u32
    {
        (u64::from_le_bytes(self.0[..8].try_into().unwrap()) >> 32) as u32
    }

    pub fn start(self) -> u32
    {
        (u64::from_le_bytes(self.0[..8].try_into().unwrap()) & 0xffff_ffff)
            as u32
    }

    pub fn len(self) -> u32
    {
        u32::from_le_bytes(self.0[8..12].try_into().unwrap())
    }

    pub fn is_empty(self) -> bool
    {
        self.len() == 0
    }
}

impl FixedWidthValue for BlockLocator
{
    const BYTE_LEN: usize = 12;

    fn write_to_le(self, out: &mut [u8])
    {
        out[..12].copy_from_slice(&self.0);
    }

    fn read_from_le(bytes: &[u8]) -> Self
    {
        assert!(bytes.len() >= 12);
        let mut out = [0u8; 12];
        out.copy_from_slice(&bytes[..12]);
        Self(out)
    }
}

#[cfg(test)]
mod tests
{
    use super::*;

    #[test]
    fn offset_only_round_trip()
    {
        let value = OffsetOnly::new(0x1234_5678_9abc_def0);
        let mut bytes = vec![0u8; OffsetOnly::BYTE_LEN];
        value.write_to_le(&mut bytes);
        let round_trip = OffsetOnly::read_from_le(&bytes);
        assert_eq!(value, round_trip);
        assert_eq!(value.offset(), 0x1234_5678_9abc_def0);
    }

    #[test]
    fn offset_len12_round_trip()
    {
        let value = OffsetLen12::new(0x0012_3456, 0xabc);
        let mut bytes = vec![0u8; OffsetLen12::BYTE_LEN];
        value.write_to_le(&mut bytes);
        let round_trip = OffsetLen12::read_from_le(&bytes);
        assert_eq!(value, round_trip);
        assert_eq!(value.offset(), 0x0012_3456);
        assert_eq!(value.len(), 0xabc);
        assert_eq!(value.to_raw(), round_trip.to_raw());
    }

    #[test]
    fn offset_len24_round_trip()
    {
        let value = OffsetLen24::new(0x1234_56ab_cdef_0000, 0x00ab_cdef);
        let mut bytes = vec![0u8; OffsetLen24::BYTE_LEN];
        value.write_to_le(&mut bytes);
        let round_trip = OffsetLen24::read_from_le(&bytes);
        assert_eq!(value, round_trip);
        assert_eq!(value.offset(), 0x1234_56ab_cdef_0000);
        assert_eq!(value.len(), 0x00ab_cdef);
    }

    #[test]
    #[should_panic(expected = "offset overflows packed 52-bit field")]
    fn offset_len12_rejects_offset_overflow()
    {
        let overflow_offset = OffsetLen12::MAX_OFFSET + 1;
        let _ = OffsetLen12::new(overflow_offset, 1);
    }

    #[test]
    #[should_panic(expected = "len overflows packed 12-bit field")]
    fn offset_len12_rejects_len_overflow()
    {
        let overflow_len = OffsetLen12::MAX_LEN + 1;
        let _ = OffsetLen12::new(0, overflow_len);
    }

    #[test]
    #[should_panic]
    fn fixed_width_read_panics_on_short_slice()
    {
        let bytes = vec![0u8; 4];
        let _ = OffsetLen24::read_from_le(&bytes);
    }

    #[test]
    fn block_locator_round_trip()
    {
        let locator = BlockLocator::new(0x1234_5678, 0x9abc_def0, 0x00ab_cdef);
        let mut bytes = vec![0u8; BlockLocator::BYTE_LEN];
        locator.write_to_le(&mut bytes);
        let round_trip = BlockLocator::read_from_le(&bytes);
        assert_eq!(locator, round_trip);
        assert_eq!(locator.block(), 0x1234_5678);
        assert_eq!(locator.start(), 0x9abc_def0);
        assert_eq!(locator.len(), 0x00ab_cdef);
    }

    #[test]
    fn block_locator_to_le_vec()
    {
        let locator = BlockLocator::new(1, 2, 3);
        let bytes = locator.to_le_vec();
        assert_eq!(bytes.len(), BlockLocator::BYTE_LEN);
        let round_trip = BlockLocator::read_from_le(&bytes);
        assert_eq!(locator, round_trip);
    }
}
