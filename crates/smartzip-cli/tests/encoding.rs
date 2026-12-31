use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn cli(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_smartzip"))
        .current_dir(dir)
        .args(["--stateless", "--no-config"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn preview_rules_are_portable_across_commands_but_not_silently_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let good = "Résumé et café.txt";
    let garbled = smartzip_encoding::decode_name(good.as_bytes(), "CP437").unwrap();
    fs::write(root.join(&garbled), b"editor").unwrap();
    assert!(cli(root, &["write", "-o", "test.zip", &garbled])
        .status
        .success());
    let args = [
        "enc",
        "test.zip",
        "--repair-name",
        "0=CP437:UTF-8",
        "--save-name-rules",
        "view.json",
        "--json",
    ];
    let out = cli(root, &args);
    assert!(out.status.success(), "{out:?}");
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["samples"][0]["selected"], good);
    assert_eq!(value["count"], 1);
    assert!(value.get("names").is_none());
    let saved = fs::read_to_string(root.join("view.json")).unwrap();
    assert!(!saved.contains(good));
    assert!(!saved.contains("test.zip"));
    assert!(!cli(root, &args).status.success());
    let list = cli(
        root,
        &["list", "test.zip", "--name-rules", "view.json", "--json"],
    );
    assert!(list.status.success(), "{list:?}");
    let value: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(value["entries"][0]["path"], good);
    fs::copy(root.join("test.zip"), root.join("unrelated.zip")).unwrap();
    // This ZIP has the same bytes but a different file identity on Unix.
    #[cfg(unix)]
    assert!(!cli(
        root,
        &[
            "list",
            "unrelated.zip",
            "--name-rules",
            "view.json",
            "--json"
        ]
    )
    .status
    .success());
    let extract = cli(
        root,
        &[
            "x",
            "test.zip",
            "-o",
            "out",
            "--name-rules",
            "view.json",
            "--no-recursive",
        ],
    );
    assert!(extract.status.success(), "{extract:?}");
    let mut files = vec![root.join("out")];
    let mut found = vec![];
    while let Some(path) = files.pop() {
        if path.is_dir() {
            files.extend(fs::read_dir(path).unwrap().map(|e| e.unwrap().path()));
        } else {
            found.push(path);
        }
    }
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].file_name().unwrap(), good);
    assert_eq!(fs::read(&found[0]).unwrap(), b"editor");
    assert!(!cli(root, &["enc", "test.zip", "--decode-name", "7=GBK"])
        .status
        .success());
    assert!(
        !cli(root, &["list", "test.zip", "--pick-encoding", "--json"])
            .status
            .success()
    );
    assert!(
        !cli(root, &["x", "a.zip", "b.zip", "--name-rules", "view.json"])
            .status
            .success()
    );
}
