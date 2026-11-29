use smartzip_db::{
    known_archives::KnownArchiveRepository, task_event::TaskEventRepository, SmartZipDb,
};

#[test]
fn v9_migrates_useful_history_without_replaying_execution() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(include_str!("fixtures/schema-v9.sql"))
            .unwrap();
        conn.execute_batch(r#"
            PRAGMA user_version=9;
            INSERT INTO passwords(id,value,source,pinned,success_count) VALUES(42,'fixture','manual',1,8);
            INSERT INTO known_files VALUES('abc',123,42,'UTF-8');
            INSERT INTO tasks(id,kind,status,started_at,finished_at) VALUES
              ('success','extract','completed','2026-10-01','2026-10-01'),
              ('interrupted','extract','running','2026-10-02',NULL),
              ('draft','extract','queued_gui','2026-10-02',NULL);
            UPDATE tasks SET config_snapshot_json='{"version":1,"request":{"resolved":{"values":{"extraction":{"embedded":{"dominant_min_ratio":0.7},"reuse":{"skip_completed":false}}}}}}'
            WHERE id='draft';
            INSERT INTO task_events(task_id,level,event_type,message) VALUES
              ('success','warn','Warning','retain this'), ('success','info','Progress','discard this');
            INSERT INTO file_extractions(task_id,input_path,sample_hash,file_size,output_path,status,password_id,has_password)
            VALUES('success','/a.zip','abc',123,'/moved','extracted',42,1),
                  ('interrupted','/b.zip',NULL,NULL,NULL,'pending',NULL,0);
        "#).unwrap();
    }
    let db = SmartZipDb::open(&path).unwrap();
    let conn = db.connection();
    let known = KnownArchiveRepository::new(conn);
    assert_eq!(
        known
            .find("abc", 123)
            .unwrap()
            .unwrap()
            .confirmed_encoding
            .as_deref(),
        Some("UTF-8")
    );
    assert_eq!(known.password_ids("abc", 123).unwrap(), vec![42]);
    assert_eq!(
        known
            .previous_success("abc", 123)
            .unwrap()
            .unwrap()
            .1
            .unwrap()
            .to_string_lossy(),
        "/moved"
    );
    let events = TaskEventRepository::new(conn)
        .list_by_task("success")
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].message, "retain this");
    let tasks: Vec<(String, String)> = conn
        .prepare("SELECT id,status FROM tasks ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        tasks,
        vec![
            ("draft".into(), "queued_gui".into()),
            ("interrupted".into(), "cancelled".into()),
            ("success".into(), "completed".into())
        ]
    );
    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, 5);
    assert!(!conn
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .exists([])
        .unwrap());
    conn.execute("DELETE FROM tasks WHERE finished_at IS NOT NULL", [])
        .unwrap();
    assert!(known.previous_success("abc", 123).unwrap().is_some());
    assert_eq!(
        smartzip_db::schema::current_version(SmartZipDb::open(&path).unwrap().connection())
            .unwrap(),
        11
    );
}

#[test]
fn v10_unifies_primary_and_additional_passwords() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(include_str!("fixtures/schema-v10.sql"))
            .unwrap();
        conn.execute_batch("
            PRAGMA user_version=10;
            INSERT INTO passwords(id,value,source,success_count) VALUES
                (1,'head','manual',8),(2,'member','manual',2);
            INSERT INTO known_archives(sample_hash,size,password_id,confirmed_encoding,last_success_at,output_path)
                VALUES('abc',22,1,'GBK','2026-09-09','/saved'),('header-only',10,1,NULL,NULL,NULL);
            INSERT INTO archive_passwords VALUES('abc',22,2);
        ").unwrap();
    }
    let db = SmartZipDb::open(&path).unwrap();
    let repo = KnownArchiveRepository::new(db.connection());
    assert_eq!(repo.password_ids("abc", 22).unwrap(), [1, 2]);
    assert_eq!(repo.password_ids("header-only", 10).unwrap(), [1]);
    assert!(repo.previous_success("header-only", 10).unwrap().is_none());
    assert_eq!(
        repo.previous_success("abc", 22).unwrap().unwrap().0,
        "2026-09-09"
    );
    assert!(!db
        .connection()
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .exists([])
        .unwrap());
}
