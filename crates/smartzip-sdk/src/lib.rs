//! Installed SmartZip service: wire types by default, supervised clients
//! with the client and stream features. No decoder or database is linked.
//! Never log the request. A report is not a commit without a successful exit.
#[cfg(all(feature = "client", unix))]
pub mod client;
pub mod probe;
pub mod scan;
pub mod schedule;
mod selection;
pub mod session;
pub use selection::CatalogSelection;
#[cfg(all(feature = "stream", unix))]
pub mod stream;
use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf};

/// Service requests and session opens must agree on metering and scan semantics.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Protocol {
    #[serde(rename = "v3")]
    V3,
}

pub const MAX_REQUEST: u64 = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Groups,
    List,
    Detect,
    Test,
    Extract,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub protocol: Protocol,
    /// Opaque discovery result for one authorized source version. Never an offset.
    pub payload: Option<String>,
    pub catalog_id: Option<String>,
    pub op: Operation,
    pub inputs: Vec<PathBuf>,
    pub output: Option<PathBuf>,
    pub password: Option<String>,
    #[serde(default)]
    pub temporary: bool,
    pub members: Option<Vec<u32>>,
    #[serde(default)]
    pub rules: Rules,
    #[serde(default)]
    pub inputs_mode: InputMode,
    /// Stream extraction events followed by a single result record.
    #[serde(default)]
    pub events: bool,
}

/// Controls hidden-payload discovery, not ordinary archive decoding.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanScope {
    Off,
    #[default]
    Auto,
    Deep,
}

/// Non-interactive extraction only. Detect reports choices; a bound
/// payload/catalog already is a choice, and cannot specify another action.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HitAction {
    #[default]
    All,
    Largest,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rules {
    pub destination: Option<String>,
    pub root_scan: Option<ScanScope>,
    pub nested_scan: Option<ScanScope>,
    pub root_action: Option<HitAction>,
    pub nested_action: Option<HitAction>,
    pub require_name_decision: bool,
    /// Return same-layer volume groups by written-member position.
    pub group_outputs: bool,
    /// Charge each opened root to the host traversal's nested budget.
    pub nested_layer: bool,
    pub recursive: bool,
    pub max_depth: Option<usize>,
    pub keep_extensions: Vec<String>,
    pub layout: Option<String>,
    pub encoding: Option<String>,
    pub max_files: Option<u64>,
    pub max_output_bytes: Option<u64>,
    pub max_scan_read_bytes: Option<u64>,
    pub min_free_bytes: Option<u64>,
    pub max_nested_candidates: Option<usize>,
    pub keep_nested: Option<bool>,
    pub reject_links: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Default, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum InputMode {
    /// One ordered set. No volume discovery beyond the caller's grant.
    #[default]
    Authorized,
    /// Group and process only the selected roots, without reading siblings.
    Selection,
    /// Local callers may explicitly allow discovery in the input directory.
    Discover,
}

impl Request {
    pub fn selected(op: Operation, inputs: Vec<PathBuf>) -> Self {
        Self {
            protocol: Protocol::V3,
            payload: None,
            catalog_id: None,
            op,
            inputs,
            inputs_mode: InputMode::Authorized,
            events: false,
            output: None,
            password: None,
            temporary: false,
            members: None,
            rules: Rules::default(),
        }
    }

    /// Apply the same operation constraints in the service and in independent hosts.
    pub fn validate(&self) -> io::Result<()> {
        use Operation::*;
        let extract = self.op == Extract;
        let invalid = |reason| io::Error::new(io::ErrorKind::InvalidInput, reason);
        if self.inputs.is_empty()
            || self.inputs.iter().any(|p| !p.is_absolute())
            || (self.inputs_mode != InputMode::Authorized
                && matches!(self.op, List | Detect)
                && self.inputs.len() != 1)
            || (self.op == Groups && self.inputs_mode != InputMode::Authorized)
            || (self.events && !extract)
            || self.output.is_some() != extract
            || self.output.as_ref().is_some_and(|p| !p.is_absolute())
            || self.members.as_ref().is_some_and(|m| {
                self.catalog_id.is_none()
                    || m.is_empty()
                    || !extract
                    || (self.inputs_mode != InputMode::Authorized && self.inputs.len() != 1)
            })
            || self.payload.as_ref().is_some_and(|id| {
                !matches!(self.op, List | Extract)
                    || self.inputs.len() != 1
                    || id.is_empty()
                    || self.rules.root_scan == Some(ScanScope::Off)
            })
            || self.catalog_id.as_ref().is_some_and(|id| {
                !extract
                    || id.is_empty()
                    || (self.inputs_mode != InputMode::Authorized && self.inputs.len() != 1)
            })
            || (self.rules.group_outputs && (!extract || self.rules.recursive))
        {
            return Err(invalid(
                "invalid service inputs, member selection or output",
            ));
        }
        if [self.payload.as_deref(), self.catalog_id.as_deref()]
            .into_iter()
            .flatten()
            .any(|id| id.len() != 64 || !id.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            return Err(invalid("invalid catalog or payload identifier"));
        }
        if self.password.as_ref().is_some_and(|p| {
            matches!(self.op, Detect | Groups)
                || p.is_empty()
                || p.len() > 2048
                || p.contains(['\n', '\r', '\0'])
        }) {
            return Err(invalid("invalid service credential"));
        }
        let r = &self.rules;
        if (r.root_action.is_some()
            && (!extract
                || r.root_scan == Some(ScanScope::Off)
                || self.payload.is_some()
                || self.catalog_id.is_some()))
            || (r.nested_action.is_some() && r.nested_scan == Some(ScanScope::Off))
            || (!r.recursive && (r.nested_scan.is_some() || r.nested_action.is_some()))
            || (self.op == Groups && r.root_scan.is_some())
        {
            return Err(invalid("conflicting scan scope, selection or hit action"));
        }
        if r.max_scan_read_bytes.is_some() && !matches!(self.op, Detect | List | Extract) {
            return Err(invalid("scan budget requires detect, list or extract"));
        }
        if r.nested_layer
            && (!extract
                || r.recursive
                || self.inputs_mode != InputMode::Authorized
                || r.max_nested_candidates.unwrap_or(0) == 0
                || r.max_files.unwrap_or(0) == 0)
        {
            return Err(invalid(
                "nested layers require a metered, authorized single-layer extraction",
            ));
        }
        if !extract
            && (r.destination.is_some()
                || r.recursive
                || r.max_depth.is_some()
                || !r.keep_extensions.is_empty()
                || r.layout.is_some()
                || r.nested_scan.is_some()
                || r.keep_nested.is_some()
                || r.reject_links.is_some())
        {
            return Err(invalid("extraction rules require extract"));
        }
        Ok(())
    }

    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let bytes =
            serde_json::to_vec(self).map_err(|_| io::Error::other("invalid SmartZip request"))?;
        if bytes.len() as u64 > MAX_REQUEST {
            return Err(io::Error::other("SmartZip request too large"));
        }
        Ok(bytes)
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Group {
    pub inputs: Vec<PathBuf>,
    pub category: Option<String>,
}

/// Positions in the ordered concatenation of written manifests, not
/// archive entry indices (which can repeat across embedded payloads).
#[derive(Serialize, Deserialize)]
pub struct OutputGroup {
    pub members: Vec<usize>,
    pub category: Option<String>,
}

/// Metered writes across attempts, not just the final published tree.
#[derive(Deserialize, Clone, Copy, Debug, Default)]
pub struct Usage {
    pub files: u64,
    pub bytes: u64,
    pub nested_candidates: usize,
    pub scan_read_bytes: u64,
}

/// Completed hidden-signature search. None when skipped (e.g. a volume set).
/// Extent is an authorized prefix, not bytes physically read or a guarantee
/// that all possible archive formats are recognized.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanCoverage {
    pub input_bytes: u64,
    pub extent_bytes: u64,
    pub read_bytes: u64,
    pub finding_limit_reached: bool,
}

#[derive(Deserialize)]
pub struct TestFile {
    pub missing_volumes: Vec<PathBuf>,
    pub password_status: String,
}

#[derive(Deserialize)]
pub struct Report {
    pub exit_code: Option<i32>,
    pub encoding: Option<String>,
    pub encrypted: Option<bool>,
    #[serde(default)]
    pub files: Vec<TestFile>,
    pub scan_coverage: Option<ScanCoverage>,
    pub usage: Option<Usage>,
    pub output_groups: Option<Vec<OutputGroup>>,
    #[serde(default)]
    pub payloads: Vec<Payload>,
    pub payload: Option<String>,
    pub catalog_id: Option<String>,
    #[serde(default)]
    pub entries: Vec<CatalogEntry>,
    pub status: String,
    pub category: Option<String>,
    pub task_id: Option<String>,
    pub failed_count: Option<usize>,
    pub detected_format: Option<serde_json::Value>,
    #[serde(default)]
    pub groups: Vec<Group>,
    #[serde(default)]
    pub archive_results: Vec<Archive>,
}

#[derive(Deserialize, Debug)]
pub struct CatalogEntry {
    pub path: PathBuf,
    pub is_dir: bool,
    pub compressed_size: Option<u64>,
    pub uncompressed_size: Option<u64>,
    pub native: NativeEntry,
}

#[derive(Deserialize, Debug)]
pub struct NativeEntry {
    pub reference: MemberRef,
    pub kind: String,
    pub encrypted: Option<bool>,
    pub crc: Option<u32>,
}

#[derive(Deserialize, Debug)]
pub struct MemberRef {
    pub catalog_id: String,
    pub index: u32,
}

#[derive(Deserialize)]
pub struct Archive {
    pub payload: Option<String>,
    pub catalog_id: Option<String>,
    pub candidate: Candidate,
    #[serde(default)]
    pub volumes: Vec<PathBuf>,
    pub status: String,
    pub output: Option<PathBuf>,
    pub written: usize,
    pub manifest: Option<Vec<Member>>,
    pub error_category: Option<String>,
    pub backend_error: Option<Issue>,
    #[serde(default)]
    pub member_failures: Vec<Issue>,
}

#[derive(Deserialize)]
pub struct Candidate {
    pub detected_format: Option<serde_json::Value>,
    pub path: PathBuf,
    pub depth: usize,
    pub source: Option<String>,
    pub embedded_offset: Option<u64>,
    pub embedded_size: Option<u64>,
}

#[derive(Deserialize)]
pub struct Member {
    pub deliver: bool,
    pub present: bool,
    pub original: PathBuf,
    pub index: Option<u32>,
    pub output: Option<PathBuf>,
    pub status: String,
}

#[derive(Deserialize)]
pub struct Issue {
    pub category: Option<String>,
}

impl Report {
    pub fn categories(&self) -> impl Iterator<Item = &str> {
        self.category
            .as_deref()
            .into_iter()
            .chain(self.files.iter().filter_map(|file| {
                if !file.missing_volumes.is_empty() {
                    return Some("incomplete_volumes");
                }
                match file.password_status.as_str() {
                    "required" => Some("password_required"),
                    "rejected" => Some("wrong_password"),
                    "indeterminate" => Some("password_indeterminate"),
                    _ => None,
                }
            }))
            .chain(self.archive_results.iter().flat_map(|r| {
                r.error_category.as_deref().into_iter().chain(
                    r.backend_error
                        .iter()
                        .chain(&r.member_failures)
                        .filter_map(|i| i.category.as_deref()),
                )
            }))
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    pub id: String,
    pub offset: u64,
    pub size: Option<u64>,
    pub format: serde_json::Value,
}

impl Payload {
    /// A choice must identify different, ordered payloads before any is selected.
    pub fn validate_choices(choices: &[Self], selected: bool) -> io::Result<()> {
        if selected
            || !(2..=session::MAX_MEMBERS).contains(&choices.len())
            || choices
                .iter()
                .any(|p| p.id.len() != 64 || !p.id.bytes().all(|b| b.is_ascii_hexdigit()))
            || choices.windows(2).any(|p| p[0].offset >= p[1].offset)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "无效的内嵌归档选项",
            ));
        }
        Ok(())
    }
}
