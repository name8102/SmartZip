//! Ownership evidence lives outside the destination. A save directory, even
//! one with a plausible journal and filenames, is never its own authority.
use super::*;
use std::io::{BufRead, BufReader, Write};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Identity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    birth: Option<std::time::SystemTime>,
}

impl Identity {
    pub(super) fn of(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            #[cfg(unix)]
            device: meta.dev(),
            #[cfg(unix)]
            inode: meta.ino(),
            birth: meta.created().ok(),
        }
    }
    pub(super) fn dir(path: &Path) -> io::Result<Self> {
        let m = fs::symlink_metadata(path)?;
        if !m.is_dir() {
            return Err(invalid("staging directory replaced"));
        }
        Ok(Self::of(&m))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Header {
    pub stage: PathBuf,
    pub output: Option<PathBuf>,
    directory: Identity,
    parent: Identity,
}

impl Header {
    pub(super) fn check(&self, stage: &Path) -> io::Result<()> {
        if self.stage != stage
            || !private(&fs::symlink_metadata(stage)?)
            || self.directory != Identity::dir(stage)?
            || self.parent
                != Identity::dir(stage.parent().ok_or_else(|| invalid("missing parent"))?)?
            || stage.canonicalize()? != self.stage
        {
            return Err(invalid("save directory identity changed"));
        }
        Ok(())
    }
}

// Only relative internal artifact names are recorded. Never serialize a Job,
// member list, password, input path or write options into this file.
#[derive(Serialize, Deserialize)]
pub(super) enum Record {
    SaveV1(Header),
    Created(PathBuf, Identity),
    Journal(String, Identity),
    Published,
    Restored,
}

pub(super) fn registry(create: bool) -> io::Result<PathBuf> {
    let dir = if let Some(config) = std::env::var_os("SMARTZIP_CONFIG").filter(|s| !s.is_empty()) {
        std::path::absolute(config)?
            .parent()
            .ok_or_else(|| invalid("missing config parent"))?
            .join(".smartzip-recovery")
    } else {
        #[cfg(unix)]
        if std::env::var_os("HOME").is_none_or(|h| h.is_empty())
            && std::env::var_os("XDG_DATA_HOME").is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no application data directory",
            ));
        }
        smartzip_platform::PlatformPaths::try_new()?
            .data_dir
            .join("save-recovery")
    };
    if create {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(&dir)?;
    }
    let info = fs::symlink_metadata(&dir)?;
    if !info.is_dir() || !private(&info) {
        return Err(invalid("recovery registry is not a private directory"));
    }
    dir.canonicalize()
}

#[cfg(unix)]
fn private(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.uid() == unsafe { libc::geteuid() }
        && meta.mode() & 0o077 == 0
        && (meta.is_dir() || meta.nlink() == 1)
}
#[cfg(not(unix))]
fn private(_: &fs::Metadata) -> bool {
    false
}

fn open(path: &Path, append: bool) -> io::Result<File> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || !private(&meta) {
        return Err(invalid("untrusted save receipt"));
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true).append(append);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    if Identity::of(&file.metadata()?) != Identity::of(&meta) {
        return Err(invalid("receipt changed"));
    }
    Ok(file)
}

fn append(file: &File, record: &Record) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(record)?;
    bytes.push(b'\n');
    (&*file).write_all(&bytes)
}

fn parse_header(reader: &mut impl BufRead) -> io::Result<Header> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if line.len() > 64 * 1024 || !line.ends_with('\n') {
        return Err(invalid("incomplete receipt"));
    }
    match serde_json::from_str(&line)? {
        Record::SaveV1(header) => Ok(header),
        _ => Err(invalid("invalid save receipt")),
    }
}

pub(super) fn read_header(path: &Path) -> io::Result<Header> {
    use std::io::Read;
    parse_header(&mut BufReader::new(open(path, false)?.take(65537)))
}

pub(in crate::write) struct Lease {
    pub path: PathBuf,
    pub(super) header: Header,
    pub(super) file: File,
}

impl Lease {
    pub(in crate::write) fn internal(&self, path: &Path) -> bool {
        let Some(name) = path.file_name() else {
            return false;
        };
        let registry = self
            .path
            .parent()
            .filter(|_| self.path.file_name() == self.header.stage.file_name());
        [
            Some(self.path.as_path()),
            Some(self.header.stage.as_path()),
            registry,
        ]
        .into_iter()
        .flatten()
        .any(|owned| {
            owned.file_name() == Some(name) && path.canonicalize().is_ok_and(|p| p == owned)
        })
    }

    pub(super) fn create(stage: &Path, output: Option<&Path>) -> io::Result<Self> {
        let header = Header {
            stage: stage.into(),
            output: output.map(Into::into),
            directory: Identity::dir(stage)?,
            parent: Identity::dir(stage.parent().unwrap())?,
        };
        let permanent = || -> io::Result<(File, PathBuf)> {
            let root = registry(true)?;
            let path = root.join(stage.file_name().unwrap());
            let mut opts = fs::OpenOptions::new();
            opts.create_new(true).append(true).read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            Ok((opts.open(&path)?, path))
        };
        let (file, path) = permanent().or_else(|_| -> io::Result<_> {
            // A stateless service without HOME can still write. The random
            // temporary receipt is usable only for this live operation.
            let tmp = tempfile::Builder::new()
                .prefix(".smartzip-lease-")
                .tempfile()?;
            let (_, path) = tmp.keep().map_err(|e| e.error)?;
            Ok((open(&path, true)?, path))
        })?;
        let result = (|| {
            file.try_lock_shared()?;
            append(&file, &Record::SaveV1(header.clone()))?;
            file.sync_all()?;
            publish::sync_dir(path.parent().unwrap())
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        Ok(Self { path, file, header })
    }
    pub(super) fn acquire(path: &Path, stage: &Path, exclusive: bool) -> io::Result<Self> {
        let file = open(path, true)?;
        if exclusive {
            file.try_lock()?;
        } else {
            file.try_lock_shared()?;
        }
        let header = parse_header(&mut BufReader::new(&file))?;
        header.check(stage)?;
        let lease = Self {
            path: path.to_owned(),
            file,
            header,
        };
        lease.check()?;
        Ok(lease)
    }
    pub(super) fn check(&self) -> io::Result<()> {
        self.header.check(&self.header.stage)?;
        let meta = fs::symlink_metadata(&self.path)?;
        if !meta.is_file()
            || !private(&meta)
            || Identity::of(&meta) != Identity::of(&self.file.metadata()?)
        {
            return Err(invalid("save receipt replaced"));
        }
        Ok(())
    }
    pub(super) fn record(&self, record: Record) -> io::Result<()> {
        self.check()?;
        append(&self.file, &record)?;
        self.file.sync_all()
    }
    pub(super) fn records(&self) -> io::Result<impl Iterator<Item = io::Result<Record>>> {
        let mut reader = BufReader::new(open(&self.path, false)?);
        parse_header(&mut reader)?;
        Ok(reader
            .split(b'\n')
            .map(|line| Ok(serde_json::from_slice(&line?)?)))
    }
    pub(in crate::write) fn create_file(&self, path: &Path) -> io::Result<File> {
        let file = File::create_new(path)?;
        self.created(path, &file.metadata()?)?;
        Ok(file)
    }
    pub(in crate::write) fn create_dir(&self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)?;
        self.created(path, &fs::symlink_metadata(path)?)
    }
    fn created(&self, path: &Path, meta: &fs::Metadata) -> io::Result<()> {
        let relative = path
            .strip_prefix(&self.header.stage)
            .map_err(|_| invalid("invalid scratch path"))?;
        append(
            &self.file,
            &Record::Created(relative.to_owned(), Identity::of(meta)),
        )
    }
}
