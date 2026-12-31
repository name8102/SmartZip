use super::*;
use smartzip_archive::{
    session::{ArchiveSession, MemberProblem, VerifiedBatch},
    EntryKind,
};
use smartzip_passwords::PasswordCandidate;
use std::fs;
use tokio_util::sync::CancellationToken;

impl ExtractionPlan {
    pub fn for_session(
        session: &ArchiveSession,
        output: &Path,
        options: PlanOptions,
    ) -> Result<Self> {
        Self::for_sessions(&[session], output, options).map(|mut plans| plans.remove(0))
    }

    pub fn for_sessions(
        sessions: &[&ArchiveSession],
        output: &Path,
        options: PlanOptions,
    ) -> Result<Vec<Self>> {
        if sessions.len() != 1 && options.indexed() {
            return Err(invalid("index selection and renames require one session"));
        }
        options.validate_destination(sessions.len())?;
        let mut reserved = Reservations::default();
        let mut protected = HashSet::new();
        for session in sessions {
            let input = session.input();
            for path in std::iter::once(&input.path).chain(input.volumes.values()) {
                protected.insert(path.canonicalize().map_err(|e| at(path, e))?);
            }
        }
        let base = if options.destination == DestinationIntent::Beside {
            PathBuf::new()
        } else {
            destination(output)?
        };
        let mut plans = Vec::with_capacity(sessions.len());
        for session in sessions {
            session.validate()?;
            let archive = &session.input().path;
            let base = options.base_for(archive, &base)?;
            let planner = Planner::new(
                session.listing(),
                archive,
                &crate::nested::archive_output_name(archive),
                &base,
                options.clone(),
                Placement::Root,
            )?;
            let mut plan = planner.calculate(&reserved, &protected, &BTreeMap::new(), false)?;
            plan.catalog_id = Some(session.catalog_id().to_owned());
            for (entry, row) in session.listing().entries.iter().zip(&mut plan.paths) {
                row.nested_pending = false;
                if row.target.is_some()
                    && entry
                        .native
                        .as_ref()
                        .is_some_and(|n| !matches!(n.kind, EntryKind::File | EntryKind::Directory))
                {
                    row.action = PlanAction::Reject;
                    row.reason = Some("use full extraction to restore links".into());
                    row.conflicts.push(PathConflict::Unsafe);
                }
            }
            plan.session_decisions = plan
                .paths
                .iter()
                .map(|row| (row.action, row.target.clone()))
                .collect();
            reserved.record(&plan);
            plans.push(plan);
        }
        Ok(plans)
    }

    /// A preview can go stale. Keep its chosen batch paths, but never replace
    /// an object that appeared or changed after the preview.
    pub async fn execute(
        &self,
        session: &ArchiveSession,
        cancel: CancellationToken,
    ) -> Result<PlanReport> {
        self.execute_with_passwords(session, &[], |_| {}, cancel)
            .await
    }

    /// Try the live session first, including any separate header credential.
    /// Candidates apply to member data only, never to another archive or plan.
    pub async fn execute_with_passwords(
        &self,
        session: &ArchiveSession,
        candidates: &[PasswordCandidate],
        mut verified_password: impl FnMut(&PasswordCandidate),
        cancel: CancellationToken,
    ) -> Result<PlanReport> {
        use PlanAction::*;
        if self.catalog_id.as_deref() != Some(session.catalog_id()) {
            return Err(invalid("the archive catalog changed; preview again"));
        }
        session.validate()?;
        if cancel.is_cancelled() {
            return Err(SmartZipError::Cancelled);
        }
        if self.paths.iter().any(|r| r.action == Ask) {
            return Err(invalid("resolve pending conflicts before extracting"));
        }
        let mut report = PlanReport::default();
        let mut indices = Vec::new();
        if self.paths.len() != session.listing().entries.len()
            || self.paths.len() != self.session_decisions.len()
        {
            return Err(invalid("catalog changed; preview again"));
        }
        for ((row, entry), (action, path)) in self
            .paths
            .iter()
            .zip(session.listing().entries.iter())
            .zip(&self.session_decisions)
        {
            if row.action != *action
                || row.target != *path
                || row.source != entry.path
                || entry
                    .native
                    .as_ref()
                    .is_some_and(|n| n.reference.index != row.index)
            {
                return Err(invalid("plan or catalog changed; preview again"));
            }
            let Some(target) = &row.target else {
                if row.action == Reject {
                    report.failures.insert(
                        row.index,
                        PlanFailure::new(
                            "unsafe_path",
                            row.reason.clone().unwrap_or_else(|| "rejected".into()),
                        ),
                    );
                } else {
                    report.skipped.push(row.index);
                }
                continue;
            };
            match row.action {
                Write | Overwrite => indices.push(row.index),
                Reuse | SkipSize => {
                    let parent = target.parent().ok_or_else(|| invalid("missing parent"))?;
                    if destination(parent)? != parent
                        || smartzip_archive::write::Version::read(target).ok().as_ref()
                            != self.overwrite_versions.get(&row.index)
                    {
                        report.failures.insert(
                            row.index,
                            PlanFailure::new(
                                "output_conflict",
                                "existing target changed; preview again",
                            ),
                        );
                    } else {
                        if row.action == Reuse {
                            report.reused.push(target.clone());
                        } else {
                            report.skipped.push(row.index);
                        }
                    }
                }
                Skip => report.skipped.push(row.index),
                Reject => {
                    report.failures.insert(
                        row.index,
                        PlanFailure::new(
                            "unsafe_path",
                            row.reason.clone().unwrap_or_else(|| "rejected".into()),
                        ),
                    );
                }
                Directory | Ask => {}
            }
        }
        if indices.is_empty() && !self.paths.iter().any(|r| r.action == Directory) {
            return Ok(report);
        }
        create_checked(&self.base, &self.base)?;
        // Publish only once. Plaintext and members unlocked by an earlier
        // credential must not be decoded or committed again on the next try.
        let mut staged: BTreeMap<u32, std::sync::Arc<VerifiedBatch>> = BTreeMap::new();
        let mut candidates = candidates
            .iter()
            .filter(|key| !key.value.is_empty())
            .peekable();
        let mut password: Option<&PasswordCandidate> = None;
        while !indices.is_empty() {
            let unlocked;
            let reader = if let Some(key) = password {
                unlocked = session.with_data_password(key.value.clone())?;
                &unlocked
            } else {
                session
            };
            let batch = reader
                .stage_partial(&indices, Some(&self.base), cancel.clone())
                .await?;
            session.validate()?;
            report.structural_error |= batch.structural_error();
            indices.clear();
            // An encrypted entry can stop the decoder before it reaches
            // later plain entries. Carry those unvisited indices forward too.
            let retry = candidates.peek().is_some()
                && batch
                    .failed()
                    .iter()
                    .any(|issue| issue.error == MemberProblem::PasswordRequired);
            for issue in batch.failed() {
                use MemberProblem::*;
                let category = match issue.error {
                    InvalidMember => "invalid_member",
                    PasswordRequired | Unchecked if retry => {
                        indices.push(issue.index);
                        continue;
                    }
                    PasswordRequired => "password_required",
                    Unsupported => "unsupported_method",
                    Corrupt => "corrupt_archive",
                    Io => "io",
                    Unchecked => "unchecked",
                };
                report.failures.insert(
                    issue.index,
                    PlanFailure::new(category, format!("{:?}", issue.error)),
                );
            }
            let batch = std::sync::Arc::new(batch);
            if let Some(key) = password {
                if batch.members().iter().any(|m| {
                    session
                        .file(m.index)
                        .ok()
                        .and_then(|e| e.native.as_ref())
                        .and_then(|n| n.encrypted)
                        == Some(true)
                }) {
                    verified_password(key);
                }
            }
            for member in batch.members() {
                staged.insert(member.index, batch.clone());
            }
            password = candidates.next();
        }
        session.validate()?;
        for row in &self.paths {
            if cancel.is_cancelled() {
                return Err(SmartZipError::Cancelled);
            }
            if !matches!(row.action, Directory | Write | Overwrite)
                || report.failures.contains_key(&row.index)
            {
                continue;
            }
            let Some(target) = &row.target else {
                continue;
            };
            let commit = || -> Result<()> {
                if row.action == Directory {
                    create_checked(&self.base, target)?;
                } else {
                    create_checked(
                        &self.base,
                        target.parent().ok_or_else(|| invalid("missing parent"))?,
                    )?;
                    if row.action == Overwrite {
                        let version = smartzip_archive::write::Version::read(target)
                            .map_err(|e| at(target, e))?;
                        if self.overwrite_versions.get(&row.index) != Some(&version) {
                            return Err(at(
                                target,
                                io::Error::new(
                                    io::ErrorKind::AlreadyExists,
                                    "overwrite target changed; preview again",
                                ),
                            ));
                        }
                    }
                    staged
                        .get(&row.index)
                        .ok_or_else(|| invalid("missing verified member"))?
                        .publish_member(row.index, target, row.action == Overwrite)?;
                }
                Ok(())
            };
            match commit() {
                Ok(()) => report.written.push(target.clone()),
                Err(e) => {
                    report
                        .failures
                        .insert(row.index, PlanFailure::new(e.category(), e.to_string()));
                }
            }
        }
        Ok(report)
    }
}

fn create_checked(base: &Path, target: &Path) -> Result<()> {
    let relative = target
        .strip_prefix(base)
        .map_err(|_| invalid("outside output directory"))?;
    if destination(base)? != base {
        return Err(invalid("destination changed; preview again"));
    }
    fs::create_dir_all(base).map_err(|e| at(base, e))?;
    let mut current = base.to_owned();
    for part in relative.components() {
        if !matches!(part, std::path::Component::Normal(_)) {
            return Err(invalid("unsafe directory component"));
        }
        current.push(part);
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists
                    && fs::symlink_metadata(&current).is_ok_and(|m| m.is_dir()) => {}
            Err(e) => return Err(at(&current, e)),
        }
    }
    Ok(())
}
