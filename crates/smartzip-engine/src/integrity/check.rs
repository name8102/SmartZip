use super::*;
use smartzip_archive::{
    diagnostic::{self, DiagnosticControl},
    integrity::TestArchiveReport,
    volumes::signature_format,
};
use std::collections::{HashMap, VecDeque};

#[derive(Debug, Serialize)]
pub struct MemberCheck {
    pub index: u32,
    pub path: PathBuf,
    pub status: Status,
}
#[derive(Debug, Default, Serialize)]
pub struct VolumeCheck {
    pub missing: Vec<PathBuf>,
    pub unreadable: Vec<PathBuf>,
    pub confirmed: Vec<PathBuf>,
    pub issues: Vec<String>,
    /// At least one member of each group is suspect, not necessarily every volume.
    pub suspect_groups: Vec<Vec<PathBuf>>,
}
#[derive(Debug, Serialize)]
pub struct ArchiveCheck {
    /// Outer input followed by paths inside its nested archives.
    pub chain: Vec<PathBuf>,
    pub status: Status,
    pub volumes: VolumeCheck,
    pub members: Vec<MemberCheck>,
    pub unselected: usize,
}
#[derive(Debug, Serialize)]
pub struct CheckReport {
    pub quick: bool,
    pub archives: Vec<ArchiveCheck>,
}
impl CheckReport {
    pub fn success(&self) -> bool {
        !self.archives.is_empty()
            && self.archives.iter().all(|a| {
                a.status
                    == if self.quick {
                        Status::Headers
                    } else {
                        Status::Verified
                    }
            })
    }
    pub fn summary(&self) -> String {
        let passed = self
            .archives
            .iter()
            .filter(|a| matches!(a.status, Status::Headers | Status::Verified))
            .count();
        let verified = self
            .archives
            .iter()
            .flat_map(|a| &a.members)
            .filter(|m| m.status.complete())
            .count();
        let detail = if self.quick {
            "仅检查目录，未校验内容".into()
        } else {
            format!("已验证 {verified} 个成员")
        };
        format!("归档通过 {passed}/{}，{detail}", self.archives.len())
    }
}

struct Job {
    path: PathBuf,
    chain: Vec<PathBuf>,
    base: Option<PathBuf>,
}
impl Job {
    fn label(&self, path: &Path) -> PathBuf {
        self.base
            .as_ref()
            .and_then(|b| path.strip_prefix(b).ok())
            .unwrap_or(path)
            .to_owned()
    }
    fn labels(&self, paths: &[PathBuf]) -> Vec<PathBuf> {
        paths.iter().map(|p| self.label(p)).collect()
    }
}
fn localize(set: &VolumeSet, job: &Job, out: &mut ArchiveCheck, cancel: &CancellationToken) {
    let names = out
        .members
        .iter()
        .filter(|m| m.status == Status::Corrupt)
        .map(|m| m.path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let diagnosis = diagnostic::inspect(
        set,
        &names,
        &DiagnosticControl::with_cancellation(cancel.clone()),
        1,
    );
    let mut report = TestArchiveReport::new(set.clone(), set.entrypoint.clone());
    report.evidence = diagnosis.evidence;
    report.missing_volumes.extend(diagnosis.missing);
    report.unreadable_volumes.extend(diagnosis.unreadable);
    crate::test_reduce::reduce(&mut report);
    if set.members.iter().any(|m| !m.unchanged()) {
        out.status = Status::Unchecked;
        for m in &mut out.members {
            m.status = Status::Unchecked;
        }
        return;
    }
    let v = &mut out.volumes;
    v.missing = job.labels(&report.missing_volumes);
    v.unreadable = job.labels(&report.unreadable_volumes);
    v.confirmed = report
        .confirmed_volumes
        .iter()
        .map(|v| job.label(&v.path))
        .collect();
    v.suspect_groups = report
        .suspect_groups
        .iter()
        .map(|g| job.labels(&g.members))
        .collect();
    if v.confirmed.is_empty()
        && v.suspect_groups.is_empty()
        && v.missing.is_empty()
        && v.unreadable.is_empty()
    {
        v.suspect_groups.push(job.labels(&set.paths()));
    }
    if !v.missing.is_empty() {
        out.status = Status::Missing;
    } else if !v.unreadable.is_empty() {
        out.status = Status::Unreadable;
    } else if !v.confirmed.is_empty() {
        out.status = Status::Corrupt;
    }
}

async fn verify(
    session: &ArchiveSession,
    indices: &[u32],
    out: &mut ArchiveCheck,
    cancel: &CancellationToken,
) -> Result<()> {
    let checked = session.verify_detailed(indices, cancel.clone()).await?;
    let codes = checked.items.into_iter().collect::<HashMap<_, _>>();
    let failure = checked.verdict.as_ref().err().map(Status::from_error);
    let specific = indices
        .iter()
        .any(|i| codes.get(i).is_some_and(|code| *code != 0));
    out.status = failure.unwrap_or(Status::Verified);
    for item in &mut out.members {
        let plain = session
            .file(item.index)?
            .native
            .as_ref()
            .and_then(|n| n.encrypted)
            == Some(false);
        item.status = match codes.get(&item.index).copied() {
            Some(0) if failure.is_none() || specific => Status::Verified,
            Some(1) => Status::Unsupported,
            Some(9) => Status::PasswordRequired,
            Some(2 | 3 | 5 | 6 | 7 | 8) if plain && failure != Some(Status::Unreadable) => {
                Status::Corrupt
            }
            _ if failure.is_none() => Status::Verified,
            _ => failure.unwrap_or(Status::Unchecked),
        };
        if item.status == Status::Corrupt {
            out.status = Status::Corrupt;
        }
    }
    Ok(())
}

struct Walk<'a> {
    opt: &'a CheckOptions,
    cancel: &'a CancellationToken,
    queue: VecDeque<Job>,
    scratch: tempfile::TempDir,
    remaining: u64,
    members: usize,
    scheduled: usize,
}
impl Walk<'_> {
    async fn inspect(
        &mut self,
        source: &Source,
        out: &mut ArchiveCheck,
        serial: usize,
    ) -> Result<()> {
        let depth = out.chain.len() - 1;
        if depth > self.opt.max_depth {
            out.status = Status::Limit;
            return Ok(());
        }
        let password = if depth == 0 {
            self.opt.password.clone()
        } else {
            None
        };
        let session = source
            .open(password, self.remaining.max(1), self.cancel)
            .await?;
        let requested = if depth == 0 {
            self.opt.members.as_slice()
        } else {
            &[]
        };
        let indices = selection(&session, requested)?;
        out.unselected = session
            .listing()
            .entries
            .iter()
            .filter(|e| !e.is_dir)
            .count()
            .saturating_sub(indices.len());
        if self.opt.quick {
            out.status = Status::Headers;
            return Ok(());
        }
        if indices.len() > self.members {
            out.status = Status::Limit;
            return Ok(());
        }
        self.members -= indices.len();
        let mut bytes = Some(0u64);
        for &index in &indices {
            let e = session.file(index)?;
            out.members.push(MemberCheck {
                index,
                path: e.path.clone(),
                status: Status::Unchecked,
            });
            bytes = bytes.and_then(|sum| sum.checked_add(e.uncompressed_size?));
        }
        if indices.is_empty() {
            out.status = if out.unselected == 0 {
                Status::Verified
            } else {
                Status::Unchecked
            };
            return Ok(());
        }
        if bytes.is_some_and(|n| n > self.remaining) || self.remaining == 0 {
            out.status = Status::Limit;
            return Ok(());
        }
        if !self.opt.recursive && bytes.is_some() {
            verify(&session, &indices, out, self.cancel).await?;
            self.remaining -= bytes.unwrap_or_default();
            return Ok(());
        }
        // Decode once: failed output stays private. Only native successes
        // can become inputs to a subsequent nested session.
        let batch = session
            .stage_partial(&indices, Some(self.scratch.path()), self.cancel.clone())
            .await?;
        let failed = batch
            .failed()
            .iter()
            .map(|f| (f.index, Status::from(f.error)))
            .collect::<HashMap<_, _>>();
        out.status = Status::Verified;
        for m in &mut out.members {
            m.status = failed.get(&m.index).copied().unwrap_or(Status::Verified);
            if batch.structural_error() && m.status == Status::Corrupt {
                m.status = Status::Suspect;
            }
            if !m.status.complete()
                && (out.status == Status::Verified || m.status == Status::Corrupt)
            {
                out.status = m.status;
            }
        }
        let actual = batch
            .members()
            .iter()
            .fold(0u64, |sum, m| sum.saturating_add(m.size));
        self.remaining = self
            .remaining
            .saturating_sub(actual.max(bytes.unwrap_or_default()));
        if !self.opt.recursive {
            return Ok(());
        }
        let base = self
            .scratch
            .path()
            .canonicalize()
            .map_err(|e| at(self.scratch.path(), e))?
            .join(serial.to_string());
        for member in batch.publish(&base, self.cancel)? {
            cancelled(self.cancel)?;
            let path = base.join(&member.path);
            if crate::format_from_extension(&path).is_none() && signature_format(&path).is_none() {
                continue;
            }
            if self.scheduled >= 1024 {
                out.status = Status::Limit;
                break;
            }
            let mut chain = out.chain.clone();
            chain.push(member.path);
            self.queue.push_back(Job {
                path,
                chain,
                base: Some(base.clone()),
            });
            self.scheduled += 1;
        }
        Ok(())
    }
}

/// Checks a local batch. Adjacent volume discovery is intentional, so remote
/// services must use an explicitly authorized session rather than this helper.
pub async fn check(
    inputs: &[PathBuf],
    options: &CheckOptions,
    cancel: CancellationToken,
) -> Result<CheckReport> {
    if inputs.is_empty()
        || inputs.len() > 1024
        || options.max_depth > 32
        || options.byte_limit == 0
        || options.quick && (options.recursive || !options.members.is_empty())
        || inputs.len() > 1 && (!options.members.is_empty() || !options.volumes.is_empty())
    {
        return Err(invalid(
            "invalid check mode, batch size, depth or byte limit",
        ));
    }
    cancelled(&cancel)?;
    let mut walk = Walk {
        opt: options,
        cancel: &cancel,
        queue: inputs
            .iter()
            .map(|path| Job {
                path: path.clone(),
                chain: vec![path.clone()],
                base: None,
            })
            .collect(),
        scratch: super::private_directory()
            .prefix(".smartzip-check-")
            .tempdir()
            .map_err(|e| Error::io(None, e))?,
        remaining: options.byte_limit,
        members: 100_000,
        scheduled: inputs.len(),
    };
    let mut result = CheckReport {
        quick: options.quick,
        archives: vec![],
    };
    let mut seen = HashSet::new();
    while let Some(job) = walk.queue.pop_front() {
        cancelled(&cancel)?;
        let mut out = ArchiveCheck {
            chain: job.chain.clone(),
            volumes: VolumeCheck::default(),
            members: vec![],
            unselected: 0,
            status: Status::Unchecked,
        };
        let extra = if job.base.is_none() {
            options.volumes.as_slice()
        } else {
            &[]
        };
        match Source::collect(&job.path, extra) {
            Err(e) => out.status = Status::from_error(&at(&job.path, e)),
            Ok(source) => {
                let set = &source.set;
                out.volumes.issues = set.issues.clone();
                if !seen.insert(set.entrypoint.clone()) {
                    continue;
                }
                out.volumes.missing = job.labels(&set.missing);
                out.volumes.unreadable = job.labels(&set.unreadable);
                if !set.missing.is_empty() {
                    out.status = Status::Missing;
                } else if !set.unreadable.is_empty() {
                    out.status = Status::Unreadable;
                } else if set.ambiguous {
                    out.status = Status::Suspect;
                    out.volumes.suspect_groups.push(job.labels(&set.paths()));
                } else {
                    if let Err(e) = walk.inspect(&source, &mut out, result.archives.len()).await {
                        if matches!(e, Error::Cancelled) {
                            return Err(e);
                        }
                        out.status = Status::from_error(&e);
                    }
                    if !set.issues.is_empty()
                        && matches!(out.status, Status::Headers | Status::Verified)
                    {
                        out.status = Status::Suspect;
                    }
                    if !options.quick && matches!(out.status, Status::Suspect | Status::Corrupt) {
                        localize(set, &job, &mut out, &cancel);
                    }
                }
            }
        }
        result.archives.push(out);
    }
    cancelled(&cancel)?;
    Ok(result)
}
