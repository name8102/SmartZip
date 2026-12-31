use super::*;
use rstest::rstest;

fn raw(bytes: &[u8]) -> NameInput<'_> {
    NameInput {
        raw: bytes,
        native: None,
    }
}

#[test]
fn siblings_resolve_a_utf8_collision_but_never_override_a_declaration() {
    let names = [
        "目录/图片.jpg",
        "目录/说明文档.txt",
        "目录/简体中文测试文件.txt",
        "目录/游戏说明.txt",
        "目录/",
    ];
    let bytes = names.map(|s| encode_name(s, "GB18030").unwrap());
    let mut rows = bytes.iter().map(|b| raw(b)).collect::<Vec<_>>();
    let marked = std::str::from_utf8(&bytes[0]).unwrap();
    rows.push(NameInput {
        raw: &bytes[0],
        native: Some(marked),
    });
    let mixed = [bytes[4].as_slice(), "正常な名前📷".as_bytes()].concat();
    rows.push(raw(&mixed));
    let analysis = Analysis::paths(rows.clone());
    for (i, name) in names.iter().enumerate() {
        assert_eq!(
            analysis.decode(i, rows[i]).as_deref(),
            Some(*name),
            "{i} {:?}",
            analysis.decisions
        );
    }
    assert_eq!(analysis.decode(5, rows[5]).as_deref(), Some(marked));
    assert_eq!(
        analysis.decode(6, rows[6]).as_deref(),
        Some("目录/正常な名前📷")
    );
    assert!(analysis.has_mixed_paths());
    // Repeating one conflicting row is not independent evidence.
    let pair = [raw(&bytes[0]), raw(&bytes[1])];
    let copies = std::iter::once(pair[0]).chain(std::iter::repeat_n(pair[1], 256));
    assert_eq!(
        Analysis::paths(copies).decode(0, pair[0]),
        Analysis::paths(pair).decode(0, pair[0])
    );
}

#[rstest]
#[case("GB18030", "第一话/封面图片01.jpg")]
#[case("Shift_JIS", "コミック表紙/ページ01.jpg")]
#[case("Big5", "繁體漫畫/第01話.jpg")]
#[case("EUC-KR", "한글파일이름.txt/보고서.hwp")]
#[case("CP437", "café/01.jpg")]
#[case("UTF-8", "中文测试/01.jpg")]
fn strict_top_result(#[case] codec: &str, #[case] name: &str) {
    let raw = encode_name(name, codec).unwrap();
    let d = detect(&raw);
    assert_eq!(
        decode_name(&raw, d.encoding).as_deref(),
        Some(name),
        "{d:?}"
    );
}

#[test]
fn complete_and_clipped_inputs_are_distinct() {
    for codec in ["UTF-8", "Shift_JIS", "GB18030", "Big5"] {
        let bytes = encode_name("a中文", codec).unwrap();
        let prefix = &bytes[..bytes.len() - 1];
        assert!(decode_as(prefix, codec, Extent::Complete).is_none());
        assert_eq!(
            decode_as(prefix, codec, Extent::Prefix).as_deref(),
            Some("a中")
        );
    }
    assert!(decode_as(b"abc\xffx", "UTF-8", Extent::Prefix).is_none());
    assert!(decode_document(b"\xef\xbb\xbf\xff", Extent::Complete, &["latin1"]).is_none());
}

#[test]
fn suggestions_require_evidence_and_exploration_preserves_explanations() {
    for valid in [
        "Résumé été",
        "我们的相册",
        "ﾊﾝｶｸｶﾅ",
        "ｵｰﾌﾟﾆﾝｸﾞ",
        "문서",
        "美食.png",
        "Café",
        "正常标题",
        "ｽﾀｰﾄ!",
    ] {
        assert_eq!(diagnose(valid), Damage::None, "{valid}");
        assert!(repair_candidates(valid, Search::Suggested).is_empty());
    }
    for (text, to, from) in [
        ("中文测试 游戏开始", "GB18030", "Shift_JIS"),
        ("中文", "UTF-8", "windows-1252"),
        ("Résumé été", "UTF-8", "CP437"),
    ] {
        let wrong = decode_name(&encode_name(text, to).unwrap(), from).unwrap();
        assert_eq!(diagnose(&wrong), Damage::Suspected, "{wrong}");
        let choices = repair_candidates(&wrong, Search::Suggested);
        assert_eq!(choices.len(), 1, "{wrong}: {choices:?}");
        assert_eq!(choices[0].name, text);
    }
    let bad = decode_name("café".as_bytes(), "latin1").unwrap();
    let choices = repair_candidates(&bad, Search::Explore);
    let restored = choices.iter().find(|v| v.name == "café").unwrap();
    assert!(!restored.aliases.is_empty());
    for choice in choices {
        for step in std::iter::once(choice.transform).chain(choice.aliases) {
            let NameTransform::Repair { from, to } = step else {
                panic!()
            };
            assert_eq!(repair(&bad, &from, &to).as_ref(), Some(&choice.name));
            assert_eq!(repair(&choice.name, &to, &from).as_ref(), Some(&bad));
        }
    }
    assert_eq!(diagnose("bad�"), Damage::Lossy);
    assert!(repair_candidates("bad�", Search::Explore).is_empty());
}

#[test]
fn document_code_pages_keep_the_editor_and_title_in_agreement() {
    for (name, encoding) in [
        ("星空", "GB18030"),
        ("森の冒険", "Shift_JIS"),
        ("繁體中文版", "Big5"),
        ("中文测试 游戏开始", "GB18030"),
        ("ﾊﾝｶｸｶﾅ", "Shift_JIS"),
    ] {
        for s in [name.to_owned(), format!("[Game]\r\nTitle={name}\r\n")] {
            let raw = encode_name(&s, encoding).unwrap();
            let result =
                decode_document(&raw, Extent::Complete, &["Shift_JIS", "GB18030", "Big5"]).unwrap();
            assert_eq!(result.text, s, "{result:?}");
        }
    }
}

#[test]
fn document_marks_and_escape_sequences_are_not_filename_evidence() {
    for (encoding, data) in [
        ("UTF-32LE", [0xff, 0xfe, 0, 0, 0x00, 0xf6, 0x01, 0]),
        ("UTF-32BE", [0, 0, 0xfe, 0xff, 0, 0x01, 0xf6, 0x00]),
    ] {
        let probe = probe_document(&data, Extent::Complete);
        assert_eq!((probe.encoding, probe.bom_bytes), (encoding, 4));
        assert_eq!(
            decode_document(&data, Extent::Complete, &[]).unwrap().text,
            "😀"
        );
        assert_eq!(
            decode_document(&data[..7], Extent::Prefix, &[])
                .unwrap()
                .text,
            ""
        );
        assert!(decode_document(&data[..7], Extent::Complete, &["latin1"]).is_none());
    }
    assert!(decode_as(&[0, 0, 0xd8, 0], "UTF-32BE", Extent::Complete).is_none());
    let raw = b"\x1b$BF|K\\8l\x1b(B";
    assert_eq!(
        probe_document(raw, Extent::Complete).encoding,
        "ISO-2022-JP"
    );
    assert_eq!(
        decode_document(raw, Extent::Complete, &["ISO-2022-JP"])
            .unwrap()
            .text,
        "日本語"
    );
    assert_eq!(detect(raw).encoding, "UTF-8");
    assert_eq!(
        probe_document("价格".as_bytes().split_last().unwrap().1, Extent::Prefix).encoding,
        "UTF-8"
    );
}
