//! Catalog planning, selected decode and publication.
use super::{
    has_volume_ordinal, io_at, password_error, ChildSource, Lane, Placement, SourceSnapshot,
};
use crate::{
    budget::{ExtractionLimits, TaskBudget, Usage},
    member_output::{self, Names, PlannedMember},
    storage_admission::{archive_paths, IoPlan},
    task_manager::OutputLock,
    types::{ArchiveResult, MemberFailure, MemberResult, NameMapping},
    ExtractionCandidate, OutputCollisionStrategy,
};
use smartzip_archive::{ArchiveListing, EntryKind, ExtractArchiveRequest};
use smartzip_config as config;
use smartzip_core::{
    ArchiveFacts, Result, SmartZipError, TaskEvent, TaskEventKind, TaskExecutionContext,
};
use smartzip_passwords::{PasswordCandidate, PasswordSource};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use smartzip_archive::write::Version;
type Members = BTreeMap<u32, (PlannedMember, Option<Version>)>;

fn candidate_paths<'a>(
    context: &'a TaskExecutionContext,
    sources: &'a [PathBuf],
) -> impl Iterator<Item = &'a Path> {
    context
        .archive_input()
        .into_iter()
        .flat_map(archive_paths)
        .chain(sources.iter().map(PathBuf::as_path))
}

struct LinkDestination {
    mapped: PathBuf,
    kind: EntryKind,
    needs_member: Option<u32>,
}

#[derive(Default)]
struct MetadataTargets {
    directories: Vec<PlannedMember>,
    links: Vec<(PathBuf, PlannedMember)>,
    destinations: HashMap<PathBuf, LinkDestination>,
}

impl MetadataTargets {
    fn destination(
        &mut self,
        logical: PathBuf,
        mapped: &Path,
        kind: EntryKind,
        needs_member: Option<u32>,
    ) {
        self.destinations
            .entry(logical)
            .or_insert_with(|| LinkDestination {
                mapped: mapped.into(),
                kind,
                needs_member,
            });
    }
}

struct Targets {
    _locks: (OutputLock, Option<OutputLock>),
    base: PathBuf,
    output_prefix: PathBuf,
    output_path: PathBuf,
    members: Members,
    metadata: MetadataTargets,
    report: ArchiveResult,
    outputs: Vec<PathBuf>,
    content_files: Option<usize>,
    bound: bool,
    failures: Vec<MemberFailure>,
    pending_conflicts: bool,
}

impl Lane<'_, '_> {
    pub(super) async fn extract_members(
        &self,
        candidate: &ExtractionCandidate,
        placement: Placement,
        archive_path: &Path,
        source_paths: &[PathBuf],
        listing: ArchiveListing,
        encoding: smartzip_core::EncodingMode,
        attempts: Vec<PasswordCandidate>,
        header_password: Option<PasswordCandidate>,
        validated_passwords: &[PasswordCandidate],
        context: &Arc<TaskExecutionContext>,
    ) -> Result<(ArchiveResult, Vec<PathBuf>)> {
        if self
            .config()
            .is_some_and(|c| c.extraction.output.reject_links)
        {
            if let Some(entry) = listing.entries.iter().find(|e| {
                !e.native.as_ref().is_some_and(|n| {
                    matches!(n.kind, EntryKind::File | EntryKind::Directory)
                        && n.link_target.is_none()
                        && n.unix_mode
                            .is_none_or(|m| matches!(m & 0o170000, 0 | 0o040000 | 0o100000))
                })
            }) {
                return Err(SmartZipError::UnsafeArchivePath {
                    entry: entry.path.display().to_string(),
                });
            }
        }
        let Targets {
            _locks,
            base,
            output_prefix,
            output_path,
            members,
            metadata,
            mut report,
            mut outputs,
            content_files,
            bound,
            mut failures,
            pending_conflicts,
        } = self
            .plan_targets(candidate, placement, &listing, source_paths)
            .await?;
        let storage = IoPlan::new(
            |path| self.storage(path),
            candidate_paths(context, source_paths),
            [base.as_path(), output_path.as_path()],
        );
        if !members.is_empty() {
            storage.report(&self.events, self.batch.task, "extract", &candidate.path);
        }
        let publisher = Arc::new(Publisher::new(
            base.clone(),
            &members,
            self.batch.budget.clone(),
            self.batch.request.limits.clone(),
        ));
        let write_policy = super::network_writer::WritePolicy::select(
            storage.primary_write(),
            &self.batch.request.limits,
            members.values().map(|(member, _)| &member.entry),
        );
        let writers = write_policy.writers;
        if !members.is_empty() {
            let (action, reason) = write_policy.description();
            self.events.push(TaskEvent {
                task_id: self.batch.task.clone(),
                kind: TaskEventKind::Decision {
                    stage: "storage_output".into(),
                    action: action.into(),
                    reason,
                    policy_key: "output".into(),
                    source: "storage_probe".into(),
                    detail: None,
                },
            });
        }
        let mut signature_hits = HashSet::new();
        let mut link_payloads = HashMap::new();
        let recursive = self
            .batch
            .request
            .recursion_limit
            .is_none_or(|limit| candidate.depth < limit);
        let context = header_password.as_ref().map_or_else(
            || context.as_ref().clone(),
            |password| {
                context
                    .as_ref()
                    .clone()
                    .with_header_password(Arc::from(password.value.as_str()))
            },
        );
        let header_value = header_password.as_ref().map(|p| p.value.clone());
        let mut attempts: VecDeque<_> = header_password.into_iter().chain(attempts).collect();
        let mut tried = HashSet::new();
        let mut verified = BTreeSet::new();
        let mut member_codes = BTreeMap::new();
        let mut incomplete = HashMap::new();
        let mut latest_error = None;
        let mut successful_passwords = Vec::new();
        let mut retry = false;
        while verified.len() < members.len() && !self.control.token.is_cancelled() {
            let password = loop {
                let next = if let Some(next) = attempts.pop_front() {
                    Some(next)
                } else if tried.is_empty() {
                    Some(PasswordCandidate {
                        id: None,
                        value: String::new(),
                        source: PasswordSource::Empty,
                    })
                } else if retry {
                    self.prompt_password(&candidate.path).await
                } else {
                    None
                };
                match next {
                    Some(p) if tried.insert(p.value.clone()) => break Some(p),
                    Some(_) if !attempts.is_empty() => continue,
                    _ => break None,
                }
            };
            let Some(password) = password else { break };
            let pending: Vec<_> = members
                .iter()
                .filter(|(i, _)| !verified.contains(*i))
                .map(|(_, (m, _))| m.entry.native.as_ref().unwrap().reference.clone())
                .collect();
            let temp = smartzip_archive::safety::private_directory()
                .prefix(".smartzip-")
                .tempdir_in(&base)
                .map_err(|e| io_at(&base, e))?;
            let reservation = self.batch.budget.reserve_attempt();
            let mut attempt_context = context.clone().with_member_results().with_output_budget(
                reservation.output_budget(&self.batch.request.limits, temp.path()),
            );
            {
                let writer = publisher.clone();
                attempt_context =
                    attempt_context.on_verified_member(Arc::new(move |index, staged| {
                        writer.publish(index, staged)
                    }));
            }
            if recursive {
                attempt_context =
                    attempt_context.with_signature_patterns(self.batch.patterns.clone());
            }
            let facts = &ArchiveFacts::default();
            self.running(candidate, "extracting");
            self.events.push(TaskEvent {
                task_id: self.batch.task.clone(),
                kind: TaskEventKind::PasswordTried {
                    candidate_id: password.id,
                },
            });
            let slots = (writers > 1).then(|| Arc::new(tokio::sync::Semaphore::new(writers)));
            let drain = slots.as_deref().map(|s| (s, writers as u32));
            let result = storage
                .decode(&self.control, drain, |pause| async {
                    attempt_context = attempt_context
                        .with_pause(pause)
                        .with_park_signal(self.control.parked.clone())
                        .with_output_sync(write_policy.sync);
                    let pool = if let Some(slots) = &slots {
                        let pool = super::network_writer::Writers::start(&publisher, writers)
                            .map_err(|e| io_at(&base, e))?;
                        attempt_context = pool.attach(attempt_context, slots.clone());
                        Some(pool)
                    } else {
                        None
                    };
                    let result = self
                        .batch
                        .backend
                        .extract_with_facts_and_context(
                            ExtractArchiveRequest {
                                selection: Some(pending),
                                archive: archive_path.to_path_buf(),
                                format: listing.format.clone(),
                                output_dir: temp.path().to_path_buf(),
                                password: (password.source != PasswordSource::Empty
                                    || self.batch.request.password_candidates.include_empty)
                                    .then(|| password.value.clone()),
                                encoding: encoding.clone(),
                            },
                            facts,
                            Arc::new(attempt_context),
                        )
                        .await;
                    if let Some((slots, n)) = drain {
                        let _idle = slots.acquire_many(n).await.expect("writer slots closed");
                        drop(pool); // idle threads; forced future drop also joins before cleanup
                    }
                    result
                })
                .await
                .and_then(|result| result);
            match result {
                Ok(result) => {
                    let Some(outcome) = result.members else {
                        return Err(SmartZipError::BackendProtocolError {
                            backend: "extract".into(),
                            detail: "backend does not report member results".into(),
                        });
                    };
                    let mut usage = publisher.usage(&outcome.verified);
                    if self.batch.engine.keep_incomplete
                        && !self.control.token.is_cancelled()
                        && !outcome.retry_password
                        && outcome
                            .error
                            .as_ref()
                            .is_none_or(|e| e.stream_errors.is_empty())
                    {
                        let failed_writes = publisher.failed_writes();
                        let damaged = outcome
                            .failures
                            .iter()
                            .filter_map(|(&i, &code)| matches!(code, 2 | 3 | 5).then_some(i));
                        for index in damaged.chain(failed_writes) {
                            let Some((member, _)) = members.get(&index) else {
                                continue;
                            };
                            if incomplete.contains_key(&index)
                                || !member.entry.native.as_ref().is_some_and(|n| {
                                    n.kind == EntryKind::File && n.encrypted == Some(false)
                                })
                            {
                                continue;
                            }
                            let previous = incomplete
                                .values()
                                .next()
                                .and_then(|p: &PathBuf| p.parent());
                            match publisher.keep_partial(
                                temp.path(),
                                index,
                                &member.target,
                                previous,
                            ) {
                                Ok(Some((path, size))) => {
                                    usage.files = usage.files.saturating_add(1);
                                    usage.bytes = usage.bytes.saturating_add(size);
                                    incomplete.insert(index, path);
                                }
                                Ok(None) => {}
                                Err(error) => self.warn(format!(
                                    "could not retain incomplete member {index}: {error}"
                                )),
                            }
                        }
                    }
                    retry = outcome.retry_password;
                    latest_error = outcome.error.as_ref().map(|e| e.detail.clone());
                    report.error_category = outcome.error.as_ref().map(|e| e.category.clone());
                    report.backend_error = outcome.error;
                    member_codes.extend(outcome.failures);
                    let authenticated = outcome.verified.iter().any(|idx| {
                        members[idx].0.entry.native.as_ref().unwrap().encrypted == Some(true)
                    });
                    if authenticated
                        && header_value.as_deref() != Some(&password.value)
                        && !validated_passwords
                            .iter()
                            .any(|p| p.value == password.value)
                    {
                        successful_passwords.push(password.clone());
                    }
                    for index in &outcome.verified {
                        let entry = &members[index].0.entry;
                        if entry.native.as_ref().unwrap().kind != EntryKind::File {
                            let path = temp.path().join(index.to_string());
                            match read_link_payload(&path) {
                                Ok(payload) => {
                                    link_payloads.insert(*index, payload);
                                }
                                Err(error) => failures
                                    .push(MemberFailure::from_error(entry, &io_at(&path, error))),
                            }
                        }
                    }
                    verified.extend(outcome.verified.iter().copied());
                    if recursive {
                        match outcome.signature_hits {
                            Some(hits) => signature_hits.extend(hits),
                            None => signature_hits.extend(outcome.verified.iter().copied()),
                        }
                    }
                    let mut reservation = reservation;
                    reservation.commit(usage);
                    if !retry {
                        break;
                    }
                }
                Err(error) if password_error(&error) => {
                    retry = true;
                    report.error_category = Some(error.category().into());
                    latest_error = Some(error.to_string());
                }
                Err(SmartZipError::Cancelled) => break,
                Err(error) if publisher.has_output() => {
                    report.error_category = Some(error.category().into());
                    latest_error = Some(error.to_string());
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        self.running(candidate, "finalizing");
        let published = publisher.take_results();
        for (index, (member, _)) in &members {
            match published.get(index) {
                Some(Ok(_)) => {
                    report.written += 1;
                    let target = base.join(&member.target);
                    if recursive && (signature_hits.contains(index) || has_volume_ordinal(&target))
                    {
                        match SourceSnapshot::capture(&target) {
                            Ok(snapshot) => {
                                self.batch.children.borrow_mut().insert(
                                    target.clone(),
                                    ChildSource {
                                        snapshot,
                                        written: true,
                                        content_files: content_files.filter(|_| {
                                            !crate::planning::system(&member.entry.path)
                                        }),
                                        bound,
                                    },
                                );
                                outputs.push(target.clone());
                            }
                            Err(error) => {
                                failures.push(MemberFailure::from_error(
                                    &member.entry,
                                    &io_at(&target, error),
                                ));
                                continue;
                            }
                        }
                    }
                    record_member(&mut report, &member.entry, Some(&target), "written");
                    add_mapping(
                        &mut report,
                        &member.entry.path,
                        &member.target,
                        &output_prefix,
                    );
                }
                Some(Err(error)) => failures.push(MemberFailure::from_error(&member.entry, error)),
                None if member.entry.native.as_ref().unwrap().kind == EntryKind::SymbolicLink
                    && verified.contains(index) => {}
                None => {
                    let code = member_codes.get(index).copied();
                    let (category, reason) =
                        code.map_or(("incomplete", "member not completed"), native_reason);
                    let mut failure = MemberFailure::for_entry(&member.entry, category, reason);
                    failure.native_code = code;
                    if let Some(stream) = report
                        .backend_error
                        .as_ref()
                        .and_then(|e| e.stream_errors.iter().find(|e| e.index == Some(*index)))
                    {
                        failure.reason.clone_from(&stream.message);
                        if let Some(os_code) = stream.os_code {
                            failure.category =
                                smartzip_core::io_category(&io::Error::from_raw_os_error(os_code))
                                    .into();
                        }
                    }
                    failures.push(failure);
                }
            }
        }
        if !self.control.token.is_cancelled() {
            publish_metadata(
                &publisher,
                metadata,
                &link_payloads,
                &published,
                &mut report,
                &mut failures,
            );
        }
        report.status = if self.control.token.is_cancelled() {
            "cancelled"
        } else if pending_conflicts && report.written == 0 && report.incremental == 0 {
            "skipped_output"
        } else if failures.is_empty() && latest_error.is_none() {
            if report.written == 0 && report.incremental > 0 {
                "incremental"
            } else {
                "extracted"
            }
        } else if report.written > 0 || report.incremental > 0 {
            "partial"
        } else {
            "failed"
        }
        .into();
        report.error = latest_error;
        if let Some(manifest) = &mut report.manifest {
            manifest.extend(failures.iter().map(|failure| MemberResult {
                deliver: false,
                present: false,
                original: failure.path.clone(),
                index: failure.index,
                output: None,
                status: failure.category.clone(),
            }));
        }
        for failure in &mut failures {
            failure.incomplete_path = failure.index.and_then(|index| incomplete.remove(&index));
        }
        report.member_failures = failures;
        report.output = Some(output_path.clone());
        for password in successful_passwords {
            let id = self.remember_password(&password);
            if let Some(id) = id {
                if !report.password_ids.contains(&id) {
                    report.password_ids.push(id);
                }
            }
        }
        if report.written > 0 {
            self.events.push(TaskEvent {
                task_id: self.batch.task.clone(),
                kind: TaskEventKind::OutputCreated { path: output_path },
            });
        }
        if matches!(report.status.as_str(), "failed" | "partial") {
            let message = report
                .error
                .clone()
                .or_else(|| report.member_failures.first().map(|m| m.reason.clone()))
                .unwrap_or_else(|| "member extraction incomplete".into());
            self.events.push(TaskEvent {
                task_id: self.batch.task.clone(),
                kind: TaskEventKind::Failed {
                    error: format!("{}: {message}", candidate.path.display()),
                },
            });
        }
        Ok((report, outputs))
    }

    async fn plan_targets(
        &self,
        candidate: &ExtractionCandidate,
        placement: Placement,
        listing: &ArchiveListing,
        source_paths: &[PathBuf],
    ) -> Result<Targets> {
        use crate::planning::{PlanAction, Planner};
        let mut report = ArchiveResult::new(candidate.clone(), "failed");
        let options = self.batch.engine.options_for(self.batch.request, candidate);
        report.selected = options.filters_content();
        if self.batch.engine.report_manifest {
            report.manifest = Some(Vec::new());
        }
        report.incremental_basis = Some(
            match options.incremental.unwrap_or_default() {
                config::Incremental::Off => "off",
                config::Incremental::Size => "path_and_size",
                config::Incremental::Crc => "path_size_and_crc32",
            }
            .into(),
        );
        let base = if candidate.depth == 0 {
            options.base_for(&candidate.path, &self.batch.base)?
        } else {
            candidate
                .path
                .parent()
                .unwrap_or(&self.batch.base)
                .to_owned()
        };
        let bound = options.name.is_some()
            || options.destination == crate::planning::DestinationIntent::Exact
            || options.independent
            || matches!(placement, Placement::BoundChild | Placement::SeparateChild);
        let recursive = self
            .batch
            .request
            .recursion_limit
            .is_none_or(|limit| candidate.depth < limit);
        let planner = Planner::new(
            listing,
            &candidate.path,
            &candidate.relative_path,
            &base,
            options,
            placement,
        )?;
        let content_files = planner.content_files();
        let turns = self.batch.turns.as_ref().filter(|_| candidate.depth == 0);
        if let Some(turns) = turns {
            turns.wait(self.order, &self.control).await?;
        }
        let key = planner.lock_path();
        let lock = OutputLock::acquire(key.clone(), &self.control).await?;
        let protected: HashSet<_> = self
            .batch
            .protected
            .iter()
            .cloned()
            .chain(
                source_paths
                    .iter()
                    .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone())),
            )
            .collect();
        let prefetch = matches!(self.storage(&base).fs_type(), Some("nfs" | "nfs4"));
        let calculate = |answers: &BTreeMap<u32, config::Conflict>| {
            planner.calculate(&self.batch.reserved.borrow(), &protected, answers, prefetch)
        };
        let mut answers = BTreeMap::new();
        let mut approved = BTreeMap::new();
        let mut plan = calculate(&answers)?;
        if let Some(prompt) = self.batch.interaction.output {
            for row in plan.paths.iter().filter(|r| r.action == PlanAction::Ask) {
                let Some(path) = &row.target else {
                    continue;
                };
                self.stage("waiting_user", "output collision");
                let strategy = tokio::select! {
                    _=self.control.token.cancelled()=>return Err(SmartZipError::Cancelled),
                    answer=prompt.prompt(candidate.path.clone(),path.clone())=>answer,
                };
                answers.insert(
                    row.index,
                    match strategy {
                        OutputCollisionStrategy::Skip => config::Conflict::Skip,
                        OutputCollisionStrategy::Rename => config::Conflict::Rename,
                        OutputCollisionStrategy::Overwrite => {
                            if let Some(version) = plan.overwrite_versions.get(&row.index) {
                                approved.insert(row.index, (path.clone(), version.clone()));
                            }
                            config::Conflict::Overwrite
                        }
                    },
                );
            }
            if !answers.is_empty() {
                plan = calculate(&answers)?;
            }
        }
        let actual_key = Names::new(&base).lock_key(&plan.output);
        // A base lock already excludes every descendant, including independent output directories.
        let other = if !actual_key.starts_with(&key) {
            let lock = OutputLock::acquire(actual_key, &self.control).await?;
            plan = calculate(&answers)?;
            Some(lock)
        } else {
            None
        };
        // A decision is valid for the displayed path and file version only.
        // Earlier answers may also have shifted later suffix allocations.
        for row in &mut plan.paths {
            if row.action == PlanAction::Overwrite
                && answers.contains_key(&row.index)
                && !approved.get(&row.index).is_some_and(|(path, version)| {
                    Some(path) == row.target.as_ref()
                        && Some(version) == plan.overwrite_versions.get(&row.index)
                })
            {
                row.action = PlanAction::Ask;
                row.reason = Some("overwrite target changed during prompt".into());
            }
        }
        self.batch.reserved.borrow_mut().record(&plan);
        if let Some(turns) = turns {
            turns.finish(self.order);
        }
        let output_path = plan.output.clone();
        let output_prefix = output_path.strip_prefix(&base).unwrap().to_owned();
        let mut outputs = Vec::new();
        let mut failures = Vec::new();
        let mut pending_conflicts = false;
        let mut members = BTreeMap::new();
        let mut metadata_targets = MetadataTargets::default();
        let has_links = listing.entries.iter().any(|e| {
            e.native
                .as_ref()
                .is_some_and(|n| matches!(n.kind, EntryKind::HardLink | EntryKind::SymbolicLink))
        });
        for (entry, row) in listing.entries.iter().zip(plan.paths) {
            match row.action {
                PlanAction::Skip if row.target.is_none() => {
                    record_member(&mut report, entry, None, "filtered");
                    continue;
                }
                PlanAction::Ask | PlanAction::Skip => {
                    pending_conflicts |= row.action == PlanAction::Ask;
                    failures.push(MemberFailure::for_entry(
                        entry,
                        "output_conflict",
                        row.reason.as_deref().unwrap_or("existing target skipped"),
                    ));
                    continue;
                }
                PlanAction::Reject => {
                    failures.push(MemberFailure::for_entry(
                        entry,
                        "unsafe_path",
                        row.reason.as_deref().unwrap_or("unsafe target"),
                    ));
                    continue;
                }
                _ => {}
            }
            let absolute = row.target.expect("a planned output has a destination");
            let target = absolute.strip_prefix(&base).unwrap().to_owned();
            let path = member_output::usable(entry).expect("validated catalog member");
            let native = entry.native.as_ref().unwrap();
            let kind = native.kind;
            let index = row.index;
            if matches!(row.action, PlanAction::Reuse | PlanAction::SkipSize) {
                let verified = row.action == PlanAction::Reuse;
                let snapshot =
                    SourceSnapshot::capture(&absolute).map_err(|e| io_at(&absolute, e))?;
                if Version::read(&absolute).ok().as_ref() != plan.overwrite_versions.get(&index) {
                    failures.push(MemberFailure::for_entry(
                        entry,
                        "output_conflict",
                        "existing target changed during planning",
                    ));
                    continue;
                }
                report.incremental += 1;
                record_member(
                    &mut report,
                    entry,
                    Some(&absolute),
                    if verified {
                        "incremental"
                    } else {
                        "size_skipped"
                    },
                );
                add_mapping(&mut report, &entry.path, &target, &output_prefix);
                if verified && has_links {
                    metadata_targets.destination(path, &target, kind, None);
                }
                if verified && recursive {
                    self.batch.children.borrow_mut().insert(
                        absolute.clone(),
                        ChildSource {
                            snapshot,
                            written: false,
                            content_files: content_files
                                .filter(|_| !crate::planning::system(&entry.path)),
                            bound,
                        },
                    );
                    outputs.push(absolute);
                }
                continue;
            }
            if entry.is_dir {
                if has_links {
                    metadata_targets.destination(path, &target, EntryKind::Directory, None);
                }
                metadata_targets.directories.push(PlannedMember {
                    target,
                    entry: entry.clone(),
                });
                continue;
            }
            if kind == EntryKind::File {
                if has_links {
                    metadata_targets.destination(path, &target, kind, Some(index));
                }
                members.insert(
                    index,
                    (
                        PlannedMember {
                            target,
                            entry: entry.clone(),
                        },
                        plan.overwrite_versions.remove(&index),
                    ),
                );
            } else {
                if kind == EntryKind::SymbolicLink && native.link_target.is_none() {
                    if entry
                        .uncompressed_size
                        .is_some_and(|n| n >= LINK_TARGET_LIMIT as u64)
                    {
                        failures.push(MemberFailure::for_entry(
                            entry,
                            "name_too_long",
                            "symbolic link target exceeds the filesystem path limit",
                        ));
                        continue;
                    }
                    members.insert(
                        index,
                        (
                            PlannedMember {
                                target: target.clone(),
                                entry: entry.clone(),
                            },
                            None,
                        ),
                    );
                }
                metadata_targets.links.push((
                    path,
                    PlannedMember {
                        target,
                        entry: entry.clone(),
                    },
                ));
            }
        }
        Ok(Targets {
            _locks: (lock, other),
            base,
            output_prefix,
            output_path,
            members,
            metadata: metadata_targets,
            report,
            outputs,
            content_files,
            bound,
            failures,
            pending_conflicts,
        })
    }
}

pub(super) struct Publisher {
    base: PathBuf,
    targets: BTreeMap<u32, PublishTarget>,
    rename: member_output::NoReplace,
    budget: Arc<TaskBudget>,
    limits: ExtractionLimits,
    state: Mutex<Publication>,
    directories: Mutex<Directories>,
}

struct PublishTarget {
    path: PathBuf,
    overwrite: Option<Version>,
    size: u64,
    mode: Option<u32>,
    modified: Option<u64>,
}

#[derive(Default)]
struct Publication {
    results: BTreeMap<u32, std::result::Result<u64, SmartZipError>>,
}

#[derive(Default)]
struct Directories {
    checked: HashSet<PathBuf>,
    created: HashSet<PathBuf>,
}

impl Publisher {
    fn new(
        base: PathBuf,
        members: &Members,
        budget: Arc<TaskBudget>,
        limits: ExtractionLimits,
    ) -> Self {
        Self {
            base,
            targets: members
                .iter()
                .filter(|(_, (m, _))| m.entry.native.as_ref().unwrap().kind == EntryKind::File)
                .map(|(index, (m, overwrite))| {
                    (
                        *index,
                        PublishTarget {
                            path: m.target.clone(),
                            overwrite: overwrite.clone(),
                            size: m.entry.uncompressed_size.unwrap_or(0),
                            mode: m.entry.native.as_ref().unwrap().unix_mode,
                            modified: m.entry.native.as_ref().unwrap().modified,
                        },
                    )
                })
                .collect(),
            budget,
            limits,
            rename: Default::default(),
            state: Mutex::default(),
            directories: Mutex::default(),
        }
    }

    fn publish(&self, index: u32, staged: &Path) {
        let Some(target) = self.targets.get(&index) else {
            return;
        };
        if self.state.lock().unwrap().results.contains_key(&index) {
            return;
        }
        let size = if self.limits.max_output_bytes != 0 {
            fs::symlink_metadata(staged).map(|m| m.len()).unwrap_or(0)
        } else {
            target.size
        };
        self.commit(index, staged, target, size, Ok(()));
    }

    pub(super) fn publish_bytes(&self, index: u32, bytes: &[u8], staged: &Path) {
        let Some(target) = self.targets.get(&index) else {
            return;
        };
        let write = || -> io::Result<()> {
            use io::Write;
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            if let Some(mode) = target.mode.filter(|m| *m != 0) {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(mode & 0o777);
            }
            let mut file = options.open(staged)?;
            file.write_all(bytes)?;
            let mut mode = target.mode;
            #[cfg(unix)]
            if let Some(required) = mode {
                use std::os::unix::fs::PermissionsExt;
                if required & 0o777 == file.metadata()?.permissions().mode() & 0o777 {
                    mode = None;
                }
            }
            smartzip_archive::sevenzip::finish_file(&file, mode, target.modified, true)
        };
        self.commit(index, staged, target, bytes.len() as u64, write());
    }

    fn commit(
        &self,
        index: u32,
        staged: &Path,
        target: &PublishTarget,
        size: u64,
        written: io::Result<()>,
    ) {
        let result = written
            .and_then(|()| {
                publish(
                    &self.base,
                    &target.path,
                    staged,
                    target.overwrite.as_ref(),
                    &self.rename,
                    |parent| self.directory(parent),
                )
            })
            .map(|()| size)
            .map_err(|error| io_at(&self.base.join(&target.path), error));
        self.state.lock().unwrap().results.insert(index, result);
    }

    fn directory(&self, path: &Path) -> io::Result<()> {
        if path.as_os_str().is_empty() {
            return Ok(());
        }
        let mut cache = self.directories.lock().unwrap();
        if cache.checked.contains(path) {
            return Ok(());
        }
        let mut pending = Vec::new();
        let mut ancestor = path;
        while !ancestor.as_os_str().is_empty() && !cache.checked.contains(ancestor) {
            pending.push(ancestor);
            ancestor = ancestor.parent().unwrap_or(Path::new(""));
        }
        for dir in pending.into_iter().rev() {
            let absolute = self.base.join(dir);
            match self.budget.create_directory(&absolute, &self.limits) {
                Ok(()) => {
                    cache.created.insert(dir.into());
                }
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists
                        && fs::symlink_metadata(&absolute)?.is_dir() => {}
                Err(error) => return Err(error),
            }
            cache.checked.insert(dir.into());
        }
        Ok(())
    }

    fn failed_writes(&self) -> Vec<u32> {
        self.state
            .lock()
            .unwrap()
            .results
            .iter()
            .filter_map(|(&index, result)| result.is_err().then_some(index))
            .collect()
    }

    fn keep_partial(
        &self,
        stage: &Path,
        index: u32,
        name: &Path,
        previous: Option<&Path>,
    ) -> io::Result<Option<(PathBuf, u64)>> {
        let staged = stage.join(index.to_string());
        let Some(meta) = member_output::inspect(&staged)? else {
            return Ok(None);
        };
        if !meta.is_file() || meta.len() == 0 {
            return Ok(None);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            if meta.nlink() != 1 {
                return Ok(None);
            }
            fs::set_permissions(&staged, fs::Permissions::from_mode(0o600))?;
        }
        let mut fresh = None;
        let dir = if let Some(path) = previous {
            if !fs::symlink_metadata(path)?.is_dir() {
                return Err(io::Error::other("incomplete directory changed"));
            }
            path
        } else {
            self.budget.create_link(&self.limits, &self.base, || {
                fresh = Some(
                    smartzip_archive::safety::private_directory()
                        .prefix("SmartZip-Incomplete-")
                        .tempdir_in(&self.base)?,
                );
                Ok(())
            })?;
            fresh.as_ref().unwrap().path()
        };
        let leaf = name
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("member")
            .replace(
                |c: char| {
                    c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
                },
                "_",
            );
        let output = dir.join(Names::new(dir).name(&format!("{index}-{leaf}.partial"), ""));
        self.rename.commit(&staged, &output)?;
        if let Some(directory) = fresh {
            let _ = directory.keep();
        }
        Ok(Some((output, meta.len())))
    }

    fn has_output(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .results
            .values()
            .any(std::result::Result::is_ok)
    }

    fn usage(&self, indices: &[u32]) -> Usage {
        let state = self.state.lock().unwrap();
        indices
            .iter()
            .filter_map(|i| state.results.get(i)?.as_ref().ok())
            .fold(Usage::default(), |usage, size| Usage {
                files: usage.files + 1,
                bytes: usage.bytes.saturating_add(*size),
            })
    }

    fn take_results(&self) -> BTreeMap<u32, std::result::Result<u64, SmartZipError>> {
        std::mem::take(&mut self.state.lock().unwrap().results)
    }
}

fn publish_metadata(
    publisher: &Publisher,
    mut metadata: MetadataTargets,
    link_payloads: &HashMap<u32, String>,
    published: &BTreeMap<u32, std::result::Result<u64, SmartZipError>>,
    report: &mut ArchiveResult,
    failures: &mut Vec<MemberFailure>,
) {
    for dir in &metadata.directories {
        let path = publisher.base.join(&dir.target);
        if let Err(error) = publisher.directory(&dir.target) {
            failures.push(MemberFailure::from_error(&dir.entry, &io_at(&path, error)));
        } else {
            record_member(report, &dir.entry, Some(&path), "directory");
        }
    }
    for (logical, member) in metadata.links {
        let native = member.entry.native.as_ref().unwrap();
        if native.link_target.is_none()
            && failures
                .iter()
                .any(|f| f.index == Some(native.reference.index))
        {
            continue;
        }
        let hard = native.kind == EntryKind::HardLink;
        let safe = native
            .link_target
            .as_deref()
            .or_else(|| {
                link_payloads
                    .get(&native.reference.index)
                    .map(String::as_str)
            })
            .and_then(|target| smartzip_archive::sevenzip::link_target(&logical, target, hard))
            .and_then(|path| metadata.destinations.get(&path))
            .filter(|dest| {
                (!hard || dest.kind == EntryKind::File)
                    && dest
                        .needs_member
                        .is_none_or(|index| published.get(&index).is_some_and(|r| r.is_ok()))
            });
        let absolute = publisher.base.join(&member.target);
        let result = match safe {
            Some(dest) => publish_link(publisher, &member.target, dest, hard),
            None => Err(SmartZipError::UnsafeArchivePath {
                entry: member.entry.path.display().to_string(),
            }),
        };
        match result {
            Ok(()) => {
                report.written += 1;
                record_member(report, &member.entry, Some(&absolute), "written");
            }
            Err(error) => failures.push(MemberFailure::from_error(&member.entry, &error)),
        }
    }
    // Children are written before archived modes and timestamps are applied.
    metadata
        .directories
        .sort_unstable_by_key(|dir| std::cmp::Reverse(dir.target.components().count()));
    let cache = publisher.directories.lock().unwrap();
    for dir in metadata.directories {
        if !cache.created.contains(&dir.target) {
            continue;
        }
        let Some(native) = dir.entry.native.as_ref() else {
            continue;
        };
        if native.modified.is_none() && native.unix_mode.is_none() {
            continue;
        }
        let path = publisher.base.join(&dir.target);
        if let Err(error) = restore_directory(&path, native) {
            failures.push(MemberFailure::from_error(&dir.entry, &io_at(&path, error)));
        }
    }
}

#[cfg(unix)]
const LINK_TARGET_LIMIT: usize = libc::PATH_MAX as usize;
#[cfg(not(unix))]
const LINK_TARGET_LIMIT: usize = 32_768;

fn read_link_payload(path: &Path) -> io::Result<String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(LINK_TARGET_LIMIT as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() == LINK_TARGET_LIMIT {
        #[cfg(unix)]
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
        #[cfg(not(unix))]
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "symbolic link target too long",
        ));
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(unix)]
fn restore_directory(path: &Path, native: &smartzip_archive::NativeEntry) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)?;
    smartzip_archive::sevenzip::finish_file(&file, native.unix_mode, native.modified, false)
}

#[cfg(not(unix))]
fn restore_directory(_: &Path, _: &smartzip_archive::NativeEntry) -> io::Result<()> {
    Ok(())
}

fn publish_link(
    publisher: &Publisher,
    target: &Path,
    dest: &LinkDestination,
    hard: bool,
) -> Result<()> {
    let from = publisher.base.join(&dest.mapped);
    let to = publisher.base.join(target);
    let unsafe_path = || SmartZipError::UnsafeArchivePath {
        entry: to.display().to_string(),
    };
    if !parents_safe(
        &publisher.base,
        dest.mapped.parent().unwrap_or(Path::new("")),
    )? || !member_output::inspect(&from)
        .map_err(|e| io_at(&from, e))?
        .is_some_and(|m| {
            if dest.kind == EntryKind::Directory {
                m.is_dir()
            } else {
                m.is_file()
            }
        })
    {
        return Err(unsafe_path());
    }
    publisher
        .directory(target.parent().unwrap_or(Path::new("")))
        .map_err(|e| io_at(&to, e))?;
    publisher
        .budget
        .create_link(
            &publisher.limits,
            to.parent().unwrap_or(&publisher.base),
            || {
                if hard {
                    fs::hard_link(&from, &to)
                } else {
                    let relative =
                        smartzip_archive::sevenzip::relative_link_target(target, &dest.mapped);
                    #[cfg(unix)]
                    {
                        std::os::unix::fs::symlink(relative, &to)
                    }
                    #[cfg(windows)]
                    if dest.kind == EntryKind::Directory {
                        std::os::windows::fs::symlink_dir(relative, &to)
                    } else {
                        std::os::windows::fs::symlink_file(relative, &to)
                    }
                    #[cfg(not(any(unix, windows)))]
                    {
                        let _ = relative;
                        Err(io::ErrorKind::Unsupported.into())
                    }
                }
            },
        )
        .map_err(|e| io_at(&to, e))?;
    Ok(())
}

fn native_reason(code: i32) -> (&'static str, &'static str) {
    match code {
        1 => ("unsupported_method", "unsupported method"),
        2 => ("data_error", "data error"),
        3 => ("checksum_mismatch", "CRC mismatch"),
        4 => ("unavailable", "unavailable"),
        5 => ("unexpected_end", "unexpected end"),
        6 => ("trailing_data", "data after archive"),
        7 => ("not_archive", "not an archive"),
        8 => ("header_error", "header error"),
        9 => ("wrong_password", "wrong password"),
        _ => ("native_error", "native extraction error"),
    }
}

fn add_mapping(report: &mut ArchiveResult, original: &Path, relative: &Path, prefix: &Path) {
    if original != relative.strip_prefix(prefix).unwrap_or(relative) {
        report.names.push(NameMapping {
            original: original.into(),
            relative: relative.into(),
        });
    }
}

fn record_member(
    report: &mut ArchiveResult,
    entry: &smartzip_archive::ArchiveEntry,
    output: Option<&Path>,
    status: &str,
) {
    if let Some(manifest) = &mut report.manifest {
        manifest.push(MemberResult {
            deliver: status == "written",
            present: output.is_some(),
            index: entry.native.as_ref().map(|n| n.reference.index),
            original: entry.path.clone(),
            output: output.map(Path::to_path_buf),
            status: status.into(),
        });
    }
}

fn publish(
    base: &Path,
    relative: &Path,
    staged: &Path,
    overwrite: Option<&Version>,
    rename: &member_output::NoReplace,
    create: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let parent = relative.parent().unwrap_or(Path::new(""));
    create(parent)?;
    let target = base.join(relative);
    if let Some(version) = overwrite {
        if &Version::read(&target)? != version {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "overwrite target changed",
            ));
        }
        fs::rename(staged, target)
    } else {
        rename.commit(staged, &target)
    }
}

fn parents_safe(base: &Path, relative: &Path) -> Result<bool> {
    let mut path = base.to_owned();
    for component in relative.components() {
        path.push(component.as_os_str());
        match member_output::inspect(&path).map_err(|e| io_at(&path, e))? {
            Some(m) if m.is_dir() => {}
            Some(_) => return Ok(false),
            None => return Ok(true),
        }
    }
    Ok(true)
}
