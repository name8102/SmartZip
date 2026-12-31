//! A single, bounded stdin request. Use the same policy compiler and execution
//! path as the CLI, without argv secrets or caller-controlled backend discovery.
use super::*;
use smartzip_sdk::{Operation, Request, MAX_REQUEST};
use std::io::{BufRead, Read};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Recheck only the version after a parse failure. Do not echo untrusted
/// request fields or serde diagnostics, which may include a credential.
pub(super) fn current_protocol(data: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Header {
        #[serde(rename = "protocol")]
        _protocol: smartzip_sdk::Protocol,
    }
    serde_json::from_slice::<Header>(data).is_ok()
}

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
    let request: Request =
        serde_json::from_slice(&data).map_err(|_| -> Box<dyn std::error::Error> {
            if !current_protocol(&data) {
                smartzip_core::SmartZipError::IncompatibleProtocol.into()
            } else {
                "invalid service request".into()
            }
        })?;
    Ok(request)
}

pub(super) fn groups(request: Request) -> Result<()> {
    request.validate()?;
    let groups = grouping::selected(&request.inputs)?;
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

pub(super) fn prepare(
    mut cli: Cli,
    request: Request,
) -> Result<(Cli, smartzip_config::ResolvedConfig)> {
    use command_requests::DestinationArg;
    use smartzip_config as config;
    if request.members.is_some() && request.catalog_id.is_none() {
        return Err(smartzip_core::SmartZipError::StaleCatalog.into());
    }
    request.validate()?;
    let Request {
        protocol: _,
        op,
        mut inputs,
        payload,
        catalog_id,
        inputs_mode,
        events,
        output,
        members,
        password,
        temporary,
        rules,
    } = request;
    let volumes = if inputs_mode == smartzip_sdk::InputMode::Authorized {
        smartzip_archive::session::OpenOptions::authorized(inputs.clone())?;
        inputs.split_off(1)
    } else {
        Vec::new()
    };

    // A service call is isolated from host presets, environment and CLI switches.
    // Compile one typed policy; neither paths nor credentials go through argv.
    let mut resolved = config::ResolvedConfig::load(None)?;
    let c = &mut resolved.values;
    c.interaction.mode = config::InteractionMode::Never;
    c.state.database = cli.db.clone().map(std::path::absolute).transpose()?;
    if cli.stateless {
        c.state.mode = config::StateMode::Off;
    }
    if temporary {
        c.passwords.save_success = false;
        c.passwords.record_statistics = false;
    }
    let x = &mut c.extraction;
    x.encoding.on_suspicious = if rules.require_name_decision {
        config::SuspiciousEncoding::Skip
    } else {
        config::SuspiciousEncoding::Accept
    };
    if let Some(value) = rules.encoding {
        x.encoding.mode = value;
    }
    use smartzip_sdk::ScanScope;
    if let Some(mode) = rules.root_scan {
        x.embedded.root = match mode {
            ScanScope::Auto => config::RootScan::Auto,
            ScanScope::Deep => config::RootScan::All,
            ScanScope::Off => config::RootScan::Off,
        };
    }
    if let Some(mode) = rules.nested_scan {
        x.embedded.nested = match mode {
            ScanScope::Auto => config::NestedScan::Auto,
            ScanScope::Deep => config::NestedScan::All,
            ScanScope::Off => config::NestedScan::Off,
        };
    }
    if let Some(n) = rules.max_files {
        c.limits.max_files = n;
    }
    if let Some(n) = rules.max_output_bytes {
        c.limits.max_output_bytes = n;
    }
    if let Some(n) = rules.min_free_bytes {
        c.limits.min_free_bytes = n;
    }
    if let Some(n) = rules.max_nested_candidates {
        c.limits.max_nested_candidates = n;
    }

    cli.command = match op {
        Operation::Extract => {
            x.output.destination = config::Destination::Directory;
            x.output.incremental = config::Incremental::Off;
            x.output.directory = output.clone();
            x.output.reject_links = rules.reject_links.unwrap_or(true);
            if let Some(layout) = rules.layout {
                x.output.layout =
                    serde_json::from_value(layout.into()).map_err(|_| "invalid layout")?;
            }
            x.recursion.enabled = rules.recursive;
            if let Some(n) = rules.max_depth {
                x.recursion.max_depth = Some(n);
            }
            x.recursion.keep_extensions = rules.keep_extensions;
            if let Some(keep) = rules.keep_nested {
                x.cleanup.nested_archives = if keep {
                    config::Cleanup::Keep
                } else {
                    config::Cleanup::Delete
                };
            }
            let mut command = ExtractCommand {
                paths: inputs,
                volumes,
                output,
                payload,
                catalog_id,
                members: members.unwrap_or_default(),
                json: !events,
                manifest: true,
                force: true,
                discard_incomplete: true,
                group_outputs: rules.group_outputs,
                ..Default::default()
            };
            command.io.events = events;
            command.planning.destination = match rules.destination.as_deref() {
                Some("exact") => DestinationArg::Exact,
                Some("merge") => DestinationArg::Merge,
                None | Some("parent") => DestinationArg::Parent,
                _ => return Err("invalid service destination".into()),
            };
            Command::Extract(command)
        }
        Operation::List => Command::List(ListCommand {
            path: inputs.remove(0),
            volumes,
            payload,
            json: true,
            ..Default::default()
        }),
        Operation::Detect => Command::Detect(DetectCommand {
            path: inputs.remove(0),
            volumes,
            deep: true,
            json: true,
            ..Default::default()
        }),
        Operation::Test => Command::Test(TestCommand {
            paths: inputs,
            volumes,
            json: true,
            ..Default::default()
        }),
        Operation::Groups => return Err("expected a task operation".into()),
    };
    c.validate()?;
    if let Some(value) = password {
        let candidates = match &mut cli.command {
            Command::Extract(x) => &mut x.password,
            Command::Test(x) => &mut x.password,
            Command::List(x) => &mut x.password,
            _ => return Err("operation does not accept a password".into()),
        };
        if !temporary && !cli.stateless {
            let db = open_state_db(cli.db.clone(), config::StateMode::ReadWrite)?;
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
    cli.config = None;
    cli.preset = None;
    cli.no_config = true;
    cli.explain = false;
    cli.backend = None;
    cli.verbose_routing = false;
    Ok((cli, resolved))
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
        let mut req = json!({"protocol":"v3","inputs_mode":"selection","op":"extract","inputs":["/in"],"output":"/out","members":[]});
        let resolve = |req| {
            prepare(
                Cli::parse_from(["sz", "--stateless", "service"]),
                serde_json::from_value(req).unwrap(),
            )
        };
        let mut empty = req.clone();
        empty["catalog_id"] = json!("a".repeat(64));
        assert!(resolve(empty).is_err());
        req["members"] = json!([9, 7]);
        assert!(resolve(req.clone()).is_err());
        req["catalog_id"] = json!("a".repeat(64));
        req["password"] = json!("  example  ");
        req["temporary"] = json!(true);
        req["rules"] =
            json!({"recursive":true, "keep_extensions":["cbz"],"max_files":123, "layout":"raw"});
        for key in ["root_scan", "nested_scan", "root_action", "nested_action"] {
            let mut ask = req.clone();
            ask["rules"][key] = json!("ask");
            assert!(serde_json::from_value::<Request>(ask).is_err());
        }
        for rules in [
            json!({"root_action":"largest"}),
            json!({"nested_action":"all"}),
            json!({"recursive":true,"nested_scan":"off","nested_action":"all"}),
        ] {
            let mut invalid = req.clone();
            invalid["rules"] = rules;
            assert!(resolve(invalid).is_err());
        }
        let (cli, cfg) = resolve(req).unwrap();
        assert!(cfg.values.extraction.recursion.enabled);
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
