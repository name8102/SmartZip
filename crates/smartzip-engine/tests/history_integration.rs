//! Integration tests for task-history persistence (v3, file-grain).
//!
//! Runs a real extraction with a [`DbTaskHistoryRecorder`] attached and
//! asserts that the `tasks`, `task_events`, `file_extractions`, and
//! `known_files` tables receive the expected rows. Requires `7z`/`7zz` in
//! PATH, like the other engine integration suites.

use smartzip_archive::{AdapterRegistration, BackendRouter, SevenZipBackend, SevenZipLocator};
use smartzip_core::EncodingMode;
use smartzip_db::{
    file_extractions::FileExtractionRepository, known_archives::KnownArchiveRepository,
    password::PasswordRepository, task::TaskRepository, task_event::TaskEventRepository,
    SmartZipDb,
};
use smartzip_engine::{history::DbTaskHistoryRecorder, ExtractWorkflowRequest, SmartZipEngine};
use smartzip_passwords::{PasswordCandidateRequest, PasswordService};
use smartzip_scanner::ScannerConfig;
use std::path::PathBuf;
use tempfile::TempDir;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn backend() -> BackendRouter {
    let seven_zip = SevenZipBackend::locate(&SevenZipLocator::default())
        .expect("7z/7zz must be available in PATH to run integration tests");
    BackendRouter::from_adapters(vec![AdapterRegistration::from_adapter(seven_zip, 10)])
}

fn request(inputs: Vec<PathBuf>, output_dir: PathBuf) -> ExtractWorkflowRequest {
    ExtractWorkflowRequest {
        inputs,
        output_dir,
        recursion_limit: Some(1),
        encoding_mode: EncodingMode::Auto,
        scanner: ScannerConfig::default(),
        password_candidates: PasswordCandidateRequest::default(),
        layout_policy: smartzip_engine::layout::OutputLayoutPolicy::default(),
        single_root_name_policy: smartzip_engine::layout::SingleRootNamePolicy::default(),
        embedded_scan_mode: smartzip_core::EmbeddedScanMode::default(),
        force: false,
        limits: Default::default(),
    }
}

#[tokio::test]
async fn extract_records_task_events_and_file_row() {
    let archive = fixture_path("enc_utf8.zip");
    assert!(archive.exists(), "fixture missing: enc_utf8.zip");

    let backend = backend();
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let recorder = DbTaskHistoryRecorder::new(db.connection());
    let engine = SmartZipEngine::default();
    let output = TempDir::new().unwrap();

    let result = engine
        .extract(
            &backend,
            &service,
            request(vec![archive.clone()], output.path().to_path_buf()),
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: None,
                output: None,
                embedded: None,
                encoding: None,
            },
            smartzip_engine::ExtractObserver {
                listener: None,
                history: Some(&recorder),
                ..Default::default()
            },
        )
        .await
        .expect("extraction should succeed");

    // The task row exists and is closed out as completed.
    let task_repo = TaskRepository::new(db.connection());
    let task = task_repo
        .find_by_id(result.task_id.as_str())
        .unwrap()
        .expect("task row should be recorded");
    assert_eq!(task.kind, "extract");
    assert_eq!(task.status, "completed");
    assert!(
        task.finished_at.is_some(),
        "completed task should have a finished_at timestamp"
    );

    // Live progress is not persisted; terminal archive rows are queryable.
    let events = TaskEventRepository::new(db.connection())
        .list_by_task(result.task_id.as_str())
        .unwrap();
    assert!(events
        .iter()
        .all(|e| matches!(e.level.as_str(), "warn" | "error")));
    assert!(result.events.iter().any(|event| matches!(
        event.kind,
        smartzip_core::TaskEventKind::OutputCreated { .. }
    )));
    // A per-file extraction row was logged for the root input.
    let file_repo = FileExtractionRepository::new(db.connection());
    let rows = file_repo.list_by_task(result.task_id.as_str()).unwrap();
    let extracted: Vec<_> = rows.iter().filter(|r| r.status == "extracted").collect();
    assert!(
        !extracted.is_empty(),
        "expected at least one extracted file_extractions row"
    );
    let root = &extracted[0];
    assert!(
        root.sample_hash.is_some() && root.file_size.is_some(),
        "a whole-file extraction should carry a sample hash and size"
    );
    assert!(
        root.output_path.is_some(),
        "an extracted row records where it landed"
    );

    let memory = KnownArchiveRepository::new(db.connection());
    let hit = memory
        .previous_success(
            root.sample_hash.as_deref().unwrap(),
            root.file_size.unwrap(),
        )
        .unwrap()
        .unwrap();
    assert!(hit.1.is_some());
}

#[tokio::test]
async fn successful_password_is_recorded_on_file_row_and_known_files() {
    let archive = fixture_path("pass_cn.zip");
    assert!(archive.exists(), "fixture missing: pass_cn.zip");

    let backend = backend();
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let password_id = service.add_password("中文密码123", "test", false).unwrap();
    let recorder = DbTaskHistoryRecorder::new(db.connection());
    let engine = SmartZipEngine::default();
    let output = TempDir::new().unwrap();

    let result = engine
        .extract(
            &backend,
            &service,
            request(vec![archive.clone()], output.path().to_path_buf()),
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: None,
                output: None,
                embedded: None,
                encoding: None,
            },
            smartzip_engine::ExtractObserver {
                listener: None,
                history: Some(&recorder),
                ..Default::default()
            },
        )
        .await
        .expect("extraction should succeed");

    // The file row records the password that unlocked the archive.
    let file_repo = FileExtractionRepository::new(db.connection());
    let rows = file_repo.list_by_task(result.task_id.as_str()).unwrap();
    let unlocked = rows
        .iter()
        .find(|r| r.status == "extracted" && r.has_password)
        .expect("expected an extracted row flagged has_password");
    assert_eq!(
        unlocked.password_id,
        Some(password_id),
        "the unlocking password id is recorded on the file row"
    );

    // known_files remembers the password for reuse on the next run.
    let known_repo = KnownArchiveRepository::new(db.connection());
    let hash = unlocked.sample_hash.as_deref().unwrap();
    let size = unlocked.file_size.unwrap();
    assert_eq!(
        known_repo.password_ids(hash, size).unwrap(),
        vec![password_id],
        "known_files caches the unlocking password for reuse"
    );
}

#[tokio::test]
async fn extraction_without_recorder_writes_no_history() {
    let archive = fixture_path("enc_utf8.zip");
    assert!(archive.exists(), "fixture missing: enc_utf8.zip");

    let backend = backend();
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let engine = SmartZipEngine::default();
    let output = TempDir::new().unwrap();

    engine
        .extract(
            &backend,
            &service,
            request(vec![archive], output.path().to_path_buf()),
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
        .expect("extraction should succeed");

    let task_repo = TaskRepository::new(db.connection());
    assert!(
        task_repo.recent(10).unwrap().is_empty(),
        "no recorder attached → no task rows should be written"
    );
}

#[tokio::test]
async fn history_requires_a_decision_even_after_output_is_moved() {
    let archive = fixture_path("enc_utf8.zip");
    let backend = backend();
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let recorder = DbTaskHistoryRecorder::new(db.connection());
    let engine = SmartZipEngine::default();

    let first_output = TempDir::new().unwrap();
    let first = engine
        .extract(
            &backend,
            &service,
            request(vec![archive.clone()], first_output.path().to_path_buf()),
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: None,
                output: None,
                embedded: None,
                encoding: None,
            },
            smartzip_engine::ExtractObserver {
                listener: None,
                history: Some(&recorder),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(first.processed.len(), 1);
    first_output.close().unwrap();

    let second_output = TempDir::new().unwrap();
    let second = engine
        .extract(
            &backend,
            &service,
            request(vec![archive.clone()], second_output.path().to_path_buf()),
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: None,
                output: None,
                embedded: None,
                encoding: None,
            },
            smartzip_engine::ExtractObserver {
                listener: None,
                history: Some(&recorder),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(second.processed.len(), 0);
    assert_eq!(
        second.status,
        smartzip_engine::history::TaskCompletionStatus::PendingDecision
    );
    assert_eq!(second.duplicates.len(), 1);
    assert!(second.duplicates[0].output.is_some());
    let duplicate_rows = FileExtractionRepository::new(db.connection())
        .list_by_task(second.task_id.as_str())
        .unwrap();
    assert!(duplicate_rows
        .iter()
        .any(|row| row.status == "waiting_user" && row.output_path.is_none()));

    let forced_output = TempDir::new().unwrap();
    let mut forced_request = request(vec![archive], forced_output.path().to_path_buf());
    forced_request.force = true;
    let forced = engine
        .extract(
            &backend,
            &service,
            forced_request,
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: None,
                output: None,
                embedded: None,
                encoding: None,
            },
            smartzip_engine::ExtractObserver {
                listener: None,
                history: Some(&recorder),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(forced.processed.len(), 1);
}

#[tokio::test]
async fn explicit_encoding_is_a_hint_not_a_permanent_override() {
    let archive = fixture_path("enc_utf8.zip");
    let backend = backend();
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let recorder = DbTaskHistoryRecorder::new(db.connection());
    let engine = SmartZipEngine::default();
    let output = TempDir::new().unwrap();
    let mut extract_request = request(vec![archive.clone()], output.path().to_path_buf());
    extract_request.encoding_mode = EncodingMode::Override("utf-8".to_string());

    let result = engine
        .extract(
            &backend,
            &service,
            extract_request,
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: None,
                output: None,
                embedded: None,
                encoding: None,
            },
            smartzip_engine::ExtractObserver {
                listener: None,
                history: Some(&recorder),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let row = FileExtractionRepository::new(db.connection())
        .list_by_task(result.task_id.as_str())
        .unwrap()
        .into_iter()
        .find(|row| row.status == "extracted")
        .unwrap();
    assert!(row.encoding_corrected);
    let known = KnownArchiveRepository::new(db.connection())
        .find(row.sample_hash.as_deref().unwrap(), row.file_size.unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(known.confirmed_encoding.as_deref(), Some("utf-8"));

    let reused_output = TempDir::new().unwrap();
    let mut reused_request = request(vec![archive], reused_output.path().to_path_buf());
    reused_request.force = true;
    let reused = engine
        .extract(
            &backend,
            &service,
            reused_request,
            smartzip_engine::ExtractInteraction {
                duplicate: None,
                password: None,
                output: None,
                embedded: None,
                encoding: None,
            },
            smartzip_engine::ExtractObserver {
                listener: None,
                history: Some(&recorder),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let reused_row = FileExtractionRepository::new(db.connection())
        .list_by_task(reused.task_id.as_str())
        .unwrap()
        .into_iter()
        .find(|row| row.status == "extracted")
        .unwrap();
    assert!(reused_row.encoding.unwrap().eq_ignore_ascii_case("utf-8"));
    assert!(!reused_row.encoding_corrected);
}

#[tokio::test]
async fn a_remote_extraction_is_a_reminder_not_a_local_output() {
    let archive = fixture_path("enc_utf8.zip");
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let recorder = DbTaskHistoryRecorder::new(db.connection());
    let engine = SmartZipEngine::default();
    let output = TempDir::new().unwrap();
    let run = |dir: PathBuf| request(vec![archive.clone()], dir);
    let backend = backend();
    let first = engine
        .extract(
            &backend,
            &service,
            run(output.path().to_owned()),
            Default::default(),
            smartzip_engine::ExtractObserver {
                history: Some(&recorder),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let old = &first.archive_results[0];
    let hash = old.sample_hash.as_deref().unwrap();
    let size = old.sample_size.unwrap();
    let previous_path = old.output.as_ref().unwrap().clone();
    drop(output);
    assert!(!previous_path.exists());
    let remote = "77778888999900007777888899990000";
    db.connection()
        .execute(
            "DELETE FROM known_archives WHERE sample_hash=? AND size=?",
            (hash, size),
        )
        .unwrap();
    db.connection()
        .execute(
            "UPDATE archive_memory SET device=? WHERE sample_hash=? AND file_size=?",
            (remote, hash, size),
        )
        .unwrap();
    let new = TempDir::new().unwrap();
    let next = engine
        .extract(
            &backend,
            &service,
            run(new.path().to_owned()),
            Default::default(),
            smartzip_engine::ExtractObserver {
                history: Some(&recorder),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        next.status,
        smartzip_engine::history::TaskCompletionStatus::PendingDecision
    );
    assert_eq!(next.duplicates[0].remote_device.as_deref(), Some(remote));
    assert_eq!(next.duplicates[0].output.as_ref(), Some(&previous_path));
    assert!(std::fs::read_dir(new.path()).unwrap().next().is_none());
    assert!(KnownArchiveRepository::new(db.connection())
        .previous_success(hash, size)
        .unwrap()
        .is_none());
}
