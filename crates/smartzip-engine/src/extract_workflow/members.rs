//! Catalog planning, selected decode and publication.
use super::{has_volume_ordinal, io_at, password_error, Lane};
use crate::{
    budget::{ExtractionLimits, TaskBudget, Usage},
    layout::Layout,
    member_output::{self, Names, PlannedMember},
    storage_admission::{archive_paths, IoPlan},
    task_manager::OutputLock,
    types::{ArchiveResult, MemberFailure, MemberResult, NameMapping},
    ExtractWorkflowRequest, ExtractionCandidate, OutputCollisionStrategy,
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

type Members = BTreeMap<u32, (PlannedMember, bool)>;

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
    failures: Vec<MemberFailure>,
    pending_conflicts: bool,
}

impl Lane<'_, '_> {
    pub(super) async fn extract_members(
        &self,
        candidate: &ExtractionCandidate,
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
            mut failures,
            pending_conflicts,
        } = self.plan_targets(candidate, &listing, source_paths).await?;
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
            let temp = tempfile::Builder::new()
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
            self.stage("running", "extracting members");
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
                    reservation.commit(publisher.usage(&outcome.verified));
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
        let published = publisher.take_results();
        for (index, (member, _)) in &members {
            match published.get(index) {
                Some(Ok(_)) => {
                    report.written += 1;
                    let target = base.join(&member.target);
                    if recursive && (signature_hits.contains(index) || has_volume_ordinal(&target))
                    {
                        outputs.push(target.clone());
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
                original: failure.path.clone(),
                index: failure.index,
                output: None,
                status: failure.category.clone(),
            }));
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
        listing: &ArchiveListing,
        source_paths: &[PathBuf],
    ) -> Result<Targets> {
        let mut report = ArchiveResult::new(candidate.clone(), "failed");
        report.selected = !self.batch.engine.member_selection.is_empty();
        if self.batch.engine.report_manifest {
            report.manifest = Some(Vec::new());
        }
        let (plan, mut failures) = plan_members(
            listing,
            candidate,
            self.batch.request,
            &self.batch.base,
            &self.batch.engine.member_selection,
        );
        for index in &self.batch.engine.member_selection {
            if !listing.entries.iter().any(|e| {
                e.native
                    .as_ref()
                    .is_some_and(|n| n.reference.index == *index)
            }) {
                return Err(SmartZipError::BackendProtocolError {
                    backend: "member selection".into(),
                    detail: format!("no catalog member with index {index}"),
                });
            }
        }
        let base = if candidate.depth == 0 {
            self.batch.base.clone()
        } else {
            candidate
                .path
                .parent()
                .unwrap_or(&self.batch.base)
                .to_path_buf()
        };
        let mut names = Names::new(&base);
        let (mut layout, entries) = plan;
        let conflict = self.config().map_or(config::Conflict::Rename, |c| {
            c.extraction.output.on_conflict
        });
        let independent = self
            .config()
            .is_some_and(|c| c.extraction.output.independent);
        if independent && layout.prefix.as_os_str().is_empty() {
            layout = Layout::new(
                entries.iter().map(|(p, e)| (p.as_path(), e.is_dir)),
                &candidate.relative_path,
                crate::layout::OutputLayoutPolicy::Raw,
                crate::layout::SingleRootNamePolicy::Auto,
            );
        }
        let natural_prefix = names.directory(&layout.prefix);
        let lock_path = if independent || natural_prefix.as_os_str().is_empty() {
            base.clone()
        } else {
            base.join(&natural_prefix)
        };
        let _target = OutputLock::acquire(names.lock_key(&lock_path), &self.control).await?;
        let output_prefix = if natural_prefix.as_os_str().is_empty() {
            natural_prefix.clone()
        } else {
            choose_directory(&names, &base, &natural_prefix, independent)?
        };
        let output_path = base.join(&output_prefix);
        let _alternate_target = if !independent && output_prefix != natural_prefix {
            Some(OutputLock::acquire(names.lock_key(&output_path), &self.control).await?)
        } else {
            None
        };
        let new_prefix = !output_prefix.as_os_str().is_empty()
            && member_output::inspect(&output_path)
                .map_err(|e| io_at(&output_path, e))?
                .is_none();
        let mapped = |p: &Path| {
            let path = layout.map(p);
            if layout.prefix.as_os_str().is_empty() {
                path
            } else {
                output_prefix.join(path.strip_prefix(&layout.prefix).unwrap_or(&path))
            }
        };
        let mut directories = BTreeMap::<PathBuf, usize>::new();
        let mut members = BTreeMap::new();
        let mut outputs = Vec::new();
        let mut metadata_targets = MetadataTargets::default();
        let has_links = entries.iter().any(|(_, e)| {
            e.native
                .as_ref()
                .is_some_and(|n| matches!(n.kind, EntryKind::HardLink | EntryKind::SymbolicLink))
        });
        for (p, entry) in &entries {
            let path = mapped(p);
            if entry.is_dir {
                directories.entry(path).or_default();
            } else if let Some(parent) = path.parent() {
                *directories.entry(parent.into()).or_default() += 1;
            }
        }
        let mut checked_parents = HashMap::new();
        let nfs_inventory =
            !new_prefix && matches!(self.storage(&base).fs_type(), Some("nfs" | "nfs4"));
        let mut inventory = member_output::DirectoryInventory::default();
        for (path, children) in directories {
            let result = if new_prefix || conflict == config::Conflict::Skip {
                let target = names.directory(&path);
                if new_prefix {
                    Ok(true)
                } else {
                    parents_safe(&base, &target)
                }
            } else {
                names
                    .directory_on_disk(&base, &path)
                    .map(|()| true)
                    .map_err(|error| io_at(&base.join(&path), error))
            };
            if nfs_inventory && children >= 32 && matches!(result, Ok(true)) {
                inventory.prefetch(&base.join(names.directory(&path)), children);
            }
            checked_parents.insert(path, result);
        }
        let protected: HashSet<_> = self
            .batch
            .protected
            .iter()
            .map(|path| names.lock_key(path))
            .chain(source_paths.iter().map(|path| {
                let absolute = path.canonicalize().unwrap_or_else(|_| path.clone());
                names.lock_key(&absolute)
            }))
            .collect();
        let mut pending_conflicts = false;
        let incremental = self.config().map_or(config::Incremental::Size, |c| {
            c.extraction.output.incremental
        });
        report.incremental_basis = Some(
            match incremental {
                config::Incremental::Off => "off",
                config::Incremental::Size => "path_and_size",
                config::Incremental::Crc => "path_size_and_crc32",
            }
            .into(),
        );
        for (path, entry) in entries {
            let relative = mapped(&path);
            if entry.is_dir {
                let target = names.directory(&relative);
                match checked_parents.get(&relative) {
                    Some(Err(error)) => failures.push(MemberFailure::from_error(&entry, error)),
                    Some(Ok(false)) => failures.push(MemberFailure::for_entry(
                        &entry,
                        "unsafe_path",
                        "directory target crosses a link or a regular file",
                    )),
                    _ => {
                        if has_links {
                            metadata_targets.destination(path, &target, EntryKind::Directory, None);
                        }
                        metadata_targets
                            .directories
                            .push(PlannedMember { target, entry });
                    }
                }
                continue;
            }
            let Some(native) = entry.native.as_ref() else {
                failures.push(MemberFailure::for_entry(
                    &entry,
                    "backend_protocol",
                    "backend did not supply a stable member index",
                ));
                continue;
            };
            let index = native.reference.index;
            let kind = native.kind;
            let mut target = names.file(&relative);
            let absolute = base.join(&target);
            match checked_parents.get(relative.parent().unwrap_or(Path::new(""))) {
                Some(Ok(false)) => {
                    failures.push(MemberFailure::for_entry(
                        &entry,
                        "unsafe_path",
                        "target parent is not a real directory",
                    ));
                    continue;
                }
                Some(Err(error)) => {
                    failures.push(MemberFailure::from_error(&entry, error));
                    continue;
                }
                _ => {}
            }
            let metadata = if new_prefix {
                None
            } else {
                match inventory.inspect(&absolute) {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        failures.push(MemberFailure::from_error(&entry, &io_at(&absolute, error)));
                        continue;
                    }
                }
            };
            let protected = protected.contains(&names.lock_key(&absolute));
            if !protected
                && kind == EntryKind::File
                && incremental != config::Incremental::Off
                && metadata.as_ref().is_some_and(|metadata| {
                    member_output::already_present(
                        &absolute,
                        metadata,
                        &entry,
                        incremental == config::Incremental::Crc,
                    )
                    .unwrap_or(false)
                })
            {
                report.incremental += 1;
                record_member(&mut report, &entry, Some(&absolute), "incremental");
                add_mapping(&mut report, &entry.path, &target, &output_prefix);
                if has_links {
                    metadata_targets.destination(path, &target, kind, None);
                }
                outputs.push(absolute);
                continue;
            }
            let mut overwrite = false;
            if protected || metadata.is_some() {
                let strategy = if protected {
                    OutputCollisionStrategy::Rename
                } else {
                    match conflict {
                        config::Conflict::Rename => OutputCollisionStrategy::Rename,
                        config::Conflict::Skip => OutputCollisionStrategy::Skip,
                        config::Conflict::Overwrite => OutputCollisionStrategy::Overwrite,
                        config::Conflict::Ask => {
                            if let Some(prompt) = self.batch.interaction.output {
                                self.stage("waiting_user", "output collision");
                                tokio::select! {
                                    _ = self.control.token.cancelled() => return Err(SmartZipError::Cancelled),
                                    action = prompt.prompt(candidate.path.clone(), absolute.clone()) => action,
                                }
                            } else {
                                pending_conflicts = true;
                                OutputCollisionStrategy::Skip
                            }
                        }
                    }
                };
                match strategy {
                    OutputCollisionStrategy::Skip => {
                        failures.push(MemberFailure::for_entry(
                            &entry,
                            "output_conflict",
                            "existing target skipped",
                        ));
                        continue;
                    }
                    OutputCollisionStrategy::Overwrite => {
                        if kind == EntryKind::File && metadata.as_ref().is_some_and(|m| m.is_file())
                        {
                            overwrite = true;
                        } else {
                            target = choose_file(
                                &mut names,
                                &base,
                                &target,
                                &entry,
                                config::Incremental::Off,
                            )?
                            .0;
                        }
                    }
                    OutputCollisionStrategy::Rename => {
                        let (alternate, hit) = choose_file(
                            &mut names,
                            &base,
                            &target,
                            &entry,
                            if kind == EntryKind::File {
                                incremental
                            } else {
                                config::Incremental::Off
                            },
                        )?;
                        target = alternate;
                        if hit {
                            report.incremental += 1;
                            record_member(
                                &mut report,
                                &entry,
                                Some(&base.join(&target)),
                                "incremental",
                            );
                            add_mapping(&mut report, &entry.path, &target, &output_prefix);
                            if has_links {
                                metadata_targets.destination(path, &target, kind, None);
                            }
                            outputs.push(base.join(&target));
                            continue;
                        }
                    }
                }
            }
            if kind == EntryKind::File {
                if has_links {
                    metadata_targets.destination(path, &target, kind, Some(index));
                }
                members.insert(index, (PlannedMember { target, entry }, overwrite));
            } else {
                if kind == EntryKind::SymbolicLink && native.link_target.is_none() {
                    if entry
                        .uncompressed_size
                        .is_some_and(|n| n >= LINK_TARGET_LIMIT as u64)
                    {
                        failures.push(MemberFailure::for_entry(
                            &entry,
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
                            false,
                        ),
                    );
                }
                metadata_targets
                    .links
                    .push((path, PlannedMember { target, entry }));
            }
        }

        Ok(Targets {
            _locks: (_target, _alternate_target),
            base,
            output_prefix,
            output_path,
            members,
            metadata: metadata_targets,
            report,
            outputs,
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
    overwrite: bool,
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
        members: &BTreeMap<u32, (PlannedMember, bool)>,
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
                            overwrite: *overwrite,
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
                    target.overwrite,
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
            index: entry.native.as_ref().map(|n| n.reference.index),
            original: entry.path.clone(),
            output: output.map(Path::to_path_buf),
            status: status.into(),
        });
    }
}

fn plan_members(
    listing: &ArchiveListing,
    candidate: &ExtractionCandidate,
    request: &ExtractWorkflowRequest,
    base: &Path,
    selection: &[u32],
) -> (
    (Layout, Vec<(PathBuf, smartzip_archive::ArchiveEntry)>),
    Vec<MemberFailure>,
) {
    let mut members = Vec::with_capacity(listing.entries.len());
    let mut failures = Vec::new();
    for entry in &listing.entries {
        // TAR writers commonly provide the harmless current-directory entry.
        if entry.is_dir && entry.path.components().eq([std::path::Component::CurDir]) {
            continue;
        }
        if let Some(path) = member_output::usable(entry) {
            members.push((path, entry.clone()));
        } else if selection.is_empty()
            || entry
                .native
                .as_ref()
                .is_some_and(|n| selection.binary_search(&n.reference.index).is_ok())
        {
            failures.push(MemberFailure::new(
                &entry.path,
                "unsafe archive path or special member",
            ));
        }
    }
    let stem = Names::new(base).name(&candidate.relative_path.to_string_lossy(), "");
    let layout = Layout::new(
        members.iter().map(|(p, e)| (p.as_path(), e.is_dir)),
        Path::new(&stem),
        request.layout_policy,
        request.single_root_name_policy,
    );
    if !selection.is_empty() {
        members.retain(|(_, e)| {
            e.native
                .as_ref()
                .is_some_and(|n| selection.binary_search(&n.reference.index).is_ok())
        });
    }
    ((layout, members), failures)
}

fn choose_directory(names: &Names, base: &Path, path: &Path, independent: bool) -> Result<PathBuf> {
    let mut candidate = path.to_path_buf();
    for n in 2.. {
        let absolute = base.join(&candidate);
        match member_output::inspect(&absolute).map_err(|e| io_at(&absolute, e))? {
            None => return Ok(candidate),
            Some(m) if !independent && m.is_dir() => return Ok(candidate),
            Some(_) => candidate = names.alternate(path, n),
        }
    }
    unreachable!()
}

fn choose_file(
    names: &mut Names,
    base: &Path,
    path: &Path,
    entry: &smartzip_archive::ArchiveEntry,
    incremental: config::Incremental,
) -> Result<(PathBuf, bool)> {
    for n in 2.. {
        let candidate = names.alternate(path, n);
        let absolute = base.join(&candidate);
        let metadata = member_output::inspect(&absolute).map_err(|e| io_at(&absolute, e))?;
        let incremental_hit = incremental != config::Incremental::Off
            && metadata.as_ref().is_some_and(|metadata| {
                member_output::already_present(
                    &absolute,
                    metadata,
                    entry,
                    incremental == config::Incremental::Crc,
                )
                .unwrap_or(false)
            });
        if (metadata.is_none() || incremental_hit) && names.claim(&candidate) {
            return Ok((candidate, incremental_hit));
        }
    }
    unreachable!()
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

fn publish(
    base: &Path,
    relative: &Path,
    staged: &Path,
    overwrite: bool,
    rename: &member_output::NoReplace,
    create: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let parent = relative.parent().unwrap_or(Path::new(""));
    create(parent)?;
    let target = base.join(relative);
    if overwrite && member_output::inspect(&target)?.is_some_and(|m| m.is_file()) {
        fs::rename(staged, target)
    } else {
        rename.commit(staged, &target)
    }
}
