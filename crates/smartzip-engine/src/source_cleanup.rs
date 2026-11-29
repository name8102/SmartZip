//! Snapshot the real source files before a logical archive is read.
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub(crate) struct SourceSnapshot {
    pub path: PathBuf,
    metadata: std::fs::Metadata,
}
impl SourceSnapshot {
    pub fn capture(path: &Path) -> std::io::Result<Self> {
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "source is not a regular file",
            ));
        }
        Ok(Self {
            path: path.into(),
            metadata,
        })
    }
    pub fn unchanged(&self) -> bool {
        std::fs::symlink_metadata(&self.path).is_ok_and(|now| {
            let basic = now.is_file()
                && now.len() == self.metadata.len()
                && now.modified().ok() == self.metadata.modified().ok();
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                basic
                    && now.dev() == self.metadata.dev()
                    && now.ino() == self.metadata.ino()
                    && now.ctime() == self.metadata.ctime()
                    && now.ctime_nsec() == self.metadata.ctime_nsec()
            }
            #[cfg(not(unix))]
            {
                basic && now.created().ok() == self.metadata.created().ok()
            }
        })
    }
}
