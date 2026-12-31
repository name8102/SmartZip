//! Command-specific parsed requests. Field order and help are public CLI contracts.
use super::{ConfidenceArg, DiagnoseArg, EmbeddedModeArg, LayoutPolicyArg, SingleRootNameArg};
use std::path::PathBuf;

#[derive(Debug, Default, clap::Args)]
pub(super) struct DetectCommand {
    #[command(flatten)]
    pub(super) io: super::pipes::ArchiveIo,
    /// Report possible part groups and structural evidence without opening an archive.
    #[arg(long, conflicts_with = "volumes")]
    pub(super) parts: bool,

    /// Next part after the positional first part. Repeat in physical order; disables sibling discovery for this root.
    #[arg(long = "volume", value_name = "PART")]
    pub(super) volumes: Vec<PathBuf>,

    pub(super) path: PathBuf,

    #[arg(long)]
    pub(super) deep: bool,

    #[arg(long)]
    pub(super) json: bool,

    /// Nested scan byte limit (0 = unlimited); explicit root archives are parsed in full.
    #[arg(long)]
    pub(super) max_scan_bytes: Option<u64>,

    #[arg(long, value_enum, default_value_t = ConfidenceArg::Medium)]
    pub(super) min_confidence: ConfidenceArg,
}

#[derive(Debug, Default, clap::Args)]
pub(super) struct ListCommand {
    /// Opaque payload ID returned by detect. Revalidated for this source.
    #[arg(long)]
    pub(super) payload: Option<String>,
    #[command(flatten)]
    pub(super) io: super::pipes::ArchiveIo,
    /// Next part after the positional first part. Repeat in physical order; disables sibling discovery for this root.
    #[arg(long = "volume", value_name = "PART")]
    pub(super) volumes: Vec<PathBuf>,

    pub(super) path: PathBuf,

    /// Supply one known password via stdin, never in process arguments.
    #[arg(long, conflicts_with = "password")]
    pub(super) password_stdin: bool,

    /// Use a temporary password without recording it, its associations or usage statistics.
    #[arg(long)]
    pub(super) no_save_password: bool,

    /// Read a known value on stdin. Only the literal placeholder "-" is allowed.
    #[arg(short = 'p', long, value_name = "-")]
    pub(super) password: Vec<String>,

    /// Skip empty password attempt.
    #[arg(long)]
    pub(super) no_empty: bool,

    /// ZIP filename codec (auto, backend, UTF-8, GB18030, Big5, Shift_JIS, EUC-JP/KR, CP437, Windows-1251/1252, latin1).
    #[arg(long, default_value = "auto")]
    pub(super) encoding: String,

    #[command(flatten)]
    pub(super) names: super::names::Changes,

    /// Compare representative ZIP names and choose an encoding interactively.
    #[arg(long, conflicts_with_all = ["name_changes", "encoding"])]
    pub(super) pick_encoding: bool,

    #[arg(long)]
    pub(super) json: bool,

    #[arg(long)]
    pub(super) deep: bool,

    /// Nested scan byte limit (0 = unlimited); explicit root archives are parsed in full.
    #[arg(long)]
    pub(super) max_scan_bytes: Option<u64>,

    #[arg(long, value_enum, default_value_t = ConfidenceArg::Medium)]
    pub(super) min_confidence: ConfidenceArg,
}

#[derive(Debug, Default, clap::Args)]
pub(super) struct TestCommand {
    #[command(flatten)]
    pub(super) io: super::pipes::ArchiveIo,
    /// Next part after the positional first part. Repeat in physical order; disables sibling discovery for this root.
    #[arg(long = "volume", value_name = "PART")]
    pub(super) volumes: Vec<PathBuf>,

    #[arg(required = true)]
    pub(super) paths: Vec<PathBuf>,

    /// Additional read-only diagnosis after a failed test.
    #[arg(long, value_enum, default_value_t = DiagnoseArg::Auto)]
    pub(super) diagnose: DiagnoseArg,

    /// Time budget in seconds for additional diagnosis only.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub(super) diagnostic_timeout: Option<u64>,

    /// Do not save this test in task history.
    #[arg(long)]
    pub(super) no_history: bool,

    /// Supply one known password via stdin, never in process arguments.
    #[arg(long, conflicts_with = "password")]
    pub(super) password_stdin: bool,

    /// Use a temporary password without recording it, its associations or usage statistics.
    #[arg(long)]
    pub(super) no_save_password: bool,

    /// Read a known value on stdin. Only the literal placeholder "-" is allowed.
    #[arg(short = 'p', long, value_name = "-")]
    pub(super) password: Vec<String>,

    /// Skip empty password attempt.
    #[arg(long)]
    pub(super) no_empty: bool,

    /// ZIP filename codec (auto, backend, UTF-8, GB18030, Big5, Shift_JIS, EUC-JP/KR, CP437, Windows-1251/1252, latin1).
    #[arg(long, default_value = "auto")]
    pub(super) encoding: String,

    #[command(flatten)]
    pub(super) names: super::names::Changes,

    #[arg(long)]
    pub(super) json: bool,

    #[arg(long)]
    pub(super) deep: bool,

    /// Nested scan byte limit (0 = unlimited); explicit root archives are parsed in full.
    #[arg(long)]
    pub(super) max_scan_bytes: Option<u64>,

    #[arg(long, value_enum, default_value_t = ConfidenceArg::Medium)]
    pub(super) min_confidence: ConfidenceArg,
}

#[derive(Debug, Default, clap::Args)]
#[command(group(clap::ArgGroup::new("structured").args(["json","events"])))]
pub(super) struct ExtractCommand {
    /// Require the same catalog version as a previous list.
    #[arg(long)]
    pub(super) catalog_id: Option<String>,
    /// Opaque payload ID returned by detect. Revalidated for this source.
    #[arg(long)]
    pub(super) payload: Option<String>,
    #[command(flatten)]
    pub(super) io: super::pipes::ArchiveIo,
    #[command(flatten)]
    pub(super) planning: PathOptions,
    /// Next part after the positional first part. Repeat in physical order; disables sibling discovery for this root.
    #[arg(long = "volume", value_name = "PART")]
    pub(super) volumes: Vec<PathBuf>,

    pub(super) paths: Vec<PathBuf>,

    /// Send one fully verified --member to stdout (same as cat).
    #[arg(long, conflicts_with_all=["output","json","dry_run","manifest"])]
    pub(super) stdout: bool,

    /// Output directory. Defaults to first archive's parent directory.
    #[arg(short, long)]
    pub(super) output: Option<PathBuf>,

    /// Maximum nested archive depth.
    #[arg(long)]
    pub(super) recursion_limit: Option<usize>,

    /// Supply one known password via stdin, never in process arguments.
    #[arg(long, conflicts_with = "password")]
    pub(super) password_stdin: bool,

    /// Use a temporary password without recording it, its associations or usage statistics.
    #[arg(long)]
    pub(super) no_save_password: bool,

    /// Read a known value on stdin. Only the literal placeholder "-" is allowed.
    #[arg(short = 'p', long, value_name = "-")]
    pub(super) password: Vec<String>,

    /// Skip empty password attempt.
    #[arg(long)]
    pub(super) no_empty: bool,

    /// Use deep scan for nested archives.
    #[arg(long)]
    pub(super) deep: bool,

    /// Nested scan byte limit (0 = unlimited); explicit root archives are parsed in full.
    #[arg(long)]
    pub(super) max_scan_bytes: Option<u64>,

    /// ZIP filename codec (auto, backend, UTF-8, GB18030, Big5, Shift_JIS, EUC-JP/KR, CP437, Windows-1251/1252, latin1).
    #[arg(long, default_value = "auto")]
    pub(super) encoding: String,

    #[command(flatten)]
    pub(super) names: super::names::Changes,
    /// Compare representative ZIP names before extraction.
    #[arg(long, conflicts_with_all = ["name_changes", "encoding"])]
    pub(super) pick_encoding: bool,

    #[arg(long)]
    pub(super) json: bool,

    /// Output layout policy: "conservative", "smart", "raw", "flat-single".
    #[arg(long, default_value = "conservative", value_enum)]
    pub(super) layout: LayoutPolicyArg,

    /// Single root name policy: "auto", "archive", "inner", "preserve-both".
    #[arg(long, default_value = "auto", value_enum)]
    pub(super) single_root_name: SingleRootNameArg,

    /// Show planned output without extracting.
    #[arg(long)]
    pub(super) dry_run: bool,

    /// Embedded scan mode: "auto", "ask", "largest", "aggressive", "all", "ignore".
    #[arg(long, default_value = "auto")]
    pub(super) embedded: EmbeddedModeArg,

    /// Do not record this extraction in the task history tables.
    /// Password statistics are still updated.
    #[arg(long)]
    pub(super) no_history: bool,

    /// Select an exact catalog member index from `list --json`; may be repeated.
    #[arg(long = "member", value_name = "INDEX")]
    pub(super) members: Vec<u32>,

    /// Do not retain damaged plaintext members as separate .partial files.
    #[arg(long)]
    pub(super) discard_incomplete: bool,

    /// Include the full member result manifest in JSON output.
    #[arg(long, requires = "structured")]
    pub(super) manifest: bool,

    #[arg(skip)]
    pub(super) group_outputs: bool,

    /// Resolve a previous successful extraction without a prompt.
    #[arg(long, value_enum, conflicts_with = "force")]
    pub(super) on_duplicate: Option<Duplicate>,

    /// Bypass historical duplicate detection; target incremental checks still apply.
    #[arg(long)]
    pub(super) force: bool,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(super) enum Duplicate {
    Ask,
    Skip,
    Extract,
}

#[derive(Debug, Default, Clone, Copy, clap::ValueEnum)]
pub(super) enum DestinationArg {
    #[default]
    Parent,
    Exact,
    Merge,
    Beside,
}

#[derive(Debug, Default, clap::Args)]
pub(super) struct PathOptions {
    /// Include a catalog directory and its descendants. Repeatable.
    #[arg(long = "directory", value_name = "PATH")]
    directories: Vec<PathBuf>,
    /// Include a member glob, matched before path changes. Repeatable.
    #[arg(long = "include", value_name = "GLOB")]
    include: Vec<String>,
    /// Exclude a member glob. Takes priority over includes.
    #[arg(long = "exclude", value_name = "GLOB")]
    exclude: Vec<String>,
    /// Extract descendants of a catalog directory without its prefix.
    #[arg(long, value_name = "PATH")]
    relative_to: Option<PathBuf>,
    /// Drop all member directories, including empty ones.
    #[arg(long)]
    flatten: bool,
    /// Allocate under output, use it as final root, merge original paths, or place beside each source.
    #[arg(long, default_value = "parent", value_enum)]
    pub(super) destination: DestinationArg,
    /// Use a single custom output directory name.
    #[arg(long, value_name = "NAME")]
    name: Option<String>,
    /// Rename a catalog member or a complete directory tree for this extraction only.
    #[arg(long = "rename-member", value_name = "INDEX=PATH")]
    renames: Vec<String>,
    /// Recreate each input's parent path relative to this directory.
    #[arg(long, value_name = "DIRECTORY")]
    batch_root: Option<PathBuf>,
    /// Omit Finder metadata, AppleDouble entries, Thumbs.db and desktop.ini.
    #[arg(long)]
    clean_system: bool,
    /// Omit directories empty after filtering.
    #[arg(long)]
    clean_empty: bool,
    /// Omit matching archive paths without deleting existing files.
    #[arg(long = "clean-pattern", value_name = "GLOB")]
    clean_patterns: Vec<String>,
}

impl PathOptions {
    pub(super) fn into_options(
        self,
        indices: Vec<u32>,
        config: &smartzip_config::SmartZipConfig,
    ) -> Result<smartzip_engine::planning::PlanOptions, Box<dyn std::error::Error>> {
        let mut options = smartzip_engine::planning::PlanOptions::from_config(config);
        options.indices = indices;
        options.directories = self.directories;
        options.include = self.include;
        options.exclude = self.exclude;
        options.relative_to = self.relative_to;
        options.flatten = self.flatten;
        use smartzip_engine::planning::DestinationIntent;
        options.destination = match self.destination {
            DestinationArg::Parent => DestinationIntent::Parent,
            DestinationArg::Exact => DestinationIntent::Exact,
            DestinationArg::Merge => DestinationIntent::Merge,
            DestinationArg::Beside => DestinationIntent::Beside,
        };
        options.name = self.name;
        options.batch_root = self.batch_root;
        options.clean_system |= self.clean_system;
        options.clean_empty |= self.clean_empty;
        options.clean_patterns.extend(self.clean_patterns);
        for rename in self.renames {
            let (id, path) = rename
                .split_once('=')
                .ok_or("expected --rename-member INDEX=PATH")?;
            if options.renames.insert(id.parse()?, path.into()).is_some() {
                return Err("duplicate member rename".into());
            }
        }
        Ok(options)
    }
}
