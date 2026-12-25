use smartzip_db::{bridge, SmartZipDb};
use std::process::Command;

#[test]
fn hub_presets_read_no_host_config_and_never_write_the_hub() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.sqlite");
    let invoke = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_smartzip"))
            .arg("--db")
            .arg(&path)
            .args(["--no-config", "presets", "--shared", "--json"])
            .args(extra)
            .env("SMARTZIP_CONFIG", dir.path().join("not-readable"))
            .output()
            .unwrap()
    };
    assert!(invoke(&[]).status.success());
    assert!(!path.exists());
    let mut db = SmartZipDb::open(&path).unwrap();
    assert!(invoke(&[]).status.success());
    bridge::start(db.connection_mut(), true).unwrap();
    db.connection()
        .execute_batch(
            "INSERT INTO sz_settings(name,value) VALUES
        ('presets.同步','{action=\"create\", compression={format=\"zip\",level=3}}'),
        ('presets.deleted',NULL),('extraction.output.layout','\"raw\"')",
        )
        .unwrap();
    let output = invoke(&[]);
    assert!(output.status.success(), "{output:?}");
    let list: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let presets = list["presets"].as_array().unwrap();
    assert!(presets.iter().any(|p| p["name"] == "同步"
        && p["settings"]["compression"]["level"] == 3
        && p["builtin"] == false));
    assert!(!presets.iter().any(|p| p["name"] == "deleted"));
    assert!(!invoke(&["--remove", "同步"]).status.success());
    assert!(bridge::settings::shared_presets(db.connection())
        .unwrap()
        .contains_key("同步"));
    db.connection().execute("UPDATE sz_settings SET value='{action=\"extract\",overrides={\"state.database\"=\"not-a-portable-field\"}}' WHERE name='presets.同步'",[]).unwrap();
    let invalid = invoke(&[]);
    assert!(!invalid.status.success());
    assert!(!String::from_utf8_lossy(&invalid.stdout).contains("not-a-portable-field"));
}
