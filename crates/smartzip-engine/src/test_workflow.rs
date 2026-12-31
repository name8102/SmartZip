//! Read-only integrity testing, password attempts, and independent diagnosis.
use crate::events::{EventSink, TaskEventListener};
use crate::history::{FileExtractionRow, TaskCompletionStatus, TaskHistoryRecorder, TaskOutcome};
use crate::interactive::InteractivePasswordPrompter;
use crate::{access::scan_file, backend_util::backend_call};
use crate::{storage_admission::IoPlan, task_manager::RootControl, test_reduce::reduce};
use serde::{Deserialize, Serialize};
use smartzip_archive::diagnostic::{self, DiagnosticControl};
use smartzip_archive::integrity::*;
use smartzip_archive::volumes::{VolumeFamily, VolumeSet};
use smartzip_archive::{ArchiveExecutor, TestRequest, TestResult};
use smartzip_core::{EncodingMode, Result, SmartZipError, TaskEvent, TaskEventKind, TaskId};
use smartzip_passwords::{
    PasswordCandidate, PasswordCandidateRequest, PasswordService, PasswordSource,
};
use smartzip_platform::storage::StorageProbe;
use smartzip_scanner::ScannerConfig;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnoseMode {
    #[default]
    Auto,
    Off,
}

#[derive(Debug, Clone)]
pub struct TestWorkflowRequest {
    pub paths: Vec<PathBuf>,
    pub encoding: EncodingMode,
    pub scanner: ScannerConfig,
    pub password_candidates: PasswordCandidateRequest,
    pub diagnose: DiagnoseMode,
    pub diagnostic_timeout: Option<Duration>,
    pub control: DiagnosticControl,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestWorkflowResult {
    pub schema_version: u32,
    pub command: String,
    pub task_id: TaskId,
    pub files: Vec<TestArchiveReport>,
    pub events: Vec<TaskEvent>,
    pub exit_code: i32,
}

pub(crate) async fn run(
    engine: &crate::SmartZipEngine,
    backend: &dyn ArchiveExecutor,
    passwords: &PasswordService<'_>,
    request: TestWorkflowRequest,
    prompter: Option<&dyn InteractivePasswordPrompter>,
    listener: Option<TaskEventListener>,
    history: Option<&dyn TaskHistoryRecorder>,
) -> Result<TestWorkflowResult> {
    let explicit = engine.explicit_volumes.as_deref();
    let discover = engine
        .run_policy
        .as_deref()
        .is_none_or(crate::CompiledRunPolicy::discover_roots);
    let prompter = prompter.filter(|_| passwords.allows_prompt());
    if request.paths.is_empty() {
        return Err(SmartZipError::io(
            None,
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "test requires at least one input",
            ),
        ));
    }
    if let Some(group) = explicit {
        group.validate_root(&request.paths)?;
    }
    let task_id = TaskId::new();
    let events = EventSink::new(listener);
    let context = backend.begin_task_with_cancellation(
        task_id.clone(),
        Arc::new(events.clone()),
        request.control.cancellation_token(),
    );
    let context = match explicit {
        Some(group) => Arc::new(context.as_ref().clone().with_archive_input(group.input())),
        None => context,
    };
    events.push(TaskEvent::started(task_id.clone()));
    if let Some(history) = history {
        history.start_task(&task_id, "test", None);
    }
    let mut completion = crate::history::CompletionGuard::new(
        history,
        task_id.clone(),
        events.clone(),
        request.control.cancellation_token(),
    );
    let mut candidates = match passwords.ranked_candidates(request.password_candidates.clone()) {
        Ok(candidates) => candidates,
        Err(error) => {
            warning(
                &events,
                &task_id,
                format!("password candidates unavailable: {error}"),
            );
            request
                .password_candidates
                .manual
                .iter()
                .map(|value| PasswordCandidate {
                    id: None,
                    value: value.clone(),
                    source: PasswordSource::Manual,
                })
                .collect()
        }
    };
    // One no-password integrity pass establishes whether a supplied candidate
    // is actually needed. A clean unencrypted archive finishes on this pass.
    if request.password_candidates.include_empty {
        candidates.retain(|candidate| !candidate.value.is_empty());
        candidates.insert(
            0,
            PasswordCandidate {
                id: None,
                value: String::new(),
                source: PasswordSource::Empty,
            },
        );
    }
    let mut files: Vec<TestArchiveReport> = Vec::new();
    for path in &request.paths {
        let observed = match explicit {
            Some(group) => group.volume_set(),
            None if discover => VolumeSet::collect(path),
            None => VolumeSet::selected(path, request.paths.iter().map(|p| p.as_path())),
        };
        let set = match observed {
            Ok(mut set) => {
                if set.format.is_none() {
                    set.format = crate::nested::format_from_extension(&set.entrypoint);
                }
                set
            }
            Err(error) => {
                let missing = if error.kind() == std::io::ErrorKind::NotFound {
                    vec![path.clone()]
                } else {
                    Vec::new()
                };
                let unreadable = if missing.is_empty() {
                    vec![path.clone()]
                } else {
                    Vec::new()
                };
                VolumeSet {
                    family: VolumeFamily::Single,
                    format: None,
                    entrypoint: path.clone(),
                    members: Vec::new(),
                    missing,
                    unreadable,
                    issues: vec![error.to_string()],
                    ambiguous: false,
                }
            }
        };
        if let Some(existing) = files.iter_mut().find(|f| f.entrypoint == set.entrypoint) {
            if !existing.input_paths.contains(path) {
                existing.input_paths.push(path.clone());
            }
            continue;
        }
        files.push(TestArchiveReport::new(set, path.clone()));
    }
    let mut pass_id = 0u32;
    let mut storage_probe = StorageProbe::new();
    let io_control = RootControl::new(context.cancellation_token());
    for report in &mut files {
        let mut password_id = None;
        let mut verified_candidate = None;
        if request.control.is_cancelled() {
            report
                .stop_reasons
                .push("cancelled before this group was tested".into());
            reduce(report);
            if let Some(history) = history {
                record_file(history, &task_id, report, None, &request.encoding);
            }
            continue;
        }
        let storage = IoPlan::read(
            |path| storage_probe.probe(path),
            std::iter::once(report.entrypoint.as_path())
                .chain(report.volumes.members.iter().map(|m| m.path.as_path())),
        );
        storage.report(&events, &task_id, "test", &report.entrypoint);
        if report.volumes.format.is_none() && report.entrypoint.is_file() {
            match storage
                .run(
                    &io_control,
                    scan_file(
                        &report.entrypoint,
                        request.scanner.clone(),
                        io_control.token.clone(),
                    ),
                )
                .await
            {
                Ok(findings) => {
                    report.volumes.format = findings
                        .iter()
                        .find(|f| f.offset == 0)
                        .map(|f| f.format.clone());
                    if findings.iter().any(|f| f.offset > 0) {
                        report.stop_reasons.push(
                            "embedded findings are outside this test's top-level archive scope"
                                .into(),
                        );
                    }
                }
                Err(error) => report.stop_reasons.push(format!("format scan: {error}")),
            }
        }
        let mut chosen = None;
        let mut password_was_required = false;
        if !report.volumes.ambiguous
            && report.entrypoint.is_file()
            && !report.unreadable_volumes.contains(&report.entrypoint)
        {
            let attempts = candidates.clone();
            if attempts.is_empty() {
                report.password_status = PasswordStatus::Required;
                report
                    .stop_reasons
                    .push("no password candidates and empty attempt disabled".into());
            }
            let mut index = 0;
            loop {
                let candidate = if let Some(candidate) = attempts.get(index) {
                    candidate.clone()
                } else if (password_was_required || attempts.is_empty()) && prompter.is_some() {
                    let Some(prompter) = prompter else { break };
                    let value = tokio::select! { biased; _=cancelled(&request.control)=>None, value=prompter.prompt(&report.entrypoint)=>value };
                    match value.filter(|p| !p.is_empty()) {
                        Some(value) => PasswordCandidate {
                            id: None,
                            value,
                            source: PasswordSource::Manual,
                        },
                        _ => break,
                    }
                } else {
                    break;
                };
                index += 1;
                events.push(TaskEvent {
                    task_id: task_id.clone(),
                    kind: TaskEventKind::PasswordTried {
                        candidate_id: candidate.id,
                    },
                });
                pass_id = pass_id.saturating_add(1);
                phase(&events, &task_id, report, pass_id, "integrity");
                let test_request = backend_request(report, &request.encoding, Some(&candidate));
                let result = storage
                    .run(
                        &io_control,
                        backend_call(
                            "archive-executor",
                            "testing",
                            &report.entrypoint,
                            backend.test_with_context(test_request, context.clone()),
                        ),
                    )
                    .await;
                let result = executed_result(result);
                let failure = result.diagnostics.failure;
                let ok = result.ok;
                let encrypted = result.encrypted;
                chosen = Some(candidate.clone());
                append_pass(report, result, pass_id, "integrity");
                if failure == Some(TestFailure::Cancelled) {
                    request.control.cancel();
                    report
                        .stop_reasons
                        .push("cancelled during backend test; partial report retained".into());
                    break;
                }
                if ok {
                    report.password_status =
                        if candidate.value.is_empty() || encrypted == Some(false) {
                            PasswordStatus::NotNeeded
                        } else if encrypted == Some(true) || password_was_required {
                            PasswordStatus::Verified
                        } else {
                            PasswordStatus::Indeterminate
                        };
                    if report.password_status == PasswordStatus::Verified
                        && !candidate.value.is_empty()
                    {
                        verified_candidate = Some(candidate.clone());
                    }
                    break;
                }
                match failure {
                    Some(TestFailure::PasswordRequired) => {
                        password_was_required = true;
                        report.password_status = PasswordStatus::Required;
                    }
                    Some(TestFailure::PasswordRejected) => {
                        password_was_required = true;
                        report.password_status = PasswordStatus::Rejected;
                    }
                    Some(TestFailure::PasswordIndeterminate) => {
                        password_was_required = true;
                        report.password_status = PasswordStatus::Indeterminate;
                    }
                    _ => {
                        report.password_status =
                            if encrypted == Some(false) || candidate.value.is_empty() {
                                PasswordStatus::NotNeeded
                            } else {
                                PasswordStatus::Indeterminate
                            };
                        break;
                    }
                }
                // A corrupt encryption/check field can resemble a rejected
                // credential. Test never penalizes a library candidate here.
            }
        } else {
            report
                .stop_reasons
                .push("backend entrypoint is missing, unreadable, or ambiguous".into());
        }
        reduce(report);
        if request.diagnose == DiagnoseMode::Auto
            && report.integrity != Integrity::Intact
            && !request.control.is_cancelled()
        {
            let mut control = request.control.clone();
            control.deadline = request
                .diagnostic_timeout
                .and_then(|duration| Instant::now().checked_add(duration));
            pass_id = pass_id.saturating_add(1);
            phase(&events, &task_id, report, pass_id, "local_diagnosis");
            let set = report.volumes.clone();
            let failed_files = if report.password_status == PasswordStatus::Indeterminate
                && password_was_required
            {
                Vec::new()
            } else {
                report.damaged_files.clone()
            };
            let local_control = control.clone();
            let permit = diagnostic_admission(&storage, &io_control, control.deadline).await;
            let local = match permit {
                Ok(Some(_permit)) => Some(
                    tokio::task::spawn_blocking(move || {
                        diagnostic::inspect(&set, &failed_files, &local_control, pass_id)
                    })
                    .await,
                ),
                _ => None,
            };
            match local {
                Some(Ok(local)) => {
                    report.evidence.extend(local.evidence);
                    report.checked_scopes.extend(local.checked_scopes);
                    report.missing_volumes.extend(local.missing);
                    report.unreadable_volumes.extend(local.unreadable);
                    report.stop_reasons.extend(local.stop_reasons);
                    if local.encrypted == Some(false) && !password_was_required {
                        report.password_status = PasswordStatus::NotNeeded;
                    }
                }
                Some(Err(error)) => report
                    .stop_reasons
                    .push(format!("local diagnostic worker failed: {error}")),
                None => {}
            }
            reduce(report);
            let previous = report.passes.last().map(|pass| pass.diagnostics.clone());
            // No second full read when credentials are unresolved, input is
            // ambiguous, or an added reader cannot reach the entrypoint.
            if !password_was_required
                && control.check().is_ok()
                && report.entrypoint.is_file()
                && !report.volumes.ambiguous
            {
                if let Some(previous) = previous {
                    pass_id = pass_id.saturating_add(1);
                    phase(&events, &task_id, report, pass_id, "diagnostic_backend");
                    let test_request = backend_request(report, &request.encoding, chosen.as_ref());
                    let diagnostic_context = backend.begin_task_with_cancellation(
                        task_id.clone(),
                        Arc::new(events.clone()),
                        context.cancellation_token().child_token(),
                    );
                    let diagnostic_context = match explicit {
                        Some(group) => Arc::new(
                            diagnostic_context
                                .as_ref()
                                .clone()
                                .with_archive_input(group.input()),
                        ),
                        None => diagnostic_context,
                    };
                    let result = match diagnostic_admission(&storage, &io_control, control.deadline)
                        .await
                    {
                        Ok(Some(_permit)) => {
                            let mut future = std::pin::pin!(backend.diagnose_test_with_context(
                                test_request,
                                &previous,
                                diagnostic_context.clone()
                            ));
                            tokio::select! {
                                result = &mut future => result,
                                _ = deadline(control.deadline) => {
                                    diagnostic_context.cancel();
                                    let _ = future.await;
                                    report.stop_reasons.push("diagnostic timeout reached before backend completion".into());
                                    Ok(None)
                                }
                            }
                        }
                        Ok(None) => Ok(None),
                        Err(error) => Err(error),
                    };
                    match result {
                        Ok(Some(result))=>{
                            if result.ok && report.passes.iter().any(|p|!p.ok) {report.stop_reasons.push("backend results disagree; earlier integrity evidence retained".into());}
                            append_pass(report,result,pass_id,"diagnostic");
                        }
                        Ok(None)=>report.stop_reasons.push("no additional backend diagnostic result (unavailable, forced backend, or budget)".into()),
                        Err(SmartZipError::Cancelled)=>{request.control.cancel();report.stop_reasons.push("cancelled during diagnostic backend; previous evidence retained".into());}
                        Err(error)=>report.stop_reasons.push(format!("additional diagnostic backend: {error}")),
                    }
                }
            }
            if control.check().is_err() && !request.control.is_cancelled() {
                report
                    .stop_reasons
                    .push("diagnostic time budget exhausted; unchecked ranges retained".into());
            }
        }
        let changed = report
            .volumes
            .members
            .iter()
            .filter(|m| !m.unchanged())
            .map(|m| PhysicalRange {
                volume: m.path.clone(),
                offset: 0,
                length: m.size,
            })
            .collect::<Vec<_>>();
        if !changed.is_empty() {
            for evidence in &mut report.evidence {
                evidence.strength = EvidenceStrength::Observation;
            }
            report.password_status = PasswordStatus::Indeterminate;
            report.evidence.push(TestEvidence {id:"input-changed".into(),kind:EvidenceKind::InputChanged,strength:EvidenceStrength::Observation,source:"volume-snapshot".into(),pass_id,ranges:changed,reference_ranges:Vec::new(),metadata_trust:MetadataTrust::Unverified,affected_entries:Vec::new(),summary:"volume identity/size/mtime changed during test; cross-phase conclusions invalidated".into()});
            report.stop_reasons.push("input_changed".into());
        }
        reduce(report);
        if report.integrity == Integrity::Intact {
            if let Some(candidate) = verified_candidate {
                match passwords.record_success(&candidate) {
                    Ok(id) => password_id = id,
                    Err(error) => warning(
                        &events,
                        &task_id,
                        format!("password success could not be recorded: {error}"),
                    ),
                }
            }
        }
        if let Some(history) = history {
            record_file(history, &task_id, report, password_id, &request.encoding);
        }
    }
    let intact = files
        .iter()
        .filter(|report| report.integrity == Integrity::Intact)
        .count();
    let exit_code = if request.control.is_cancelled() {
        130
    } else if intact == files.len() {
        0
    } else if intact == 0 {
        1
    } else {
        2
    };
    events.push(TaskEvent {
        task_id: task_id.clone(),
        kind: if exit_code == 0 {
            TaskEventKind::Completed
        } else {
            TaskEventKind::Failed {
                error: format!(
                    "test completed with {intact}/{} intact groups (exit {exit_code})",
                    files.len()
                ),
            }
        },
    });
    if let Some(history) = history {
        for event in events.snapshot() {
            history.record_event(&task_id, &event);
        }
        history.finish(
            &task_id,
            TaskOutcome {
                status: match exit_code {
                    0 => TaskCompletionStatus::Completed,
                    2 => TaskCompletionStatus::Partial,
                    130 => TaskCompletionStatus::Cancelled,
                    _ => TaskCompletionStatus::Failed,
                },
                output_path: None,
            },
        );
    }
    completion.complete();
    Ok(TestWorkflowResult {
        schema_version: 1,
        command: "test".into(),
        task_id,
        files,
        events: events.snapshot(),
        exit_code,
    })
}

fn backend_request(
    report: &TestArchiveReport,
    encoding: &EncodingMode,
    candidate: Option<&PasswordCandidate>,
) -> TestRequest {
    TestRequest {
        archive: report.entrypoint.clone(),
        format: report.volumes.format.clone(),
        password: candidate
            .filter(|c| !c.value.is_empty())
            .map(|c| c.value.clone()),
        encoding: encoding.clone(),
    }
}

fn executed_result(result: Result<TestResult>) -> TestResult {
    match result {
        Ok(result) => result,
        Err(error) => {
            let failure = match &error {
                SmartZipError::Cancelled => TestFailure::Cancelled,
                SmartZipError::PasswordRequired { .. } => TestFailure::PasswordRequired,
                SmartZipError::WrongPassword { .. } => TestFailure::PasswordRejected,
                SmartZipError::PasswordIndeterminate { .. } => TestFailure::PasswordIndeterminate,
                SmartZipError::CorruptedArchive { .. } => TestFailure::Corruption,
                SmartZipError::Io { .. } => TestFailure::Io,
                _ => TestFailure::Unknown,
            };
            TestResult {
                ok: false,
                encrypted: None,
                diagnostics: BackendTestDiagnostics {
                    failure: Some(failure),
                    detail: BackendDiagnosticDetail::Host {
                        message: error.to_string(),
                    },
                    ..BackendTestDiagnostics::default()
                },
            }
        }
    }
}

fn append_pass(report: &mut TestArchiveReport, result: TestResult, pass_id: u32, purpose: &str) {
    for file in &result.diagnostics.damaged_files {
        if !report.damaged_files.contains(file) {
            report.damaged_files.push(file.clone());
        }
    }
    if result.diagnostics.output_truncated() {
        report
            .stop_reasons
            .push("backend output budget reached; some text diagnostics were discarded".into());
    }
    if result.ok {
        report.checked_scopes.push(CheckedScope {
            source: result.diagnostics.adapter_id.clone(),
            pass_id,
            description: "complete backend integrity test".into(),
            ranges: report
                .volumes
                .members
                .iter()
                .map(|m| PhysicalRange {
                    volume: m.path.clone(),
                    offset: 0,
                    length: m.size,
                })
                .collect(),
            passed: true,
        });
    }
    report.passes.push(TestPass {
        pass_id,
        purpose: purpose.into(),
        ok: result.ok,
        diagnostics: result.diagnostics,
    });
}

fn phase(
    events: &EventSink,
    task_id: &TaskId,
    report: &TestArchiveReport,
    pass_id: u32,
    phase: &str,
) {
    events.push(TaskEvent {
        task_id: task_id.clone(),
        kind: TaskEventKind::TestPhase {
            path: report.entrypoint.clone(),
            pass_id,
            phase: phase.into(),
        },
    });
}
fn warning(events: &EventSink, task_id: &TaskId, message: String) {
    events.push(TaskEvent {
        task_id: task_id.clone(),
        kind: TaskEventKind::Warning { message },
    });
}

async fn cancelled(control: &DiagnosticControl) {
    loop {
        if control.is_cancelled() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
async fn diagnostic_admission<'a>(
    storage: &'a IoPlan,
    control: &RootControl,
    limit: Option<Instant>,
) -> Result<Option<impl Drop + 'a>> {
    tokio::select! {
        biased;
        _ = deadline(limit) => Ok(None),
        permit = storage.acquire(control) => permit.map(Some),
    }
}

async fn deadline(limit: Option<Instant>) {
    if let Some(limit) = limit {
        tokio::time::sleep_until(tokio::time::Instant::from_std(limit)).await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn record_file(
    history: &dyn TaskHistoryRecorder,
    task_id: &TaskId,
    report: &TestArchiveReport,
    password_id: Option<i64>,
    encoding: &EncodingMode,
) {
    let serialized = serde_json::to_string(report).ok();
    let confirmed = serde_json::to_string(
        &report
            .confirmed_volumes
            .iter()
            .map(|v| &v.path)
            .collect::<Vec<_>>(),
    )
    .ok();
    history.record_file_extraction(
        task_id,
        FileExtractionRow::tested(
            report,
            password_id,
            encoding,
            confirmed.as_deref(),
            serialized.as_deref(),
        ),
    );
}
