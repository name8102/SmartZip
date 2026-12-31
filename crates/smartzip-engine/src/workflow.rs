//! Extract/detect/list orchestration (scheduler over capability modules).

use smartzip_archive::ArchiveExecutor;
use smartzip_core::{EncodingMode, TaskEvent, TaskEventKind, TaskId};
use smartzip_passwords::PasswordService;
use smartzip_platform::storage::StorageProbe;
use smartzip_scanner::EmbeddedScanner;

use crate::access::{access_archive_with_password, prepare_resolved_archive};
use crate::backend_util::{confidence_score, map_detect_error};
use crate::encoding_flow::{applied_encoding_label, encoding_mode_label};
use crate::events::{EventSink, TaskEventListener};
use crate::interactive::{InteractiveEncodingPrompter, InteractivePasswordPrompter};
use crate::password_order::load_password_candidates;
use crate::payload::Discovery;
use crate::policy::full_root_scanner_config;
use crate::storage_admission::{archive_paths, IoPlan};
use crate::task_manager::RootControl;
use crate::types::{
    DetectRequest, DetectResult, FileAwareDetectResult, InspectRequest, ListArchiveRequest,
    ListArchiveResult,
};

pub(crate) fn detect(
    engine_scanner: &EmbeddedScanner,
    request: DetectRequest,
) -> std::io::Result<DetectResult> {
    let task_id = TaskId::new();
    let mut events = vec![TaskEvent::started(task_id.clone())];

    let effective_config = full_root_scanner_config(&request.scanner);
    let scanner = if effective_config == *engine_scanner.config() {
        None
    } else {
        Some(EmbeddedScanner::new(effective_config))
    };
    let scanner = scanner.as_ref().unwrap_or(engine_scanner);

    events.push(TaskEvent {
        task_id: task_id.clone(),
        kind: TaskEventKind::Progress(smartzip_core::TaskProgress::indeterminate(format!(
            "Scanning {}",
            request.path.display()
        ))),
    });

    let findings = scanner.scan_path(&request.path)?;
    for finding in &findings {
        events.push(TaskEvent {
            task_id: task_id.clone(),
            kind: TaskEventKind::EmbeddedArchiveFound {
                offset: finding.offset,
                size: finding.size,
                format: finding.format.clone(),
                confidence: confidence_score(finding.confidence),
                description: finding.description.clone(),
            },
        });
    }

    events.push(TaskEvent {
        task_id: task_id.clone(),
        kind: TaskEventKind::Completed,
    });

    Ok(DetectResult {
        task_id,
        path: request.path,
        findings,
        events,
    })
}

pub(crate) async fn inspect_file_with_listener(
    cancellation: tokio_util::sync::CancellationToken,
    run_policy: Option<&crate::CompiledRunPolicy>,
    explicit: Option<&crate::volumes::ExplicitVolumes>,
    backend: &dyn ArchiveExecutor,
    request: InspectRequest,
    listener: Option<TaskEventListener>,
    history: Option<&dyn crate::history::TaskHistoryRecorder>,
) -> smartzip_core::Result<FileAwareDetectResult> {
    let task_id = TaskId::new();
    let events = EventSink::new(listener);
    let task_context = backend.begin_task_with_cancellation(
        task_id.clone(),
        std::sync::Arc::new(events.clone()),
        cancellation,
    );
    events.push(TaskEvent::started(task_id.clone()));
    if let Some(policy) = run_policy {
        policy.emit_plan(&events, &task_id);
    }
    if let Some(recorder) = history {
        recorder.start_task(&task_id, "detect", None);
    }
    let mut completion = crate::history::CompletionGuard::new(
        history,
        task_id.clone(),
        events.clone(),
        task_context.cancellation_token(),
    );

    let mut probe = StorageProbe::new();
    let control = RootControl::new(task_context.cancellation_token());
    let ResolvedRoot {
        preparation,
        scan_coverage,
        discovery: Discovery {
            findings, payloads, ..
        },
        ..
    } = discover_root(
        &request.path,
        &request.scanner,
        explicit,
        RootUse::Inspect,
        run_policy,
        &events,
        &task_id,
        &control,
    )
    .await?;
    let detected_format;
    let status;
    let reason;
    let encrypted;
    let mut encoding = None;
    let mut encoding_confidence = None;
    let mut needs_password = false;
    let known_password;
    let known_encoding;

    {
        let (candidate, resolved) = prepare_root(
            preparation,
            EncodingMode::Auto,
            history,
            run_policy,
            &events,
            &task_id,
        )?;
        if let Some(assessment) = &resolved.zip_encoding_assessment {
            events.push(TaskEvent {
                task_id: task_id.clone(),
                kind: TaskEventKind::EncodingDetected(assessment.detected.clone()),
            });
        }
        known_password = resolved
            .known_hit
            .as_ref()
            .and_then(|hit| hit.password_ids.first().copied())
            .is_some();
        known_encoding = resolved
            .known_hit
            .as_ref()
            .and_then(|hit| hit.confirmed_encoding.clone());
        let storage = IoPlan::read(|path| probe.probe(path), archive_paths(&resolved.input));
        storage.report(&events, &task_id, "inspect", &request.path);
        let probe = storage
            .run(
                &control,
                backend.probe_with_context(
                    &resolved.archive_path,
                    std::sync::Arc::new(
                        task_context
                            .as_ref()
                            .clone()
                            .with_archive_input(resolved.input.clone()),
                    ),
                ),
            )
            .await
            .or_else(|error| match error {
                // The router exhausts its fallback list with UnsupportedContainer.
                // A negative probe is a valid result, distinct from a broken worker.
                smartzip_core::SmartZipError::UnsupportedContainer { .. } => {
                    Ok(smartzip_archive::ArchiveProbe {
                        path: request.path.clone(),
                        format: None,
                        encrypted: None,
                        supported: false,
                    })
                }
                other => Err(map_detect_error(other, &request.path)),
            })?;
        encrypted = probe.encrypted;
        detected_format = candidate.detected_format.clone().or(probe.format);
        if encrypted == Some(true) {
            needs_password = true;
        }
        if let Some(assessment) = resolved.zip_encoding_assessment {
            encoding = Some(encoding_mode_label(&assessment.detected.selected));
            encoding_confidence = Some(assessment.detected.confidence);
        }
        let evidence = candidate.detected_format.is_some() || !findings.is_empty();
        let (code, detail) = match (probe.supported, evidence) {
            (true, _) => ("detected", None),
            (false, true) => (
                "unreadable",
                Some("archive_evidence_but_native_open_failed".into()),
            ),
            (false, false) => (
                "not_found",
                Some("no_native_handler_accepted_source".into()),
            ),
        };
        status = code.into();
        reason = detail;
        if let Some(recorder) = history {
            recorder.record_file_extraction(
                &task_id,
                crate::history::FileExtractionRow {
                    sample_hash: resolved.sample_hash.as_deref(),
                    file_size: resolved.sample_size,
                    encoding: encoding.as_deref(),
                    ..crate::history::FileExtractionRow::detected(
                        &candidate.path,
                        candidate.embedded_offset,
                    )
                },
            );
        }
    }

    events.push(TaskEvent {
        task_id: task_id.clone(),
        kind: TaskEventKind::Completed,
    });
    let snapshot = events.snapshot();
    if let Some(recorder) = history {
        for event in &snapshot {
            recorder.record_event(&task_id, event);
        }
        recorder.finish(
            &task_id,
            crate::history::TaskOutcome {
                status: if status == "detected" {
                    crate::history::TaskCompletionStatus::Completed
                } else {
                    crate::history::TaskCompletionStatus::Failed
                },
                output_path: None,
            },
        );
    }

    completion.complete();
    Ok(FileAwareDetectResult {
        scan_coverage,
        payloads,
        task_id,
        path: request.path,
        detected_format,
        embedded_count: findings.len(),
        embedded_findings: findings,
        encrypted,
        encoding,
        encoding_confidence,
        needs_password,
        known_password,
        known_encoding,
        status,
        reason,
        events: snapshot,
    })
}

pub(crate) async fn list_archive_with_listener_interactive(
    cancellation: tokio_util::sync::CancellationToken,
    run_policy: Option<&crate::CompiledRunPolicy>,
    explicit: Option<&crate::volumes::ExplicitVolumes>,
    payload: Option<&str>,
    picker: Option<&dyn crate::InteractiveEmbeddedPrompter>,
    backend: &dyn ArchiveExecutor,
    passwords: &PasswordService<'_>,
    request: ListArchiveRequest,
    password_prompter: Option<&dyn InteractivePasswordPrompter>,
    encoding_prompter: Option<&dyn InteractiveEncodingPrompter>,
    listener: Option<TaskEventListener>,
    history: Option<&dyn crate::history::TaskHistoryRecorder>,
) -> smartzip_core::Result<(ListArchiveResult, Option<String>)> {
    let password_prompter = password_prompter.filter(|_| {
        run_policy
            .is_none_or(|p| p.values().interaction.mode != smartzip_config::InteractionMode::Never)
    });
    let policy_encoding = run_policy.map(|policy| crate::run_policy::PolicyEncodingPrompter {
        policy,
        delegate: encoding_prompter,
    });
    let encoding_prompter = policy_encoding
        .as_ref()
        .map(|p| p as &dyn InteractiveEncodingPrompter)
        .or(encoding_prompter);
    let task_id = TaskId::new();
    let events = EventSink::new(listener);
    let task_context = backend.begin_task_with_cancellation(
        task_id.clone(),
        std::sync::Arc::new(events.clone()),
        cancellation,
    );
    events.push(TaskEvent::started(task_id.clone()));
    if let Some(policy) = run_policy {
        policy.emit_plan(&events, &task_id);
    }
    if let Some(recorder) = history {
        recorder.start_task(&task_id, "list", None);
    }
    let mut completion = crate::history::CompletionGuard::new(
        history,
        task_id.clone(),
        events.clone(),
        task_context.cancellation_token(),
    );

    // List and extract share the same resolver/materialization entrypoint.
    let mut probe = StorageProbe::new();
    let control = RootControl::new(task_context.cancellation_token());
    let ResolvedRoot {
        preparation,
        selected,
        ..
    } = discover_root(
        &request.path,
        &request.scanner,
        explicit,
        RootUse::List(
            payload,
            picker.filter(|_| {
                run_policy.is_none_or(|p| {
                    p.values().interaction.mode != smartzip_config::InteractionMode::Never
                })
            }),
        ),
        run_policy,
        &events,
        &task_id,
        &control,
    )
    .await?;
    let (candidate, resolved) = prepare_root(
        preparation,
        request.encoding_mode.clone(),
        history,
        run_policy,
        &events,
        &task_id,
    )?;
    if let Some(assessment) = &resolved.zip_encoding_assessment {
        events.push(TaskEvent {
            task_id: task_id.clone(),
            kind: TaskEventKind::EncodingDetected(assessment.detected.clone()),
        });
    }
    let password_candidates =
        load_password_candidates(passwords, request.password_candidates.clone())?;
    let storage = IoPlan::read(|path| probe.probe(path), archive_paths(&resolved.input));
    storage.report(&events, &task_id, "list", &request.path);
    let outcome = access_archive_with_password(
        backend,
        &storage,
        &control,
        std::sync::Arc::clone(&task_context),
        passwords,
        &resolved,
        &password_candidates,
        password_prompter,
        encoding_prompter,
        &events,
        &task_id,
    )
    .await?;

    if let Some(choice) = &selected {
        crate::payload::verify(&request.path, choice)?;
    }
    let listing = outcome.listing;
    let encoding = applied_encoding_label(
        &outcome.encoding_mode,
        resolved.zip_encoding_assessment.as_ref(),
    );

    if let Some(recorder) = history {
        if let (Some(hash), Some(size), Some(password)) = (
            resolved.sample_hash.as_deref(),
            resolved.sample_size,
            outcome.header_password_id,
        ) {
            recorder.record_archive_passwords(hash, size, &[password]);
        }
        // History follows the logical candidate/request identity, never the
        // logical volume names passed to the backend.
        let history_input_path = &request.path;
        recorder.record_file_extraction(
            &task_id,
            crate::history::FileExtractionRow {
                sample_hash: resolved.sample_hash.as_deref(),
                file_size: resolved.sample_size,
                encoding: Some(&encoding),
                has_password: listing.header_password_verified,
                password_id: outcome.header_password_id,
                encoding_corrected: matches!(request.encoding_mode, EncodingMode::Override(_)),
                ..crate::history::FileExtractionRow::detected(
                    history_input_path,
                    candidate.embedded_offset,
                )
            },
        );
        if let (Some(hash), Some(size), EncodingMode::Override(encoding)) = (
            resolved.sample_hash.as_deref(),
            resolved.sample_size,
            &request.encoding_mode,
        ) {
            recorder.remember_archive_encoding(crate::history::KnownArchiveEncoding {
                sample_hash: hash,
                size,
                encoding,
            });
        }
    }

    events.push(TaskEvent {
        task_id: task_id.clone(),
        kind: TaskEventKind::Completed,
    });
    let snapshot = events.snapshot();
    if let Some(recorder) = history {
        for event in &snapshot {
            recorder.record_event(&task_id, event);
        }
        recorder.finish(
            &task_id,
            crate::history::TaskOutcome {
                status: crate::history::TaskCompletionStatus::Completed,
                output_path: None,
            },
        );
    }

    completion.complete();
    Ok((
        ListArchiveResult {
            payload: payload.map(str::to_owned),
            catalog_id: listing
                .entries
                .first()
                .and_then(|e| e.native.as_ref())
                .map(|n| n.reference.catalog_id.clone()),
            input: resolved.input.clone(),
            task_id,
            path: request.path,
            detected_format: listing.format.or(candidate.detected_format),
            physical: listing.physical,
            entries: listing.entries,
            encrypted: None,
            encoding,
            encoding_mode: outcome.encoding_mode,
            // An ordinary catalog can open without authenticating a data password.
            password_id: outcome.header_password_id,
            used_password: listing.header_password_verified,
            embedded_offset: candidate.embedded_offset,
            events: snapshot,
        },
        outcome.header_password,
    ))
}

enum RootUse<'a> {
    Inspect,
    List(
        Option<&'a str>,
        Option<&'a dyn crate::InteractiveEmbeddedPrompter>,
    ),
}

struct ResolvedRoot {
    scan_coverage: Option<smartzip_sdk::ScanCoverage>,
    preparation: crate::volumes::VolumePreparation,
    discovery: Discovery,
    selected: Option<smartzip_core::PayloadRef>,
}

impl ResolvedRoot {
    fn volumes(preparation: crate::volumes::VolumePreparation) -> Self {
        Self {
            preparation,
            scan_coverage: None,
            discovery: Discovery::default(),
            selected: None,
        }
    }
}

async fn discover_root(
    path: &std::path::Path,
    scanner: &smartzip_scanner::ScannerConfig,
    explicit: Option<&crate::volumes::ExplicitVolumes>,
    selection: RootUse<'_>,
    run_policy: Option<&crate::CompiledRunPolicy>,
    events: &EventSink,
    task_id: &TaskId,
    control: &RootControl,
) -> smartzip_core::Result<ResolvedRoot> {
    use crate::volumes::VolumePreparation;
    let mut root = crate::ExtractionCandidate::root(path.to_owned());
    let preparation = if let Some(group) = explicit {
        group.validate_root(std::slice::from_ref(&root.path))?;
        group.prepare(root.clone())
    } else if run_policy.is_some_and(|p| !p.discover_roots()) {
        VolumePreparation::Single(root.clone())
    } else {
        crate::volumes::VolumeResolver::new().prepare(root.clone())
    };
    // A complete group owns its members. A missing part with an archive
    // signature must not turn into a standalone root through a scanner hit.
    if !matches!(preparation, VolumePreparation::Single(_))
        && (matches!(preparation, VolumePreparation::Resolved { .. })
            || crate::detect::probe_file_header(path)
                .ok()
                .flatten()
                .is_some())
    {
        if matches!(selection, RootUse::List(Some(_), _)) {
            return Err(smartzip_core::SmartZipError::StaleCatalog);
        }
        return Ok(ResolvedRoot::volumes(preparation));
    }
    let budget = std::sync::Arc::new(smartzip_sdk::scan::ReadBudget::new(
        run_policy.and_then(|p| p.scan_read_limit),
    ));
    let mut scan_coverage = None;
    let discovery = if run_policy
        .is_none_or(|p| p.values().extraction.embedded.root != smartzip_config::RootScan::Off)
    {
        let mut probe = StorageProbe::new();
        let storage = IoPlan::read(|path| probe.probe(path), [path]);
        storage.report(events, task_id, "scan", path);
        let found = storage
            .run(
                control,
                Discovery::scan(
                    path,
                    std::sync::Arc::new(EmbeddedScanner::new(full_root_scanner_config(scanner))),
                    budget.clone(),
                    control.token.clone(),
                ),
            )
            .await?;
        scan_coverage = Some(smartzip_sdk::ScanCoverage {
            input_bytes: found.length,
            extent_bytes: scanner
                .max_scan_bytes
                .unwrap_or(found.length)
                .min(found.length),
            read_bytes: budget.used(),
            finding_limit_reached: found.findings.len() >= scanner.max_findings,
        });
        found
    } else {
        Discovery::default()
    };
    let decision = |mode| {
        crate::embedded::select_embedded_action(
            discovery.length,
            &discovery.findings,
            mode,
            crate::nested::format_from_extension(path).is_some(),
        )
    };
    let selected = match selection {
        RootUse::List(None, Some(picker)) if discovery.payloads.len() > 1 => {
            use crate::EmbeddedSelectionChoice;
            let menu = decision(smartzip_core::EmbeddedScanMode::Ask);
            let response = tokio::select! {
                _ = control.token.cancelled() => return Err(smartzip_core::SmartZipError::Cancelled),
                answer = picker.prompt(path, &menu) => answer,
            };
            let index = match response {
                EmbeddedSelectionChoice::Index(i) => Some(i),
                EmbeddedSelectionChoice::Extract => menu.selected_index,
                EmbeddedSelectionChoice::Skip => {
                    return Err(smartzip_core::SmartZipError::Cancelled)
                }
                EmbeddedSelectionChoice::ExtractAll => None,
            };
            let payload = index
                .and_then(|i| discovery.payloads.get(i))
                .ok_or(smartzip_core::SmartZipError::StaleCatalog)?;
            crate::payload::verify(path, payload)?;
            Some(payload)
        }
        RootUse::List(id, _) => discovery.single(id)?,
        RootUse::Inspect => decision(smartzip_core::EmbeddedScanMode::Largest)
            .selected_index
            .and_then(|i| discovery.payloads.get(i)),
    };
    if !matches!(preparation, VolumePreparation::Single(_))
        && selected.is_none_or(|p| p.offset == 0)
    {
        return Ok(ResolvedRoot::volumes(preparation));
    }
    if let Some(payload) = selected {
        if payload.offset > 0 {
            events.push(TaskEvent {
                task_id: task_id.clone(),
                kind: TaskEventKind::EmbeddedArchiveSelected {
                    offset: payload.offset,
                    size: payload.size,
                    format: payload.format.clone(),
                    reason: "resolved physical archive on authorized input".into(),
                },
            });
        }
        root = crate::payload::bind(
            root,
            payload,
            discovery.length,
            matches!(selection, RootUse::List(Some(_), _)),
        );
    } else {
        // Off suppresses hidden payload discovery, not ordinary archive headers.
        root.detected_format = crate::detect::probe_file_header(path)
            .map_err(|e| smartzip_core::SmartZipError::io(Some(path.into()), e))?
            .map(|(format, _)| format)
            .or_else(|| crate::nested::format_from_extension(path));
    }
    Ok(ResolvedRoot {
        scan_coverage,
        preparation: VolumePreparation::Single(root),
        selected: selected.cloned(),
        discovery,
    })
}

fn prepare_root(
    preparation: crate::volumes::VolumePreparation,
    encoding: EncodingMode,
    history: Option<&dyn crate::history::TaskHistoryRecorder>,
    run_policy: Option<&crate::CompiledRunPolicy>,
    events: &EventSink,
    task_id: &TaskId,
) -> smartzip_core::Result<(crate::ExtractionCandidate, crate::types::PreparedArchive)> {
    let (candidate, volume_input, logical_volumes) = match preparation {
        crate::volumes::VolumePreparation::Single(candidate) => (candidate, None, vec![]),
        crate::volumes::VolumePreparation::Resolved {
            candidate,
            archive_path,
            warnings,
            input,
            set,
        } => {
            for warning in warnings {
                events.push(TaskEvent {
                    task_id: task_id.clone(),
                    kind: TaskEventKind::Warning {
                        message: format!("volume warning: {warning}"),
                    },
                });
            }
            (
                candidate,
                Some((archive_path, input)),
                set.members.into_iter().map(|m| m.path).collect(),
            )
        }
        crate::volumes::VolumePreparation::Incomplete { candidate, problem } => {
            return Err(smartzip_core::SmartZipError::IncompleteVolumes {
                path: candidate.path,
                detail: problem.reason,
            });
        }
        crate::volumes::VolumePreparation::GroupingAmbiguous {
            candidate,
            hypotheses,
        } => {
            return Err(smartzip_core::SmartZipError::AmbiguousVolumes {
                path: candidate.path,
                detail: format!("{} candidate groups", hypotheses.len()),
            });
        }
    };

    let resolved = prepare_resolved_archive(
        &candidate,
        volume_input,
        &logical_volumes,
        encoding,
        history,
        run_policy,
    )?;
    Ok((candidate, resolved))
}
