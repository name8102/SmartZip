use rusqlite::Connection;
use smartzip_db::{bridge, schema, DbError, SmartZipDb};
use std::{
    fs,
    path::Path,
    sync::{Arc, Barrier},
    thread,
    time::Duration,
};

fn private_snapshot(path: &Path) {
    let metadata = path.symlink_metadata().unwrap();
    assert!(metadata.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert_eq!(metadata.nlink(), 1);
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        assert!(!path
            .with_file_name(format!(
                "{}{suffix}",
                path.file_name().unwrap().to_str().unwrap()
            ))
            .exists());
    }
    let db = Connection::open(path).unwrap();
    assert_eq!(
        db.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "delete"
    );
}

#[test]
fn wal_reader_gets_only_committed_data_and_a_self_contained_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let db = SmartZipDb::open(&path).unwrap();
    db.connection().execute_batch("PRAGMA wal_autocheckpoint=0; INSERT INTO passwords(value,source) VALUES('committed','fixture');").unwrap();
    assert!(dir.path().join("state.db-wal").metadata().unwrap().len() > 0);
    let current = dir.path().join("current snapshot.db");
    let backup = db.backup(&current).unwrap();
    assert_eq!(backup.bytes, current.metadata().unwrap().len());
    assert_eq!(backup.version, schema::LATEST_VERSION);
    assert!(!backup.sync_configured);
    db.connection().execute_batch("BEGIN IMMEDIATE; INSERT INTO passwords(value,source) VALUES('not committed','fixture');").unwrap();
    assert!(db.backup(dir.path().join("never.db")).is_err());
    let online = dir.path().join("online.db");
    SmartZipDb::backup_file(&path, &online).unwrap();
    db.connection().execute_batch("ROLLBACK").unwrap();
    drop(db);
    for copy in [current, online] {
        private_snapshot(&copy);
        let copy = SmartZipDb::open_read_only(&copy).unwrap();
        assert_eq!(
            copy.connection()
                .query_row(
                    "SELECT count(*),value='committed' FROM passwords",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?))
                )
                .unwrap(),
            (1, true)
        );
    }
}

#[test]
fn offline_move_requires_quiescence_and_preserves_sync_intent() {
    let t = tempfile::tempdir().unwrap();
    let source = t.path().join("old.db");
    let dest = t.path().join("new.db");
    let mut db = SmartZipDb::open(&source).unwrap();
    bridge::start(db.connection_mut(), false).unwrap();
    db.connection()
        .execute_batch("INSERT INTO passwords(value,source) VALUES('local','fixture');")
        .unwrap();
    fn state(db: &Connection) -> (String, i64, i64) {
        db.query_row(
            "SELECT node,cursor,(SELECT count(*) FROM sz_out) FROM sz_state",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    }
    let before = state(db.connection());
    assert!(before.2 > 0);
    let busy = SmartZipDb::migrate_offline(&source, &dest).unwrap_err();
    assert!(busy.to_string().contains("busy"), "{busy}");
    assert!(!dest.exists());
    drop(db);
    let bytes = fs::read(&source).unwrap();
    let report = SmartZipDb::migrate_offline(&source, &dest).unwrap();
    assert!(report.sync_configured);
    assert!(fs::read(&source).unwrap() == bytes);
    private_snapshot(&dest);
    let moved = SmartZipDb::open_read_only(dest).unwrap();
    assert_eq!(state(moved.connection()), before);
}

#[test]
fn v9_backup_stays_legacy_and_only_the_new_file_is_upgraded() {
    let t = tempfile::tempdir().unwrap();
    let source = t.path().join("previous.db");
    let backup = t.path().join("recovery copy.db");
    let out = t.path().join("active.db");
    let db = Connection::open(&source).unwrap();
    db.execute_batch(include_str!("fixtures/schema-v9.sql"))
        .unwrap();
    db.execute_batch("PRAGMA user_version=9;
        INSERT INTO passwords(id,value,source,pinned) VALUES(42,'synthetic','local',1);
        INSERT INTO known_files VALUES('fingerprint',92,42,'GBK');
        INSERT INTO tasks(id,kind,status,started_at,finished_at) VALUES
          ('t','extract','completed','2026-10-01','2026-10-02'),
          ('d','extract','queued_gui','2026-10-01',NULL),
          ('r','extract','running','2026-10-01',NULL);
        INSERT INTO file_extractions(task_id,input_path,sample_hash,file_size,output_path,status,password_id,has_password)
        VALUES('t','/synthetic.zip','fingerprint',92,'/synthetic/out','extracted',42,1);").unwrap();
    drop(db);
    let bytes = fs::read(&source).unwrap();
    let copy = SmartZipDb::backup_file(&source, &backup).unwrap();
    assert_eq!((copy.source_version, copy.version), (9, 9));
    private_snapshot(&backup);
    let saved = fs::read(&backup).unwrap();
    let moved = SmartZipDb::migrate_offline(&backup, &out).unwrap();
    assert_eq!(
        (moved.source_version, moved.version),
        (9, schema::LATEST_VERSION)
    );
    private_snapshot(&out);
    assert!(fs::read(&source).unwrap() == bytes);
    assert!(fs::read(&backup).unwrap() == saved);
    let db = SmartZipDb::open_read_only(out).unwrap();
    for sql in ["SELECT 1 FROM passwords WHERE id=42 AND pinned=1 AND value='synthetic'",
        "SELECT 1 FROM archive_passwords WHERE sample_hash='fingerprint' AND password_id=42",
        "SELECT 1 FROM archive_memory WHERE sample_hash='fingerprint' AND output_path='/synthetic/out'",
        "SELECT 1 FROM tasks WHERE id='d' AND status='queued_gui'",
        "SELECT 1 FROM tasks WHERE id='r' AND status='cancelled'"]{
        assert!(db.connection().prepare(sql).unwrap().exists([]).unwrap());
    }
}

#[test]
fn failed_migration_cleans_private_files_and_does_not_echo_sql_values() {
    let t = tempfile::tempdir().unwrap();
    let source = t.path().join("old.db");
    let output = t.path().join("next.db");
    let db = Connection::open(&source).unwrap();
    db.execute_batch(include_str!("fixtures/schema-v10.sql"))
        .unwrap();
    db.execute_batch(
        "PRAGMA user_version=10;
        INSERT INTO passwords(id,value,source) VALUES(42,'synthetic-private','fixture');
        INSERT INTO known_archives(sample_hash,size,password_id) VALUES('old',42,42);
        CREATE TRIGGER conflict BEFORE INSERT ON archive_passwords
        BEGIN SELECT RAISE(ABORT,'synthetic-private'); END;",
    )
    .unwrap();
    drop(db);
    let before = fs::read(&source).unwrap();
    let err = SmartZipDb::migrate_offline(&source, &output).unwrap_err();
    assert!(!format!("{err:?} {err}").contains("synthetic-private"));
    assert!(!output.exists());
    assert!(fs::read(&source).unwrap() == before);
    assert_eq!(t.path().read_dir().unwrap().count(), 1);
    let db = Connection::open(&source).unwrap();
    db.execute_batch("DROP TRIGGER conflict").unwrap();
    drop(db);
    SmartZipDb::migrate_offline(&source, &output).unwrap();
    assert!(SmartZipDb::open_read_only(output).is_ok());
}

#[test]
fn never_creates_the_input_or_replaces_existing_names_or_sidecars() {
    let t = tempfile::tempdir().unwrap();
    let input = t.path().join("input");
    let out = t.path().join("out");
    assert!(SmartZipDb::backup_file(&input, &out).is_err());
    assert!(SmartZipDb::migrate_offline(&input, &out).is_err());
    assert!(!input.exists());
    fs::write(&input, b"").unwrap();
    assert!(matches!(
        SmartZipDb::backup_file(&input, &out),
        Err(DbError::UnsupportedSchema(0))
    ));
    let db = SmartZipDb::open(&input).unwrap();
    for name in ["out", "out-wal", "out-shm", "out-journal"] {
        let occupied = t.path().join(name);
        fs::write(&occupied, b"untouched").unwrap();
        assert!(db.backup(&out).is_err());
        assert_eq!(fs::read(&occupied).unwrap(), b"untouched");
        fs::remove_file(occupied).unwrap();
    }
    assert!(db.backup(&input).is_err());
    assert!(db.backup(t.path().join("future.db-wal")).is_err());
    assert!(!out.exists());
}

#[cfg(unix)]
#[test]
fn linked_inputs_and_destinations_are_not_followed() {
    use std::os::unix::fs::symlink;
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("db");
    drop(SmartZipDb::open(&db).unwrap());
    let link = t.path().join("alias");
    let output = t.path().join("out");
    symlink(&db, &link).unwrap();
    assert!(SmartZipDb::backup_file(&link, &output).is_err());
    fs::remove_file(&link).unwrap();
    fs::hard_link(&db, &link).unwrap();
    assert!(SmartZipDb::backup_file(&link, &output).is_err());
    fs::remove_file(&link).unwrap();
    symlink(t.path(), &link).unwrap();
    assert!(SmartZipDb::backup_file(&db, link.join("out")).is_err());
    symlink(&output, t.path().join("db-wal")).unwrap();
    assert!(SmartZipDb::migrate_offline(&db, &output).is_err());
    fs::remove_file(t.path().join("db-wal")).unwrap();
    assert!(!output.exists());
    symlink(t.path().join("unknown"), &output).unwrap();
    assert!(SmartZipDb::backup_file(&db, &output).is_err());
    assert!(output.is_symlink());
    assert!(!t.path().join("unknown").exists());
}

#[test]
fn parallel_snapshots_do_not_split_a_transaction_or_clobber_one_another() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("current.db");
    let db = SmartZipDb::open(&path).unwrap();
    db.connection().execute_batch("CREATE TABLE pair (id INTEGER PRIMARY KEY,v INTEGER);INSERT INTO pair VALUES(1,0),(2,0);").unwrap();
    let gate = Arc::new(Barrier::new(3));
    let output = t.path().join("one.db");
    thread::scope(|s| {
        let copy = || {
            gate.wait();
            SmartZipDb::backup_file(&path, &output)
        };
        let a = s.spawn(copy);
        let b = s.spawn(copy);
        gate.wait();
        for _ in 0..20 {
            db.connection()
                .execute_batch("BEGIN IMMEDIATE;UPDATE pair SET v=v+1 WHERE id=1")
                .unwrap();
            thread::sleep(Duration::from_millis(1));
            db.connection()
                .execute_batch("UPDATE pair SET v=v+1 WHERE id=2;COMMIT")
                .unwrap();
        }
        let completed = [a.join().unwrap(), b.join().unwrap()];
        assert_eq!(
            completed.iter().filter(|c| c.is_ok()).count(),
            1,
            "{completed:?}"
        );
    });
    private_snapshot(&output);
    let saved = SmartZipDb::open_read_only(&output).unwrap();
    assert_eq!(
        saved
            .connection()
            .query_row("SELECT count(distinct v) FROM pair", [], |r| r
                .get::<_, u32>(0))
            .unwrap(),
        1
    );
}

#[test]
fn migration_reads_committed_orphan_wal_without_checkpointing_the_original() {
    use rusqlite::config::DbConfig;
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("old.db");
    let wal = t.path().join("old.db-wal");
    let db = SmartZipDb::open(&p).unwrap();
    db.connection()
        .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    db.connection().execute_batch("PRAGMA wal_autocheckpoint=0;INSERT INTO passwords(value,source) VALUES('pending-page','fixture');").unwrap();
    drop(db);
    let primary = fs::read(&p).unwrap();
    let committed = fs::read(&wal).unwrap();
    assert!(!committed.is_empty());
    let target = t.path().join("active.db");
    SmartZipDb::migrate_offline(&p, &target).unwrap();
    let new = SmartZipDb::open_read_only(target).unwrap();
    assert!(new
        .connection()
        .prepare("SELECT 1 FROM passwords WHERE value='pending-page'")
        .unwrap()
        .exists([])
        .unwrap());
    assert!(primary == fs::read(&p).unwrap());
    assert!(committed == fs::read(&wal).unwrap());
}

#[test]
fn arbitrary_sqlite_files_are_not_adopted_as_smartzip_databases() {
    let t = tempfile::tempdir().unwrap();
    let file = t.path().join("foreign");
    let db = Connection::open(&file).unwrap();
    db.execute_batch("CREATE TABLE unrelated(data);PRAGMA user_version=13;")
        .unwrap();
    drop(db);
    for f in ["wrong.db", "future.db"] {
        let target = t.path().join(f);
        assert!(SmartZipDb::migrate_offline(&file, &target).is_err());
        assert!(!target.exists());
        Connection::open(&file)
            .unwrap()
            .execute_batch("PRAGMA user_version=65000")
            .unwrap();
    }
}

#[test]
fn refuses_to_publish_a_broken_sync_identity() {
    let t = tempfile::tempdir().unwrap();
    let source = t.path().join("state.db");
    let target = t.path().join("copy.db");
    let mut db = SmartZipDb::open(&source).unwrap();
    bridge::start(db.connection_mut(), false).unwrap();
    db.connection().execute("DELETE FROM sz_state", []).unwrap();
    assert!(db.backup(&target).is_err());
    assert!(!target.exists());
}
