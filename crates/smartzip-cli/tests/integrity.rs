use serde_json::Value;
use std::{fs, path::Path, process::Command};

fn run(root: &Path, args: &[&str], exit: i32) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_smartzip"))
        .current_dir(root)
        .args(["--no-config", "integrity"])
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(exit), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn manifest_commands_use_relative_paths_and_partial_result_exit() {
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    fs::create_dir(d.join("tree")).unwrap();
    let file = d.join("tree/data");
    fs::write(&file, "123456789").unwrap();
    assert_eq!(
        run(d, &["hash", "tree/data", "--algorithm", "crc32"], 0)["files"][0]["checksum"],
        "cbf43926"
    );
    assert_eq!(run(d, &["manifest", "tree", "sums"], 0)["files"], 1);
    assert_eq!(
        run(d, &["verify", "tree", "sums"], 0)["files"][0]["status"],
        "matched"
    );
    fs::write(file, "different").unwrap();
    assert_eq!(
        run(d, &["verify", "tree", "sums"], 2)["files"][0]["status"],
        "mismatch"
    );
    assert_eq!(run(d, &["manifest", "tree", "sums"], 1)["exit_code"], 1);
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn truncated_recovery_has_structural_warning_and_no_ordinary_success() {
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    fs::write(d.join("data"), "test data").unwrap();
    let created = Command::new(env!("CARGO_BIN_EXE_smartzip"))
        .current_dir(d)
        .args([
            "--no-config",
            "write",
            "data",
            "-o",
            "test.zip",
            "--level",
            "0",
        ])
        .output()
        .unwrap();
    assert!(created.status.success(), "{created:?}");
    let file = d.join("test.zip");
    let bytes = fs::read(&file).unwrap();
    let end = bytes.windows(4).position(|b| b == b"PK\x01\x02").unwrap();
    fs::write(&file, &bytes[..end]).unwrap();
    assert_eq!(
        run(d, &["check", "--quick", "test.zip"], 0)["archives"][0]["status"],
        "headers"
    );
    run(d, &["check", "test.zip"], 2);
    let recovered = run(d, &["recover", "test.zip", "rescued"], 2);
    assert_eq!(recovered["members"][0]["status"], "verified");
    assert!(!recovered["issues"].as_array().unwrap().is_empty());
    assert_eq!(
        fs::read(d.join("rescued/verified/data")).unwrap(),
        b"test data"
    );
    assert_eq!(fs::read(file).unwrap(), &bytes[..end]);
}
