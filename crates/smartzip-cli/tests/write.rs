//! Native write tests expect smartzip-archive-worker beside the CLI.
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

fn run(dir: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_smartzip"))
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn formats_are_machine_readable_and_creation_endpoint_rejects_extra_actions() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let out = run(dir, &["write", "--list-formats"], &[]);
    assert!(out.status.success(), "{:?}", out);
    let table: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(table.len(), smartzip_archive::write::FORMATS.len());
    let bad = json!({"inputs":["test"],"output":"out.zip","replace":true,"options":{"password":"sensitive-value"}});
    let out = run(
        dir,
        &["write", "--json-stdin"],
        &serde_json::to_vec(&bad).unwrap(),
    );
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("sensitive-value"));
    assert!(!dir.join("out.zip").exists());
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn service_create_never_overwrites_and_passwords_do_not_appear_in_output() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(dir.join("data"), b"payload").unwrap();
    let request = json!({"inputs":["data"],"output":"endpoint.zip","options":{"password":"sensitive-value","format":"zip","level":5,"files_only":true}});
    let bytes = serde_json::to_vec(&request).unwrap();
    for first in [true, false] {
        let out = run(dir, &["write", "--json-stdin"], &bytes);
        assert_eq!(out.status.success(), first, "{:?}", out);
        assert!(!String::from_utf8_lossy(&out.stdout).contains("sensitive-value"));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("sensitive-value"));
        if first {
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(report["members"], 1);
            assert_eq!(report["outputs"].as_array().unwrap().len(), 1);
            let manifest = run(
                dir,
                &[
                    "manifest",
                    "endpoint.zip",
                    "--digest",
                    "--source-password-stdin",
                ],
                b"sensitive-value\n",
            );
            assert!(manifest.status.success(), "{:?}", manifest);
            fs::write(dir.join("endpoint.zip"), b"external").unwrap();
        } else {
            assert_eq!(fs::read(dir.join("endpoint.zip")).unwrap(), b"external");
        }
    }
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn short_commands_dry_run_progress_and_one_save() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(dir.join("x"), b"hello").unwrap();
    let out = run(dir, &["a", "x", "-o", "out.7z", "--dry-run"], &[]);
    assert!(out.status.success(), "{:?}", out);
    assert!(!dir.join("out.7z").exists());
    let plans: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plans[0]["plan"]["members"][0]["name"], "x");
    let out = run(
        dir,
        &[
            "a",
            "x",
            "-o",
            "out.7z",
            "--events",
            "--solid",
            "true",
            "--method",
            "LZMA2",
            "--dictionary-bytes",
            "1048576",
            "--threads",
            "2",
        ],
        &[],
    );
    assert!(out.status.success(), "{:?}", out);
    let events: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events.first().unwrap()["event"], "progress");
    assert_eq!(events.last().unwrap()["event"], "result");
    let out = run(
        dir,
        &[
            "u",
            "out.7z",
            "--rename",
            "0=folder/a",
            "--copy",
            "0=folder/b",
            "--mkdir",
            "folder",
        ],
        &[],
    );
    assert!(out.status.success(), "{:?}", out);
    let out = run(dir, &["convert", "out.7z", "-o", "converted.tar.zst"], &[]);
    assert!(out.status.success(), "{:?}", out);
    let out = run(dir, &["compare", "out.7z", "converted.tar.zst"], &[]);
    assert!(out.status.success(), "{:?}", out);
    let comparison: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(comparison["equal"], 3);
    assert_eq!(comparison["differences"], json!([]));
}
