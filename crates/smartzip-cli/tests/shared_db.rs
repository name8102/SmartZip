#![cfg(unix)]

use smartzip_db::{password::PasswordRepository, SmartZipDb};
use std::{
    fs,
    io::Write,
    os::unix::fs::{symlink, PermissionsExt},
    process::{Command, Stdio},
};

#[test]
fn independent_processes_share_only_the_provisioned_file() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let path = root.join("history.sqlite");
    let mode = |name: &str| fs::metadata(root.join(name)).unwrap().permissions().mode() & 0o7777;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o2770)).unwrap();
    assert!(SmartZipDb::open_shared(&path, false).is_err());
    assert!(!path.exists());
    drop(SmartZipDb::open(&path).unwrap());
    assert_eq!(mode("history.sqlite"), 0o600);
    assert!(SmartZipDb::open_shared(&path, false).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
    assert!(SmartZipDb::open(&path).is_err());
    let link = root.join("alias");
    symlink(&path, &link).unwrap();
    assert!(SmartZipDb::open_shared(&link, false).is_err());
    for round in 0..2 {
        let mut children = Vec::new();
        for i in 0..6 {
            let mut child = Command::new("sh")
                .args([
                    "-c",
                    r#"umask "$1"; shift; exec "$@""#,
                    "test",
                    if i % 2 == 0 { "0077" } else { "0027" },
                ])
                .arg(env!("CARGO_BIN_EXE_smartzip"))
                .arg("--db")
                .arg(&path)
                .args(["--no-config", "--shared-db", "library"])
                .env("HOME", &root)
                .env("TOKIO_WORKER_THREADS", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            writeln!(
                child.stdin.take().unwrap(),
                r#"{{"op":"add","value":"test-{round}-{i}","source":"fixture"}}"#
            )
            .unwrap();
            children.push(child);
        }
        for child in children {
            let result = child.wait_with_output().unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stdout)
            );
        }
        let db = SmartZipDb::open_shared(&path, false).unwrap();
        assert_eq!(
            PasswordRepository::new(db.connection())
                .ranked_candidates(0)
                .unwrap()
                .len(),
            (round + 1) * 6
        );
        for name in ["history.sqlite", "history.sqlite-wal", "history.sqlite-shm"] {
            assert_eq!(mode(name), 0o660);
        }
    }
}
