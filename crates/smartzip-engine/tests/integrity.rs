use smartzip_engine::integrity::*;
use std::{
    fs,
    io::{Cursor, Write},
};
use tokio_util::sync::CancellationToken;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

fn token() -> CancellationToken {
    CancellationToken::new()
}

#[test]
fn checksum_roundtrip_with_escaped_names_and_failures() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("source");
    fs::create_dir_all(root.join("子目录")).unwrap();
    let a = root.join("a");
    let b = root.join("子目录/second\nname");
    fs::write(&a, b"123456789").unwrap();
    fs::write(&b, b"").unwrap();
    assert_eq!(
        digest_file(&a, Algorithm::Crc32, &token()).unwrap(),
        "cbf43926"
    );
    assert_eq!(
        digest_file(&b, Algorithm::Sha256, &token()).unwrap(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    for algorithm in [Algorithm::Crc32, Algorithm::Blake3, Algorithm::Sha256] {
        let path = temp.path().join(format!("{algorithm:?}"));
        assert_eq!(
            create_manifest(&root, &path, algorithm, &token()).unwrap(),
            2
        );
        assert!(create_manifest(&root, &path, algorithm, &token()).is_err());
        let result = verify_manifest(&root, &path, &token()).unwrap();
        assert!(result.success());
        assert_eq!(result.algorithm, algorithm);
    }
    fs::write(&a, b"bad").unwrap();
    fs::remove_file(&b).unwrap();
    let report = verify_manifest(&root, &temp.path().join("Sha256"), &token()).unwrap();
    assert!(!report.success());
    assert_eq!(report.files[0].status, FileStatus::Mismatch);
    assert_eq!(report.files[1].status, FileStatus::Missing);
    let cancel = token();
    cancel.cancel();
    assert!(create_manifest(
        &root,
        &temp.path().join("cancelled"),
        Algorithm::Blake3,
        &cancel
    )
    .is_err());
    assert!(!temp.path().join("cancelled").exists());
}

#[cfg(unix)]
#[test]
fn manifest_does_not_follow_links_or_parent_paths() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("source");
    fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink(temp.path(), root.join("other")).unwrap();
    let path = temp.path().join("manifest");
    assert!(create_manifest(&root, &path, Algorithm::Crc32, &token()).is_err());
    fs::write(&path, b"12345678  other/manifest\n").unwrap();
    let report = verify_manifest(&root, &path, &token()).unwrap();
    assert_eq!(report.files[0].status, FileStatus::Unreadable);
    for name in ["../manifest", "/outside", "x/../other", ".", "x//y"] {
        fs::write(&path, format!("12345678  {name}\n")).unwrap();
        assert!(verify_manifest(&root, &path, &token()).is_err());
    }
}

fn archive(items: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, content) in items {
        zip.start_file(
            *name,
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )
        .unwrap();
        zip.write_all(content).unwrap();
    }
    zip.finish().unwrap().into_inner()
}
fn damaged() -> (Vec<u8>, Vec<u8>, usize) {
    let clean = archive(&[
        ("good/a", b"first payload"),
        ("bad/b", b"second payload"),
        ("tail", b"third"),
    ]);
    let mut bad = clean.clone();
    let offset = bad
        .windows(14)
        .position(|w| w == b"second payload")
        .unwrap();
    bad[offset] = b'X';
    (clean, bad, offset)
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn selected_checks_distinguish_header_from_member_and_child_damage() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("bad.zip");
    let (_, bad, _) = damaged();
    fs::write(&path, &bad).unwrap();
    let inputs = std::slice::from_ref(&path);
    let quick = check(
        inputs,
        &CheckOptions {
            quick: true,
            ..Default::default()
        },
        token(),
    )
    .await
    .unwrap();
    assert_eq!(quick.archives[0].status, Status::Headers);
    let selected = check(
        inputs,
        &CheckOptions {
            members: vec![0, 2],
            ..Default::default()
        },
        token(),
    )
    .await
    .unwrap();
    assert!(selected.success(), "{selected:?}");
    assert_eq!(selected.archives[0].unselected, 1);
    let full = check(inputs, &CheckOptions::default(), token())
        .await
        .unwrap();
    assert!(!full.success());
    assert_eq!(
        full.archives[0].members[1].status,
        Status::Corrupt,
        "{full:?}"
    );
    assert_eq!(full.archives[0].members[0].status, Status::Verified);
    let outer = temp.path().join("outer.zip");
    fs::write(
        &outer,
        archive(&[("nested.bin", &bad), ("text.txt", b"not a zip")]),
    )
    .unwrap();
    let inputs = std::slice::from_ref(&outer);
    let recursive = CheckOptions {
        recursive: true,
        ..Default::default()
    };
    let result = check(inputs, &recursive, token()).await.unwrap();
    assert_eq!(result.archives.len(), 2, "{result:?}");
    assert_eq!(result.archives[1].chain[1].to_str().unwrap(), "nested.bin");
    assert_eq!(result.archives[1].status, Status::Corrupt);
    let limited = check(
        inputs,
        &CheckOptions {
            max_depth: 0,
            ..recursive
        },
        token(),
    )
    .await
    .unwrap();
    assert_eq!(limited.archives[1].status, Status::Limit);
    assert!(!limited.success());
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn partial_rescue_never_promotes_unverified_data_and_rechecks_previous_output() {
    let temp = tempfile::tempdir().unwrap();
    let src = temp.path().join("broken.zip");
    let root = temp.path().join("recovered");
    let (clean, bad, _) = damaged();
    fs::write(&src, &bad).unwrap();
    let result = recover(
        &src,
        &root,
        &RecoveryOptions {
            keep_incomplete: true,
            ..Default::default()
        },
        token(),
    )
    .await
    .unwrap();
    assert!(!result.success());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(root.metadata().unwrap().permissions().mode() & 0o077, 0);
    }
    assert_eq!(
        fs::read(root.join("verified/good/a")).unwrap(),
        b"first payload"
    );
    assert!(!root.join("verified/bad/b").exists());
    assert_eq!(result.members[1].status, Status::Corrupt, "{result:?}");
    assert_eq!(
        fs::read(root.join("incomplete/1.partial")).unwrap(),
        b"Xecond payload"
    );
    assert_eq!(fs::read(&src).unwrap(), bad);
    assert!(recover(&src, &root, &RecoveryOptions::default(), token())
        .await
        .is_err());
    fs::write(&src, clean).unwrap();
    fs::write(root.join("verified/tail"), b"other").unwrap();
    let opt = RecoveryOptions {
        retry: true,
        ..Default::default()
    };
    let retry = recover(&src, &root, &opt, token()).await.unwrap();
    assert!(retry.success(), "{retry:?}");
    assert_eq!(retry.members[0].status, Status::Reused);
    assert_eq!(retry.members[2].status, Status::Verified);
    assert_eq!(fs::read(root.join("verified/tail")).unwrap(), b"other");
    assert_eq!(
        fs::read(root.join("retry-000001/verified/bad/b")).unwrap(),
        b"second payload"
    );
    assert_eq!(
        fs::read(root.join("retry-000001/verified/tail")).unwrap(),
        b"third"
    );
    assert!(recover(&src, &root, &opt, token()).await.unwrap().success());
    assert!(!root.join("retry-000002").exists());
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn replacing_a_split_volume_reuses_good_files_only() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("split.zip.001");
    let second = temp.path().join("split.zip.002");
    let root = temp.path().join("salvage");
    let (clean, bad, offset) = damaged();
    fs::write(&first, &bad[..offset]).unwrap();
    fs::write(&second, &bad[offset..]).unwrap();
    let report = recover(&first, &root, &RecoveryOptions::default(), token())
        .await
        .unwrap();
    assert!(!report.success(), "{report:?}");
    assert!(!root.join("incomplete").exists());
    fs::write(&second, &clean[offset..]).unwrap();
    let report = recover(
        &first,
        &root,
        &RecoveryOptions {
            retry: true,
            ..Default::default()
        },
        token(),
    )
    .await
    .unwrap();
    assert!(report.success(), "{report:?}");
    assert_eq!(report.members[0].status, Status::Reused);
    assert_eq!(report.members[1].status, Status::Verified);
    fs::rename(second, temp.path().join("split.zip.003")).unwrap();
    let batch = check(
        &[first, temp.path().join("absent.zip")],
        &Default::default(),
        token(),
    )
    .await
    .unwrap();
    assert_eq!(batch.archives[0].status, Status::Missing, "{batch:?}");
    assert_eq!(batch.archives[1].status, Status::Missing, "{batch:?}");
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn manual_order_is_used_for_cross_directory_volumes() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("arbitrary.file");
    let last = temp.path().join("downloads/not-a-suffix");
    fs::create_dir(last.parent().unwrap()).unwrap();
    let (clean, bad, offset) = damaged();
    fs::write(&first, &bad[..offset]).unwrap();
    fs::write(&last, &bad[offset..]).unwrap();
    let extra = vec![last.clone()];
    let root = temp.path().join("salvage");
    let options = RecoveryOptions {
        volumes: extra.clone(),
        ..Default::default()
    };
    let report = recover(&first, &root, &options, token()).await.unwrap();
    assert_eq!(report.members[1].status, Status::Corrupt);
    fs::write(&last, &clean[offset..]).unwrap();
    let report = recover(
        &first,
        &root,
        &RecoveryOptions {
            retry: true,
            ..options
        },
        token(),
    )
    .await
    .unwrap();
    assert!(report.success(), "{report:?}");
    assert_eq!(report.members[0].status, Status::Reused);
    let checked = check(
        &[first],
        &CheckOptions {
            volumes: extra,
            ..Default::default()
        },
        token(),
    )
    .await
    .unwrap();
    assert!(checked.success(), "{checked:?}");
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn protected_bytes_are_not_recovery_evidence() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("protected.zip");
    let root = temp.path().join("salvage");
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let key = "local-fixture-only";
    zip.start_file(
        "protected",
        SimpleFileOptions::default().with_aes_encryption(zip::AesMode::Aes256, key),
    )
    .unwrap();
    zip.write_all(b"test").unwrap();
    fs::write(&path, zip.finish().unwrap().into_inner()).unwrap();
    let report = check(std::slice::from_ref(&path), &Default::default(), token())
        .await
        .unwrap();
    assert_eq!(
        report.archives[0].status,
        Status::PasswordRequired,
        "{report:?}"
    );
    let opt = RecoveryOptions {
        keep_incomplete: true,
        ..Default::default()
    };
    let blocked = recover(&path, &root, &opt, token()).await.unwrap();
    assert_eq!(blocked.members[0].status, Status::PasswordRequired);
    assert!(!root.join("incomplete").exists());
    assert!(!root.join("verified").exists());
    let accepted = recover(
        &path,
        &root,
        &RecoveryOptions {
            retry: true,
            password: Some(key.into()),
            ..opt
        },
        token(),
    )
    .await
    .unwrap();
    assert!(accepted.success());
    assert!(!fs::read_to_string(root.join("retry-000001/recovery.json"))
        .unwrap()
        .contains(key));
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn missing_zip_directory_recovers_only_locally_verified_records() {
    use smartzip_archive::session::{ArchiveSession, OpenOptions};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("truncated.zip");
    let root = temp.path().join("salvage");
    let (clean, _, _) = damaged();
    let end = clean.windows(4).position(|b| b == b"PK\x01\x02").unwrap();
    fs::write(&path, &clean[..end]).unwrap();
    let session = ArchiveSession::open(OpenOptions::local(&path).unwrap(), token())
        .await
        .unwrap();
    assert!(session
        .stage(&[0, 1, 2], Some(temp.path()), token())
        .await
        .is_err());
    let normal = session
        .stage_partial(&[0, 1, 2], Some(temp.path()), token())
        .await
        .unwrap();
    assert!(normal.members().is_empty());
    let resolved = recover(&path, &root, &Default::default(), token())
        .await
        .unwrap();
    assert!(!resolved.success());
    assert!(
        resolved.members.iter().all(|m| m.status.complete()),
        "{resolved:?}"
    );
    assert!(!resolved.issues.is_empty());
    assert_eq!(
        fs::read(root.join("verified/good/a")).unwrap(),
        b"first payload"
    );
    assert_eq!(fs::read(root.join("verified/tail")).unwrap(), b"third");
}
