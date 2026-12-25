//! Native writer end-to-end tests: cargo test -p smartzip-archive --test write -- --include-ignored
use smartzip_archive::write::*;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

fn token() -> CancellationToken {
    CancellationToken::new()
}
fn source(path: &Path) -> Source {
    Source::capture(path, None).unwrap()
}
fn create(path: &Path, inputs: Vec<PathBuf>) -> WriteRequest {
    WriteRequest {
        output: path.into(),
        inputs,
        ..Default::default()
    }
}
fn update(path: &Path, edits: Vec<Edit>) -> WriteRequest {
    WriteRequest {
        source: Some(source(path)),
        output: path.into(),
        edits,
        replace: true,
        ..Default::default()
    }
}
async fn save(req: WriteRequest) -> io::Result<WriteReport> {
    execute(req, token(), |_| {}).await
}
async fn read(path: &Path) -> Manifest {
    verified_manifest(source(path), token()).await.unwrap()
}
fn member<'a>(m: &'a Manifest, name: &str) -> &'a Member {
    m.members
        .iter()
        .find(|m| m.name == name)
        .unwrap_or_else(|| panic!("missing {name} in {:?}", m.members))
}
fn id(m: &Manifest, name: &str) -> u32 {
    member(m, name).original_index.unwrap()
}
fn check(m: &Member, bytes: &[u8]) {
    assert_eq!(m.size, bytes.len() as u64);
    assert_eq!(
        m.blake3.as_deref(),
        Some(blake3::hash(bytes).to_hex().as_str())
    );
}

#[test]
fn edit_groups_and_preset_boundaries() {
    let mut h = EditHistory::default();
    let changes = vec![Edit::Delete { index: 0 }, Edit::Delete { index: 1 }];
    h.push(changes.clone());
    assert!(h.undo());
    assert!(h.edits().is_empty());
    assert!(h.redo());
    assert_eq!(h.edits(), changes);
    assert!(h.undo());
    h.push(vec![Edit::Mkdir { name: "new".into() }]);
    assert!(!h.can_redo());
    let opt = WriteOptions {
        format: "7z".into(),
        solid: Some(true),
        level: Some(7),
        password: Some("not-persisted".into()),
        comment: Some("local".into()),
        prefix: "photos".into(),
        include: vec!["**/*.jpg".into(), "/private/file".into()],
        ..Default::default()
    };
    let value = opt.preset();
    for secret in ["not-persisted", "local", "photos", "private"] {
        assert!(!value.to_string().contains(secret));
    }
    let loaded = WriteOptions::from_preset(value.clone()).unwrap();
    assert_eq!(loaded.level, Some(7));
    assert_eq!(loaded.include, vec!["**/*.jpg"]);
    assert!(loaded.password.is_none());
    for name in [
        "password",
        "source",
        "decrypt",
        "prefix",
        "files_only",
        "max_unpacked_bytes",
        "overwrite",
    ] {
        let mut v = value.clone();
        v[name] = serde_json::json!(true);
        assert!(WriteOptions::from_preset(v).is_err());
    }
    assert!(WriteOptions::from_preset(serde_json::json!({"include":["../secret"]})).is_err());
    assert!(
        WriteOptions::from_preset(serde_json::json!({"properties":{"p":"not-a-setting"}})).is_err()
    );
    assert!(
        WriteOptions::from_preset(serde_json::json!({"method":"file:///private/file"})).is_err()
    );
}

#[test]
fn all_batch_groupings_are_unambiguous() {
    let d = tempdir().unwrap();
    let dir = d.path();
    for folder in ["a", "b"] {
        fs::create_dir(dir.join(folder)).unwrap();
    }
    let paths = ["a/1", "a/2", "b/2"].map(|s| dir.join(s));
    for path in &paths {
        fs::write(path, []).unwrap();
    }
    let opt = WriteOptions {
        format: "zip".into(),
        ..Default::default()
    };
    let plans = plan_batch(
        paths.to_vec(),
        &dir.join("all.zip"),
        Grouping::Together,
        opt.clone(),
    )
    .unwrap();
    assert_eq!(plans.len(), 1);
    let plans = plan_batch(paths.to_vec(), dir, Grouping::ByDirectory, opt.clone()).unwrap();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[0].inputs.len(), 2);
    assert_eq!(plans[1].output, dir.join("b.zip"));
    assert!(plan_batch(paths.to_vec(), dir, Grouping::Separate, opt.clone()).is_err());
    let plans = plan_batch_named(
        paths.to_vec(),
        dir,
        Grouping::Separate,
        opt.clone(),
        "{index}_{name}.{format}",
    )
    .unwrap();
    assert_eq!(plans.len(), 3);
    assert_eq!(plans[1].output, dir.join("2_2.zip"));
    for template in ["../{name}", ".", "..", "/dir", ""] {
        assert!(plan_batch_named(
            paths.to_vec(),
            dir,
            Grouping::Separate,
            opt.clone(),
            template
        )
        .is_err());
    }
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn all_formats_round_trip_real_data_and_attributes() {
    let d = tempdir().unwrap();
    let folder = d.path().join("目录🌏");
    fs::create_dir_all(folder.join("empty")).unwrap();
    let file = folder.join("script");
    let content = b"#!/bin/sh\necho test\n";
    fs::write(&file, content).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o751)).unwrap();
    }
    for caps in CAPABILITIES {
        let path = d.path().join(format!("out.{}", caps.format));
        let inputs = if caps.single {
            vec![file.clone()]
        } else {
            vec![folder.clone()]
        };
        let mut req = create(&path, inputs);
        req.options.level = caps.levels.map(|_| 3);
        let report = save(req)
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", caps.format));
        assert_eq!(report.bytes, fs::metadata(&path).unwrap().len());
        let m = read(&path).await;
        assert_eq!(m.format, caps.format);
        let f = if caps.single {
            &m.members[0]
        } else {
            assert!(member(&m, "目录🌏/empty").directory);
            member(&m, "目录🌏/script")
        };
        check(f, content);
        if !caps.single && caps.format != "wim" {
            assert!(f.modified.is_some());
            #[cfg(unix)]
            assert_eq!(f.unix_mode.unwrap() & 0o777, 0o751);
        }
    }
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn staged_edit_is_one_save_with_real_rename_copy_replace_add_delete_and_convert() {
    let d = tempdir().unwrap();
    let root = d.path();
    let files = ["a", "b", "c", "unchanged"].map(|s| root.join(s));
    for file in &files {
        fs::write(file, file.file_name().unwrap().to_str().unwrap()).unwrap();
    }
    let extra = root.join("local");
    fs::create_dir(&extra).unwrap();
    fs::write(extra.join("inside"), b"new contents").unwrap();
    for format in ["zip", "7z"] {
        let path = root.join(format!("old.{format}"));
        let mut req = create(&path, files.to_vec());
        req.options.solid = (format == "7z").then_some(true);
        req.options.comment = (format == "zip").then(|| "初始".into());
        save(req).await.unwrap();
        let original = fs::read(&path).unwrap();
        let m = read(&path).await;
        let mut history = EditHistory::default();
        history.push(vec![
            Edit::Rename {
                index: id(&m, "a"),
                name: "dir/renamed".into(),
            },
            Edit::Copy {
                index: id(&m, "a"),
                name: "dir/copy".into(),
            },
            Edit::Replace {
                index: id(&m, "b"),
                path: extra.join("inside"),
            },
            Edit::Delete { index: id(&m, "c") },
            Edit::Mkdir { name: "dir".into() },
            Edit::Add {
                path: extra.clone(),
                name: "other".into(),
            },
        ]);
        let mut req = update(&path, history.edits());
        if format == "zip" {
            assert_eq!(m.comment.as_deref(), Some("初始"));
            req.options.comment = Some("保存后".to_owned());
        }
        let expected = preview(req.clone(), token()).await.unwrap();
        assert_eq!(fs::read(&path).unwrap(), original);
        let mut low = req.clone();
        low.options.max_unpacked_bytes = Some(0);
        assert!(save(low).await.is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        save(req).await.unwrap();
        let updated = read(&path).await;
        assert_eq!(updated.members.len(), expected.members.len());
        if format == "zip" {
            assert_eq!(updated.comment.as_deref(), Some("保存后"))
        }
        check(member(&updated, "dir/renamed"), b"a");
        check(member(&updated, "dir/copy"), b"a");
        check(member(&updated, "b"), b"new contents");
        check(member(&updated, "other/inside"), b"new contents");
        check(member(&updated, "unchanged"), b"unchanged");
        assert!(!updated.members.iter().any(|m| m.name == "c"));
        let dest = root.join(format!("new.{format}.tar.zst"));
        save(WriteRequest {
            source: Some(source(&path)),
            output: dest.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
        let cmp = compare(source(&path), source(&dest), token())
            .await
            .unwrap();
        assert_eq!(cmp.equal, updated.members.len());
        assert!(cmp.differences.is_empty());
        assert_eq!(fs::read(extra.join("inside")).unwrap(), b"new contents");
    }
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn never_replace_new_changed_or_cancelled_destinations() {
    let d = tempdir().unwrap();
    let root = d.path();
    let input = root.join("original");
    let path = root.join("archive.zip");
    fs::write(&input, vec![42; 4096]).unwrap();
    let req = create(&path, vec![input.clone()]);
    let result = execute(req.clone(), token(), |_| {
        let _ = fs::File::create_new(&path).map(|mut f| f.write_all(b"external").unwrap());
    })
    .await;
    assert!(result.is_err());
    assert_eq!(fs::read(&path).unwrap(), b"external");
    assert!(save(req.clone()).await.is_err());
    fs::remove_file(&path).unwrap();
    save(req.clone()).await.unwrap();
    let original = fs::read(&path).unwrap();
    let change = update(
        &path,
        vec![Edit::Mkdir {
            name: "added".into(),
        }],
    );
    let cancel = token();
    let err = execute(change.clone(), cancel.clone(), |_| cancel.cancel())
        .await
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert_eq!(fs::read(&path).unwrap(), original);
    let previous = root.join("backup");
    fs::rename(&path, &previous).unwrap();
    fs::write(&path, b"external").unwrap();
    assert!(save(change).await.is_err());
    assert_eq!(fs::read(&path).unwrap(), b"external");
    assert_eq!(fs::read(&previous).unwrap(), original);
    assert!(
        save(create(&root.join("inside.zip"), vec![root.to_path_buf()]))
            .await
            .is_err()
    );
    assert!(!fs::read_dir(root).unwrap().any(|v| v
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".smartzip-save-")));
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn split_resize_rejoin_and_preserve_unrelated_tail() {
    let d = tempdir().unwrap();
    let root = d.path();
    let file = root.join("data");
    let base = root.join("archive.7z");
    let bytes: Vec<_> = (0..=255).cycle().take(4096).collect();
    fs::write(&file, &bytes).unwrap();
    let mut req = create(&base, vec![file]);
    req.options.volume_bytes = Some(512);
    req.options.level = Some(0);
    let group = save(req).await.unwrap().outputs;
    assert!(group.len() > 2);
    check(member(&read(&group[0]).await, "data"), &bytes);
    let mut req = update(&group[0], vec![]);
    req.options.volume_bytes = Some(2048);
    let resized = save(req).await.unwrap().outputs;
    assert!(resized.len() < group.len());
    assert!(!group.last().unwrap().exists());
    let mut join = update(&resized[0], vec![]);
    join.output = base.clone();
    join.replace = false;
    save(join).await.unwrap();
    check(member(&read(&base).await, "data"), &bytes);
    let unrelated = base.with_extension(format!("7z.{:03}", resized.len() + 1));
    fs::write(&unrelated, b"unrelated").unwrap();
    let mut replace = update(&resized[0], vec![]);
    replace.options.volume_bytes = Some(1024);
    assert!(save(replace).await.is_err());
    assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated");
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn encrypted_updates_require_explicit_decryption_for_plain_formats() {
    let d = tempdir().unwrap();
    let root = d.path();
    let file = root.join("data");
    fs::write(&file, b"private").unwrap();
    for format in ["zip", "7z"] {
        let path = root.join(format!("encrypted.{format}"));
        let mut req = create(&path, vec![file.clone()]);
        req.options.password = Some("example-known".into());
        req.options.encrypt_headers = (format == "7z").then_some(true);
        save(req).await.unwrap();
        let mut req = update(
            &path,
            vec![Edit::Mkdir {
                name: "extra".into(),
            }],
        );
        req.source.as_mut().unwrap().password = Some("example-known".into());
        req.options.password = Some("example-rotated".into());
        save(req).await.unwrap();
        let input = Source::capture(&path, Some("example-rotated".into())).unwrap();
        let m = verified_manifest(input.clone(), token()).await.unwrap();
        check(member(&m, "data"), b"private");
        let plain = path.with_extension(format!("{format}.tar"));
        let mut convert = WriteRequest {
            source: Some(input),
            output: plain.clone(),
            ..Default::default()
        };
        assert!(save(convert.clone()).await.is_err());
        assert!(!plain.exists());
        convert.options.decrypt = true;
        save(convert).await.unwrap();
        check(member(&read(&plain).await, "data"), b"private");
    }
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn duplicate_zip_names_require_explicit_member_indices() {
    use zip::{write::SimpleFileOptions, ZipWriter};
    let d = tempdir().unwrap();
    let path = d.path().join("duplicates.zip");
    let mut z = ZipWriter::new(io::Cursor::new(Vec::new()));
    for (name, content) in [("same", b"first".as_slice()), ("twin", b"second")] {
        z.start_file(name, SimpleFileOptions::default()).unwrap();
        z.write_all(content).unwrap();
    }
    let mut bytes = z.finish().unwrap().into_inner();
    // zip::ZipWriter forbids duplicate names. Give both local and central
    // records the same name without altering the data or CRCs.
    for i in 0..bytes.len() - 4 {
        if &bytes[i..i + 4] == b"twin" {
            bytes[i..i + 4].copy_from_slice(b"same");
        }
    }
    fs::write(&path, &bytes).unwrap();
    let m = read(&path).await;
    assert_eq!(m.members[0].name, m.members[1].name);
    assert!(save(update(
        &path,
        vec![Edit::Mkdir {
            name: "unused".into()
        }]
    ))
    .await
    .is_err());
    assert_eq!(fs::read(&path).unwrap(), bytes);
    save(update(
        &path,
        vec![Edit::Rename {
            index: 1,
            name: "second".into(),
        }],
    ))
    .await
    .unwrap();
    let updated = read(&path).await;
    check(member(&updated, "same"), b"first");
    check(member(&updated, "second"), b"second");
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn input_filters_and_update_modes_keep_the_expected_files() {
    let d = tempdir().unwrap();
    let root = d.path();
    let path = root.join("filtered.zip");
    let folder = root.join("folder");
    fs::create_dir_all(folder.join("temp")).unwrap();
    for name in ["keep.txt", "skip.txt", "skip.pdf", "temp/debug.txt"] {
        fs::write(folder.join(name), name).unwrap();
    }
    let mut req = create(&path, vec![folder.clone()]);
    req.options.include = vec!["**/*.txt".into()];
    req.options.exclude = vec!["**/temp".into(), "**/skip*".into()];
    req.options.prefix = "dir".into();
    req.options.contents_only = true;
    save(req).await.unwrap();
    let m = read(&path).await;
    assert_eq!(m.members.len(), 1);
    check(member(&m, "dir/keep.txt"), b"keep.txt");
    let new = folder.join("new");
    fs::write(&new, b"later").unwrap();
    let keep = folder.join("keep.txt");
    fs::write(&keep, b"updated").unwrap();
    let mut req = update(&path, vec![]);
    req.inputs = vec![keep.clone(), new.clone()];
    req.options.prefix = "dir".into();
    req.options.update = UpdateMode::ExistingOnly;
    save(req).await.unwrap();
    let m = read(&path).await;
    assert_eq!(m.members.len(), 1);
    check(member(&m, "dir/keep.txt"), b"updated");
    fs::write(&keep, b"different").unwrap();
    let mut req = update(&path, vec![]);
    req.inputs = vec![keep.clone(), new];
    req.options.prefix = "dir".into();
    req.options.update = UpdateMode::NewOnly;
    save(req).await.unwrap();
    let m = read(&path).await;
    check(member(&m, "dir/keep.txt"), b"updated");
    check(member(&m, "dir/new"), b"later");
    fs::File::open(&keep)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(100))
        .unwrap();
    let mut req = update(&path, vec![]);
    req.inputs = vec![keep];
    req.options.prefix = "dir".into();
    req.options.update = UpdateMode::Newer;
    save(req).await.unwrap();
    check(member(&read(&path).await, "dir/keep.txt"), b"updated");
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn relative_links_are_links_and_unsafe_targets_are_never_read() {
    use std::os::unix::fs::symlink;
    let d = tempdir().unwrap();
    let root = d.path();
    let folder = root.join("folder");
    fs::create_dir_all(folder.join("dir")).unwrap();
    fs::write(folder.join("text"), b"data").unwrap();
    symlink("../text", folder.join("dir/link")).unwrap();
    for format in ["zip", "7z", "tar", "tar.zst"] {
        let path = root.join(format!("links.{format}"));
        save(create(&path, vec![folder.clone()])).await.unwrap();
        save(update(
            &path,
            vec![Edit::Mkdir {
                name: "empty".into(),
            }],
        ))
        .await
        .unwrap();
        let m = read(&path).await;
        let link = member(&m, "folder/dir/link");
        assert!(link.symlink);
        check(link, b"../text");
    }
    fs::write(root.join("sensitive"), b"not selected").unwrap();
    symlink("../sensitive", folder.join("unsafe")).unwrap();
    let path = root.join("unsafe.zip");
    assert!(save(create(&path, vec![folder])).await.is_err());
    assert!(!path.exists());
}
