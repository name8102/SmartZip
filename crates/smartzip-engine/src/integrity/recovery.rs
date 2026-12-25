use super::*;
use smartzip_archive::paths::NoReplace;
use std::{collections::HashMap, fs, io::Read};

const STRUCTURAL: &str = "container verification failed; the catalog may be incomplete";
const RECEIPT: &str = "recovery.json";
const MAX_RECEIPT: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveredMember {
    pub index: u32,
    pub path: PathBuf,
    pub size: Option<u64>,
    pub crc: Option<u32>,
    pub status: Status,
    /// Relative to the recovery root, never interpreted as an archive filename.
    pub output: Option<PathBuf>,
    pub blake3: Option<String>,
    pub incomplete: Option<PathBuf>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub source: PathBuf,
    pub generation: u32,
    pub missing: Vec<PathBuf>,
    pub issues: Vec<String>,
    pub unreadable: Vec<PathBuf>,
    pub members: Vec<RecoveredMember>,
}
impl RecoveryReport {
    pub fn success(&self) -> bool {
        self.missing.is_empty()
            && self.unreadable.is_empty()
            && self.issues.is_empty()
            && !self.members.is_empty()
            && self.members.iter().all(|m| m.status.complete())
    }
    pub fn summary(&self) -> String {
        let verified = self
            .members
            .iter()
            .filter(|m| m.status == Status::Verified)
            .count();
        let reused = self
            .members
            .iter()
            .filter(|m| m.status == Status::Reused)
            .count();
        let quarantined = self
            .members
            .iter()
            .filter(|m| m.incomplete.is_some())
            .count();
        format!("已恢复 {verified}，复用 {reused}，未恢复 {}（其中隔离 {quarantined}），缺卷 {}，不可读卷 {}，结构异常 {}",self.members.len()-verified-reused,self.missing.len(),self.unreadable.len(),self.issues.len())
    }
}

fn generation(n: u32) -> PathBuf {
    if n == 0 {
        PathBuf::new()
    } else {
        format!("retry-{n:06}").into()
    }
}
fn previous(root: &Path, source: &Path) -> Result<RecoveryReport> {
    let mut last = 0;
    for item in fs::read_dir(root).map_err(|e| at(root, e))? {
        let item = item.map_err(|e| at(root, e))?;
        if let Some(n) = item
            .file_name()
            .to_str()
            .and_then(|s| s.strip_prefix("retry-"))
            .and_then(|v| v.parse::<u32>().ok())
        {
            if generation(n) == Path::new(&item.file_name()) {
                last = last.max(n);
            }
        }
    }
    let path = generation(last).join(RECEIPT);
    let file = checksums::open_under(root, &path).map_err(|e| at(&root.join(&path), e))?;
    let mut data = vec![];
    file.take(MAX_RECEIPT + 1)
        .read_to_end(&mut data)
        .map_err(|e| at(root, e))?;
    if data.len() as u64 > MAX_RECEIPT {
        return Err(invalid("recovery receipt too large"));
    }
    let prev: RecoveryReport =
        serde_json::from_slice(&data).map_err(|_| invalid("invalid recovery receipt"))?;
    if prev.generation != last || prev.source != source {
        return Err(invalid(
            "recovery receipt belongs to a different source or generation",
        ));
    }
    Ok(prev)
}

fn reusable(
    root: &Path,
    item: &RecoveredMember,
    old: &RecoveredMember,
    cancel: &CancellationToken,
) -> bool {
    if !old.status.complete()
        || old.path != item.path
        || old.size != item.size
        || old.crc != item.crc
    {
        return false;
    }
    let (Some(path), Some(hash), Some(size), Some(crc)) =
        (&old.output, &old.blake3, item.size, item.crc)
    else {
        return false;
    };
    let valid = path.starts_with("verified")
        || path
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .and_then(|s| s.strip_prefix("retry-"))
            .and_then(|s| s.parse::<u32>().ok())
            .is_some_and(|n| path.starts_with(generation(n).join("verified")));
    if !valid {
        return false;
    }
    let Ok(file) = checksums::open_under(root, path) else {
        return false;
    };
    if !file.metadata().is_ok_and(|m| m.len() == size) {
        return false;
    }
    checksums::digest_and_crc(file, Algorithm::Blake3, true, cancel)
        .is_ok_and(|(sum, actual)| &sum == hash && actual == crc)
}
/// Publish a new generation only after all member outcomes are known. Earlier
/// verified files, damaged input, and previous quarantines are never replaced.
pub async fn recover(
    input: &Path,
    output: &Path,
    options: &RecoveryOptions,
    cancel: CancellationToken,
) -> Result<RecoveryReport> {
    cancelled(&cancel)?;
    if options.byte_limit == 0 {
        return Err(invalid("byte limit must be positive"));
    }
    let group = Source::collect(input, &options.volumes).map_err(|e| at(input, e))?;
    let set = &group.set;
    if set.ambiguous {
        return Err(invalid("ambiguous volume set"));
    }
    let source = set.entrypoint.clone();
    let mut report = RecoveryReport {
        source: source.clone(),
        generation: 0,
        issues: set.issues.clone(),
        missing: set.missing.clone(),
        unreadable: set.unreadable.clone(),
        members: vec![],
    };
    let mut prior = HashMap::new();
    let mut structural = false;
    match fs::symlink_metadata(output) {
        Ok(m) if options.retry && m.is_dir() => {
            let old = previous(output, &source)?;
            structural = old.issues.iter().any(|issue| issue == STRUCTURAL);
            report.generation = old
                .generation
                .checked_add(1)
                .ok_or_else(|| invalid("too many recovery attempts"))?;
            prior = old
                .members
                .into_iter()
                .map(|item| (item.index, item))
                .collect();
        }
        Ok(_) => {
            return Err(at(
                output,
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "use a new output or retry a previous recovery",
                ),
            ))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(at(output, e)),
    }
    let session = match group
        .open(options.password.clone(), options.byte_limit, &cancel)
        .await
    {
        Ok(v) => v,
        Err(e)
            if !matches!(e, Error::Cancelled)
                && (!report.missing.is_empty() || !report.unreadable.is_empty()) =>
        {
            return Ok(report)
        }
        Err(e) => return Err(e),
    };
    let mut pending = vec![];
    let selected = selection(&session, &options.members)?;
    if selected.is_empty() || selected.len() > 100_000 {
        return Err(invalid("expected 1..100000 ordinary files"));
    }
    for index in selected {
        cancelled(&cancel)?;
        let entry = session.file(index)?;
        let mut item = RecoveredMember {
            index,
            path: entry.path.clone(),
            size: entry.uncompressed_size,
            crc: entry.native.as_ref().and_then(|n| n.crc),
            status: Status::Unchecked,
            output: None,
            blake3: None,
            incomplete: None,
        };
        // Encrypted data must always go through the current authorized session.
        if let Some(old) = prior.get(&index).filter(|old| {
            entry.native.as_ref().and_then(|n| n.encrypted) == Some(false)
                && reusable(output, &item, old, &cancel)
        }) {
            item.status = Status::Reused;
            item.output = old.output.clone();
            item.blake3 = old.blake3.clone();
        } else {
            pending.push(index);
        }
        report.members.push(item);
    }
    cancelled(&cancel)?;
    session.validate()?;
    if pending.is_empty() {
        if structural {
            report.issues.push(STRUCTURAL.into());
        }
        report.generation -= 1;
        return Ok(report);
    }
    let prefix = generation(report.generation);
    let target = if report.generation == 0 {
        output.to_owned()
    } else {
        output.join(&prefix)
    };
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let temp = super::private_directory()
        .prefix(".smartzip-recovery-")
        .tempdir_in(parent)
        .map_err(|e| at(parent, e))?;
    let root = temp.path();
    let batch = session
        .stage_recovery(&pending, root, options.keep_incomplete, cancel.clone())
        .await?;
    if batch.structural_error() {
        report.issues.push(STRUCTURAL.into());
    }
    let failed = batch
        .failed()
        .iter()
        .map(|item| (item.index, item.error))
        .collect::<HashMap<_, _>>();
    for item in &mut report.members {
        cancelled(&cancel)?;
        if let Some(problem) = failed.get(&item.index) {
            item.status = if batch.structural_error() && *problem == MemberProblem::Corrupt {
                Status::Unchecked
            } else {
                (*problem).into()
            };
            if options.keep_incomplete {
                item.incomplete = batch.quarantine(item.index)?.map(|name| prefix.join(name));
            }
        }
    }
    let mut outputs = batch
        .publish(&root.join("verified"), &cancel)?
        .into_iter()
        .map(|m| (m.index, m.path))
        .collect::<HashMap<_, _>>();
    for item in &mut report.members {
        if let Some(path) = outputs.remove(&item.index) {
            cancelled(&cancel)?;
            let relative = Path::new("verified").join(path);
            let file = root.join(&relative);
            item.blake3 = Some(digest_file(&file, Algorithm::Blake3, &cancel).map_err(|e| {
                if cancel.is_cancelled() {
                    Error::Cancelled
                } else {
                    at(&file, e)
                }
            })?);
            item.status = Status::Verified;
            item.output = Some(prefix.join(relative));
        }
    }
    let receipt = serde_json::to_vec_pretty(&report)
        .map_err(|_| invalid("cannot encode recovery receipt"))?;
    if receipt.len() as u64 > MAX_RECEIPT {
        return Err(invalid("recovery receipt too large"));
    }
    fs::write(root.join(RECEIPT), receipt).map_err(|e| at(root, e))?;
    cancelled(&cancel)?;
    session.validate()?;
    NoReplace::default()
        .commit(root, &target)
        .map_err(|e| at(&target, e))?;
    let _ = temp.keep();
    Ok(report)
}
