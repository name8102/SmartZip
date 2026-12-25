//! Exercise the production parent pipe and worker on a genuine partial split.
//! Each process inherits a disposable registry; no application state is used.
#![cfg(unix)]

use smartzip_archive::write::*;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

fn subprocess(role: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "killed_native_writer",
            "--include-ignored",
            "--nocapture",
        ])
        .env("SMARTZIP_RECOVERY_TEST", role);
    command
}

fn writer() {
    let request = WriteRequest {
        output: "result.zip".into(),
        inputs: vec!["private-input".into()],
        options: WriteOptions {
            level: Some(0),
            volume_bytes: Some(4 * 1024 * 1024),
            ..Default::default()
        },
        ..Default::default()
    };
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(execute(request, CancellationToken::new(), |progress| {
            if progress.phase == "splitting" && progress.completed > 0 {
                let pid: i32 = fs::read_to_string("worker.pid")
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                assert!(pid > 1);
                assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
                println!("SPLITTING {pid}");
                std::io::stdout().flush().unwrap();
                std::thread::park();
            }
        }));
    panic!("write did not pause: {result:?}");
}

#[test]
#[ignore = "native 7-Zip, worker and Unix process control"]
fn killed_native_writer() {
    match std::env::var("SMARTZIP_RECOVERY_TEST").as_deref() {
        Ok("writer") => return writer(),
        Ok("supervisor") => {}
        _ => {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let status = subprocess("supervisor")
                .current_dir(&root)
                .env("SMARTZIP_CONFIG", root.join("settings.toml"))
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
    }
    let root = std::env::current_dir().unwrap();
    fs::File::create_new("private-input")
        .unwrap()
        .set_len(128 * 1024 * 1024)
        .unwrap();
    fs::write(
        "wrapper",
        b"#!/bin/sh\necho $$ > worker.pid\nexec \"$TEST_WRITER_BIN\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions("wrapper", fs::Permissions::from_mode(0o700)).unwrap();
    let mut host = subprocess("writer")
        .env("SMARTZIP_ARCHIVE_WORKER", root.join("wrapper"))
        .env(
            "TEST_WRITER_BIN",
            env!("CARGO_BIN_EXE_smartzip-archive-worker"),
        )
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stopped = BufReader::new(host.stdout.take().unwrap())
        .lines()
        .find_map(|line| {
            line.unwrap()
                .split_once("SPLITTING ")
                .and_then(|(_, id)| id.parse::<i32>().ok())
        })
        .expect("paused during the first part");
    struct Resume(i32);
    impl Drop for Resume {
        fn drop(&mut self) {
            unsafe {
                libc::kill(self.0, libc::SIGCONT);
            }
        }
    }
    let resume = Resume(stopped);
    let active = known_residues().unwrap().pop().unwrap();
    assert_eq!(active.state, SaveState::Active);
    assert!(active.stage.join("new-0").exists());
    assert!(!active.stage.join("new-31").exists());
    let stage = active.stage;
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                assert!(cleanup_residue(&stage).is_err());
                assert!(recover(&stage).is_err());
                assert_eq!(list_residues(&root).unwrap()[0].state, SaveState::Active);
            });
        }
    });
    host.kill().unwrap();
    host.wait().unwrap();
    // Linux also has PR_SET_PDEATHSIG, which can kill a stopped child.
    #[cfg(target_os = "macos")]
    {
        assert_eq!(known_residues().unwrap()[0].state, SaveState::Active);
        assert!(cleanup_residue(&stage).is_err());
    }
    drop(resume);
    std::thread::sleep(Duration::from_millis(500));
    let item = known_residues().unwrap().pop().unwrap();
    assert_eq!(item.state, SaveState::Discardable, "{item:?}");
    assert!(item.bytes >= 128 * 1024 * 1024);
    assert!(
        !stage.join("new-31").exists(),
        "orphan continued to the last part"
    );
    let receipt = root
        .join(".smartzip-recovery")
        .join(stage.file_name().unwrap());
    assert!(!fs::read_to_string(receipt)
        .unwrap()
        .contains("private-input"));
    assert!(!Path::new("result.zip.001").exists());
    fs::write(stage.join("not-ours"), b"external").unwrap();
    assert!(cleanup_residue(&stage).is_err());
    assert_eq!(fs::read(stage.join("not-ours")).unwrap(), b"external");
    fs::remove_file(stage.join("not-ours")).unwrap();
    cleanup_residue(&stage).unwrap();
    assert!(!stage.exists());
    assert!(known_residues().unwrap().is_empty());
    assert_eq!(
        fs::metadata("private-input").unwrap().len(),
        128 * 1024 * 1024
    );

    let legacy = root.join(".smartzip-save-legacy");
    fs::create_dir(&legacy).unwrap();
    fs::write(legacy.join("new-0"), b"someone else's data").unwrap();
    assert_eq!(
        list_residues(&root).unwrap()[0].state,
        SaveState::Unverified
    );
    assert!(cleanup_residue(&legacy).is_err() && recover(&legacy).is_err());
    assert_eq!(
        fs::read(legacy.join("new-0")).unwrap(),
        b"someone else's data"
    );
}
