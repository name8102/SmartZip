//! Command-specific request execution; rendering and exit policy remain explicit.
use super::*;

fn bind_parts(
    engine: SmartZipEngine,
    roots: &[PathBuf],
    parts: Vec<PathBuf>,
) -> Result<SmartZipEngine, Box<dyn std::error::Error>> {
    if parts.is_empty() {
        return Ok(engine);
    }
    let [first] = roots else {
        return Err("--volume requires exactly one positional first part".into());
    };
    let paths = std::iter::once(first.clone()).chain(parts).collect();
    Ok(engine.with_explicit_volumes(smartzip_engine::volumes::ExplicitVolumes::ordered(paths)?))
}

fn print_parts(path: PathBuf, json: bool, events: bool) -> Result<(), Box<dyn std::error::Error>> {
    use smartzip_engine::volumes::{VolumeMember, VolumeResolution, VolumeResolver};
    if !std::fs::symlink_metadata(&path)?.is_file() {
        return Err("expected a regular archive part".into());
    }
    let result = VolumeResolver::new().resolve(&smartzip_engine::ExtractionCandidate::root(path));
    if json {
        if events {
            return stream::report("detect", &serde_json::json!({"parts":result}), 0, true);
        }
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }
    let print_members = |members: &[VolumeMember]| {
        for (i, member) in members.iter().enumerate() {
            println!("  {}. {}", i + 1, safe_text(&member.path.to_string_lossy()));
        }
    };
    match result {
        VolumeResolution::Single => println!("No split group identified"),
        VolumeResolution::Incomplete(problem) => {
            println!("Incomplete: {}", safe_text(&problem.reason))
        }
        VolumeResolution::GroupingAmbiguous { hypotheses } => {
            for (i, candidate) in hypotheses.iter().enumerate() {
                println!("Candidate {} ({})", i + 1, candidate.format.as_str());
                print_members(&candidate.members);
                for warning in &candidate.warnings {
                    println!("  {warning}");
                }
            }
            println!("Specify the first part, then repeat --volume in order.");
        }
        resolved => {
            let (set, warnings) = resolved.into_resolved_parts().unwrap();
            println!("{}: {} part(s)", set.format.as_str(), set.members.len());
            if let Some(bytes) = set.expected_logical_size {
                println!("Expected length: {bytes}");
            }
            if let Some(count) = set.expected_volume_count {
                println!("Expected part count: {count}");
            }
            print_members(&set.members);
            for warning in warnings {
                println!("  {warning}");
            }
        }
    }
    Ok(())
}

pub(super) async fn detect(
    backend: &BackendRouter,
    db: Option<&SmartZipDb>,
    request: DetectCommand,
    verbose_routing: bool,
    policy: &smartzip_engine::CompiledRunPolicy,
    cancellation: tokio_util::sync::CancellationToken,
) -> Result<(), Box<dyn std::error::Error>> {
    let DetectCommand {
        io,
        parts,
        volumes,
        path,
        deep,
        json,
        max_scan_bytes,
        min_confidence,
    } = request;
    let json = json || io.events;

    if parts {
        return print_parts(path, json, io.events);
    }
    let config = ScannerConfig {
        min_confidence: min_confidence.into(),
        ..scanner_config(deep, max_scan_bytes)
    };
    let engine = SmartZipEngine::with_scanner_config(config.clone())
        .with_cancellation_token(cancellation.clone())
        .with_run_policy(policy.clone());
    let engine = bind_parts(engine, std::slice::from_ref(&path), volumes)?;
    let services = policy.services(db.map(SmartZipDb::connection));
    let recorder = services.stores();
    let result = engine
        .inspect(
            backend,
            InspectRequest {
                path,
                scanner: config,
            },
            if io.events {
                Some(stream::listener("detect", cancellation.clone()))
            } else {
                task_listener(json, verbose_routing, policy)
            },
            services
                .has_stores()
                .then_some(&recorder as &dyn smartzip_engine::history::TaskHistoryRecorder),
        )
        .await?;

    print_detect_result(&result, json, io.events)?;
    command_exit(if result.status == "unreadable" { 1 } else { 0 })
}

pub(super) async fn test_archives(
    backend: &BackendRouter,
    db: Option<&SmartZipDb>,
    request: TestCommand,
    verbose_routing: bool,
    policy: &smartzip_engine::CompiledRunPolicy,
    cancellation: tokio_util::sync::CancellationToken,
) -> Result<(), Box<dyn std::error::Error>> {
    let TestCommand {
        io,
        volumes,
        paths,
        password_stdin: _,
        no_save_password: _,
        password,
        no_empty,
        encoding: _,
        names,
        json,
        deep,
        max_scan_bytes,
        min_confidence,
        diagnose,
        diagnostic_timeout,
        no_history,
    } = request;
    let json = json || io.events;
    let request = smartzip_engine::TestWorkflowRequest {
        encoding: names.mode(
            parse_encoding_mode(&policy.values().extraction.encoding.mode),
            paths.len(),
        )?,
        paths,
        scanner: ScannerConfig {
            min_confidence: min_confidence.into(),
            ..scanner_config(deep, max_scan_bytes)
        },
        password_candidates: PasswordCandidateRequest {
            manual: password,
            include_empty: !no_empty,
        },
        diagnose: match diagnose {
            DiagnoseArg::Auto => smartzip_engine::DiagnoseMode::Auto,
            DiagnoseArg::Off => smartzip_engine::DiagnoseMode::Off,
        },
        diagnostic_timeout: diagnostic_timeout.map(std::time::Duration::from_secs),
        control: smartzip_archive::diagnostic::DiagnosticControl::with_cancellation(
            cancellation.clone(),
        ),
    };

    let engine = SmartZipEngine::with_scanner_config(request.scanner.clone())
        .with_run_policy(policy.clone());
    let engine = bind_parts(engine, &request.paths, volumes)?;
    let services = policy.services(db.map(SmartZipDb::connection));
    let recorder = services.stores();
    let prompter = StdinPrompter {
        lock: StdinLock::configured(cancellation.clone(), policy, json),
    };
    let level = policy.values().logging.level;
    let listener = (!json && level != smartzip_config::LogLevel::Off).then(|| {
        Arc::new(move |event: &TaskEvent| match &event.kind {
            smartzip_core::TaskEventKind::TestPhase { path, phase, .. }
                if matches!(
                    level,
                    smartzip_config::LogLevel::Info | smartzip_config::LogLevel::Debug
                ) =>
            {
                eprintln!("{}: {}", safe_text(&path.to_string_lossy()), phase)
            }
            smartzip_core::TaskEventKind::Warning { message }
                if level != smartzip_config::LogLevel::Error =>
            {
                eprintln!("warning: {}", safe_text(message))
            }
            smartzip_core::TaskEventKind::Decision { stage, .. }
                if verbose_routing && stage == "storage_admission" =>
            {
                render_extract_event(event, verbose_routing)
            }
            smartzip_core::TaskEventKind::Route(route) if verbose_routing => {
                render_route_event(route, false)
            }
            _ => {}
        }) as smartzip_engine::TaskEventListener
    });
    let listener = if io.events {
        Some(stream::listener("test", cancellation.clone()))
    } else {
        listener
    };
    let result = engine
        .test_archives(
            backend,
            &services.passwords,
            request,
            if prompter.lock.interactive {
                Some(&prompter)
            } else {
                None
            },
            listener,
            if no_history { None } else { Some(&recorder) },
        )
        .await;
    let result = result?;
    print_test_result(&result, json, io.events)?;
    command_exit(result.exit_code)
}

pub(super) async fn list_archive(
    backend: &BackendRouter,
    db: Option<&SmartZipDb>,
    request: ListCommand,
    verbose_routing: bool,
    policy: &smartzip_engine::CompiledRunPolicy,
    cancellation: tokio_util::sync::CancellationToken,
) -> Result<(), Box<dyn std::error::Error>> {
    let ListCommand {
        payload,
        io,
        volumes,
        path,
        password_stdin: _,
        no_save_password: _,
        password: manual_passwords,
        no_empty,
        encoding: _,
        names,
        pick_encoding,
        json,
        deep,
        max_scan_bytes,
        min_confidence,
    } = request;
    let json = json || io.events;

    let config = ScannerConfig {
        min_confidence: min_confidence.into(),
        ..scanner_config(deep, max_scan_bytes)
    };
    let engine = SmartZipEngine::with_scanner_config(config.clone())
        .with_payload(payload)
        .with_cancellation_token(cancellation.clone())
        .with_run_policy(policy.clone());
    let engine = bind_parts(engine, std::slice::from_ref(&path), volumes)?;
    let services = policy.services(db.map(SmartZipDb::connection));
    let recorder = services.stores();
    let stdin_lock = StdinLock::configured(cancellation.clone(), policy, json);
    let password_prompter = StdinPrompter {
        lock: stdin_lock.clone(),
    };
    validate_pick(pick_encoding, &stdin_lock)?;
    let encoding_mode = names.mode(
        parse_encoding_mode(&policy.values().extraction.encoding.mode),
        1,
    )?;
    let result = engine
        .list_archive_with_listener_interactive(
            backend,
            &services.passwords,
            ListArchiveRequest {
                path,
                scanner: config,
                encoding_mode,
                password_candidates: PasswordCandidateRequest {
                    manual: manual_passwords,
                    include_empty: !no_empty,
                },
            },
            if stdin_lock.interactive {
                Some(&password_prompter)
            } else {
                None
            },
            Some(&StdinEncodingPrompter {
                lock: stdin_lock,
                force: pick_encoding,
            }),
            if io.events {
                Some(stream::listener("list", cancellation.clone()))
            } else {
                task_listener(json, verbose_routing, policy)
            },
            services
                .has_stores()
                .then_some(&recorder as &dyn smartzip_engine::history::TaskHistoryRecorder),
        )
        .await?;

    print_list_result(&result, json, io.events)?;
    Ok(())
}

pub(super) async fn extract(
    backend: &BackendRouter,
    db: Option<&SmartZipDb>,
    request: ExtractCommand,
    verbose_routing: bool,
    policy: &smartzip_engine::CompiledRunPolicy,
    cancellation: tokio_util::sync::CancellationToken,
    controlled: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let ExtractCommand {
        payload,
        catalog_id,
        io,
        planning,
        discard_incomplete,
        on_duplicate: _,
        stdout: _,
        volumes,
        paths,
        output,
        recursion_limit,
        password_stdin: _,
        no_save_password: _,
        password: manual_passwords,
        no_empty,
        deep,
        max_scan_bytes,
        encoding: _,
        names,
        pick_encoding,
        json,
        layout,
        single_root_name,
        dry_run,
        embedded,
        force,
        members,
        manifest,
        group_outputs,
        no_history: _,
    } = request;
    let json = json || io.events;
    let layout_policy = layout.into();
    let single_root_name_policy = single_root_name.into();

    if paths.is_empty() {
        return Err("no paths provided".into());
    }
    if matches!(
        planning.destination,
        super::command_requests::DestinationArg::Beside
    ) && output.is_some()
    {
        return Err("beside conflicts with an explicit output directory".into());
    }
    let paths = paths
        .into_iter()
        .map(std::path::absolute)
        .collect::<Result<Vec<_>, _>>()?;
    let output = output.map(std::path::absolute).transpose()?;

    let encoding_mode = names.mode(
        parse_encoding_mode(&policy.values().extraction.encoding.mode),
        paths.len(),
    )?;

    let output_dir = output.unwrap_or_else(|| default_output_dir(paths.first().unwrap()));
    let workflow_request = ExtractWorkflowRequest {
        inputs: paths.clone(),
        output_dir: output_dir.clone(),
        recursion_limit,
        scanner: scanner_config(deep, max_scan_bytes),
        encoding_mode,
        password_candidates: PasswordCandidateRequest {
            manual: manual_passwords,
            include_empty: !no_empty,
        },
        layout_policy,
        single_root_name_policy,
        embedded_scan_mode: embedded.into(),
        force,
        limits: policy.values().limits.clone(),
    };
    let stdin_lock = StdinLock::configured(cancellation.clone(), policy, json);
    let password_prompter = StdinPrompter {
        lock: stdin_lock.clone(),
    };
    let output_prompter = StdinOutputPrompter {
        lock: stdin_lock.clone(),
    };
    let embedded_prompter = StdinEmbeddedPrompter {
        lock: stdin_lock.clone(),
    };
    validate_pick(pick_encoding, &stdin_lock)?;
    let encoding_prompter = StdinEncodingPrompter {
        force: pick_encoding,
        lock: stdin_lock.clone(),
    };
    let engine = SmartZipEngine::default()
        .with_payload(payload)
        .with_catalog_id(catalog_id)
        .with_cancellation_token(cancellation.clone())
        .with_plan_options(planning.into_options(members, policy.values())?)
        .with_incomplete_retention(!discard_incomplete)
        .with_manifest(manifest);
    let engine = bind_parts(engine, &paths, volumes)?;
    if dry_run {
        let preview = engine.with_run_policy(policy.clone());
        let services = policy.services(None);
        let plans = preview
            .plan_extraction(
                backend,
                &services.passwords,
                workflow_request,
                smartzip_engine::ExtractInteraction {
                    password: stdin_lock.interactive.then_some(
                        &password_prompter as &dyn smartzip_engine::InteractivePasswordPrompter,
                    ),
                    encoding: Some(&encoding_prompter),
                    ..Default::default()
                },
                None,
            )
            .await?;
        return stream::report("extract", &serde_json::json!({"plans":plans}), 0, io.events);
    }
    let prepared = smartzip_engine::PreparedExtractTask::new(policy.clone(), workflow_request)?;
    let event_listener = if io.events {
        Some(stream::listener("extract", cancellation.clone()))
    } else {
        task_listener(json, verbose_routing, policy)
    };

    let duplicate_prompter = StdinDuplicatePrompter {
        lock: stdin_lock.clone(),
    };
    let manager = controlled
        .then(|| std::sync::Arc::new(smartzip_engine::task_manager::TaskManager::default()));
    let engine = if let Some(manager) = &manager {
        engine.with_task_manager(manager.clone())
    } else {
        engine
    };
    let current_work = prepared.run(
        engine,
        backend,
        db.map(SmartZipDb::connection),
        smartzip_engine::ExtractInteraction {
            password: if stdin_lock.interactive {
                Some(&password_prompter)
            } else {
                None
            },
            output: Some(&output_prompter),
            embedded: Some(&embedded_prompter),
            encoding: Some(&encoding_prompter),
            duplicate: stdin_lock.interactive.then_some(
                &duplicate_prompter as &dyn smartzip_engine::InteractiveDuplicatePrompter,
            ),
        },
        smartzip_engine::ExtractObserver {
            listener: event_listener.clone(),
            history: None,
        },
    );
    let result = if let Some(manager) = manager {
        tokio::select! {
            result = current_work => result?,
            () = service::control(manager, cancellation) => unreachable!(),
        }
    } else {
        current_work.await?
    };
    let exit_code = result.status.exit_code() as i32;
    let output_groups = if group_outputs && exit_code == 0 {
        Some(grouping::outputs(&result)?)
    } else {
        None
    };
    print_extract_result(
        &result,
        output_groups,
        json,
        io.events,
        db.is_some() && policy.reads_state(),
    )?;
    command_exit(exit_code)
}

pub(super) fn scanner_config(deep: bool, max_scan_bytes: Option<u64>) -> ScannerConfig {
    let mut config = ScannerConfig {
        mode: if deep { ScanMode::Deep } else { ScanMode::Fast },
        ..ScannerConfig::default()
    };
    config.max_scan_bytes = match max_scan_bytes {
        Some(0) => None,
        Some(value) => Some(value),
        None if deep => None,
        None => config.max_scan_bytes,
    };
    config
}

pub(super) fn parse_encoding_mode(encoding: &str) -> EncodingMode {
    if encoding.eq_ignore_ascii_case("auto") || encoding.eq_ignore_ascii_case("backend") {
        EncodingMode::Auto
    } else {
        EncodingMode::Override(encoding.to_string())
    }
}

fn validate_pick(pick: bool, control: &StdinLock) -> Result<(), Box<dyn std::error::Error>> {
    if pick && !control.interactive {
        return Err(
            "--pick-encoding requires an interactive terminal; use --encoding for scripts".into(),
        );
    }
    Ok(())
}

pub(super) fn default_output_dir(first_path: &Path) -> PathBuf {
    first_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}
