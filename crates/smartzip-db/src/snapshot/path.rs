//! Destination admission and publication. A lone WAL without a main file is
//! not an empty destination. Never adopt, delete, or replay stale sidecars.
use super::{DbError, Result};
use std::fs::{File, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};
use tempfile::{NamedTempFile, TempDir};

const UNSAFE: &str = "database path or journal is linked or not a regular file";
const OCCUPIED: &str = "destination or a SQLite sidecar already exists; choose a new filename";
const CHANGED: &str = "database or directory changed while preparing snapshot";
const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

fn checked_path(path: &Path) -> Result<PathBuf> {
    let leaf = path.file_name().ok_or(DbError::Snapshot(UNSAFE))?;
    let absolute = std::path::absolute(path)?;
    let mut base = PathBuf::new();
    for part in absolute
        .parent()
        .ok_or(DbError::Snapshot(UNSAFE))?
        .components()
    {
        match part {
            Component::ParentDir => {
                base.pop();
            }
            Component::CurDir => {}
            _ => {
                base.push(part);
                // Standard aliases on macOS are operated by the system. Do
                // not generalize this to user-created directory symlinks.
                #[cfg(target_os = "macos")]
                if matches!(base.to_str(), Some("/tmp" | "/var")) {
                    let private = Path::new("/private").join(part);
                    if base.canonicalize()? == private {
                        base = private;
                    }
                }
                if !base.symlink_metadata()?.is_dir() {
                    return Err(DbError::Snapshot(UNSAFE));
                }
            }
        }
    }
    let name = leaf.to_string_lossy().to_ascii_lowercase();
    if SIDECARS.iter().any(|suffix| name.ends_with(suffix)) {
        return Err(DbError::Snapshot(
            "choose a main database file, not a SQLite sidecar",
        ));
    }
    Ok(base.join(leaf))
}

fn same_file(a: &Metadata, b: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        a.is_dir() == b.is_dir() && a.len() == b.len()
    }
}
fn journals(path: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    SIDECARS.into_iter().map(|suffix| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    })
}
fn existing(path: &Path) -> Result<Option<Metadata>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn regular(meta: &Metadata) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(DbError::Snapshot(UNSAFE));
        }
    }
    if !meta.is_file() {
        return Err(DbError::Snapshot(UNSAFE));
    }
    Ok(())
}

pub(super) struct Source {
    pub path: PathBuf,
    stamp: Metadata,
}
impl Source {
    pub fn new(path: &Path) -> Result<Self> {
        let path = checked_path(path)?;
        let stamp = path.symlink_metadata()?;
        let src = Self { path, stamp };
        src.check()?;
        Ok(src)
    }
    pub fn has_wal(&self) -> Result<bool> {
        let mut name = self.path.as_os_str().to_owned();
        name.push("-wal");
        Ok(existing(Path::new(&name))?.is_some_and(|m| m.len() > 0))
    }
    pub fn check(&self) -> Result<()> {
        let current = self.path.symlink_metadata()?;
        regular(&current)?;
        if !same_file(&self.stamp, &current) {
            return Err(DbError::Snapshot(CHANGED));
        }
        for file in journals(&self.path) {
            if let Some(metadata) = existing(&file)? {
                regular(&metadata)?;
            }
        }
        Ok(())
    }
}

fn vacant(path: &Path) -> Result<()> {
    for candidate in std::iter::once(path.to_owned()).chain(journals(path)) {
        if existing(&candidate)?.is_some() {
            return Err(DbError::Snapshot(OCCUPIED));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn private_permissions(meta: &Metadata) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(DbError::Snapshot(
            "cannot guarantee a private snapshot on this filesystem",
        ));
    }
    Ok(())
}

pub(super) struct Staging {
    destination: PathBuf,
    #[cfg(unix)]
    parent: File,
    #[cfg(unix)]
    folder: File,
    pub file: NamedTempFile,
    _private: TempDir,
}
impl Staging {
    pub fn new(path: &Path) -> Result<Self> {
        let destination = checked_path(path)?;
        vacant(&destination)?;
        let directory = destination.parent().ok_or(DbError::Snapshot(UNSAFE))?;
        #[cfg(unix)]
        let parent = File::open(directory)?;
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let private = builder
            .prefix(".smartzip-snapshot-")
            .tempdir_in(directory)?;
        #[cfg(unix)]
        let folder = File::open(private.path())?;
        let file = NamedTempFile::new_in(private.path())?;
        #[cfg(unix)]
        {
            private_permissions(&folder.metadata()?)?;
            private_permissions(&file.as_file().metadata()?)?;
        }
        Ok(Self {
            destination,
            #[cfg(unix)]
            parent,
            #[cfg(unix)]
            folder,
            file,
            _private: private,
        })
    }

    pub fn publish(self) -> Result<u64> {
        let metadata = self.file.as_file().metadata()?;
        regular(&metadata)?;
        if !same_file(&metadata, &self.file.path().symlink_metadata()?) {
            return Err(DbError::Snapshot(CHANGED));
        }
        self.file.as_file().sync_all()?;
        vacant(&self.destination)?;
        #[cfg(unix)]
        {
            private_permissions(&metadata)?;
            if !same_file(
                &self.parent.metadata()?,
                &self.destination.parent().unwrap().symlink_metadata()?,
            ) || !same_file(
                &self.folder.metadata()?,
                &self._private.path().symlink_metadata()?,
            ) {
                return Err(DbError::Snapshot(CHANGED));
            }
            // The final name is created in the pinned directory without a
            // check-then-replace window, even under competing backup requests.
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            rustix::fs::renameat_with(
                &self.folder,
                self.file.path().file_name().unwrap(),
                &self.parent,
                self.destination.file_name().unwrap(),
                rustix::fs::RenameFlags::NOREPLACE,
            )
            .map_err(io::Error::from)?;
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            rustix::fs::linkat(
                &self.folder,
                self.file.path().file_name().unwrap(),
                &self.parent,
                self.destination.file_name().unwrap(),
                rustix::fs::AtFlags::empty(),
            )
            .map_err(io::Error::from)?;
            // Some filesystems disallow directory fsync. At this point the
            // snapshot is already complete and visible; never roll it back.
            let _ = self.parent.sync_all();
        }
        #[cfg(not(unix))]
        self.file
            .persist_noclobber(&self.destination)
            .map_err(|e| e.error)?;
        Ok(metadata.len())
    }
}
