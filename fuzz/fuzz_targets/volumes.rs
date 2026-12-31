#![no_main]

use libfuzzer_sys::fuzz_target;
use smartzip_archive::volumes::{VolumeFamily, VolumeMember, VolumeSet};

fuzz_target!(|data: &[u8]| {
    let [start, length, parts @ ..] = data else {
        return;
    };
    // Expand a small concatenation byte-by-byte, independently of interval math.
    let mut reference = Vec::new();
    let mut members = Vec::new();
    for (i, &part) in parts.iter().take(16).enumerate() {
        let size = u64::from(part & 31);
        let path = format!("{}-{i}", part >> 5);
        reference.extend((0..size).map(|offset| (path.clone(), offset)));
        members.push(VolumeMember {
            path: path.into(),
            number: i as u32 + 1,
            size,
            modified_ns: None,
            identity: None,
        });
    }
    let Some(first) = members.first() else { return };
    let set = VolumeSet {
        family: VolumeFamily::ByteSplit,
        format: None,
        entrypoint: first.path.clone(),
        members,
        missing: vec![],
        unreadable: vec![],
        issues: vec![],
        ambiguous: false,
    };
    let start = usize::from(*start);
    let length = usize::from(*length);
    let expected = reference.get(start..start + length);
    let actual = set.observed_ranges(start as u64, length as u64);
    assert_eq!(actual.is_some(), expected.is_some());
    if let Some(ranges) = actual {
        let mut bytes = Vec::new();
        for range in ranges {
            assert!(range.length > 0 && range.length <= length as u64);
            for i in 0..range.length {
                bytes.push((range.volume.to_str().unwrap().to_owned(), range.offset + i));
            }
        }
        assert_eq!(Some(bytes.as_slice()), expected);
    }
});
