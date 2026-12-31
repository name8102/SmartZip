//! Real catalog, preview and extraction, with no UI or history database.
use smartzip_archive::session::{ArchiveSession, OpenOptions};
use smartzip_config::{Conflict, Incremental};
use smartzip_engine::{
    layout::OutputLayoutPolicy,
    planning::{ExtractionPlan, PathConflict, PlanAction, PlanOptions},
};
use std::{fs, io::Write, path::Path};
use tokio_util::sync::CancellationToken;
use zip::{write::SimpleFileOptions, ZipWriter};

async fn archive(path: &Path, items: &[(&str, &[u8])]) -> ArchiveSession {
    let mut writer = ZipWriter::new(fs::File::create(path).unwrap());
    for (name, value) in items {
        if name.ends_with('/') {
            writer
                .add_directory(*name, SimpleFileOptions::default())
                .unwrap();
        } else {
            writer
                .start_file(*name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(value).unwrap();
        }
    }
    drop(writer.finish().unwrap());
    ArchiveSession::open(OpenOptions::local(path).unwrap(), CancellationToken::new())
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn smart_layout_collapses_wrappers_and_cleans_only_incoming_members() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let out = base.join("out");
    let session = archive(
        &base.join("outer.zip"),
        &[
            ("wrap/", b""),
            ("wrap/foo/", b""),
            ("wrap/foo/Album/", b""),
            ("wrap/foo/Album/a.jpg", b"photo"),
            ("wrap/foo/Album/b.jpg", b"picture"),
            ("empty/", b""),
            ("__MACOSX/._cached", b"attr"),
            ("extra.tmp", b"temp"),
        ],
    )
    .await;
    let options = PlanOptions {
        layout: Some(OutputLayoutPolicy::Smart),
        clean_empty: true,
        clean_system: true,
        clean_patterns: vec!["*.tmp".into()],
        ..Default::default()
    };
    let plan = ExtractionPlan::for_session(&session, &out, options).unwrap();
    assert!(!out.exists());
    assert_eq!(
        plan.paths
            .iter()
            .filter(|r| r.action == PlanAction::Directory)
            .count(),
        1
    );
    assert_eq!(plan.output, out.join("Album"));
    let report = plan
        .execute(&session, CancellationToken::new())
        .await
        .unwrap();
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(report.skipped.len(), 5);
    assert_eq!(fs::read(out.join("Album/a.jpg")).unwrap(), b"photo");
    assert_eq!(fs::read(out.join("Album/b.jpg")).unwrap(), b"picture");
    assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
    assert!(base.join("outer.zip").exists());
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn selections_map_directories_and_rename_by_original_index() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let session = archive(
        &root.join("items.zip"),
        &[
            ("dir/", b""),
            ("dir/x.txt", b"one"),
            ("dir/y.txt", b"two"),
            ("dir/p.jpg", b"three"),
            ("other/x.txt", b"other"),
        ],
    )
    .await;
    let opts = PlanOptions {
        indices: vec![0],
        include: vec!["**/*.txt".into()],
        exclude: vec!["**/y.txt".into()],
        relative_to: Some("dir".into()),
        renames: [(1, "custom.txt".into())].into(),
        ..Default::default()
    };
    let out = root.join("out");
    let plan = ExtractionPlan::for_session(&session, &out, opts).unwrap();
    assert_eq!(plan.paths[1].target, Some(out.join("custom.txt")));
    let report = plan
        .execute(&session, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(report.written, vec![out.join("custom.txt")]);
    assert_eq!(fs::read(&report.written[0]).unwrap(), b"one");
    let bad = PlanOptions {
        renames: [(1, "../escape".into())].into(),
        ..Default::default()
    };
    assert!(ExtractionPlan::for_session(&session, &out, bad).is_err());
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn flat_session_batch_shows_collisions_and_never_replaces_source() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let one = archive(
        &root.join("one.zip"),
        &[
            ("foo/test.txt", b"1"),
            ("bar/test.txt", b"2"),
            ("bar/two.zip", b"3"),
        ],
    )
    .await;
    let two = archive(&root.join("two.zip"), &[("other/test.txt", b"4")]).await;
    let plans = ExtractionPlan::for_sessions(
        &[&one, &two],
        &root,
        PlanOptions {
            flatten: true,
            conflict: Some(Conflict::Overwrite),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(plans[0].paths[1].conflicts.contains(&PathConflict::Archive));
    assert!(plans[0].paths[2]
        .conflicts
        .contains(&PathConflict::Protected));
    assert!(plans[1].paths[0].conflicts.contains(&PathConflict::Batch));
    for (plan, session) in plans.iter().zip([&one, &two]) {
        let report = plan
            .execute(session, CancellationToken::new())
            .await
            .unwrap();
        assert!(report.failures.is_empty(), "{report:?}");
        session.validate().unwrap();
    }
    for (name, bytes) in [
        ("test.txt", b"1"),
        ("test (2).txt", b"2"),
        ("test (3).txt", b"4"),
        ("two (2).zip", b"3"),
    ] {
        assert_eq!(fs::read(root.join(name)).unwrap(), bytes);
    }
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn changing_an_existing_file_invalidates_overwrite_and_reuse() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let s = archive(&root.join("sample.zip"), &[("file", b"new")]).await;
    let file = root.join("file");
    let mut opts = PlanOptions {
        destination: smartzip_engine::planning::DestinationIntent::Merge,
        conflict: Some(Conflict::Overwrite),
        incremental: Some(Incremental::Off),
        ..Default::default()
    };
    for action in [
        PlanAction::Write,
        PlanAction::Overwrite,
        PlanAction::Reuse,
        PlanAction::SkipSize,
    ] {
        if action == PlanAction::Reuse {
            fs::write(&file, b"new").unwrap();
            opts.incremental = Some(Incremental::Crc);
        } else if action == PlanAction::SkipSize {
            fs::write(&file, b"old").unwrap();
            opts.incremental = Some(Incremental::Size);
        }
        let plan = ExtractionPlan::for_session(&s, &root, opts.clone()).unwrap();
        assert_eq!(plan.paths[0].action, action);
        fs::write(&file, format!("external {action:?}")).unwrap();
        let report = plan.execute(&s, CancellationToken::new()).await.unwrap();
        assert!(report.failures.contains_key(&0), "{report:?}");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            format!("external {action:?}")
        );
    }
    let mut plan = ExtractionPlan::for_session(&s, &root, opts).unwrap();
    plan.paths[0].target = Some(root.join("changed"));
    assert!(plan.execute(&s, CancellationToken::new()).await.is_err());
    assert!(!root.join("changed").exists());
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn newly_inserted_directory_link_is_not_followed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let s = archive(&root.join("sample.zip"), &[("sub/file", b"safe")]).await;
    let out = root.join("out");
    let opts = PlanOptions {
        destination: smartzip_engine::planning::DestinationIntent::Merge,
        ..Default::default()
    };
    let plan = ExtractionPlan::for_session(&s, &out, opts.clone()).unwrap();
    fs::create_dir(&out).unwrap();
    std::os::unix::fs::symlink(&root, out.join("sub")).unwrap();
    let report = plan.execute(&s, CancellationToken::new()).await.unwrap();
    assert!(report.failures.contains_key(&0));
    assert!(!root.join("file").exists());
    let after = ExtractionPlan::for_session(&s, &out, opts).unwrap();
    assert!(after.paths[0].conflicts.contains(&PathConflict::Disk));
    assert_eq!(after.paths[0].target, Some(out.join("sub (2)/file")));
    assert!(after
        .execute(&s, CancellationToken::new())
        .await
        .unwrap()
        .failures
        .is_empty());
    assert_eq!(fs::read(out.join("sub (2)/file")).unwrap(), b"safe");
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn corrected_catalog_names_are_the_names_on_disk_and_old_plans_expire() {
    use smartzip_core::NameRules;
    use smartzip_encoding::NameTransform;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let s = archive(&root.join("garbled.zip"), &[("caf├⌐.txt", b"hello")]).await;
    let out = root.join("out");
    let opts = PlanOptions {
        destination: smartzip_engine::planning::DestinationIntent::Merge,
        ..Default::default()
    };
    let original = ExtractionPlan::for_session(&s, &out, opts.clone()).unwrap();
    let fixed = s
        .with_name_rules(NameRules {
            catalog_id: None,
            default: None,
            overrides: [(
                0,
                NameTransform::Repair {
                    from: "CP437".into(),
                    to: "UTF-8".into(),
                },
            )]
            .into(),
        })
        .unwrap();
    assert!(original
        .execute(&fixed, CancellationToken::new())
        .await
        .is_err());
    assert!(!out.exists());
    let plan = ExtractionPlan::for_session(&fixed, &out, opts).unwrap();
    assert_eq!(plan.paths[0].target, Some(out.join("café.txt")));
    let report = plan
        .execute(&fixed, CancellationToken::new())
        .await
        .unwrap();
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(fs::read(out.join("café.txt")).unwrap(), b"hello");
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn nfc_and_nfd_collisions_are_visible_and_both_files_survive() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let s = archive(
        &root.join("names.zip"),
        &[("a/café.txt", b"first"), ("b/cafe\u{301}.txt", b"second")],
    )
    .await;
    let out = root.join("out");
    let plan = ExtractionPlan::for_session(
        &s,
        &out,
        PlanOptions {
            flatten: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(plan.paths[1].conflicts.contains(&PathConflict::Normalized));
    let report = plan.execute(&s, CancellationToken::new()).await.unwrap();
    assert_eq!(report.written.len(), 2, "{report:?}");
    assert_eq!(fs::read(out.join("café.txt")).unwrap(), b"first");
    assert_eq!(fs::read(out.join("café (2).txt")).unwrap(), b"second");
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn excluding_one_child_does_not_remove_its_selected_parent_or_restore_all_when_empty() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let session = archive(
        &root.join("src.zip"),
        &[
            ("wrap/", b""),
            ("wrap/first", b"1"),
            ("wrap/second", b"2"),
            ("other", b"3"),
        ],
    )
    .await;
    let out = root.join("dst");
    let mut options = PlanOptions {
        destination: smartzip_engine::planning::DestinationIntent::Merge,
        indices: vec![0],
        omit_indices: [1].into(),
        ..Default::default()
    };
    let plan = ExtractionPlan::for_session(&session, &out, options.clone()).unwrap();
    assert_eq!(plan.paths[1].reason.as_deref(), Some("omitted"));
    plan.execute(&session, CancellationToken::new())
        .await
        .unwrap();
    assert!(!out.join("other").exists());
    assert!(!out.join("wrap/first").exists());
    assert_eq!(fs::read(out.join("wrap/second")).unwrap(), b"2");
    options.indices = vec![1];
    let plan = ExtractionPlan::for_session(&session, &out, options.clone()).unwrap();
    assert!(plan.paths.iter().all(|row| row.target.is_none()));
    options.omit_indices.insert(100);
    assert!(ExtractionPlan::for_session(&session, &out, options).is_err());
}
