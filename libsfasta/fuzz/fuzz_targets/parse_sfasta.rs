#![no_main]
use libfuzzer_sys::fuzz_target;
extern crate libsfasta;

use libsfasta::prelude::*;

fuzz_target!(|data: &[u8]| {
    let x = data.to_vec();
    let buf = std::io::Cursor::new(x);
    let _ = SfastaParser::open_from_buffer(buf);
});
