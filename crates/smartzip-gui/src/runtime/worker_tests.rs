use super::*;
use std::{
    path::Path,
    time::{Duration, Instant},
};

fn spawn_job(request: JobRequest) -> Result<JobHandle, String> {
    spawn_job_at(request, 0)
}

fn config() -> smartzip_config::ResolvedConfig {
    let mut config = smartzip_config::ResolvedConfig::load(None).unwrap();
    config
        .apply(&[
            ("limits.min_free_bytes".into(), toml::Value::Integer(0)),
            ("state.mode".into(), toml::Value::String("off".into())),
            (
                "passwords.mode".into(),
                toml::Value::String("manual".into()),
            ),
        ])
        .unwrap();
    config
}
fn config_with_database(path: &Path) -> smartzip_config::ResolvedConfig {
    let mut config = config();
    config
        .apply(&[
            (
                "state.mode".into(),
                toml::Value::String("read-write".into()),
            ),
            (
                "state.database".into(),
                toml::Value::String(path.to_string_lossy().into_owned()),
            ),
            ("passwords.save_success".into(), toml::Value::Boolean(true)),
            (
                "passwords.record_statistics".into(),
                toml::Value::Boolean(true),
            ),
        ])
        .unwrap();
    config
}
fn fixture(directory: &Path, encrypted: bool) -> std::path::PathBuf {
    std::fs::write(directory.join("hello.txt"), b"GUI runtime acceptance\n").unwrap();
    let archive = directory.join("fixture.zip");
    let seven = ["7zz", "7z"]
        .into_iter()
        .find(|name| {
            std::process::Command::new(name)
                .arg("i")
                .output()
                .is_ok_and(|output| output.status.success())
        })
        .expect("7zz or 7z required for backend acceptance");
    let mut command = std::process::Command::new(seven);
    command.current_dir(directory).args(["a", "-tzip"]);
    if encrypted {
        command.arg("-pRuntimeFixtureOnly");
    }
    let output = command
        .arg(&archive)
        .arg("hello.txt")
        .output()
        .expect("7zz or 7z required for backend acceptance");
    assert!(output.status.success(), "fixture creation failed");
    archive
}
fn finish(handle: &JobHandle) -> (JobOutcome, Vec<smartzip_core::TaskEvent>) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut events = vec![];
    loop {
        for message in handle.drain() {
            match message {
                JobMessage::Event(event) => events.push(event),
                JobMessage::Step(_, _) => {}
                JobMessage::Finished(outcome) => return (outcome, events),
                JobMessage::Failed(error) => panic!("worker failed: {error}"),
                JobMessage::Prompt(_) => panic!("unexpected interaction"),
            }
        }
        assert!(Instant::now() < deadline, "worker timeout");
        std::thread::sleep(Duration::from_millis(5));
    }
}
#[test]
#[ignore = "requires installed 7zz or 7z; run with --include-ignored for backend acceptance"]
fn real_backend_detect_list_test_extract_preserve_source() {
    let temp = tempfile::tempdir().unwrap();
    let archive = fixture(temp.path(), false);
    for operation in [
        TaskOperation::Detect,
        TaskOperation::List,
        TaskOperation::Test,
        TaskOperation::Extract,
    ] {
        let handle = spawn_job(JobRequest {
            operation,
            paths: vec![archive.clone()],
            settings: TaskSettings {
                output: Some(temp.path().join("output")),
                recursive: Some(false),
                ..Default::default()
            },
            resolved: Some(config()),
        })
        .unwrap();
        let (outcome, events) = finish(&handle);
        assert_eq!(outcome.status, "completed", "{:?}", outcome.detail);
        assert!(
            events
                .iter()
                .any(|event| matches!(event.kind, smartzip_core::TaskEventKind::Route(_))),
            "missing real backend event"
        );
        if operation == TaskOperation::List {
            let JobDetail::Archive(view) = outcome.detail else {
                panic!("missing archive view")
            };
            let row = view
                .catalog
                .get(view.catalog.get(smartzip_files::ROOT).children[0]);
            assert_eq!(&*row.name, "hello.txt");
            let session = view.session.as_ref().unwrap();
            assert!(
                view.original.is_some(),
                "whole ZIP must be editable: {:?}",
                session.write_source().err()
            );
            let before = session.metrics();
            let bytes = io_runtime()
                .unwrap()
                .block_on(session.read_complete(
                    row.index().unwrap() as u32,
                    8192,
                    CancellationToken::new(),
                ))
                .unwrap();
            assert_eq!(bytes, b"GUI runtime acceptance\n");
            assert_eq!(session.metrics().catalogs_opened, before.catalogs_opened);
            assert_eq!(session.metrics().workers_started, before.workers_started);
        }
        assert!(archive.exists());
    }
    assert_eq!(
        std::fs::read(temp.path().join("output/fixture/hello.txt")).unwrap(),
        b"GUI runtime acceptance\n"
    );
}
#[test]
#[ignore = "requires installed 7zz or 7z; run with --include-ignored for backend acceptance"]
fn real_backend_password_wait_cancels_without_output_or_source_deletion() {
    let temp = tempfile::tempdir().unwrap();
    let archive = fixture(temp.path(), true);
    let handle = spawn_job(JobRequest {
        operation: TaskOperation::Extract,
        paths: vec![archive.clone()],
        settings: TaskSettings {
            output: Some(temp.path().join("output")),
            delete_source: Some(true),
            ..Default::default()
        },
        resolved: Some(config()),
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let pending;
    'wait: loop {
        for message in handle.drain() {
            match message {
                JobMessage::Prompt(InteractionRequest::Password { respond, .. }) => {
                    pending = respond;
                    break 'wait;
                }
                JobMessage::Finished(outcome) => {
                    panic!("finished without password prompt: {}", outcome.status)
                }
                JobMessage::Failed(error) => panic!("{error}"),
                _ => {}
            }
        }
        assert!(Instant::now() < deadline, "password wait timeout");
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.cancel();
    let (outcome, _) = finish(&handle);
    assert_eq!(outcome.status, "cancelled");
    assert!(pending.is_closed());
    assert!(archive.exists());
    assert!(!temp.path().join("output/fixture/hello.txt").exists());
}

#[test]
#[ignore = "requires installed 7zz or 7z; run with --include-ignored for backend acceptance"]
fn real_backend_success_recycles_only_explicit_source() {
    let temp = tempfile::tempdir().unwrap();
    let archive = fixture(temp.path(), false);
    let untouched = temp.path().join("unrelated.zip");
    std::fs::copy(&archive, &untouched).unwrap();
    let handle = spawn_job(JobRequest {
        operation: TaskOperation::Extract,
        paths: vec![archive.clone()],
        settings: TaskSettings {
            output: Some(temp.path().join("output")),
            recursive: Some(false),
            delete_source: Some(true),
            ..Default::default()
        },
        resolved: Some(config()),
    })
    .unwrap();
    let (outcome, _) = finish(&handle);
    assert_eq!(outcome.status, "completed");
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    assert!(!archive.exists());
    assert!(untouched.exists());
    assert_eq!(
        std::fs::read(temp.path().join("output/fixture/hello.txt")).unwrap(),
        b"GUI runtime acceptance\n"
    );
}

#[test]
#[ignore = "requires installed 7zz or 7z; run with --include-ignored for backend acceptance"]
fn changed_source_invalidates_catalog_and_keeps_original_input() {
    let temp = tempfile::tempdir().unwrap();
    let archive = fixture(temp.path(), true);
    let handle = spawn_job(JobRequest {
        operation: TaskOperation::Extract,
        paths: vec![archive.clone()],
        settings: TaskSettings {
            output: Some(temp.path().join("output")),
            recursive: Some(false),
            delete_source: Some(true),
            ..Default::default()
        },
        resolved: Some(config()),
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    'wait: loop {
        for message in handle.drain() {
            match message {
                JobMessage::Prompt(InteractionRequest::Password { respond, .. }) => {
                    let contents = std::fs::read(&archive).unwrap();
                    let replacement = temp.path().join("replacement.zip");
                    std::fs::write(&replacement, contents).unwrap();
                    std::fs::rename(replacement, &archive).unwrap();
                    assert!(respond.send(Some("RuntimeFixtureOnly".into())).is_ok());
                    break 'wait;
                }
                JobMessage::Finished(outcome) => {
                    panic!("finished without password prompt: {}", outcome.status)
                }
                JobMessage::Failed(error) => panic!("{error}"),
                _ => {}
            }
        }
        assert!(Instant::now() < deadline, "password wait timeout");
        std::thread::sleep(Duration::from_millis(5));
    }
    let (outcome, events) = finish(&handle);
    assert_eq!(outcome.status, "failed");
    assert!(archive.exists());
    assert!(!temp.path().join("output/fixture/hello.txt").exists());
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains("RuntimeFixtureOnly"));
    assert!(!outcome
        .detail
        .diagnostics()
        .unwrap()
        .unwrap()
        .contains("RuntimeFixtureOnly"));
}

#[test]
#[ignore = "requires installed 7zz or 7z; run with --include-ignored for backend acceptance"]
fn real_backend_temporary_password_is_not_persisted() {
    let temp = tempfile::tempdir().unwrap();
    let archive = fixture(temp.path(), true);
    let database = temp.path().join("temporary-passwords.db");
    let handle = spawn_job(JobRequest {
        operation: TaskOperation::Extract,
        paths: vec![archive],
        settings: TaskSettings {
            output: Some(temp.path().join("output")),
            passwords: vec!["RuntimeFixtureOnly".into()],
            temporary_passwords: true,
            ..Default::default()
        },
        resolved: Some(config_with_database(&database)),
    })
    .unwrap();
    let (outcome, events) = finish(&handle);
    assert_eq!(outcome.status, "completed", "{:?}", outcome.detail);
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains("RuntimeFixtureOnly"));
    assert!(!outcome
        .detail
        .diagnostics()
        .unwrap()
        .unwrap()
        .contains("RuntimeFixtureOnly"));
    let db = smartzip_db::SmartZipDb::open_read_only(&database).unwrap();
    assert!(
        smartzip_db::password::PasswordRepository::new(db.connection())
            .ranked_candidates(100)
            .unwrap()
            .is_empty()
    );
}

#[test]
#[ignore = "requires installed 7z; run with --include-ignored for backend acceptance"]
fn real_backend_source_recycling_removes_the_successful_volume_set() {
    for all in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let payload: Vec<u8> = (0..40_000u32)
            .flat_map(|n| n.wrapping_mul(2654435761).to_le_bytes())
            .collect();
        std::fs::write(temp.path().join("payload.bin"), &payload).unwrap();
        let created = std::process::Command::new("7z")
            .current_dir(temp.path())
            .args(["a", "-t7z", "-mx=0", "-v64k", "bundle.7z", "payload.bin"])
            .output()
            .unwrap();
        assert!(created.status.success());
        let mut volumes: Vec<_> = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("bundle.7z.")
            })
            .collect();
        volumes.sort();
        let handle = spawn_job(JobRequest {
            operation: TaskOperation::Extract,
            paths: if all {
                volumes.clone()
            } else {
                vec![volumes[0].clone()]
            },
            settings: TaskSettings {
                output: Some(temp.path().join("output")),
                recursive: Some(false),
                delete_source: Some(true),
                ..Default::default()
            },
            resolved: Some(if all {
                config_with_database(&temp.path().join("execution.db"))
            } else {
                config()
            }),
        })
        .unwrap();
        let (outcome, events) = finish(&handle);
        let snapshots = handle.roots.snapshot();
        let roots: Vec<_> = snapshots.iter().filter(|n| n.parent_id.is_none()).collect();
        assert_eq!(
            roots.len(),
            1,
            "all physical volumes must share one control row"
        );
        let group = roots[0].volumes.as_ref().unwrap();
        assert_eq!(group.members.len(), volumes.len());
        assert_eq!(group.selected.len(), 1);
        assert!(group.selected[0].iter().all(|path| volumes.contains(path)));
        assert_eq!(outcome.status, "completed", "{:?}", outcome.detail);
        assert!(
            volumes.iter().all(|p| !p.exists()),
            "{:?}",
            outcome.warnings
        );
        let output = events
            .iter()
            .find_map(|event| match &event.kind {
                smartzip_core::TaskEventKind::OutputCreated { path } => {
                    Some(path.join("payload.bin"))
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(std::fs::read(output).unwrap(), payload);
    }
}

#[test]
#[ignore = "requires installed 7z; run with --include-ignored for backend acceptance"]
fn root_controls_keep_siblings_running_while_password_prompt_is_parked() {
    let temp = tempfile::tempdir().unwrap();
    let mut inputs = vec![];
    for (index, name) in ["locked", "second", "third"].iter().enumerate() {
        let dir = temp.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        let archive = fixture(&dir, index == 0);
        let renamed = dir.join(format!("{name}.zip"));
        std::fs::rename(archive, &renamed).unwrap();
        inputs.push(renamed);
    }
    let handle = spawn_job(JobRequest {
        operation: TaskOperation::Extract,
        paths: inputs.clone(),
        settings: TaskSettings {
            output: Some(temp.path().join("output")),
            ..Default::default()
        },
        resolved: Some(config_with_database(&temp.path().join("state.db"))),
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut pending = None;
    let mut cancelled = false;
    loop {
        for message in handle.drain() {
            match message {
                JobMessage::Prompt(InteractionRequest::Password { respond, .. }) => {
                    pending = Some(respond)
                }
                JobMessage::Prompt(_) => panic!("unexpected prompt"),
                JobMessage::Failed(error) => panic!("{error}"),
                JobMessage::Finished(outcome) => {
                    assert!(cancelled);
                    assert_eq!(outcome.status, "partial");
                    assert!(pending.as_ref().unwrap().is_closed());
                    for input in &inputs {
                        assert!(input.exists());
                    }
                    let files = handle.roots.snapshot();
                    assert_eq!(files.iter().filter(|f| f.parent_id.is_none()).count(), 3);
                    assert_eq!(files[0].root_outcome.as_deref(), Some("cancelled"));
                    assert_eq!(files[1].root_outcome.as_deref(), Some("completed"));
                    assert_eq!(files[2].root_outcome.as_deref(), Some("completed"));
                    return;
                }
                _ => {}
            }
        }
        // Both siblings must finish before cancelling the unanswered first root.
        // This catches preparation slots being held indefinitely by parked roots.
        let files = handle.roots.snapshot();
        if !cancelled
            && pending.is_some()
            && files
                .iter()
                .filter(|f| f.root_outcome.as_deref() == Some("completed"))
                .count()
                == 2
        {
            let root = files.iter().find(|f| f.path == inputs[0]).unwrap();
            assert!(handle.roots.set_paused(&root.root_id, true));
            assert!(handle.roots.cancel(&root.root_id));
            cancelled = true;
        }
        assert!(Instant::now() < deadline, "root control timeout: {files:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
#[ignore = "requires installed 7z; run with --include-ignored for backend acceptance"]
fn persisted_gui_draft_is_adopted_with_its_original_identity() {
    let dir = tempfile::tempdir().unwrap();
    let archive = fixture(dir.path(), false);
    let database = dir.path().join("state.db");
    let id = smartzip_core::TaskId::new();
    {
        let db = smartzip_db::SmartZipDb::open(&database).unwrap();
        db.connection()
            .execute(
                "INSERT INTO tasks(id,kind,status,started_at) \
                 VALUES (?1,'extract','queued_gui','draft')",
                [id.as_str()],
            )
            .unwrap();
    }
    let handle = spawn_job(JobRequest {
        operation: TaskOperation::Extract,
        paths: vec![archive.clone()],
        settings: TaskSettings {
            queued_task_id: Some(id.to_string()),
            output: Some(dir.path().join("output")),
            recursive: Some(false),
            ..Default::default()
        },
        resolved: Some(config_with_database(&database)),
    })
    .unwrap();
    let (result, events) = finish(&handle);
    assert_eq!(result.status, "completed");
    assert!(!events.is_empty());
    assert!(events.iter().all(|event| event.task_id == id));
    let db = smartzip_db::SmartZipDb::open(&database).unwrap();
    let status: String = db
        .connection()
        .query_row(
            "SELECT status FROM tasks WHERE id=?1",
            [id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "completed");
    let count: i64 = db
        .connection()
        .query_row("SELECT count(*) FROM tasks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(
        std::fs::read(dir.path().join("output/fixture/hello.txt")).unwrap(),
        b"GUI runtime acceptance\n"
    );
    assert!(archive.exists());
}

#[test]
#[ignore = "requires installed 7zz or 7z; run with --include-ignored for backend acceptance"]
fn real_backend_selected_members_use_password_library_without_republishing() {
    let temp = tempfile::tempdir().unwrap();
    let archive = fixture(temp.path(), true);
    let seven = ["7zz", "7z"]
        .into_iter()
        .find(|exe| std::process::Command::new(exe).arg("i").output().is_ok())
        .unwrap();
    for (name, key) in [
        ("plain.txt", None),
        ("other.txt", Some("SecondFixtureOnly")),
        ("omit.txt", None),
    ] {
        std::fs::write(temp.path().join(name), name).unwrap();
        let mut add = std::process::Command::new(seven);
        add.current_dir(temp.path()).arg("a");
        if let Some(key) = key {
            add.arg(format!("-p{key}"));
        }
        assert!(add
            .arg(&archive)
            .arg(name)
            .output()
            .unwrap()
            .status
            .success());
    }
    let database = temp.path().join("state.db");
    {
        let db = smartzip_db::SmartZipDb::open(&database).unwrap();
        let passwords = smartzip_passwords::PasswordService::new(
            smartzip_db::password::PasswordRepository::new(db.connection()),
        );
        for key in [
            "RuntimeFixtureOnly",
            "SecondFixtureOnly",
            "WrongFixtureOnly",
        ] {
            passwords.add_password(key, "fixture", false).unwrap();
        }
    }
    let mut config = config_with_database(&database);
    config
        .apply(&[("passwords.mode".into(), toml::Value::String("auto".into()))])
        .unwrap();
    let list = spawn_job(JobRequest {
        operation: TaskOperation::List,
        paths: vec![archive.clone()],
        settings: Default::default(),
        resolved: Some(config.clone()),
    })
    .unwrap();
    let JobDetail::Archive(view) = finish(&list).0.detail else {
        panic!("no catalog")
    };
    let session = view.session.clone().unwrap();
    assert!(!session.has_password());
    let output = temp.path().join("selected");
    let mut plan = smartzip_engine::planning::PlanOptions {
        destination: smartzip_engine::planning::DestinationIntent::Merge,
        ..Default::default()
    };
    plan.indices = session
        .listing()
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.path != Path::new("omit.txt"))
        .map(|(i, _)| i as u32)
        .collect();
    assert_eq!(plan.indices.len(), 3);
    let mut request = JobRequest {
        operation: TaskOperation::Selection,
        paths: vec![archive],
        settings: TaskSettings {
            selection: Some(plans::Selection::bind(session, view, false)),
            plan: Some(plan),
            output: Some(output.clone()),
            ..Default::default()
        },
        resolved: Some(config),
    };
    let preview = plans::preview(&request, false, CancellationToken::new()).unwrap();
    let smartzip_engine::planning::Submission::Run(approval) = preview
        .confirm(
            request.settings.plan.as_ref().unwrap(),
            &output,
            &CancellationToken::new(),
        )
        .unwrap()
    else {
        panic!()
    };
    request.settings.approval = Some(approval);
    assert!(!output.exists());
    let mut manual = request.clone();
    manual.release();
    manual.resolved = Some(config_with_database(&database));
    manual.settings.output = Some(temp.path().join("manual"));
    let outcome = finish(&spawn_job(manual).unwrap()).0;
    assert_ne!(outcome.status, "completed");
    assert!(!temp.path().join("manual/hello.txt").exists());

    let mut restored = request.clone();
    restored.release();
    restored.settings.output = Some(temp.path().join("restored"));
    let result = finish(&spawn_job(request).unwrap()).0;
    assert_eq!(result.status, "completed", "{:?}", result.detail);
    assert_eq!(
        std::fs::read(output.join("hello.txt")).unwrap(),
        b"GUI runtime acceptance\n"
    );
    assert_eq!(
        std::fs::read(output.join("other.txt")).unwrap(),
        b"other.txt"
    );
    assert_eq!(
        std::fs::read(output.join("plain.txt")).unwrap(),
        b"plain.txt"
    );
    assert_eq!(std::fs::read_dir(output).unwrap().count(), 3);
    let db = smartzip_db::SmartZipDb::open_read_only(&database).unwrap();
    let passwords = smartzip_db::password::PasswordRepository::new(db.connection());
    for (key, count) in [
        ("WrongFixtureOnly", 0),
        ("RuntimeFixtureOnly", 1),
        ("SecondFixtureOnly", 1),
    ] {
        assert_eq!(
            passwords.get_by_value(key).unwrap().unwrap().success_count,
            count
        );
    }
    let outcome = finish(&spawn_job(restored).unwrap()).0;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.detail);
    assert_eq!(
        std::fs::read_dir(temp.path().join("restored"))
            .unwrap()
            .count(),
        3
    );
}

#[test]
#[ignore = "native worker and 7zz or 7z"]
fn real_backend_exact_preview_is_explicit_and_never_opens_state() {
    let temp = tempfile::tempdir().unwrap();
    let archive = fixture(temp.path(), true);
    let db = temp.path().join("must-not-exist.sqlite");
    let output = temp.path().join("output");
    std::fs::create_dir(&output).unwrap();
    let mut request = JobRequest {
        operation: TaskOperation::Extract,
        paths: vec![archive.clone()],
        resolved: Some(config_with_database(&db)),
        settings: TaskSettings {
            plan: Some(Default::default()),
            passwords: vec!["RuntimeFixtureOnly".into()],
            output: Some(output.clone()),
            ..Default::default()
        },
    };
    let ordinary = plans::preview(&request, false, CancellationToken::new()).unwrap();
    assert!(ordinary.staged_archives().is_none());
    assert_eq!(std::fs::read_dir(&output).unwrap().count(), 0);
    request.settings.delete_source = Some(true);
    assert!(plans::preview(&request, true, CancellationToken::new()).is_err());
    request.settings.delete_source = Some(false);
    let exact = plans::preview(&request, true, CancellationToken::new()).unwrap();
    assert!(!exact.plans()[0].output.exists());
    let smartzip_engine::planning::Submission::Published(path) = exact
        .confirm(
            request.settings.plan.as_ref().unwrap(),
            &output,
            &CancellationToken::new(),
        )
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        std::fs::read(path.join("hello.txt")).unwrap(),
        b"GUI runtime acceptance\n"
    );
    assert!(archive.exists());
    assert!(!db.exists());
}

#[test]
#[ignore = "native worker and 7zz or 7z"]
fn ordinary_approval_binds_source_and_overwrite_not_a_free_name() {
    use smartzip_config::{Conflict, Incremental};
    use smartzip_engine::planning::{DestinationIntent, PlanOptions, Submission};
    use std::fs;
    let temp = tempfile::tempdir().unwrap();
    let archive = fixture(temp.path(), false);
    for case in [
        "rename",
        "overwrite",
        "changed",
        "removed",
        "replaced-source",
    ] {
        let output = temp.path().join(case);
        fs::create_dir(&output).unwrap();
        let file = output.join("hello.txt");
        let overwrite = matches!(case, "overwrite" | "changed" | "removed");
        if overwrite {
            fs::write(&file, "old").unwrap();
        }
        let mut request = JobRequest {
            operation: TaskOperation::Extract,
            paths: vec![archive.clone()],
            resolved: Some(config()),
            settings: TaskSettings {
                output: Some(output.clone()),
                recursive: Some(false),
                plan: Some(PlanOptions {
                    destination: DestinationIntent::Merge,
                    conflict: Some(if overwrite {
                        Conflict::Overwrite
                    } else {
                        Conflict::Rename
                    }),
                    incremental: Some(Incremental::Off),
                    ..Default::default()
                }),
                ..Default::default()
            },
        };
        let preview = plans::preview(&request, false, CancellationToken::new()).unwrap();
        let Submission::Run(approval) = preview
            .confirm(
                request.settings.plan.as_ref().unwrap(),
                &output,
                &CancellationToken::new(),
            )
            .unwrap()
        else {
            panic!()
        };
        request.settings.approval = Some(approval);
        match case {
            "rename" | "changed" => fs::write(&file, "outside change").unwrap(),
            "removed" => fs::remove_file(&file).unwrap(),
            "replaced-source" => {
                let other = archive.with_extension("new");
                fs::copy(&archive, &other).unwrap();
                fs::rename(other, &archive).unwrap();
            }
            _ => {}
        }
        let result = finish(&spawn_job(request).unwrap()).0;
        assert_eq!(
            result.status == "completed",
            matches!(case, "rename" | "overwrite"),
            "{case}: {:?}",
            result.detail
        );
        let alternate = output.join("hello (2).txt");
        if case == "rename" {
            assert!(result
                .detail
                .report()
                .iter()
                .any(|line| line.contains("hello (2).txt")));
            assert_eq!(fs::read(&alternate).unwrap(), b"GUI runtime acceptance\n");
        } else {
            assert!(!alternate.exists());
        }
        match case {
            "rename" | "changed" => assert_eq!(fs::read(file).unwrap(), b"outside change"),
            "overwrite" => assert_eq!(fs::read(file).unwrap(), b"GUI runtime acceptance\n"),
            _ => assert!(!file.exists()),
        }
    }
}
