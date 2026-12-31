//! Native archive execution. One worker owns one open session; the parent owns output.
mod output;
use crate::{
    backend::ArchiveAdapter,
    member::*,
    types::*,
    worker::{self, Event, Frame, Operation},
};
use async_trait::async_trait;
pub(crate) use output::has_indexed_payload;
pub use output::{finish_file, link_target, relative_link_target};
use output::{ControlledOutput, Target};
use process_wrap::tokio::{CommandWrap, KillOnDrop};
use smartzip_core::{
    AdapterCapabilities, ArchiveFormat, EncodingMode, Result, SmartZipError, TaskExecutionContext,
};
use smartzip_sevenzip::{Entry, RunReport, RuntimeInfo};
use std::{
    borrow::Cow,
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};

#[derive(Debug, Clone, Default)]
pub struct SevenZipLocator {
    bundled: Option<PathBuf>,
}
impl SevenZipLocator {
    pub fn bundled(path: PathBuf) -> Self {
        Self {
            bundled: Some(path),
        }
    }
    pub fn locate(&self) -> Option<PathBuf> {
        self.locate_all().into_iter().next()
    }
    pub fn locate_all(&self) -> Vec<PathBuf> {
        if let Some(path) = &self.bundled {
            return vec![absolute(path)];
        }
        if let Some(path) = std::env::var_os("SMARTZIP_7Z_LIBRARY") {
            return vec![absolute(Path::new(&path))];
        }
        let mut paths = Vec::new();
        let filename = if cfg!(windows) {
            "7z.dll"
        } else if cfg!(target_os = "macos") {
            "7z.dylib"
        } else {
            "7z.so"
        };
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                for base in [
                    dir.to_path_buf(),
                    dir.join("lib"),
                    dir.join("../lib/smartzip"),
                ] {
                    paths.push(base.join(filename));
                }
            }
        }
        paths
            .into_iter()
            .filter(|p| p.is_file())
            .map(|p| absolute(&p))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}
fn absolute(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.into()))
}
#[derive(Debug, Clone)]
pub struct SevenZipBackend {
    id: String,
    library: PathBuf,
    info: std::result::Result<RuntimeInfo, String>,
    idle: Arc<Mutex<Vec<NativeWorker>>>,
    pub(crate) counters: Arc<crate::session::Counters>,
    pub(crate) quarantine: std::collections::HashSet<u32>,
}
impl SevenZipBackend {
    pub fn new(path: PathBuf) -> Self {
        let library = absolute(&path);
        let info = smartzip_sevenzip::Library::load(&library)
            .map(|l| l.info().clone())
            .map_err(|e| e.to_string());
        Self {
            id: format!("sevenzip:{}", library.display()),
            library,
            info,
            idle: Arc::default(),
            counters: Arc::default(),
            quarantine: Default::default(),
        }
    }
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }
    pub fn locate(locator: &SevenZipLocator) -> Result<Self> {
        locator
            .locate()
            .map(Self::new)
            .ok_or_else(|| SmartZipError::BackendUnavailable {
                backend:
                    "7-Zip native library; set SMARTZIP_7Z_LIBRARY or install the bundled library"
                        .into(),
            })
    }
    pub fn library(&self) -> &Path {
        &self.library
    }
    pub fn runtime_info(&self) -> std::result::Result<&RuntimeInfo, &str> {
        self.info.as_ref().map_err(String::as_str)
    }
    /// Move the matching idle handler, never siblings or an unrelated job,
    /// into a pool owned by one catalog. The caller may outlive the router.
    pub(crate) fn isolate(&self, task: Option<(&smartzip_core::TaskId, &str)>) -> Self {
        let mut isolated = self.clone();
        let mut pool = self.idle.lock().unwrap();
        let idle = task.and_then(|(id, source)| {
            let pos = pool
                .iter()
                .position(|w| &w.task == id && w.catalog.as_deref() == Some(source))?;
            Some(pool.swap_remove(pos))
        });
        isolated.idle = Arc::new(Mutex::new(idle.into_iter().collect()));
        if task.is_none() {
            isolated.counters = Arc::default();
        }
        isolated
    }

    pub(crate) fn name_catalog(
        &self,
        task: &smartzip_core::TaskId,
        id: &str,
    ) -> Option<Arc<crate::zip_names::NameCatalog>> {
        self.idle
            .lock()
            .unwrap()
            .iter()
            .find(|worker| &worker.task == task && worker.catalog.as_deref() == Some(id))
            .and_then(|worker| worker.names.clone())
    }

    pub(crate) fn release_idle(&self) {
        self.idle.lock().unwrap().clear();
    }

    pub(crate) async fn read_scoped(
        &self,
        archive: PathBuf,
        entry: EntryRef,
        password: Option<&str>,
        extent: ReadExtent,
        context: Arc<TaskExecutionContext>,
    ) -> Result<MemberReadResult> {
        let executed = self
            .execute(
                &archive,
                None,
                password,
                &EncodingMode::Auto,
                Operation::Read {
                    indices: vec![entry.index],
                },
                context,
                Target::Read { entry, extent },
            )
            .await?;
        Ok(MemberReadResult {
            bytes: executed.bytes,
            complete: !executed.prefix_satisfied,
        })
    }

    pub(crate) async fn read_batch(
        &self,
        archive: &Path,
        entries: Vec<EntryRef>,
        password: Option<&str>,
        limit: usize,
        context: Arc<TaskExecutionContext>,
    ) -> Result<std::collections::BTreeMap<u32, Vec<u8>>> {
        let indices = entries.iter().map(|e| e.index).collect();
        Ok(self
            .execute(
                archive,
                None,
                password,
                &EncodingMode::Auto,
                Operation::Read { indices },
                context,
                Target::Batch { entries, limit },
            )
            .await?
            .batch)
    }

    pub(crate) async fn verify_selection(
        &self,
        archive: &Path,
        indices: Vec<u32>,
        password: Option<&str>,
        context: Arc<TaskExecutionContext>,
    ) -> Result<crate::session::SelectionVerification> {
        let result = self
            .execute(
                archive,
                None,
                password,
                &EncodingMode::Auto,
                Operation::Verify {
                    indices: Some(indices),
                },
                context,
                Target::Inspect(None),
            )
            .await?;
        if let Some(error) = result.open_error {
            return Err(map_native_error(&self.id, archive, password, error));
        }
        let checked = result
            .verification
            .ok_or_else(|| self.protocol("missing verification"))?;
        let report = result
            .report
            .ok_or_else(|| self.protocol("missing report"))?;
        let verdict = check_report(
            &self.id,
            archive,
            password,
            &report,
            checked.complete,
            checked.encrypted,
            |index| {
                checked
                    .failures
                    .iter()
                    .find(|e| e.index == index)
                    .and_then(|e| e.encrypted)
            },
        );
        Ok(crate::session::SelectionVerification {
            verdict,
            items: report
                .items
                .into_iter()
                .map(|i| (i.index, i.result))
                .collect(),
        })
    }

    fn protocol(&self, detail: impl Into<String>) -> SmartZipError {
        SmartZipError::BackendProtocolError {
            backend: self.id.clone(),
            detail: detail.into(),
        }
    }
    async fn execute(
        &self,
        path: &Path,
        format: Option<&ArchiveFormat>,
        password: Option<&str>,
        encoding: &EncodingMode,
        operation: Operation,
        context: Arc<TaskExecutionContext>,
        target: Target,
    ) -> Result<Executed> {
        if context.is_cancelled() {
            return Err(SmartZipError::Cancelled);
        }
        if let Err(error) = &self.info {
            return Err(SmartZipError::BackendUnavailable {
                backend: format!("{}: {error}", self.id),
            });
        }
        let input = crate::source::resolve_input(path, context.archive_input())
            .map_err(|e| SmartZipError::io(Some(path.into()), e))?;
        let catalog_id = crate::source::catalog_id(&input, &self.library)
            .map_err(|e| SmartZipError::io(Some(path.into()), e))?;
        target.check_catalog(&catalog_id)?;
        let worker = worker_path().ok_or_else(|| SmartZipError::BackendUnavailable {
            backend: "smartzip-archive-worker (build/install smartzip-archive)".into(),
        })?;
        let verify = matches!(&operation, Operation::Verify { .. });
        let browse = matches!(&operation, Operation::Read { .. });
        let list = matches!(&operation, Operation::List);
        let decode = browse || matches!(&operation, Operation::Decode { .. });
        let indexed = matches!(
            &operation,
            Operation::Decode {
                report_members: true,
                ..
            }
        );
        let cooperative = indexed || (verify && context.pause().is_some());
        let budget = context.output_budget();
        let root = match &target {
            Target::Extract {
                root,
                indexed: true,
                ..
            } if budget.is_none() => Some(root.clone()),
            _ => None,
        };
        let direct = root.is_some();
        let request = worker::Request {
            library: self.library.as_path().into(),
            catalog_id: catalog_id.clone(),
            header_password: context.header_password().map(str::to_owned),
            paused: context.pause().is_some_and(|p| *p.borrow()),
            input: (&input).into(),
            name: crate::source::logical_name(&input),
            format: format.map(|f| f.as_str().to_owned()),
            password: password.map(str::to_owned),
            operation,
            sync_output: context.sync_output(),
            inline_small: direct && context.verified_bytes().is_some(),
            direct_output: root.as_deref().map(Into::into),
            signature_patterns: if direct {
                context.signature_patterns().map(|p| p.to_vec())
            } else {
                None
            },
        };
        let pooled = {
            let mut pool = self.idle.lock().unwrap();
            // Tokio pipes are registered with their original I/O driver.
            let runtime = tokio::runtime::Handle::current().id();
            pool.retain(|worker| worker.runtime == runtime && &worker.task == context.task_id());
            let index = pool
                .iter()
                .position(|worker| worker.catalog.as_deref() == Some(catalog_id.as_str()));
            index.map(|i| pool.swap_remove(i)).or_else(|| pool.pop())
        };
        let mut active = match pooled {
            Some(worker) => worker,
            None => {
                self.counters.spawned();
                // Linux delivers PDEATHSIG when the spawning *thread* exits.
                // A host may hand a live catalog from a short-lived block_on
                // caller to another thread on the same persistent I/O runtime.
                #[cfg(target_os = "linux")]
                {
                    let path = worker.clone();
                    let task = context.task_id().clone();
                    tokio::spawn(async move { NativeWorker::spawn(&path, task) })
                        .await
                        .map_err(|e| self.protocol(e.to_string()))??
                }
                #[cfg(not(target_os = "linux"))]
                NativeWorker::spawn(&worker, context.task_id().clone())?
            }
        };
        if active.catalog.as_deref() != Some(catalog_id.as_str()) {
            active.names = None;
        }
        if let Target::Inspect(Some(names)) = &target {
            names.validate(&input)?;
            active.names = Some(names.clone());
        }
        let NativeWorker {
            stdin,
            stdout,
            names,
            ..
        } = &mut active;
        let encoded = serde_json::to_vec(&request).map_err(|e| self.protocol(e.to_string()))?;
        let token = context.cancellation_token();
        let mut header = [worker::REQUEST_V2; 9];
        header[1..].copy_from_slice(&(encoded.len() as u64).to_le_bytes());
        stdin
            .write_all(&header)
            .await
            .map_err(|e| SmartZipError::io(Some(worker.clone()), e))?;
        stdin
            .write_all(&encoded)
            .await
            .map_err(|e| SmartZipError::io(Some(worker.clone()), e))?;
        let operation = async {
            let consume = async {
                let mut result = Executed::default();
                let mut native_entries = Vec::new();
                let mut data = Vec::new();
                let mut output = ControlledOutput::new(target, budget, context.sync_output());
                let mut signature_hits = None;
                let mut member_results = std::collections::BTreeMap::new();
                let mut inline = None;
                let mut possibly_empty = std::collections::HashMap::new();
                let mut encrypted_indices = std::collections::HashSet::new();
                loop {
                    if context.is_cancelled() && !indexed {
                        return Err(SmartZipError::Cancelled);
                    }
                    let frame = read_frame(stdout, &mut data)
                        .await
                        .map_err(|e| self.protocol(format!("worker stream: {e}")))?;
                    match frame {
                        None => {
                            return Err(self.protocol("worker exited before completing request"))
                        }
                        Some(Frame::Event(Event::Opened)) => self.counters.opened(),
                        Some(Frame::Event(Event::Done { read })) => {
                            self.counters.completed(read, decode, verify);
                            break;
                        }
                        Some(Frame::Event(Event::Probe { format, encrypted })) => {
                            result.format = Some(parse_format(&format));
                            result.encrypted = encrypted;
                        }
                        Some(Frame::Event(Event::Catalog {
                            format,
                            item_count,
                            entries,
                            physical,
                            header_password_requested,
                        })) => {
                            let format = parse_format(&format);
                            result.encrypted = entries
                                .iter()
                                .filter_map(|e| e.encrypted)
                                .reduce(|a, b| a || b);
                            let zip = if list || (output.is_extract() && !indexed) {
                                zip_names(&input, &format, encoding, item_count, names)?
                            } else {
                                None
                            };
                            if list {
                                result.header_password_verified =
                                    header_password_requested && password.is_some();
                                result.entries = entries
                                    .into_iter()
                                    .map(|e| listing_entry(e, &catalog_id, zip.as_deref()))
                                    .collect::<Result<_>>()?;
                            } else {
                                output.prepare(&entries, |entry| {
                                    entry_name(entry, zip.as_deref()).map(Cow::into_owned)
                                })?;
                                native_entries = entries;
                            }
                            result.format = Some(format);
                            result.physical = physical;
                        }
                        Some(Frame::Event(Event::Indexed {
                            format,
                            encrypted,
                            encrypted_indices: ids,
                            outputs,
                        })) => {
                            if !indexed || result.format.is_some() {
                                return Err(self.protocol("unexpected indexed catalog"));
                            }
                            result.format = Some(parse_format(&format));
                            result.encrypted = encrypted;
                            encrypted_indices.extend(ids);
                            if direct {
                                possibly_empty.extend(
                                    outputs
                                        .into_iter()
                                        .map(|(i, mode, mtime)| (i, (mode, mtime))),
                                );
                            } else {
                                output.prepare_indexed(outputs);
                            }
                        }
                        Some(Frame::Event(Event::Parked(value))) => context.worker_parked(value),
                        Some(Frame::Event(Event::Progress { completed, total })) => {
                            let progress = if let Some(total) = total.filter(|n| *n != 0) {
                                smartzip_core::TaskProgress::percent(
                                    (completed as f64 / total as f64 * 100.0).min(100.0) as f32,
                                    "decoding",
                                )
                            } else {
                                smartzip_core::TaskProgress::indeterminate("decoding")
                            };
                            context.emit_progress(progress);
                        }
                        Some(Frame::End(index)) => {
                            output.close(index)?;
                        }
                        Some(Frame::Data { index, bytes }) => {
                            self.counters.received(bytes.len());
                            if direct {
                                if !request.inline_small
                                    || inline.replace((index, bytes.to_vec())).is_some()
                                {
                                    return Err(self.protocol("unexpected inline member"));
                                }
                                continue;
                            }
                            if output.write(index, bytes)? {
                                result.prefix_satisfied = true;
                                break;
                            }
                        }
                        Some(Frame::Item { index, result }) => {
                            member_results.insert(index, result);
                            if let Some((buffered, bytes)) = inline.take() {
                                if buffered != index {
                                    return Err(self.protocol("inline member result mismatch"));
                                }
                                if result == 0 {
                                    context.verified_bytes().unwrap()(
                                        index,
                                        bytes,
                                        root.as_ref().unwrap(),
                                    )
                                    .await;
                                }
                                continue;
                            }
                            if result == 0 {
                                if let Some(root) = &root {
                                    if possibly_empty.contains_key(&index)
                                        || context.publishes_members()
                                    {
                                        let path = root.join(index.to_string());
                                        if let Some((mode, mtime)) = possibly_empty.remove(&index) {
                                            match std::fs::OpenOptions::new()
                                                .write(true)
                                                .create_new(true)
                                                .open(&path)
                                            {
                                                Ok(file) => output::finish_file(
                                                    &file,
                                                    mode,
                                                    mtime,
                                                    context.sync_output(),
                                                )
                                                .map_err(|e| {
                                                    SmartZipError::io(Some(path.clone()), e)
                                                })?,
                                                Err(error)
                                                    if error.kind()
                                                        == io::ErrorKind::AlreadyExists => {}
                                                Err(error) => {
                                                    return Err(SmartZipError::io(
                                                        Some(path),
                                                        error,
                                                    ))
                                                }
                                            }
                                        }
                                        context.publish_verified_member(index, &path);
                                    }
                                } else if context.publishes_members() {
                                    output.publish_member(index, &context)?;
                                }
                            }
                        }
                        Some(Frame::Event(Event::Report {
                            report,
                            verification,
                            signature_hits: hits,
                        })) => {
                            result.report = Some(report);
                            result.verification = verification;
                            signature_hits = hits;
                        }
                        Some(Frame::Event(Event::Error(error))) => {
                            result.open_error = Some(error);
                        }
                    }
                }
                if crate::source::catalog_id(&input, &self.library)
                    .map_err(|e| SmartZipError::io(Some(path.into()), e))?
                    != catalog_id
                {
                    return Err(self.protocol("archive source changed during operation"));
                }
                result.bytes = std::mem::take(&mut output.memory);
                result.batch = std::mem::take(&mut output.batch);
                if result.prefix_satisfied {
                    return Ok(result);
                }
                if result.open_error.is_some() && !token.is_cancelled() {
                    return Ok(result);
                }
                if indexed {
                    let mut attempt = MemberAttempt::default();
                    if let Some(report) = &result.report {
                        let complete = matches!(&request.operation,
                            Operation::Decode { indices: Some(indices), .. }
                                if indices.iter().all(|index| member_results.get(index) == Some(&0)))
                            && report.hresult == 0
                            && report.flags.errors.unwrap_or_default() == 0
                            && report.stream_errors.is_empty()
                            && report.extra_results.iter().all(|e| e.result == 0);
                        if let Err(error) = check_report(
                            &self.id,
                            path,
                            password,
                            report,
                            complete,
                            result.encrypted,
                            |index| {
                                result
                                    .encrypted
                                    .is_some()
                                    .then(|| encrypted_indices.contains(&index))
                            },
                        ) {
                            attempt.retry_password = matches!(
                                error,
                                SmartZipError::PasswordRequired { .. }
                                    | SmartZipError::WrongPassword { .. }
                                    | SmartZipError::PasswordIndeterminate { .. }
                            );
                            attempt.retry_password |= report.stream_errors.is_empty()
                                && encrypted_indices.iter().any(|index| {
                                    matches!(member_results.get(index), None | Some(2 | 3 | 9))
                                });
                            attempt.error = Some(crate::types::BackendFailure {
                                category: report
                                    .stream_errors
                                    .first()
                                    .and_then(|e| e.os_code)
                                    .map(|code| {
                                        smartzip_core::io_category(&io::Error::from_raw_os_error(
                                            code,
                                        ))
                                    })
                                    .unwrap_or_else(|| error.category())
                                    .into(),
                                detail: error.to_string(),
                                hresult: report.hresult,
                                stream_errors: report.stream_errors.clone(),
                            });
                        }
                    } else if !token.is_cancelled() {
                        return Err(self.protocol("worker did not return operation report"));
                    }
                    attempt.signature_hits = signature_hits;
                    attempt.verified = if direct {
                        match &request.operation {
                            Operation::Decode {
                                indices: Some(indices),
                                ..
                            } => indices
                                .iter()
                                .copied()
                                .filter(|index| member_results.get(index) == Some(&0))
                                .collect(),
                            _ => member_results
                                .iter()
                                .filter_map(|(&index, &code)| (code == 0).then_some(index))
                                .collect(),
                        }
                    } else {
                        let quarantine = (!attempt.retry_password
                            && !token.is_cancelled()
                            && attempt
                                .error
                                .as_ref()
                                .is_none_or(|e| e.stream_errors.is_empty()))
                        .then_some(&self.quarantine);
                        output.finish_members(
                            &member_results,
                            quarantine,
                            context.publishes_members() && quarantine.is_some(),
                        )?
                    };
                    attempt.failures = member_results
                        .into_iter()
                        .filter(|(_, result)| *result != 0)
                        .collect();
                    result.members = Some(attempt);
                } else if decode {
                    let report = result
                        .report
                        .as_ref()
                        .ok_or_else(|| self.protocol("worker did not return operation report"))?;
                    let complete = worker::successful_indices(report).is_some_and(|passed| {
                        native_entries
                            .iter()
                            .all(|e| e.is_dir || passed.contains(&e.index))
                    });
                    check_report(
                        &self.id,
                        path,
                        password,
                        report,
                        complete,
                        result.encrypted,
                        |index| {
                            native_entries
                                .binary_search_by_key(&index, |e| e.index)
                                .ok()
                                .and_then(|i| native_entries[i].encrypted)
                        },
                    )?;
                    result.manifest = output.finish()?;
                }
                Ok(result)
            };
            let result = consume.await?;
            Ok::<_, SmartZipError>(result)
        };
        let control = async {
            if !cooperative {
                token.cancelled().await;
                return;
            }
            let mut pause = context.pause();
            loop {
                let paused = pause.as_mut().is_some_and(|p| *p.borrow_and_update());
                if stdin
                    .write_all(if paused { b"p" } else { b"r" })
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::select! {
                    _ = token.cancelled() => {
                        let _ = stdin.write_all(b"c").await;
                        break;
                    }
                    _ = async {
                        if let Some(p) = &mut pause {
                            let _ = p.changed().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {}
                }
            }
            token.cancelled().await;
            // A non-cooperative handler must not prevent cancellation indefinitely.
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        };
        let result =
            tokio::select! {biased;value=operation=>value,_=control=>Err(SmartZipError::Cancelled)};
        // Prefix satisfaction and every failure end the native lifetime before returning.
        if result.as_ref().map_or(true, |r| r.prefix_satisfied) {
            let _ = active.child.start_kill();
            let _ = active.child.wait().await;
        } else if !context.is_cancelled() {
            active.catalog = if list || indexed || browse {
                Some(catalog_id)
            } else {
                None
            };
            self.idle.lock().unwrap().push(active);
        } else {
            // ChildStdin shutdown does not close the pipe on every platform.
            drop(active.stdin);
            let _ = active.child.wait().await;
        }
        let mut result = result?;
        if !verify && !token.is_cancelled() {
            if let Some(error) = result.open_error.take() {
                return Err(map_native_error(&self.id, path, password, error));
            }
        }
        if result.open_error.is_none() {
            if verify && (result.report.is_none() || result.verification.is_none()) {
                return Err(self.protocol("worker did not return verification"));
            }
            if !verify && result.format.is_none() && !token.is_cancelled() {
                return Err(self.protocol("worker did not return a catalog"));
            }
        }
        Ok(result)
    }
}
#[derive(Debug)]
struct NativeWorker {
    runtime: tokio::runtime::Id,
    task: smartzip_core::TaskId,
    child: Box<dyn process_wrap::tokio::ChildWrapper>,
    stdin: tokio::process::ChildStdin,
    stdout: BufReader<tokio::process::ChildStdout>,
    catalog: Option<String>,
    names: Option<Arc<crate::zip_names::NameCatalog>>,
}

impl NativeWorker {
    fn spawn(worker: &Path, task: smartzip_core::TaskId) -> Result<Self> {
        let mut command = CommandWrap::with_new(worker, |cmd| {
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
        });
        #[cfg(unix)]
        command.wrap(process_wrap::tokio::ProcessGroup::leader());
        #[cfg(windows)]
        command.wrap(process_wrap::tokio::JobObject);
        command.wrap(KillOnDrop);
        let mut child = command
            .spawn()
            .map_err(|e| SmartZipError::io(Some(worker.into()), e))?;
        let stdin = child.stdin().take().ok_or_else(|| {
            SmartZipError::io(
                Some(worker.into()),
                io::Error::other("worker stdin missing"),
            )
        })?;
        let stdout = child.stdout().take().ok_or_else(|| {
            SmartZipError::io(
                Some(worker.into()),
                io::Error::other("worker stdout missing"),
            )
        })?;
        let stdout = BufReader::with_capacity(worker::DATA_CHUNK, stdout);
        Ok(Self {
            runtime: tokio::runtime::Handle::current().id(),
            task,
            child,
            stdin,
            stdout,
            catalog: None,
            names: None,
        })
    }
}

pub(crate) fn worker_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("SMARTZIP_ARCHIVE_WORKER") {
        return Some(p.into());
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let name = if cfg!(windows) {
        "smartzip-archive-worker.exe"
    } else {
        "smartzip-archive-worker"
    };
    let sibling = dir.join(name);
    if sibling.is_file() {
        return Some(sibling);
    }
    // Cargo runs test binaries in <profile>/build/<crate>/<hash>/out.
    // Never look for an executable in arbitrary ancestors of an installed app.
    let build = dir.ancestors().nth(3)?;
    if !dir.ends_with("out") || !build.ends_with("build") {
        return None;
    }
    let worker = build.parent()?.join(name);
    worker.is_file().then_some(worker)
}
async fn read_frame<'a>(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
    data: &'a mut Vec<u8>,
) -> io::Result<Option<Frame<'a>>> {
    let mut kind = [0];
    if stream.read(&mut kind).await? == 0 {
        return Ok(None);
    }
    match kind[0] {
        0 => {
            let len = usize::try_from(stream.read_u64_le().await?).map_err(io::Error::other)?;
            let mut bytes = vec![0; len];
            stream.read_exact(&mut bytes).await?;
            Ok(Some(Frame::Event(
                serde_json::from_slice(&bytes).map_err(io::Error::other)?,
            )))
        }
        1 => {
            let index = stream.read_u32_le().await?;
            let len = stream.read_u32_le().await? as usize;
            if len > worker::DATA_CHUNK {
                return Err(io::Error::other("invalid data frame length"));
            }
            data.resize(len, 0);
            stream.read_exact(data).await?;
            Ok(Some(Frame::Data { index, bytes: data }))
        }
        2 => Ok(Some(Frame::End(stream.read_u32_le().await?))),
        3 => Ok(Some(Frame::Item {
            index: stream.read_u32_le().await?,
            result: stream.read_i32_le().await?,
        })),
        _ => Err(io::Error::other("unknown native frame")),
    }
}
#[derive(Default)]
struct Executed {
    header_password_verified: bool,
    physical: smartzip_sevenzip::PhysicalArchive,
    open_error: Option<smartzip_sevenzip::Error>,
    format: Option<ArchiveFormat>,
    entries: Vec<ArchiveEntry>,
    encrypted: Option<bool>,
    report: Option<RunReport>,
    verification: Option<worker::Verification>,
    manifest: Option<OutputManifest>,
    members: Option<MemberAttempt>,
    bytes: Vec<u8>,
    batch: std::collections::BTreeMap<u32, Vec<u8>>,
    prefix_satisfied: bool,
}
fn zip_names(
    input: &smartzip_core::ArchiveInput,
    format: &ArchiveFormat,
    encoding: &EncodingMode,
    item_count: u32,
    names: &mut Option<Arc<crate::zip_names::NameCatalog>>,
) -> Result<Option<Vec<String>>> {
    if *format != ArchiveFormat::Zip
        && matches!(encoding, EncodingMode::PerMember(r) if !r.is_auto())
    {
        return Err(SmartZipError::BackendProtocolError {
            backend: "native-name-view".into(),
            detail: "per-member encoding rules require a ZIP archive".into(),
        });
    }
    if *format != ArchiveFormat::Zip || (*encoding == EncodingMode::Auto && names.is_none()) {
        return Ok(None);
    }
    let catalog = match names {
        Some(catalog) => catalog,
        None => match crate::zip_names::NameCatalog::open(input) {
            Ok(catalog) => names.insert(Arc::new(catalog)),
            // Damaged directories may still be readable by the native handler.
            Err(_) if matches!(encoding, EncodingMode::PerMember(r) if r.is_auto()) => {
                return Ok(None)
            }
            Err(e) => return Err(e),
        },
    };
    if catalog.len() != item_count as usize {
        return Err(SmartZipError::BackendProtocolError {
            backend: "native-name-view".into(),
            detail: "ZIP metadata and native index count differ".into(),
        });
    }
    let override_rules;
    let rules = match encoding {
        EncodingMode::Auto => return Ok(None),
        EncodingMode::Override(codec) => {
            override_rules = smartzip_core::NameRules {
                default: Some(codec.clone()),
                ..Default::default()
            };
            &override_rules
        }
        EncodingMode::PerMember(rules) => rules,
    };
    catalog.names(rules).map(Some)
}

fn entry_name<'a>(entry: &'a Entry, zip: Option<&'a [String]>) -> Result<Cow<'a, str>> {
    let Some(zip) = zip else {
        return Ok(Cow::Borrowed(&entry.name));
    };
    zip.get(entry.index as usize)
        .map(|name| Cow::Borrowed(name.as_str()))
        .ok_or_else(|| SmartZipError::BackendProtocolError {
            backend: "native-name-view".into(),
            detail: "ZIP member index outside directory".into(),
        })
}

fn listing_entry(mut entry: Entry, id: &str, zip: Option<&[String]>) -> Result<ArchiveEntry> {
    let path = if zip.is_none() {
        std::mem::take(&mut entry.name).into()
    } else {
        entry_name(&entry, zip)?.into_owned().into()
    };
    Ok(ArchiveEntry {
        native: Some(NativeEntry {
            reference: EntryRef {
                catalog_id: id.into(),
                index: entry.index,
            },
            kind: if output::is_special(&entry) {
                EntryKind::Special
            } else if entry.is_dir {
                EntryKind::Directory
            } else if entry.hard_link.is_some() {
                EntryKind::HardLink
            } else if entry.link.is_some()
                || entry.unix_mode.is_some_and(|m| m & 0o170000 == 0o120000)
            {
                EntryKind::SymbolicLink
            } else if entry.special {
                EntryKind::Special
            } else {
                EntryKind::File
            },
            link_target: entry.hard_link.or(entry.link),
            unix_mode: entry.unix_mode,
            modified: entry.modified,
            encrypted: entry.encrypted,
            method: entry.method,
            crc: entry.crc,
            block: entry.block,
        }),
        path,
        compressed_size: entry.packed_size,
        uncompressed_size: entry.size,
        is_dir: entry.is_dir,
    })
}
fn parse_format(name: &str) -> ArchiveFormat {
    match name.to_ascii_lowercase().as_str() {
        "7z" => ArchiveFormat::SevenZip,
        "zip" => ArchiveFormat::Zip,
        "rar" | "rar5" => ArchiveFormat::Rar,
        "tar" => ArchiveFormat::Tar,
        "gzip" => ArchiveFormat::Gzip,
        "bzip2" => ArchiveFormat::Bzip2,
        "xz" => ArchiveFormat::Xz,
        "zstd" => ArchiveFormat::Zstd,
        "cab" => ArchiveFormat::Cab,
        "iso" => ArchiveFormat::Iso,
        "dmg" => ArchiveFormat::Dmg,
        "lz4" => ArchiveFormat::Lz4,
        "lzma" => ArchiveFormat::Lzma,
        _ => ArchiveFormat::Unknown(name.to_ascii_lowercase()),
    }
}
pub fn stream_error(error: &smartzip_sevenzip::StreamError, path: &Path) -> SmartZipError {
    let kind = match error.kind.as_str() {
        "NotFound" => io::ErrorKind::NotFound,
        "PermissionDenied" => io::ErrorKind::PermissionDenied,
        "UnexpectedEof" => io::ErrorKind::UnexpectedEof,
        "Interrupted" => io::ErrorKind::Interrupted,
        _ => io::ErrorKind::Other,
    };
    SmartZipError::io(
        Some(path.into()),
        io::Error::new(
            kind,
            format!(
                "{}{}: {}",
                error.operation,
                error
                    .name
                    .as_ref()
                    .map(|n| format!(" {n}"))
                    .unwrap_or_default(),
                error.message
            ),
        ),
    )
}
fn map_native_error(
    id: &str,
    path: &Path,
    password: Option<&str>,
    error: smartzip_sevenzip::Error,
) -> SmartZipError {
    if let Some(e) = error.stream_errors.first() {
        return stream_error(e, path);
    }
    if error.password_requested {
        return if password.is_none() {
            SmartZipError::PasswordRequired { path: path.into() }
        } else {
            SmartZipError::PasswordIndeterminate { path: path.into() }
        };
    }
    if error.flags.errors.unwrap_or(0) != 0 {
        return SmartZipError::CorruptedArchive {
            path: path.into(),
            detail: error.message,
        };
    }
    if error.hresult == Some(1) {
        SmartZipError::UnsupportedContainer {
            backend: id.into(),
            path: path.into(),
            container: None,
        }
    } else {
        SmartZipError::BackendProtocolError {
            backend: id.into(),
            detail: error.message,
        }
    }
}

fn check_report(
    id: &str,
    path: &Path,
    password: Option<&str>,
    report: &RunReport,
    complete: bool,
    encrypted: Option<bool>,
    encrypted_at: impl Fn(u32) -> Option<bool>,
) -> Result<()> {
    if complete {
        return Ok(());
    }
    if let Some(e) = report.stream_errors.first() {
        return Err(stream_error(e, path));
    }
    if report.items.iter().any(|i| i.result == 1) {
        return Err(SmartZipError::UnsupportedCodec {
            backend: id.into(),
            path: path.into(),
            codec: None,
        });
    }
    if report.items.iter().any(|i| i.result == 9) {
        return Err(SmartZipError::WrongPassword { path: path.into() });
    }
    let plaintext_failure = report
        .items
        .iter()
        .any(|r| r.result != 0 && encrypted_at(r.index) == Some(false));
    let encrypted = !plaintext_failure && (encrypted == Some(true) || report.password_requested);
    if encrypted {
        return Err(if password.is_none() {
            SmartZipError::PasswordRequired { path: path.into() }
        } else {
            SmartZipError::PasswordIndeterminate { path: path.into() }
        });
    }
    Err(SmartZipError::CorruptedArchive {
        path: path.into(),
        detail: format!(
            "native HRESULT {:#x}; item results {:?}; flags {:?}",
            report.hresult, report.items, report.flags
        ),
    })
}
#[async_trait]
impl ArchiveAdapter for SevenZipBackend {
    fn id(&self) -> &str {
        &self.id
    }
    fn runtime_diagnostics(&self) -> serde_json::Value {
        serde_json::json!({"library":self.library,"runtime":self.info.as_ref().ok(),"error":self.info.as_ref().err()})
    }
    async fn read_member_with_context(
        &self,
        request: MemberReadRequest,
        token: tokio_util::sync::CancellationToken,
    ) -> Result<MemberReadResult> {
        let mut context = TaskExecutionContext::detached().with_cancellation(token);
        if let Some(input) = request.input {
            context = context.with_archive_input(input);
        }
        self.read_scoped(
            request.archive,
            request.entry,
            request.password.as_deref(),
            request.extent,
            Arc::new(context),
        )
        .await
    }
    async fn probe_with_context(
        &self,
        path: &Path,
        context: Arc<TaskExecutionContext>,
    ) -> Result<ArchiveProbe> {
        match self
            .execute(
                path,
                None,
                None,
                &EncodingMode::Auto,
                Operation::Probe,
                context,
                Target::Inspect(None),
            )
            .await
        {
            Ok(value) => Ok(ArchiveProbe {
                path: path.into(),
                format: value.format,
                encrypted: value.encrypted,
                supported: true,
            }),
            Err(
                SmartZipError::PasswordRequired { .. }
                | SmartZipError::PasswordIndeterminate { .. },
            ) => Ok(ArchiveProbe {
                path: path.into(),
                format: None,
                encrypted: Some(true),
                supported: true,
            }),
            Err(SmartZipError::UnsupportedContainer { .. }) => Ok(ArchiveProbe {
                path: path.into(),
                format: None,
                encrypted: None,
                supported: false,
            }),
            Err(e) => Err(e),
        }
    }
    async fn list_with_context(
        &self,
        r: ListRequest,
        c: Arc<TaskExecutionContext>,
    ) -> Result<ArchiveListing> {
        let v = self
            .execute(
                &r.archive,
                r.format.as_ref(),
                r.password.as_deref(),
                &r.encoding,
                Operation::List,
                c,
                Target::Inspect(r.names),
            )
            .await?;
        Ok(ArchiveListing {
            header_password_verified: v.header_password_verified,
            physical: v.physical,
            format: v.format,
            entries: v.entries.into(),
        })
    }
    async fn test_with_context(
        &self,
        r: TestRequest,
        c: Arc<TaskExecutionContext>,
    ) -> Result<TestResult> {
        use crate::integrity::{
            BackendDiagnosticDetail, BackendTestDiagnostics, Coverage, TestFailure,
        };
        let v = self
            .execute(
                &r.archive,
                r.format.as_ref(),
                r.password.as_deref(),
                &r.encoding,
                Operation::Verify { indices: None },
                c.clone(),
                Target::Inspect(None),
            )
            .await?;
        if let Some(error) = v.open_error {
            let failure = match map_native_error(
                &self.id,
                &r.archive,
                r.password.as_deref(),
                error.clone(),
            ) {
                SmartZipError::PasswordRequired { .. } => TestFailure::PasswordRequired,
                SmartZipError::PasswordIndeterminate { .. } => TestFailure::PasswordIndeterminate,
                SmartZipError::CorruptedArchive { .. } => TestFailure::Corruption,
                SmartZipError::Io { .. } => {
                    if error
                        .stream_errors
                        .iter()
                        .any(|e| e.operation == "volume" && e.kind == "NotFound")
                    {
                        TestFailure::MissingVolume
                    } else {
                        TestFailure::Io
                    }
                }
                _ => TestFailure::Unknown,
            };
            return Ok(TestResult {
                ok: false,
                encrypted: error.password_requested.then_some(true),
                diagnostics: BackendTestDiagnostics {
                    adapter_id: self.id.clone(),
                    family: "7z".into(),
                    version: self.info.as_ref().ok().map(|i| i.version.clone()),
                    failure: Some(failure),
                    coverage: Coverage::None,
                    damaged_files: vec![],
                    detail: BackendDiagnosticDetail::Native {
                        report: RunReport {
                            hresult: error.hresult.unwrap_or(0x80004005u32 as i32),
                            flags: error.flags,
                            password_requested: error.password_requested,
                            stream_errors: error.stream_errors,
                            ..Default::default()
                        },
                    },
                },
            });
        }
        let report = v.report.unwrap();
        let verification = v.verification.unwrap();
        let checked = check_report(
            &self.id,
            &r.archive,
            r.password.as_deref(),
            &report,
            verification.complete,
            verification.encrypted,
            |index| {
                verification
                    .failures
                    .binary_search_by_key(&index, |e| e.index)
                    .ok()
                    .and_then(|i| verification.failures[i].encrypted)
            },
        );
        let failure = match checked {
            Ok(()) => None,
            Err(SmartZipError::PasswordRequired { .. }) => Some(TestFailure::PasswordRequired),
            Err(SmartZipError::WrongPassword { .. }) => Some(TestFailure::PasswordRejected),
            Err(SmartZipError::PasswordIndeterminate { .. }) => {
                Some(TestFailure::PasswordIndeterminate)
            }
            Err(SmartZipError::UnsupportedCodec { .. }) => {
                return Err(SmartZipError::UnsupportedCodec {
                    backend: self.id.clone(),
                    path: r.archive,
                    codec: None,
                })
            }
            Err(SmartZipError::Io { .. }) => Some(
                if report
                    .stream_errors
                    .iter()
                    .any(|e| e.operation == "volume" && e.kind == "NotFound")
                {
                    TestFailure::MissingVolume
                } else {
                    TestFailure::Io
                },
            ),
            Err(_) => Some(TestFailure::Corruption),
        };
        let zip = if !verification.failures.is_empty() && r.encoding != EncodingMode::Auto {
            let input = crate::source::resolve_input(&r.archive, c.archive_input())
                .map_err(|e| SmartZipError::io(Some(r.archive.clone()), e))?;
            zip_names(
                &input,
                &parse_format(&verification.format),
                &r.encoding,
                verification.item_count,
                &mut None,
            )
            .ok()
            .flatten()
        } else {
            None
        };
        let damaged_files = verification
            .failures
            .iter()
            .map(|entry| {
                entry_name(entry, zip.as_deref())
                    .unwrap_or(Cow::Borrowed(&entry.name))
                    .into_owned()
            })
            .collect();
        Ok(TestResult {
            ok: failure.is_none(),
            encrypted: verification.encrypted,
            diagnostics: BackendTestDiagnostics {
                adapter_id: self.id.clone(),
                family: "7z".into(),
                version: self.info.as_ref().ok().map(|i| i.version.clone()),
                failure,
                coverage: if failure.is_none() {
                    Coverage::Complete
                } else {
                    Coverage::Partial
                },
                damaged_files,
                detail: BackendDiagnosticDetail::Native { report },
            },
        })
    }
    async fn extract_with_context(
        &self,
        r: ExtractArchiveRequest,
        c: Arc<TaskExecutionContext>,
    ) -> Result<ExtractArchiveResult> {
        let indices = r.selection.as_ref().map(|refs| {
            let mut v: Vec<_> = refs.iter().map(|r| r.index).collect();
            v.sort_unstable();
            v.dedup();
            v
        });
        let indexed = c.member_results();
        let v = self
            .execute(
                &r.archive,
                r.format.as_ref(),
                r.password.as_deref(),
                &r.encoding,
                Operation::Decode {
                    indices,
                    report_members: indexed,
                },
                c,
                Target::Extract {
                    root: r.output_dir.clone(),
                    selection: r.selection,
                    indexed,
                },
            )
            .await?;
        Ok(ExtractArchiveResult {
            output_dir: r.output_dir,
            encrypted: v.encrypted,
            manifest: v.manifest,
            members: v.members,
        })
    }
    fn capabilities(&self) -> AdapterCapabilities {
        use smartzip_core::ArchiveOperation::*;
        let read_containers = self
            .info
            .as_ref()
            .map(|info| {
                info.formats
                    .iter()
                    .map(|f| parse_format(&f.name))
                    .filter(|f| {
                        *f != ArchiveFormat::Rar
                            || info
                                .codecs
                                .iter()
                                .any(|c| c.decoder && c.name.starts_with("Rar"))
                    })
                    .fold(Vec::new(), |mut v, f| {
                        if !v.contains(&f) {
                            v.push(f);
                        }
                        v
                    })
            })
            .unwrap_or_default();
        AdapterCapabilities {
            operations: vec![Probe, List, Test, Extract],
            read_containers,
            supports_passwords: true,
            supports_charset_override: true,
        }
    }
}
