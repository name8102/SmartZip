//! Installed SmartZip service: wire types by default, supervised clients
//! with the client and stream features. No decoder or database is linked.
//! Never log the request. A report is not a commit without a successful exit.
#[cfg(all(feature = "client", unix))]
pub mod client;
pub mod probe;
#[cfg(all(feature = "stream", unix))]
pub mod stream;
use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf};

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
    pub op: Operation,
    pub inputs: Vec<PathBuf>,
    pub output: Option<PathBuf>,
    pub password: Option<String>,
    #[serde(default)]
    pub temporary: bool,
    pub members: Option<Vec<u32>>,
    #[serde(default)]
    pub rules: Rules,
    /// One ordered root group. No discovery outside the selected paths.
    #[serde(default)]
    pub selected_only: bool,
    /// Stream extraction events followed by a single result record.
    #[serde(default)]
    pub events: bool,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rules {
    pub recursive: bool,
    pub max_depth: Option<usize>,
    pub keep_extensions: Vec<String>,
    pub layout: Option<String>,
    pub scan_embedded: Option<bool>,
    pub encoding: Option<String>,
    pub max_files: Option<u64>,
    pub max_output_bytes: Option<u64>,
    pub min_free_bytes: Option<u64>,
    pub max_nested_candidates: Option<usize>,
    pub keep_nested: Option<bool>,
    pub reject_links: Option<bool>,
}

impl Request {
    pub fn selected(op: Operation, inputs: Vec<PathBuf>) -> Self {
        Self {
            op,
            inputs,
            selected_only: true,
            events: false,
            output: None,
            password: None,
            temporary: false,
            members: None,
            rules: Rules::default(),
        }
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

#[derive(Serialize, Deserialize)]
pub struct Group {
    pub inputs: Vec<PathBuf>,
    pub category: Option<String>,
}

#[derive(Deserialize)]
pub struct Report {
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

#[derive(Deserialize)]
pub struct Archive {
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
    pub path: PathBuf,
    pub depth: usize,
    pub source: Option<String>,
    pub embedded_offset: Option<u64>,
    pub embedded_size: Option<u64>,
}

#[derive(Deserialize)]
pub struct Member {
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
