//! Resolve and run each logical root independently.
mod members;
mod network_writer;
use crate::{
    access::prepare_resolved_archive,
    budget::TaskBudget,
    encoding_flow::{applied_encoding_label, resolve_encoding_mode},
    events::EventSink,
    history::{
        FileExtractionRow, KnownArchiveEncoding, TaskCompletionStatus, TaskHistoryRecorder,
        TaskOutcome,
    },
    password_order::load_password_candidates,
    payload::Discovery,
    planning::{Placement, Reservations},
    source_cleanup::SourceSnapshot,
    storage_admission::{archive_paths, IoPlan},
    task_manager::{RootControl, TaskManager},
    types::{ArchiveResult, DuplicateArchive},
    volumes::{VolumePreparation, VolumeResolution, VolumeResolver},
    CandidateSource, EmbeddedSelectionChoice, ExtractInteraction, ExtractObserver,
    ExtractWorkflowRequest, ExtractWorkflowResult, ExtractionCandidate, SmartZipEngine,
};
use futures_util::{stream, StreamExt};
use smartzip_archive::{ArchiveExecutor, ArchiveListing, ListRequest};
use smartzip_config::{self as config, DuplicatePolicy};
use smartzip_core::{
    ArchiveFormat, EmbeddedScanMode, NodeId, Result, SmartZipError, TaskEvent, TaskEventKind,
    TaskExecutionContext, TaskId,
};
use smartzip_passwords::{PasswordCandidate, PasswordService, PasswordSource};
use smartzip_platform::storage::{StorageInfo, StorageProbe};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) async fn run(
    engine: &SmartZipEngine,
    task: TaskId,
    backend: &dyn ArchiveExecutor,
    passwords: &PasswordService<'_>,
    mut request: ExtractWorkflowRequest,
    interaction: ExtractInteraction<'_>,
    observer: ExtractObserver<'_>,
) -> Result<ExtractWorkflowResult> {
    if request.inputs.is_empty() {
        return Err(io_at(
            &request.output_dir,
            io::Error::new(io::ErrorKind::InvalidInput, "no input archives"),
        ));
    }
    if let Some(group) = engine.explicit_volumes.as_deref() {
        group.validate_root(&request.inputs)?;
    }
    if engine.payload.is_some()
        && (engine.explicit_volumes.is_some()
            || engine
                .run_policy
                .as_ref()
                .is_some_and(|p| p.values().extraction.embedded.root == config::RootScan::Off))
    {
        return Err(SmartZipError::StaleCatalog);
    }
    if engine.payload.is_some() || engine.catalog_id.is_some() || engine.plan_options.indexed() {
        if request.inputs.len() != 1 {
            return Err(SmartZipError::UnsupportedFormat {
                path: request.output_dir,
                format: Some("indexed selection requires one input".into()),
            });
        }
        request.force = true;
    }
    if engine.plan_options.selective() {
        request.force = true;
    }
    let beside = engine.plan_options.destination == crate::planning::DestinationIntent::Beside;
    let events = EventSink::new(observer.listener);
    if let Some(history) = observer.history {
        history.start_extract(&task, Some(&request.output_dir));
    }
    let mut completion = crate::history::CompletionGuard::new(
        observer.history,
        task.clone(),
        events.clone(),
        engine.cancellation.clone(),
    );
    events.push(TaskEvent::started(task.clone()));
    if let Some(policy) = &engine.run_policy {
        policy.emit_plan(&events, &task);
    }
    let settings = engine
        .run_policy
        .as_deref()
        .map(crate::CompiledRunPolicy::values);
    let discover_volumes = engine
        .run_policy
        .as_deref()
        .is_none_or(crate::CompiledRunPolicy::discover_roots);
    let mut seen_inputs = HashSet::new();
    let mut duplicate_inputs = Vec::new();
    let inputs: Vec<_> = request
        .inputs
        .iter()
        .filter_map(|path| {
            let identity = path.canonicalize().unwrap_or_else(|_| path.clone());
            if seen_inputs.insert(identity) {
                Some(path.clone())
            } else {
                duplicate_inputs.push(ArchiveResult::new(
                    ExtractionCandidate::root(path.clone()),
                    "batch_duplicate",
                ));
                None
            }
        })
        .collect();
    let mut volumes = if discover_volumes {
        VolumeResolver::new()
    } else {
        VolumeResolver::for_selection(&inputs)
    };
    let groups = if let Some(group) = engine.explicit_volumes.as_deref() {
        vec![crate::root_inputs::VolumeGroupDetails {
            inputs: inputs.clone(),
            members: group.paths(),
            candidates: vec![group.paths()],
            selected: vec![group.paths()],
            diagnostic: "已按指定顺序绑定分卷".into(),
        }]
    } else {
        crate::root_inputs::group_with_resolver(
            &inputs,
            discover_volumes || inputs.len() > 1,
            &mut volumes,
        )
    };
    engine.plan_options.validate_destination(groups.len())?;
    let base = if beside {
        engine
            .plan_options
            .base_for(&inputs[0], &request.output_dir)?
    } else {
        create_output_root(&request.output_dir)
            .inspect_err(|error| events.push(TaskEvent::failed(task.clone(), error)))?
    };
    if let Some(history) = observer.history {
        for duplicate in &duplicate_inputs {
            history.record_file_extraction(
                &task,
                FileExtractionRow {
                    status: "batch_duplicate",
                    ..FileExtractionRow::detected(&duplicate.candidate.path, None)
                },
            );
        }
    }
    let manager = engine.task_manager.clone().unwrap_or_default();
    let cancellation = engine.cancellation.child_token();
    let password_candidates =
        load_password_candidates(passwords, request.password_candidates.clone())
            .inspect_err(|error| events.push(TaskEvent::failed(task.clone(), error)))?;
    let scanner = Arc::new(smartzip_scanner::EmbeddedScanner::new(
        smartzip_scanner::ScannerConfig {
            mode: smartzip_scanner::ScanMode::Deep,
            ..request.scanner.clone()
        },
    ));
    let mut patterns = if request.recursion_limit == Some(0) {
        Vec::new()
    } else {
        scanner.signature_patterns().to_vec()
    };
    // Include cheap head probes even when the configured deep scanner excludes a format.
    patterns.extend(
        [
            &b"PK\x03\x04"[..],
            b"PK\x05\x06",
            b"Rar!",
            b"7z\xbc\xaf\x27\x1c",
            b"\x1f\x8b",
            b"BZ",
            b"\xfd7zXZ\0",
            b"ustar",
        ]
        .map(|p| p.to_vec()),
    );
    let options = &engine.plan_options;
    let mut stems = HashSet::new();
    let names = crate::member_output::Names::new(&base);
    let serial_budget = request.limits.max_output_bytes != 0
        || engine
            .run_policy
            .as_ref()
            .is_some_and(|p| p.scan_read_limit.is_some());
    let ordered = !serial_budget
        && groups.len() > 1
        && (options.destination != crate::planning::DestinationIntent::Parent
            || options.flatten
            || options.relative_to.is_some()
            || options.name.is_some()
            || matches!(
                options.layout.unwrap_or(request.layout_policy),
                crate::layout::OutputLayoutPolicy::Smart
                    | crate::layout::OutputLayoutPolicy::FlatSingle
            )
            || inputs.iter().any(|input| {
                let stem = crate::nested::archive_output_name(input);
                !stems.insert(names.lock_key(&stem))
                    || fs::symlink_metadata(base.join(&stem)).is_ok_and(|m| {
                        !m.is_dir()
                            || options.independent
                            || settings.is_some_and(|cfg| cfg.extraction.output.independent)
                    })
            }));
    let batch = Batch {
        turns: ordered.then(PlanTurns::new),
        reserved: Default::default(),
        children: Default::default(),
        backend,
        passwords,
        request: &request,
        interaction,
        history: observer.history,
        budget: Arc::default(),
        storage: RefCell::new(StorageProbe::new()),
        volumes: RefCell::new(volumes),
        password_candidates,
        manager,
        base,
        recent: RefCell::default(),
        duplicate_choice: tokio::sync::Mutex::new(None),
        protected: groups
            .iter()
            .flat_map(|g| g.inputs.iter().chain(&g.members))
            .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
            .collect(),
        task: &task,
        engine,
        scanner,
        scan_budget: Arc::new(smartzip_sdk::scan::ReadBudget::new(
            engine.run_policy.as_ref().and_then(|p| p.scan_read_limit),
        )),
        patterns: Arc::new(patterns),
    };
    // A byte cap is cumulative, not a pool of refundable scratch space.
    // Interleaving chunks from several roots could otherwise exhaust it
    // without completing even the first archive that would fit on its own.
    let concurrency = if serial_budget {
        1
    } else {
        groups.len().max(1)
    };
    let lanes: Vec<_> = groups
        .into_iter()
        .map(|group| {
            let (root, control) = batch
                .manager
                .register(group.clone(), cancellation.child_token());
            (group, root, control)
        })
        .collect();
    let mut lanes = stream::iter(lanes.into_iter().enumerate())
        .map(|(order, (group, root, control))| {
            let listener = events.clone();
            let batch = &batch;
            async move {
                let manager = batch.manager.clone();
                let root_id = root.clone();
                let events = EventSink::new(Some(Arc::new(move |event| {
                    manager.event(&root_id, event);
                    listener.push(event.clone());
                })));
                let context = batch.backend.begin_task_with_cancellation(
                    batch.task.clone(),
                    Arc::new(events.clone()),
                    control.token.clone(),
                );
                let lane = Lane {
                    order,
                    batch,
                    root,
                    control,
                    events,
                    context,
                };
                let reports = lane.run(group.inputs).await;
                if let Some(turns) = &batch.turns {
                    turns.finish(order);
                }
                reports
            }
        })
        .buffer_unordered(concurrency);
    let mut result = ExtractWorkflowResult {
        usage: None,
        task_id: task.clone(),
        status: TaskCompletionStatus::Completed,
        failed_count: 0,
        processed: vec![],
        skipped: vec![],
        enqueued: vec![],
        events: vec![],
        archive_results: duplicate_inputs,
        duplicates: vec![],
        not_executed: vec![],
    };
    while let Some(lane) = lanes.next().await {
        if lane
            .iter()
            .any(|r| matches!(r.status.as_str(), "failed" | "partial"))
            && settings.is_some_and(|c| c.extraction.on_error == config::OnError::Stop)
        {
            cancellation.cancel();
        }
        result.archive_results.extend(lane);
    }
    result.usage = batch.budget.usage(&request.limits);
    if let Some(usage) = &mut result.usage {
        usage.scan_read_bytes = batch.scan_budget.used();
    }
    for archive in &result.archive_results {
        match archive.status.as_str() {
            "extracted" if archive.written > 0 => result.processed.push(archive.candidate.clone()),
            "partial" => {
                result.failed_count += 1;
                if archive.written > 0 {
                    result.processed.push(archive.candidate.clone());
                }
            }
            "failed" => result.failed_count += 1,
            "not_executed" => result.not_executed.push(archive.candidate.clone()),
            _ => result.skipped.push(archive.candidate.clone()),
        }
        if let Some(duplicate) = &archive.duplicate {
            result.duplicates.push(duplicate.clone());
        }
        if archive.candidate.depth != 0 {
            result.enqueued.push(archive.candidate.clone());
        }
    }
    let completed = result
        .archive_results
        .iter()
        .filter(|r| matches!(r.status.as_str(), "extracted" | "incremental"))
        .count();
    let cancelled = result
        .archive_results
        .iter()
        .any(|r| r.status == "cancelled");
    result.status = if engine.cancellation.is_cancelled()
        || (cancelled && completed == 0 && result.failed_count == 0)
    {
        TaskCompletionStatus::Cancelled
    } else if result.duplicates.iter().any(|d| d.pending) {
        TaskCompletionStatus::PendingDecision
    } else if cancelled {
        TaskCompletionStatus::Partial
    } else {
        TaskCompletionStatus::from_counts(
            completed
                + usize::from(
                    result
                        .archive_results
                        .iter()
                        .any(|r| r.written > 0 || r.incremental > 0),
                ),
            result.failed_count,
            false,
        )
    };
    events.push(TaskEvent {
        task_id: task.clone(),
        kind: TaskEventKind::Finished {
            status: serde_json::to_value(result.status)
                .unwrap()
                .as_str()
                .unwrap()
                .into(),
        },
    });
    result.events = events.snapshot();
    if let Some(history) = observer.history {
        for event in &result.events {
            history.record_event(&task, event);
        }
        history.finish(
            &task,
            TaskOutcome {
                status: result.status,
                output_path: Some(&batch.base),
            },
        );
    }
    completion.complete();
    Ok(result)
}

// Only serialize the naming decision when catalog-dependent roots may
// collide. Native reads and writes still use the normal resource scheduler.
struct PlanTurns {
    next: tokio::sync::watch::Sender<usize>,
    finished: RefCell<HashSet<usize>>,
}
impl PlanTurns {
    fn new() -> Self {
        Self {
            next: tokio::sync::watch::channel(0).0,
            finished: Default::default(),
        }
    }
    async fn wait(&self, order: usize, control: &RootControl) -> Result<()> {
        let mut turn = self.next.subscribe();
        tokio::select! {
            _=turn.wait_for(|next|*next>=order)=>Ok(()),
            _=control.token.cancelled()=>Err(SmartZipError::Cancelled),
        }
    }
    fn finish(&self, order: usize) {
        let mut next = *self.next.borrow();
        if order < next {
            return;
        }
        let mut finished = self.finished.borrow_mut();
        finished.insert(order);
        while finished.remove(&next) {
            next += 1;
        }
        self.next.send_replace(next);
    }
}

struct Batch<'a, 'db> {
    turns: Option<PlanTurns>,
    reserved: RefCell<Reservations>,
    children: RefCell<HashMap<PathBuf, ChildSource>>,
    backend: &'a dyn ArchiveExecutor,
    passwords: &'a PasswordService<'db>,
    request: &'a ExtractWorkflowRequest,
    interaction: ExtractInteraction<'a>,
    history: Option<&'a dyn TaskHistoryRecorder>,
    budget: Arc<TaskBudget>,
    storage: RefCell<StorageProbe>,
    volumes: RefCell<VolumeResolver>,
    password_candidates: Vec<PasswordCandidate>,
    recent: RefCell<Vec<PasswordCandidate>>,
    duplicate_choice: tokio::sync::Mutex<Option<bool>>,
    protected: HashSet<PathBuf>,
    manager: Arc<TaskManager>,
    base: PathBuf,
    task: &'a TaskId,
    engine: &'a SmartZipEngine,
    scanner: Arc<smartzip_scanner::EmbeddedScanner>,
    scan_budget: Arc<smartzip_sdk::scan::ReadBudget>,
    patterns: Arc<Vec<Vec<u8>>>,
}

/// Evidence belongs to the producing layer. Neither a size-only skip nor
/// another file found beside the destination can become a child source.
struct ChildSource {
    snapshot: SourceSnapshot,
    written: bool,
    content_files: Option<usize>,
    bound: bool,
}

impl ChildSource {
    fn placement(&self, parts: usize) -> Placement {
        if self.content_files != Some(parts) {
            Placement::SeparateChild
        } else if self.bound {
            Placement::BoundChild
        } else {
            Placement::SingleChild
        }
    }
}

struct Lane<'a, 'db> {
    order: usize,
    batch: &'a Batch<'a, 'db>,
    root: NodeId,
    control: RootControl,
    events: EventSink,
    context: Arc<TaskExecutionContext>,
}

enum OpenRoot<'a> {
    /// Volumes, scan disabled, or discovery already returned no findings.
    Direct,
    /// Accept the direct fast path only for an entire physical archive.
    CheckExtent(u64),
    /// Assert the same physical source still owns this payload after listing.
    Scanned(&'a smartzip_core::PayloadRef),
}

type CandidateOutcome = (ArchiveResult, Vec<PathBuf>, Vec<(SourceSnapshot, bool)>);

impl Lane<'_, '_> {
    fn config(&self) -> Option<&config::SmartZipConfig> {
        self.batch
            .engine
            .run_policy
            .as_deref()
            .map(crate::CompiledRunPolicy::values)
    }

    fn stage(&self, state: &str, stage: &str) {
        self.batch.manager.stage(&self.root, state, stage);
    }

    fn running(&self, candidate: &ExtractionCandidate, phase: &str) {
        self.events.push(TaskEvent {
            task_id: self.batch.task.clone(),
            kind: TaskEventKind::ExtractPhase {
                phase: phase.into(),
                depth: candidate.depth,
            },
        });
    }

    fn storage(&self, path: &Path) -> StorageInfo {
        self.batch.storage.borrow_mut().probe(path)
    }

    fn read_plan<'a>(
        &self,
        source: &Path,
        paths: impl IntoIterator<Item = &'a Path>,
        operation: &str,
    ) -> IoPlan {
        let plan = IoPlan::read(|path| self.storage(path), paths);
        plan.report(&self.events, self.batch.task, operation, source);
        plan
    }

    fn warn(&self, message: impl Into<String>) {
        self.events.push(TaskEvent {
            task_id: self.batch.task.clone(),
            kind: TaskEventKind::Warning {
                message: message.into(),
            },
        });
    }

    async fn run(&self, inputs: Vec<PathBuf>) -> Vec<ArchiveResult> {
        let mut seen = HashSet::new();
        let mut consumed = HashSet::new();
        let mut all = Vec::new();
        for input in inputs {
            if consumed.contains(&input) {
                let root = ExtractionCandidate::root(input);
                all.push(ArchiveResult::new(root, "batch_duplicate"));
                continue;
            }
            let start = all.len();
            let mut sources_to_recycle = Vec::new();
            let mut expanded = HashSet::new();
            let mut queue = smartzip_sdk::schedule::Schedule::new(
                vec![input],
                (None::<PathBuf>, None),
                self.batch.request.recursion_limit,
            );
            while let Some(batch) = queue.pop() {
                let (parent, volumes) = batch.context;
                let depth = batch.depth;
                for path in batch.siblings {
                    let mut candidate = ExtractionCandidate::root(path);
                    if depth != 0 {
                        candidate.depth = depth;
                        candidate.source = CandidateSource::ExtractedFile;
                    }
                    if self.control.token.is_cancelled() {
                        all.push(ArchiveResult::new(candidate, "not_executed"));
                        continue;
                    }
                    let key = (
                        candidate.path.clone(),
                        candidate.embedded_offset.unwrap_or(0),
                    );
                    if consumed.contains(&candidate.path) || !seen.insert(key) {
                        all.push(ArchiveResult::new(candidate, "batch_duplicate"));
                        continue;
                    }
                    let outcomes = match self.process(&candidate, volumes.as_ref()).await {
                        Ok(results) => results,
                        Err(error) => vec![self.failure(candidate, error)],
                    };
                    for (mut report, outputs, sources) in outcomes {
                        report.parent = parent.clone();
                        if self.batch.engine.report_manifest
                            && depth != 0
                            && report.status == "extracted"
                        {
                            expanded.insert(report.candidate.path.clone());
                            expanded.extend(report.volumes.iter().cloned());
                        }
                        consumed.extend(report.volumes.iter().cloned());
                        self.record(&report);
                        sources_to_recycle.extend(sources);
                        if !self.control.token.is_cancelled() && queue.can_descend(depth) {
                            // Never discover siblings on disk for a nested selection.
                            // Share one index per layer, built only for possible volumes.
                            let volumes = (self
                                .config()
                                .is_none_or(|c| c.extraction.volumes.auto_discover)
                                && outputs.iter().any(|path| has_volume_ordinal(path)))
                            .then(|| RefCell::new(VolumeResolver::for_selection(&outputs)));
                            let mut outputs = outputs;
                            outputs.retain(|path| {
                                // Apply only to descendants: an explicit root still uses
                                // signature detection even when its suffix is misleading.
                                let keep =
                                    path.extension()
                                        .and_then(|s| s.to_str())
                                        .is_some_and(|ext| {
                                            self.config().is_some_and(|cfg| {
                                                cfg.extraction.recursion.keep_extensions.iter().any(
                                                    |suffix| {
                                                        ext.eq_ignore_ascii_case(
                                                            suffix.trim_start_matches('.'),
                                                        )
                                                    },
                                                )
                                            })
                                        });
                                !keep && !consumed.contains(path)
                            });
                            queue.children(
                                depth,
                                outputs,
                                (Some(report.candidate.path.clone()), volumes),
                            );
                        }
                        all.push(report);
                    }
                }
            }
            let mut removed = HashSet::new();
            if !self.control.token.is_cancelled()
                && all[start..].iter().all(|r| {
                    // A root selection protects the external source, not a
                    // completely decoded child owned by this invocation.
                    (!r.selected || r.candidate.depth == 0)
                        && r.incremental == 0
                        && matches!(
                            r.status.as_str(),
                            "extracted"
                                | "incremental"
                                | "not_archive"
                                | "business_container"
                                | "batch_duplicate"
                        )
                })
            {
                if all[start..].iter().any(|r| r.selected) {
                    sources_to_recycle.retain(|(_, nested)| *nested);
                }
                self.recycle(sources_to_recycle, &mut removed).await;
            }
            if !expanded.is_empty() {
                for member in all[start..]
                    .iter_mut()
                    .flat_map(|r| r.manifest.iter_mut().flatten())
                {
                    if let Some(path) = member.output.as_ref().filter(|p| expanded.contains(*p)) {
                        member.deliver = false;
                        member.present = !removed.contains(path);
                    }
                }
            }
        }
        all.retain(|r| r.status != "not_archive");
        let status = if self.control.token.is_cancelled() {
            "cancelled"
        } else if all.iter().any(|r| r.status == "waiting_user") {
            "waiting_user"
        } else if all.iter().any(|r| r.status == "partial")
            || (all.iter().any(|r| r.status == "failed") && all.iter().any(|r| r.written > 0))
        {
            "partial"
        } else if all.iter().any(|r| r.status == "failed") {
            "failed"
        } else {
            "completed"
        };
        self.batch.manager.finish(&self.root, status);
        all
    }

    async fn recycle(&self, sources: Vec<(SourceSnapshot, bool)>, removed: &mut HashSet<PathBuf>) {
        let nested_policy = self.batch.engine.nested_cleanup.unwrap_or_else(|| {
            self.config().map_or(config::Cleanup::Keep, |c| {
                c.extraction.cleanup.nested_archives
            })
        });
        let root_policy = self
            .config()
            .map_or(config::Cleanup::Keep, |c| c.extraction.cleanup.sources);
        if sources.iter().any(|(source, _)| !source.unchanged()) {
            self.warn("source group changed; original files preserved");
            return;
        }
        for (source, nested) in sources {
            let action = if nested {
                nested_policy
            } else if self.batch.engine.recycle_sources && root_policy == config::Cleanup::Keep {
                config::Cleanup::Trash
            } else {
                root_policy
            };
            if action == config::Cleanup::Keep || self.control.token.is_cancelled() {
                continue;
            }
            let path = source.path.clone();
            let recycle = self.batch.engine.archive_recycler.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                if !source.unchanged() {
                    return Err(io::Error::other("source changed"));
                }
                if action == config::Cleanup::Delete {
                    fs::remove_file(&source.path)
                } else {
                    recycle(source.path)
                }
            })
            .await;
            match outcome {
                Ok(Ok(())) => {
                    if nested && self.batch.engine.report_manifest {
                        removed.insert(path);
                    }
                }
                Ok(Err(e)) => self.warn(format!("source preserved: {}: {e}", path.display())),
                Err(e) => self.warn(format!("source recycling failed: {e}")),
            }
        }
    }

    fn failure(&self, candidate: ExtractionCandidate, error: SmartZipError) -> CandidateOutcome {
        if matches!(error, SmartZipError::Cancelled) {
            return (ArchiveResult::new(candidate, "cancelled"), vec![], vec![]);
        }
        self.events
            .push(TaskEvent::failed(self.batch.task.clone(), &error));
        let mut report = ArchiveResult::new(candidate, "failed");
        report.error_category = Some(error.category().into());
        report.error = Some(error.to_string());
        if let SmartZipError::PayloadRequired { payloads } = error {
            report.payloads = payloads;
        }
        (report, vec![], vec![])
    }

    async fn process(
        &self,
        original: &ExtractionCandidate,
        nested_volumes: Option<&RefCell<VolumeResolver>>,
    ) -> Result<Vec<CandidateOutcome>> {
        self.running(original, "detecting");
        self.control.ready().await?;
        let mut candidate = original.clone();
        if candidate.depth > 0 {
            self.validate_child(&candidate.path)?;
        }
        let metadata = fs::metadata(&candidate.path).map_err(|e| io_at(&candidate.path, e))?;
        if !metadata.is_file() {
            return Err(io_at(
                &candidate.path,
                io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"),
            ));
        }
        let root = candidate.depth == 0;
        if let Some(group) = self
            .batch
            .engine
            .explicit_volumes
            .as_deref()
            .filter(|_| root)
        {
            group.validate_root(std::slice::from_ref(&candidate.path))?;
            return self
                .try_variant(
                    group.prepare(candidate),
                    false,
                    None,
                    None,
                    OpenRoot::Direct,
                )
                .await
                .map(|result| vec![result]);
        }
        let requested = self.batch.engine.payload.as_deref().filter(|_| root);
        let file = fs::File::open(&candidate.path).map_err(|e| io_at(&candidate.path, e))?;
        let header =
            crate::detect::probe_header(self.batch.scan_budget.reader(file), metadata.len())
                .map_err(crate::budget::scan_error)?;
        if let Some((format, 0)) = &header {
            candidate.detected_format = Some(format.clone());
        }
        let mut variants = Vec::new();
        let mut ambiguous = false;
        let mut last_error = None;
        if (root
            && (self.batch.request.inputs.len() > 1
                || self
                    .batch
                    .engine
                    .run_policy
                    .as_deref()
                    .is_none_or(crate::CompiledRunPolicy::discover_roots)))
            || nested_volumes.is_some()
                && (has_volume_ordinal(&candidate.path)
                    || matches!(
                        candidate.detected_format,
                        Some(ArchiveFormat::Zip | ArchiveFormat::Rar)
                    ))
        {
            let mut resolver = nested_volumes.unwrap_or(&self.batch.volumes).borrow_mut();
            match resolver.prepare(candidate.clone()) {
                resolved @ VolumePreparation::Resolved { .. } => variants.push(resolved),
                VolumePreparation::GroupingAmbiguous {
                    candidate,
                    hypotheses,
                } => {
                    ambiguous = true;
                    for hypothesis in hypotheses {
                        if let Some(set) = hypothesis.trial_set {
                            variants.push(resolver.prepare_resolution(
                                candidate.clone(),
                                VolumeResolution::ResolvedWithWarnings {
                                    set,
                                    warnings: hypothesis.warnings,
                                },
                            ));
                        }
                    }
                    if variants.is_empty() {
                        last_error = Some(SmartZipError::AmbiguousVolumes {
                            path: candidate.path.clone(),
                            detail: "no complete volume grouping".into(),
                        });
                    }
                }
                VolumePreparation::Incomplete { candidate, problem } => {
                    self.warn(format!("{}: {}", candidate.path.display(), problem.reason));
                    last_error = Some(SmartZipError::IncompleteVolumes {
                        path: candidate.path,
                        detail: problem.reason,
                    });
                }
                VolumePreparation::Single(_) => {}
            }
        }
        use smartzip_sdk::ScanScope;
        let policy = self.batch.engine.run_policy.as_deref().map_or_else(
            || self.batch.request.embedded_scan_mode.into(),
            |p| p.embedded(root),
        );
        if requested.is_some() && (!variants.is_empty() || policy.scope == ScanScope::Off) {
            return Err(SmartZipError::StaleCatalog);
        }
        if !variants.is_empty() {
            let mut credential = None;
            let mut tried = HashSet::new();
            loop {
                let mut needs_password = false;
                for (i, variant) in variants.iter().enumerate() {
                    match self
                        .try_variant(
                            variant.clone(),
                            ambiguous,
                            None,
                            credential.as_ref(),
                            OpenRoot::Direct,
                        )
                        .await
                    {
                        Ok(result) => {
                            if ambiguous {
                                self.warn(format!("volume hypothesis {} verified", i + 1));
                            }
                            return Ok(vec![result]);
                        }
                        Err(error) if fallback(&error) => {
                            needs_password |= password_error(&error);
                            if ambiguous {
                                self.warn(format!("volume hypothesis {} rejected: {error}", i + 1));
                            }
                            last_error = Some(error);
                        }
                        Err(error) => return Err(error),
                    }
                }
                if !ambiguous || !needs_password {
                    break;
                }
                credential = self.prompt_password(&candidate.path).await;
                if credential
                    .as_ref()
                    .is_none_or(|p| !tried.insert(p.value.clone()))
                {
                    break;
                }
            }
        }

        // Never retry a known part as a standalone archive: 7-Zip's
        // Split handler would publish an incomplete byte copy as a success.
        // A non-archive carrier may still have a valid embedded payload.
        let unresolved_group = last_error.is_some();
        if unresolved_group && (header.is_some() || !variants.is_empty()) {
            return Err(last_error.unwrap());
        }

        // A member index (including per-index name rules) is local to one
        // catalog. Always resolve that catalog before trying a native decoder:
        // it may report success on just the last ZIP of a multi-root carrier.
        let scoped = root
            && (requested.is_some()
                || self.batch.engine.plan_options.indexed()
                || self.batch.engine.catalog_id.is_some()
                || matches!(
                    self.batch.request.encoding_mode,
                    smartzip_core::EncodingMode::PerMember(_)
                ));
        let direct_first = candidate.detected_format.is_some()
            && (policy.scope == ScanScope::Off
                || (policy.scope == ScanScope::Auto
                    && !scoped
                    && candidate.detected_format != Some(ArchiveFormat::Tar)));
        let mut direct_attempted = false;
        if direct_first {
            direct_attempted = true;
            let extent = if policy.scope == ScanScope::Off {
                OpenRoot::Direct
            } else {
                OpenRoot::CheckExtent(metadata.len())
            };
            match self
                .try_variant(
                    VolumePreparation::Single(candidate.clone()),
                    false,
                    None,
                    None,
                    extent,
                )
                .await
            {
                Ok(result) => return Ok(vec![result]),
                Err(SmartZipError::EmbeddedArchiveAmbiguous { .. }) => direct_attempted = false,
                Err(SmartZipError::BackendProtocolError { backend, .. })
                    if backend == "native-name-view" && policy.scope != ScanScope::Off =>
                {
                    direct_attempted = false
                }
                Err(error) if fallback(&error) => last_error = Some(error),
                Err(error) => return Err(error),
            }
        }
        if policy.scope != ScanScope::Off {
            let discovery = self
                .read_plan(&candidate.path, [candidate.path.as_path()], "scan")
                .run(
                    &self.control,
                    Discovery::scan(
                        &candidate.path,
                        self.batch.scanner.clone(),
                        self.batch.scan_budget.clone(),
                        self.control.token.clone(),
                    ),
                )
                .await?;
            if scoped {
                if let Some(choice) = discovery.single(requested)?.filter(|_| requested.is_some()) {
                    let resolved = crate::payload::bind(candidate, choice, discovery.length, true);
                    return self
                        .try_variant(
                            VolumePreparation::Single(resolved),
                            false,
                            None,
                            None,
                            OpenRoot::Scanned(choice),
                        )
                        .await
                        .map(|one| vec![one]);
                }
            }
            // A failed whole-file open did not try a narrower physical
            // root. Keep its report alongside siblings instead of losing it.
            let already_tried = direct_attempted
                && matches!(discovery.payloads.as_slice(),
                [one] if one.offset == 0 && one.size.unwrap_or(discovery.length) == discovery.length);
            if !already_tried && !discovery.findings.is_empty() {
                return self
                    .extract_payloads(candidate, discovery, policy.action)
                    .await;
            }
        }
        if unresolved_group {
            return Err(last_error.unwrap());
        }
        if !direct_attempted && (root || candidate.detected_format.is_some()) {
            match self
                .try_variant(
                    VolumePreparation::Single(candidate.clone()),
                    false,
                    None,
                    None,
                    OpenRoot::Direct,
                )
                .await
            {
                Ok(result) => return Ok(vec![result]),
                Err(error) if fallback(&error) => {
                    if last_error.is_none() || password_error(&error) {
                        last_error = Some(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        if let Some(error) = last_error {
            return Err(error);
        }
        Ok(vec![(
            ArchiveResult::new(candidate, "not_archive"),
            vec![],
            vec![],
        )])
    }

    async fn extract_payloads(
        &self,
        candidate: ExtractionCandidate,
        discovery: Discovery,
        mode: EmbeddedScanMode,
    ) -> Result<Vec<CandidateOutcome>> {
        let Discovery {
            findings,
            mut payloads,
            length,
        } = discovery;
        let decision = crate::embedded::select_embedded_action(
            length,
            &findings,
            mode,
            crate::format_from_extension(&candidate.path).is_some(),
        );
        let mut selected = (mode == EmbeddedScanMode::Largest)
            .then_some(decision.selected_index)
            .flatten();
        if decision.action == smartzip_core::DetectionAction::AskUser {
            let Some(prompt) = self.batch.interaction.embedded.filter(|_| {
                self.config()
                    .is_none_or(|c| c.interaction.mode != config::InteractionMode::Never)
            }) else {
                return Err(SmartZipError::PayloadRequired { payloads });
            };
            self.stage("waiting_user", "embedded payload");
            selected = match tokio::select! {
                _ = self.control.token.cancelled() => return Err(SmartZipError::Cancelled),
                choice = prompt.prompt(&candidate.path, &decision) => choice,
            } {
                EmbeddedSelectionChoice::Skip => {
                    return Ok(vec![(
                        ArchiveResult::new(candidate, "skipped_embedded"),
                        vec![],
                        vec![],
                    )])
                }
                EmbeddedSelectionChoice::Extract => decision.selected_index,
                EmbeddedSelectionChoice::Index(index) => Some(index),
                EmbeddedSelectionChoice::ExtractAll => None,
            };
        }
        let partial = selected.is_some() && payloads.len() > 1;
        if let Some(index) = selected {
            let chosen = payloads.get(index).ok_or(SmartZipError::StaleCatalog)?;
            payloads = vec![chosen.clone()];
        }
        let multiple = payloads.len() > 1;
        if multiple && candidate.depth == 0 {
            self.batch
                .engine
                .plan_options
                .validate_destination(payloads.len())?;
        }
        let mut outputs = Vec::with_capacity(payloads.len());
        for (index, choice) in payloads.iter().enumerate() {
            let mut payload =
                crate::payload::bind(candidate.clone(), choice, length, multiple || partial);
            if multiple {
                payload.relative_path = suffixed(&candidate.relative_path, index + 1);
            }
            if payload.source == CandidateSource::EmbeddedFinding {
                self.events.push(TaskEvent {
                    task_id: self.batch.task.clone(),
                    kind: TaskEventKind::EmbeddedArchiveSelected {
                        offset: choice.offset,
                        size: choice.size,
                        format: choice.format.clone(),
                        reason: decision.reason.clone(),
                    },
                });
            }
            match self
                .try_variant(
                    VolumePreparation::Single(payload.clone()),
                    false,
                    multiple.then_some(Placement::SeparateChild),
                    None,
                    OpenRoot::Scanned(choice),
                )
                .await
            {
                Ok(mut result) => {
                    result.0.selected |= partial;
                    outputs.push(result)
                }
                Err(error) => outputs.push(self.failure(payload, error)),
            }
        }
        Ok(outputs)
    }

    fn validate_child(&self, path: &Path) -> Result<()> {
        if !self
            .batch
            .children
            .borrow()
            .get(path)
            .is_some_and(|child| child.snapshot.unchanged())
        {
            return Err(io_at(
                path,
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "nested source changed or not authorized by this layer",
                ),
            ));
        }
        Ok(())
    }

    async fn try_variant(
        &self,
        preparation: VolumePreparation,
        ambiguous: bool,
        placement: Option<Placement>,
        credential: Option<&PasswordCandidate>,
        opened: OpenRoot<'_>,
    ) -> Result<CandidateOutcome> {
        let root = preparation.candidate().depth == 0;
        let complete_selection = match &preparation {
            VolumePreparation::Resolved { set, warnings, .. } => {
                !warnings.contains(&crate::volumes::VolumeWarning::UnverifiedLength)
                    && (set.format == ArchiveFormat::Rar
                        || set.expected_volume_count.is_some()
                        || set.expected_logical_size.is_some()
                        || set.zip_kind == Some(crate::volumes::ZipSplitKind::Raw))
            }
            VolumePreparation::Single(_) => true,
            _ => false,
        };
        let (candidate, volume, paths) = match preparation {
            VolumePreparation::Single(candidate) => {
                let paths = vec![candidate.path.clone()];
                (candidate, None, paths)
            }
            VolumePreparation::Resolved {
                candidate,
                archive_path,
                set,
                warnings,
                input,
            } => {
                for warning in warnings {
                    self.warn(format!("volume grouping: {warning}"));
                }
                (
                    candidate,
                    Some((archive_path, input)),
                    set.members.into_iter().map(|m| m.path).collect(),
                )
            }
            _ => unreachable!(),
        };
        if (!root
            || self
                .batch
                .engine
                .run_policy
                .as_ref()
                .is_some_and(|policy| policy.charge_roots))
            && !self
                .batch
                .budget
                .reserve_nested(self.batch.request.limits.max_nested_candidates)
        {
            return Err(crate::budget::exceeded("nested candidate budget exceeded"));
        }
        if !root {
            for part in &paths {
                if part != &candidate.path {
                    self.validate_child(part)?;
                }
            }
        }
        let snapshots: Vec<_> = paths
            .iter()
            .filter_map(|p| SourceSnapshot::capture(p).ok())
            .collect();
        let prepared = prepare_resolved_archive(
            &candidate,
            volume,
            &paths,
            match &self.batch.request.encoding_mode {
                smartzip_core::EncodingMode::PerMember(_) if !root => {
                    smartzip_core::EncodingMode::Auto
                }
                mode => mode.clone(),
            },
            self.batch.history,
            self.batch.engine.run_policy.as_deref(),
        )?;
        if !ambiguous {
            if let Some(result) = self.duplicate(&prepared, &paths).await? {
                return Ok(result);
            }
        }
        let context = Arc::new(
            self.context
                .as_ref()
                .clone()
                .with_archive_input(prepared.input.clone())
                .with_pause(self.control.pause.subscribe()),
        );
        let options = self.batch.engine.run_policy.as_ref().map(|policy| {
            crate::run_policy::PolicyEncodingPrompter {
                policy,
                delegate: self.batch.interaction.encoding,
            }
        });
        let prompter = options
            .as_ref()
            .map(|p| p as &dyn crate::InteractiveEncodingPrompter)
            .or(self.batch.interaction.encoding);
        if let Some(assessment) = &prepared.zip_encoding_assessment {
            self.events.push(TaskEvent {
                task_id: self.batch.task.clone(),
                kind: TaskEventKind::EncodingDetected(assessment.detected.clone()),
            });
            if !assessment.suspicious_reasons.is_empty() {
                self.warn(format!(
                    "uncertain filename encoding: {}",
                    assessment.suspicious_reasons.join(", ")
                ));
            }
        }
        let encoding = tokio::select! {
            _ = self.control.token.cancelled() => return Err(SmartZipError::Cancelled),
            result = resolve_encoding_mode(&candidate.path, &prepared, prompter) => result?,
        };
        let Some(encoding) = encoding else {
            return Ok((
                ArchiveResult::new(candidate, "skipped_encoding"),
                vec![],
                vec![],
            ));
        };
        let known: Vec<_> = prepared
            .known_hit
            .as_ref()
            .into_iter()
            .flat_map(|hit| &hit.password_ids)
            .filter_map(|id| self.batch.passwords.candidate_by_id(*id).ok().flatten())
            .collect();
        let mut attempts = self.batch.passwords.order_candidates(
            &self.batch.password_candidates,
            known.first(),
            &self.batch.recent.borrow(),
        );
        if known.len() > 1 {
            let position = attempts
                .iter()
                .position(|p| p.value == known[0].value)
                .map_or(0, |i| i + 1);
            for password in known.into_iter().skip(1).rev() {
                attempts.retain(|p| p.value != password.value);
                attempts.insert(position.min(attempts.len()), password);
            }
        }
        if let Some(credential) = credential {
            attempts.insert(0, credential.clone());
        }
        let (listing, header_password) = self
            .list(&prepared, &encoding, &attempts, &context, !ambiguous)
            .await?;
        match opened {
            OpenRoot::Scanned(choice) => crate::payload::verify(&candidate.path, choice)?,
            OpenRoot::CheckExtent(length) if crate::payload::needs_discovery(&listing, length) => {
                return Err(SmartZipError::EmbeddedArchiveAmbiguous {
                    path: candidate.path,
                    count: 1,
                });
            }
            _ => {}
        }
        let catalog_id = listing
            .entries
            .first()
            .and_then(|e| e.native.as_ref())
            .map(|n| n.reference.catalog_id.clone());
        if let Some(approval) = self.batch.engine.approved_roots.as_ref().filter(|_| root) {
            approval.root(catalog_id.as_deref())?;
        }
        if let Some(expected) = self.batch.engine.catalog_id.as_ref().filter(|_| root) {
            if catalog_id.as_ref() != Some(expected) {
                return Err(SmartZipError::StaleCatalog);
            }
        }
        if listing.entries.is_empty() && listing.physical.size.is_none() {
            return Err(SmartZipError::CorruptedArchive {
                path: candidate.path,
                detail: "native open returned neither a catalog member nor a physical archive size"
                    .into(),
            });
        }
        let validated_passwords = if ambiguous {
            // Test even members omitted by an explicit selection or incremental policy.
            self.verify_volume_variant(
                &prepared,
                &listing,
                &encoding,
                header_password.as_ref(),
                &attempts,
                &context,
            )
            .await?
        } else {
            Vec::new()
        };
        for password in validated_passwords.iter().rev() {
            attempts.retain(|p| p.value != password.value);
            attempts.insert(0, password.clone());
        }
        let authenticated_ids: Vec<_> = header_password
            .iter()
            .chain(validated_passwords.iter().filter(|p| {
                header_password
                    .as_ref()
                    .is_none_or(|header| header.value != p.value)
            }))
            .filter_map(|p| self.remember_password(p))
            .collect();
        self.remember_archive_passwords(&prepared, &authenticated_ids);
        if ambiguous {
            if let Some(result) = self.duplicate(&prepared, &paths).await? {
                return Ok(result);
            }
        }
        if !root
            && !self
                .config()
                .is_some_and(|c| c.extraction.recursion.extract_business_containers)
            && listing.format == Some(ArchiveFormat::Zip)
            && crate::container::classify_zip_listing(
                &listing
                    .entries
                    .iter()
                    .map(|e| e.path.to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
                true,
            )
            .is_some()
        {
            return Ok((
                ArchiveResult::new(candidate, "business_container"),
                vec![],
                vec![],
            ));
        }
        let encoding_label =
            applied_encoding_label(&encoding, prepared.zip_encoding_assessment.as_ref());
        let confirmed = matches!(
            self.batch.request.encoding_mode,
            smartzip_core::EncodingMode::Override(_)
        );
        let listing_physical = listing.physical.clone();
        let placement = placement.unwrap_or_else(|| {
            self.batch
                .children
                .borrow()
                .get(&candidate.path)
                .map(|child| child.placement(paths.len()))
                .unwrap_or_default()
        });
        let attempt = self
            .extract_members(
                &candidate,
                placement,
                &prepared.archive_path,
                &paths,
                listing,
                encoding,
                attempts,
                header_password,
                &validated_passwords,
                &context,
            )
            .await?;
        let (mut result, outputs) = attempt;
        self.remember_archive_passwords(&prepared, &result.password_ids);
        for id in authenticated_ids {
            if !result.password_ids.contains(&id) {
                result.password_ids.push(id);
            }
        }
        result.catalog_id = catalog_id;
        if root {
            result.payload = self.batch.engine.payload.clone();
            result.selected |= result.payload.is_some();
        }
        result.encoding = Some(encoding_label);
        result.encoding_confirmed = confirmed;
        result.sample_hash = prepared.sample_hash.clone();
        result.sample_size = prepared.sample_size;
        result.volumes = paths.clone();
        // Update long-lived history only for a complete logical archive, independently of task logs.
        if !result.selected
            && (result.incremental == 0
                || result.incremental_basis.as_deref() != Some("path_and_size"))
            && matches!(result.status.as_str(), "extracted" | "incremental")
        {
            if let Some(history) = self.batch.history {
                if let (Some(hash), Some(size)) =
                    (prepared.sample_hash.as_deref(), prepared.sample_size)
                {
                    if let Some(encoding) = result.encoding.as_deref().filter(|_| confirmed) {
                        history.remember_archive_encoding(KnownArchiveEncoding {
                            sample_hash: hash,
                            size,
                            encoding,
                        });
                    }
                    history.record_archive_success(hash, size, result.output.as_deref());
                }
            }
        }
        result.physical = listing_physical;
        // A generic numbered stream can end before the last selected part.
        // A successful decoder is not evidence that each file belongs to it.
        let eligible = complete_selection
            && !result.selected
            && result.incremental == 0
            && (root
                || paths.iter().all(|p| {
                    self.batch
                        .children
                        .borrow()
                        .get(p)
                        .is_some_and(|child| child.written && child.snapshot.unchanged())
                }))
            && result.status == "extracted"
            && result.written > 0
            && !result.physical.offset.is_some_and(|offset| offset != 0)
            && !result.physical.tail_size.is_some_and(|tail| tail != 0)
            && candidate.source != CandidateSource::EmbeddedFinding
            && snapshots.len() == paths.len();
        let sources = if eligible {
            snapshots.into_iter().map(|s| (s, !root)).collect()
        } else {
            vec![]
        };
        if matches!(result.status.as_str(), "extracted" | "incremental") && paths.len() > 1 {
            self.batch.manager.selected(&self.root, paths);
        }
        Ok((result, outputs, sources))
    }

    async fn duplicate(
        &self,
        prepared: &crate::types::PreparedArchive,
        paths: &[PathBuf],
    ) -> Result<Option<CandidateOutcome>> {
        if self.batch.request.force {
            return Ok(None);
        }
        let policy = self
            .config()
            .map_or(DuplicatePolicy::Ask, |c| c.extraction.reuse.history);
        if policy == DuplicatePolicy::Extract {
            return Ok(None);
        }
        let Some((hash, size)) = prepared.sample_hash.as_deref().zip(prepared.sample_size) else {
            return Ok(None);
        };
        let Some(history) = self.batch.history else {
            return Ok(None);
        };
        let remote = if policy == DuplicatePolicy::Ask {
            history.remote_success(hash, size)
        } else {
            None
        };
        let (last_success_at, output, remote_device) = if let Some(entry) = remote {
            (
                entry.finished_at,
                entry.output_path.map(Into::into),
                Some(entry.device),
            )
        } else if let Some((time, path)) = history.previous_success(hash, size) {
            (time, path, None)
        } else {
            return Ok(None);
        };
        let mut duplicate = DuplicateArchive {
            path: prepared.candidate.path.clone(),
            last_success_at,
            output,
            remote_device,
            basis: "sample_hash_and_size".into(),
            pending: policy == DuplicatePolicy::Ask,
        };
        if policy == DuplicatePolicy::Ask {
            if let Some(prompt) = self.batch.interaction.duplicate {
                self.stage("waiting_user", "history duplicate");
                let mut batch = tokio::select! {
                    _ = self.control.token.cancelled() => return Err(SmartZipError::Cancelled),
                    state = self.batch.duplicate_choice.lock() => state,
                };
                let extract = if let Some(extract) = *batch {
                    extract
                } else {
                    use crate::DuplicateChoice;
                    match tokio::select! {
                        _ = self.control.token.cancelled() => return Err(SmartZipError::Cancelled),
                        answer = prompt.prompt(&duplicate) => answer,
                    } {
                        DuplicateChoice::Extract => true,
                        DuplicateChoice::Skip => false,
                        DuplicateChoice::ExtractAll => {
                            *batch = Some(true);
                            true
                        }
                        DuplicateChoice::SkipAll => {
                            *batch = Some(false);
                            false
                        }
                    }
                };
                if extract {
                    return Ok(None);
                }
                duplicate.pending = false;
            }
        }
        let mut report = ArchiveResult::new(
            prepared.candidate.clone(),
            if duplicate.pending {
                "waiting_user"
            } else {
                "history_duplicate"
            },
        );
        report.duplicate = Some(duplicate);
        report.volumes = paths.to_vec();
        Ok(Some((report, vec![], vec![])))
    }

    fn remember_password(&self, password: &PasswordCandidate) -> Option<i64> {
        let id = self
            .batch
            .passwords
            .record_success(password)
            .unwrap_or_else(|error| {
                self.warn(format!("password history: {error}"));
                None
            });
        self.batch.passwords.remember_batch(
            &mut self.batch.recent.borrow_mut(),
            &password.value,
            id,
        );
        id
    }

    fn remember_archive_passwords(&self, prepared: &crate::types::PreparedArchive, ids: &[i64]) {
        if ids.is_empty() {
            return;
        }
        if let (Some(history), Some(hash), Some(size)) = (
            self.batch.history,
            prepared.sample_hash.as_deref(),
            prepared.sample_size,
        ) {
            history.record_archive_passwords(hash, size, ids);
        }
    }

    async fn verify_volume_variant(
        &self,
        prepared: &crate::types::PreparedArchive,
        listing: &ArchiveListing,
        encoding: &smartzip_core::EncodingMode,
        header: Option<&PasswordCandidate>,
        passwords: &[PasswordCandidate],
        context: &Arc<TaskExecutionContext>,
    ) -> Result<Vec<PasswordCandidate>> {
        use smartzip_archive::integrity::{BackendDiagnosticDetail, TestFailure};
        let context = header.map_or_else(
            || context.as_ref().clone(),
            |p| {
                context
                    .as_ref()
                    .clone()
                    .with_header_password(Arc::from(p.value.as_str()))
            },
        );
        let mut tried = HashSet::new();
        let mut proven = Vec::new();
        let encrypted = |index| {
            listing
                .entries
                .native(index)
                .is_some_and(|n| n.encrypted == Some(true))
        };
        let mut pending: HashSet<_> = listing
            .entries
            .iter()
            .filter(|e| !e.is_dir)
            .filter_map(|e| e.native.as_ref().map(|n| n.reference.index))
            .collect();
        let storage = self.read_plan(
            &prepared.candidate.path,
            archive_paths(&prepared.input),
            "verify_volumes",
        );
        for password in header
            .into_iter()
            .map(Some)
            .chain(std::iter::once(None))
            .chain(passwords.iter().map(Some))
        {
            if !tried.insert(password.map(|p| p.value.as_str())) {
                continue;
            }
            self.running(&prepared.candidate, "checking_volumes");
            let result = storage
                .decode(&self.control, None, |pause| {
                    self.batch.backend.test_with_context(
                        smartzip_archive::TestRequest {
                            archive: prepared.archive_path.clone(),
                            format: listing.format.clone(),
                            encoding: encoding.clone(),
                            password: password.map(|p| p.value.clone()),
                        },
                        Arc::new(
                            context
                                .clone()
                                .with_pause(pause)
                                .with_park_signal(self.control.parked.clone()),
                        ),
                    )
                })
                .await??;
            if result.ok {
                return Ok(password
                    .filter(|_| result.encrypted == Some(true))
                    .cloned()
                    .into_iter()
                    .collect());
            }
            match &result.diagnostics.detail {
                BackendDiagnosticDetail::Native { report } => {
                    // Mixed credentials are exceptional. Only combine positive per-item
                    // evidence across runs with no unrelated or archive-wide error.
                    if !pending.is_empty()
                        && report.hresult == 0
                        && report.flags.errors.unwrap_or(0) == 0
                        && report.stream_errors.is_empty()
                        && report.extra_results.is_empty()
                        && report.items.iter().all(|item| {
                            item.result == 0
                                || item.result == 9
                                || (matches!(item.result, 2 | 3) && encrypted(item.index))
                        })
                    {
                        let mut authenticated = false;
                        for item in report.items.iter().filter(|i| i.result == 0) {
                            pending.remove(&item.index);
                            authenticated |= encrypted(item.index);
                        }
                        if let Some(password) = password.filter(|_| authenticated) {
                            proven.push(password.clone());
                        }
                        if pending.is_empty() {
                            return Ok(proven);
                        }
                    }
                    if let Some(error) = report.stream_errors.first() {
                        if result.diagnostics.failure != Some(TestFailure::MissingVolume) {
                            return Err(io_at(
                                &prepared.input.path,
                                std::io::Error::other(error.message.clone()),
                            ));
                        }
                    }
                }
                _ => {}
            }
            if !matches!(
                result.diagnostics.failure,
                Some(
                    TestFailure::PasswordRequired
                        | TestFailure::PasswordRejected
                        | TestFailure::PasswordIndeterminate
                )
            ) {
                return Err(SmartZipError::CorruptedArchive {
                    path: prepared.input.path.clone(),
                    detail: format!("volume verification: {:?}", result.diagnostics.detail),
                });
            }
        }
        Err(SmartZipError::PasswordIndeterminate {
            path: prepared.input.path.clone(),
        })
    }

    async fn list(
        &self,
        prepared: &crate::types::PreparedArchive,
        encoding: &smartzip_core::EncodingMode,
        passwords: &[PasswordCandidate],
        context: &Arc<TaskExecutionContext>,
        may_prompt: bool,
    ) -> Result<(ArchiveListing, Option<PasswordCandidate>)> {
        let mut current = None;
        let mut attempts = passwords.iter().filter(|p| !p.value.is_empty()).cloned();
        let mut tried = HashSet::new();
        let mut format = prepared.candidate.detected_format.clone();
        let storage = self.read_plan(
            &prepared.candidate.path,
            archive_paths(&prepared.input),
            "list",
        );
        loop {
            self.running(
                &prepared.candidate,
                if current.is_some() {
                    "checking_password"
                } else {
                    "reading_catalog"
                },
            );
            let request = ListRequest {
                names: prepared.zip_names.get().cloned().flatten(),
                archive: prepared.archive_path.clone(),
                format: format.clone(),
                encoding: encoding.clone(),
                password: current
                    .as_ref()
                    .map(|p: &PasswordCandidate| p.value.clone()),
            };
            let result = storage
                .run(
                    &self.control,
                    self.batch
                        .backend
                        .list_with_context(request, context.clone()),
                )
                .await;
            match result {
                Ok(listing) => {
                    let header_password = current.filter(|_| listing.header_password_verified);
                    return Ok((listing, header_password));
                }
                Err(error) if password_error(&error) => {
                    current = attempts.next().or({
                        // The historical empty candidate is an actual empty string; native can distinguish it from no password.
                        passwords
                            .iter()
                            .find(|p| p.value.is_empty() && !tried.contains(""))
                            .cloned()
                    });
                    if current.is_none() && may_prompt {
                        current = self.prompt_password(&prepared.candidate.path).await;
                    }
                    if current
                        .as_ref()
                        .is_none_or(|p| !tried.insert(p.value.clone()))
                    {
                        return Err(error);
                    }
                }
                Err(error) if format.is_some() && fallback(&error) => {
                    format = None;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn prompt_password(&self, path: &Path) -> Option<PasswordCandidate> {
        if !self.batch.passwords.allows_prompt()
            || self
                .config()
                .is_some_and(|c| c.interaction.mode == config::InteractionMode::Never)
        {
            return None;
        }
        let prompt = self.batch.interaction.password?;
        self.stage("waiting_user", "password");
        tokio::select! {
            _ = self.control.token.cancelled() => None,
            result = prompt.prompt(path) => result.map(|value| PasswordCandidate { id: None, value, source: PasswordSource::Manual }),
        }
    }

    fn record(&self, result: &ArchiveResult) {
        let Some(history) = self.batch.history else {
            return;
        };
        if result.status == "not_archive" {
            return;
        }
        let mut details = serde_json::to_value(result).ok();
        if let Some(json) = details.as_mut().and_then(serde_json::Value::as_object_mut) {
            json.remove("manifest");
        }
        let details = details.map(|record| record.to_string());
        history.record_file_extraction(
            self.batch.task,
            FileExtractionRow {
                status: &result.status,
                reason: result.error.as_deref(),
                encoding: result.encoding.as_deref(),
                encoding_corrected: result.encoding_confirmed,
                sample_hash: result.sample_hash.as_deref(),
                file_size: result.sample_size,
                has_password: !result.password_ids.is_empty(),
                password_id: result.password_ids.first().copied(),
                output_path: result.output.as_deref(),
                details_json: details.as_deref(),
                ..FileExtractionRow::detected(
                    &result.candidate.path,
                    result.candidate.embedded_offset,
                )
            },
        );
    }
}

fn password_error(error: &SmartZipError) -> bool {
    matches!(
        error,
        SmartZipError::PasswordRequired { .. }
            | SmartZipError::WrongPassword { .. }
            | SmartZipError::PasswordIndeterminate { .. }
    )
}

fn fallback(error: &SmartZipError) -> bool {
    matches!(
        error,
        SmartZipError::UnsupportedFormat { .. }
            | SmartZipError::UnsupportedContainer { .. }
            | SmartZipError::CorruptedArchive { .. }
            | SmartZipError::UnsupportedCodec { .. }
    ) || password_error(error)
}

fn io_at(path: &Path, error: io::Error) -> SmartZipError {
    SmartZipError::io(Some(path.into()), error)
}

fn create_output_root(path: &Path) -> Result<PathBuf> {
    fs::create_dir_all(path)
        .and_then(|()| path.canonicalize())
        .map_err(|e| io_at(path, e))
}

fn suffixed(path: &Path, index: usize) -> PathBuf {
    PathBuf::from(format!("{}-{index}", path.to_string_lossy()))
}

fn has_volume_ordinal(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    name.chars().any(|c| {
        c.is_numeric()
            || matches!(
                c,
                '零' | '一'
                    | '二'
                    | '三'
                    | '四'
                    | '五'
                    | '六'
                    | '七'
                    | '八'
                    | '九'
                    | '十'
                    | '百'
                    | '千'
            )
    }) && !crate::volumes::sequence::parse_ordinal_tokens(&name).is_empty()
}
