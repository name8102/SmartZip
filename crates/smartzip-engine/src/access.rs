//! Root resolve, prepare archive, password access loop.

use smartzip_archive::{ArchiveExecutor, ListRequest};
use smartzip_core::{
    ArchiveFormat, EncodingMode, TaskEvent, TaskEventKind, TaskExecutionContext, TaskId,
};
use smartzip_passwords::{PasswordCandidate, PasswordService};
use smartzip_scanner::{EmbeddedArchiveFinding, EmbeddedScanner, ScannerConfig};
use std::path::{Path, PathBuf};

use crate::backend_util::backend_call;
use crate::encoding_flow::{assess_zip_encoding, resolve_encoding_mode};
use crate::events::EventSink;
use crate::interactive::{InteractiveEncodingPrompter, InteractivePasswordPrompter};
use crate::nested::{archive_input, archive_output_name};
use crate::password_order::password_source_label;
use crate::policy::full_root_scanner_config;
use crate::storage_admission::IoPlan;
use crate::task_manager::RootControl;
use crate::types::{ArchiveAccessOutcome, CandidateSource, ExtractionCandidate, PreparedArchive};

pub(crate) async fn scan_embedded_findings(
    path: &Path,
    scanner: &ScannerConfig,
    cancellation: tokio_util::sync::CancellationToken,
) -> smartzip_core::Result<Vec<EmbeddedArchiveFinding>> {
    scan_file(path, full_root_scanner_config(scanner), cancellation).await
}

pub(crate) async fn scan_file(
    path: &Path,
    config: ScannerConfig,
    cancellation: tokio_util::sync::CancellationToken,
) -> smartzip_core::Result<Vec<EmbeddedArchiveFinding>> {
    scan_with(
        path,
        std::sync::Arc::new(EmbeddedScanner::new(config)),
        cancellation,
    )
    .await
}

pub(crate) async fn scan_with(
    path: &Path,
    scanner: std::sync::Arc<EmbeddedScanner>,
    cancellation: tokio_util::sync::CancellationToken,
) -> smartzip_core::Result<Vec<EmbeddedArchiveFinding>> {
    let path = path.to_owned();
    let token = cancellation.child_token();
    let _cancel_on_drop = token.clone().drop_guard();
    let result = tokio::task::spawn_blocking(move || {
        scanner.scan_path_cancellable(path, &|| token.is_cancelled())
    })
    .await
    .map_err(|e| smartzip_core::SmartZipError::io(None, std::io::Error::other(e)))?;
    if cancellation.is_cancelled()
        || result
            .as_ref()
            .err()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::Interrupted)
    {
        return Err(smartzip_core::SmartZipError::Cancelled);
    }
    result.map_err(|e| smartzip_core::SmartZipError::io(None, e))
}

pub(crate) fn resolve_root_candidate(
    path: &Path,
    findings: &[EmbeddedArchiveFinding],
    events: &EventSink,
    task_id: &TaskId,
    scan_root: bool,
) -> Option<ExtractionCandidate> {
    let mut candidate = ExtractionCandidate {
        detected_format: None,
        path: path.to_path_buf(),
        relative_path: archive_output_name(path),
        depth: 0,
        source: CandidateSource::RootInput,
        embedded_offset: None,
        embedded_size: None,
    };

    // Detect/list resolve one archive; an explicit root selects the largest
    // finding regardless of the nested minimum size or carrier ratio.
    let file_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let decision = crate::embedded::select_embedded_action(
        file_size,
        findings,
        smartzip_core::EmbeddedScanMode::Largest,
        crate::nested::format_from_extension(path).is_some(),
    );
    if let Some(finding) = decision
        .selected_index
        .and_then(|index| findings.get(index))
    {
        candidate.detected_format = Some(finding.format.clone());
        candidate.embedded_offset = Some(finding.offset);
        candidate.embedded_size = finding.size;
        if finding.offset > 0 {
            events.push(TaskEvent {
                task_id: task_id.clone(),
                kind: TaskEventKind::EmbeddedArchiveSelected {
                    offset: finding.offset,
                    size: finding.size,
                    format: finding.format.clone(),
                    reason: decision.reason,
                },
            });
        }
    } else if let Some((format, offset)) = scan_root
        .then(|| crate::detect::probe_file_header(path).ok().flatten())
        .flatten()
    {
        candidate.detected_format = Some(format);
        candidate.embedded_offset = (offset > 0).then_some(offset);
    } else {
        candidate.detected_format = crate::nested::format_from_extension(path);
    }

    candidate.detected_format.as_ref()?;
    Some(candidate)
}

pub(crate) fn prepare_resolved_archive(
    candidate: &ExtractionCandidate,
    volume_input: Option<(PathBuf, smartzip_core::ArchiveInput)>,
    logical_volumes: &[PathBuf],
    requested_encoding: EncodingMode,
    history: Option<&dyn crate::history::TaskHistoryRecorder>,
    run_policy: Option<&crate::CompiledRunPolicy>,
) -> smartzip_core::Result<PreparedArchive> {
    let (archive_path, input) =
        volume_input.unwrap_or_else(|| (candidate.path.clone(), archive_input(candidate)));
    let fingerprint = if history.is_none() {
        None
    } else if logical_volumes.len() > 1 {
        smartzip_db::sample_hash::sample_hash_volumes(logical_volumes)
    } else if input.offset != 0 || input.length.is_some() {
        smartzip_db::sample_hash::sample_hash_segment(&input.path, input.offset, input.length)
    } else {
        smartzip_db::sample_hash::sample_hash(&input.path)
    };
    let (sample_hash, sample_size) = fingerprint
        .and_then(|(hash, size)| {
            i64::try_from(size)
                .ok()
                .map(|size| (Some(hash), Some(size)))
        })
        .unwrap_or_default();
    let known_hit = match (history, sample_hash.as_deref(), sample_size) {
        (Some(recorder), Some(hash), Some(size)) => recorder.lookup_known_archive(hash, size),
        _ => None,
    };
    // Original indices belong to a single root; never carry its corrections
    // into a recursively discovered child with unrelated member IDs.
    let requested_encoding = match requested_encoding {
        EncodingMode::PerMember(_) if candidate.depth > 0 => EncodingMode::Auto,
        other => other,
    };
    let confirmed_encoding = if requested_encoding == EncodingMode::Auto
        && run_policy.is_none_or(|policy| policy.values().extraction.encoding.mode != "backend")
    {
        known_hit
            .as_ref()
            .and_then(|hit| hit.confirmed_encoding.clone())
    } else {
        None
    };
    let reused_confirmed_encoding = confirmed_encoding.is_some();
    let encoding_mode = confirmed_encoding.map_or(requested_encoding, EncodingMode::Override);
    let mut zip_encoding_assessment = None;
    if run_policy.is_none_or(|p| p.values().extraction.encoding.mode == "auto")
        && encoding_mode == EncodingMode::Auto
        && candidate.detected_format == Some(ArchiveFormat::Zip)
    {
        zip_encoding_assessment = assess_zip_encoding(&input);
    }
    Ok(PreparedArchive {
        candidate: candidate.clone(),
        archive_path,
        input,
        sample_hash,
        sample_size,
        known_hit,
        encoding_mode,
        reused_confirmed_encoding,
        zip_encoding_assessment,
    })
}

pub(crate) async fn access_archive_with_password(
    backend: &dyn ArchiveExecutor,
    storage: &IoPlan,
    control: &RootControl,
    task_context: std::sync::Arc<TaskExecutionContext>,
    passwords: &PasswordService<'_>,
    resolved: &PreparedArchive,
    password_candidates: &[PasswordCandidate],
    password_prompter: Option<&dyn InteractivePasswordPrompter>,
    encoding_prompter: Option<&dyn InteractiveEncodingPrompter>,
    events: &EventSink,
    task_id: &TaskId,
) -> smartzip_core::Result<ArchiveAccessOutcome> {
    let task_context = std::sync::Arc::new(
        task_context
            .as_ref()
            .clone()
            .with_archive_input(resolved.input.clone()),
    );
    let password_prompter = password_prompter.filter(|_| passwords.allows_prompt());
    let known_password = resolved
        .known_hit
        .as_ref()
        .and_then(|hit| hit.password_ids.first().copied())
        .and_then(|id| passwords.candidate_by_id(id).ok().flatten());
    let ordered_candidates =
        passwords.order_candidates(password_candidates, known_password.as_ref(), &[]);
    let total_password_attempts = ordered_candidates.len();
    let mut used_password = None;
    let mut listing = None;
    let mut saw_wrong_password = false;
    let mut saw_indeterminate_password = false;
    let mut password_prompt_cancelled = false;
    let encoding_mode = resolve_encoding_mode(&resolved.archive_path, resolved, encoding_prompter)
        .await?
        .ok_or_else(|| smartzip_core::SmartZipError::BackendProtocolError {
            backend: "user-input".into(),
            detail: "archive skipped during encoding confirmation".into(),
        })?;

    let list = |password| {
        storage.run(
            control,
            backend_call(
                "archive-backend",
                "list",
                &resolved.archive_path,
                backend.list_with_context(
                    ListRequest {
                        archive: resolved.archive_path.clone(),
                        format: resolved.candidate.detected_format.clone(),
                        password,
                        encoding: encoding_mode.clone(),
                    },
                    std::sync::Arc::clone(&task_context),
                ),
            ),
        )
    };
    for (index, password) in ordered_candidates.iter().enumerate() {
        let pw_value = Some(password.value.clone());
        events.push(TaskEvent {
            task_id: task_id.clone(),
            kind: TaskEventKind::Progress(smartzip_core::TaskProgress::indeterminate(format!(
                "Trying password [{}/{}] ({}) for {}",
                index + 1,
                total_password_attempts,
                password_source_label(password),
                resolved.candidate.path.display()
            ))),
        });
        match list(pw_value.clone()).await {
            Ok(result) => {
                used_password = result.header_password_verified.then(|| password.clone());
                listing = Some(result);
                break;
            }
            Err(error) => {
                if matches!(&error, smartzip_core::SmartZipError::WrongPassword { .. }) {
                    saw_wrong_password = true;
                } else if matches!(
                    &error,
                    smartzip_core::SmartZipError::PasswordIndeterminate { .. }
                ) {
                    saw_indeterminate_password = true;
                } else if matches!(
                    &error,
                    smartzip_core::SmartZipError::PasswordRequired { .. }
                ) && pw_value.as_deref().is_none_or(str::is_empty)
                {
                    saw_wrong_password = true;
                } else {
                    return Err(error);
                }
            }
        }
    }

    while listing.is_none() {
        let Some(prompter) = password_prompter else {
            break;
        };
        events.push(TaskEvent {
            task_id: task_id.clone(),
            kind: TaskEventKind::Progress(smartzip_core::TaskProgress::indeterminate(format!(
                "Prompting for password: {}",
                resolved.candidate.path.display()
            ))),
        });
        let token = task_context.cancellation_token();
        let input = tokio::select! { biased;
            _ = token.cancelled() => return Err(smartzip_core::SmartZipError::Cancelled),
            input = prompter.prompt(&resolved.candidate.path) => input,
        };
        if task_context.is_cancelled() {
            return Err(smartzip_core::SmartZipError::Cancelled);
        }
        let Some(password) = input.filter(|p| !p.is_empty()) else {
            password_prompt_cancelled = true;
            break;
        };
        match list(Some(password.clone())).await {
            Ok(result) => {
                used_password = result
                    .header_password_verified
                    .then_some(PasswordCandidate {
                        id: None,
                        value: password,
                        source: smartzip_passwords::PasswordSource::Manual,
                    });
                listing = Some(result);
            }
            Err(
                smartzip_core::SmartZipError::WrongPassword { .. }
                | smartzip_core::SmartZipError::PasswordRequired { .. },
            ) => {
                saw_wrong_password = true;
                events.push(TaskEvent {
                    task_id: task_id.clone(),
                    kind: TaskEventKind::Warning {
                        message: "Password rejected; try again or skip".into(),
                    },
                });
            }
            Err(smartzip_core::SmartZipError::PasswordIndeterminate { .. }) => {
                saw_indeterminate_password = true;
                events.push(TaskEvent {
                    task_id: task_id.clone(),
                    kind: TaskEventKind::Warning {
                        message:
                            "Password or encrypted data could not be verified; try again or skip"
                                .into(),
                    },
                });
            }
            Err(error) => return Err(error),
        }
    }

    if listing.is_none() && password_prompt_cancelled {
        return Err(smartzip_core::SmartZipError::PasswordRequired {
            path: resolved.candidate.path.clone(),
        });
    }
    if listing.is_none() {
        if saw_indeterminate_password {
            return Err(smartzip_core::SmartZipError::PasswordIndeterminate {
                path: resolved.candidate.path.clone(),
            });
        }
        if saw_wrong_password {
            return Err(smartzip_core::SmartZipError::WrongPassword {
                path: resolved.candidate.path.clone(),
            });
        }
    }

    let listing = listing.ok_or_else(|| smartzip_core::SmartZipError::PasswordRequired {
        path: resolved.candidate.path.clone(),
    })?;

    let header_password_id = used_password.as_ref().and_then(|password| {
        passwords.record_success(password).unwrap_or_else(|error| {
            events.push(TaskEvent {
                task_id: task_id.clone(),
                kind: TaskEventKind::Warning {
                    message: format!("password history: {error}"),
                },
            });
            None
        })
    });
    Ok(ArchiveAccessOutcome {
        header_password: used_password.map(|p| p.value),
        encoding_mode,
        listing,
        header_password_id,
    })
}
