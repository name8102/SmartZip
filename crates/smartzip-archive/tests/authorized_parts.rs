use smartzip_archive::session::{ArchiveSession, OpenOptions};
use smartzip_core::ArchiveInput;
use std::{
    fs,
    io::{Cursor, Write},
};
use tokio_util::sync::CancellationToken;

fn sample() -> Vec<u8> {
    let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
    archive
        .start_file(
            "data",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored),
        )
        .unwrap();
    archive.write_all(&[42; 4096]).unwrap();
    archive.finish().unwrap().into_inner()
}

#[test]
fn authorization_is_not_directory_discovery_and_raw_access_remains_explicit() {
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("sample.zip.001");
    let b = d.path().join("sample.zip.002");
    let c = d.path().join("sample.zip.003");
    let data = sample();
    fs::write(&a, &data[..128]).unwrap();
    fs::write(&b, &data[128..256]).unwrap();
    fs::write(&c, &data[256..]).unwrap();
    assert!(matches!(
        OpenOptions::authorized(vec![a.clone()]),
        Err(smartzip_core::SmartZipError::IncompleteVolumes { .. })
    ));
    assert!(OpenOptions::authorized(vec![a.clone(), c.clone()]).is_err());
    let full = OpenOptions::authorized(vec![c.clone(), a.clone(), b.clone()]).unwrap();
    assert_eq!(full.input.path, a.canonicalize().unwrap());
    assert_eq!(full.input.volumes.len(), 3);
    assert_eq!(OpenOptions::local(&b).unwrap().input, full.input);
    fs::remove_file(&b).unwrap();
    assert!(OpenOptions::local(&a).is_err());
    let raw = OpenOptions::new(ArchiveInput {
        path: a,
        offset: 0,
        length: None,
        volumes: Default::default(),
    });
    assert!(raw.input.volumes.is_empty());
}

#[test]
fn wildly_sparse_claims_have_bounded_missing_path_diagnostics() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("movie.part4294967294.rar");
    fs::write(&path, b"Rar!\x1a\x07\0").unwrap();
    let set = smartzip_archive::volumes::VolumeSet::collect(&path).unwrap();
    assert!(set.ambiguous);
    assert!(set.missing.len() <= 10001);
}

#[tokio::test]
#[ignore = "native 7-Zip and worker"]
async fn a_complete_zip_remains_editable_but_a_carrier_and_renamed_parts_are_read_only() {
    let d = tempfile::tempdir().unwrap();
    let data = sample();
    let file = d.path().join("archive.zip");
    fs::write(&file, &data).unwrap();
    let mut standard = OpenOptions::local(&file).unwrap();
    standard.input.length = Some(data.len() as u64);
    let session = ArchiveSession::open(standard, CancellationToken::new())
        .await
        .unwrap();
    session.write_source().unwrap().check().unwrap();
    let carrier = d.path().join("photo.jpg");
    let mut wrapped = b"carrier".to_vec();
    wrapped.extend_from_slice(&data);
    fs::write(&carrier, wrapped).unwrap();
    let options = OpenOptions::new(ArchiveInput {
        path: carrier,
        offset: 7,
        length: Some(data.len() as u64),
        volumes: Default::default(),
    });
    let session = ArchiveSession::open(options, CancellationToken::new())
        .await
        .unwrap();
    assert!(session.write_source().is_err());
    for renamed in [true, false] {
        let a = d.path().join(if renamed {
            "first.png"
        } else {
            "archive.zip.001"
        });
        let b = d.path().join(if renamed {
            "tail.png"
        } else {
            "archive.zip.002"
        });
        fs::write(&a, &data[..1024]).unwrap();
        fs::write(&b, &data[1024..]).unwrap();
        let session = ArchiveSession::open(
            OpenOptions::authorized(vec![a, b]).unwrap(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        if renamed {
            assert!(session.write_source().is_err());
        } else {
            let source = session.write_source().unwrap();
            assert_eq!(source.remaining_volumes.len(), 1);
            source.check().unwrap();
        }
    }
}
