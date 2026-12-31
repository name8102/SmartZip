//! One monotone ledger across lanes, layers and password/backend retries.
//! Removing private output frees disk space, not work already admitted.
use smartzip_core::{OutputBudget, Result, SmartZipError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub use smartzip_config::ExtractionLimits;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Usage {
    pub files: u64,
    pub bytes: u64,
    pub nested_candidates: usize,
    #[serde(default)]
    pub scan_read_bytes: u64,
}

impl Usage {
    fn plus(self, files: u64, bytes: u64, limits: &ExtractionLimits) -> Result<Self> {
        let files = self
            .files
            .checked_add(files)
            .ok_or_else(|| exceeded("entry count overflow"))?;
        let bytes = self
            .bytes
            .checked_add(bytes)
            .ok_or_else(|| exceeded("output size overflow"))?;
        if limits.max_files != 0 && files > limits.max_files {
            return Err(exceeded(format!(
                "output entry limit {} exceeded",
                limits.max_files
            )));
        }
        if limits.max_output_bytes != 0 && bytes > limits.max_output_bytes {
            return Err(exceeded(format!(
                "output byte limit {} exceeded",
                limits.max_output_bytes
            )));
        }
        Ok(Self {
            files,
            bytes,
            ..self
        })
    }
}

#[derive(Debug, Default)]
pub(crate) struct TaskBudget {
    state: Mutex<Usage>,
}

pub(crate) fn metered(limits: &ExtractionLimits) -> bool {
    limits.max_files != 0 || limits.max_output_bytes != 0 || limits.min_free_bytes != 0
}

impl TaskBudget {
    pub(crate) fn usage(&self, limits: &ExtractionLimits) -> Option<Usage> {
        metered(limits).then(|| *self.state.lock().unwrap())
    }

    pub(crate) fn output_budget(
        self: &Arc<Self>,
        limits: &ExtractionLimits,
        path: &Path,
    ) -> Option<Arc<dyn OutputBudget>> {
        // No metering means native workers can publish verified members
        // directly, without routing every byte through the parent process.
        if !metered(limits) {
            return None;
        }
        Some(Arc::new(AttemptOutputBudget {
            budget: self.clone(),
            limits: limits.clone(),
            path: path.to_path_buf(),
        }))
    }

    pub(crate) fn create_directory(
        &self,
        path: &Path,
        limits: &ExtractionLimits,
    ) -> std::io::Result<()> {
        if !metered(limits) {
            return std::fs::create_dir(path);
        }
        if crate::member_output::inspect(path)?.is_some() {
            return Err(std::io::ErrorKind::AlreadyExists.into());
        }
        self.create_link(limits, path.parent().unwrap_or(path), || {
            std::fs::create_dir(path)
        })
    }

    pub(crate) fn create_link(
        &self,
        limits: &ExtractionLimits,
        parent: &Path,
        create: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        if !metered(limits) {
            return create();
        }
        check_free_space(parent, limits).map_err(std::io::Error::other)?;
        let mut state = self.state.lock().unwrap();
        let next = state.plus(1, 0, limits).map_err(std::io::Error::other)?;
        create()?;
        *state = next;
        Ok(())
    }

    pub(crate) fn reserve_nested(&self, limit: usize) -> bool {
        let mut state = self.state.lock().unwrap();
        if limit != 0 && state.nested_candidates >= limit {
            return false;
        }
        state.nested_candidates += 1;
        true
    }
}

struct AttemptOutputBudget {
    budget: Arc<TaskBudget>,
    limits: ExtractionLimits,
    path: PathBuf,
}

impl OutputBudget for AttemptOutputBudget {
    fn reserve(&self, files: u64, bytes: u64) -> Result<()> {
        check_free_space(&self.path, &self.limits)?;
        let mut state = self.budget.state.lock().unwrap();
        *state = state.plus(files, bytes, &self.limits)?;
        Ok(())
    }
}

pub(crate) fn scan_error(error: std::io::Error) -> SmartZipError {
    if error
        .get_ref()
        .is_some_and(|e| e.is::<smartzip_sdk::scan::Exhausted>())
    {
        exceeded("scan read limit exceeded")
    } else {
        SmartZipError::io(None, error)
    }
}

pub(crate) fn exceeded(detail: impl Into<String>) -> SmartZipError {
    SmartZipError::ResourceLimit {
        detail: detail.into(),
    }
}

fn check_free_space(path: &Path, limits: &ExtractionLimits) -> Result<()> {
    if limits.min_free_bytes == 0 {
        return Ok(());
    }
    if free_bytes(path)? < limits.min_free_bytes {
        return Err(exceeded(format!(
            "free disk space fell below {} bytes",
            limits.min_free_bytes
        )));
    }
    Ok(())
}

fn free_bytes(path: &Path) -> Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|e| SmartZipError::io(Some(path.into()), std::io::Error::other(e)))?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: path is a live terminated string and stat is writable.
        if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
            return Err(SmartZipError::io(None, std::io::Error::last_os_error()));
        }
        // SAFETY: successful statvfs initialized the structure.
        let stat = unsafe { stat.assume_init() };
        Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(exceeded(
            "disk budget monitoring is unsupported on this platform",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discarded_attempts_do_not_refund_work_or_double_charge_publication() {
        let ledger = Arc::new(TaskBudget::default());
        let mut limits = ExtractionLimits::default();
        let path = Path::new(".");
        assert!(ledger.output_budget(&limits, path).is_none());
        assert!(ledger.usage(&limits).is_none());
        limits.max_files = 3;
        limits.max_output_bytes = 100;
        ledger
            .output_budget(&limits, path)
            .unwrap()
            .reserve(1, 80)
            .unwrap();
        let next = ledger.output_budget(&limits, path).unwrap();
        assert!(next.reserve(1, 21).is_err());
        assert!(ledger
            .create_link(&limits, path, || Err(
                std::io::ErrorKind::AlreadyExists.into()
            ))
            .is_err());
        ledger.create_link(&limits, path, || Ok(())).unwrap();
        next.reserve(1, 20).unwrap();
        assert_eq!(
            ledger.usage(&limits),
            Some(Usage {
                files: 3,
                bytes: 100,
                nested_candidates: 0,
                scan_read_bytes: 0
            })
        );
        assert!(next.reserve(1, 0).is_err());
        assert!(next.reserve(0, u64::MAX).is_err());
    }
}
