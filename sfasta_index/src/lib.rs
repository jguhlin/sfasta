pub mod build;
pub mod codec;
pub mod fixed_width;
pub mod paged_array;
pub mod search;
use bincode::Encode;

pub trait Key:
    'static
    + PartialOrd
    + PartialEq
    + Ord
    + Eq
    + std::fmt::Debug
    + Clone
    + Encode
    + Default
{
}

impl<T> Key for T where
    T: 'static
        + PartialOrd
        + PartialEq
        + Ord
        + Eq
        + std::fmt::Debug
        + Clone
        + Encode
        + Default
{
}

pub trait Value: 'static + std::fmt::Debug + Encode + Clone {}
impl<T> Value for T where T: 'static + std::fmt::Debug + Encode + Clone {}

pub use build::{
    BPlusPageMeta, BPlusTreeBuilder, BPlusTreeMeta, DuplicatePolicy,
};
pub use codec::{
    encode_front_coded_string_u32, encode_front_coded_string_u32_with_restart,
    find_front_coded_string_u32_value, FrontCodedStringU32PageDecoder,
};
pub use search::{SearchCursor, SearchFrame, SearchState};
