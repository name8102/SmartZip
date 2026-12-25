//! Integration tests for the actual helper process, not an in-process fake.
//! Run in the dev shell with: cargo test -p smartzip-archive --test session -- --ignored
use smartzip_archive::session::{
    AccessCost, ArchiveSession, MemberProblem, OpenOptions, MAX_RANGE,
};
use smartzip_core::SmartZipError;
use std::{
    fs,
    io::{Cursor, Write},
    path::Path,
    process::Command,
};
use tokio_util::sync::CancellationToken;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

fn token() -> CancellationToken {
    CancellationToken::new()
}
fn write(path: &Path, entries: &[(&str, &[u8])], stored: bool) {
    let mut z = ZipWriter::new(fs::File::create(path).unwrap());
    for (name, content) in entries {
        let options = SimpleFileOptions::default().compression_method(if stored {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflated
        });
        z.start_file(*name, options).unwrap();
        z.write_all(content).unwrap();
    }
    z.finish().unwrap();
}
async fn open(path: &Path) -> ArchiveSession {
    ArchiveSession::open(OpenOptions::local(path).unwrap(), token())
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn hot_reads_are_scoped_bounded_and_invalidated() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("data.zip");
    write(
        &path,
        &[("1", b"abcdef"), ("2", b"0123"), ("3", b""), ("4", b"\0\n")],
        false,
    );
    let s = open(&path).await;
    assert_eq!(s.access_cost(1).await.unwrap(), AccessCost::Memory);
    assert_eq!(s.prefetch(&[3, 0, 2], token()).await.unwrap(), 3);
    assert_eq!(s.metrics().decode_calls, 1);
    for (index, expected) in [(2, &b""[..]), (0, b"abcdef"), (3, b"\0\n")] {
        let chunk = s.read_range(index, 0, MAX_RANGE, token()).await.unwrap();
        assert!(chunk.eof && chunk.verified);
        assert_eq!(chunk.bytes, expected);
    }
    let r = s.read_range(1, 2, 1, token()).await.unwrap();
    assert_eq!(r.bytes, b"2");
    assert!(!r.eof && r.verified);
    assert_eq!(s.metrics().decoded_bytes, 12);
    assert_eq!(s.metrics().cache_hits, 3);
    assert_eq!(s.metrics().catalogs_opened, 1);
    assert_eq!(s.metrics().workers_started, 1);
    assert!(s.metrics().worker_source_bytes > 0);
    assert!(s.read_range(0, u64::MAX, 1, token()).await.unwrap().eof);
    assert!(s.read_range(0, 0, MAX_RANGE + 1, token()).await.is_err());
    assert!(s.read_complete(0, 5, token()).await.is_err());
    let t = token();
    t.cancel();
    assert!(matches!(
        s.read_range(0, 0, 1, t).await,
        Err(SmartZipError::Cancelled)
    ));
    s.release_idle().await;
    assert_eq!(s.read_complete(0, 8, token()).await.unwrap(), b"abcdef");
    assert_eq!(s.metrics().workers_started, 2);
    assert_eq!(s.metrics().test_calls, 0);
    s.verify(&[0, 3], token()).await.unwrap();
    assert_eq!(s.metrics().test_calls, 1);
    fs::rename(&path, root.path().join("old")).unwrap();
    write(
        &path,
        &[("1", b"ABCDEF"), ("2", b"0123"), ("3", b""), ("4", b"\0\n")],
        false,
    );
    assert!(s.read_range(0, 0, 1, token()).await.is_err());
    assert!(s.stage(&[1], Some(root.path()), token()).await.is_err());
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn range_costs_seeking_and_release() {
    let root = tempfile::tempdir().unwrap();
    let mut data = vec![b'0'; MAX_RANGE + 40];
    data[100..105].copy_from_slice(b"audio");
    for stored in [true, false] {
        let path = root.path().join("media.zip");
        write(&path, &[("video.mp4", &data)], stored);
        let s = open(&path).await;
        assert_eq!(
            s.access_cost(0).await.unwrap(),
            if stored {
                AccessCost::Direct
            } else {
                AccessCost::Materialize
            }
        );
        let p = s.prefix(0, 3, token()).await.unwrap();
        assert!(!p.verified && !p.eof);
        assert_eq!(p.bytes, b"000");
        let tail = s
            .read_range(0, data.len() as u64 - 2, 5, token())
            .await
            .unwrap();
        assert!(tail.eof);
        assert_eq!(tail.bytes, b"00");
        assert_eq!(tail.verified, !stored);
        let mid = s.read_range(0, 100, 5, token()).await.unwrap();
        assert_eq!(mid.bytes, b"audio");
        assert!(!mid.eof);
        let stats = s.metrics();
        if stored {
            assert_eq!(stats.direct_bytes, 10);
            assert_eq!(stats.decode_calls, 0);
            assert_eq!(stats.temporary_bytes_written, 0)
        } else {
            assert_eq!(stats.temporary_bytes_written, data.len() as u64);
            assert_eq!(stats.cache_hits, 1);
        }
        s.release_idle().await;
        let mut options = OpenOptions::local(&path).unwrap();
        options.byte_limit = 4;
        let small = ArchiveSession::open(options, token()).await.unwrap();
        assert!(small.read_range(0, 3, 5, token()).await.is_err());
        assert!(small.stage(&[0], Some(root.path()), token()).await.is_err());
    }
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn all_or_independent_verified_output_and_conflict_races() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("broken.zip");
    write(
        &path,
        &[
            ("x", b"first"),
            ("x/y", b"second"),
            ("x___", b"third"),
            ("xxxx", b"fourth"),
            ("bad", b"damage-here"),
        ],
        true,
    );
    let mut bytes = fs::read(&path).unwrap();
    for (from, to) in [(b"x___" as &[u8], b"x/yz" as &[u8]), (b"xxxx", b"../z")] {
        for i in 0..bytes.len() - from.len() {
            if &bytes[i..i + from.len()] == from {
                bytes[i..i + from.len()].copy_from_slice(to);
            }
        }
    }
    let pos = bytes.windows(11).position(|w| w == b"damage-here").unwrap();
    bytes[pos] ^= 0x10;
    fs::write(&path, &bytes).unwrap();
    let s = open(&path).await;
    assert!(s.stage(&[0, 4], Some(root.path()), token()).await.is_err());
    assert!(s.stage(&[0, 3], Some(root.path()), token()).await.is_err());
    assert!(s.verify(&[4], token()).await.is_err());
    s.verify(&[1], token()).await.unwrap();
    let output = root.path().join("out");
    let batch = s
        .stage_partial(&[4, 3, 2, 1, 0], Some(root.path()), token())
        .await
        .unwrap();
    assert_eq!(batch.members().len(), 3);
    assert!(batch
        .failed()
        .iter()
        .any(|p| p.index == 4 && p.error == MemberProblem::Corrupt));
    assert!(batch
        .failed()
        .iter()
        .any(|p| p.index == 3 && p.error == MemberProblem::InvalidMember));
    assert!(batch.open(4).is_err());
    batch.publish(&output, &token()).unwrap();
    assert_eq!(fs::read(output.join("x (2)")).unwrap(), b"first");
    assert_eq!(fs::read(output.join("x/y")).unwrap(), b"second");
    assert!(!output.join("bad").exists() && !root.path().join("z").exists());
    assert!(s
        .stage_partial(&[0, 0], Some(root.path()), token())
        .await
        .is_err());
    let batch = s.stage(&[0, 1], Some(root.path()), token()).await.unwrap();
    let conflict = root.path().join("new");
    fs::create_dir(&conflict).unwrap();
    assert!(batch.publish(&conflict, &token()).is_err());
    assert!(fs::read_dir(&conflict).unwrap().next().is_none());
    assert!(!fs::read_dir(root.path()).unwrap().any(|e| e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".smartzip-")));
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn known_password_is_private_and_not_a_test_pass() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("private.zip");
    let mut writer = ZipWriter::new(Cursor::new(vec![]));
    let key = "session-fixture-only";
    writer
        .start_file(
            "report",
            SimpleFileOptions::default().with_aes_encryption(zip::AesMode::Aes256, key),
        )
        .unwrap();
    writer.write_all(b"payload").unwrap();
    fs::write(&path, writer.finish().unwrap().into_inner()).unwrap();
    let s = open(&path).await;
    assert!(matches!(
        s.read_range(0, 0, 30, token()).await,
        Err(SmartZipError::PasswordRequired { .. } | SmartZipError::PasswordIndeterminate { .. })
    ));
    let batch = s
        .stage_partial(&[0], Some(root.path()), token())
        .await
        .unwrap();
    assert!(batch.members().is_empty());
    assert_eq!(batch.failed()[0].error, MemberProblem::PasswordRequired);
    let mut options = OpenOptions::local(&path).unwrap();
    options.password = Some(key.into());
    let s = ArchiveSession::open(options, token()).await.unwrap();
    assert!(!format!("{s:?}").contains(key));
    s.stage(&[0], Some(root.path()), token()).await.unwrap();
    let stats = s.metrics();
    assert_eq!(stats.catalogs_opened, 1);
    assert_eq!((stats.test_calls, stats.decode_calls), (0, 1));
    assert_eq!(s.read_complete(0, 16, token()).await.unwrap(), b"payload");
}

#[tokio::test]
#[ignore = "native 7-Zip and 7zz fixture generator"]
async fn solid_window_is_one_verified_decode() {
    let root = tempfile::tempdir().unwrap();
    for i in 0..12 {
        fs::write(
            root.path().join(format!("{i:02}.txt")),
            format!("page {i}").repeat(1024),
        )
        .unwrap()
    }
    let path = root.path().join("comic.7z");
    assert!(Command::new("7zz")
        .current_dir(root.path())
        .args(["a", "-t7z", "-ms=on", "comic.7z", "*.txt"])
        .output()
        .unwrap()
        .status
        .success());
    let s = open(&path).await;
    let keys = s.solid_window(0);
    assert_eq!(keys.len(), 12);
    s.prefetch(&keys, token()).await.unwrap();
    for &index in keys.iter().rev() {
        assert_eq!(
            s.read_complete(index, 8192, token()).await.unwrap(),
            format!("page {index}").repeat(1024).as_bytes()
        );
    }
    assert_eq!(s.metrics().cache_hits, 12);
    assert_eq!(s.metrics().decode_calls, 1);
    assert_eq!(s.metrics().catalogs_opened, 1);
}

#[tokio::test]
#[ignore = "uses 7zz and the native worker"]
async fn scrolling_solid_pages_never_refills_a_cache_hit() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..48 {
        fs::write(dir.path().join(format!("{i:02}.txt")), vec![i as u8; 4096]).unwrap();
    }
    assert!(Command::new("7zz")
        .current_dir(dir.path())
        .args(["a", "-t7z", "-ms=on", "book.7z", "*.txt"])
        .output()
        .unwrap()
        .status
        .success());
    let s = open(&dir.path().join("book.7z")).await;
    for i in 0..48 {
        let read = s.prefetch_preview(i, token()).await.unwrap();
        assert_eq!(read, if i % 12 == 0 { 12 } else { 0 });
        if i % 2 == 0 {
            let clip = s.prefix(i, 1024, token()).await.unwrap();
            assert!(clip.verified && !clip.eof);
            assert_eq!(clip.bytes, vec![i as u8; 1024]);
        } else {
            assert_eq!(
                s.read_complete(i, 4096, token()).await.unwrap(),
                vec![i as u8; 4096]
            );
        }
    }
    assert_eq!(s.metrics().decode_calls, 4);
    for i in (0..48).rev() {
        s.prefetch_preview(i, token()).await.unwrap();
        assert_eq!(
            s.read_complete(i, 4096, token()).await.unwrap(),
            vec![i as u8; 4096]
        );
    }
    assert_eq!(s.metrics().decode_calls, 6);
    assert_eq!(s.metrics().catalogs_opened, 1);
    s.release_idle().await;
    assert_eq!(s.prefetch_preview(47, token()).await.unwrap(), 12);
    assert_eq!(s.prefetch_preview(46, token()).await.unwrap(), 0);
}
