// #![feature(byte_slice_trim_ascii)]

//! Core Rust library for reading, writing, and querying `.sfasta`
//! files.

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
