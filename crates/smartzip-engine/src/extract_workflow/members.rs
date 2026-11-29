//! Catalog planning, selected decode and publication.
use super::{decode_admitted, has_volume_ordinal, io_at, password_error, Lane};
use crate::{
    budget::{ExtractionLimits, TaskBudget, Usage},
    layout::Layout,
    member_output::{self, Names, PlannedMember},
    task_manager::OutputLock,
    types::{ArchiveResult, MemberFailure, MemberResult, NameMapping},
    ExtractWorkflowRequest, ExtractionCandidate, OutputCollisionStrategy,
};
use smartzip_archive::{ArchiveListing, ExtractArchiveRequest};
use smartzip_config as config;
use smartzip_core::{
    ArchiveFacts, Result, SmartZipError, TaskEvent, TaskEventKind, TaskExecutionContext,
};
use smartzip_passwords::{PasswordCandidate, PasswordSource};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

type Members = BTreeMap<u32, (PlannedMember, bool)>;

struct Targets {
    _locks: (OutputLock, Option<OutputLock>),
    base: PathBuf,
    output_prefix: PathBuf,
    output_path: PathBuf,
    members: Members,
    directories: HashSet<PathBuf>,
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
        context: &Arc<TaskExecutionContext>,
        quarantine: bool,
    ) -> Result<(ArchiveResult, Vec<PathBuf>)> {
        let Targets {
            _locks,
            base,
            output_prefix,
            output_path,
            members,
            directories: metadata_dirs,
            mut report,
            mut outputs,
            mut failures,
            pending_conflicts,
        } = self.plan_targets(candidate, &listing, source_paths).await?;
        let publisher = Arc::new(Publisher::new(
            base.clone(),
            &members,
            self.batch.budget.clone(),
            self.batch.request.limits.clone(),
        ));
        let mut signature_hits_by_index = BTreeMap::new();
        let context = header_password.as_ref().map_or_else(
            || context.as_ref().clone(),
            |password| {
                context
                    .as_ref()
                    .clone()
                    .with_header_password(Arc::from(password.value.as_str()))
            },
        );
        let mut attempts: VecDeque<_> = header_password.into_iter().chain(attempts).collect();
        let mut tried = HashSet::new();
        let mut verified = BTreeSet::new();
        let mut member_codes = BTreeMap::new();
        let mut latest_error = None;
        let mut staged = Vec::new();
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
                } else if retry && !quarantine {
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
            if !quarantine {
                let writer = publisher.clone();
                attempt_context =
                    attempt_context.on_verified_member(Arc::new(move |index, staged| {
                        writer.publish(index, staged)
                    }));
            }
            if self
                .batch
                .request
                .recursion_limit
                .is_none_or(|limit| candidate.depth < limit)
            {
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
            let result = decode_admitted(&self.control, &base, |pause| {
                self.batch.backend.extract_with_facts_and_context(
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
                    Arc::new(attempt_context.with_pause(pause)),
                )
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
                    latest_error = outcome.error;
                    member_codes.extend(outcome.failures);
                    let authenticated = outcome.verified.iter().any(|idx| {
                        members[idx].0.entry.native.as_ref().unwrap().encrypted == Some(true)
                    });
                    if authenticated {
                        successful_passwords.push(password.clone());
                    }
                    verified.extend(outcome.verified.iter().copied());
                    for index in &outcome.verified {
                        signature_hits_by_index.insert(
                            *index,
                            outcome
                                .signature_hits
                                .as_ref()
                                .is_none_or(|hits| hits.contains(index)),
                        );
                    }
                    if quarantine {
                        staged.push((temp, reservation, outcome.verified));
                    } else {
                        let mut reservation = reservation;
                        reservation.commit(publisher.usage(&outcome.verified));
                    }
                    if !retry {
                        break;
                    }
                }
                Err(error) if password_error(&error) => {
                    retry = true;
                    latest_error = Some(error.to_string());
                }
                Err(SmartZipError::Cancelled) => break,
                Err(error) if !staged.is_empty() || publisher.has_output() => {
                    latest_error = Some(error.to_string());
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        if quarantine
            && (verified.len() != members.len() || latest_error.is_some() || !failures.is_empty())
        {
            if retry {
                return Err(SmartZipError::PasswordIndeterminate {
                    path: candidate.path.clone(),
                });
            }
            return Err(SmartZipError::CorruptedArchive {
                path: candidate.path.clone(),
                detail: latest_error
                    .unwrap_or_else(|| "candidate did not verify all members".into()),
            });
        }
        // All reads above used this catalog identity. Do not mark an unfinished
        // file as complete: only native-verified staged files reach final names.
        self.stage("running", "publishing verified members");
        for (temp, mut reservation, indices) in staged {
            for index in &indices {
                publisher.publish(*index, &temp.path().join(index.to_string()));
            }
            reservation.commit(publisher.usage(&indices));
        }
        let published = publisher.take_results();
        for (index, (member, _)) in &members {
            match published.get(index) {
                Some(Ok(_)) => {
                    report.written += 1;
                    let target = base.join(&member.target);
                    if signature_hits_by_index.get(index).copied().unwrap_or(true)
                        || has_volume_ordinal(&target)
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
                Some(Err(error)) => failures.push(MemberFailure::new(&member.entry.path, error)),
                None => {
                    let reason = member_codes.get(index).map_or_else(
                        || "member not completed".into(),
                        |code| native_reason(*code),
                    );
                    failures.push(MemberFailure::new(&member.entry.path, &reason));
                }
            }
        }
        if !self.control.token.is_cancelled() && (!quarantine || failures.is_empty()) {
            for directory in metadata_dirs {
                if let Err(error) = publisher.directory(&directory) {
                    failures.push(MemberFailure::new(&directory, &error.to_string()));
                }
            }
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
                index: None,
                output: None,
                status: failure.reason.clone(),
            }));
        }
        report.member_failures = failures;
        report.output = Some(output_path.clone());
        for password in successful_passwords {
            let id = self
                .batch
                .passwords
                .record_success(&password)
                .unwrap_or_else(|error| {
                    self.warn(format!("password history: {error}"));
                    None
                });
            self.batch.passwords.remember_batch(
                &mut self.batch.recent.borrow_mut(),
                &password.value,
                id,
            );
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
        let mut directories = BTreeSet::new();
        let mut members = BTreeMap::new();
        let mut outputs = Vec::new();
        let mut metadata_dirs = HashSet::new();
        for (p, entry) in &entries {
            let path = mapped(p);
            if entry.is_dir {
                directories.insert(path);
            } else if let Some(parent) = path.parent() {
                directories.insert(parent.into());
            }
        }
        for path in directories {
            if new_prefix || conflict == config::Conflict::Skip {
                names.directory(&path);
            } else {
                names
                    .directory_on_disk(&base, &path)
                    .map_err(|error| io_at(&base.join(&path), error))?;
            }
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
                metadata_dirs.insert(names.directory(&relative));
                continue;
            }
            let Some(native) = entry.native.as_ref() else {
                failures.push(MemberFailure::new(
                    &entry.path,
                    "backend did not supply a stable member index",
                ));
                continue;
            };
            let index = native.reference.index;
            let mut target = names.file(&relative);
            let absolute = base.join(&target);
            if !new_prefix && !parents_safe(&base, &target)? {
                failures.push(MemberFailure::new(
                    &entry.path,
                    "target parent is not a real directory",
                ));
                continue;
            }
            let protected = protected.contains(&names.lock_key(&absolute));
            if !protected
                && incremental != config::Incremental::Off
                && !new_prefix
                && member_output::already_present(
                    &absolute,
                    &entry,
                    incremental == config::Incremental::Crc,
                )
                .map_err(|e| io_at(&absolute, e))?
            {
                report.incremental += 1;
                record_member(&mut report, &entry, Some(&absolute), "incremental");
                add_mapping(&mut report, &entry.path, &target, &output_prefix);
                outputs.push(absolute);
                continue;
            }
            let mut overwrite = false;
            if protected
                || (!new_prefix
                    && member_output::inspect(&absolute)
                        .map_err(|e| io_at(&absolute, e))?
                        .is_some())
            {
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
                        failures.push(MemberFailure::new(&entry.path, "existing target skipped"));
                        continue;
                    }
                    OutputCollisionStrategy::Overwrite => {
                        if member_output::inspect(&absolute)
                            .map_err(|e| io_at(&absolute, e))?
                            .is_some_and(|m| m.is_file())
                        {
                            overwrite = true;
                        } else {
                            target =
                                choose_file(&mut names, &base, &target, &entry, incremental)?.0;
                        }
                    }
                    OutputCollisionStrategy::Rename => {
                        let (alternate, hit) =
                            choose_file(&mut names, &base, &target, &entry, incremental)?;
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
                            outputs.push(base.join(&target));
                            continue;
                        }
                    }
                }
            }
            members.insert(index, (PlannedMember { target, entry }, overwrite));
        }

        Ok(Targets {
            _locks: (_target, _alternate_target),
            base,
            output_prefix,
            output_path,
            members,
            directories: metadata_dirs,
            report,
            outputs,
            failures,
            pending_conflicts,
        })
    }
}

struct Publisher {
    base: PathBuf,
    targets: BTreeMap<u32, (PathBuf, bool, u64)>,
    budget: Arc<TaskBudget>,
    limits: ExtractionLimits,
    state: Mutex<Publication>,
}

#[derive(Default)]
struct Publication {
    directories: HashSet<PathBuf>,
    results: BTreeMap<u32, std::result::Result<u64, String>>,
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
                .map(|(index, (m, overwrite))| {
                    (
                        *index,
                        (
                            m.target.clone(),
                            *overwrite,
                            m.entry.uncompressed_size.unwrap_or(0),
                        ),
                    )
                })
                .collect(),
            budget,
            limits,
            state: Mutex::default(),
        }
    }

    fn publish(&self, index: u32, staged: &Path) {
        let Some((target, overwrite, declared_size)) = self.targets.get(&index) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        if state.results.contains_key(&index) {
            return;
        }
        let size = if self.limits.max_output_bytes != 0 {
            fs::symlink_metadata(staged).map(|m| m.len()).unwrap_or(0)
        } else {
            *declared_size
        };
        let result = publish(
            &self.base,
            target,
            staged,
            *overwrite,
            &mut state.directories,
            |parent| self.directory(parent),
        )
        .map(|()| size)
        .map_err(|error| format!("{}: {error}", self.base.join(target).display()));
        state.results.insert(index, result);
    }

    fn directory(&self, path: &Path) -> io::Result<()> {
        member_output::directory(&self.base, path, |path| {
            self.budget.create_directory(path, &self.limits)
        })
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

    fn take_results(&self) -> BTreeMap<u32, std::result::Result<u64, String>> {
        std::mem::take(&mut self.state.lock().unwrap().results)
    }
}

fn native_reason(code: i32) -> String {
    let reason = match code {
        1 => "unsupported method",
        2 => "data error",
        3 => "CRC mismatch",
        4 => "unavailable",
        5 => "unexpected end",
        6 => "data after archive",
        7 => "not an archive",
        8 => "header error",
        9 => "wrong password",
        _ => "native extraction error",
    };
    format!("{reason} (7-Zip {code})")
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
                "unsafe path, link or special member",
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
        let exists = member_output::inspect(&absolute)
            .map_err(|e| io_at(&absolute, e))?
            .is_some();
        let incremental_hit = exists
            && incremental != config::Incremental::Off
            && member_output::already_present(
                &absolute,
                entry,
                incremental == config::Incremental::Crc,
            )
            .map_err(|e| io_at(&absolute, e))?;
        if (!exists || incremental_hit) && names.claim(&candidate) {
            return Ok((candidate, incremental_hit));
        }
    }
    unreachable!()
}

fn parents_safe(base: &Path, relative: &Path) -> Result<bool> {
    let mut path = base.to_owned();
    for component in relative.parent().unwrap_or(Path::new("")).components() {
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
    directories: &mut HashSet<PathBuf>,
    create: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let parent = relative.parent().unwrap_or(Path::new(""));
    if !directories.contains(parent) {
        create(parent)?;
        directories.insert(parent.into());
    }
    let target = base.join(relative);
    if overwrite && member_output::inspect(&target)?.is_some_and(|m| m.is_file()) {
        fs::rename(staged, target)
    } else {
        member_output::rename_no_replace(staged, &target)
    }
}
