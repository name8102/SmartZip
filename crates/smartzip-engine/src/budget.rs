//! Task-wide output reservations for private attempts and published members.
use smartzip_core::{OutputBudget, Result, SmartZipError};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub use smartzip_config::ExtractionLimits;
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Usage {
    pub files: u64,
    pub bytes: u64,
}

#[derive(Debug, Default)]
struct TaskBudgetState {
    committed: Usage,
    in_flight: HashMap<u64, Usage>,
    next_attempt: u64,
    nested_candidates: usize,
}

#[derive(Debug, Default)]
pub(crate) struct TaskBudget {
    state: Mutex<TaskBudgetState>,
}

impl TaskBudget {
    pub(crate) fn reserve_attempt(self: &Arc<Self>) -> TaskBudgetReservation {
        let mut state = self.state.lock().unwrap();
        let id = state.next_attempt;
        state.next_attempt += 1;
        state.in_flight.insert(id, Usage::default());
        TaskBudgetReservation {
            budget: self.clone(),
            id,
            committed: false,
        }
    }

    pub(crate) fn create_directory(
        &self,
        path: &Path,
        limits: &ExtractionLimits,
    ) -> std::io::Result<()> {
        if limits.max_files == 0 && limits.min_free_bytes == 0 {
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
        if limits.max_files == 0 && limits.min_free_bytes == 0 {
            return create();
        }
        check_free_space(parent, limits).map_err(std::io::Error::other)?;
        let mut state = self.state.lock().unwrap();
        check_total(&state, u64::MAX, Usage { files: 1, bytes: 0 }, limits)
            .map_err(std::io::Error::other)?;
        create()?;
        state.committed.files += 1;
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

pub(crate) struct TaskBudgetReservation {
    budget: Arc<TaskBudget>,
    id: u64,
    committed: bool,
}

impl TaskBudgetReservation {
    pub(crate) fn output_budget(
        &self,
        limits: &ExtractionLimits,
        path: &Path,
    ) -> Arc<dyn OutputBudget> {
        Arc::new(AttemptOutputBudget {
            budget: self.budget.clone(),
            id: self.id,
            limits: limits.clone(),
            path: path.to_path_buf(),
        })
    }

    pub(crate) fn commit(&mut self, usage: Usage) {
        let mut state = self.budget.state.lock().unwrap();
        state.in_flight.remove(&self.id);
        state.committed.files = state.committed.files.saturating_add(usage.files);
        state.committed.bytes = state.committed.bytes.saturating_add(usage.bytes);
        self.committed = true;
    }
}

struct AttemptOutputBudget {
    budget: Arc<TaskBudget>,
    id: u64,
    limits: ExtractionLimits,
    path: PathBuf,
}

impl OutputBudget for AttemptOutputBudget {
    fn reserve(&self, files: u64, bytes: u64) -> Result<()> {
        check_free_space(&self.path, &self.limits)?;
        let mut state = self.budget.state.lock().unwrap();
        let usage = state
            .in_flight
            .get(&self.id)
            .copied()
            .ok_or_else(|| SmartZipError::Cancelled)?;
        let usage = Usage {
            files: usage.files.saturating_add(files),
            bytes: usage.bytes.saturating_add(bytes),
        };
        check_total(&state, self.id, usage, &self.limits)?;
        state.in_flight.insert(self.id, usage);
        Ok(())
    }

    fn reset_attempt_usage(&self) -> Result<()> {
        let mut state = self.budget.state.lock().unwrap();
        let usage = state
            .in_flight
            .get_mut(&self.id)
            .ok_or(SmartZipError::Cancelled)?;
        *usage = Usage::default();
        Ok(())
    }

    fn requires_admission(&self) -> bool {
        self.limits.max_files != 0
            || self.limits.max_output_bytes != 0
            || self.limits.min_free_bytes != 0
    }
}

fn check_total(
    state: &TaskBudgetState,
    id: u64,
    usage: Usage,
    limits: &ExtractionLimits,
) -> Result<()> {
    let other = state
        .in_flight
        .iter()
        .filter(|(other_id, _)| **other_id != id)
        .fold(state.committed, |total, (_, usage)| Usage {
            files: total.files.saturating_add(usage.files),
            bytes: total.bytes.saturating_add(usage.bytes),
        });
    if limits.max_files != 0 && other.files.saturating_add(usage.files) > limits.max_files {
        return Err(exceeded(format!(
            "output entry limit {} exceeded",
            limits.max_files
        )));
    }
    if limits.max_output_bytes != 0
        && other.bytes.saturating_add(usage.bytes) > limits.max_output_bytes
    {
        return Err(exceeded(format!(
            "output byte limit {} exceeded",
            limits.max_output_bytes
        )));
    }
    Ok(())
}

impl Drop for TaskBudgetReservation {
    fn drop(&mut self) {
        if !self.committed {
            self.budget.state.lock().unwrap().in_flight.remove(&self.id);
        }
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
