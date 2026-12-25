//! Recovery is a capability granted by a private local receipt, not by the
//! existence of a specially named directory in an untrusted output location.
mod lease;
use super::{invalid, private_dir, publish, publish::Journal};
pub(super) use lease::Lease as WorkerLease;
use lease::{Identity, Lease, Record};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SaveState {
    Active,
    Discardable,
    Interrupted,
    Published,
    Restored,
    Unverified,
}

#[derive(Clone, Debug, Serialize)]
pub struct SaveResidue {
    pub stage: PathBuf,
    pub output: Option<PathBuf>,
    pub state: SaveState,
    pub bytes: u64,
    pub detail: Option<String>,
}

impl SaveState {
    pub fn can_cleanup(self) -> bool {
        matches!(self, Self::Discardable | Self::Published | Self::Restored)
    }
}

fn candidate(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.starts_with(".smartzip-save-"))
}
fn receipt(stage: &Path) -> io::Result<PathBuf> {
    if !candidate(stage) {
        return Err(invalid("expected a SmartZip save directory"));
    }
    Ok(lease::registry(false)?.join(stage.file_name().unwrap()))
}
fn canonical(stage: &Path) -> io::Result<PathBuf> {
    let p = std::path::absolute(stage)?;
    if !candidate(&p) || !fs::symlink_metadata(&p)?.is_dir() {
        return Err(invalid("not a real save directory"));
    }
    p.canonicalize()
}

fn describe(stage: PathBuf) -> SaveResidue {
    let mut result = SaveResidue {
        stage,
        output: None,
        state: SaveState::Unverified,
        bytes: 0,
        detail: None,
    };
    let mut inspect = || -> io::Result<(SaveState, u64)> {
        let path = receipt(&result.stage)?;
        let header = lease::read_header(&path)?;
        header.check(&result.stage)?;
        result.output = header.output;
        let lease = Lease::acquire(&path, &result.stage, true)?;
        let inventory = Inventory::load(&lease)?;
        Ok((inventory.state, inventory.bytes))
    };
    match inspect() {
        Ok((state, bytes)) => {
            result.state = state;
            result.bytes = bytes;
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => result.state = SaveState::Active,
        Err(error) => result.detail = Some(error.to_string()),
    }
    result
}

/// Check a specific destination (not recursive). Legacy directories and
/// lookalikes are reported but never authorized for cleanup by their names.
pub fn list_residues(parent: &Path) -> io::Result<Vec<SaveResidue>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(parent.canonicalize()?)? {
        let path = entry?.path();
        if candidate(&path) {
            found.push(describe(path));
        }
    }
    found.sort_by(|a, b| a.stage.cmp(&b.stage));
    Ok(found)
}

/// Enumerate registered saves without scanning unrelated output trees.
/// This does filesystem I/O (possibly mounted volumes); run off the UI thread.
pub fn known_residues() -> io::Result<Vec<SaveResidue>> {
    let root = match lease::registry(false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    let mut found = Vec::new();
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if !candidate(&path) {
            continue;
        }
        if let Ok(header) = lease::read_header(&path) {
            if path.file_name() == header.stage.file_name() {
                found.push(describe(header.stage));
            }
        }
    }
    found.sort_by(|a, b| a.stage.cmp(&b.stage));
    Ok(found)
}

/// Recheck ownership, activity, contents and publication state on every call.
pub fn cleanup_residue(stage: &Path) -> io::Result<()> {
    let stage = canonical(stage)?;
    cleanup(&receipt(&stage)?, &stage)
}

fn cleanup(path: &Path, stage: &Path) -> io::Result<()> {
    let lease = Lease::acquire(path, stage, true)?;
    let inventory = Inventory::load(&lease)?;
    if !inventory.state.can_cleanup() {
        return Err(invalid("recover interrupted publication before cleanup"));
    }
    inventory.remove(&lease, false)?;
    lease.check()?;
    fs::remove_dir(stage)?;
    fs::remove_file(path)
}

/// Roll back an interrupted volume publication. Never promote partial archive
/// data to a finished result. Leave the verified residue for explicit cleanup.
pub fn recover(stage: &Path) -> io::Result<()> {
    let stage = canonical(stage)?;
    let lease = Lease::acquire(&receipt(&stage)?, &stage, true)?;
    let inventory = Inventory::load(&lease)?;
    if inventory.state == SaveState::Restored {
        return Ok(());
    }
    if inventory.state != SaveState::Interrupted {
        return Err(invalid("not an interrupted publication"));
    }
    let journal = inventory
        .journal
        .ok_or_else(|| invalid("missing journal"))?;
    journal.rollback(&stage)?;
    lease.record(Record::Restored)
}

struct Artifact {
    relative: PathBuf,
    identity: Identity,
    directory: bool,
}
struct Inventory {
    state: SaveState,
    bytes: u64,
    journal: Option<Journal>,
    items: Vec<Artifact>,
}

impl Inventory {
    fn load(lease: &Lease) -> io::Result<Self> {
        lease.check()?;
        let stage = &lease.header.stage;
        let mut expected = HashMap::new();
        let mut journal = None;
        let mut state = SaveState::Discardable;
        for record in lease.records()? {
            match (state, record?) {
                (SaveState::Discardable, Record::Created(path, identity)) => {
                    expected.insert(path, identity);
                }
                (SaveState::Discardable, Record::Journal(digest, id)) => {
                    let path = stage.join("journal.json");
                    let metadata = fs::symlink_metadata(&path)?;
                    if !metadata.is_file()
                        || metadata.len() > 64 * 1024 * 1024
                        || Identity::of(&metadata) != id
                    {
                        return Err(invalid("invalid journal file"));
                    }
                    let bytes = fs::read(&path)?;
                    if blake3::hash(&bytes).to_hex().as_str() != digest {
                        return Err(invalid("journal changed"));
                    }
                    let value: Journal = serde_json::from_slice(&bytes)?;
                    value.check_target(stage, lease.header.output.as_deref())?;
                    journal = Some(value);
                    expected.insert(PathBuf::from("journal.json"), id);
                    state = SaveState::Interrupted;
                }
                (SaveState::Interrupted, Record::Published) => state = SaveState::Published,
                (SaveState::Interrupted, Record::Restored) => state = SaveState::Restored,
                _ => return Err(invalid("invalid save receipt sequence")),
            }
        }
        let mut items = Vec::new();
        let mut bytes = 0u64;
        let mut pending = vec![PathBuf::new()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(stage.join(&dir))? {
                let relative = dir.join(entry?.file_name());
                let path = stage.join(&relative);
                let meta = fs::symlink_metadata(&path)?;
                let id = Identity::of(&meta);
                let directory = meta.is_dir();
                if !directory && !meta.is_file() {
                    return Err(invalid("unexpected link or special file"));
                }
                let owned = expected.get(&relative).or_else(|| {
                    // A successful single-file encode renames this exact inode.
                    if relative == Path::new("new-0") {
                        expected.get(Path::new("encoded"))
                    } else {
                        None
                    }
                }) == Some(&id);
                if !owned && !journal.as_ref().is_some_and(|j| j.backup(&relative, &meta)) {
                    return Err(invalid(format!(
                        "unrecognized or replaced staging item: {}",
                        relative.display()
                    )));
                }
                if directory {
                    pending.push(relative.clone());
                } else {
                    bytes = bytes.saturating_add(meta.len());
                }
                items.push(Artifact {
                    relative,
                    identity: id,
                    directory,
                });
            }
        }
        if let Some(j) = &journal {
            j.validate(stage, state)?;
        }
        Ok(Self {
            state,
            bytes,
            journal,
            items,
        })
    }
    fn remove(mut self, lease: &Lease, keep_outputs: bool) -> io::Result<()> {
        let stage = &lease.header.stage;
        // Children before parents. Preserve the journal to the end; never
        // recursively delete anything that appeared after inspection.
        self.items.sort_by_key(|item| {
            (
                item.relative == Path::new("journal.json"),
                std::cmp::Reverse(item.relative.components().count()),
            )
        });
        for item in self.items {
            if keep_outputs && item.relative.to_string_lossy().starts_with("new-") {
                continue;
            }
            let path = stage.join(&item.relative);
            let meta = fs::symlink_metadata(&path)?;
            if Identity::of(&meta) != item.identity || meta.is_dir() != item.directory {
                return Err(invalid("staging item changed before cleanup"));
            }
            if item.directory {
                fs::remove_dir(path)?;
            } else {
                fs::remove_file(path)?;
            }
        }
        Ok(())
    }
}

pub(super) struct Workspace {
    path: PathBuf,
    lease: Option<Lease>,
}
impl Workspace {
    pub(super) fn new(parent: &Path, output: Option<&Path>) -> io::Result<Self> {
        let dir = private_dir(&parent.canonicalize()?)?;
        let lease = Lease::create(dir.path(), output)?;
        Ok(Self {
            path: dir.keep(),
            lease: Some(lease),
        })
    }
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
    fn lease(&self) -> &Lease {
        self.lease.as_ref().unwrap()
    }
    pub(super) fn receipt(&self) -> PathBuf {
        self.lease().path.clone()
    }
    pub(super) fn prepare(&self) -> io::Result<()> {
        let lease = self.lease();
        let inventory = Inventory::load(lease)?;
        if inventory.state != SaveState::Discardable {
            return Err(invalid("unexpected publication state"));
        }
        inventory.remove(lease, true)
    }
    pub(super) fn journal(&self, digest: String) -> io::Result<()> {
        let meta = fs::symlink_metadata(self.path.join("journal.json"))?;
        self.lease()
            .record(Record::Journal(digest, Identity::of(&meta)))
    }
    pub(super) fn published(&self) -> io::Result<()> {
        self.lease().record(Record::Published)
    }
    pub(super) fn restored(&self) -> io::Result<()> {
        self.lease().record(Record::Restored)
    }
    #[cfg(test)]
    pub(super) fn abandon(mut self) {
        drop(self.lease.take());
    }
    pub(super) fn finish(&mut self) -> io::Result<()> {
        let Some(lease) = self.lease.take() else {
            return Ok(());
        };
        lease.check()?;
        let path = lease.path;
        drop(lease.file);
        // A cancelled future may have dropped its child handle before the
        // OS actually stopped the worker. Its independent shared lease keeps
        // an active scratch tree out of reach of this cleanup too.
        cleanup(&path, &self.path)
    }
}
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

pub(super) fn worker_lease(receipt: &Path, stage: &Path) -> io::Result<Lease> {
    Lease::acquire(receipt, stage, false)
}
