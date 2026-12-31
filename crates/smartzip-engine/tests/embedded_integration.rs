//! Independent carrier boundaries and actual publication through the native worker.
use async_trait::async_trait;
use smartzip_archive::BackendRouter;
use smartzip_core::{
    ArchiveFormat, DetectionAction, DetectionDecision, DetectionKind, EmbeddedScanMode,
    EncodingMode,
};
use smartzip_db::{password::PasswordRepository, SmartZipDb};
use smartzip_engine::{
    detect::{classify_by_header, detect_archive_header, detect_non_archive_header},
    embedded::select_embedded_action,
    EmbeddedSelectionChoice, ExtractInteraction, ExtractWorkflowRequest, ExtractWorkflowResult,
    InteractiveEmbeddedPrompter, SmartZipEngine,
};
use smartzip_passwords::PasswordService;
use smartzip_scanner::{EmbeddedScanner, ScannerConfig};
use std::{
    fs,
    io::{Cursor, Write},
    path::Path,
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for &(name, content) in entries {
        writer
            .start_file(
                name,
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
        writer.write_all(content).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

async fn extract(
    path: &Path,
    output: &Path,
    mode: EmbeddedScanMode,
    prompt: Option<&dyn InteractiveEmbeddedPrompter>,
) -> ExtractWorkflowResult {
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    SmartZipEngine::default()
        .with_manifest(true)
        .extract(
            &BackendRouter::from_config(&Default::default()).unwrap(),
            &service,
            ExtractWorkflowRequest {
                inputs: vec![path.to_owned()],
                output_dir: output.to_owned(),
                recursion_limit: Some(2),
                encoding_mode: EncodingMode::Auto,
                scanner: Default::default(),
                password_candidates: Default::default(),
                layout_policy: Default::default(),
                single_root_name_policy: Default::default(),
                embedded_scan_mode: mode,
                force: false,
                limits: Default::default(),
            },
            ExtractInteraction {
                embedded: prompt,
                ..Default::default()
            },
            Default::default(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn jpeg_suffix_prefix_and_small_payload_are_not_extraction_gates() {
    let archive = zip(&[("hello.txt", b"verified")]);
    let prefix = [0xff, 0xd8, 0xff, 0xe0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    for (name, mut bytes, ordinary) in [
        ("direct.jpg", vec![], false),
        ("carrier.jpg", prefix.to_vec(), true),
        ("small.bin", vec![0x42; 1 << 20], false),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let offset = bytes.len() as u64;
        bytes.extend_from_slice(&archive);
        let path = tmp.path().join(name);
        fs::write(&path, &bytes).unwrap();
        let header = detect_archive_header(&bytes);
        assert_eq!(detect_non_archive_header(&bytes), ordinary);
        assert_eq!(
            classify_by_header(header.map(|(format, _)| format), ordinary, false),
            if offset == 0 {
                DetectionKind::DirectArchive
            } else {
                DetectionKind::NotArchive
            }
        );
        let findings = EmbeddedScanner::new(ScannerConfig::default())
            .scan_path(&path)
            .unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].format, ArchiveFormat::Zip);
        assert_eq!(findings[0].offset, offset);
        assert_eq!(findings[0].size, Some(archive.len() as u64));
        let decision =
            select_embedded_action(bytes.len() as u64, &findings, EmbeddedScanMode::Auto, false);
        assert_eq!(
            (decision.kind, decision.action),
            if offset == 0 {
                (
                    DetectionKind::DirectArchiveDisguised,
                    DetectionAction::ExtractDirect,
                )
            } else {
                (
                    DetectionKind::EmbeddedPayload,
                    DetectionAction::CarveAndExtract,
                )
            }
        );
        let result = extract(&path, &tmp.path().join("out"), EmbeddedScanMode::Auto, None).await;
        assert_eq!(result.failed_count, 0, "{:?}", result.archive_results);
        let members = result.archive_results[0].manifest.as_ref().unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(
            fs::read(members[0].output.as_ref().unwrap()).unwrap(),
            b"verified"
        );
    }
}

#[tokio::test]
async fn only_the_outer_zip_is_a_root_and_only_actual_document_packages_are_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("outer.zip");
    let doc = zip(&[
        ("[Content_Types].xml", b"schema"),
        ("word/document.xml", b"document"),
    ]);
    let outer = zip(&[
        ("book.zip", &doc),
        ("fake.docx", &zip(&[("readme.txt", b"not a document")])),
        (
            "pages.zip",
            &zip(&[("001.jpg", b"cover"), ("002.jpg", b"page")]),
        ),
        ("unknown", &zip(&[("data.txt", b"no suffix")])),
    ]);
    fs::write(&path, &outer).unwrap();
    let roots = EmbeddedScanner::new(ScannerConfig::default())
        .scan_path(&path)
        .unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(
        (roots[0].offset, roots[0].size),
        (0, Some(outer.len() as u64))
    );
    let out = tmp.path().join("out");
    let result = extract(&path, &out, EmbeddedScanMode::Auto, None).await;
    let rows = result.archive_results;
    assert_eq!(rows.len(), 5, "{rows:?}");
    for row in &rows[1..] {
        assert_eq!(row.candidate.depth, 1);
        assert_eq!(row.parent.as_deref(), Some(path.as_path()));
        assert_eq!(
            row.status,
            if row.candidate.path.ends_with("book.zip") {
                "business_container"
            } else {
                "extracted"
            }
        );
    }
    let delivered: Vec<_> = rows
        .iter()
        .flat_map(|r| r.manifest.iter().flatten())
        .filter(|m| m.deliver)
        .collect();
    let expected = [
        ("book.zip", doc.as_slice()),
        ("readme.txt", b"not a document"),
        ("001.jpg", b"cover"),
        ("002.jpg", b"page"),
        ("data.txt", b"no suffix"),
    ];
    assert_eq!(delivered.len(), expected.len(), "{rows:?}");
    for (name, contents) in expected {
        let file = delivered
            .iter()
            .filter_map(|m| m.output.as_ref())
            .find(|p| p.ends_with(name))
            .unwrap();
        assert_eq!(fs::read(file).unwrap(), contents);
    }
    assert!(!walkdir::WalkDir::new(out)
        .into_iter()
        .map(Result::unwrap)
        .any(|e| e.path().ends_with("word/document.xml")));
}

struct PickFirst;
#[async_trait]
impl InteractiveEmbeddedPrompter for PickFirst {
    async fn prompt(&self, _: &Path, decision: &DetectionDecision) -> EmbeddedSelectionChoice {
        assert_eq!(decision.action, DetectionAction::AskUser);
        assert_eq!(decision.selected_index, Some(1));
        assert_eq!(decision.findings_summary.len(), 2);
        EmbeddedSelectionChoice::Index(0)
    }
}

#[tokio::test]
async fn automatic_largest_and_explicit_choices_publish_different_members() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("carrier.bin");
    let first = zip(&[("a.txt", b"first")]);
    let second = zip(&[("b.txt", &[0x62; 4096])]);
    let prefix = b"HEADER";
    fs::write(&path, [prefix.as_slice(), &first, &second].concat()).unwrap();
    let a = prefix.len() as u64;
    let b = a + first.len() as u64;
    for (mode, offsets) in [
        (EmbeddedScanMode::Auto, vec![a, b]),
        (EmbeddedScanMode::Largest, vec![b]),
        (EmbeddedScanMode::Ask, vec![a]),
    ] {
        let output = tmp.path().join(format!("{mode:?}"));
        let result = extract(&path, &output, mode, Some(&PickFirst)).await;
        let rows = result.archive_results;
        assert_eq!(
            rows.iter()
                .map(|r| r.candidate.embedded_offset.unwrap())
                .collect::<Vec<_>>(),
            offsets,
            "{rows:?}"
        );
        for row in &rows {
            assert_eq!(row.status, "extracted");
            let entries = row.manifest.as_ref().unwrap();
            assert_eq!(entries.len(), 1);
            let file = entries[0].output.as_ref().unwrap();
            if row.candidate.embedded_offset == Some(a) {
                assert!(file.ends_with("a.txt"));
                assert_eq!(fs::read(file).unwrap(), b"first");
            } else {
                assert!(file.ends_with("b.txt"));
                assert_eq!(fs::read(file).unwrap(), [0x62; 4096]);
            }
        }
        assert_eq!(
            walkdir::WalkDir::new(&output)
                .into_iter()
                .map(Result::unwrap)
                .filter(|e| e.file_type().is_file())
                .count(),
            offsets.len()
        );
    }
    let output = tmp.path().join("no-prompt");
    let result = extract(&path, &output, EmbeddedScanMode::Ask, None).await;
    assert_eq!(result.failed_count, 1, "{result:?}");
    assert!(!output.exists() || fs::read_dir(output).unwrap().next().is_none());
}
