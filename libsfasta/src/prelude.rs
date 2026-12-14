//! Commonly used `libsfasta` imports for applications and bindings.

pub use crate::conversion::Converter; // generic_open_file,
pub use crate::{
    datatypes::{Sequence, compression_profile::*, simple::Metadata},
    formats::sfasta::{
        BlockStoreStats, Dna5WindowBatch, IdIndexStats,
        OrdinalKmerGroupRequest, OrdinalLength, OrdinalSequenceSliceRequest,
        PackedDnaWindowBatch, PhysicalDna5WindowBatch,
        PhysicalFixedWindowBatch, PhysicalPackedDnaWindowBatch,
        SeqLocStoreStats, SeqMode, SequenceSliceRequest, Sequences, Sfasta,
        SfastaFileStats, SfastaParser, SfastaReadSession, SfastaSectionStats,
        inspect_sfasta_file, inspect_sfasta_file_exact,
    },
    libcompression::*,
    record_group::FixedWindowBatch,
};
