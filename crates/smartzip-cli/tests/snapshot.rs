use serde_json::Value;
use smartzip_db::{bridge, schema, SmartZipDb};
use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};

fn run(root: &Path, args: &[&str], code: i32) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_smartzip"))
        .current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("XDG_DATA_HOME", root)
        .env_remove("SMARTZIP_CONFIG")
        .env("SMARTZIP_7Z_LIBRARY", root.join("missing_backend"))
        .env("SMARTZIP_ARCHIVE_WORKER", root.join("missing_worker"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    for buf in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(buf).contains("private-test-credential"));
    }
    assert_eq!(
        out.status.code(),
        Some(code),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

#[test]
fn online_backup_and_same_device_offline_move_use_no_decoder_or_real_state() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src = root.join("source.db");
    let mut db = SmartZipDb::open(&src).unwrap();
    bridge::start(db.connection_mut(), false).unwrap();
    db.connection()
        .execute(
            "INSERT INTO passwords(value,source) VALUES('private-test-credential','test')",
            [],
        )
        .unwrap();
    let backup = run(
        root,
        &[
            "--db",
            "source.db",
            "backup",
            "private snapshot.db",
            "--json",
        ],
        0,
    );
    let doc: Value = serde_json::from_slice(&backup.stdout).unwrap();
    assert_eq!(doc["command"], "backup");
    assert_eq!(doc["exit_code"], 0);
    assert_eq!(doc["version"], schema::LATEST_VERSION);
    assert_eq!(doc["sync_configured"], true);
    assert_eq!(
        doc["bytes"],
        root.join("private snapshot.db").metadata().unwrap().len()
    );
    assert!(backup.stderr.is_empty());
    let held = run(
        root,
        &[
            "--db",
            "source.db",
            "migrate",
            "new.db",
            "--same-device",
            "--json",
        ],
        1,
    );
    assert!(
        serde_json::from_slice::<Value>(&held.stdout).unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("busy")
    );
    assert!(!root.join("new.db").exists());
    drop(db);
    run(root, &["--db", "source.db", "migrate", "new.db"], 2);
    run(root, &["migrate", "new.db", "--same-device"], 1);
    assert!(!root.join("new.db").exists());
    let migrated = run(
        root,
        &[
            "--db",
            "private snapshot.db",
            "migrate",
            "new.db",
            "--same-device",
            "--json",
        ],
        0,
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&migrated.stdout).unwrap()["command"],
        "migrate"
    );
    let saved = fs::read(root.join("new.db")).unwrap();
    run(
        root,
        &[
            "--db",
            "source.db",
            "migrate",
            "new.db",
            "--same-device",
            "--json",
        ],
        1,
    );
    assert!(saved == fs::read(root.join("new.db")).unwrap());
    let new = SmartZipDb::open_read_only(root.join("new.db")).unwrap();
    assert_eq!(
        new.connection()
            .query_row("SELECT count(*) FROM passwords", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn rejects_missing_sources_stateless_and_unrelated_files_without_creating_state() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    run(root, &["--db", "missing.db", "backup", "out", "--json"], 1);
    run(
        root,
        &[
            "--db",
            "missing.db",
            "migrate",
            "out",
            "--same-device",
            "--json",
        ],
        1,
    );
    assert_eq!(root.read_dir().unwrap().count(), 0);
    fs::write(root.join("foreign.db"), b"private-test-credential").unwrap();
    let failed = run(root, &["--db", "foreign.db", "backup", "out", "--json"], 1);
    let doc: Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(doc["status"], "failed");
    assert_eq!(doc["exit_code"], 1);
    assert!(!root.join("out").exists());
    drop(SmartZipDb::open(root.join("valid.db")).unwrap());
    run(
        root,
        &["--db", "valid.db", "--stateless", "backup", "out"],
        1,
    );
    assert!(!root.join("out").exists());
    fs::write(
        root.join("config.toml"),
        format!("[state]\ndatabase={:?}\n", root.join("valid.db")),
    )
    .unwrap();
    run(root, &["--config", "config.toml", "backup", "out"], 0);
    assert!(root.join("out").is_file());
}
