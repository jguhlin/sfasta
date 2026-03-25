use std::{any::Any, io::prelude::*};

use crate::libcompression::*;

// SuperTrait -- needed for pyO3
/// Object-safe trait alias for readers that support buffered seeking.
pub trait ReadAndSeek: Read + Seek + BufRead {}
impl<T: Read + Seek + BufRead> ReadAndSeek for T {}

/// Object-safe trait alias for seekable readers that can cross
/// threads.
pub trait ReadAndSeekAndSend: Read + Seek {}
impl<T: Read + Seek> ReadAndSeekAndSend for T {}

/// Object-safe trait alias for writable seekable sinks.
pub trait WriteAndSeek: Write + Seek {}
impl<T: Write + Seek + Any> WriteAndSeek for T {}

type SequenceParts = (
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
);

/// Internal object-safety shim used where `Any` is required.
pub trait T: Any {}
impl T for dyn WriteAndSeek {}

#[derive(PartialEq, Eq)]
/// Controls whether sequence consumers should optimize for linear or
/// random access patterns.
pub enum SeqMode
{
    Linear,
    Random,
}

#[derive(PartialEq, Eq, Debug, Clone)]
/// Structured header metadata used by a few high-level APIs.
pub struct Header
{
    /// Primary record identifier.
    pub id: Option<String>,
    /// Remaining defline text or user comment.
    pub comment: Option<String>,
    /// Optional citation text associated with the record.
    pub citation: Option<String>,
    /// Codec used when the header was serialized.
    pub compression_type: CompressionType,
}

#[derive(PartialEq, Eq, Clone, Debug, Default)]
/// In-memory sequence record returned by high-level read APIs.
pub struct Sequence
{
    /// Sequence bases.
    pub sequence: Option<Vec<u8>>,
    /// FASTQ quality values, if present.
    pub scores: Option<Vec<u8>>,
    /// Header/comment bytes, excluding the leading identifier token.
    pub header: Option<Vec<u8>>,
    /// Primary identifier bytes.
    pub id: Option<Vec<u8>>,
    /// Primarily used downstream, but when used for random access
    /// this is the offset from the start of the sequence
    pub offset: usize,
}

impl Sequence
{
    /// Splits the record into `(id, header, sequence, scores)`.
    pub fn into_parts(self) -> SequenceParts
    {
        (self.id, self.header, self.sequence, self.scores)
    }

    /// Builds a sequence record from its optional components.
    pub fn new(
        sequence: Option<Vec<u8>>,
        id: Option<Vec<u8>>,
        header: Option<Vec<u8>>,
        scores: Option<Vec<u8>>,
    ) -> Sequence
    {
        Sequence {
            sequence,
            header,
            id,
            scores,
            offset: 0,
        }
    }

    /// Returns the sequence length in bases.
    pub fn len(&self) -> usize
    {
        self.sequence.as_ref().unwrap().len()
    }

    /// Uppercases the sequence in place.
    pub fn make_uppercase(&mut self)
    {
        self.sequence.as_mut().unwrap().make_ascii_uppercase();
    }

    /// Lowercases the sequence in place.
    pub fn make_lowercase(&mut self)
    {
        self.sequence.as_mut().unwrap().make_ascii_lowercase();
    }

    /// Returns `true` when the sequence payload is empty.
    pub fn is_empty(&self) -> bool
    {
        self.sequence.as_ref().unwrap().is_empty()
    }
}

impl From<Vec<u8>> for Sequence
{
    fn from(seq: Vec<u8>) -> Sequence
    {
        Sequence {
            sequence: Some(seq),
            header: None,
            id: None,
            scores: None,
            offset: 0,
        }
    }
}

#[cfg(test)]
mod tests
{
    use super::*;

    #[test]
    fn test_sequence()
    {
        let seq = Sequence::from(vec![b'A', b'C', b'G', b'T']);
        assert_eq!(
            seq.sequence.as_ref().unwrap(),
            &vec![b'A', b'C', b'G', b'T']
        );
        assert_eq!(seq.len(), 4);
        assert_eq!(seq.is_empty(), false);

        // Test into_parts
        let (id, header, sequence, scores) = seq.into_parts();
        assert_eq!(id, None);
        assert_eq!(header, None);
        assert_eq!(sequence, Some(vec![b'A', b'C', b'G', b'T']));
        assert_eq!(scores, None);

        // Fuller test
        let seq = Sequence::new(
            Some(vec![b'A', b'C', b'G', b'T']),
            Some(vec![b'1', b'2', b'3']),
            Some(vec![b'4', b'5', b'6']),
            Some(vec![b'7', b'8', b'9']),
        );

        assert_eq!(
            seq.sequence.as_ref().unwrap(),
            &vec![b'A', b'C', b'G', b'T']
        );
        assert_eq!(seq.id.as_ref().unwrap(), &vec![b'1', b'2', b'3']);
        assert_eq!(seq.header.as_ref().unwrap(), &vec![b'4', b'5', b'6']);
        assert_eq!(seq.scores.as_ref().unwrap(), &vec![b'7', b'8', b'9']);

        // Test into_parts
        let (id, header, sequence, scores) = seq.into_parts();
        assert_eq!(id, Some(vec![b'1', b'2', b'3']));
        assert_eq!(header, Some(vec![b'4', b'5', b'6']));
        assert_eq!(sequence, Some(vec![b'A', b'C', b'G', b'T']));
        assert_eq!(scores, Some(vec![b'7', b'8', b'9']));

        // Test make_uppercase and make_lowercase
        let mut seq = Sequence::from(vec![b'a', b'c', b'g', b't']);
        seq.make_uppercase();
        assert_eq!(
            seq.sequence.as_ref().unwrap(),
            &vec![b'A', b'C', b'G', b'T']
        );
        seq.make_lowercase();
        assert_eq!(
            seq.sequence.as_ref().unwrap(),
            &vec![b'a', b'c', b'g', b't']
        );

        // Test is_empty
        let seq = Sequence::from(vec![]);
        assert_eq!(seq.is_empty(), true);

        let seq = Sequence::from(vec![b'A']);
        assert_eq!(seq.is_empty(), false);

        // Test len
        let seq = Sequence::from(vec![b'A', b'C', b'G', b'T']);
        assert_eq!(seq.len(), 4);
    }
}
