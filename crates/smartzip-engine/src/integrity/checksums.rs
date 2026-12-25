use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Component, Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

const MAX_ENTRIES: usize = 100_000;
const MAX_MANIFEST: u64 = 64 * 1024 * 1024;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Algorithm {
    #[default]
    Sha256,
    Blake3,
    Crc32,
}
impl Algorithm {
    fn name(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Blake3 => "blake3",
            Self::Crc32 => "crc32",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Matched,
    Mismatch,
    Missing,
    Unreadable,
}
#[derive(Debug, Serialize)]
pub struct FileCheck {
    pub path: PathBuf,
    pub status: FileStatus,
    pub expected: String,
    pub actual: Option<String>,
}
#[derive(Debug, Serialize)]
pub struct ManifestReport {
    pub algorithm: Algorithm,
    pub files: Vec<FileCheck>,
}
impl ManifestReport {
    pub fn success(&self) -> bool {
        !self.files.is_empty() && self.files.iter().all(|f| f.status == FileStatus::Matched)
    }
    pub fn summary(&self) -> String {
        let count = |state| self.files.iter().filter(|f| f.status == state).count();
        format!(
            "{}：通过 {}，不符 {}，缺少 {}，不可读 {}",
            self.algorithm.name(),
            count(FileStatus::Matched),
            count(FileStatus::Mismatch),
            count(FileStatus::Missing),
            count(FileStatus::Unreadable)
        )
    }
}

fn invalid(detail: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail)
}
fn current(cancel: &CancellationToken) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    Ok(())
}

fn regular(file: File) -> io::Result<File> {
    if !file.metadata()?.is_file() {
        return Err(invalid("expected ordinary file"));
    }
    Ok(file)
}
fn open_regular(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    regular(options.open(path)?)
}

/// Resolve every untrusted segment relative to an already-open directory.
/// A preflight canonicalize followed by open would allow symlink substitution.
#[cfg(unix)]
pub(super) fn open_under(root: &Path, path: &Path) -> io::Result<File> {
    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::ffi::OsStrExt,
        },
    };
    let mut file = File::open(root)?;
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(invalid("unsafe relative path"));
        };
        let name = CString::new(name.as_bytes()).map_err(|_| invalid("NUL in path"))?;
        let mut flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        if parts.peek().is_some() {
            flags |= libc::O_DIRECTORY;
        }
        // SAFETY: name is NUL-terminated, the directory stays open and no
        // creation mode is requested. Each successful descriptor is owned once.
        let fd = unsafe { libc::openat(file.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new descriptor.
        file = unsafe { File::from_raw_fd(fd) };
    }
    regular(file)
}
#[cfg(not(unix))]
pub(super) fn open_under(_: &Path, _: &Path) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "safe path traversal unavailable",
    ))
}

fn digest(file: File, algo: Algorithm, cancel: &CancellationToken) -> io::Result<String> {
    digest_and_crc(file, algo, false, cancel).map(|v| v.0)
}

pub(super) fn digest_and_crc(
    mut file: File,
    algo: Algorithm,
    include_crc: bool,
    cancel: &CancellationToken,
) -> io::Result<(String, u32)> {
    let before = file.metadata()?;
    let mut sha = Sha256::new();
    let mut blake = blake3::Hasher::new();
    let mut crc = crc32fast::Hasher::new();
    let mut bytes = vec![0; 128 * 1024];
    let mut remaining = before.len();
    loop {
        current(cancel)?;
        let n = file.read(&mut bytes)?;
        if n == 0 {
            break;
        }
        remaining = remaining
            .checked_sub(n as u64)
            .ok_or_else(|| invalid("file grew during hashing"))?;
        let block = &bytes[..n];
        match algo {
            Algorithm::Sha256 => sha.update(block),
            Algorithm::Blake3 => {
                blake.update(block);
            }
            Algorithm::Crc32 => (),
        }
        if include_crc || algo == Algorithm::Crc32 {
            crc.update(block);
        }
    }
    let after = file.metadata()?;
    if remaining != 0 || after.len() != before.len() || before.modified()? != after.modified()? {
        return Err(invalid("file changed during hashing"));
    }
    let crc = crc.finalize();
    Ok((
        match algo {
            Algorithm::Sha256 => sha.finalize().iter().map(|b| format!("{b:02x}")).collect(),
            Algorithm::Blake3 => blake.finalize().to_hex().to_string(),
            Algorithm::Crc32 => format!("{crc:08x}"),
        },
        crc,
    ))
}
pub fn digest_file(
    path: &Path,
    algorithm: Algorithm,
    cancel: &CancellationToken,
) -> io::Result<String> {
    digest(open_regular(path)?, algorithm, cancel)
}

fn collect(root: &Path, cancel: &CancellationToken) -> io::Result<Vec<PathBuf>> {
    let mut files = vec![];
    let mut stack = vec![PathBuf::new()];
    let mut entries = 0;
    while let Some(base) = stack.pop() {
        for entry in fs::read_dir(root.join(&base))? {
            current(cancel)?;
            let entry = entry?;
            entries += 1;
            if entries > MAX_ENTRIES {
                return Err(invalid("too many entries for one manifest"));
            }
            let path = base.join(entry.file_name());
            let ty = entry.file_type()?;
            if ty.is_file() {
                files.push(path);
            } else if ty.is_dir() {
                stack.push(path);
            } else {
                return Err(invalid("manifest source contains a link or special file"));
            }
        }
    }
    files.sort();
    if files.is_empty() {
        return Err(invalid("no files to checksum"));
    }
    Ok(files)
}

pub fn create_manifest(
    root: &Path,
    path: &Path,
    algorithm: Algorithm,
    cancel: &CancellationToken,
) -> io::Result<usize> {
    current(cancel)?;
    if path.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "manifest already exists",
        ));
    }
    let files = collect(root, cancel)?;
    let mut temp = tempfile::NamedTempFile::new_in(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?;
    writeln!(temp, "# smartzip {}", algorithm.name())?;
    for name in &files {
        let label = name
            .to_str()
            .ok_or_else(|| invalid("manifest filenames must be UTF-8"))?;
        let sum = digest(open_under(root, name)?, algorithm, cancel)?;
        if label.contains(['\\', '\n', '\r']) {
            let escaped = label
                .replace('\\', "\\\\")
                .replace('\n', "\\n")
                .replace('\r', "\\r");
            writeln!(temp, "\\{sum}  {escaped}")?;
        } else {
            writeln!(temp, "{sum}  {label}")?;
        }
    }
    temp.as_file().sync_all()?;
    if temp.as_file().metadata()?.len() > MAX_MANIFEST {
        return Err(invalid("manifest too large"));
    }
    current(cancel)?;
    temp.persist_noclobber(path).map_err(|e| e.error)?;
    Ok(files.len())
}

fn filename(text: &str, escaped: bool) -> io::Result<PathBuf> {
    let mut name = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        name.push(if escaped && c == '\\' {
            match chars.next() {
                Some('n') => '\n',
                Some('r') => '\r',
                Some('\\') => '\\',
                _ => return Err(invalid("invalid escape")),
            }
        } else {
            c
        });
    }
    let name = name.strip_prefix("./").unwrap_or(&name);
    if name.contains('\0') || name.split('/').any(|s| matches!(s, "" | "." | "..")) {
        return Err(invalid("unsafe manifest path"));
    }
    Ok(name.into())
}

/// Verify GNU-style text/binary checksum lines. A header distinguishes BLAKE3
/// from SHA-256. Bare 64-hex lines default to SHA-256; 8-hex lines are CRC32.
pub fn verify_manifest(
    root: &Path,
    path: &Path,
    cancel: &CancellationToken,
) -> io::Result<ManifestReport> {
    current(cancel)?;
    let file = open_regular(path)?;
    if file.metadata()?.len() > MAX_MANIFEST {
        return Err(invalid("manifest too large"));
    }
    let mut reader = BufReader::new(file.take(MAX_MANIFEST + 1));
    let mut names = HashSet::new();
    let mut algorithm = None;
    let mut files = vec![];
    let mut line = String::new();
    let mut total = 0;
    loop {
        current(cancel)?;
        line.clear();
        let n = reader.by_ref().take(32769).read_line(&mut line)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if n > 32768 || total > MAX_MANIFEST {
            return Err(invalid("manifest line or file too large"));
        }
        let row = line.trim_end_matches(['\r', '\n']);
        if let Some(tag) = row.strip_prefix("# smartzip ") {
            if algorithm.is_some() {
                return Err(invalid("unexpected algorithm change"));
            }
            algorithm = Some(match tag {
                "sha256" => Algorithm::Sha256,
                "blake3" => Algorithm::Blake3,
                "crc32" => Algorithm::Crc32,
                _ => return Err(invalid("unknown checksum algorithm")),
            });
        }
        if row.is_empty() || row.starts_with('#') {
            continue;
        }
        let escaped = row.starts_with('\\');
        let (expected, rest) = row
            .strip_prefix('\\')
            .unwrap_or(row)
            .split_once(' ')
            .ok_or_else(|| invalid("missing file name"))?;
        let algo = *algorithm.get_or_insert(if expected.len() == 8 {
            Algorithm::Crc32
        } else {
            Algorithm::Sha256
        });
        let width = if algo == Algorithm::Crc32 { 8 } else { 64 };
        if expected.len() != width || !expected.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(invalid("invalid checksum"));
        }
        let label = rest
            .strip_prefix([' ', '*'])
            .ok_or_else(|| invalid("invalid checksum separator"))?;
        let relative = filename(label, escaped)?;
        if files.len() >= MAX_ENTRIES || !names.insert(relative.clone()) {
            return Err(invalid("duplicate or excessive manifest entries"));
        }
        let result = open_under(root, &relative).and_then(|f| digest(f, algo, cancel));
        let (status, actual) = match result {
            Ok(sum) if sum.eq_ignore_ascii_case(expected) => (FileStatus::Matched, Some(sum)),
            Ok(sum) => (FileStatus::Mismatch, Some(sum)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (FileStatus::Missing, None),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
            Err(_) => (FileStatus::Unreadable, None),
        };
        files.push(FileCheck {
            path: relative,
            status,
            expected: expected.into(),
            actual,
        });
    }
    if files.is_empty() {
        return Err(invalid("empty checksum manifest"));
    }
    Ok(ManifestReport {
        algorithm: algorithm.unwrap(),
        files,
    })
}
