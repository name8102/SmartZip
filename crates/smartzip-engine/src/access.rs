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
use crate::nested::archive_input;
use crate::password_order::password_source_label;
use crate::storage_admission::IoPlan;
use crate::task_manager::RootControl;
use crate::types::{ArchiveAccessOutcome, ExtractionCandidate, PreparedArchive};

pub(crate) async fn scan_file(
    path: &Path,
    config: ScannerConfig,
    cancellation: tokio_util::sync::CancellationToken,
) -> smartzip_core::Result<Vec<EmbeddedArchiveFinding>> {
    scan_with(
        path,
        std::sync::Arc::new(EmbeddedScanner::new(config)),
        Default::default(),
        cancellation,
    )
    .await
}

pub(crate) async fn scan_with(
    path: &Path,
    scanner: std::sync::Arc<EmbeddedScanner>,
    budget: std::sync::Arc<smartzip_sdk::scan::ReadBudget>,
    cancellation: tokio_util::sync::CancellationToken,
) -> smartzip_core::Result<Vec<EmbeddedArchiveFinding>> {
    let path = path.to_owned();
    let token = cancellation.child_token();
    let _cancel_on_drop = token.clone().drop_guard();
    let result = tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(path)?;
        let end = file.metadata()?.len();
        let mut reader = budget.reader(file);
        scanner.scan_open(&mut reader, end, &|| token.is_cancelled())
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
    result.map_err(crate::budget::scan_error)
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
    // Historical confirmation is a hint, not an override for the current directory.
    let encoding_mode = requested_encoding;
    let mut prepared = PreparedArchive {
        candidate: candidate.clone(),
        archive_path,
        input,
        sample_hash,
        sample_size,
        known_hit,
        encoding_mode,
        zip_names: Default::default(),
        zip_encoding_assessment: None,
    };
    if run_policy.is_none_or(|p| p.values().extraction.encoding.mode == "auto")
        && prepared.encoding_mode == EncodingMode::Auto
        && candidate.detected_format == Some(ArchiveFormat::Zip)
    {
        prepared.zip_encoding_assessment = assess_zip_encoding(&prepared);
    }
    Ok(prepared)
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
                        names: resolved.zip_names.get().cloned().flatten(),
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
