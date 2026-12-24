use serde_json::{json, Value};
use smartzip_db::{
    bridge::*,
    known_archives::KnownArchiveRepository,
    library,
    password::{NewPassword, PasswordRepository},
    SmartZipDb,
};

fn add(db: &SmartZipDb, value: &str) -> i64 {
    PasswordRepository::new(db.connection())
        .upsert(NewPassword {
            value,
            source: "fixture",
            pinned: false,
        })
        .unwrap()
}
fn call(db: &SmartZipDb, v: Value) -> Value {
    library::execute(db.connection(), &serde_json::to_vec(&v).unwrap()).unwrap()
}
fn sync(client: &mut SmartZipDb, hub: &mut SmartZipDb) {
    for _ in 0..50 {
        let req = request(client.connection()).unwrap();
        let packet = serde_json::to_vec(&req).unwrap();
        assert!(packet.len() <= MAX_LINE);
        let response = exchange(
            hub.connection_mut(),
            &serde_json::from_slice(&packet).unwrap(),
        )
        .unwrap();
        let body = serde_json::to_vec(&response).unwrap();
        assert!(body.len() <= MAX_LINE);
        if !accept(
            client.connection_mut(),
            &req,
            serde_json::from_slice(&body).unwrap(),
        )
        .unwrap()
        {
            return;
        }
    }
    panic!("replication did not reach steady state");
}
fn new(hub: bool) -> SmartZipDb {
    let mut db = SmartZipDb::in_memory().unwrap();
    start(db.connection_mut(), hub).unwrap();
    db
}
fn hit(db: &SmartZipDb, id: i64) {
    PasswordRepository::new(db.connection())
        .record_success(id)
        .unwrap();
}
fn get(db: &SmartZipDb, value: &str) -> Option<smartzip_db::password::PasswordRecord> {
    PasswordRepository::new(db.connection())
        .get_by_value(value)
        .unwrap()
}

#[test]
fn first_merge_preserves_links_but_not_paths_or_success_history() {
    let mut a = SmartZipDb::in_memory().unwrap();
    let first = add(&a, "head");
    let second = add(&a, "  member  ");
    hit(&a, second);
    let archive = KnownArchiveRepository::new(a.connection());
    archive
        .record_success("abc", 50, Some("/private/task".as_ref()))
        .unwrap();
    archive
        .remember_passwords("abc", 50, &[first, second])
        .unwrap();
    archive.remember_encoding("abc", 50, "gb18030").unwrap();
    let mut hub = SmartZipDb::in_memory().unwrap();
    let other = add(&hub, "unrelated");
    let id = add(&hub, "  member  ");
    hit(&hub, id);
    PasswordRepository::new(hub.connection())
        .disable(other)
        .unwrap();
    start(hub.connection_mut(), true).unwrap();
    start(a.connection_mut(), false).unwrap();
    assert!(!serde_json::to_string(&request(a.connection()).unwrap())
        .unwrap()
        .contains("/private"));
    sync(&mut a, &mut hub);
    let mut b = new(false);
    sync(&mut b, &mut hub);
    for db in [&hub, &a, &b] {
        let repo = KnownArchiveRepository::new(db.connection());
        let id = get(db, "  member  ").unwrap();
        assert_eq!(id.success_count, 2);
        assert!(get(db, "unrelated").unwrap().disabled);
        assert_eq!(
            repo.password_ids("abc", 50).unwrap(),
            [id.id, get(db, "head").unwrap().id]
        );
        assert_eq!(
            repo.find("abc", 50)
                .unwrap()
                .unwrap()
                .confirmed_encoding
                .as_deref(),
            Some("gb18030")
        );
        assert_eq!(
            call(db, json!({"op":"archives","password_id":id.id}))["total"],
            1
        );
        assert_eq!(
            call(db, json!({"op":"list","q":"  mem"}))["items"][0]["archives"],
            1
        );
    }
    assert!(KnownArchiveRepository::new(a.connection())
        .previous_success("abc", 50)
        .unwrap()
        .is_some());
    assert!(KnownArchiveRepository::new(b.connection())
        .previous_success("abc", 50)
        .unwrap()
        .is_none());
    assert_eq!(
        library::status(hub.connection()).unwrap()["peers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn replay_and_offline_edits_do_not_double_count_or_revive_removed_entries() {
    let mut hub = new(true);
    let mut a = new(false);
    let mut b = new(false);
    let aid = add(&a, "fixture");
    sync(&mut a, &mut hub);
    sync(&mut b, &mut hub);
    let bid = get(&b, "fixture").unwrap().id;
    hit(&a, aid);
    let in_flight = request(a.connection()).unwrap();
    exchange(hub.connection_mut(), &in_flight).unwrap(); // drop the receipt
    hit(&b, bid);
    call(&b, json!({"op":"disable","ids":[bid]}));
    sync(&mut b, &mut hub);
    let retry = exchange(hub.connection_mut(), &in_flight).unwrap();
    call(&a, json!({"op":"pin","ids":[aid]}));
    assert!(accept(a.connection_mut(), &in_flight, retry).unwrap());
    sync(&mut a, &mut hub);
    sync(&mut b, &mut hub);
    for db in [&hub, &a, &b] {
        let row = get(db, "fixture").unwrap();
        assert!(row.pinned && row.disabled);
        assert_eq!(row.success_count, 2);
    }
    hit(&b, bid);
    call(&a, json!({"op":"delete","ids":[aid]}));
    sync(&mut a, &mut hub);
    sync(&mut b, &mut hub);
    let mut old = SmartZipDb::in_memory().unwrap();
    add(&old, "fixture");
    start(old.connection_mut(), false).unwrap();
    sync(&mut old, &mut hub);
    for db in [&a, &b, &hub, &old] {
        assert!(get(db, "fixture").is_none())
    }
    add(&b, "fixture"); // deliberate re-add
    sync(&mut b, &mut hub);
    sync(&mut a, &mut hub);
    assert_eq!(get(&a, "fixture").unwrap().success_count, 0);
}

#[test]
fn large_pages_converge_and_invalid_import_is_atomic() {
    let mut hub = new(true);
    let mut a = new(false);
    let mut b = new(false);
    assert!(library::execute(
        a.connection(),
        br#"{"op":"import","values":["good","bad\n"]}"#
    )
    .is_err());
    assert!(get(&a, "good").is_none());
    let values: Vec<_> = (0..1050)
        .map(|i| format!("{}-{i}", "a".repeat(2350)))
        .collect();
    call(&a, json!({"op":"import","values":values}));
    sync(&mut a, &mut hub);
    sync(&mut b, &mut hub);
    assert_eq!(
        call(&b, json!({"op":"list","offset":1040}))["items"]
            .as_array()
            .unwrap()
            .len(),
        10
    );
    assert_eq!(call(&b, json!({"op":"status"}))["pending"], 0);
    let req = request(a.connection()).unwrap();
    let response = exchange(hub.connection_mut(), &req).unwrap();
    assert!(serde_json::to_vec(&response).unwrap().len() < 512);
}

#[test]
fn corrected_value_does_not_keep_evidence_and_duplicate_rolls_back() {
    let mut a = new(false);
    let mut hub = new(true);
    let id = add(&a, "initial");
    let other = add(&a, "unrelated");
    hit(&a, id);
    call(&a, json!({"op":"pin","ids":[id]}));
    KnownArchiveRepository::new(a.connection())
        .remember_passwords("item", 22, &[id])
        .unwrap();
    sync(&mut a, &mut hub);
    assert!(library::edit(a.connection(), id, "unrelated", None).is_err());
    assert_eq!(get(&a, "unrelated").unwrap().id, other);
    assert_eq!(get(&a, "initial").unwrap().success_count, 1);
    call(&a, json!({"op":"edit","id":id,"value":"corrected"}));
    sync(&mut a, &mut hub);
    for db in [&a, &hub] {
        let corrected = get(db, "corrected").unwrap();
        assert!(corrected.pinned);
        assert_eq!(corrected.success_count, 0);
        assert!(get(db, "initial").is_none());
        assert_eq!(
            call(db, json!({"op":"archives","password_id":corrected.id}))["total"],
            0
        );
    }
}

#[test]
fn persistent_reconnect_and_bad_peer_do_not_corrupt_the_queue() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("local.sqlite");
    let mut hub = new(true);
    {
        let mut db = SmartZipDb::open(&path).unwrap();
        start(db.connection_mut(), false).unwrap();
        let writer = SmartZipDb::open(&path).unwrap();
        let id = add(&writer, "p");
        hit(&writer, id);
        let req = request(db.connection()).unwrap();
        let mut invalid = serde_json::to_value(&req).unwrap();
        invalid["changes"][1][1]["delta"] = json!(-1);
        assert!(exchange(
            hub.connection_mut(),
            &serde_json::from_value(invalid).unwrap()
        )
        .is_err());
        assert!(get(&hub, "p").is_none());
        exchange(hub.connection_mut(), &req).unwrap();
    }
    let mut db = SmartZipDb::open(&path).unwrap();
    start(db.connection_mut(), false).unwrap();
    sync(&mut db, &mut hub);
    assert_eq!(get(&hub, "p").unwrap().success_count, 1);
    assert!(exchange(
        new(true).connection_mut(),
        &request(db.connection()).unwrap()
    )
    .is_err());
    assert!(!pending(db.connection()).unwrap());
    assert!(start(db.connection_mut(), true).is_err());
}
