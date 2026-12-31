use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

fn process(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_smartzip"));
    cmd.current_dir(dir)
        .env("TMPDIR", dir)
        .args(["--no-config", "--db", "state.db"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}
fn run(dir: &Path, args: &[&str], input: &[u8], code: i32) -> Output {
    let mut child = process(dir, args).spawn().unwrap();
    let mut writer = child.stdin.take().unwrap();
    let result = std::thread::scope(|s| {
        s.spawn(move || {
            let _ = writer.write_all(input);
        });
        child.wait_with_output().unwrap()
    });
    assert_eq!(
        result.status.code(),
        Some(code),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    result
}
fn terminal(bytes: &[u8], command: &str, code: i32) -> Value {
    let mut events = std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| {
            let e: Value = serde_json::from_str(line).unwrap();
            assert_eq!(e["command"], command);
            assert_eq!(e["schema_version"], 1);
            e
        })
        .collect::<Vec<_>>();
    let end = events.pop().unwrap();
    assert!(events.iter().all(|v| v["event"] != "result"));
    assert_eq!(end["event"], "result");
    assert_eq!(end["exit_code"], code);
    end
}
fn archive(dir: &Path, bytes: &[u8]) -> Vec<u8> {
    let z = run(
        dir,
        &[
            "a",
            "-",
            "--stdin-name",
            "data.bin",
            "--level",
            "0",
            "-f",
            "zip",
            "-o",
            "-",
            "--events",
        ],
        bytes,
        0,
    );
    assert_eq!(terminal(&z.stderr, "write", 0)["bytes"], z.stdout.len());
    z.stdout
}

#[test]
#[ignore = "native 7-Zip and archive worker"]
fn roundtrip_keeps_raw_channels_disjoint_and_stdin_stateless() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let bytes = (0..=255).collect::<Vec<u8>>().repeat(1031);
    let zip = archive(d, &bytes);
    for args in [
        vec!["cat", "-", "--name", "data.bin"],
        vec!["p", "-", "-m", "0"],
        vec!["x", "-", "--stdout", "--member", "0"],
        vec!["x", "-", "-o", "-", "--member", "0"],
    ] {
        let mut args = args;
        args.push("--events");
        let r = run(d, &args, &zip, 0);
        assert_eq!(terminal(&r.stderr, "cat", 0)["bytes"], bytes.len());
        assert!(r.stdout == bytes);
    }
    for (short, name) in [
        ("d", "detect"),
        ("l", "list"),
        ("t", "test"),
        ("x", "extract"),
    ] {
        let mut args = vec![short, "-", "--events"];
        if short == "x" {
            args.extend(["-o", "out", "--manifest"]);
        }
        let r = run(d, &args, &zip, 0);
        assert_eq!(terminal(&r.stdout, name, 0)["status"], "completed");
        assert!(r.stderr.is_empty());
    }
    let list: Value =
        serde_json::from_slice(&run(d, &["l", "-", "--json"], &zip, 0).stdout).unwrap();
    assert_eq!(list["command"], "list");
    assert_eq!(list["exit_code"], 0);
    assert!(!d.join("state.db").exists());
    assert!(!d.join("-").exists());
    assert!(!d.join("data.bin").exists());
    assert!(d.join("out").exists());
}

#[test]
#[ignore = "native 7-Zip and archive worker"]
fn corrupt_or_oversized_member_never_writes_a_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let data = b"test-zip-crc-mismatch-at-end";
    let mut zip = archive(d, data);
    let too_large = run(
        d,
        &["p", "-", "-m", "0", "--events", "--max-output-bytes", "10"],
        &zip,
        1,
    );
    assert_eq!(
        terminal(&too_large.stderr, "cat", 1)["category"],
        "resource_limit"
    );
    assert!(too_large.stdout.is_empty());
    let offset = zip.windows(data.len()).position(|v| v == data).unwrap();
    zip[offset + data.len() - 1] ^= 1;
    let broken = run(d, &["p", "-", "-m", "0", "--events"], &zip, 1);
    assert!(broken.stdout.is_empty());
    assert_eq!(
        terminal(&broken.stderr, "cat", 1)["category"],
        "corrupt_archive"
    );
    assert_eq!(d.read_dir().unwrap().count(), 0);
}

#[test]
fn stdin_limits_and_incompatible_inputs_fail_before_decoding() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let size = run(
        d,
        &["l", "-", "--max-input-bytes", "1", "--json"],
        b"excess",
        1,
    );
    let value: Value = serde_json::from_slice(&size.stdout).unwrap();
    assert_eq!(value["category"], "resource_limit");
    assert_eq!(value["command"], "list");
    for args in [
        vec!["p", "-", "-m", "0", "--password-stdin"],
        vec![
            "x",
            "-",
            "--member",
            "0",
            "--stdout",
            "--on-conflict",
            "rename",
        ],
        vec!["x", "-", "--member", "0", "-o", "-", "--json"],
        vec![
            "a",
            "-",
            "--stdin-name",
            "../escape",
            "-o",
            "-",
            "-f",
            "zip",
        ],
        vec!["a", "-", "-o", "-", "-f", "zip", "--password-stdin"],
        vec!["a", "-", "-o", "-", "-f", "zip", "--volume-bytes", "1"],
    ] {
        let r = run(d, &args, b"", 1);
        assert!(r.stdout.is_empty(), "{args:?}");
        assert!(!r.stderr.is_empty());
    }
    assert_eq!(d.read_dir().unwrap().count(), 0);
}

#[test]
#[ignore = "native 7-Zip and archive worker"]
fn known_credential_stdin_never_appears_in_events() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let key = b"synthetic test credential";
    fs::write(d.join("data"), b"hello").unwrap();
    let written = run(
        d,
        &[
            "a",
            "data",
            "-o",
            "archive.zip",
            "--password-stdin",
            "--events",
        ],
        key,
        0,
    );
    terminal(&written.stdout, "write", 0);
    let raw = run(
        d,
        &[
            "p",
            "archive.zip",
            "-m",
            "0",
            "--password-stdin",
            "--events",
        ],
        key,
        0,
    );
    terminal(&raw.stderr, "cat", 0);
    assert_eq!(raw.stdout, b"hello");
    for output in [&written.stderr, &written.stdout, &raw.stderr] {
        assert!(!output.windows(key.len()).any(|s| s == key));
    }
}

#[test]
#[ignore = "native 7-Zip and archive worker"]
fn duplicate_decision_and_dry_run_have_explicit_terminal_results() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    fs::write(d.join("archive.zip"), archive(d, b"hello")).unwrap();
    run(d, &["x", "archive.zip", "-o", "one", "--events"], b"", 0);
    for (policy, code) in [("ask", 3), ("skip", 0), ("extract", 0)] {
        let r = run(
            d,
            &[
                "x",
                "archive.zip",
                "-o",
                policy,
                "--events",
                "--on-duplicate",
                policy,
            ],
            b"",
            code,
        );
        let end = terminal(&r.stdout, "extract", code);
        match policy {
            "ask" => {
                assert_eq!(end["status"], "pending_decision");
                assert_eq!(end["result"]["pending_decision_count"], 1);
            }
            "skip" => assert_eq!(end["result"]["history_duplicate_skipped_count"], 1),
            _ => assert!(d.join(policy).exists()),
        }
    }
    let preview = run(
        d,
        &["x", "archive.zip", "-o", "preview", "--dry-run", "--events"],
        b"",
        0,
    );
    let result = terminal(&preview.stdout, "extract", 0);
    assert!(result["result"]["plans"].is_array());
    assert!(!d.join("preview").exists());
}

#[cfg(unix)]
#[test]
fn cancellation_while_upstream_idle_removes_the_spool() {
    use std::time::{Duration, Instant};
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let mut child = process(d, &["p", "-", "-m", "0", "--events"])
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"waiting for more data").unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let wait = |child: &mut std::process::Child| {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("timed out waiting for child");
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    while d.read_dir().unwrap().next().is_none() {
        wait(&mut child);
    }
    use std::os::unix::fs::PermissionsExt;
    let spool = d.read_dir().unwrap().next().unwrap().unwrap();
    assert_eq!(spool.metadata().unwrap().permissions().mode() & 0o077, 0);
    // SAFETY: only the test's own, still unreaped child is signalled.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    while child.try_wait().unwrap().is_none() {
        wait(&mut child);
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130));
    assert_eq!(terminal(&output.stderr, "cat", 130)["status"], "cancelled");
    assert!(output.stdout.is_empty());
    assert_eq!(d.read_dir().unwrap().count(), 0);
}

#[test]
#[ignore = "native 7-Zip and archive worker"]
fn service_uses_the_password_in_its_one_request() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let secret = "  synthetic service credential  ";
    fs::write(dir.join("data"), b"hello").unwrap();
    run(
        &dir,
        &["a", "data", "-o", "archive.zip", "--password-stdin"],
        secret.as_bytes(),
        0,
    );
    let mut request = smartzip_sdk::Request::selected(
        smartzip_sdk::Operation::Extract,
        vec![dir.join("archive.zip")],
    );
    request.output = Some(dir.join("result"));
    request.password = Some(secret.to_owned());
    request.temporary = true;
    let output = run(
        &dir,
        &["--stateless", "service"],
        &request.encode().unwrap(),
        0,
    );
    for bytes in [&output.stdout, &output.stderr] {
        assert!(!bytes.windows(secret.len()).any(|s| s == secret.as_bytes()));
    }
    let report: smartzip_sdk::Report = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report.status, "completed");
}

#[test]
#[ignore = "native 7-Zip and archive worker"]
fn session_park_cancel_resume_and_reuse_catalog() {
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let path = dir.join("data.zip");
    let size = 64 << 20;
    fs::write(&path, archive(&dir, &vec![42; size])).unwrap();
    let mut child = process(&dir, &["session"]).spawn().unwrap();
    let mut send = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    fn next(input: &mut impl BufRead) -> Value {
        let mut line = String::new();
        input.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
    writeln!(
        send,
        "{}",
        json!({"protocol":"v3","op":"open","inputs":[path]})
    )
    .unwrap();
    assert_eq!(next(&mut reader)["ok"], true);
    for (op, action) in [
        ("extract_controlled", "c"),
        ("extract_partial_controlled", "r"),
    ] {
        let out = dir.join(op);
        writeln!(send, "{}\np", json!({"op":op,"members":[0],"output":out})).unwrap();
        assert_eq!(
            next(&mut reader),
            json!({"event":"control","state":"paused","sequence":1})
        );
        assert!(!out.exists());
        writeln!(send, "{action}").unwrap();
        let event = next(&mut reader);
        assert_eq!(event["sequence"], 2);
        let result = next(&mut reader);
        if action == "c" {
            assert_eq!(event["state"], "cancelling");
            assert_eq!(result, json!({"ok":false,"error":"cancelled"}));
            assert!(!out.exists());
        } else {
            assert_eq!(event["state"], "running");
            assert_eq!(result["ok"], true);
            assert_eq!(result["files"][0]["size"], size);
            assert_eq!(result["failed"], json!([]));
            assert_eq!(
                fs::metadata(out.join("data.bin")).unwrap().len(),
                size as u64
            );
        }
        writeln!(
            send,
            "p\nr\nc\n{}",
            json!({"op":"read","index":0,"offset":5,"length":3})
        )
        .unwrap();
        assert_eq!(next(&mut reader)["length"], 3);
        let mut body = [0; 3];
        reader.read_exact(&mut body).unwrap();
        assert_eq!(body, [42; 3]);
    }
    drop(send);
    assert!(child.wait().unwrap().success());
}

#[test]
#[ignore = "native 7-Zip and archive worker"]
fn session_requires_verified_encrypted_data_before_remembering_a_password() {
    use smartzip_db::{password::PasswordRepository, SmartZipDb};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let secret = "  session test only  ";
    fs::write(dir.join("page"), b"hello").unwrap();
    run(
        &dir,
        &["a", "page", "-o", "pages.zip", "--password-stdin"],
        secret.as_bytes(),
        0,
    );
    let db = SmartZipDb::open(dir.join("state.db")).unwrap();
    let passwords = PasswordRepository::new(db.connection());
    let session = |password: Option<&str>, temporary: bool, operation: &str| {
        let open = serde_json::json!({"protocol":"v3","op":"open","inputs":[dir.join("pages.zip")],"password":password,"temporary":temporary});
        let input = format!("{open}\n{operation}\n");
        let output = run(&dir, &["session"], input.as_bytes(), 0);
        assert!(!output
            .stdout
            .windows(secret.len())
            .any(|w| w == secret.as_bytes()));
        let mut replies = output.stdout.split(|&b| b == b'\n');
        let header: Value = serde_json::from_slice(replies.next().unwrap()).unwrap();
        assert_eq!(header["entries"][0]["encrypted"], true);
        let reply: Value = serde_json::from_slice(replies.next().unwrap()).unwrap();
        reply
    };
    let test = r#"{"op":"test"}"#;
    assert_eq!(
        session(Some(secret), false, r#"{"op":"close"}"#)["ok"],
        true
    );
    assert_eq!(
        session(Some("wrong"), false, test)["error"],
        "password_required"
    );
    assert_eq!(session(Some(secret), true, test)["verified"], 1);
    assert!(passwords.ranked_candidates(0).unwrap().is_empty());
    assert_eq!(session(Some(secret), false, test)["verified"], 1);
    let record = passwords.get_by_value(secret).unwrap().unwrap();
    assert_eq!(record.success_count, 1);
    assert_eq!(
        session(
            None,
            true,
            r#"{"op":"read","index":0,"offset":0,"length":5}"#
        )["verified"],
        true
    );
    passwords.disable(record.id).unwrap();
    assert_eq!(session(None, true, test)["error"], "password_required");
}
