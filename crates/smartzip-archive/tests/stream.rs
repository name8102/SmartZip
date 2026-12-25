//! Run with SMARTZIP_7Z_LIBRARY and --include-ignored.
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

fn read(path: &Path, request: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_smartzip-stream"))
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(request).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
#[ignore = "real native runtime"]
fn indexed_stream_preserves_member_boundaries_and_verifies_the_batch() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("input.zip");
    let mut writer = zip::ZipWriter::new(fs::File::create(&path).unwrap());
    for (name, bytes) in [("skip", "skip"), ("a\nb", "plain payload"), ("empty", "")] {
        writer
            .start_file(
                name,
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
        writer.write_all(bytes.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
    let listing = read(&path, b"");
    assert!(listing.status.success());
    assert!(listing.stdout.starts_with(b"SZS1["));
    let catalog: Vec<smartzip_sevenzip::Entry> =
        serde_json::from_slice(&listing.stdout[4..]).unwrap();
    assert_eq!(catalog[1].name, "a\nb");
    let selected = read(&path, b"[1,2]\n");
    assert!(selected.status.success());
    let mut expected = listing.stdout;
    for (i, bytes) in [(1u32, "plain payload"), (2u32, "")] {
        expected.extend(i.to_le_bytes());
        expected.extend((bytes.len() as u64).to_le_bytes());
        expected.extend(bytes.as_bytes());
    }
    assert_eq!(selected.stdout, expected);
    assert!(!read(&path, b"[1,1]\n").status.success());
    let mut corrupt = fs::read(&path).unwrap();
    let start = corrupt
        .windows(13)
        .position(|w| w == b"plain payload")
        .unwrap();
    corrupt[start] ^= 1;
    fs::write(&path, corrupt).unwrap();
    assert!(!read(&path, b"[1]\n").status.success());
}

#[test]
#[cfg(unix)]
#[ignore = "real native runtime; requires 7zz to create a symlink fixture"]
fn refuses_native_posix_symlink() {
    let root = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("target", root.path().join("link")).unwrap();
    let archive = root.path().join("link.7z");
    assert!(Command::new("7zz")
        .current_dir(root.path())
        .args(["a", "-snl", "link.7z", "link"])
        .output()
        .unwrap()
        .status
        .success());
    assert!(!read(&archive, b"").status.success());
}

#[test]
#[ignore = "real native runtime; requires 7zz to create wrapper fixtures"]
fn compressed_tar_is_bounded_even_when_outer_size_is_unknown() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("page"), vec![b'm'; 6000]).unwrap();
    let build = |archive: &str, source: &str| {
        assert!(Command::new("7zz")
            .current_dir(root.path())
            .args(["a", archive, source])
            .output()
            .unwrap()
            .status
            .success());
    };
    build("pages.tar", "page");
    let run = |name: &str, limit: &str| {
        Command::new(env!("CARGO_BIN_EXE_smartzip-stream"))
            .arg(root.path().join(name))
            .args(["--tar-limit", limit])
            .output()
            .unwrap()
    };
    for ext in ["gz", "xz", "bz2"] {
        let name = format!("pages.tar.{ext}");
        build(&name, "pages.tar");
        let output = run(&name, "65536");
        assert!(output.status.success(), "{output:?}");
        let catalog: Vec<smartzip_sevenzip::Entry> =
            serde_json::from_slice(&output.stdout[4..]).unwrap();
        assert_eq!(catalog[0].name, "page");
        assert!(!run(&name, "128").status.success());
    }
}
