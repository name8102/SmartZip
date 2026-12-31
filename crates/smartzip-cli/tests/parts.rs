//! Exercise the installed CLI/worker contract, not a mock resolver.
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn cli(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_smartzip"))
        .current_dir(root)
        .args(["--stateless", "--no-config"])
        .args(args)
        .output()
        .unwrap()
}

fn ok(root: &Path, args: &[&str]) -> Output {
    let output = cli(root, args);
    assert!(output.status.success(), "{args:?}: {output:?}");
    output
}

fn files(root: &Path) -> Vec<PathBuf> {
    let mut paths = vec![root.to_owned()];
    let mut out = Vec::new();
    while let Some(path) = paths.pop() {
        if path.is_dir() {
            paths.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        } else if path.is_file() && path.file_name().unwrap() != ".DS_Store" {
            out.push(path);
        }
    }
    out
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn explicit_parts_are_shared_by_inspect_list_test_and_extract() {
    for format in ["7z", "zip", "tar"] {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let bytes: Vec<_> = (0..37000u32)
            .flat_map(|i| i.wrapping_mul(2654435761).to_le_bytes())
            .collect();
        fs::write(dir.join("data"), &bytes).unwrap();
        let archive = format!("sample.{format}");
        let mut create = vec!["write", "-o", &archive, "--volume-bytes", "65536", "data"];
        if format != "tar" {
            create.extend(["--level", "0"]);
        }
        ok(dir, &create);
        let first = format!("{archive}.001");
        let second = format!("{archive}.002");
        let last = format!("{archive}.003");
        let list = ok(dir, &["list", &second, "--json"]);
        let list: Value = serde_json::from_slice(&list.stdout).unwrap();
        assert_eq!(list["entries"][0]["path"], "data");
        fs::create_dir(dir.join("elsewhere")).unwrap();
        fs::rename(dir.join(second), dir.join("elsewhere/other")).unwrap();
        fs::rename(dir.join(last), dir.join("aaa")).unwrap();
        if format != "tar" {
            let failed = cli(dir, &["x", &first, "-o", "incomplete", "--json"]);
            assert!(!failed.status.success(), "{failed:?}");
            let report: Value = serde_json::from_slice(&failed.stdout).unwrap();
            assert_eq!(report["category"], "incomplete_volumes");
            assert_eq!(report["processed_count"], 0);
            assert!(files(&dir.join("incomplete")).is_empty());
        }
        fs::rename(dir.join(&first), dir.join("picture.jpg")).unwrap();
        fs::write(dir.join("picture.002"), b"unselected").unwrap();
        for action in ["detect", "list", "test", "x"] {
            let mut args = vec![
                action,
                "picture.jpg",
                "--volume",
                "elsewhere/other",
                "--volume",
                "aaa",
                "--json",
            ];
            if action == "x" {
                args.extend(["-o", "dest", "--no-recursive"]);
            }
            let output = ok(dir, &args);
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            match action {
                "detect" => assert_eq!(report["status"], "detected"),
                "list" => assert_eq!(report["entries"][0]["path"], "data"),
                "test" => assert_eq!(report["exit_code"], 0),
                _ => {
                    let outputs = files(&dir.join("dest"));
                    assert_eq!(outputs.len(), 1);
                    assert_eq!(fs::read(&outputs[0]).unwrap(), bytes);
                }
            }
        }
        assert_eq!(fs::read(dir.join("picture.002")).unwrap(), b"unselected");
        assert!(dir.join("picture.jpg").exists());
    }
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn ordered_numeric_disguises_are_reported_and_extracted_in_logical_order() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bytes = vec![b'x'; 144000];
    fs::write(dir.join("doc"), &bytes).unwrap();
    ok(
        dir,
        &[
            "write",
            "-o",
            "docs.7z",
            "--level",
            "0",
            "--volume-bytes",
            "65536",
            "doc",
        ],
    );
    for (n, name) in ["图①.png", "图②.png", "图③.png"].iter().enumerate() {
        fs::rename(dir.join(format!("docs.7z.{:03}", n + 1)), dir.join(name)).unwrap();
    }
    let report = ok(dir, &["detect", "图②.png", "--parts", "--json"]);
    let value: Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(value["status"], "resolved");
    assert!(value["details"]["members"][0]["path"]
        .as_str()
        .unwrap()
        .ends_with("图①.png"));
    assert!(value["details"]["expected_logical_size"].as_u64().unwrap() > 144000);
    ok(dir, &["x", "图②.png", "-o", "out", "--no-recursive"]);
    let outputs = files(&dir.join("out"));
    assert_eq!(outputs.len(), 1);
    assert_eq!(fs::read(&outputs[0]).unwrap(), bytes);
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn embedded_carrier_is_never_confused_with_an_ordinary_office_package() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir(dir.join("word")).unwrap();
    fs::write(dir.join("word/document.xml"), b"document").unwrap();
    fs::write(dir.join("[Content_Types].xml"), b"types").unwrap();
    ok(
        dir,
        &["write", "-o", "office.zip", "[Content_Types].xml", "word"],
    );
    fs::rename(dir.join("office.zip"), dir.join("real.docx")).unwrap();
    let direct = ok(dir, &["list", "real.docx", "--json"]);
    assert!(String::from_utf8_lossy(&direct.stdout).contains("word/document.xml"));
    fs::write(dir.join("message.txt"), b"body").unwrap();
    ok(dir, &["write", "-o", "inner.zip", "message.txt"]);
    let zip = fs::read(dir.join("inner.zip")).unwrap();
    let mut carrier = vec![0xff, 0xd8, 0xff, 0xe0];
    carrier.resize(65536, 0);
    carrier.extend(&zip);
    carrier.extend(b"trailer");
    fs::write(dir.join("photo.jpg"), &carrier).unwrap();
    fs::write(dir.join("fake.docx"), &zip).unwrap();
    ok(
        dir,
        &[
            "write",
            "-o",
            "outer.zip",
            "real.docx",
            "fake.docx",
            "photo.jpg",
        ],
    );
    ok(dir, &["x", "outer.zip", "-o", "out"]);
    let paths = files(&dir.join("out"));
    assert!(paths.iter().any(|p| p.ends_with("real.docx")), "{paths:?}");
    assert!(paths.iter().all(|p| !p.ends_with("document.xml")));
    assert_eq!(
        paths.iter().filter(|p| p.ends_with("message.txt")).count(),
        2,
        "{paths:?}"
    );
    let preserved = paths.iter().find(|p| p.ends_with("photo.jpg")).unwrap();
    assert_eq!(fs::read(preserved).unwrap(), carrier);
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn inspect_does_not_mistake_an_empty_handler_for_an_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("notes"), b"ordinary file").unwrap();
    fs::write(
        dir.join("empty.zip"),
        [b"PK\x05\x06".as_slice(), &[0; 18]].concat(),
    )
    .unwrap();
    for (name, status) in [("notes", "not_found"), ("empty.zip", "detected")] {
        let result = ok(dir, &["detect", name, "--json"]);
        let json: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(json["status"], status, "{json}");
    }
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn service_groups_and_opens_only_selected_parts() {
    use smartzip_sdk::{Operation, Report, Request};
    use std::io::Write;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let run = |request: Request, success: bool| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_smartzip"))
            .args(["--stateless", "service"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&request.encode().unwrap())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.success(),
            success,
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        if request.events {
            let mut events: Vec<serde_json::Value> = String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let result = events.pop().unwrap();
            assert_eq!(result["event"], "result");
            let phases: Vec<_> = events
                .iter()
                .filter(|e| e["event"] == "phase")
                .map(|e| {
                    assert_eq!(e["depth"], 0);
                    e["phase"].as_str().unwrap()
                })
                .collect();
            if success {
                assert!(phases.starts_with(&["detecting", "reading_catalog"]));
                assert!(phases.ends_with(&["extracting", "finalizing"]));
            }
            serde_json::from_value(result["result"].clone()).unwrap()
        } else {
            serde_json::from_slice::<Report>(&output.stdout).unwrap()
        }
    };
    fs::write(dir.join("data"), vec![0x5a; 76000]).unwrap();
    ok(
        &dir,
        &[
            "write",
            "-o",
            "game.7z",
            "--volume-bytes",
            "65536",
            "--level",
            "0",
            "data",
        ],
    );
    let first = dir.join("game.7z.001");
    let last = dir.join("game.7z.002");
    let partial = run(
        Request::selected(Operation::Groups, vec![first.clone()]),
        true,
    );
    assert_eq!(
        partial.groups[0].category.as_deref(),
        Some("incomplete_volumes")
    );
    let failed = run(
        Request::selected(Operation::Detect, vec![first.clone()]),
        false,
    );
    assert!(failed.categories().any(|c| c == "incomplete_volumes"));
    let mut missing = Request::selected(Operation::Extract, vec![first.clone()]);
    missing.events = true;
    missing.output = Some(dir.join("partial"));
    let early = run(missing, false);
    assert!(early.categories().any(|c| c == "incomplete_volumes"));
    let mut groups = run(
        Request::selected(Operation::Groups, vec![last.clone(), first.clone()]),
        true,
    )
    .groups;
    assert_eq!(groups.len(), 1);
    let parts = groups.remove(0).inputs;
    assert_eq!(parts, [first, last]);
    let detected = run(Request::selected(Operation::Detect, parts.clone()), true);
    assert_eq!(detected.status, "detected");
    // The same set may be submitted alongside other selected roots, in
    // arbitrary order, without granting access to the parent directory.
    let mut selected =
        Request::selected(Operation::Extract, vec![parts[1].clone(), parts[0].clone()]);
    selected.inputs_mode = smartzip_sdk::InputMode::Selection;
    selected.output = Some(dir.join("bounded"));
    assert_eq!(run(selected, true).archive_results[0].written, 1);
    let mut task = Request::selected(Operation::Extract, parts);
    task.output = Some(dir.join("out"));
    task.events = true;
    let result = run(task, true);
    let member = &result.archive_results[0].manifest.as_ref().unwrap()[0];
    assert_eq!(
        fs::read(member.output.as_ref().unwrap()).unwrap(),
        vec![0x5a; 76000]
    );
}
