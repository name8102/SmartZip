//! Whole-task checks use the CLI's own native writer for input.
use serde_json::Value;
use std::{fs, path::Path, process::Command};

fn cli(dir: &Path, args: &[&str]) -> Vec<u8> {
    let result = Command::new(env!("CARGO_BIN_EXE_smartzip"))
        .current_dir(dir)
        .args(["--no-config", "--non-interactive", "--stateless"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{args:?}: {} {}",
        String::from_utf8_lossy(&result.stderr),
        String::from_utf8_lossy(&result.stdout)
    );
    result.stdout
}

fn preview(dir: &Path, args: &[&str]) -> Value {
    let args = args
        .iter()
        .copied()
        .chain(["--dry-run", "--json"])
        .collect::<Vec<_>>();
    serde_json::from_slice(&cli(dir, &args)).unwrap()
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn previews_reserve_same_batch_names_in_input_order() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for sub in ["a", "b"] {
        let dir = root.join(sub);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("test.txt"), sub).unwrap();
        cli(&dir, &["a", "test.txt", "-o", "same.zip"]);
    }
    let args = ["x", "a/same.zip", "b/same.zip", "a/same.zip", "-o", "batch"];
    let plan = preview(&root, &args);
    assert_eq!(plan["plans"].as_array().unwrap().len(), 2);
    assert_eq!(plan["plans"][1]["paths"][0]["conflicts"][0], "batch");
    assert!(!root.join("batch").exists());
    cli(&root, &args);
    for (i, content) in ["a", "b"].iter().enumerate() {
        let path = plan["plans"][i]["paths"][0]["target"].as_str().unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), *content);
    }
    cli(
        &root,
        &[
            "x",
            "a/same.zip",
            "b/same.zip",
            "-o",
            "relative",
            "--batch-root",
            ".",
            "--flatten",
        ],
    );
    for sub in ["a", "b"] {
        assert_eq!(
            fs::read_to_string(root.join("relative").join(sub).join("test.txt")).unwrap(),
            sub
        );
    }
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn single_child_chains_collapse_siblings_stay_isolated_and_cleanup_is_opt_in() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("A/B")).unwrap();
    fs::write(root.join("A/B/report.txt"), b"verified").unwrap();
    cli(&root, &["a", "A", "-o", "inner.zip"]);
    cli(&root, &["a", "inner.zip", "-o", "one.zip"]);
    fs::copy(root.join("one.zip"), root.join("two.zip")).unwrap();
    cli(&root, &["a", "one.zip", "-o", "single.zip"]);
    cli(&root, &["a", "one.zip", "two.zip", "-o", "siblings.zip"]);
    let args = ["x", "single.zip", "--layout", "smart", "-o", "flat"];
    let plan = preview(&root, &args);
    assert_eq!(plan["plans"][0]["paths"][0]["nested_pending"], true);
    cli(&root, &args);
    assert_eq!(fs::read(root.join("flat/report.txt")).unwrap(), b"verified");
    assert!(root.join("flat/one.zip").is_file());
    assert!(root.join("flat/inner.zip").is_file());
    cli(
        &root,
        &[
            "x",
            "single.zip",
            "--layout",
            "smart",
            "-o",
            "isolated",
            "--set",
            "extraction.output.independent=true",
        ],
    );
    assert_eq!(
        fs::read(root.join("isolated/single/report.txt")).unwrap(),
        b"verified"
    );
    cli(
        &root,
        &[
            "x",
            "siblings.zip",
            "--layout",
            "smart",
            "-o",
            "out",
            "--set",
            "extraction.cleanup.nested_archives='delete'",
        ],
    );
    for sub in ["one", "two"] {
        assert_eq!(
            fs::read(root.join("out/siblings").join(sub).join("report.txt")).unwrap(),
            b"verified"
        );
        assert!(!root
            .join("out/siblings")
            .join(sub)
            .join("inner.zip")
            .exists());
        assert!(!root
            .join("out/siblings")
            .join(format!("{sub}.zip"))
            .exists());
    }
    assert!(root.join("siblings.zip").is_file());
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn incremental_cleanup_and_partial_selection_preserve_unconfirmed_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::write(root.join("data"), b"new").unwrap();
    fs::write(root.join("extra"), b"more").unwrap();
    cli(&root, &["a", "data", "extra", "-o", "input.zip"]);
    fs::create_dir_all(root.join("out/input")).unwrap();
    fs::write(root.join("out/input/data"), b"old").unwrap();
    let args = [
        "x",
        "input.zip",
        "-o",
        "out",
        "--set",
        "extraction.cleanup.sources='delete'",
        "--set",
        "extraction.output.incremental='size'",
    ];
    cli(&root, &args);
    assert!(root.join("input.zip").is_file());
    assert_eq!(fs::read(root.join("out/input/data")).unwrap(), b"old");
    cli(
        &root,
        &[
            "x",
            "input.zip",
            "-o",
            "selected",
            "--include",
            "data",
            "--destination",
            "merge",
            "--set",
            "extraction.cleanup.sources='delete'",
        ],
    );
    assert!(root.join("input.zip").is_file());
    assert_eq!(fs::read(root.join("selected/data")).unwrap(), b"new");
    assert!(!root.join("selected/extra").exists());
    let independent = [
        "x",
        "input.zip",
        "-o",
        "out",
        "--set",
        "extraction.output.independent=true",
    ];
    let plan = preview(&root, &independent);
    assert_eq!(
        plan["plans"][0]["output"],
        root.join("out/input (2)").to_str().unwrap()
    );
    cli(&root, &independent);
    assert_eq!(fs::read(root.join("out/input (2)/data")).unwrap(), b"new");
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn a_reused_leaf_preserves_the_whole_recursive_source_chain() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::write(root.join("leaf"), b"new").unwrap();
    cli(&root, &["a", "leaf", "-o", "child.zip"]);
    cli(&root, &["a", "child.zip", "-o", "root.zip"]);
    fs::create_dir(root.join("out")).unwrap();
    fs::write(root.join("out/leaf"), b"old").unwrap();
    cli(
        &root,
        &[
            "x",
            "root.zip",
            "-o",
            "out",
            "--layout",
            "smart",
            "--set",
            "extraction.cleanup.sources='delete'",
            "--set",
            "extraction.output.incremental='size'",
            "--set",
            "extraction.cleanup.nested_archives='delete'",
        ],
    );
    assert!(root.join("root.zip").is_file());
    assert!(root.join("out/child.zip").is_file());
    assert_eq!(fs::read(root.join("out/leaf")).unwrap(), b"old");
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn damaged_plaintext_isolated_only_for_a_user_extraction() {
    use std::io::Write;
    use std::process::Stdio;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let plain = b"bytes to be damaged";
    fs::write(root.join("bad.txt"), plain).unwrap();
    fs::write(root.join("good.txt"), b"good").unwrap();
    cli(
        &root,
        &[
            "a",
            "bad.txt",
            "good.txt",
            "--level",
            "0",
            "-o",
            "damage.zip",
        ],
    );
    let archive = root.join("damage.zip");
    let mut data = fs::read(&archive).unwrap();
    let i = data.windows(plain.len()).position(|p| p == plain).unwrap();
    data[i] ^= 1;
    fs::write(&archive, data).unwrap();
    for (mode, retain) in [("user", true), ("discard", false), ("service", false)] {
        let out = root.join(mode);
        let mut command = Command::new(env!("CARGO_BIN_EXE_smartzip"));
        command
            .current_dir(&root)
            .args(["--stateless", "--no-config", "--non-interactive"]);
        let result = if mode == "service" {
            let mut child = command
                .arg("service")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let request =
                serde_json::json!({"protocol":"v2","op":"extract","inputs":[archive],"output":out});
            child
                .stdin
                .take()
                .unwrap()
                .write_all(&serde_json::to_vec(&request).unwrap())
                .unwrap();
            child.wait_with_output().unwrap()
        } else {
            command.args(["x", "damage.zip", "--json", "-o", mode]);
            if !retain {
                command.arg("--discard-incomplete");
            }
            command.output().unwrap()
        };
        assert_eq!(result.status.code(), Some(2), "{result:?}");
        let response: Value = serde_json::from_slice(&result.stdout).unwrap();
        let failure = &response["archive_results"][0]["member_failures"][0];
        assert_eq!(failure["native_code"], 3);
        if retain {
            let path = Path::new(failure["incomplete_path"].as_str().unwrap());
            assert!(path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("-bad.txt.partial"));
            assert_eq!(fs::metadata(path).unwrap().len(), plain.len() as u64);
        } else {
            assert!(failure.get("incomplete_path").is_none());
            assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
        }
        assert_eq!(fs::read(out.join("damage/good.txt")).unwrap(), b"good");
        assert!(!out.join("damage/bad.txt").exists());
    }
}
