use serde_json::{json, Value};
use std::{
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn managed_library_uses_stdin_and_preserves_significant_spaces() {
    let dir = tempfile::tempdir().unwrap();
    let call = |request: Value, ok: bool| {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_smartzip"))
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .args(["--db", "fixture.sqlite", "--no-config", "library"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(cli.stdin.take().unwrap(), "{request}").unwrap();
        let result = cli.wait_with_output().unwrap();
        assert_eq!(result.status.success(), ok);
        assert!(result.stderr.is_empty());
        let reply = serde_json::from_slice::<Value>(&result.stdout).unwrap();
        assert_eq!(reply["ok"], ok);
        reply
    };
    call(json!({"op":"add","value":"  sample  "}), true);
    let password = call(json!({"op":"list","q":"sample"}), true)["items"][0].clone();
    assert_eq!(password["value"], "  sample  ");
    assert_eq!(password["success_count"], 0);
    call(json!({"op":"disable","ids":[password["id"]]}), true);
    assert_eq!(
        call(json!({"op":"list","disabled":false}), true)["total"],
        0
    );
    let error = call(
        json!({"op":"import","values":["unexpected","invalid\ninput"]}),
        false,
    );
    assert!(!error.to_string().contains("invalid\\ninput"));
    assert_eq!(call(json!({"op":"status"}), true)["passwords"], 1);
    call(json!({"op":"edit","id":password["id"],"value":"new"}), true);
    let rows = call(json!({"op":"list","disabled":true}), true);
    assert_eq!(rows["items"][0]["value"], "new");
}
