//! Real native archive flows with local ZIPs and a small external corpus; see tests/fixtures/README.md.

use async_trait::async_trait;
use rstest::*;
use smartzip_archive::{
    AdapterRegistration, ArchiveExecutor, BackendRouter, ExtractArchiveRequest, ListRequest,
    SevenZipBackend, SevenZipLocator, TestRequest,
};
use smartzip_core::{ArchiveFormat, EncodingMode};
use smartzip_db::{password::PasswordRepository, SmartZipDb};
use smartzip_engine::{
    format_from_extension, ArchiveRecycleHandler, EmbeddedSelectionChoice, ExtractWorkflowRequest,
    InteractiveEmbeddedPrompter, InteractivePasswordPrompter, SmartZipEngine,
};
use smartzip_passwords::{PasswordCandidateRequest, PasswordService};
use smartzip_scanner::{EmbeddedScanner, ScannerConfig};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

// ── Helpers ───────────────────────────────────────────────────────────────

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
        .canonicalize()
        .unwrap_or_else(|err| panic!("fixture {name}: {err}"))
}

mod support;
use support::zip;

fn nested_fixture(root: &Path, name: &str) -> PathBuf {
    let bytes = match name {
        "nested_multi_level.zip" => zip(&[(
            "L2.zip",
            &zip(&[("L3.zip", &zip(&[("deep.txt", b"This is really deep!\n")]))]),
        )]),
        "zip_inner_zip.zip" => zip(&[(
            name,
            &zip(&[("zip_inner_leaf.txt", b"leaf from inner zip\n")]),
        )]),
        "zip_containing_real_tar_gz.zip" => zip(&[(
            "real_tar.tar.gz",
            &std::fs::read(fixture_path("real_tar.tar.gz")).unwrap(),
        )]),
        _ => return fixture_path(name),
    };
    let path = root.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn backend() -> BackendRouter {
    let seven_zip = SevenZipBackend::locate(&SevenZipLocator::default())
        .expect("a native 7-Zip library is required");
    BackendRouter::from_adapters(vec![AdapterRegistration::from_adapter(seven_zip, 10)])
}

fn engine_with_test_recycler() -> (SmartZipEngine, Arc<Mutex<Vec<PathBuf>>>) {
    let recycled = Arc::new(Mutex::new(Vec::new()));
    let recycled_for_handler = Arc::clone(&recycled);
    let handler: ArchiveRecycleHandler = Arc::new(move |path| {
        std::fs::remove_file(&path)?;
        recycled_for_handler.lock().unwrap().push(path.clone());
        Ok(())
    });
    (
        SmartZipEngine::default()
            .with_nested_cleanup(smartzip_config::Cleanup::Trash)
            .with_archive_recycler(handler),
        recycled,
    )
}

fn router() -> BackendRouter {
    BackendRouter::from_config(&smartzip_config::BackendConfig::default())
        .expect("backend router should initialize")
}

fn create_split_encrypted_zip(root: &Path, password: &str) -> PathBuf {
    let input = root.join("big.bin");
    let first_volume = root.join("split.zip");
    let mut state = 0x1234_5678_9ABC_DEF0_u64;
    let payload: Vec<u8> = (0..200_000)
        .map(|_| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (state >> 24) as u8
        })
        .collect();
    std::fs::write(&input, payload).unwrap();

    let status = std::process::Command::new("zip")
        .arg("-s")
        .arg("64k")
        .arg("-P")
        .arg(password)
        .arg("split.zip")
        .arg("big.bin")
        .current_dir(root)
        .status()
        .expect("zip must be available in PATH");
    assert!(status.success(), "zip should create split encrypted zip");
    assert!(
        root.join("split.z01").exists(),
        "first split sidecar should exist"
    );
    assert!(first_volume.exists(), "split zip entrypoint should exist");
    first_volume
}

#[tokio::test]
async fn test_extract_aes_zip_from_video_carrier_with_trailing_data() {
    use std::io::{Cursor, Write};

    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    writer
        .start_file(
            "文件.txt",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored)
                .with_aes_encryption(zip::AesMode::Aes256, "fixture-password"),
        )
        .unwrap();
    writer.write_all(b"encrypted payload").unwrap();
    let zip = writer.finish().unwrap().into_inner();
    let mut carrier = b"\x00\x00\x00\x20ftypisom\x00\x00\x02\x00isomiso2avc1mp41".to_vec();
    carrier.resize(4096, 0);
    carrier.extend_from_slice(&zip);
    carrier.extend_from_slice(&[0x42; 14353]);
    let input = TempDir::new().unwrap();
    let archive = input.path().join("video.mp4");
    std::fs::write(&archive, &carrier).unwrap();

    let backend = backend();
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let output = TempDir::new().unwrap();
    let result = SmartZipEngine::default()
        .extract(
            &backend,
            &service,
            ExtractWorkflowRequest {
                inputs: vec![archive.clone()],
                output_dir: output.path().to_path_buf(),
                recursion_limit: Some(0),
                encoding_mode: EncodingMode::Auto,
                scanner: ScannerConfig::default(),
                password_candidates: PasswordCandidateRequest {
                    manual: vec!["fixture-password".into()],
                    ..Default::default()
                },
                layout_policy: Default::default(),
                single_root_name_policy: Default::default(),
                embedded_scan_mode: smartzip_core::EmbeddedScanMode::Largest,
                force: false,
                limits: Default::default(),
            },
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: None,
                output: None,
                ..Default::default()
            },
            smartzip_engine::ExtractObserver {
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(result.failed_count, 0, "{result:?}");
    assert_eq!(result.processed.len(), 1, "{result:?}");
    assert_eq!(result.processed[0].embedded_offset, Some(4096));
    assert_eq!(result.processed[0].embedded_size, Some(zip.len() as u64));
    let extracted = find_file(output.path(), "文件.txt").expect("AES payload should be extracted");
    assert_eq!(std::fs::read(extracted).unwrap(), b"encrypted payload");
    assert_eq!(
        std::fs::read(archive).unwrap(),
        carrier,
        "source must remain unchanged"
    );
}

#[rstest]
#[case::cn(
    "pass_cn.zip",
    "中文密码123",
    "文档.txt",
    "这是中文密码保护的 zip 文件内容。\n"
)]
#[case::kr(
    "pass_kr.zip",
    "한국어비밀번호",
    "문서.txt",
    "한국어 비밀번호로 보호된 zip 파일.\n"
)]
#[case::emoji(
    "pass_emoji.zip",
    "🔒Secret!密码",
    "readme.txt",
    "Emoji + mixed language password!\n"
)]
#[case::rtl(
    "pass_rtl.zip",
    "עברית-123",
    "readme.txt",
    "Right-to-left password archive.\n"
)]
#[case::jp(
    "pass_jp.7z",
    "日本語パスワード",
    "ファイル.txt",
    "日本語のパスワードで保護された7zです。\n"
)]
#[tokio::test]
async fn unicode_passwords_unlock_the_expected_bytes(
    #[case] fixture: &str,
    #[case] password: &str,
    #[case] name: &str,
    #[case] expected: &str,
) {
    let output = TempDir::new().unwrap();
    backend()
        .extract_with_facts_and_context(
            ExtractArchiveRequest {
                selection: None,
                archive: fixture_path(fixture),
                format: None,
                output_dir: output.path().to_owned(),
                password: Some(password.into()),
                encoding: EncodingMode::Auto,
            },
            &smartzip_core::ArchiveFacts::default(),
            Arc::new(smartzip_core::TaskExecutionContext::detached()),
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(output.path().join(name)).unwrap(),
        expected.as_bytes()
    );
}

// ── Wrong password handling ───────────────────────────────────────────────

#[rstest]
#[case::wrong_cn("pass_cn.zip", "wrong-password")]
#[case::wrong_kr("pass_kr.zip", "틀린비밀번호")]
#[tokio::test]
async fn test_extract_wrong_password_fails(
    #[case] fixture_name: &str,
    #[case] wrong_password: &str,
) {
    let archive = fixture_path(fixture_name);

    let backend = backend();
    let output = TempDir::new().unwrap();

    let result = backend
        .extract_with_facts_and_context(
            ExtractArchiveRequest {
                selection: None,
                archive: archive.clone(),
                format: None,
                output_dir: output.path().to_path_buf(),
                password: Some(wrong_password.to_string()),
                encoding: EncodingMode::Auto,
            },
            &smartzip_core::ArchiveFacts::default(),
            std::sync::Arc::new(smartzip_core::TaskExecutionContext::detached()),
        )
        .await;

    assert!(
        result.is_err(),
        "expected failure with wrong password, got: {result:?}"
    );
}

#[rstest]
#[case::utf8("enc_utf8.zip", None, &[("中文文件名测试.txt","UTF-8 ZIP\n"),("日本語テスト.txt","UTF-8 ZIP\n"),("한국어테스트.txt","UTF-8 ZIP\n"),("English_File.txt","Normal English\n")])]
#[case::gbk("enc_gbk.zip", Some("gbk"), &[("中文文件名测试.txt","GBK ZIP content\n"),("压缩包说明文档.doc","GBK doc\n")])]
#[case::sjis("enc_sjis.zip", Some("Shift_JIS"), &[("日本語ファイル名テスト.txt","Shift_JIS ZIP\n"),("資料/会議メモ.docx","Shift_JIS doc\n")])]
#[case::euckr("enc_euckr.zip", Some("euc-kr"), &[("한글파일이름.txt","EUC-KR ZIP\n"),("보고서_2024.hwp","EUC-KR doc\n")])]
#[case::big5("enc_big5.zip", Some("Big5"), &[("繁體中文檔案名稱.txt","Big5 ZIP\n"),("會議記錄.doc","Big5 doc\n")])]
#[tokio::test]
async fn native_indices_paths_and_published_bytes_agree(
    #[case] fixture: &str,
    #[case] codec: Option<&str>,
    #[case] expected: &[(&str, &str)],
) {
    let archive = fixture_path(fixture);
    let encoding = codec.map_or(EncodingMode::Auto, |label| {
        EncodingMode::Override(label.into())
    });
    let backend = backend();
    let listing = backend
        .list_with_context(
            ListRequest {
                names: None,
                archive: archive.clone(),
                format: None,
                password: None,
                encoding: encoding.clone(),
            },
            Arc::new(smartzip_core::TaskExecutionContext::detached()),
        )
        .await
        .unwrap();
    let output = TempDir::new().unwrap();
    backend
        .extract_with_facts_and_context(
            ExtractArchiveRequest {
                selection: None,
                archive,
                format: None,
                output_dir: output.path().to_owned(),
                password: None,
                encoding,
            },
            &smartzip_core::ArchiveFacts::default(),
            Arc::new(smartzip_core::TaskExecutionContext::detached()),
        )
        .await
        .unwrap();
    assert_eq!(listing.entries.len(), expected.len());
    for (index, (entry, (path, contents))) in listing.entries.iter().zip(expected).enumerate() {
        assert_eq!(
            entry.native.as_ref().unwrap().reference.index as usize,
            index
        );
        assert_eq!(entry.path, Path::new(path));
        assert_eq!(
            std::fs::read(output.path().join(path)).unwrap(),
            contents.as_bytes()
        );
    }
}

// ── Archive testing (integrity check) ─────────────────────────────────────

#[rstest]
#[case::plain("enc_utf8.zip", None)]
#[case::encrypted("pass_cn.zip", Some("中文密码123"))]
#[tokio::test]
async fn test_archive_integrity_check(#[case] fixture_name: &str, #[case] password: Option<&str>) {
    let archive = fixture_path(fixture_name);

    let backend = backend();
    let result = backend
        .test_with_context(
            TestRequest {
                archive: archive.clone(),
                format: None,
                password: password.map(str::to_string),
                encoding: EncodingMode::Auto,
            },
            std::sync::Arc::new(smartzip_core::TaskExecutionContext::detached()),
        )
        .await;

    assert!(result.is_ok(), "archive integrity test failed: {result:?}");
    assert!(result.unwrap().ok);
}

/// A child archive can have the same stem as a parent or its output directory.
/// Compare the actual tree, ancestry and disposal ledger separately.
#[rstest]
#[case::seven("nested_7z_in_zip.zip", &[("inner.7z", 0)], &[("nested_7z_in_zip/inner/data.txt", "Data in 7z archive\n")])]
#[case::mixed("nested_mixed_formats.zip", &[("a.zip",0), ("b.7z",0), ("c.tar.gz",0), ("c.tar",3)], &[
    ("nested_mixed_formats/a/a_inside.txt","Inside a.zip\n"),
    ("nested_mixed_formats/b/b_inside.txt","Inside b.7z\n"),
    ("nested_mixed_formats/c/c/c_inside.txt","Inside c.tar.gz\n"),
])]
#[case::three("nested_multi_level.zip", &[("L2.zip",0),("L3.zip",1)], &[("nested_multi_level/L2/L3/deep.txt","This is really deep!\n")])]
#[case::gzip("real_tar.tar.gz", &[("real_tar.tar",0)], &[("real_tar/real_tar/leaf_rt.txt","leaf content from real_tar\n")])]
#[case::nested_gzip("zip_containing_real_tar_gz.zip", &[("real_tar.tar.gz",0),("real_tar.tar",1)], &[("zip_containing_real_tar_gz/real_tar/real_tar/leaf_rt.txt","leaf content from real_tar\n")])]
#[case::same_name("zip_inner_zip.zip", &[("zip_inner_zip.zip",0)], &[("zip_inner_zip/zip_inner_zip/zip_inner_leaf.txt","leaf from inner zip\n")])]
#[tokio::test]
async fn recursive_extraction_preserves_leaf_sets_and_recycles_only_children(
    #[case] fixture: &str,
    #[case] children: &[(&str, usize)],
    #[case] expected: &[(&str, &str)],
) {
    let root = TempDir::new().unwrap();
    let archive = nested_fixture(root.path(), fixture);
    let findings = EmbeddedScanner::new(ScannerConfig::default())
        .scan_path(&archive)
        .unwrap();
    assert_eq!(findings.len(), 1, "only the outer archive is a root");
    assert_eq!(findings[0].offset, 0);

    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let (engine, recycled) = engine_with_test_recycler();
    let output = TempDir::new().unwrap();
    let result = engine
        .with_manifest(true)
        .extract(
            &backend(),
            &service,
            ExtractWorkflowRequest {
                inputs: vec![archive.clone()],
                output_dir: output.path().to_owned(),
                recursion_limit: Some(3),
                encoding_mode: EncodingMode::Auto,
                scanner: Default::default(),
                password_candidates: Default::default(),
                layout_policy: Default::default(),
                single_root_name_policy: Default::default(),
                embedded_scan_mode: smartzip_core::EmbeddedScanMode::Auto,
                force: false,
                limits: Default::default(),
            },
            Default::default(),
            Default::default(),
        )
        .await
        .unwrap();
    let rows = result.archive_results;
    assert_eq!(rows.len(), 1 + children.len(), "{rows:?}");
    assert!(rows.iter().all(|r| r.status == "extracted"), "{rows:?}");
    assert!(result.skipped.is_empty());
    assert!(!result
        .events
        .iter()
        .any(|e| matches!(e.kind, smartzip_core::TaskEventKind::Failed { .. })));
    assert_eq!(rows[0].candidate.path, archive);
    assert_eq!(rows[0].candidate.depth, 0);
    assert!(rows[0].parent.is_none());

    let mut lineage = vec![&rows[0].candidate];
    for &(name, parent_index) in children {
        let parent = lineage[parent_index];
        let row = rows
            .iter()
            .find(|r| r.parent.as_ref() == Some(&parent.path) && r.candidate.path.ends_with(name))
            .unwrap_or_else(|| panic!("missing child {name} of {parent:?}: {rows:?}"));
        assert_eq!(row.candidate.depth, parent.depth + 1);
        assert!(row.candidate.path.starts_with(output.path()));
        lineage.push(&row.candidate);
    }
    let recycled = recycled.lock().unwrap();
    assert_eq!(recycled.len(), children.len());
    for child in &lineage[1..] {
        assert!(recycled.contains(&child.path));
    }

    let disk: Vec<_> = walkdir::WalkDir::new(output.path())
        .into_iter()
        .map(Result::unwrap)
        .filter(|e| !e.file_type().is_dir())
        .collect();
    assert_eq!(disk.len(), expected.len(), "{disk:?}");
    let delivered: Vec<_> = rows
        .iter()
        .flat_map(|r| r.manifest.as_ref().unwrap())
        .filter(|m| m.deliver)
        .collect();
    assert_eq!(delivered.len(), expected.len());
    for &(path, contents) in expected {
        let path = output.path().join(path);
        assert!(delivered
            .iter()
            .any(|m| m.present && m.output.as_ref() == Some(&path)));
        assert_eq!(std::fs::read(path).unwrap(), contents.as_bytes());
    }
}

#[tokio::test]
async fn test_nested_archive_recycle_failure_warns_and_preserves_success() {
    let archive = fixture_path("real_tar.tar.gz");
    let backend = backend();
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let recycler: ArchiveRecycleHandler = Arc::new(|_| {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "test recycler rejected path",
        ))
    });
    let engine = SmartZipEngine::default()
        .with_nested_cleanup(smartzip_config::Cleanup::Trash)
        .with_archive_recycler(recycler);
    let output = TempDir::new().unwrap();

    let result = engine
        .extract(
            &backend,
            &service,
            ExtractWorkflowRequest {
                inputs: vec![archive],
                output_dir: output.path().to_path_buf(),
                recursion_limit: Some(2),
                encoding_mode: EncodingMode::Auto,
                scanner: ScannerConfig::default(),
                password_candidates: PasswordCandidateRequest::default(),
                layout_policy: Default::default(),
                single_root_name_policy: Default::default(),
                embedded_scan_mode: smartzip_core::EmbeddedScanMode::default(),
                force: false,
                limits: Default::default(),
            },
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: None,
                output: None,
                ..Default::default()
            },
            smartzip_engine::ExtractObserver {
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(result.processed.len(), 2);
    assert!(find_file(output.path(), "leaf_rt.txt").is_some());
    assert!(
        find_file(output.path(), "real_tar.tar").is_some(),
        "failed recycle must preserve the inner archive"
    );
    assert!(result.events.iter().any(|event| matches!(
        event.kind,
        smartzip_core::TaskEventKind::Warning { ref message }
            if message.contains("source preserved")
    )));
}

#[tokio::test]
async fn test_engine_extract_password_archive() {
    let archive = fixture_path("pass_cn.zip");

    let backend = backend();
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));

    // Pre-register the correct password in the database
    service.add_password("中文密码123", "test", false).unwrap();

    let engine = SmartZipEngine::default();
    let output = TempDir::new().unwrap();

    let result = engine
        .extract(
            &backend,
            &service,
            ExtractWorkflowRequest {
                inputs: vec![archive.clone()],
                output_dir: output.path().to_path_buf(),
                recursion_limit: Some(1),
                encoding_mode: EncodingMode::Auto,
                scanner: ScannerConfig::default(),
                password_candidates: PasswordCandidateRequest::default(),
                layout_policy: smartzip_engine::layout::OutputLayoutPolicy::default(),
                single_root_name_policy: smartzip_engine::layout::SingleRootNamePolicy::default(),
                embedded_scan_mode: smartzip_core::EmbeddedScanMode::default(),
                force: false,
                limits: Default::default(),
            },
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: None,
                output: None,
                ..Default::default()
            },
            smartzip_engine::ExtractObserver {
                ..Default::default()
            },
        )
        .await;

    assert!(
        result.is_ok(),
        "engine extract for password archive failed: {result:?}"
    );

    let workflow_result = result.unwrap();
    assert_eq!(
        workflow_result.processed.len(),
        1,
        "expected 1 processed, got {:?}",
        workflow_result.processed
    );
    assert!(
        workflow_result.skipped.is_empty(),
        "expected 0 skipped, got {:?}",
        workflow_result.skipped
    );
}

#[tokio::test]
async fn test_engine_wrong_manual_password_is_not_saved_to_database() {
    let archive = fixture_path("pass_cn.zip");

    let backend = backend();
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let engine = SmartZipEngine::default();
    let output = TempDir::new().unwrap();

    let result = engine
        .extract(
            &backend,
            &service,
            ExtractWorkflowRequest {
                inputs: vec![archive],
                output_dir: output.path().to_path_buf(),
                recursion_limit: Some(1),
                encoding_mode: EncodingMode::Auto,
                scanner: ScannerConfig::default(),
                password_candidates: PasswordCandidateRequest {
                    manual: vec!["wrong-password".into()],
                    include_empty: false,
                },
                layout_policy: smartzip_engine::layout::OutputLayoutPolicy::default(),
                single_root_name_policy: smartzip_engine::layout::SingleRootNamePolicy::default(),
                embedded_scan_mode: smartzip_core::EmbeddedScanMode::default(),
                force: false,
                limits: Default::default(),
            },
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: None,
                output: None,
                ..Default::default()
            },
            smartzip_engine::ExtractObserver {
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert!(result.processed.is_empty());
    assert_eq!(result.failed_count, 1);

    let repo = PasswordRepository::new(db.connection());
    assert!(repo.get_by_value("wrong-password").unwrap().is_none());
}

#[tokio::test]
async fn test_engine_successful_manual_password_is_saved_to_database() {
    let archive = fixture_path("pass_cn.zip");

    let backend = backend();
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let engine = SmartZipEngine::default();
    let output = TempDir::new().unwrap();

    let result = engine
        .extract(
            &backend,
            &service,
            ExtractWorkflowRequest {
                inputs: vec![archive],
                output_dir: output.path().to_path_buf(),
                recursion_limit: Some(1),
                encoding_mode: EncodingMode::Auto,
                scanner: ScannerConfig::default(),
                password_candidates: PasswordCandidateRequest {
                    manual: vec!["中文密码123".into()],
                    include_empty: false,
                },
                layout_policy: smartzip_engine::layout::OutputLayoutPolicy::default(),
                single_root_name_policy: smartzip_engine::layout::SingleRootNamePolicy::default(),
                embedded_scan_mode: smartzip_core::EmbeddedScanMode::default(),
                force: false,
                limits: Default::default(),
            },
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: None,
                output: None,
                ..Default::default()
            },
            smartzip_engine::ExtractObserver {
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(result.processed.len(), 1);

    let repo = PasswordRepository::new(db.connection());
    let saved = repo.get_by_value("中文密码123").unwrap();
    assert!(
        saved.is_some(),
        "successful manual password should be persisted"
    );
}

struct StaticPasswordPrompter {
    password: String,
}

#[async_trait]
impl InteractivePasswordPrompter for StaticPasswordPrompter {
    async fn prompt(&self, _archive_path: &Path) -> Option<String> {
        Some(self.password.clone())
    }
}

struct ExtractEmbeddedPrompter;

#[async_trait]
impl InteractiveEmbeddedPrompter for ExtractEmbeddedPrompter {
    async fn prompt(
        &self,
        _archive_path: &Path,
        _decision: &smartzip_core::DetectionDecision,
    ) -> EmbeddedSelectionChoice {
        EmbeddedSelectionChoice::Extract
    }
}

#[tokio::test]
async fn test_engine_interactive_password_reuses_embedded_archive_stream() {
    let archive = fixture_path("video_7z_pass.mp4");

    let backend = backend();
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let engine = SmartZipEngine::default();
    let output = TempDir::new().unwrap();
    let prompter = StaticPasswordPrompter {
        password: "video-pass".into(),
    };
    let embedded_prompter = ExtractEmbeddedPrompter;

    let result = engine
        .extract(
            &backend,
            &service,
            ExtractWorkflowRequest {
                inputs: vec![archive.clone()],
                output_dir: output.path().to_path_buf(),
                recursion_limit: Some(1),
                encoding_mode: EncodingMode::Auto,
                scanner: ScannerConfig::default(),
                password_candidates: PasswordCandidateRequest {
                    manual: Vec::new(),
                    include_empty: false,
                },
                layout_policy: smartzip_engine::layout::OutputLayoutPolicy::default(),
                single_root_name_policy: smartzip_engine::layout::SingleRootNamePolicy::default(),
                embedded_scan_mode: smartzip_core::EmbeddedScanMode::default(),
                force: false,
                limits: Default::default(),
            },
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: Some(&prompter),
                output: None,
                embedded: Some(&embedded_prompter),
                encoding: None,
            },
            smartzip_engine::ExtractObserver {
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(result.processed.len(), 1);
    assert!(
        result.processed[0].embedded_offset.is_some(),
        "fixture should have been handled as an embedded archive"
    );
    assert!(
        find_file(output.path(), "secret.txt").is_some(),
        "interactive fallback should extract the embedded 7z payload"
    );
}

#[tokio::test]
async fn test_router_extracts_split_encrypted_zip_with_manual_password() {
    for (stem, uppercase, entry_ext) in [
        ("split", false, "zip"),
        ("backup2026", false, "zip"),
        ("backup2026", false, "z01"),
        ("backup2026", true, "ZIP"),
        ("backup2026", true, "Z02"),
    ] {
        let root = TempDir::new().unwrap();
        create_split_encrypted_zip(root.path(), "secret");
        for entry in std::fs::read_dir(root.path()).unwrap() {
            let path = entry.unwrap().path();
            if path.file_stem().and_then(|s| s.to_str()) == Some("split") {
                let ext = path.extension().unwrap().to_str().unwrap();
                let ext = if uppercase {
                    ext.to_uppercase()
                } else {
                    ext.to_string()
                };
                std::fs::rename(&path, root.path().join(format!("{stem}.{ext}"))).unwrap();
            }
        }
        let archive = root.path().join(format!("{stem}.{entry_ext}"));

        let backend = router();
        let db = SmartZipDb::in_memory().unwrap();
        let service = PasswordService::new(PasswordRepository::new(db.connection()));
        let engine = SmartZipEngine::default();
        let output = TempDir::new().unwrap();

        let result = engine
            .extract(
                &backend,
                &service,
                ExtractWorkflowRequest {
                    inputs: vec![archive],
                    output_dir: output.path().to_path_buf(),
                    recursion_limit: Some(0),
                    encoding_mode: EncodingMode::Auto,
                    scanner: ScannerConfig::default(),
                    password_candidates: PasswordCandidateRequest {
                        manual: vec!["secret".into()],
                        include_empty: false,
                    },
                    layout_policy: smartzip_engine::layout::OutputLayoutPolicy::default(),
                    single_root_name_policy: smartzip_engine::layout::SingleRootNamePolicy::default(
                    ),
                    embedded_scan_mode: smartzip_core::EmbeddedScanMode::default(),
                    force: false,
                    limits: Default::default(),
                },
                smartzip_engine::ExtractInteraction {
                    duplicate: None,
                    password: None,
                    output: None,
                    ..Default::default()
                },
                smartzip_engine::ExtractObserver {
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(
            result.processed.len(),
            1,
            "split zip should extract successfully: {stem}.{entry_ext}, {result:?}"
        );
        assert!(result.skipped.is_empty(), "split zip should not be skipped");
        let extracted = find_file(output.path(), "big.bin").expect("split ZIP payload");
        assert_eq!(
            std::fs::read(extracted).unwrap(),
            std::fs::read(root.path().join("big.bin")).unwrap()
        );
    }
}

#[tokio::test]
async fn test_router_prompts_for_split_encrypted_zip_password_when_missing() {
    let root = TempDir::new().unwrap();
    let archive = create_split_encrypted_zip(root.path(), "secret");

    let backend = router();
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let engine = SmartZipEngine::default();
    let output = TempDir::new().unwrap();
    let prompter = StaticPasswordPrompter {
        password: "secret".into(),
    };

    let result = engine
        .extract(
            &backend,
            &service,
            ExtractWorkflowRequest {
                inputs: vec![archive],
                output_dir: output.path().to_path_buf(),
                recursion_limit: Some(0),
                encoding_mode: EncodingMode::Auto,
                scanner: ScannerConfig::default(),
                password_candidates: PasswordCandidateRequest {
                    manual: Vec::new(),
                    include_empty: true,
                },
                layout_policy: smartzip_engine::layout::OutputLayoutPolicy::default(),
                single_root_name_policy: smartzip_engine::layout::SingleRootNamePolicy::default(),
                embedded_scan_mode: smartzip_core::EmbeddedScanMode::default(),
                force: false,
                limits: Default::default(),
            },
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: Some(&prompter),
                output: None,
                ..Default::default()
            },
            smartzip_engine::ExtractObserver {
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(
        result.processed.len(),
        1,
        "prompted split zip should extract"
    );
    assert!(
        result
            .events
            .iter()
            .all(|event| !matches!(event.kind, smartzip_core::TaskEventKind::Failed { .. })),
        "prompted split zip should not end in failure: {:?}",
        result.events
    );
    assert!(
        find_file(output.path(), "big.bin").is_some(),
        "prompted split zip payload should be extracted"
    );
}

#[tokio::test]
async fn test_engine_respects_recursion_limit() {
    let root = TempDir::new().unwrap();
    let archive = nested_fixture(root.path(), "nested_multi_level.zip");

    let backend = backend();
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let (engine, _) = engine_with_test_recycler();
    let output = TempDir::new().unwrap();

    let result = engine
        .extract(
            &backend,
            &service,
            ExtractWorkflowRequest {
                inputs: vec![archive.clone()],
                output_dir: output.path().to_path_buf(),
                recursion_limit: Some(1),
                encoding_mode: EncodingMode::Auto,
                scanner: ScannerConfig::default(),
                password_candidates: PasswordCandidateRequest::default(),
                layout_policy: smartzip_engine::layout::OutputLayoutPolicy::default(),
                single_root_name_policy: smartzip_engine::layout::SingleRootNamePolicy::default(),
                embedded_scan_mode: smartzip_core::EmbeddedScanMode::default(),
                force: false,
                limits: Default::default(),
            },
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: None,
                output: None,
                ..Default::default()
            },
            smartzip_engine::ExtractObserver {
                ..Default::default()
            },
        )
        .await;

    assert!(
        result.is_ok(),
        "engine extract (multi-level) failed: {result:?}"
    );

    let workflow_result = result.unwrap();
    // Stop discovery at the configured depth rather than enqueueing work to skip later.
    assert_eq!(workflow_result.processed.len(), 2);
    assert!(workflow_result
        .processed
        .iter()
        .all(|candidate| candidate.depth <= 1));
    assert!(!workflow_result
        .enqueued
        .iter()
        .any(|candidate| candidate.path.ends_with("L3.zip")));
}

#[tokio::test]
async fn test_engine_reports_wrong_password_as_failure() {
    let archive = fixture_path("pass_cn.zip");

    let backend = backend();
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let engine = SmartZipEngine::default();
    let output = TempDir::new().unwrap();

    let result = engine
        .extract(
            &backend,
            &service,
            ExtractWorkflowRequest {
                inputs: vec![archive.clone()],
                output_dir: output.path().to_path_buf(),
                recursion_limit: Some(1),
                encoding_mode: EncodingMode::Auto,
                scanner: ScannerConfig::default(),
                password_candidates: PasswordCandidateRequest {
                    manual: vec!["wrong-password".into()],
                    include_empty: false,
                },
                layout_policy: smartzip_engine::layout::OutputLayoutPolicy::default(),
                single_root_name_policy: smartzip_engine::layout::SingleRootNamePolicy::default(),
                embedded_scan_mode: smartzip_core::EmbeddedScanMode::default(),
                force: false,
                limits: Default::default(),
            },
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: None,
                output: None,
                ..Default::default()
            },
            smartzip_engine::ExtractObserver {
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert!(result.processed.is_empty());
    assert_eq!(result.failed_count, 1);
    assert!(result.archive_results[0]
        .member_failures
        .iter()
        .any(|m| m.reason.contains("wrong password")));
}

// ── Format detection (rstest parametrized) ────────────────────────────────

#[rstest]
#[case("archive.zip", Some(ArchiveFormat::Zip))]
#[case("archive.7z", Some(ArchiveFormat::SevenZip))]
#[case("archive.rar", Some(ArchiveFormat::Rar))]
#[case("archive.tar", Some(ArchiveFormat::Tar))]
#[case("archive.tar.gz", Some(ArchiveFormat::Gzip))]
#[case("archive.txt", None)]
#[case("archive", None)]
fn test_format_from_extension(#[case] path: &str, #[case] expected: Option<ArchiveFormat>) {
    assert_eq!(format_from_extension(path), expected);
}

// ── Helper: find a file recursively ───────────────────────────────────────

fn find_file(dir: &Path, filename: &str) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    for entry in std::fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let path = entry.path();
        if path.file_name().map_or(false, |n| n == filename) {
            return Some(path);
        }
        if path.is_dir() {
            if let Some(found) = find_file(&path, filename) {
                return Some(found);
            }
        }
    }
    None
}

/// Two numeric filename dimensions define two structurally complete groups.
/// Only actual extraction can distinguish equally sized raw continuation data.
#[tokio::test]
async fn ambiguous_volume_groups_use_first_successful_extraction() {
    for (first_good, second_good, prompt, limited) in [
        (false, true, false, false),
        (true, true, false, false),
        (false, false, false, false),
        (true, false, true, false),
        (true, true, false, true),
    ] {
        let root = TempDir::new().unwrap();
        let input = root.path().join("payload.bin");
        let payload: Vec<u8> = (0..30_000u32)
            .flat_map(|n| n.wrapping_mul(2654435761).to_le_bytes())
            .collect();
        std::fs::write(&input, &payload).unwrap();
        let status = std::process::Command::new("7z")
            .args(["a", "-t7z", "-mx=0", "-psecret", "-mhe=on", "-v80k"])
            .arg(root.path().join("original.7z"))
            .arg(&input)
            .output()
            .expect("7z is required for volume extraction integration tests");
        assert!(status.status.success());
        let volumes = root.path().join("volumes");
        std::fs::create_dir(&volumes).unwrap();
        let seed = volumes.join("a1b1.bin");
        std::fs::copy(root.path().join("original.7z.001"), &seed).unwrap();
        let tail = std::fs::read(root.path().join("original.7z.002")).unwrap();
        for (name, good) in [("a2b1.bin", first_good), ("a1b2.bin", second_good)] {
            std::fs::write(
                volumes.join(name),
                if good {
                    tail.clone()
                } else {
                    vec![0; tail.len()]
                },
            )
            .unwrap();
        }
        let mut resolver = smartzip_engine::volumes::VolumeResolver::new();
        let resolution =
            resolver.resolve(&smartzip_engine::ExtractionCandidate::root(seed.clone()));
        assert!(matches!(
            resolution,
            smartzip_engine::volumes::VolumeResolution::GroupingAmbiguous { .. }
        ));
        let db = SmartZipDb::in_memory().unwrap();
        let service = PasswordService::new(PasswordRepository::new(db.connection()));
        let output = TempDir::new().unwrap();
        let prompter = StaticPasswordPrompter {
            password: "secret".into(),
        };
        let result = SmartZipEngine::default()
            .extract(
                &router(),
                &service,
                ExtractWorkflowRequest {
                    inputs: vec![seed],
                    output_dir: output.path().to_path_buf(),
                    recursion_limit: Some(0),
                    encoding_mode: EncodingMode::Auto,
                    scanner: ScannerConfig::default(),
                    password_candidates: PasswordCandidateRequest {
                        manual: if prompt {
                            vec![]
                        } else {
                            vec!["secret".into()]
                        },
                        include_empty: prompt,
                    },
                    layout_policy: Default::default(),
                    single_root_name_policy: Default::default(),
                    embedded_scan_mode: Default::default(),
                    force: false,
                    limits: smartzip_config::ExtractionLimits {
                        max_output_bytes: if limited { 1 } else { 20 * 1024 * 1024 },
                        ..Default::default()
                    },
                },
                smartzip_engine::ExtractInteraction {
                    duplicate: None,
                    password: if prompt { Some(&prompter) } else { None },
                    output: None,
                    embedded: None,
                    encoding: None,
                },
                smartzip_engine::ExtractObserver {
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let warnings: Vec<_> = result
            .events
            .iter()
            .filter_map(|e| match &e.kind {
                smartzip_core::TaskEventKind::Warning { message } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        if (first_good || second_good) && !limited {
            assert_eq!(result.failed_count, 0, "{:?}", result.events);
            assert_eq!(result.processed.len(), 1, "{warnings:?}");
            let extracted = find_file(output.path(), "payload.bin").unwrap();
            assert_eq!(std::fs::read(extracted).unwrap(), payload);
            assert_eq!(result.archive_results[0].volumes.len(), 2);
            assert!(
                warnings.iter().any(|w| w.contains("verified")),
                "{warnings:?}"
            );
            assert_eq!(std::fs::read_dir(output.path()).unwrap().count(), 1);
        } else {
            assert_eq!(
                result.failed_count, 1,
                "{first_good:?} {second_good:?} {prompt:?} {limited:?} {:?} {warnings:?}",
                result.archive_results
            );
            if limited {
                assert!(!warnings.iter().any(|w| w.contains("trying next grouping")));
            }
            assert!(result.processed.is_empty());
            assert_eq!(std::fs::read_dir(output.path()).unwrap().count(), 0);
        }
        // Source volumes remain unchanged and failed output staging is removed.
        assert_eq!(std::fs::read_dir(&volumes).unwrap().count(), 3);
    }
}

/// The directory of each hypothesis opens, but only one set can verify data.
/// Both history and an equal-size existing file misleadingly favor the bad group.
#[tokio::test]
async fn ambiguous_volume_verification_precedes_history_and_incremental() {
    let root = TempDir::new().unwrap();
    let file = root.path().join("payload.bin");
    let payload = (0..30_000u32)
        .flat_map(|n| n.wrapping_mul(2654435761).to_le_bytes())
        .collect::<Vec<_>>();
    std::fs::write(&file, &payload).unwrap();
    assert!(std::process::Command::new("7z")
        .args(["a", "-t7z", "-mx=0", "-v80k"])
        .arg(root.path().join("original.7z"))
        .arg(&file)
        .output()
        .unwrap()
        .status
        .success());
    let volumes = root.path().join("volumes");
    std::fs::create_dir(&volumes).unwrap();
    let seed = volumes.join("a1b1.bin");
    std::fs::copy(root.path().join("original.7z.001"), &seed).unwrap();
    let good = volumes.join("a1b2.bin");
    let bad = volumes.join("a2b1.bin");
    let mut tail = std::fs::read(root.path().join("original.7z.002")).unwrap();
    std::fs::write(&good, &tail).unwrap();
    tail[127] ^= 0xA5;
    std::fs::write(&bad, &tail).unwrap();

    let output = TempDir::new().unwrap();
    let db = SmartZipDb::in_memory().unwrap();
    let history = smartzip_engine::history::DbTaskHistoryRecorder::new(db.connection());
    let known = smartzip_db::known_archives::KnownArchiveRepository::new(db.connection());
    let (hash, size) =
        smartzip_db::sample_hash::sample_hash_volumes(&[seed.clone(), bad.clone()]).unwrap();
    known
        .record_success(&hash, size as i64, Some(output.path()))
        .unwrap();
    let passwords = PasswordService::new(PasswordRepository::new(db.connection()));
    let run = |force| {
        let seed = seed.clone();
        let history = &history;
        let passwords = &passwords;
        let output = &output;
        async move {
            SmartZipEngine::default()
                .extract(
                    &router(),
                    passwords,
                    ExtractWorkflowRequest {
                        inputs: vec![seed],
                        output_dir: output.path().into(),
                        recursion_limit: Some(0),
                        force,
                        encoding_mode: EncodingMode::Auto,
                        scanner: Default::default(),
                        password_candidates: Default::default(),
                        layout_policy: Default::default(),
                        single_root_name_policy: Default::default(),
                        embedded_scan_mode: Default::default(),
                        limits: Default::default(),
                    },
                    smartzip_engine::ExtractInteraction::default(),
                    smartzip_engine::ExtractObserver {
                        history: Some(history),
                        listener: None,
                    },
                )
                .await
                .unwrap()
        }
    };
    let first = run(false).await;
    assert!(first.duplicates.is_empty(), "{:?}", first.archive_results);
    assert!(first.archive_results[0].volumes.ends_with(&[good.clone()]));
    assert_eq!(
        std::fs::read(find_file(output.path(), "payload.bin").unwrap()).unwrap(),
        payload
    );
    let second = run(true).await;
    assert_eq!(
        second.archive_results[0].incremental, 1,
        "{:?}",
        second.archive_results
    );
    assert!(second.archive_results[0].volumes.ends_with(&[good]));
    assert!(!second.archive_results[0].volumes.contains(&bad));
}
