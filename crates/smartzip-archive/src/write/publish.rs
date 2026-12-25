//! Single-file replacement is atomic. Volumes cannot be swapped together:
//! retain all originals and a journal until the entire group has been published.
use super::*;
use std::{fs::File, io::Write};

pub(super) struct Transaction {
    stage: recovery::Workspace,
    source: Option<Source>,
    base: PathBuf,
    split: bool,
    before: Vec<Version>,
    parent: PathBuf,
}

fn versions(base: &Path, split: bool) -> io::Result<Vec<Version>> {
    if !split {
        return Ok(existing(base)?.into_iter().collect());
    }
    let mut found = Vec::new();
    for i in 1..=100_001 {
        let Some(v) = existing(&part_name(base, i))? else {
            break;
        };
        if i > 100_000 {
            return Err(invalid("too many volumes"));
        }
        found.push(v);
    }
    Ok(found)
}

pub(super) fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    Ok(())
}

impl Transaction {
    pub(super) fn begin(mut request: WriteRequest) -> io::Result<(Self, WriteRequest)> {
        options::validate(&request, options::format(&request)?)?;
        if let Some(source) = &request.source {
            source.check()?
        }
        let split = request.options.volume_bytes.is_some();
        let mut base = std::path::absolute(&request.output)?;
        if base.extension().is_some_and(|e| e == "001") {
            if !split {
                return Err(invalid(
                    "use a new archive name or set a volume size for .001",
                ));
            }
            base.set_extension("");
        }
        let parent = base
            .parent()
            .ok_or_else(|| invalid("invalid destination"))?
            .canonicalize()?;
        base = parent.join(
            base.file_name()
                .ok_or_else(|| invalid("invalid destination name"))?,
        );
        request.output = base.clone();
        let before = versions(&base, split)?;
        if !split
            && request.source.as_ref().is_some_and(|s| {
                s.remaining_volumes
                    .iter()
                    .any(|(part, _)| part.canonicalize().is_ok_and(|p| p == base))
            })
        {
            return Err(invalid("output cannot replace a volume of the source"));
        }
        if !before.is_empty() && !request.replace {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("destination exists: {}", base.display()),
            ));
        }
        if split && !before.is_empty() {
            // A non-archive file named .002 must never be swept up by --replace.
            let Some(source) = &request.source else {
                return Err(invalid("existing volumes require an explicit source group"));
            };
            if source.path.canonicalize()? != part_name(&base, 1)
                || source.remaining_volumes.len() + 1 != before.len()
            {
                return Err(invalid(
                    "cannot replace another volume group; choose a new name",
                ));
            }
        }
        for input in request
            .inputs
            .iter()
            .chain(request.edits.iter().filter_map(|e| match e {
                Edit::Add { path, .. } | Edit::Replace { path, .. } => Some(path),
                _ => None,
            }))
        {
            let mut abs = std::path::absolute(input)?;
            if !fs::symlink_metadata(&abs)?.is_symlink() {
                abs = abs.canonicalize()?
            }
            let input = abs;
            if base.starts_with(&input)
                || before
                    .iter()
                    .enumerate()
                    .any(|(i, _)| split && part_name(&base, i + 1) == input)
            {
                return Err(invalid(
                    "output must not be inside or replace its own inputs",
                ));
            }
        }
        let stage = recovery::Workspace::new(&parent, Some(&base))?;
        Ok((
            Self {
                stage,
                base,
                split,
                before,
                parent,
                source: request.source.clone(),
            },
            request,
        ))
    }
    pub(super) fn path(&self) -> &Path {
        self.stage.path()
    }

    pub(super) fn receipt(&self) -> PathBuf {
        self.stage.receipt()
    }

    pub(super) fn commit(
        mut self,
        mut report: WriteReport,
        cancel: CancellationToken,
    ) -> io::Result<WriteReport> {
        let count = report.outputs.len();
        if count == 0 || count > 100_000 || (!self.split && count != 1) {
            return Err(invalid("incomplete staged archive"));
        }
        // Reject unexpected files and clear only our own intermediate data
        // before a publication can move an original into the staging tree.
        self.stage.prepare()?;
        report.outputs.clear();
        let mut next = Vec::with_capacity(count);
        for i in 0..count {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            let path = self.path().join(format!("new-{i}"));
            let version = Version::read(&path)?;
            File::open(&path)?.sync_all()?;
            next.push(version);
            report.outputs.push(if self.split {
                part_name(&self.base, i + 1)
            } else {
                self.base.clone()
            });
        }
        if self.split
            && existing(&part_name(&self.base, count.max(self.before.len()) + 1))?.is_some()
        {
            return Err(invalid(
                "another volume follows this group; choose a new name",
            ));
        }
        if let Some(source) = self.source.as_ref() {
            source.check()?;
        }
        if self.before != versions(&self.base, self.split)? {
            return Err(invalid(
                "destination changed during save; retry with a new name",
            ));
        }
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        if !self.split {
            let staged = self.path().join("new-0");
            if self.before.is_empty() {
                crate::paths::NoReplace::default().commit(&staged, &self.base)?;
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = fs::metadata(&self.base)?.permissions().mode() & 0o777;
                    fs::set_permissions(&staged, fs::Permissions::from_mode(mode))?;
                }
                if versions(&self.base, false)? != self.before {
                    return Err(invalid("destination changed during save"));
                }
                fs::rename(&staged, &self.base)?;
            }
        } else {
            let journal = Journal {
                base: self.base.file_name().unwrap().into(),
                previous: self.before,
                next,
            };
            let saved = self.stage.path();
            self.stage.journal(journal.persist(saved)?)?;
            if let Err(error) = journal.publish(saved) {
                if let Err(rollback) = journal.rollback(saved) {
                    return Err(io::Error::other(format!(
                        "save failed ({error}); recovery required ({rollback}); retained {}",
                        saved.display()
                    )));
                }
                self.stage.restored()?;
                return Err(error);
            }
            self.stage.published()?;
        }
        if let Err(error) = self.stage.finish() {
            report.warnings.push(format!(
                "published; retained staging directory {}: {error}",
                self.stage.path().display()
            ));
        }
        if let Err(e) = sync_dir(&self.parent) {
            report
                .warnings
                .push(format!("published; directory sync failed: {e}"))
        }
        Ok(report)
    }
}

/// link(2) does not replace an existing file, even in a cross-process race.
fn install_new(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Journal {
    base: PathBuf,
    previous: Vec<Version>,
    next: Vec<Version>,
}
impl Journal {
    fn target(&self, stage: &Path, i: usize) -> PathBuf {
        part_name(&stage.parent().unwrap().join(&self.base), i + 1)
    }
    fn persist(&self, stage: &Path) -> io::Result<String> {
        let mut f = File::create_new(stage.join("journal.json"))?;
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > 64 * 1024 * 1024 {
            return Err(invalid("journal too large"));
        }
        f.write_all(&bytes)?;
        f.sync_all()?;
        sync_dir(stage)?;
        sync_dir(stage.parent().unwrap())?;
        Ok(blake3::hash(&bytes).to_hex().to_string())
    }
    fn publish(&self, stage: &Path) -> io::Result<()> {
        let move_aside = crate::paths::NoReplace::default();
        for (i, v) in self.previous.iter().enumerate() {
            let old = self.target(stage, i);
            if Version::read(&old)? != *v {
                return Err(invalid("volume changed during publication"));
            }
            let backup = stage.join(format!("old-{i}"));
            move_aside.commit(&old, &backup)?;
            if !same(v, &Version::read(&backup)?) {
                let _ = move_aside.commit(&backup, &old);
                return Err(invalid("volume changed while creating backup"));
            }
        }
        sync_dir(stage)?;
        for i in (0..self.next.len()).rev() {
            let path = stage.join(format!("new-{i}"));
            if !same(&self.next[i], &Version::read(&path)?) {
                return Err(invalid("staged volume changed before publication"));
            }
            install_new(&path, &self.target(stage, i))?;
        }
        sync_dir(stage.parent().unwrap())?;
        Ok(())
    }

    pub(super) fn check_target(&self, stage: &Path, output: Option<&Path>) -> io::Result<()> {
        if self.base.file_name() != Some(self.base.as_os_str())
            || self.next.is_empty()
            || self.previous.len().max(self.next.len()) > 100_000
            || output != Some(stage.parent().unwrap().join(&self.base).as_path())
        {
            return Err(invalid("invalid recovery journal"));
        }
        Ok(())
    }

    pub(super) fn backup(&self, relative: &Path, meta: &fs::Metadata) -> bool {
        let Some((kind, number)) = relative.to_str().and_then(|s| s.split_once('-')) else {
            return false;
        };
        let Ok(i) = number.parse::<usize>() else {
            return false;
        };
        if number != i.to_string() {
            return false;
        }
        let version = match kind {
            "old" => self.previous.get(i),
            "withdrawn" => self.next.get(i),
            _ => None,
        };
        version.is_some_and(|v| Version::from_metadata(meta).is_ok_and(|m| same(v, &m)))
    }

    pub(super) fn validate(&self, stage: &Path, state: SaveState) -> io::Result<()> {
        for i in 0..self.previous.len().max(self.next.len()) {
            let dest = self.target(stage, i);
            let current = existing(&dest)?;
            let previous = self.previous.get(i);
            let next = self.next.get(i);
            let matches = |version: Option<&Version>| match (&current, version) {
                (Some(a), Some(b)) => same(a, b),
                (None, None) => true,
                _ => false,
            };
            let staged = existing(&stage.join(format!("new-{i}")))?;
            if staged
                .as_ref()
                .is_some_and(|m| !next.is_some_and(|v| same(m, v)))
            {
                return Err(invalid("staged volume changed"));
            }
            let safe = match state {
                SaveState::Published => matches(next),
                SaveState::Restored => matches(previous),
                SaveState::Interrupted => {
                    if staged.is_none() && next.is_some() {
                        return Err(invalid("staged volume missing"));
                    }
                    if matches(previous) {
                        continue;
                    }
                    if let Some(v) = previous {
                        if !same(v, &Version::read(&stage.join(format!("old-{i}")))?) {
                            return Err(invalid("volume backup changed"));
                        }
                    }
                    current.is_none() || matches(next)
                }
                _ => false,
            };
            if !safe {
                return Err(invalid(format!(
                    "volume changed externally: {}",
                    dest.display()
                )));
            }
        }
        Ok(())
    }

    pub(super) fn rollback(&self, stage: &Path) -> io::Result<()> {
        // Preflight *every* target and backup before withdrawing even one part.
        self.validate(stage, SaveState::Interrupted)?;
        // A hard link changes ctime. Compare object identity, size and mtime.
        let commit = crate::paths::NoReplace::default();
        let mut restore = Vec::new();
        for i in 0..self.previous.len().max(self.next.len()) {
            let dest = self.target(stage, i);
            if let Some(current) = existing(&dest)? {
                if self.previous.get(i).is_some_and(|v| same(v, &current)) {
                    continue;
                }
                let staged = stage.join(format!("new-{i}"));
                if !self.next.get(i).is_some_and(|v| same(v, &current))
                    || !same(&Version::read(&staged)?, &current)
                {
                    return Err(invalid(format!(
                        "refusing to overwrite externally changed {}",
                        dest.display()
                    )));
                }
                // Move into private storage before unlinking. A concurrent
                // replacement must not be lost between stat and publication.
                let withdrawn = stage.join(format!("withdrawn-{i}"));
                commit.commit(&dest, &withdrawn)?;
                if !same(&current, &Version::read(&withdrawn)?) {
                    let _ = commit.commit(&withdrawn, &dest);
                    return Err(invalid("volume changed during recovery"));
                }
                fs::remove_file(withdrawn)?;
            }
            if let Some(v) = self.previous.get(i) {
                let old = stage.join(format!("old-{i}"));
                if !same(&Version::read(&old)?, v) {
                    return Err(invalid("backup changed"));
                }
                restore.push((old, dest));
            }
        }
        // Do not make the starting volume visible while later parts are missing.
        for (old, dest) in restore.into_iter().rev() {
            commit.commit(&old, &dest)?;
        }
        sync_dir(stage.parent().unwrap())
    }
}
fn same(a: &Version, b: &Version) -> bool {
    #[cfg(unix)]
    if a.device != b.device || a.inode != b.inode {
        return false;
    }
    a.bytes == b.bytes && a.modified == b.modified
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    fn staged(root: &Path) -> (recovery::Workspace, Journal) {
        let output = root.join("data.zip");
        let workspace = recovery::Workspace::new(root, Some(&output)).unwrap();
        let stage = workspace.path();
        let worker = recovery::worker_lease(&workspace.receipt(), stage).unwrap();
        let mut journal = Journal {
            base: "data.zip".into(),
            previous: Vec::new(),
            next: Vec::new(),
        };
        for i in 0..3 {
            let path = journal.target(stage, i);
            fs::write(&path, format!("original {i}")).unwrap();
            journal.previous.push(Version::read(&path).unwrap());
            let new = stage.join(format!("new-{i}"));
            write!(worker.create_file(&new).unwrap(), "new {i}").unwrap();
            journal.next.push(Version::read(&new).unwrap());
        }
        drop(worker);
        workspace.journal(journal.persist(stage).unwrap()).unwrap();
        (workspace, journal)
    }
    fn publish_steps(stage: &Path, journal: &Journal, step: usize) {
        for i in 0..step.min(3) {
            fs::rename(journal.target(stage, i), stage.join(format!("old-{i}"))).unwrap();
        }
        for n in 3..step {
            let i = 5 - n;
            install_new(&stage.join(format!("new-{i}")), &journal.target(stage, i)).unwrap();
        }
    }

    // Run each recovery fixture with a disposable registry, never the user's.
    fn isolated(test: &str) -> bool {
        if std::env::var_os("SMARTZIP_TEST_ISOLATED_RECEIPTS").is_some() {
            return true;
        }
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("write::publish::tests::{test}")])
            .env("SMARTZIP_CONFIG", dir.path().join("config.toml"))
            .env("SMARTZIP_TEST_ISOLATED_RECEIPTS", "1")
            .status()
            .unwrap();
        assert!(status.success());
        false
    }

    #[test]
    fn interrupted_multi_volume_publish_can_recover_at_each_step() {
        if !isolated("interrupted_multi_volume_publish_can_recover_at_each_step") {
            return;
        }
        for step in 0..=6 {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let (workspace, journal) = staged(&root);
            let stage = workspace.path().to_owned();
            publish_steps(&stage, &journal, step);
            assert_eq!(list_residues(&root).unwrap()[0].state, SaveState::Active);
            assert!(recover(&stage).is_err() && cleanup_residue(&stage).is_err());
            workspace.abandon();
            assert_eq!(known_residues().unwrap()[0].state, SaveState::Interrupted);
            assert!(cleanup_residue(&stage).is_err());
            recover(&stage).unwrap();
            recover(&stage).unwrap();
            assert_eq!(known_residues().unwrap()[0].state, SaveState::Restored);
            cleanup_residue(&stage).unwrap();
            assert!(known_residues().unwrap().is_empty());
            for i in 0..3 {
                assert_eq!(
                    fs::read_to_string(journal.target(&stage, i)).unwrap(),
                    format!("original {i}")
                );
            }
        }
    }

    #[test]
    fn rollback_refuses_external_changes_or_published_groups() {
        if !isolated("rollback_refuses_external_changes_or_published_groups") {
            return;
        }
        for committed in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let (workspace, journal) = staged(&root);
            let stage = workspace.path().to_owned();
            journal.publish(&stage).unwrap();
            if committed {
                workspace.published().unwrap();
                workspace.abandon();
                assert_eq!(list_residues(&root).unwrap()[0].state, SaveState::Published);
                assert!(recover(&stage).is_err());
                cleanup_residue(&stage).unwrap();
                assert_eq!(fs::read(journal.target(&stage, 0)).unwrap(), b"new 0");
                continue;
            }
            workspace.abandon();
            let external = journal.target(&stage, 1);
            fs::remove_file(&external).unwrap();
            fs::write(&external, b"external").unwrap();
            assert!(recover(&stage).is_err() && cleanup_residue(&stage).is_err());
            assert_eq!(fs::read(&external).unwrap(), b"external");
            assert_eq!(fs::read(journal.target(&stage, 0)).unwrap(), b"new 0");
            assert_eq!(fs::read(stage.join("old-1")).unwrap(), b"original 1");
        }
    }

    #[test]
    fn forged_journals_extra_files_and_replaced_inodes_have_no_authority() {
        if !isolated("forged_journals_extra_files_and_replaced_inodes_have_no_authority") {
            return;
        }
        for mode in ["unregistered", "journal", "foreign", "replaced", "symlink"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let (workspace, journal) = staged(&root);
            let stage = workspace.path().to_owned();
            publish_steps(&stage, &journal, 4);
            let receipt = workspace.receipt();
            workspace.abandon();
            let other = root.join("do-not-touch");
            fs::write(&other, b"mine").unwrap();
            match mode {
                "unregistered" => fs::remove_file(receipt).unwrap(),
                "journal" => fs::write(stage.join("journal.json"), "{}").unwrap(),
                "foreign" => fs::write(stage.join("notes"), "mine").unwrap(),
                "replaced" => {
                    fs::rename(stage.join("new-0"), root.join("kept")).unwrap();
                    fs::copy(&other, stage.join("new-0")).unwrap();
                }
                #[cfg(unix)]
                "symlink" => std::os::unix::fs::symlink(&other, stage.join("new-4")).unwrap(),
                _ => continue,
            }
            assert_eq!(
                list_residues(&root).unwrap()[0].state,
                SaveState::Unverified
            );
            assert!(recover(&stage).is_err() && cleanup_residue(&stage).is_err());
            assert_eq!(fs::read(&other).unwrap(), b"mine");
            assert_eq!(fs::read(stage.join("old-0")).unwrap(), b"original 0");
            assert_eq!(fs::read(journal.target(&stage, 2)).unwrap(), b"new 2");
        }
    }

    #[test]
    fn process_death_after_installing_one_part() {
        if !isolated("process_death_after_installing_one_part") {
            return;
        }
        if let Some(root) = std::env::var_os("SMARTZIP_DISPOSABLE_PART_TEST") {
            let (workspace, journal) = staged(Path::new(&root));
            publish_steps(workspace.path(), &journal, 4);
            println!("READY");
            io::stdout().flush().unwrap();
            std::thread::park();
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "write::publish::tests::process_death_after_installing_one_part",
                "--nocapture",
            ])
            .env("SMARTZIP_DISPOSABLE_PART_TEST", &root)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let ready = io::BufReader::new(child.stdout.take().unwrap())
            .lines()
            .any(|line| line.unwrap().contains("READY"));
        assert!(ready);
        let found = known_residues().unwrap();
        assert_eq!(found[0].state, SaveState::Active);
        let stage = &found[0].stage;
        assert!(recover(stage).is_err() && cleanup_residue(stage).is_err());
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(known_residues().unwrap()[0].state, SaveState::Interrupted);
        recover(stage).unwrap();
        cleanup_residue(stage).unwrap();
        for i in 0..3 {
            assert_eq!(
                fs::read_to_string(part_name(&root.join("data.zip"), i + 1)).unwrap(),
                format!("original {i}")
            );
        }
    }
}
