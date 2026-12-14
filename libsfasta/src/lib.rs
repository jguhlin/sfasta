// #![feature(byte_slice_trim_ascii)]

//! Core Rust library for reading, writing, and querying `.sfasta`
//! files.
//!
//! Use [`prelude::SfastaParser`] to open an archive. ID and ordinal queries
//! accept zero-based, half-open sequence coordinates. With the two-record
//! `example.sfasta` from the [file format specification], both calls below
//! return the same four bases.
//!
//! ```no_run
//! use libsfasta::prelude::{SequenceSliceRequest, SfastaParser};
//!
//! let mut archive = SfastaParser::open("example.sfasta")?;
//! let requests = [SequenceSliceRequest { id: "beta", start: 1, end: 5 }];
//! let by_id = archive.get_sequence_slices_by_ids(&requests)?;
//! let by_ordinal = archive.get_sequence_window_by_ordinal(1, 1, 5)?;
//! assert_eq!(by_id[0].as_deref(), Some(&b"Nuac"[..]));
//! assert_eq!(by_id[0], by_ordinal);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! [file format specification]: https://jguhlin.github.io/sfasta/book/file_format.html#reading-a-subsequence

pub mod conversion;
pub mod datastructures;
pub mod datatypes;
mod formats;
pub mod index;
pub mod io;
pub mod libcompression;
pub mod record_group;
pub mod utils;

pub mod prelude;

pub use crate::{datatypes::structs::*, io::*, utils::*};
