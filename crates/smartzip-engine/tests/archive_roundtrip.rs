//! Cross the real writer -> native worker -> engine publication boundary.
#![cfg(unix)]
use smartzip_archive::{
    write::{self, Edit, Source, WriteRequest},
    BackendRouter,
};
use smartzip_core::{EmbeddedScanMode, EncodingMode};
use smartzip_db::{password::PasswordRepository, SmartZipDb};
use smartzip_engine::{
    history::TaskCompletionStatus, layout::OutputLayoutPolicy, ExtractInteraction, ExtractObserver,
    ExtractWorkflowRequest, ExtractWorkflowResult, SmartZipEngine,
};
use smartzip_passwords::{PasswordCandidateRequest, PasswordService};
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

fn create(output: &Path, inputs: Vec<PathBuf>) -> WriteRequest {
    WriteRequest {
        output: output.into(),
        inputs,
        ..Default::default()
    }
}
fn update(output: &Path) -> WriteRequest {
    WriteRequest {
        output: output.into(),
        source: Some(Source::capture(output, None).unwrap()),
        replace: true,
        ..Default::default()
    }
}
async fn save(req: WriteRequest) -> std::io::Result<()> {
    write::execute(req, CancellationToken::new(), |_| {})
        .await
        .map(drop)
}
async fn extract(input: &Path, out: &Path, recycle: bool) -> ExtractWorkflowResult {
    let db = SmartZipDb::in_memory().unwrap();
    let service = PasswordService::new(PasswordRepository::new(db.connection()));
    let router = BackendRouter::from_config(&Default::default()).unwrap();
    SmartZipEngine::default()
        .with_incomplete_retention(true)
        .with_source_recycling(recycle)
        .with_archive_recycler(Arc::new(|_| {
            panic!("must not recycle after a partial write")
        }))
        .extract(
            &router,
            &service,
            ExtractWorkflowRequest {
                inputs: vec![input.into()],
                output_dir: out.into(),
                recursion_limit: None,
                encoding_mode: EncodingMode::Auto,
                scanner: Default::default(),
                password_candidates: PasswordCandidateRequest {
                    manual: vec![],
                    include_empty: true,
                },
                layout_policy: OutputLayoutPolicy::Raw,
                single_root_name_policy: Default::default(),
                embedded_scan_mode: EmbeddedScanMode::Auto,
                force: false,
                limits: Default::default(),
            },
            ExtractInteraction::default(),
            ExtractObserver::default(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn update_then_extract_links_modes_and_dates() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let tree = root.join("tree");
    let child = tree.join("sub");
    let file = child.join("run");
    fs::create_dir_all(&child).unwrap();
    fs::write(&file, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::create_dir(tree.join("empty")).unwrap();
    symlink("sub", tree.join("directory-link")).unwrap();
    symlink("sub/run", tree.join("script-link")).unwrap();
    symlink("../empty", child.join("empty-link")).unwrap();
    let timestamp = UNIX_EPOCH + Duration::from_secs(1700000000);
    for (path, mode) in [(&file, 0o751), (&child, 0o750), (&tree, 0o755)] {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        fs::File::open(path)
            .unwrap()
            .set_modified(timestamp)
            .unwrap();
    }
    for ext in ["zip", "7z", "tar", "tar.zst"] {
        let archive = root.join(format!("archive.{ext}"));
        save(create(&archive, vec![tree.clone()])).await.unwrap();
        let mut req = update(&archive);
        req.edits.push(Edit::Mkdir {
            name: "added".into(),
        });
        save(req).await.unwrap();
        let out = root.join(format!("out-{ext}"));
        let result = extract(&archive, &out, false).await;
        assert_eq!(
            result.status,
            TaskCompletionStatus::Completed,
            "{ext}: {:?}",
            result.archive_results
        );
        let actual = result
            .archive_results
            .last()
            .unwrap()
            .output
            .as_ref()
            .unwrap()
            .join("tree");
        for (name, target) in [
            ("directory-link", "sub"),
            ("script-link", "sub/run"),
            ("sub/empty-link", "../empty"),
        ] {
            assert_eq!(
                fs::read_link(actual.join(name)).unwrap(),
                Path::new(target),
                "{ext}: {name}"
            );
        }
        assert_eq!(
            fs::read(actual.join("script-link")).unwrap(),
            fs::read(&file).unwrap()
        );
        assert!(actual.join("directory-link/empty-link").is_dir());
        for (name, mode) in [("sub/run", 0o751), ("sub", 0o750), ("", 0o755)] {
            let m = fs::metadata(actual.join(name)).unwrap();
            assert_eq!(m.mode() & 0o7777, mode, "{ext}: {name}");
            assert_eq!(m.modified().unwrap(), timestamp, "{ext}: {name}");
        }
    }
}

#[tokio::test]
async fn external_tar_hard_link_is_not_rewritten_as_an_empty_file() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let file = root.join("first");
    fs::write(&file, b"hard link data").unwrap();
    fs::hard_link(&file, root.join("second")).unwrap();
    let zip = root.join("aliases.zip");
    let report = write::execute(
        create(&zip, vec![file, root.join("second")]),
        CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(
        report
            .warnings
            .iter()
            .filter(|w| w.contains("hard-linked"))
            .count(),
        1
    );
    let copied = extract(&zip, &root.join("copies"), false).await;
    assert_eq!(copied.status, TaskCompletionStatus::Completed);
    let copies = copied.archive_results[0].output.as_ref().unwrap();
    for name in ["first", "second"] {
        assert_eq!(fs::read(copies.join(name)).unwrap(), b"hard link data");
    }
    let archive = root.join("aliases.tar");
    assert!(std::process::Command::new("tar")
        .current_dir(root)
        .env("COPYFILE_DISABLE", "1")
        .args(["-cf", "aliases.tar", "first", "second"])
        .status()
        .unwrap()
        .success());
    let before = fs::read(&archive).unwrap();
    let result = extract(&archive, &root.join("out"), false).await;
    assert_eq!(
        result.status,
        TaskCompletionStatus::Completed,
        "{:?}",
        result.archive_results
    );
    let out = result.archive_results[0].output.as_ref().unwrap();
    assert_eq!(fs::read(out.join("second")).unwrap(), b"hard link data");
    assert_eq!(
        fs::metadata(out.join("first")).unwrap().ino(),
        fs::metadata(out.join("second")).unwrap().ino()
    );
    let mut req = update(&archive);
    req.edits.push(Edit::Mkdir {
        name: "added".into(),
    });
    assert!(save(req).await.is_err());
    assert_eq!(fs::read(&archive).unwrap(), before);
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires an isolated 32 MiB SMARTZIP_TEST_SMALL_VOLUME, see docs/archive-roundtrip.md"]
async fn full_volume_never_publishes_a_truncated_replacement_or_recycles_input() {
    let Some(volume) = std::env::var_os("SMARTZIP_TEST_SMALL_VOLUME") else {
        return;
    };
    let volume = PathBuf::from(volume).canonicalize().unwrap();
    assert_eq!(volume.file_name().unwrap(), "mnt");
    assert!(volume
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("smartzip-limit."));
    assert_ne!(
        volume.metadata().unwrap().dev(),
        volume.parent().unwrap().metadata().unwrap().dev()
    );
    let df = std::process::Command::new("df")
        .arg("-k")
        .arg(&volume)
        .output()
        .unwrap();
    let kb = std::str::from_utf8(&df.stdout)
        .unwrap()
        .lines()
        .nth(1)
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!((30000..=32768).contains(&kb));
    let d = tempfile::tempdir().unwrap();
    let limited = tempfile::tempdir_in(volume).unwrap();
    let out = limited.path();
    let first = d.path().join("a-small");
    let large = d.path().join("b-large");
    fs::write(&first, b"first member").unwrap();
    fs::File::create(&large).unwrap().set_len(36 << 20).unwrap();
    for ext in ["zip", "7z"] {
        let path = out.join(format!("original.{ext}"));
        save(create(&path, vec![first.clone()])).await.unwrap();
        let before = fs::read(&path).unwrap();
        let new = out.join(format!("new.{ext}"));
        let mut replace = update(&path);
        replace.inputs = vec![large.clone()];
        for mut req in [create(&new, vec![large.clone()]), replace] {
            req.options.level = Some(0);
            let err = save(req).await.unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::StorageFull, "{err:?}");
            assert_eq!(fs::read(&path).unwrap(), before);
            assert!(!new.exists());
            assert_eq!(fs::read_dir(out).unwrap().count(), 1);
        }
        fs::remove_file(&path).unwrap();
    }
    let archive = d.path().join("extract.zip");
    let mut req = create(&archive, vec![first, large]);
    req.options.level = Some(0);
    save(req).await.unwrap();
    let digest = |p: &Path| {
        blake3::Hasher::new()
            .update_reader(fs::File::open(p).unwrap())
            .unwrap()
            .finalize()
    };
    let source = digest(&archive);
    let result = extract(&archive, out, true).await;
    let extracted = result.archive_results[0].output.as_ref().unwrap();
    assert_eq!(result.status, TaskCompletionStatus::Partial);
    assert_eq!(result.archive_results[0].written, 1);
    assert_eq!(
        result.archive_results[0].error_category.as_deref(),
        Some("no_space")
    );
    assert_eq!(
        result.archive_results[0].member_failures[0].category,
        "no_space"
    );
    assert_eq!(
        fs::read(extracted.join("a-small")).unwrap(),
        b"first member"
    );
    assert!(!extracted.join("b-large").exists());
    assert_eq!(digest(&archive), source);
    assert_eq!(fs::read_dir(out).unwrap().count(), 1);
    assert_eq!(fs::read_dir(extracted).unwrap().count(), 1);
    let retried = extract(&archive, &d.path().join("retry"), false).await;
    assert_eq!(retried.status, TaskCompletionStatus::Completed);
    assert_eq!(
        fs::metadata(
            retried.archive_results[0]
                .output
                .as_ref()
                .unwrap()
                .join("b-large")
        )
        .unwrap()
        .len(),
        36 << 20
    );
}
