#![no_main]
use libfuzzer_sys::fuzz_target;
extern crate libsfasta;
use needletail::parse_fastx_reader;

fuzz_target!(|data: &[u8]| {
    let mut buf = std::io::BufReader::new(data);
    let Ok(mut reader) = parse_fastx_reader(&mut buf) else {
        return;
    };
    while let Some(record) = reader.next() {
        let _ = record;
    }
});
