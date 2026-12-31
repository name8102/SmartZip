//! Exercise the same opaque selection through each native entry point.
//! Neither the input path spelling nor native acceptance of a trailer should
//! change the selected member; physical replacement must invalidate it.
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn invoke(dir: &Path, args: &[&str], request: Option<Value>, success: bool) -> Value {
    let mut process = Command::new(env!("CARGO_BIN_EXE_smartzip"))
        .current_dir(dir)
        .args(["--stateless", "--no-config", "--non-interactive"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(request) = request {
        writeln!(process.stdin.take().unwrap(), "{request}").unwrap();
    }
    let output = process.wait_with_output().unwrap();
    assert_eq!(output.status.success(), success, "{args:?}: {output:?}");
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {output:?}"))
}

fn zip(dir: &Path, names: &[&str]) -> Vec<u8> {
    for name in names {
        fs::write(dir.join(name), name).unwrap();
    }
    let mut args = vec!["a", "-o", "temp.zip", "--json"];
    args.extend_from_slice(names);
    invoke(dir, &args, None, true);
    let path = dir.join("temp.zip");
    let data = fs::read(&path).unwrap();
    fs::remove_file(path).unwrap();
    data
}

fn padded_tar(length: usize) -> Vec<u8> {
    let mut bytes = vec![0; length];
    bytes[..5].copy_from_slice(b"a.txt");
    bytes[100..108].copy_from_slice(b"0000644\0");
    bytes[124..136].copy_from_slice(b"00000000005\0");
    bytes[148..156].fill(b' ');
    bytes[156] = b'0';
    bytes[257..263].copy_from_slice(b"ustar\0");
    let sum: usize = bytes[..512].iter().map(|&b| usize::from(b)).sum();
    bytes[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    bytes[512..517].copy_from_slice(b"a.txt");
    bytes
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn stable_ranges_across_session_plan_and_extract_but_not_replacement() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let mut tail = zip(&dir, &["a.txt"]);
    tail.extend_from_slice(b"trailer");
    for (name, data) in [
        ("short.tar", padded_tar(10240)),
        // A long zero run is not included in the scanner's padding lookahead.
        ("long.tar", padded_tar(2 << 20)),
        ("tail.zip", tail),
    ] {
        let path = dir.join(name);
        fs::write(&path, &data).unwrap();
        let listing = invoke(&dir, &["list", name, "--json"], None, true);
        let id = listing["catalog_id"].as_str().unwrap();
        let session = invoke(
            &dir,
            &["session"],
            Some(json!({
                "protocol":"v3", "op":"open", "inputs":[path]
            })),
            true,
        );
        assert_eq!(session["catalog_id"], id, "{name}: {session}");
        for mode in ["auto", "all"] {
            let output = format!("{name}-{mode}");
            let mut args = vec![
                "x",
                name,
                "-o",
                &output,
                "--member",
                "0",
                "--catalog-id",
                id,
                "--embedded",
                mode,
                "--json",
                "--dry-run",
            ];
            let preview = invoke(&dir, &args, None, true);
            let plan = &preview["plans"][0];
            assert_eq!(plan["catalog_id"], id);
            assert!(!dir.join(&output).exists());
            args.pop();
            let report = invoke(&dir, &args, None, true);
            assert_eq!(report["archive_results"][0]["catalog_id"], id);
            assert_eq!(
                fs::read(plan["paths"][0]["target"].as_str().unwrap()).unwrap(),
                b"a.txt"
            );
        }

        fs::rename(&path, dir.join(format!("old-{name}"))).unwrap();
        let mut replacement = data;
        replacement.push(0);
        fs::write(&path, replacement).unwrap();
        let result = invoke(
            &dir,
            &[
                "x",
                name,
                "-o",
                "rejected",
                "--catalog-id",
                id,
                "--member",
                "0",
                "--json",
            ],
            None,
            false,
        );
        assert_eq!(result["category"], "stale_catalog");
        assert!(dir.join("rejected").read_dir().unwrap().next().is_none());
    }
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn multi_root_indices_and_name_rules_never_bind_an_implicit_root() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let path = dir.join("carrier.bin");
    let data = [zip(&dir, &["a.txt"]), zip(&dir, &["b.txt"])].concat();
    fs::write(&path, &data).unwrap();
    let session = invoke(
        &dir,
        &["session"],
        Some(json!({
            "protocol":"v3", "op":"open", "inputs":[path]
        })),
        true,
    );
    let payloads = session["payloads"].as_array().unwrap();
    assert_eq!(payloads.len(), 2);
    for args in [
        &["enc", "carrier.bin", "--json"][..],
        &["x", "carrier.bin", "--member", "0", "--json"],
        &["x", "carrier.bin", "--decode-name", "0=GBK", "--json"],
    ] {
        let result = invoke(&dir, args, None, false);
        assert_eq!(result["category"], "ambiguous_payload", "{result}");
        assert_eq!(result["payloads"], session["payloads"]);
    }
    for (i, name) in ["a.txt", "b.txt"].iter().enumerate() {
        let id = payloads[i]["id"].as_str().unwrap();
        let preview = invoke(
            &dir,
            &["enc", "carrier.bin", "--payload", id, "--json"],
            None,
            true,
        );
        assert_eq!(preview["samples"][0]["selected"], *name);
        let listing = invoke(
            &dir,
            &["list", "carrier.bin", "--payload", id, "--json"],
            None,
            true,
        );
        let chosen = invoke(
            &dir,
            &["session"],
            Some(json!({
                "protocol":"v3","op":"open","inputs":[path],"payload":id
            })),
            true,
        );
        assert_eq!(chosen["catalog_id"], listing["catalog_id"]);
        assert_eq!(chosen["entries"][0]["path"], *name);
    }
    fs::write(&path, [data.as_slice(), b"trailer"].concat()).unwrap();
    let id = payloads[0]["id"].as_str().unwrap();
    let expired = invoke(
        &dir,
        &["enc", "carrier.bin", "--payload", id, "--json"],
        None,
        false,
    );
    assert_eq!(expired["category"], "stale_catalog");
}

#[test]
#[ignore = "native 7-Zip and worker"]
fn off_retains_the_strict_name_gate_for_disguised_zip() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let names = [
        "目录/图片.jpg",
        "目录/说明文档.txt",
        "目录/简体中文测试文件.txt",
        "目录/游戏说明.txt",
    ];
    let raw: Vec<_> = names
        .iter()
        .map(|s| smartzip_encoding::encode_name(s, "GBK").unwrap())
        .collect();
    let placeholders: Vec<_> = raw
        .iter()
        .enumerate()
        .map(|(i, bytes)| char::from(b'A' + i as u8).to_string().repeat(bytes.len()))
        .collect();
    let mut bytes = zip(
        &dir,
        &placeholders.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    for (placeholder, name) in placeholders.iter().zip(raw) {
        let offsets = bytes
            .windows(name.len())
            .enumerate()
            .filter_map(|(i, b)| (b == placeholder.as_bytes()).then_some(i))
            .collect::<Vec<_>>();
        // Stored file content may also equal the placeholder. Patch headers only.
        for i in [offsets[0], *offsets.last().unwrap()] {
            bytes[i..i + name.len()].copy_from_slice(&name);
        }
    }
    let path = dir.join("plain.bin");
    fs::write(&path, bytes).unwrap();
    for op in ["list", "extract"] {
        let mut request = json!({"protocol":"v3","op":op,"inputs":[path],"inputs_mode":"authorized",
            "rules":{"root_scan":"off","require_name_decision":true}});
        if op == "extract" {
            request["output"] = json!(dir.join("out"));
        }
        let result = invoke(&dir, &["service"], Some(request), false);
        assert_eq!(result["category"], "needs_name_decision", "{result}");
    }
}

#[test]
fn obsolete_service_and_session_requests_are_rejected_before_open() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let input = dir.join("missing.zip");
    let output = dir.join("must-not-exist");
    let result = invoke(
        &dir,
        &["service"],
        Some(json!({
            "protocol":"v2","op":"extract","inputs":[input],"output":output,
            "rules":{"max_files":100,"max_output_bytes":65536}
        })),
        false,
    );
    assert_eq!(result["category"], "protocol_mismatch");
    assert!(!output.exists());
    let reply = invoke(
        &dir,
        &["session"],
        Some(json!({
            "protocol":"v2","op":"open","inputs":[input]
        })),
        true,
    );
    assert_eq!(reply, json!({"ok":false,"error":"protocol_mismatch"}));
}
