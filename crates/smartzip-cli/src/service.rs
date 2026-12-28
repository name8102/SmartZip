//! A single, bounded stdin request. Use the same policy compiler and execution
//! path as the CLI, without argv secrets or caller-controlled backend discovery.
use super::*;
use smartzip_sdk::{Group, Operation, Request, MAX_REQUEST};
use std::io::{BufRead, Read};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(super) fn read(controlled: bool) -> Result<Request> {
    let mut data = Vec::new();
    let mut input = std::io::stdin().lock().take(MAX_REQUEST + 1);
    if controlled {
        input.read_until(b'\n', &mut data)?;
        if data.pop() != Some(b'\n') {
            return Err("expected one bounded request line".into());
        }
    } else {
        input.read_to_end(&mut data)?;
    }
    if data.len() as u64 > MAX_REQUEST {
        return Err("service request too large".into());
    }
    // A serde error may include a supplied value. Never echo the request.
    let request: Request = serde_json::from_slice(&data).map_err(|_| "invalid service request")?;
    Ok(request)
}

pub(super) fn groups(request: Request) -> Result<()> {
    if request.inputs.is_empty()
        || request.events
        || request.output.is_some()
        || request.password.is_some()
        || request.members.is_some()
    {
        return Err("expected a file selection".into());
    }
    let selected = smartzip_engine::root_inputs::group_selected_inputs(&request.inputs)?;
    let groups: Vec<Group> = selected
        .into_iter()
        .map(|mut group| {
            let (inputs, category) = match group.candidates.len() {
                0 => {
                    let category =
                        smartzip_archive::session::OpenOptions::authorized(group.members.clone())
                            .err()
                            .map(|error| error.category().to_owned());
                    (group.members, category)
                }
                1 if group.candidates[0].len() == group.members.len() => {
                    (group.candidates.pop().unwrap(), None)
                }
                _ => (group.members, Some("ambiguous_volumes".into())),
            };
            Group { inputs, category }
        })
        .collect();
    println!(
        "{}",
        serde_json::json!({"status":"completed","groups":groups})
    );
    Ok(())
}

pub(super) fn configure(config: &mut smartzip_config::BackendConfig) -> Result<()> {
    // In particular never hand a password to an external CLI found on PATH.
    let library = smartzip_archive::SevenZipLocator::default()
        .locate()
        .ok_or("SmartZip native library unavailable")?;
    config.auto_discover = false;
    config.installations = vec![smartzip_config::BackendInstallation {
        id: "smartzip-native".into(),
        family: smartzip_config::AdapterFamily::SevenZipLibrary,
        enabled: true,
        priority: 0,
        path: library,
        declared_version: None,
    }];
    Ok(())
}

pub(super) fn prepare(original: Cli, request: Request) -> Result<(Cli, Option<clap::ArgMatches>)> {
    let Request {
        op,
        mut inputs,
        selected_only,
        events,
        output,
        members,
        password,
        temporary,
        rules,
    } = request;
    if (events && op != Operation::Extract)
        || inputs.is_empty()
        || inputs.iter().any(|p| !p.is_absolute())
        || (!selected_only
            && matches!(op, Operation::List | Operation::Detect)
            && inputs.len() != 1)
        || output.is_some() != (op == Operation::Extract)
        || output.as_ref().is_some_and(|p| !p.is_absolute())
        || members
            .as_ref()
            .is_some_and(|m| m.is_empty() || inputs.len() != 1 || op != Operation::Extract)
    {
        return Err("invalid service inputs, member selection or output".into());
    }
    let mut args = vec![
        "smartzip".to_owned(),
        "--no-config".into(),
        "--non-interactive".into(),
        "--suspicious-encoding=accept".into(),
    ];
    if original.stateless {
        args.push("--stateless".into());
    }
    for (name, value) in [
        ("max-files", rules.max_files),
        ("max-output-bytes", rules.max_output_bytes),
        ("min-free-bytes", rules.min_free_bytes),
        (
            "max-nested-candidates",
            rules.max_nested_candidates.map(|n| n as u64),
        ),
    ] {
        if let Some(value) = value {
            args.push(format!("--{name}={value}"));
        }
    }
    match op {
        Operation::Extract => {
            args.extend(["extract".into(), "--force".into(), "--manifest".into()]);
            args.push("--discard-incomplete".into());
            args.push(format!("--output={}", output.unwrap().display()));
            if rules.reject_links.unwrap_or(true) {
                args.push("--set=extraction.output.reject_links=true".into());
            }
            if !rules.recursive || members.is_some() {
                args.push("--no-recursive".into());
            }
            if rules.scan_embedded == Some(false) {
                args.push("--embedded=ignore".into());
            }
            if let Some(layout) = rules.layout {
                args.push(format!("--layout={layout}"));
            }
            if let Some(n) = rules.max_depth {
                args.push(format!("--recursion-limit={n}"));
            }
            if !rules.keep_extensions.is_empty() {
                args.push(format!(
                    "--set=extraction.recursion.keep_extensions={}",
                    toml::Value::try_from(rules.keep_extensions)?
                ));
            }
            if let Some(keep) = rules.keep_nested {
                args.push(format!(
                    "--set=extraction.cleanup.nested_archives='{}'",
                    if keep { "keep" } else { "delete" }
                ));
            }
        }
        Operation::List => args.push("list".into()),
        Operation::Test => args.push("test".into()),
        Operation::Detect => args.extend(["detect".into(), "--deep".into()]),
        Operation::Groups => return Err("expected a task operation".into()),
    }
    // clap propagates a global repeatable option from only one command
    // level. Keep all --set patches together below the subcommand.
    if temporary {
        args.extend([
            "--set=passwords.save_success=false".into(),
            "--set=passwords.record_statistics=false".into(),
        ]);
    }
    if let Some(encoding) = rules.encoding {
        args.push(format!("--encoding={encoding}"));
    }
    if selected_only {
        // Validate the explicit set before binding it. Do not infer adjacent parts.
        smartzip_archive::session::OpenOptions::authorized(inputs.clone())?;
        for part in inputs.drain(1..) {
            args.push(format!("--volume={}", part.display()));
        }
    }
    args.push(if events { "--events" } else { "--json" }.into());
    args.extend(inputs.into_iter().map(|p| p.display().to_string()));
    let matches = Cli::command().try_get_matches_from(args)?;
    let mut cli = Cli::from_arg_matches(&matches)?;
    cli.db = original.db;
    if let (Command::Extract(x), Some(selection)) = (&mut cli.command, members) {
        x.members = selection;
    }
    if let Some(value) = password {
        if value.is_empty() || value.len() > 2048 || value.contains(['\n', '\r', '\0']) {
            return Err("expected a non-empty single line password".into());
        }
        let candidates = match &mut cli.command {
            Command::Extract(x) => &mut x.password,
            Command::Test(x) => &mut x.password,
            Command::List(x) => &mut x.password,
            _ => return Err("operation does not accept a password".into()),
        };
        if !temporary && !cli.stateless {
            let db = open_state_db(cli.db.clone(), smartzip_config::StateMode::ReadWrite)?;
            let repo = PasswordRepository::new(db.connection());
            if repo.get_by_value(&value)?.is_none() {
                repo.upsert(smartzip_db::password::NewPassword {
                    value: &value,
                    source: "service",
                    pinned: false,
                })?;
            }
        }
        candidates.push(value);
    }
    Ok((cli, Some(matches)))
}

// This future is dropped before emitting the result; no control frame may follow it.
// Don't use tokio::io::stdin: runtime teardown waits for a blocking stdin read.
pub(super) async fn control(
    manager: std::sync::Arc<smartzip_engine::task_manager::TaskManager>,
    cancellation: tokio_util::sync::CancellationToken,
) {
    let (send, mut receive) = tokio::sync::mpsc::channel(16);
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let mut byte = [0];
        while input.read_exact(&mut byte).is_ok() && send.blocking_send(byte[0]).is_ok() {}
    });
    let events = stream::Events {
        command: "extract",
        binary: false,
    };
    let mut sequence = 0u64;
    let mut waiting = false;
    loop {
        let state = tokio::select! {
            command = receive.recv() => {
                sequence += 1;
                match command {
                    Some(b'p') => {
                        waiting = !manager.pause_batch(true);
                        if waiting {"pausing"} else {"paused"}
                    }
                    Some(b'r') => {
                        manager.pause_batch(false);
                        waiting=false;
                        "running"
                    }
                    _ => { cancellation.cancel(); "cancelling" }
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)), if waiting => {
                if !manager.pause_batch(true) {continue;}
                waiting = false;
                "paused"
            }
        };
        if events
            .emit(serde_json::json!({"event":"control","sequence":sequence,"state":state}))
            .is_err()
        {
            cancellation.cancel();
        }
        if cancellation.is_cancelled() {
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn selected_members_never_silently_turn_into_full_extraction() {
        let mut req = json!({"op":"extract","inputs":["/in"],"output":"/out","members":[]});
        let resolve = |req| {
            prepare(
                Cli::parse_from(["sz", "--stateless", "service"]),
                serde_json::from_value(req).unwrap(),
            )
        };
        assert!(resolve(req.clone()).is_err());
        req["members"] = json!([9, 7]);
        req["password"] = json!("  example  ");
        req["temporary"] = json!(true);
        req["rules"] =
            json!({"recursive":true, "keep_extensions":["cbz"],"max_files":123, "layout":"raw"});
        let (cli, matches) = resolve(req).unwrap();
        assert!(cli.no_recursive);
        let mut cfg = smartzip_config::ResolvedConfig::load(None).unwrap();
        apply_cli_overrides(&cli, &matches.unwrap(), &mut cfg).unwrap();
        assert_eq!(cfg.values.extraction.recursion.keep_extensions, ["cbz"]);
        assert_eq!(cfg.values.limits.max_files, 123);
        assert!(!cfg.values.passwords.save_success);
        assert!(!cfg.values.passwords.record_statistics);
        assert!(cfg.values.extraction.output.reject_links);
        let Command::Extract(x) = cli.command else {
            panic!()
        };
        assert_eq!(x.password, ["  example  "]);
        assert_eq!(x.members, [9, 7]);
    }
}
