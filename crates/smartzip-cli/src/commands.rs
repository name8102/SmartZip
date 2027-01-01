//! Command-specific request execution; rendering and exit policy remain explicit.
use super::*;

pub(super) struct Run<'a> {
    pub backend: &'a BackendRouter,
    pub db: Option<SmartZipDb>,
    pub policy: &'a smartzip_engine::CompiledRunPolicy,
    pub cancellation: tokio_util::sync::CancellationToken,
    pub verbose_routing: bool,
    pub json: bool,
    pub events: bool,
}

pub(super) fn print_parts(
    path: PathBuf,
    json: bool,
    events: bool,
) -> Result<(), Box<dyn std::error::Error>> {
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

pub(super) enum ExtractMode {
    Interactive {
        pick_encoding: bool,
        dry_run: bool,
    },
    Service {
        controlled: bool,
        group_outputs: bool,
    },
}

impl Run<'_> {
    pub async fn detect(
        self,
        request: InspectRequest,
        volumes: Vec<PathBuf>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Self {
            backend,
            db,
            policy,
            cancellation,
            verbose_routing,
            json,
            events,
        } = self;
        let engine = SmartZipEngine::with_scanner_config(request.scanner.clone())
            .with_cancellation_token(cancellation.clone())
            .with_run_policy(policy.clone())
            .with_parts(std::slice::from_ref(&request.path), volumes)?;
        let services = policy.services(db.as_ref().map(SmartZipDb::connection));
        let recorder = services.stores();
        let result = engine
            .inspect(
                backend,
                request,
                if events {
                    Some(stream::listener("detect", cancellation.clone()))
                } else {
                    task_listener(json, verbose_routing, policy)
                },
                services
                    .has_stores()
                    .then_some(&recorder as &dyn smartzip_engine::history::TaskHistoryRecorder),
            )
            .await?;

        print_detect_result(&result, json, events)?;
        command_exit(if result.status == "unreadable" { 1 } else { 0 })
    }

    pub async fn test_archives(
        self,
        request: smartzip_engine::TestWorkflowRequest,
        no_history: bool,
        volumes: Vec<PathBuf>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Self {
            backend,
            db,
            policy,
            cancellation,
            verbose_routing,
            json,
            events,
        } = self;
        let engine = SmartZipEngine::with_scanner_config(request.scanner.clone())
            .with_cancellation_token(cancellation.clone())
            .with_run_policy(policy.clone())
            .with_parts(&request.paths, volumes)?;
        let services = policy.services(db.as_ref().map(SmartZipDb::connection));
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
        let listener = if events {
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
        print_test_result(&result, json, events)?;
        command_exit(result.exit_code)
    }

    pub async fn list_archive(
        self,
        request: ListArchiveRequest,
        payload: Option<String>,
        pick_encoding: bool,
        volumes: Vec<PathBuf>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Self {
            backend,
            db,
            policy,
            cancellation,
            verbose_routing,
            json,
            events,
        } = self;
        let engine = SmartZipEngine::with_scanner_config(request.scanner.clone())
            .with_cancellation_token(cancellation.clone())
            .with_run_policy(policy.clone())
            .with_payload(payload)
            .with_parts(std::slice::from_ref(&request.path), volumes)?;
        let services = policy.services(db.as_ref().map(SmartZipDb::connection));
        let recorder = services.stores();
        let stdin_lock = StdinLock::configured(cancellation.clone(), policy, json);
        let password_prompter = StdinPrompter {
            lock: stdin_lock.clone(),
        };
        validate_pick(pick_encoding, &stdin_lock)?;
        let result = engine
            .list_archive_with_listener_interactive(
                backend,
                &services.passwords,
                request,
                if stdin_lock.interactive {
                    Some(&password_prompter)
                } else {
                    None
                },
                Some(&StdinEncodingPrompter {
                    lock: stdin_lock,
                    force: pick_encoding,
                }),
                if events {
                    Some(stream::listener("list", cancellation.clone()))
                } else {
                    task_listener(json, verbose_routing, policy)
                },
                services
                    .has_stores()
                    .then_some(&recorder as &dyn smartzip_engine::history::TaskHistoryRecorder),
            )
            .await?;

        print_list_result(&result, json, events)?;
        Ok(())
    }

    pub async fn extract(
        self,
        engine: SmartZipEngine,
        workflow_request: ExtractWorkflowRequest,
        mode: ExtractMode,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Self {
            backend,
            db,
            policy,
            cancellation,
            verbose_routing,
            json,
            events,
        } = self;
        let pick_encoding = matches!(
            mode,
            ExtractMode::Interactive {
                pick_encoding: true,
                ..
            }
        );
        let engine = engine.with_cancellation_token(cancellation.clone());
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
        if matches!(mode, ExtractMode::Interactive { dry_run: true, .. }) {
            let preview = engine.with_run_policy(policy.clone());
            let plans = preview
                .preview(
                    backend,
                    workflow_request,
                    smartzip_engine::ExtractInteraction {
                        password: stdin_lock.interactive.then_some(
                            &password_prompter as &dyn smartzip_engine::InteractivePasswordPrompter,
                        ),
                        encoding: Some(&encoding_prompter),
                        ..Default::default()
                    },
                    false,
                )
                .await?;
            let plans: Vec<_> = plans.plans().iter().map(AsRef::as_ref).collect();
            return stream::report("extract", &serde_json::json!({"plans":plans}), 0, events);
        }
        let prepared = smartzip_engine::PreparedExtractTask::new(policy.clone(), workflow_request)?;
        let event_listener = if events {
            Some(stream::listener("extract", cancellation.clone()))
        } else {
            task_listener(json, verbose_routing, policy)
        };

        let duplicate_prompter = StdinDuplicatePrompter {
            lock: stdin_lock.clone(),
        };
        let manager = matches!(
            mode,
            ExtractMode::Service {
                controlled: true,
                ..
            }
        )
        .then(|| std::sync::Arc::new(smartzip_engine::task_manager::TaskManager::default()));
        let engine = if let Some(manager) = &manager {
            engine.with_task_manager(manager.clone())
        } else {
            engine
        };
        let current_work = prepared.run(
            engine,
            backend,
            db.as_ref().map(SmartZipDb::connection),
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
        let output_groups = if matches!(
            mode,
            ExtractMode::Service {
                group_outputs: true,
                ..
            }
        ) && exit_code == 0
        {
            Some(grouping::outputs(&result)?)
        } else {
            None
        };
        print_extract_result(
            &result,
            output_groups,
            json,
            events,
            db.is_some() && policy.reads_state(),
        )?;
        command_exit(exit_code)
    }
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
