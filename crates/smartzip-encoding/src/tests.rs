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

#[test]
fn cp437_matches_python_standard_codec_in_both_directions() {
    // Independent oracle: [ord(c) for c in bytes(range(256)).decode("cp437")].
    let points: [u16; 256] = [
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
        25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47,
        48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70,
        71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93,
        94, 95, 96, 97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112,
        113, 114, 115, 116, 117, 118, 119, 120, 121, 122, 123, 124, 125, 126, 127, 199, 252, 233,
        226, 228, 224, 229, 231, 234, 235, 232, 239, 238, 236, 196, 197, 201, 230, 198, 244, 246,
        242, 251, 249, 255, 214, 220, 162, 163, 165, 8359, 402, 225, 237, 243, 250, 241, 209, 170,
        186, 191, 8976, 172, 189, 188, 161, 171, 187, 9617, 9618, 9619, 9474, 9508, 9569, 9570,
        9558, 9557, 9571, 9553, 9559, 9565, 9564, 9563, 9488, 9492, 9524, 9516, 9500, 9472, 9532,
        9566, 9567, 9562, 9556, 9577, 9574, 9568, 9552, 9580, 9575, 9576, 9572, 9573, 9561, 9560,
        9554, 9555, 9579, 9578, 9496, 9484, 9608, 9604, 9612, 9616, 9600, 945, 223, 915, 960, 931,
        963, 181, 964, 934, 920, 937, 948, 8734, 966, 949, 8745, 8801, 177, 8805, 8804, 8992, 8993,
        247, 8776, 176, 8729, 183, 8730, 8319, 178, 9632, 160,
    ];
    let expected = String::from_utf16(&points).unwrap();
    let bytes = (0..=255u8).collect::<Vec<_>>();
    assert_eq!(decode_name(&bytes, "cp437").unwrap(), expected);
    assert_eq!(encode_name(&expected, "ibm437").unwrap(), bytes);
}

#[test]
fn reject_lossy_or_unsupported_repairs() {
    for (name, from) in [
        ("失�", "UTF-8"),
        ("¥", "Shift_JIS"),
        ("中文", "latin1"),
        ("ok", "nonsense"),
    ] {
        assert!(repair(name, from, "UTF-8").is_none());
    }
}

#[test]
fn ambiguous_ancestor_needs_independent_branches_and_preserves_a_utf8_suffix() {
    let bytes = [
        "目录/2024/图片.jpg",
        "目录/相册/游戏说明.txt",
        "目录/相册/简体中文说明.txt",
        "目录/资料/中文测试文件.txt",
    ]
    .map(|name| encode_name(name, "GB18030").unwrap());
    let suffix = [
        encode_name("目录/", "GB18030").unwrap(),
        "2025/春🎁.txt".as_bytes().to_vec(),
    ]
    .concat();
    let marked = std::str::from_utf8(&bytes[0]).unwrap();
    let mut rows = bytes.iter().map(|b| raw(b)).collect::<Vec<_>>();
    let same_branch = Analysis::paths(rows[..3].iter().copied());
    assert_eq!(same_branch.decode(0, rows[0]).as_deref(), Some(marked));
    rows.push(raw(&suffix));
    rows.push(NameInput {
        raw: &bytes[0],
        native: Some(marked),
    });
    let paths = Analysis::paths(rows.iter().copied());
    assert_eq!(
        paths.decode(0, rows[0]).as_deref(),
        Some("目录/2024/图片.jpg"),
        "{:?}",
        paths.decisions
    );
    assert_eq!(
        paths.decode(4, rows[4]).as_deref(),
        Some("目录/2025/春🎁.txt")
    );
    assert_eq!(paths.decode(5, rows[5]).as_deref(), Some(marked));
    let fields = Analysis::fields(rows.iter().copied());
    assert_eq!(fields.decode(0, rows[0]).as_deref(), Some(marked));
}

#[test]
fn profile_ranking_agrees_with_explicit_previews_without_promoting_weak_guesses() {
    let mut overrides = 0;
    for codec in ["GB18030", "Big5", "Shift_JIS", "EUC-JP", "EUC-KR", "UTF-8"] {
        for pair in [
            "文件",
            "保存",
            "設定",
            "资料",
            "文件夹",
            "音声",
            "인쇄",
            "정보",
            "東京",
            "設定画面",
        ] {
            let Some(bytes) = encode_name(pair, codec) else {
                continue;
            };
            let (decision, profile) = detect_with_profile(&bytes);
            let (_, preview) = decode_candidates(&bytes, decision);
            assert_eq!(
                profile.map(|p| (p.score, p.margin)),
                preview.map(|p| (p.score, p.margin))
            );
            if decision.evidence == Evidence::CharacterProfile {
                overrides += 1;
                assert!(decision.confidence < 0.7);
                assert_eq!(decision.encoding, profile.unwrap().encoding);
            }
            if codec == "UTF-8" {
                assert!(profile.is_none());
            }
        }
    }
    assert!(overrides > 0);
}
