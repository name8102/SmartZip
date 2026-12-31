//! Real native regressions for the member-level contract.
use smartzip_archive::BackendRouter;
use smartzip_core::{EmbeddedScanMode, EncodingMode};
use smartzip_db::{password::PasswordRepository, SmartZipDb};
use smartzip_engine::{
    history::{DbTaskHistoryRecorder, TaskCompletionStatus},
    ExtractInteraction, ExtractObserver, ExtractWorkflowRequest, SmartZipEngine,
};
use smartzip_passwords::{PasswordCandidateRequest, PasswordService};
use std::{
    fs,
    io::{Cursor, Write},
    path::{Path, PathBuf},
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

fn request(paths: Vec<PathBuf>, output: &Path, manual: Vec<String>) -> ExtractWorkflowRequest {
    ExtractWorkflowRequest {
        inputs: paths,
        output_dir: output.into(),
        recursion_limit: None,
        encoding_mode: EncodingMode::Auto,
        scanner: Default::default(),
        password_candidates: PasswordCandidateRequest {
            manual,
            include_empty: true,
        },
        layout_policy: Default::default(),
        single_root_name_policy: Default::default(),
        embedded_scan_mode: EmbeddedScanMode::Auto,
        force: false,
        limits: Default::default(),
    }
}

fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut archive = ZipWriter::new(Cursor::new(vec![]));
    for (name, bytes) in files {
        archive
            .start_file(
                *name,
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
        archive.write_all(bytes).unwrap();
    }
    archive.finish().unwrap().into_inner()
}

fn router() -> BackendRouter {
    BackendRouter::from_config(&Default::default()).expect("native library must be available")
}

#[tokio::test]
async fn mixed_aes_passwords_and_plaintext_share_one_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("mixed.zip");
    let mut writer = ZipWriter::new(fs::File::create(&input).unwrap());
    for (name, password) in [
        ("a.txt", Some("secret A")),
        ("plain.txt", None),
        ("b.txt", Some("钥匙 B")),
    ] {
        let mut options =
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        if let Some(value) = password {
            options = options.with_aes_encryption(zip::AesMode::Aes256, value);
        }
        writer.start_file(name, options).unwrap();
        writer.write_all(name.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
    let db = SmartZipDb::in_memory().unwrap();
    let passwords = PasswordService::new(PasswordRepository::new(db.connection()));
    let history = DbTaskHistoryRecorder::new(db.connection());
    let output = dir.path().join("out");
    let result = SmartZipEngine::default()
        .extract(
            &router(),
            &passwords,
            request(
                vec![input],
                &output,
                vec!["secret A".into(), "钥匙 B".into()],
            ),
            ExtractInteraction::default(),
            ExtractObserver {
                history: Some(&history),
                listener: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        result.status,
        TaskCompletionStatus::Completed,
        "{:?}",
        result.archive_results
    );
    assert_eq!(result.archive_results[0].written, 3);
    assert_eq!(result.archive_results[0].password_ids.len(), 2);
    let count: i64 = db
        .connection()
        .query_row("SELECT count(*) FROM archive_passwords", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);
    for name in ["a.txt", "plain.txt", "b.txt"] {
        assert_eq!(
            fs::read(output.join("mixed").join(name)).unwrap(),
            name.as_bytes()
        );
    }
}

#[tokio::test]
async fn corrupt_and_unsafe_members_do_not_rollback_verified_files_or_recycle_source() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("damage.zip");
    let mut bytes = archive(&[
        ("good.txt", b"good"),
        ("bad.txt", b"bad"),
        ("../escaped.txt", b"unsafe"),
    ]);
    let pos = bytes
        .windows(3)
        .position(|window| window == b"bad")
        .unwrap();
    let data = bytes[pos + 3..]
        .windows(3)
        .position(|window| window == b"bad")
        .unwrap()
        + pos
        + 3;
    bytes[data] ^= 1;
    fs::write(&input, &bytes).unwrap();
    let db = SmartZipDb::in_memory().unwrap();
    let passwords = PasswordService::new(PasswordRepository::new(db.connection()));
    let output = dir.path().join("out");
    let result = SmartZipEngine::default()
        .with_source_recycling(true)
        .with_archive_recycler(std::sync::Arc::new(fs::remove_file))
        .extract(
            &router(),
            &passwords,
            request(vec![input.clone()], &output, vec![]),
            ExtractInteraction::default(),
            ExtractObserver::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        result.status,
        TaskCompletionStatus::Partial,
        "{:?}",
        result.archive_results
    );
    assert_eq!(fs::read(output.join("damage/good.txt")).unwrap(), b"good");
    assert!(!output.join("damage/bad.txt").exists());
    assert!(!output.join("escaped.txt").exists());
    assert_eq!(result.archive_results[0].member_failures.len(), 2);
    assert!(result.archive_results[0]
        .member_failures
        .iter()
        .all(|failure| failure.incomplete_path.is_none()));
    // On retry the intact file counts as useful output, but nothing was
    // republished. A partial result must not authorize recycling.
    let retry = SmartZipEngine::default()
        .with_source_recycling(true)
        .with_archive_recycler(std::sync::Arc::new(fs::remove_file))
        .extract(
            &router(),
            &passwords,
            request(vec![input.clone()], &output, vec![]),
            ExtractInteraction::default(),
            ExtractObserver::default(),
        )
        .await
        .unwrap();
    assert_eq!(retry.status, TaskCompletionStatus::Partial);
    assert_eq!(retry.archive_results[0].incremental, 1);
    assert_eq!(retry.archive_results[0].written, 0);
    assert!(input.exists());
    for limit in [0, 4096] {
        let out = dir.path().join(format!("partial-{limit}"));
        let mut req = request(vec![input.clone()], &out, vec![]);
        req.limits.max_output_bytes = limit;
        let result = SmartZipEngine::default()
            .with_incomplete_retention(true)
            .with_source_recycling(true)
            .with_archive_recycler(std::sync::Arc::new(fs::remove_file))
            .extract(
                &router(),
                &passwords,
                req,
                ExtractInteraction::default(),
                ExtractObserver::default(),
            )
            .await
            .unwrap();
        assert_eq!(result.status, TaskCompletionStatus::Partial);
        let report = &result.archive_results[0];
        assert_eq!(report.written, 1);
        let mut isolated = report
            .member_failures
            .iter()
            .filter_map(|e| e.incomplete_path.as_deref());
        let path = isolated.next().unwrap();
        assert!(isolated.next().is_none());
        assert_eq!(path.file_name().unwrap(), "1-bad.txt.partial");
        assert_eq!(fs::read(path).unwrap(), &bytes[data..data + 3]);
        assert!(!out.join("damage/bad.txt").exists());
        assert_eq!(fs::read(out.join("damage/good.txt")).unwrap(), b"good");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
    }
    assert_eq!(fs::read(input).unwrap(), bytes);
}

#[tokio::test]
async fn collapsed_carrier_is_scanned_and_long_names_incrementally_reuse_the_same_path() {
    let dir = tempfile::tempdir().unwrap();
    let long = format!("{}.txt", "长".repeat(180));
    let nested = archive(&[(&long, b"verified")]);
    let mut carrier = vec![b'x'; 320_000];
    carrier.extend(nested);
    let input = dir.path().join("wrapped.zip");
    fs::write(&input, archive(&[("unknown.bin", &carrier)])).unwrap();
    let db = SmartZipDb::in_memory().unwrap();
    let passwords = PasswordService::new(PasswordRepository::new(db.connection()));
    let output = dir.path().join("out");
    let mut request = request(vec![input], &output, vec![]);
    request.layout_policy = smartzip_engine::layout::OutputLayoutPolicy::FlatSingle;
    let backend = router();
    let engine = SmartZipEngine::default();
    let first = engine
        .extract(
            &backend,
            &passwords,
            request.clone(),
            ExtractInteraction::default(),
            ExtractObserver::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        first.status,
        TaskCompletionStatus::Completed,
        "{:?}",
        first.archive_results
    );
    assert_eq!(first.archive_results.len(), 2);
    let inner = &first.archive_results[1];
    assert_eq!(inner.candidate.embedded_offset, Some(320_000));
    assert_eq!(inner.names[0].original, Path::new(&long));
    let target = output.join(&inner.names[0].relative);
    assert_eq!(target.extension(), Some(std::ffi::OsStr::new("txt")));
    assert_eq!(fs::read(&target).unwrap(), b"verified");
    let next = engine
        .extract(
            &backend,
            &passwords,
            request,
            ExtractInteraction::default(),
            ExtractObserver::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        next.archive_results
            .iter()
            .map(|r| r.incremental)
            .sum::<usize>(),
        2
    );
    assert!(next.processed.is_empty());
    assert_eq!(fs::read(target).unwrap(), b"verified");
}

#[tokio::test]
async fn pause_stops_a_running_member_and_cancel_keeps_verified_output() {
    use smartzip_engine::task_manager::TaskManager;
    use std::{sync::Arc, time::Duration};

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("bulk.zip");
    let mut writer = ZipWriter::new(fs::File::create(&input).unwrap());
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    writer.start_file("verified.txt", options).unwrap();
    writer.write_all(b"done").unwrap();
    writer.start_file("large.bin", options).unwrap();
    let chunk = vec![0x58; 1024 * 1024];
    for _ in 0..256 {
        writer.write_all(&chunk).unwrap();
    }
    writer.finish().unwrap();
    let db = SmartZipDb::in_memory().unwrap();
    let passwords = PasswordService::new(PasswordRepository::new(db.connection()));
    let backend = router();

    for cancel in [false, true] {
        let manager = Arc::new(TaskManager::default());
        let output = dir
            .path()
            .join(if cancel { "cancelled" } else { "resumed" });
        let engine = SmartZipEngine::default().with_task_manager(manager.clone());
        let mut request = request(vec![input.clone()], &output, vec![]);
        request.recursion_limit = Some(0);
        // Force parent admission to make the test independent of filesystem write speed.
        request.limits.min_free_bytes = 1;
        let extraction = engine.extract(
            &backend,
            &passwords,
            request,
            ExtractInteraction::default(),
            ExtractObserver::default(),
        );
        let check = async {
            let staged_size = || -> Option<u64> {
                let staging = fs::read_dir(&output)
                    .ok()?
                    .filter_map(std::result::Result::ok)
                    .find(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".smartzip-")
                    })?;
                fs::metadata(staging.path().join("1"))
                    .ok()
                    .map(|metadata| metadata.len())
            };
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if staged_size().is_some_and(|size| size != 0 && size < 256 * 1024 * 1024) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("native worker must begin the large member");
            let root = manager.snapshot()[0].root_id.clone();
            manager.set_paused(&root, true);
            tokio::time::timeout(Duration::from_secs(8), async {
                while !manager.pause_batch(true) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the worker must park and pending writes drain");
            let paused = staged_size().unwrap();
            assert!(
                paused < 256 * 1024 * 1024,
                "worker reached end despite pause"
            );
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_eq!(staged_size(), Some(paused));
            assert_eq!(fs::read(output.join("bulk/verified.txt")).unwrap(), b"done");
            if cancel {
                manager.cancel(&root);
            } else {
                manager.set_paused(&root, false);
            }
        };
        let (result, ()) = tokio::join!(extraction, check);
        let result = result.unwrap();
        if cancel {
            assert_eq!(result.status, TaskCompletionStatus::Cancelled);
            assert!(!output.join("bulk/large.bin").exists());
        } else {
            assert_eq!(result.status, TaskCompletionStatus::Completed);
            assert_eq!(
                fs::metadata(output.join("bulk/large.bin")).unwrap().len(),
                256 * 1024 * 1024
            );
        }
    }
}

#[tokio::test]
async fn overwrite_answer_does_not_replace_a_different_file_that_appeared_during_prompt() {
    use smartzip_engine::{
        planning::PlanOptions, InteractiveOutputPrompter, OutputCollisionStrategy,
    };
    struct Collision;
    #[async_trait::async_trait]
    impl InteractiveOutputPrompter for Collision {
        async fn prompt(&self, _: PathBuf, target: PathBuf) -> OutputCollisionStrategy {
            fs::write(target, b"external replacement").unwrap();
            OutputCollisionStrategy::Overwrite
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.zip");
    fs::write(&input, archive(&[("data", b"incoming")])).unwrap();
    let output = dir.path().join("out");
    fs::create_dir_all(output.join("input")).unwrap();
    let target = output.join("input/data");
    fs::write(&target, b"initial").unwrap();
    let db = SmartZipDb::in_memory().unwrap();
    let passwords = PasswordService::new(PasswordRepository::new(db.connection()));
    let result = SmartZipEngine::default()
        .with_plan_options(PlanOptions {
            conflict: Some(smartzip_config::Conflict::Ask),
            ..Default::default()
        })
        .extract(
            &router(),
            &passwords,
            request(vec![input], &output, vec![]),
            ExtractInteraction {
                output: Some(&Collision),
                ..Default::default()
            },
            ExtractObserver::default(),
        )
        .await
        .unwrap();
    assert_eq!(result.archive_results[0].written, 0);
    assert_eq!(fs::read(target).unwrap(), b"external replacement");
}

#[tokio::test]
async fn equal_size_is_neither_child_authority_nor_permission_to_destroy_a_source() {
    use smartzip_config::Incremental;
    use smartzip_engine::{layout::OutputLayoutPolicy, planning::PlanOptions};
    let dir = tempfile::tempdir().unwrap();
    let db = SmartZipDb::in_memory().unwrap();
    let passwords = PasswordService::new(PasswordRepository::new(db.connection()));
    let backend = router();
    let payload = |letter: &[u8]| archive(&[("set/game.bin", letter), ("set/data", letter)]);
    let old = payload(b"A");
    let new = payload(b"B");
    assert_eq!(old.len(), new.len());
    for (name, policy) in [("default", None), ("weak", Some(Incremental::Size))] {
        let input = dir.path().join(format!("{name}.zip"));
        fs::write(&input, archive(&[("wrapper/inner.zip", &new)])).unwrap();
        let output = dir.path().join(name);
        fs::create_dir_all(output.join("set")).unwrap();
        fs::write(output.join("inner.zip"), &old).unwrap();
        fs::write(output.join("set/game.bin"), b"A").unwrap();
        fs::write(output.join("set/data"), b"A").unwrap();
        let result = SmartZipEngine::default()
            .with_plan_options(PlanOptions {
                incremental: policy,
                layout: Some(OutputLayoutPolicy::Smart),
                ..Default::default()
            })
            .with_manifest(true)
            .with_source_recycling(true)
            .with_archive_recycler(std::sync::Arc::new(fs::remove_file))
            .extract(
                &backend,
                &passwords,
                request(vec![input.clone()], &output, vec![]),
                ExtractInteraction::default(),
                ExtractObserver::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            result.status,
            TaskCompletionStatus::Completed,
            "{:?}",
            result.archive_results
        );
        assert_eq!(fs::read(output.join("inner.zip")).unwrap(), old);
        for file in ["game.bin", "data"] {
            assert_eq!(fs::read(output.join("set").join(file)).unwrap(), b"A");
        }
        if policy.is_some() {
            assert!(input.exists());
            assert_eq!(result.archive_results.len(), 1);
            let skipped = &result.archive_results[0].manifest.as_ref().unwrap()[0];
            assert_eq!(skipped.status, "size_skipped");
            assert!(!skipped.deliver);
            assert_eq!(fs::read_dir(&output).unwrap().count(), 2);
        } else {
            assert_eq!(result.archive_results.len(), 2);
            assert_eq!(result.archive_results[0].incremental, 0);
            for file in ["game.bin", "data"] {
                assert_eq!(fs::read(output.join("set (2)").join(file)).unwrap(), b"B");
            }
        }
    }
}

#[tokio::test]
async fn selected_wrappers_keep_the_inner_set_and_ignore_but_preserve_sidecars() {
    use smartzip_engine::{
        layout::OutputLayoutPolicy,
        planning::{DestinationIntent, PlanOptions},
    };
    let dir = tempfile::tempdir().unwrap();
    let db = SmartZipDb::in_memory().unwrap();
    let passwords = PasswordService::new(PasswordRepository::new(db.connection()));
    let backend = router();
    let inner = archive(&[("作品/one.txt", b"1"), ("作品/two.txt", b"2")]);
    let input = dir.path().join("outer.zip");
    fs::write(
        &input,
        archive(&[
            ("wrapper/inner.zip", &inner),
            ("wrapper/.DS_Store", b"metadata"),
            ("wrapper/omit.txt", b"not selected"),
        ]),
    )
    .unwrap();
    for (id, layout, destination, name, metadata, expected) in [
        (
            "plain",
            OutputLayoutPolicy::Smart,
            DestinationIntent::Parent,
            None,
            false,
            "作品",
        ),
        (
            "metadata",
            OutputLayoutPolicy::Smart,
            DestinationIntent::Parent,
            None,
            true,
            "作品",
        ),
        (
            "name",
            OutputLayoutPolicy::Smart,
            DestinationIntent::Parent,
            Some("Forced"),
            true,
            "Forced",
        ),
        (
            "exact",
            OutputLayoutPolicy::Smart,
            DestinationIntent::Exact,
            None,
            true,
            "",
        ),
        (
            "flat",
            OutputLayoutPolicy::FlatSingle,
            DestinationIntent::Parent,
            None,
            false,
            "",
        ),
    ] {
        let output = dir.path().join(id);
        let engine = SmartZipEngine::default().with_plan_options(PlanOptions {
            destination,
            name: name.map(str::to_owned),
            layout: Some(layout),
            indices: if metadata { vec![0, 1] } else { vec![0] },
            ..Default::default()
        });
        let req = request(vec![input.clone()], &output, vec![]);
        let preview = engine
            .plan_extraction(&backend, &passwords, req.clone(), Default::default(), None)
            .await
            .unwrap();
        assert!(preview[0].paths[0].nested_pending);
        assert!(preview[0].paths[2].target.is_none());
        let result = engine
            .extract(
                &backend,
                &passwords,
                req,
                Default::default(),
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            result.status,
            TaskCompletionStatus::Completed,
            "{id}: {:?}",
            result.archive_results
        );
        assert_eq!(result.archive_results.len(), 2);
        let parent = output.join(name.unwrap_or(""));
        assert_eq!(fs::read(parent.join("inner.zip")).unwrap(), inner);
        if metadata {
            assert_eq!(fs::read(parent.join(".DS_Store")).unwrap(), b"metadata");
        }
        assert!(!parent.join("omit.txt").exists());
        for (file, bytes) in [("one.txt", b"1"), ("two.txt", b"2")] {
            assert_eq!(
                fs::read(output.join(expected).join(file)).unwrap(),
                bytes,
                "{id}"
            );
        }
    }
}

#[tokio::test]
async fn selected_cleanup_removes_only_the_owned_fully_expanded_child() {
    use smartzip_config::Cleanup;
    use smartzip_engine::{layout::OutputLayoutPolicy, planning::PlanOptions};
    let dir = tempfile::tempdir().unwrap();
    let db = SmartZipDb::in_memory().unwrap();
    let passwords = PasswordService::new(PasswordRepository::new(db.connection()));
    let backend = router();
    let input = dir.path().join("outer.zip");
    let inner = archive(&[("page.txt", b"verified")]);
    let original = archive(&[("inner.zip", &inner), ("omit", b"not selected")]);
    fs::write(&input, &original).unwrap();
    for reused in [false, true] {
        let output = dir.path().join(if reused { "reuse" } else { "fresh" });
        let child = output.join("outer/inner.zip");
        if reused {
            fs::create_dir_all(child.parent().unwrap()).unwrap();
            fs::write(&child, &inner).unwrap();
        }
        let result = SmartZipEngine::default()
            .with_plan_options(PlanOptions {
                layout: Some(OutputLayoutPolicy::Raw),
                indices: vec![0],
                ..Default::default()
            })
            .with_manifest(true)
            .with_nested_cleanup(Cleanup::Delete)
            .with_source_recycling(true)
            .with_archive_recycler(std::sync::Arc::new(fs::remove_file))
            .extract(
                &backend,
                &passwords,
                request(vec![input.clone()], &output, vec![]),
                Default::default(),
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            result.status,
            TaskCompletionStatus::Completed,
            "{:?}",
            result.archive_results
        );
        assert_eq!(fs::read(&input).unwrap(), original);
        assert!(!output.join("outer/omit").exists());
        let root = &result.archive_results[0];
        let item = root
            .manifest
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.index == Some(0))
            .unwrap();
        assert_eq!(item.present, reused);
        assert!(!item.deliver);
        assert_eq!(child.exists(), reused);
        assert_eq!(
            fs::read(output.join("outer/inner/page.txt")).unwrap(),
            b"verified"
        );
        if reused {
            assert_eq!(fs::read(&child).unwrap(), inner);
        }
    }
}

#[tokio::test]
async fn exact_preview_publishes_the_verified_tree_once_or_discards_it() {
    use smartzip_engine::{
        layout::OutputLayoutPolicy,
        planning::{ExactPreview, PlanOptions},
        CompiledRunPolicy,
    };
    use tokio_util::sync::CancellationToken;
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let output = base.join("out");
    fs::create_dir(&output).unwrap();
    let input = base.join("outer.zip");
    let inner = archive(&[("Album/page.txt", b"verified"), ("Album/index", b"list")]);
    let original = archive(&[("inner.zip", &inner), ("extra.txt", b"other")]);
    let mut config = smartzip_config::ResolvedConfig::load(None).unwrap();
    let backend = router();
    let options = PlanOptions {
        layout: Some(OutputLayoutPolicy::Smart),
        ..Default::default()
    };
    for case in [
        "drop",
        "cancel",
        "selection",
        "source",
        "target",
        "stage",
        "stage-swap",
        "parent-swap",
        "scan-limit",
        "budget",
        "publish",
        "chain",
        "siblings",
    ] {
        fs::write(
            &input,
            if case == "siblings" {
                archive(&[("left.zip", &inner), ("right.zip", &inner)])
            } else if case == "chain" {
                archive(&[("inner.zip", &inner)])
            } else {
                original.clone()
            },
        )
        .unwrap();
        config.values.limits.max_output_bytes = if case == "budget" {
            inner.len() as u64
        } else {
            0
        };
        config.values.extraction.cleanup.nested_archives = if case == "siblings" {
            smartzip_config::Cleanup::Keep
        } else {
            smartzip_config::Cleanup::Delete
        };
        let token = CancellationToken::new();
        let result = ExactPreview::prepare(
            &backend,
            &CompiledRunPolicy::compile(config.clone())
                .unwrap()
                .with_scan_read_limit((case == "scan-limit").then_some(0)),
            request(vec![input.clone()], &output, vec![]),
            options.clone(),
            token.clone(),
        )
        .await;
        if matches!(case, "budget" | "scan-limit") {
            assert!(result.is_err(), "{case}");
        } else {
            let preview = result.unwrap();
            assert_eq!(preview.archives(), if case == "siblings" { 3 } else { 2 });
            let plan = preview.plan().clone();
            assert!(!plan.output.exists());
            let page = plan
                .paths
                .iter()
                .find_map(|row| {
                    row.target
                        .as_ref()
                        .filter(|path| path.ends_with("page.txt"))
                })
                .unwrap();
            let stage = fs::read_dir(&output)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            assert!(stage
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".smartzip-preview-"));
            let mut selected = options.clone();
            match case {
                "drop" => {
                    drop(preview);
                    assert!(!stage.exists());
                    continue;
                }
                "parent-swap" | "stage-swap" => {
                    let swapped = if case == "parent-swap" {
                        &output
                    } else {
                        &stage
                    };
                    let moved = base.join("moved");
                    fs::rename(swapped, &moved).unwrap();
                    fs::create_dir_all(&stage).unwrap();
                    let marker = stage.join("unrelated");
                    fs::write(&marker, b"safe").unwrap();
                    assert!(preview.publish(&selected, &output, &token).is_err());
                    assert_eq!(fs::read(marker).unwrap(), b"safe");
                    fs::remove_dir_all(swapped).unwrap();
                    fs::remove_dir_all(moved).unwrap();
                    fs::create_dir_all(&output).unwrap();
                    continue;
                }
                "cancel" => token.cancel(),
                "selection" => selected.exclude.push("extra.txt".into()),
                "source" => fs::write(&input, vec![0; original.len()]).unwrap(),
                "target" => fs::create_dir(&plan.output).unwrap(),
                "stage" => {
                    fs::write(stage.join(page.strip_prefix(&output).unwrap()), b"replaced").unwrap()
                }
                _ => {}
            }
            let staged = stage.join(page.strip_prefix(&output).unwrap());
            #[cfg(unix)]
            let inode = std::os::unix::fs::MetadataExt::ino(&staged.metadata().unwrap());
            let published = preview.publish(&selected, &output, &token);
            assert!(!stage.exists());
            if matches!(case, "publish" | "chain" | "siblings") {
                if case == "siblings" {
                    let pages = plan
                        .paths
                        .iter()
                        .filter(|p| p.target.as_ref().unwrap().ends_with("page.txt"))
                        .count();
                    assert_eq!(pages, 2);
                    for name in ["left.zip", "right.zip"] {
                        assert_eq!(fs::read(plan.output.join(name)).unwrap(), inner);
                    }
                }
                assert_eq!(published.unwrap(), plan.output);
                assert_eq!(fs::read(page).unwrap(), b"verified");
                #[cfg(unix)]
                assert_eq!(
                    inode,
                    std::os::unix::fs::MetadataExt::ino(&page.metadata().unwrap())
                );
                assert!(plan
                    .paths
                    .iter()
                    .all(|row| !row.nested_pending && row.target.as_ref().unwrap().exists()));
                fs::remove_dir_all(&plan.output).unwrap();
            } else {
                assert!(published.is_err(), "{case}");
                if case == "target" {
                    fs::remove_dir(&plan.output).unwrap();
                }
            }
        }
        assert_eq!(fs::read_dir(&output).unwrap().count(), 0, "{case}");
        assert!(input.exists());
    }
}
