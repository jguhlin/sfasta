pub use crate::conversion::Converter; // generic_open_file,
pub use crate::{
    datatypes::{Sequence, compression_profile::*, simple::Metadata},
    formats::sfasta::{
        BlockStoreStats, IdIndexStats, SeqLocStoreStats, SeqMode, Sequences,
        OrdinalKmerGroupRequest, OrdinalSequenceSliceRequest,
        SequenceSliceRequest, Sfasta,
        SfastaFileStats, SfastaParser, SfastaSectionStats, inspect_sfasta_file,
    },
    libcompression::*,
};
