//! Task history recording for extraction workflows (v3, file-grain).
//!
//! The engine emits [`TaskEvent`]s throughout its lifecycle. When a
//! [`TaskHistoryRecorder`] is threaded into the workflow, those events are
//! persisted to the `tasks` and `task_events` tables, and every extraction
//! *action* (one per input, nested archive, carved embedded archive, or
//! skip) is logged to `file_extractions`, the sole source for completed-file reuse.
//! `known_files` caches only password and confirmed-encoding hints.
//!
//! **Best-effort semantics.** History writes never fail extraction. When a
//! repo call errors, the engine surfaces a `TaskEventKind::Warning` and keeps
//! going; the archive itself still extracts.
//!
//! The trait is deliberately not `Send + Sync`. The default
//! [`DbTaskHistoryRecorder`] holds `&rusqlite::Connection`, and rusqlite's
//! `Connection` is `!Sync`, so binding `Send + Sync` here would force every
//! implementation into a mutex. Callers that need to hand the recorder to
//! another thread can wrap their own implementation in whatever
//! synchronization primitive they prefer.

use smartzip_core::EncodingMode;
use smartzip_core::{TaskEvent, TaskEventKind, TaskId};
use smartzip_db::{
    file_extractions::{FileExtractionRepository, NewFileExtraction},
    known_files::KnownFileRepository,
    password::PasswordRepository,
    task::{NewTask, TaskFinish, TaskRepository, TaskStatus},
    task_event::{NewTaskEvent, TaskEventLevel, TaskEventRepository},
    timestamp::now_utc_iso8601,
};
use std::path::Path;

/// Terminal status reported to [`TaskHistoryRecorder::finish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskCompletionStatus {
    Completed,
    Partial,
    Failed,
    Cancelled,
    PendingDecision,
}

impl TaskCompletionStatus {
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Completed => 0,
            Self::Partial => 2,
            Self::Failed => 1,
            Self::Cancelled => 130,
            Self::PendingDecision => 3,
        }
    }
    pub fn from_counts(succeeded: usize, failed: usize, cancelled: bool) -> Self {
        if cancelled {
            Self::Cancelled
        } else if failed == 0 {
            Self::Completed
        } else if succeeded == 0 {
            Self::Failed
        } else {
            Self::Partial
        }
    }

    fn to_status(self) -> TaskStatus {
        match self {
            Self::Completed => TaskStatus::Completed,
            Self::Partial => TaskStatus::Partial,
            Self::Failed => TaskStatus::Failed,
            Self::Cancelled => TaskStatus::Cancelled,
            Self::PendingDecision => TaskStatus::PendingDecision,
        }
    }
}

/// Aggregates handed to [`TaskHistoryRecorder::finish`] on task completion.
///
/// In the v3 file-grain model the per-file detail lives in `file_extractions`,
/// so the parent `tasks` row only carries the denormalized terminal status and
/// the operation-level output root.
#[derive(Debug, Clone)]
pub struct TaskOutcome<'a> {
    pub status: TaskCompletionStatus,
    pub output_path: Option<&'a Path>,
}

/// One logged extraction action, passed to
/// [`TaskHistoryRecorder::record_file_extraction`].
///
/// Paths are borrowed and stringified by the recorder. `sample_hash` / `size`
/// are `None` when the content couldn't be sampled (e.g. an unknown-length
/// carve); such rows never participate in dedup.
#[derive(Debug, Clone)]
pub struct FileExtractionRow<'a> {
    pub input_path: &'a Path,
    pub sample_hash: Option<&'a str>,
    pub file_size: Option<i64>,
    pub offset: Option<i64>,
    pub output_path: Option<&'a Path>,
    pub has_password: bool,
    pub password_id: Option<i64>,
    pub status: &'a str,
    pub reason: Option<&'a str>,
    pub encoding: Option<&'a str>,
    pub encoding_corrected: bool,
    pub damaged_volumes_json: Option<&'a str>,
    pub test_report_json: Option<&'a str>,
    pub details_json: Option<&'a str>,
}

impl<'a> FileExtractionRow<'a> {
    pub(crate) fn tested(
        report: &'a smartzip_archive::integrity::TestArchiveReport,
        password_id: Option<i64>,
        encoding: &'a EncodingMode,
        confirmed: Option<&'a str>,
        serialized: Option<&'a str>,
    ) -> Self {
        use smartzip_archive::integrity::{Integrity, PasswordStatus};
        let (status, reason) = match report.integrity {
            Integrity::Intact => ("intact", None),
            Integrity::Corrupt => ("corrupt", Some("integrity_failed")),
            Integrity::Incomplete => ("partial", Some("incomplete")),
            Integrity::Unknown if report.password_status == PasswordStatus::Required => {
                ("skipped", Some("password_required"))
            }
            Integrity::Unknown => ("failed", Some("unknown")),
        };
        Self {
            input_path: Path::new(&report.entrypoint),
            sample_hash: None,
            file_size: report
                .volumes
                .byte_len()
                .and_then(|n| i64::try_from(n).ok()),
            offset: None,
            output_path: None,
            has_password: report.password_status == PasswordStatus::Verified,
            password_id,
            status,
            reason,
            encoding: match encoding {
                EncodingMode::Auto => None,
                EncodingMode::Override(name) => Some(name),
            },
            encoding_corrected: false,
            damaged_volumes_json: confirmed,
            test_report_json: serialized,
            details_json: None,
        }
    }

    fn action(
        input_path: &'a Path,
        offset: Option<u64>,
        status: &'static str,
        reason: Option<&'a str>,
    ) -> Self {
        Self {
            input_path,
            sample_hash: None,
            file_size: None,
            offset: offset.map(|n| n as i64),
            output_path: None,
            has_password: false,
            password_id: None,
            status,
            reason,
            encoding: None,
            encoding_corrected: false,
            damaged_volumes_json: None,
            test_report_json: None,
            details_json: None,
        }
    }

    pub(crate) fn detected(input_path: &'a Path, offset: Option<u64>) -> Self {
        Self::action(input_path, offset, "detected", None)
    }
}

/// Reuse hints returned by [`TaskHistoryRecorder::lookup_known_file`].
#[derive(Debug, Clone, Default)]
pub struct KnownFileHit {
    pub password_id: Option<i64>,
    pub password_ids: Vec<i64>,
    pub confirmed_encoding: Option<String>,
}

/// Arguments for [`TaskHistoryRecorder::upsert_known_file_extract`], recorded
/// after a successful extraction.
#[derive(Debug, Clone)]
pub struct KnownFileUpsert<'a> {
    pub sample_hash: &'a str,
    pub size: i64,
    pub password_id: Option<i64>,
    pub confirmed_encoding: Option<&'a str>,
}

/// A user-confirmed encoding for an exact known file.
#[derive(Debug, Clone)]
pub struct KnownFileEncodingUpsert<'a> {
    pub sample_hash: &'a str,
    pub size: i64,
    pub encoding: &'a str,
}

/// Recording hook the engine calls when a task history sink is attached.
///
/// All methods are called synchronously from the engine's async loop; they
/// should return quickly and swallow storage errors internally.
pub trait TaskHistoryRecorder {
    fn previous_success(
        &self,
        _hash: &str,
        _size: i64,
    ) -> Option<(String, Option<std::path::PathBuf>)> {
        None
    }
    fn record_archive_success(
        &self,
        _hash: &str,
        _size: i64,
        _output: Option<&Path>,
        _passwords: &[i64],
    ) {
    }

    /// Register a new task. `kind` is one of the CLI/engine operation names
    /// (`extract`, `detect`, `list`, `test`, ...). `output_path` is only
    /// meaningful for operations that materialize files.
    fn start_task(&self, task_id: &TaskId, kind: &str, output_path: Option<&Path>);

    /// Register a new extract task. Called once at the top of extraction.
    fn start_extract(&self, task_id: &TaskId, output_path: Option<&Path>) {
        self.start_task(task_id, "extract", output_path)
    }

    /// Register a new detect task. Called once at the top of `detect()`.
    fn start_detect(&self, task_id: &TaskId, path: &Path) {
        let _ = path;
        self.start_task(task_id, "detect", None)
    }

    /// Persist a warning or error in the task diagnostic summary.
    fn record_event(&self, task_id: &TaskId, event: &TaskEvent);

    /// Append one row to `file_extractions` (one extraction action).
    fn record_file_extraction(&self, task_id: &TaskId, row: FileExtractionRow<'_>);

    /// Look up the `known_files` reuse entry for a physical file.
    ///
    /// Returns `None` when the file was never seen. Defaults to `None` so
    /// custom recorders that don't back a `known_files` table need not
    /// implement it.
    fn lookup_known_file(&self, _sample_hash: &str, _size: i64) -> Option<KnownFileHit> {
        None
    }

    /// Remember password hints in `known_files`; completion lives in history.
    /// Defaults to a no-op.
    fn upsert_known_file_extract(&self, _upsert: KnownFileUpsert<'_>) {}

    /// Persist a command-line/user-confirmed encoding for future reuse.
    fn upsert_known_file_confirmed_encoding(&self, _upsert: KnownFileEncodingUpsert<'_>) {}

    /// Update the `tasks` row with terminal status and output root.
    fn finish(&self, task_id: &TaskId, outcome: TaskOutcome<'_>);
}

/// Recorder that writes to a SQLite [`smartzip_db::SmartZipDb`].
///
/// The connection is borrowed for the lifetime of the recorder; it's the
/// caller's job to keep the [`smartzip_db::SmartZipDb`] alive across the
/// extract call. Repo errors turn into `stderr` warnings — they never
/// propagate.
pub struct DbTaskHistoryRecorder<'a> {
    conn: &'a rusqlite::Connection,
    writable: bool,
}

impl<'a> DbTaskHistoryRecorder<'a> {
    pub fn new(conn: &'a rusqlite::Connection) -> Self {
        Self {
            conn,
            writable: true,
        }
    }

    pub fn with_writes(mut self, writable: bool) -> Self {
        self.writable = writable;
        self
    }

    fn task_repo(&self) -> TaskRepository<'a> {
        TaskRepository::new(self.conn)
    }

    fn event_repo(&self) -> TaskEventRepository<'a> {
        TaskEventRepository::new(self.conn)
    }

    fn file_repo(&self) -> FileExtractionRepository<'a> {
        FileExtractionRepository::new(self.conn)
    }

    fn known_file_store(&self) -> DbKnownFileStore<'a> {
        DbKnownFileStore {
            connection: self.conn,
            writable: self.writable,
            password_hint: true,
            encoding_hint: true,
        }
    }

    /// Expose the underlying [`PasswordRepository`] so callers can share the
    /// same connection for password statistics.
    pub fn passwords(&self) -> PasswordRepository<'a> {
        PasswordRepository::new(self.conn)
    }

    fn warn(context: &str, error: impl std::fmt::Display) {
        eprintln!("history warning: {context}: {error}");
    }
}

impl<'a> TaskHistoryRecorder for DbTaskHistoryRecorder<'a> {
    fn previous_success(
        &self,
        hash: &str,
        size: i64,
    ) -> Option<(String, Option<std::path::PathBuf>)> {
        KnownFileRepository::new(self.conn)
            .previous_success(hash, size)
            .unwrap_or_else(|error| {
                DbTaskHistoryRecorder::warn("archive history lookup", error);
                None
            })
    }

    fn record_archive_success(
        &self,
        hash: &str,
        size: i64,
        output: Option<&Path>,
        passwords: &[i64],
    ) {
        if self.writable {
            if let Err(error) =
                KnownFileRepository::new(self.conn).record_success(hash, size, output, passwords)
            {
                DbTaskHistoryRecorder::warn("archive history update", error);
            }
        }
    }

    fn start_task(&self, task_id: &TaskId, kind: &str, output_path: Option<&Path>) {
        if !self.writable {
            return;
        }
        let output = output_path.map(|p| p.to_string_lossy().into_owned());
        let started_at = now_utc_iso8601();
        if let Err(error) = self.task_repo().insert(NewTask {
            id: task_id.as_str(),
            kind,
            output_path: output.as_deref(),
            started_at: &started_at,
        }) {
            Self::warn("task insert", error);
        }
    }

    fn record_event(&self, task_id: &TaskId, event: &TaskEvent) {
        if !self.writable
            || !matches!(
                event.kind,
                TaskEventKind::Warning { .. } | TaskEventKind::Failed { .. }
            )
        {
            return;
        }
        let (level, event_type, message, data_json) = describe_event(&event.kind);
        let created_at = now_utc_iso8601();
        if let Err(error) = self.event_repo().insert(NewTaskEvent {
            task_id: task_id.as_str(),
            level,
            event_type: &event_type,
            message: &message,
            data_json: data_json.as_deref(),
            created_at: &created_at,
        }) {
            Self::warn("event insert", error);
        }
    }

    fn record_file_extraction(&self, task_id: &TaskId, row: FileExtractionRow<'_>) {
        if !self.writable {
            return;
        }
        let input = row.input_path.to_string_lossy().into_owned();
        let output = row.output_path.map(|p| p.to_string_lossy().into_owned());
        let created_at = now_utc_iso8601();
        if let Err(error) = self.file_repo().insert(NewFileExtraction {
            task_id: task_id.as_str(),
            input_path: &input,
            sample_hash: row.sample_hash,
            file_size: row.file_size,
            offset: row.offset,
            output_path: output.as_deref(),
            has_password: row.has_password,
            password_id: row.password_id,
            status: row.status,
            reason: row.reason,
            encoding: row.encoding,
            encoding_corrected: row.encoding_corrected,
            damaged_volumes_json: row.damaged_volumes_json,
            test_report_json: row.test_report_json,
            details_json: row.details_json,
            created_at: &created_at,
        }) {
            Self::warn("file_extraction insert", error);
        }
    }

    fn lookup_known_file(&self, hash: &str, size: i64) -> Option<KnownFileHit> {
        self.known_file_store().lookup(hash, size)
    }
    fn upsert_known_file_extract(&self, upsert: KnownFileUpsert<'_>) {
        self.known_file_store().remember_extract(upsert);
    }
    fn upsert_known_file_confirmed_encoding(&self, upsert: KnownFileEncodingUpsert<'_>) {
        self.known_file_store().remember_encoding(upsert);
    }

    fn finish(&self, task_id: &TaskId, outcome: TaskOutcome<'_>) {
        if !self.writable {
            return;
        }
        let finished_at = now_utc_iso8601();
        let output = outcome
            .output_path
            .map(|p| p.to_string_lossy().into_owned());
        let finish = TaskFinish {
            status: Some(outcome.status.to_status()),
            finished_at: Some(&finished_at),
            output_path: output.as_deref(),
        };
        if let Err(error) = self.task_repo().finish(task_id.as_str(), finish) {
            Self::warn("task finish", error);
        }
    }
}

/// Only warnings and errors are durable diagnostics.
fn describe_event(kind: &TaskEventKind) -> (TaskEventLevel, String, String, Option<String>) {
    let (level, name, message) = match kind {
        TaskEventKind::Warning { message } => (TaskEventLevel::Warn, "Warning", message.clone()),
        TaskEventKind::Failed { error } => (TaskEventLevel::Error, "Failed", error.to_string()),
        _ => unreachable!("only diagnostics are persisted"),
    };
    (
        level,
        name.into(),
        message,
        serde_json::to_string(kind).ok(),
    )
}

/// Ensure every started task gets a terminal history row even on an early `?`.
pub(crate) struct CompletionGuard<'a> {
    recorder: Option<&'a dyn TaskHistoryRecorder>,
    task_id: TaskId,
    events: crate::events::EventSink,
    cancellation: tokio_util::sync::CancellationToken,
    finished: bool,
}
impl<'a> CompletionGuard<'a> {
    pub(crate) fn new(
        recorder: Option<&'a dyn TaskHistoryRecorder>,
        task_id: TaskId,
        events: crate::events::EventSink,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> Self {
        Self {
            recorder,
            task_id,
            events,
            cancellation,
            finished: false,
        }
    }
    pub(crate) fn complete(&mut self) {
        self.finished = true;
    }
}
impl Drop for CompletionGuard<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let status = if self.cancellation.is_cancelled() {
            TaskCompletionStatus::Cancelled
        } else {
            TaskCompletionStatus::Failed
        };
        self.events.push(TaskEvent {
            task_id: self.task_id.clone(),
            kind: TaskEventKind::Finished {
                status: format!("{status:?}").to_ascii_lowercase(),
            },
        });
        if let Some(recorder) = self.recorder {
            for event in self.events.snapshot() {
                recorder.record_event(&self.task_id, &event);
            }
            recorder.finish(
                &self.task_id,
                TaskOutcome {
                    status,
                    output_path: None,
                },
            );
        }
    }
}

/// Independent known-file storage for configuration-driven tasks.
/// It neither creates task history nor controls whether history is enabled.
pub trait KnownFileStore {
    fn previous_success(
        &self,
        hash: &str,
        size: i64,
    ) -> Option<(String, Option<std::path::PathBuf>)>;
    fn record_archive_success(
        &self,
        hash: &str,
        size: i64,
        output: Option<&Path>,
        passwords: &[i64],
    );

    fn lookup(&self, hash: &str, size: i64) -> Option<KnownFileHit>;
    fn remember_extract(&self, upsert: KnownFileUpsert<'_>);
    fn remember_encoding(&self, upsert: KnownFileEncodingUpsert<'_>);
}

pub struct DbKnownFileStore<'a> {
    pub connection: &'a rusqlite::Connection,
    pub writable: bool,
    pub password_hint: bool,
    pub encoding_hint: bool,
}
impl KnownFileStore for DbKnownFileStore<'_> {
    fn previous_success(
        &self,
        hash: &str,
        size: i64,
    ) -> Option<(String, Option<std::path::PathBuf>)> {
        KnownFileRepository::new(self.connection)
            .previous_success(hash, size)
            .unwrap_or_else(|error| {
                DbTaskHistoryRecorder::warn("archive history lookup", error);
                None
            })
    }

    fn record_archive_success(
        &self,
        hash: &str,
        size: i64,
        output: Option<&Path>,
        passwords: &[i64],
    ) {
        if self.writable {
            if let Err(error) = KnownFileRepository::new(self.connection)
                .record_success(hash, size, output, passwords)
            {
                DbTaskHistoryRecorder::warn("archive history update", error);
            }
        }
    }

    fn lookup(&self, sample_hash: &str, size: i64) -> Option<KnownFileHit> {
        match KnownFileRepository::new(self.connection).find(sample_hash, size) {
            Ok(Some(known)) => Some(KnownFileHit {
                password_id: if self.password_hint {
                    known.password_id
                } else {
                    None
                },
                password_ids: if self.password_hint {
                    KnownFileRepository::new(self.connection)
                        .password_ids(sample_hash, size)
                        .unwrap_or_default()
                } else {
                    vec![]
                },
                confirmed_encoding: if self.encoding_hint {
                    known.confirmed_encoding
                } else {
                    None
                },
            }),
            Ok(None) => None,
            Err(error) => {
                DbTaskHistoryRecorder::warn("known_file lookup", error);
                None
            }
        }
    }

    fn remember_extract(&self, upsert: KnownFileUpsert<'_>) {
        if !self.writable {
            return;
        }
        if let Err(error) = KnownFileRepository::new(self.connection).upsert_hints(
            upsert.sample_hash,
            upsert.size,
            upsert.password_id,
            upsert.confirmed_encoding,
        ) {
            DbTaskHistoryRecorder::warn("known_file upsert", error);
        }
    }

    fn remember_encoding(&self, upsert: KnownFileEncodingUpsert<'_>) {
        if !self.writable {
            return;
        }
        if let Err(error) = KnownFileRepository::new(self.connection).upsert_hints(
            upsert.sample_hash,
            upsert.size,
            None,
            Some(upsert.encoding),
        ) {
            DbTaskHistoryRecorder::warn("known_file confirmed encoding upsert", error);
        }
    }
}

/// Provides independently selected history and known-file stores to workflows.
/// Disabling history writes does not disable reuse.
pub struct RunStores<'a> {
    pub history: Option<&'a dyn TaskHistoryRecorder>,
    pub known_files: Option<&'a dyn KnownFileStore>,
}
impl TaskHistoryRecorder for RunStores<'_> {
    fn previous_success(
        &self,
        hash: &str,
        size: i64,
    ) -> Option<(String, Option<std::path::PathBuf>)> {
        self.known_files?.previous_success(hash, size)
    }
    fn record_archive_success(
        &self,
        hash: &str,
        size: i64,
        output: Option<&Path>,
        passwords: &[i64],
    ) {
        if let Some(store) = self.known_files {
            store.record_archive_success(hash, size, output, passwords);
        }
    }

    fn start_task(&self, id: &TaskId, kind: &str, output: Option<&Path>) {
        if let Some(s) = self.history {
            s.start_task(id, kind, output);
        }
    }
    fn record_event(&self, id: &TaskId, event: &TaskEvent) {
        if let Some(s) = self.history {
            s.record_event(id, event);
        }
    }
    fn record_file_extraction(&self, id: &TaskId, row: FileExtractionRow<'_>) {
        if let Some(s) = self.history {
            s.record_file_extraction(id, row);
        }
    }
    fn finish(&self, id: &TaskId, outcome: TaskOutcome<'_>) {
        if let Some(s) = self.history {
            s.finish(id, outcome);
        }
    }
    fn lookup_known_file(&self, hash: &str, size: i64) -> Option<KnownFileHit> {
        self.known_files.and_then(|s| s.lookup(hash, size))
    }
    fn upsert_known_file_extract(&self, upsert: KnownFileUpsert<'_>) {
        if let Some(s) = self.known_files {
            s.remember_extract(upsert);
        }
    }
    fn upsert_known_file_confirmed_encoding(&self, upsert: KnownFileEncodingUpsert<'_>) {
        if let Some(s) = self.known_files {
            s.remember_encoding(upsert);
        }
    }
}
