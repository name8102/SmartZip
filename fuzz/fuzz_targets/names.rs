#![no_main]

use libfuzzer_sys::fuzz_target;
use smartzip_encoding::{decode_name, encode_name};

fuzz_target!(|data: &[u8]| {
    assert_eq!(
        decode_name(data, "UTF-8").as_deref(),
        std::str::from_utf8(data).ok()
    );
    for encoding in ["CP437", "latin1"] {
        let name = decode_name(data, encoding).unwrap();
        assert_eq!(encode_name(&name, encoding).unwrap(), data);
    }
});
