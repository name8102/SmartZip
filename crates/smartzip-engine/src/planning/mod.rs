//! Path planning is read-only. Only an explicit ExactPreview stages decoded bytes.
//! A plan is a preview, not authority to replace a newer file.
mod decisions;
mod exact;
pub use exact::ExactPreview;
mod selection;
mod session;
use crate::layout::{OutputLayoutPolicy, SingleRootNamePolicy};
use serde::{Deserialize, Serialize};
use smartzip_config::{Conflict, Incremental};
use smartzip_core::{Result, SmartZipError};
use std::{
    collections::{BTreeMap, HashSet},
    io,
    path::{Path, PathBuf},
};

/// Where the logical tree belongs; independent of the layout inside the tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DestinationIntent {
    /// Allocate a logical root under the supplied directory.
    #[default]
    Parent,
    /// The supplied directory replaces the root chosen by the layout.
    Exact,
    /// Place unwrapped member paths directly in the supplied directory.
    Merge,
    /// Allocate roots next to their respective sources.
    Beside,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanOptions {
    pub indices: Vec<u32>,
    /// Exclude an individual catalog entry even when an ancestor is included.
    #[serde(skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub omit_indices: std::collections::BTreeSet<u32>,
    pub directories: Vec<PathBuf>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub relative_to: Option<PathBuf>,
    pub flatten: bool,
    pub destination: DestinationIntent,
    pub name: Option<String>,
    pub renames: BTreeMap<u32, PathBuf>,
    pub layout: Option<OutputLayoutPolicy>,
    pub naming: Option<SingleRootNamePolicy>,
    pub conflict: Option<Conflict>,
    pub incremental: Option<Incremental>,
    pub batch_root: Option<PathBuf>,
    pub clean_system: bool,
    pub clean_empty: bool,
    pub clean_patterns: Vec<String>,
    pub independent: bool,
}

impl PlanOptions {
    pub fn from_config(config: &smartzip_config::SmartZipConfig) -> Self {
        let output = &config.extraction.output;
        let cleanup = &config.extraction.cleanup;
        Self {
            layout: Some(match output.layout {
                smartzip_config::Layout::Conservative => OutputLayoutPolicy::Conservative,
                smartzip_config::Layout::Smart => OutputLayoutPolicy::Smart,
                smartzip_config::Layout::Raw => OutputLayoutPolicy::Raw,
                smartzip_config::Layout::FlatSingle => OutputLayoutPolicy::FlatSingle,
            }),
            naming: Some(match output.single_root_name {
                smartzip_config::SingleRootName::Archive => SingleRootNamePolicy::PreferArchiveName,
                smartzip_config::SingleRootName::Inner => SingleRootNamePolicy::PreferInnerName,
                smartzip_config::SingleRootName::Auto => SingleRootNamePolicy::Auto,
                smartzip_config::SingleRootName::PreserveBoth => SingleRootNamePolicy::PreserveBoth,
            }),
            conflict: Some(output.on_conflict),
            independent: output.independent,
            incremental: Some(output.incremental),
            clean_system: cleanup.system_files,
            clean_empty: cleanup.empty_directories,
            clean_patterns: cleanup.patterns.clone(),
            ..Self::default()
        }
    }

    pub(crate) fn validate_destination(&self, roots: usize) -> Result<()> {
        use DestinationIntent::*;
        if self.name.is_some() && (self.flatten || matches!(self.destination, Exact | Merge)) {
            return Err(invalid(
                "a named root conflicts with flatten, exact or merge",
            ));
        }
        if self.batch_root.is_some() && matches!(self.destination, Exact | Beside) {
            return Err(invalid("a relative batch root requires a shared parent"));
        }
        if roots > 1 && (self.name.is_some() || self.destination == Exact) {
            return Err(invalid("a named or exact destination requires one root"));
        }
        Ok(())
    }

    pub(crate) fn base_for(&self, source: &Path, base: &Path) -> Result<PathBuf> {
        if self.destination == DestinationIntent::Beside {
            destination(
                source
                    .parent()
                    .ok_or_else(|| invalid("missing source parent"))?,
            )
        } else {
            Ok(base.to_owned())
        }
    }

    pub(crate) fn indexed(&self) -> bool {
        !self.indices.is_empty() || !self.omit_indices.is_empty() || !self.renames.is_empty()
    }

    pub(crate) fn selective(&self) -> bool {
        !self.indices.is_empty()
            || !self.omit_indices.is_empty()
            || !self.directories.is_empty()
            || !self.include.is_empty()
            || !self.exclude.is_empty()
            || self.relative_to.is_some()
    }

    pub(crate) fn filters_content(&self) -> bool {
        self.selective() || self.clean_system || self.clean_empty || !self.clean_patterns.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanAction {
    Write,
    Directory,
    Reuse,
    SkipSize,
    Skip,
    Overwrite,
    Ask,
    Reject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathConflict {
    Disk,
    Archive,
    Batch,
    Normalized,
    Protected,
    Unsafe,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedPath {
    pub index: u32,
    pub source: PathBuf,
    pub target: Option<PathBuf>,
    pub is_dir: bool,
    pub nested_pending: bool,
    pub action: PlanAction,
    pub conflicts: Vec<PathConflict>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ExtractionPlan {
    pub archive: PathBuf,
    pub output: PathBuf,
    pub paths: Vec<PlannedPath>,
    pub options: PlanOptions,
    #[serde(skip)]
    pub(crate) base: PathBuf,
    catalog_id: Option<String>,
    #[serde(skip)]
    session_decisions: Vec<(PlanAction, Option<PathBuf>)>,
    #[serde(skip)]
    pub(crate) overwrite_versions: BTreeMap<u32, smartzip_archive::write::Version>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct PlanReport {
    pub written: Vec<PathBuf>,
    pub reused: Vec<PathBuf>,
    pub skipped: Vec<u32>,
    pub failures: BTreeMap<u32, PlanFailure>,
    pub structural_error: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct PlanFailure {
    pub category: &'static str,
    pub message: String,
}
impl PlanFailure {
    fn new(category: &'static str, message: impl Into<String>) -> Self {
        Self {
            category,
            message: message.into(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Reservations {
    files: HashSet<PathBuf>,
    directories: HashSet<PathBuf>,
    prefixes: HashSet<PathBuf>,
}
#[derive(Default, Copy, Clone, PartialEq, Eq)]
pub(crate) enum Placement {
    #[default]
    Root,
    SingleChild,
    BoundChild,
    SeparateChild,
}

fn invalid(message: impl Into<String>) -> SmartZipError {
    SmartZipError::io(
        None,
        io::Error::new(io::ErrorKind::InvalidInput, message.into()),
    )
}
fn at(path: &Path, error: io::Error) -> SmartZipError {
    SmartZipError::io(Some(path.to_owned()), error)
}

pub(crate) fn destination(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path).map_err(|e| at(path, e))?;

    // Check limits on the closest existing ancestor without creating it.
    for ancestor in absolute.ancestors() {
        match std::fs::canonicalize(ancestor) {
            Ok(existing) => {
                if !existing.is_dir() {
                    return Err(invalid("destination parent is not a directory"));
                }
                let suffix = absolute.strip_prefix(ancestor).unwrap();
                if suffix
                    .components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_)))
                {
                    return Err(invalid("unresolved .. in destination path"));
                }
                return Ok(existing.join(suffix));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(ancestor).is_ok() {
                    return Err(invalid("dangling destination symlink"));
                }
            }
            Err(e) => return Err(at(ancestor, e)),
        }
    }
    Err(invalid("destination has no accessible parent"))
}

pub(crate) use decisions::Planner;
pub(crate) use selection::system;

use crate::{ExtractWorkflowRequest, ExtractionCandidate, SmartZipEngine};
impl SmartZipEngine {
    pub(crate) fn options_for(
        &self,
        request: &ExtractWorkflowRequest,
        candidate: &ExtractionCandidate,
    ) -> PlanOptions {
        let mut options = self.plan_options.clone();
        options.layout.get_or_insert(request.layout_policy);
        options
            .naming
            .get_or_insert(request.single_root_name_policy);
        if let Some(policy) = &self.run_policy {
            let c = &policy.values().extraction;
            options.conflict.get_or_insert(c.output.on_conflict);
            options.incremental.get_or_insert(c.output.incremental);
            options.independent |= c.output.independent;
            options.clean_empty |= c.cleanup.empty_directories;
            options.clean_system |= c.cleanup.system_files;
            if options.clean_patterns.is_empty() {
                options.clean_patterns = c.cleanup.patterns.clone();
            }
        }
        if candidate.depth > 0 {
            options.batch_root = None;
            options.name = None;
            options.renames.clear();
            options.indices.clear();
            options.omit_indices.clear();
            options.directories.clear();
            options.include.clear();
            options.exclude.clear();
            options.relative_to = None;
            options.destination = DestinationIntent::Parent;
            options.flatten = false;
        }
        options
    }
}

impl SmartZipEngine {
    /// Plan each root without creating the output tree or recording history.
    /// Entries below a potential nested archive are unknown until it is decoded.
    pub async fn plan_extraction(
        &self,
        backend: &dyn smartzip_archive::ArchiveExecutor,
        passwords: &smartzip_passwords::PasswordService<'_>,
        request: ExtractWorkflowRequest,
        interaction: crate::ExtractInteraction<'_>,
        listener: Option<crate::TaskEventListener>,
    ) -> Result<Vec<ExtractionPlan>> {
        let request = if let Some(policy) = &self.run_policy {
            policy
                .resolve_request(request)
                .map_err(|e| SmartZipError::io(None, e))?
        } else {
            request
        };
        if request.inputs.is_empty() {
            return Err(invalid("no input archives"));
        }
        if (self.payload.is_some() || self.catalog_id.is_some() || self.plan_options.indexed())
            && request.inputs.len() != 1
        {
            return Err(invalid("index selection and renames require one input"));
        }
        let base = if self.plan_options.destination == DestinationIntent::Beside {
            PathBuf::new()
        } else {
            destination(&request.output_dir)?
        };
        let mut protected = HashSet::new();
        let paths = if let Some(explicit) = &self.explicit_volumes {
            explicit.validate_root(&request.inputs)?;
            protected.extend(explicit.paths());
            request.inputs.clone()
        } else {
            let discover = self
                .run_policy
                .as_ref()
                .is_none_or(|policy| policy.discover_roots());
            let mut seen = HashSet::new();
            let inputs = request
                .inputs
                .iter()
                .filter(|path| seen.insert(path.canonicalize().unwrap_or_else(|_| (*path).clone())))
                .cloned()
                .collect::<Vec<_>>();
            let groups = crate::root_inputs::group_root_inputs(&inputs, discover);
            let mut paths = Vec::new();
            for group in groups {
                for p in group.members {
                    protected.insert(p.canonicalize().unwrap_or(p));
                }
                paths.extend(group.inputs);
            }
            paths
        };
        self.plan_options.validate_destination(paths.len())?;
        let mut plans = Vec::new();
        let mut reserved = Reservations::default();
        for path in paths {
            if self.cancellation.is_cancelled() {
                return Err(SmartZipError::Cancelled);
            }
            let result = self
                .list_archive_with_listener_interactive(
                    backend,
                    passwords,
                    crate::ListArchiveRequest {
                        path: path.clone(),
                        scanner: request.scanner.clone(),
                        encoding_mode: request.encoding_mode.clone(),
                        password_candidates: request.password_candidates.clone(),
                    },
                    interaction.password,
                    interaction.encoding,
                    listener.clone(),
                    None,
                )
                .await?;
            if self
                .catalog_id
                .as_ref()
                .is_some_and(|id| result.catalog_id.as_ref() != Some(id))
            {
                return Err(SmartZipError::StaleCatalog);
            }
            let listing = smartzip_archive::ArchiveListing {
                format: result.detected_format,
                physical: result.physical,
                header_password_verified: result.used_password,
                entries: result.entries,
            };
            let candidate = ExtractionCandidate::root(path.clone());
            let options = self.options_for(&request, &candidate);
            let base = options.base_for(&path, &base)?;
            let planner = Planner::new(
                &listing,
                &path,
                &candidate.relative_path,
                &base,
                options,
                Placement::Root,
            )?;
            let mut plan = planner.calculate(&reserved, &protected, &BTreeMap::new(), false)?;
            plan.catalog_id = result.catalog_id;
            if request.recursion_limit == Some(0) {
                for row in &mut plan.paths {
                    row.nested_pending = false;
                }
            }
            reserved.record(&plan);
            plans.push(plan);
        }
        Ok(plans)
    }
}
