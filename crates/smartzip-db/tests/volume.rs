//! Heavy manual acceptance: only generated records and the management/sync API.
//! No retrieval for decoding and no archive operations.
use serde_json::{json, Value};
use smartzip_db::{bridge, library, password::PasswordRepository, SmartZipDb};
use std::{io::Write, time::Instant};

fn roundtrip(client: &mut SmartZipDb, hub: &mut SmartZipDb) -> (usize, usize) {
    let mut bytes = 0;
    for page in 1..=1024 {
        let request = bridge::request(client.connection()).unwrap();
        let encoded = serde_json::to_vec(&request).unwrap();
        assert!(encoded.len() <= bridge::MAX_LINE);
        let response = bridge::exchange(
            hub.connection_mut(),
            &serde_json::from_slice(&encoded).unwrap(),
        )
        .unwrap();
        let reply = serde_json::to_vec(&response).unwrap();
        assert!(reply.len() <= bridge::MAX_LINE);
        bytes += encoded.len() + reply.len();
        if !bridge::accept(
            client.connection_mut(),
            &request,
            serde_json::from_slice(&reply).unwrap(),
        )
        .unwrap()
        {
            return (page, bytes);
        }
    }
    panic!("did not converge")
}

fn manage(db: &SmartZipDb, input: Value) -> Value {
    library::execute(db.connection(), &serde_json::to_vec(&input).unwrap()).unwrap()
}

#[test]
#[ignore = "100,000 synthetic management records across three ephemeral SQLite databases"]
fn hundred_thousand_managed_records() {
    let root = tempfile::tempdir().unwrap();
    let open = |name: &str, hub: bool| {
        let mut db = SmartZipDb::open(root.path().join(name)).unwrap();
        bridge::start(db.connection_mut(), hub).unwrap();
        db
    };
    let mut hub = open("hub", true);
    let mut a = open("a", false);
    let mut b = open("b", false);
    let mut data = vec![];
    for i in 0..100_003 {
        writeln!(data, "management-fixture-{:06}", i % 100_000).unwrap();
    }
    let start = Instant::now();
    let count = PasswordRepository::new(a.connection())
        .import_lines(data.as_slice(), "synthetic")
        .unwrap();
    assert_eq!(count, 100_003);
    assert_eq!(manage(&a, json!({"op":"status"}))["passwords"], 100_000);
    eprintln!("100k import including dedup: {:?}", start.elapsed());
    let start = Instant::now();
    let page = manage(
        &a,
        json!({"op":"list","q":"fixture-099","limit":100,"offset":900}),
    );
    assert_eq!(page["total"], 1000);
    assert_eq!(page["items"].as_array().unwrap().len(), 100);
    eprintln!("substring page: {:?}", start.elapsed());
    let first = Instant::now();
    let from_a = roundtrip(&mut a, &mut hub);
    let to_b = roundtrip(&mut b, &mut hub);
    eprintln!(
        "full sync: {:?}; (page,bytes) {from_a:?} {to_b:?}",
        first.elapsed()
    );
    assert_eq!(manage(&b, json!({"op":"status"}))["passwords"], 100_000);
    let id = page["items"][0]["id"].as_i64().unwrap();
    manage(&a, json!({"op":"disable","ids":[id]}));
    let delta = roundtrip(&mut a, &mut hub);
    let remote = roundtrip(&mut b, &mut hub);
    assert!(delta.1 < 2048 && remote.1 < 2048);
    assert_eq!(manage(&b, json!({"op":"list","disabled":true}))["total"], 1);
    manage(&a, json!({"op":"delete","ids":[id]}));
    roundtrip(&mut a, &mut hub);
    roundtrip(&mut b, &mut hub);
    assert_eq!(manage(&b, json!({"op":"status"}))["passwords"], 99_999);
    let idle = roundtrip(&mut b, &mut hub);
    eprintln!("one-edit bytes: {delta:?} {remote:?}; idle {idle:?}");
    assert!(idle.1 < 512);
}
