//! Shared filesystem name normalization and no-clobber publication.
//! Pass only validated, relative paths to Names.
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
};
use unicode_normalization::UnicodeNormalization;

/// The actual component limit is determined at the destination, not by the
/// archive format. APFS can apply both case and normalization equivalence.
pub struct Names {
    max: usize,
    fold: bool,
    normalize: bool,
    used: HashSet<String>,
    directories: HashMap<PathBuf, PathBuf>,
    next_suffix: HashMap<String, usize>,
}

impl Names {
    pub fn new(root: &Path) -> Self {
        // Preview may run before the requested destination exists. Query
        // the filesystem that will actually contain the new directory.
        #[cfg(unix)]
        let root = root.ancestors().find(|path| path.exists()).unwrap_or(root);
        #[cfg(unix)]
        let max = {
            use std::os::unix::ffi::OsStrExt;
            std::ffi::CString::new(root.as_os_str().as_bytes())
                .ok()
                .and_then(|path| {
                    usize::try_from(unsafe { libc::pathconf(path.as_ptr(), libc::_PC_NAME_MAX) })
                        .ok()
                })
                .filter(|n| *n > 0)
                .unwrap_or(255)
        };
        #[cfg(not(unix))]
        let max = 255;
        #[cfg(target_os = "macos")]
        let fold = {
            use std::os::unix::ffi::OsStrExt;
            std::ffi::CString::new(root.as_os_str().as_bytes()).ok()
                .is_none_or(|path| unsafe { libc::pathconf(path.as_ptr(), 11 /* _PC_CASE_SENSITIVE */) } != 1)
        };
        #[cfg(not(target_os = "macos"))]
        let fold = cfg!(windows);
        Self {
            max,
            fold,
            normalize: cfg!(any(target_os = "macos", windows)),
            used: HashSet::new(),
            directories: HashMap::new(),
            next_suffix: HashMap::new(),
        }
    }

    fn key(&self, path: &Path) -> String {
        let name = path.to_string_lossy();
        let mut value = if self.normalize && !name.is_ascii() {
            name.nfc().collect()
        } else {
            name.into_owned()
        };
        if self.fold {
            if value.is_ascii() {
                value.make_ascii_lowercase();
            } else {
                value = value.to_lowercase();
            }
        }
        value
    }

    pub fn lock_key(&self, path: &Path) -> PathBuf {
        if self.fold || self.normalize {
            self.key(path).into()
        } else {
            path.into()
        }
    }

    pub fn name(&self, name: &str, suffix: &str) -> String {
        if !cfg!(windows) && suffix.is_empty() && name.len() <= self.max {
            return name.to_owned();
        }
        let mut clean = name.to_owned();
        if cfg!(windows) {
            clean = clean.replace(['<', '>', ':', '"', '/', '\\', '|', '?', '*'], "_");
            clean = clean.trim_end_matches([' ', '.']).to_owned();
            if clean.is_empty() || windows_reserved(&clean) {
                clean.insert(0, '_');
            }
        }
        let path = Path::new(&clean);
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let ext = path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        if clean.len() + suffix.len() <= self.max && suffix.is_empty() && clean == name {
            return clean;
        }
        if clean.len() + suffix.len() <= self.max && clean == name {
            return format!("{stem}{suffix}{ext}");
        }
        let hash = blake3::hash(name.as_bytes()).to_hex();
        let tag = format!("~{}{suffix}", &hash[..10]);
        let ext = if ext.len() + tag.len() < self.max {
            ext.as_str()
        } else {
            ""
        };
        let end = stem.floor_char_boundary(self.max.saturating_sub(ext.len() + tag.len()));
        format!("{}{tag}{ext}", &stem[..end])
    }

    fn reserve(&mut self, parent: &Path, component: &str) -> PathBuf {
        let natural = parent.join(self.name(component, ""));
        let key = self.key(&natural);
        if self.used.insert(key.clone()) {
            return natural;
        }
        // Thousands of identical leaf names are common when flattening trees.
        // Never recheck every already reserved suffix on every collision.
        let start = self.next_suffix.get(&key).copied().unwrap_or(2);
        for number in start.. {
            let path = parent.join(self.name(component, &format!(" ({number})")));
            if self.used.insert(self.key(&path)) {
                self.next_suffix.insert(key, number + 1);
                return path;
            }
        }
        unreachable!()
    }

    pub fn directory(&mut self, path: &Path) -> PathBuf {
        if let Some(mapped) = self.directories.get(path) {
            return mapped.clone();
        }
        let mut original = PathBuf::new();
        let mut target = PathBuf::new();
        for component in path.components() {
            original.push(component.as_os_str());
            if let Some(mapped) = self.directories.get(&original) {
                target.clone_from(mapped);
            } else {
                target = self.reserve(&target, &component.as_os_str().to_string_lossy());
                self.directories.insert(original.clone(), target.clone());
            }
        }
        target
    }

    /// Resolve pre-existing file/directory collisions without following links
    /// or replacing the existing object. Mappings are reused for all children.
    pub fn directory_on_disk(&mut self, base: &Path, path: &Path) -> io::Result<()> {
        self.directory_with(path, |candidate| {
            Ok(inspect(&base.join(candidate))?.is_none_or(|m| m.is_dir()))
        })
    }

    pub fn directory_with(
        &mut self,
        path: &Path,
        mut available: impl FnMut(&Path) -> io::Result<bool>,
    ) -> io::Result<()> {
        let mut original = PathBuf::new();
        let mut target = PathBuf::new();
        for component in path.components() {
            original.push(component.as_os_str());
            if let Some(mapped) = self.directories.get(&original) {
                target.clone_from(mapped);
                continue;
            }
            let name = component.as_os_str().to_string_lossy();
            loop {
                let candidate = self.reserve(&target, &name);
                if available(&candidate)? {
                    target = candidate;
                    break;
                }
            }
            self.directories.insert(original.clone(), target.clone());
        }
        Ok(())
    }

    pub fn file(&mut self, path: &Path) -> PathBuf {
        let parent = self.directory(path.parent().unwrap_or(Path::new("")));
        self.reserve(
            &parent,
            &path.file_name().unwrap_or_default().to_string_lossy(),
        )
    }

    pub fn claim(&mut self, path: &Path) -> bool {
        self.used.insert(self.key(path))
    }

    pub fn alternate(&self, path: &Path, n: usize) -> PathBuf {
        path.with_file_name(self.name(
            &path.file_name().unwrap_or_default().to_string_lossy(),
            &format!(" ({n})"),
        ))
    }
}

fn windows_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| {
                matches!(
                    n,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
}

pub fn inspect(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(Default)]
pub struct NoReplace {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    link_only: std::sync::atomic::AtomicBool,
}

/// The overwrite grant is for the exact regular file shown to the user.
/// A missing or changed file must not turn that grant into a fresh write.
pub fn publish_verified(
    staged: &Path,
    target: &Path,
    overwrite: Option<&crate::write::Version>,
    rename: &NoReplace,
) -> io::Result<()> {
    if let Some(version) = overwrite {
        if &crate::write::Version::read(target)? != version {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "overwrite target changed",
            ));
        }
        fs::rename(staged, target)
    } else {
        rename.commit(staged, target)
    }
}

impl NoReplace {
    pub fn commit(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.link_only.load(std::sync::atomic::Ordering::Relaxed) {
            return link_no_replace(from, to);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::os::unix::ffi::OsStrExt;
            let from_c = std::ffi::CString::new(from.as_os_str().as_bytes())?;
            let to_c = std::ffi::CString::new(to.as_os_str().as_bytes())?;
            // SAFETY: both C strings remain alive for the syscall; no borrowed
            // descriptor is closed.
            #[cfg(target_os = "linux")]
            let result = unsafe {
                libc::renameat2(
                    libc::AT_FDCWD,
                    from_c.as_ptr(),
                    libc::AT_FDCWD,
                    to_c.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            };
            #[cfg(target_os = "macos")]
            let result =
                unsafe { libc::renamex_np(from_c.as_ptr(), to_c.as_ptr(), libc::RENAME_EXCL) };
            if result == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Unsupported
                || matches!(
                    error.raw_os_error(),
                    Some(libc::EINVAL | libc::EOPNOTSUPP | libc::ENOSYS)
                )
            {
                link_no_replace(from, to)?;
                self.link_only
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            } else {
                Err(error)
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (from, to);
            Err(std::io::Error::new(
                io::ErrorKind::Unsupported,
                "atomic no-replace commit requires Linux or macOS",
            ))
        }
    }
}

// A same-volume hard link is an atomic no-replace fallback on filesystems
// without renameat2; staging owns the other link until it is dropped.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn link_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)?;
    fs::remove_file(from)
}

/// Compile relative archive globs with literal path separators.
pub fn filters(patterns: &[String]) -> io::Result<globset::GlobSet> {
    let mut builder = globset::GlobSetBuilder::new();
    for pattern in patterns {
        if pattern.is_empty() || pattern.len() > 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid path pattern",
            ));
        }
        builder.add(
            globset::GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map_err(io::Error::other)?,
        );
    }
    builder.build().map_err(io::Error::other)
}
pub fn selected(path: &Path, include: &globset::GlobSet, exclude: &globset::GlobSet) -> bool {
    let mut keep = include.is_empty();
    for part in path.ancestors().take_while(|p| !p.as_os_str().is_empty()) {
        if exclude.is_match(part) {
            return false;
        }
        if include.is_match(part) {
            keep = true
        }
    }
    keep
}
