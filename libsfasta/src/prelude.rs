//! Commonly used `libsfasta` imports for applications and bindings.

pub use crate::conversion::Converter; // generic_open_file,
pub use crate::{
    datatypes::{Sequence, compression_profile::*, simple::Metadata},
    formats::sfasta::{
        BlockStoreStats, IdIndexStats, OrdinalKmerGroupRequest, OrdinalLength,
        OrdinalSequenceSliceRequest, SeqLocStoreStats, SeqMode,
        SequenceSliceRequest, Sequences, Sfasta, SfastaFileStats, SfastaParser,
        SfastaSectionStats, inspect_sfasta_file,
    },
    libcompression::*,
};
