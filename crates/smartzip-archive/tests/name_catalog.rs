//! Real metadata, content reads and output paths must agree by original index.
use smartzip_archive::{
    session::{ArchiveSession, OpenOptions},
    write::{self, WriteRequest},
    zip_names::NameCatalog,
};
use smartzip_core::NameRules;
use smartzip_core::{ArchiveFormat, ArchiveInput};
use smartzip_encoding::{decode_name, encode_name, NameTransform};
use std::{
    fs,
    io::{Cursor, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

fn token() -> CancellationToken {
    CancellationToken::new()
}
const LEGACY: &[(&str, &str)] = &[
    ("GB18030", "项目文件/使用手册.txt"),
    ("Big5", "測試文件資料夾/常見問題.txt"),
    ("Shift_JIS", "日本語のテストファイル.txt"),
    ("EUC-KR", "자료실/한글파일이름.txt"),
    ("UTF-8", "新しい🌏.txt"),
];
const RECOVERED: &str = "Résumé été.txt";
fn raw_zip() -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let mut replacements = Vec::new();
    for (i, (label, name)) in LEGACY.iter().enumerate() {
        let raw = encode_name(name, label).unwrap();
        let tag = String::from_utf8(vec![b'A' + i as u8; raw.len()]).unwrap();
        writer
            .start_file(
                &tag,
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
        writer.write_all(&[i as u8]).unwrap();
        replacements.push((tag, raw));
    }
    let wrong = decode_name(RECOVERED.as_bytes(), "CP437").unwrap();
    writer
        .start_file(&wrong, SimpleFileOptions::default())
        .unwrap();
    writer.write_all(b"editor").unwrap();
    writer
        .start_file("说明🌏.txt", SimpleFileOptions::default())
        .unwrap();
    writer.write_all(b"unicode").unwrap();
    let mut bytes = writer.finish().unwrap().into_inner();
    for (tag, raw) in replacements {
        let positions: Vec<_> = bytes
            .windows(raw.len())
            .enumerate()
            .filter_map(|(i, v)| (v == tag.as_bytes()).then_some(i))
            .collect();
        assert_eq!(positions.len(), 2);
        for offset in positions {
            bytes[offset..offset + raw.len()].copy_from_slice(&raw);
        }
    }
    bytes
}
fn input(path: &Path) -> ArchiveInput {
    ArchiveInput {
        path: path.into(),
        offset: 0,
        length: None,
        volumes: Default::default(),
    }
}
fn repair() -> NameRules {
    let mut rules = NameRules::default();
    rules.overrides.insert(
        5,
        NameTransform::Repair {
            from: "CP437".into(),
            to: "UTF-8".into(),
        },
    );
    rules
}

#[test]
fn representative_samples_and_one_bad_candidate_do_not_erase_valid_previews() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("mixed.zip");
    fs::write(&path, raw_zip()).unwrap();
    let catalog = NameCatalog::open(&input(&path)).unwrap();
    assert_eq!(catalog.len(), 7);
    assert_eq!(catalog.analysis().counts.len(), 5);
    for (i, &(label, name)) in LEGACY.iter().enumerate() {
        assert_eq!(catalog.automatic(i as u32).unwrap(), name);
        assert_eq!(
            catalog.raw(i as u32).unwrap(),
            encode_name(name, label).unwrap()
        );
    }
    let samples = catalog.representative(6);
    assert_eq!(samples[0], 5);
    assert!(samples.len() <= 6);
    let preview = catalog
        .preview(
            5,
            &NameRules::default(),
            smartzip_encoding::Search::Suggested,
        )
        .unwrap();
    assert!(preview.repairs.iter().any(|r| r.name == RECOVERED));
    let mut rules = repair();
    rules.default = Some("UTF-8".into());
    assert!(catalog
        .preview(0, &rules, smartzip_encoding::Search::Suggested)
        .unwrap()
        .selected
        .is_none());
    assert_eq!(
        catalog
            .preview(5, &rules, smartzip_encoding::Search::Suggested)
            .unwrap()
            .selected
            .unwrap(),
        RECOVERED
    );
    assert_eq!(catalog.name(6, &rules).unwrap(), "说明🌏.txt");
    rules.overrides.insert(
        0,
        NameTransform::Decode {
            encoding: "GBK".into(),
        },
    );
    assert_eq!(catalog.name(0, &rules).unwrap(), LEGACY[0].1);
    assert!(catalog.names(&rules).is_err());
    rules.default = None;
    rules.overrides.insert(
        99,
        NameTransform::Decode {
            encoding: "UTF-8".into(),
        },
    );
    assert!(catalog.names(&rules).is_err());
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn corrections_apply_to_views_previews_staging_and_real_publication_including_embedded() {
    let d = tempfile::tempdir().unwrap();
    for offset in [0usize, 129] {
        let path = d.path().join(format!("fixture-{offset}.zip"));
        let bytes = raw_zip();
        let mut carrier = vec![41u8; offset];
        carrier.extend_from_slice(&bytes);
        if offset != 0 {
            carrier.extend_from_slice(b"other opaque data")
        }
        fs::write(&path, carrier).unwrap();
        let mut src = input(&path);
        src.offset = offset as u64;
        if offset != 0 {
            src.length = Some(bytes.len() as u64);
        }
        let mut options = OpenOptions::new(src);
        options.format = Some(ArchiveFormat::Zip);
        let session = ArchiveSession::open(options, token()).await.unwrap();
        let catalog = session.name_catalog().unwrap();
        let raw = session.listing().entries[5].path.clone();
        let expected = catalog.names(&repair()).unwrap();
        let corrected = session.with_name_rules(repair()).unwrap();
        assert!(Arc::ptr_eq(&catalog, &corrected.name_catalog().unwrap()));
        assert!(std::ptr::eq(
            &session.listing().entries[0],
            &corrected.listing().entries[0]
        ));
        let reverted = corrected.with_name_rules(NameRules::default()).unwrap();
        assert!(std::ptr::eq(
            &session.listing().entries[5],
            &reverted.listing().entries[5]
        ));
        assert_eq!(session.listing().entries[5].path, raw);
        assert_ne!(raw, Path::new(RECOVERED));
        assert_eq!(corrected.name_rules(), repair());
        assert_eq!(
            session.reference(5).unwrap(),
            corrected.reference(5).unwrap()
        );
        for (i, name) in expected.iter().enumerate() {
            assert_eq!(corrected.listing().entries[i].path, PathBuf::from(name));
        }
        assert_eq!(
            corrected.read_complete(5, 32, token()).await.unwrap(),
            b"editor"
        );
        assert_eq!(
            corrected.read_range(2, 0, 1, token()).await.unwrap().bytes,
            [2]
        );
        let selection: Vec<_> = (0..7).collect();
        let batch = corrected
            .stage(&selection, Some(d.path()), token())
            .await
            .unwrap();
        let output = d.path().join(format!("result-{offset}"));
        batch.publish(&output, &token()).unwrap();
        for (i, name) in expected.iter().take(5).enumerate() {
            assert_eq!(fs::read(output.join(name)).unwrap(), vec![i as u8]);
        }
        assert_eq!(fs::read(output.join(RECOVERED)).unwrap(), b"editor");
        assert_eq!(fs::read(output.join("说明🌏.txt")).unwrap(), b"unicode");
        if offset != 0 {
            assert!(corrected.write_source().is_err());
            continue;
        }
        let source = corrected.write_source().unwrap();
        assert_eq!(source.name_rules, repair());
        let manifest = write::inspect(source.clone(), token()).await.unwrap();
        assert_eq!(manifest.members[5].name, RECOVERED);
        let archive = d.path().join("saved.zip");
        write::execute(
            WriteRequest {
                source: Some(source),
                output: archive.clone(),
                ..Default::default()
            },
            token(),
            |_| {},
        )
        .await
        .unwrap();
        let mut independent = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
        for (i, n) in expected.iter().enumerate() {
            assert_eq!(
                independent.by_index(i).unwrap().name().unwrap().as_ref(),
                n.as_str()
            );
        }
    }
}
