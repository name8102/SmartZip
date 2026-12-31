//! Application configuration via TOML.

use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExtractionLimits {
    pub max_files: u64,
    pub max_output_bytes: u64,
    pub min_free_bytes: u64,
    pub max_nested_candidates: usize,
}
impl Default for ExtractionLimits {
    fn default() -> Self {
        Self {
            max_files: 0,
            max_output_bytes: 0,
            min_free_bytes: 0,
            max_nested_candidates: 0,
        }
    }
}

pub mod compression;
pub mod portable;
mod presets;
pub use presets::*;
mod model;
mod resolve;
mod store;
pub use model::*;
pub use resolve::*;
pub use store::*;
