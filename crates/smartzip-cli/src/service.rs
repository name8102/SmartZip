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

fn prepare(
    request: &mut Request,
    database: Option<PathBuf>,
    stateless: bool,
) -> Result<smartzip_engine::CompiledRunPolicy> {
    use smartzip_config as config;
    if request.members.is_some() && request.catalog_id.is_none() {
        return Err(smartzip_core::SmartZipError::StaleCatalog.into());
    }
    request.validate()?;
    let rules = &mut request.rules;
    // A service call is isolated from host presets, environment and CLI switches.
    // Compile one typed policy; neither paths nor credentials go through argv.
    let mut resolved = config::ResolvedConfig::load(None)?;
    let c = &mut resolved.values;
    c.interaction.mode = config::InteractionMode::Never;
    c.state.database = database.map(std::path::absolute).transpose()?;
    if stateless {
        c.state.mode = config::StateMode::Off;
    }
    if request.temporary {
        c.passwords.save_success = false;
        c.passwords.record_statistics = false;
    }
    let x = &mut c.extraction;
    x.encoding.on_suspicious = if rules.require_name_decision {
        config::SuspiciousEncoding::Skip
    } else {
        config::SuspiciousEncoding::Accept
    };
    if let Some(value) = rules.encoding.take() {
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

    if request.op == Operation::Extract {
        x.output.destination = config::Destination::Directory;
        x.output.incremental = config::Incremental::Off;
        x.output.directory = request.output.clone();
        x.output.reject_links = rules.reject_links.unwrap_or(true);
        if let Some(layout) = rules.layout.take() {
            x.output.layout =
                serde_json::from_value(layout.into()).map_err(|_| "invalid layout")?;
        }
        x.recursion.enabled = rules.recursive;
        if let Some(n) = rules.max_depth {
            x.recursion.max_depth = Some(n);
        }
        x.recursion.keep_extensions = std::mem::take(&mut rules.keep_extensions);
        if let Some(keep) = rules.keep_nested {
            x.cleanup.nested_archives = if keep {
                config::Cleanup::Keep
            } else {
                config::Cleanup::Delete
            };
        }
    }
    let mut policy = smartzip_engine::CompiledRunPolicy::compile(resolved)?
        .with_hit_actions(rules.root_action, rules.nested_action)
        .with_scan_read_limit(rules.max_scan_read_bytes);
    if rules.require_name_decision {
        policy = policy.require_name_decision();
    }
    if rules.nested_layer {
        policy = policy.charge_root_candidates();
    }
    if request.inputs_mode != smartzip_sdk::InputMode::Discover {
        policy = policy.without_root_discovery();
    }
    Ok(policy)
}

pub(super) async fn run(
    mut request: Request,
    database: Option<PathBuf>,
    stateless: bool,
    shared_db: bool,
    controlled: bool,
    cancellation: tokio_util::sync::CancellationToken,
) -> Result<()> {
    use smartzip_engine::planning::{DestinationIntent, PlanOptions};
    let policy = prepare(&mut request, database, stateless)?;
    let volumes = if request.inputs_mode == smartzip_sdk::InputMode::Authorized {
        smartzip_archive::session::OpenOptions::authorized(request.inputs.clone())?;
        request.inputs.split_off(1)
    } else {
        Vec::new()
    };
    let db = open_task_db(shared_db, policy.values().state.database.clone(), &policy)?;
    let run = Run {
        backend: &BackendRouter::native()?,
        db,
        policy: &policy,
        cancellation: cancellation.clone(),
        verbose_routing: false,
        json: true,
        events: request.events,
    };
    let password_candidates = PasswordCandidateRequest {
        manual: request.password.into_iter().collect(),
        include_empty: true,
    };
    let mut inputs = request.inputs;
    let encoding = policy.encoding();
    match request.op {
        Operation::Extract => {
            let mut options = PlanOptions::from_config(policy.values());
            options.indices = request.members.unwrap_or_default();
            options.destination = match request.rules.destination.as_deref() {
                Some("exact") => DestinationIntent::Exact,
                Some("merge") => DestinationIntent::Merge,
                None | Some("parent") => DestinationIntent::Parent,
                _ => return Err("invalid service destination".into()),
            };
            let engine = SmartZipEngine::default()
                .with_parts(&inputs, volumes)?
                .with_payload(request.payload)
                .with_catalog_id(request.catalog_id)
                .with_plan_options(options)
                .with_incomplete_retention(false)
                .with_manifest(true);
            let workflow = ExtractWorkflowRequest::from_inputs(
                inputs,
                request.output,
                password_candidates,
                true,
            )?;
            run.extract(
                engine,
                workflow,
                ExtractMode::Service {
                    controlled,
                    group_outputs: request.rules.group_outputs,
                },
            )
            .await
        }
        Operation::List => {
            run.list_archive(
                ListArchiveRequest {
                    path: inputs.remove(0),
                    scanner: scanner_config(false, None),
                    encoding_mode: encoding,
                    password_candidates,
                },
                request.payload,
                false,
                volumes,
            )
            .await
        }
        Operation::Detect => {
            run.detect(
                InspectRequest {
                    path: inputs.remove(0),
                    scanner: scanner_config(true, None),
                },
                volumes,
            )
            .await
        }
        Operation::Test => {
            run.test_archives(
                smartzip_engine::TestWorkflowRequest {
                    paths: inputs,
                    encoding,
                    scanner: scanner_config(false, None),
                    password_candidates,
                    diagnose: smartzip_engine::DiagnoseMode::Auto,
                    diagnostic_timeout: None,
                    control: smartzip_archive::diagnostic::DiagnosticControl::with_cancellation(
                        cancellation,
                    ),
                },
                false,
                volumes,
            )
            .await
        }
        Operation::Groups => unreachable!("handled before opening the task database"),
    }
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
        let resolve = |req| prepare(&mut serde_json::from_value(req).unwrap(), None, true);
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
        let cfg = resolve(req).unwrap();
        assert!(cfg.values().extraction.recursion.enabled);
        assert_eq!(cfg.values().extraction.recursion.keep_extensions, ["cbz"]);
        assert_eq!(cfg.values().limits.max_files, 123);
        assert!(!cfg.values().passwords.save_success);
        assert!(!cfg.values().passwords.record_statistics);
        assert!(cfg.values().extraction.output.reject_links);
    }
}
