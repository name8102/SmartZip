#![no_main]

use libfuzzer_sys::fuzz_target;
use smartzip_encoding::{
    Analysis, Extent, NameInput, NameTransform, Search, decode_as, decode_name, repair,
    repair_candidates,
};
use std::collections::HashSet;

fuzz_target!(|data: &[u8]| {
    let data = &data[..data.len().min(256)];
    let text = std::str::from_utf8(data);
    assert_eq!(decode_name(data, "UTF-8").as_deref(), text.ok());
    let prefix = match text {
        Ok(s) => Some(s),
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&data[..e.valid_up_to()]).ok(),
        _ => None,
    };
    assert_eq!(decode_as(data, "UTF-8", Extent::Prefix).as_deref(), prefix);
    let latin: String = data.iter().copied().map(char::from).collect();
    let original = text.unwrap_or(&latin);
    let choices = repair_candidates(original, Search::Explore);
    let mut seen = HashSet::new();
    for choice in &choices {
        assert!(seen.insert(&choice.name));
        for path in std::iter::once(&choice.transform).chain(&choice.aliases) {
            let NameTransform::Repair { from, to } = path else {
                panic!("unexpected direct decode")
            };
            assert_eq!(repair(&choice.name, to, from).as_deref(), Some(original));
        }
    }
    let rows: Vec<_> = data
        .split(|&b| b == 0)
        .take(8)
        .map(|raw| NameInput { raw, native: None })
        .collect();
    let native = NameInput {
        raw: data,
        native: Some(original),
    };
    let once = Analysis::paths(rows.iter().copied());
    let twice = Analysis::paths(rows.iter().chain(&rows).copied().chain([native]));
    assert_eq!(
        twice.decode(rows.len() * 2, native).as_deref(),
        Some(original)
    );
    for (i, &row) in rows.iter().enumerate() {
        assert_eq!(once.decode(i, row), twice.decode(i + rows.len(), row));
        assert_eq!(once.decisions[i].confidence, twice.decisions[i].confidence);
    }
});
