//! Stateless integrity tools. Only explicitly supplied credentials enter the session.
use clap::{Args, Subcommand, ValueEnum};
use serde_json::json;
use smartzip_engine::integrity::{self as sdk, Algorithm, CheckOptions, RecoveryOptions};
use std::{
    io::{self, BufRead, Read},
    path::PathBuf,
};
use tokio_util::sync::CancellationToken;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Args)]
pub(super) struct Request {
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Hash {
    Sha256,
    Blake3,
    Crc32,
}
impl From<Hash> for Algorithm {
    fn from(value: Hash) -> Self {
        match value {
            Hash::Sha256 => Self::Sha256,
            Hash::Blake3 => Self::Blake3,
            Hash::Crc32 => Self::Crc32,
        }
    }
}

#[derive(Debug, Args)]
struct Selection {
    /// Comma-separated native file indices, starting at zero.
    #[arg(long, value_delimiter = ',')]
    members: Vec<u32>,
    /// Next physical volume in order. Repeat for each subsequent part.
    #[arg(long)]
    volume: Vec<PathBuf>,
    /// Read one known password from stdin. Never forwarded to nested archives.
    #[arg(long)]
    password_stdin: bool,
}
impl Selection {
    fn password(&self) -> Result<Option<String>> {
        if !self.password_stdin {
            return Ok(None);
        }
        let mut line = String::new();
        io::stdin().lock().take(65537).read_line(&mut line)?;
        if line.len() > 65536 {
            return Err("password line is too long".into());
        }
        if line.ends_with('\n') {
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
        }
        if line.is_empty() {
            return Err("expected a known password on stdin".into());
        }
        Ok(Some(line))
    }
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Compute file checksums.
    Hash {
        #[arg(required = true)]
        files: Vec<PathBuf>,
        #[arg(long, value_enum, default_value = "sha256")]
        algorithm: Hash,
    },
    /// Write a new checksum manifest for regular files below ROOT.
    Manifest {
        root: PathBuf,
        manifest: PathBuf,
        #[arg(long, value_enum, default_value = "sha256")]
        algorithm: Hash,
    },
    /// Compare files below ROOT against a local checksum manifest.
    Verify { root: PathBuf, manifest: PathBuf },
    /// Check archives and report member failures and volume evidence.
    Check {
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        #[command(flatten)]
        selection: Selection,
        /// Only inspect volume continuity and open the catalog.
        #[arg(long,conflicts_with_all=["recursive","members"])]
        quick: bool,
        /// Check nested archives inside verified regular files.
        #[arg(short, long)]
        recursive: bool,
        #[arg(long, default_value_t = 8)]
        max_depth: usize,
    },
    /// Recover verified regular files into a fresh directory, never overwriting.
    Recover {
        input: PathBuf,
        output: PathBuf,
        #[command(flatten)]
        selection: Selection,
        /// Isolate eligible damaged plaintext bytes under incomplete/.
        #[arg(long)]
        keep_incomplete: bool,
        /// Recheck earlier output before skipping verified files.
        #[arg(long)]
        retry: bool,
    },
}
fn bytes(limit: Option<u64>) -> u64 {
    match limit {
        None => smartzip_archive::session::DEFAULT_BYTE_LIMIT,
        Some(0) => u64::MAX,
        Some(n) => n,
    }
}

pub(super) async fn run(request: &Request, limit: Option<u64>) -> Result<()> {
    let token = CancellationToken::new();
    let signal = token.clone();
    let handler = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    let result = execute(request, bytes(limit), token.clone()).await;
    handler.abort();
    if token.is_cancelled() && result.is_err() {
        return Err(smartzip_core::SmartZipError::Cancelled.into());
    }
    result
}

async fn execute(request: &Request, byte_limit: u64, cancel: CancellationToken) -> Result<()> {
    let ok = match &request.action {
        Action::Hash { files, algorithm } => {
            let algorithm = Algorithm::from(*algorithm);
            let mut rows = vec![];
            for path in files {
                let checksum = sdk::digest_file(path, algorithm, &cancel)?;
                if request.json {
                    rows.push(json!({"path":path,"checksum":checksum}));
                } else {
                    println!("{checksum}  {}", path.display());
                }
            }
            if request.json {
                println!("{}", json!({"algorithm":algorithm,"files":rows}));
            }
            true
        }
        Action::Manifest {
            root,
            manifest,
            algorithm,
        } => {
            let algorithm = Algorithm::from(*algorithm);
            let count = sdk::create_manifest(root, manifest, algorithm, &cancel)?;
            if request.json {
                println!(
                    "{}",
                    json!({"algorithm":algorithm,"files":count,"manifest":manifest})
                );
            } else {
                println!("已生成 {}（{count} 个文件）", manifest.display());
            }
            true
        }
        Action::Verify { root, manifest } => {
            let report = sdk::verify_manifest(root, manifest, &cancel)?;
            if request.json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                for file in &report.files {
                    if file.status != sdk::FileStatus::Matched {
                        println!("{:?}  {:?}", file.status, file.path);
                    }
                }
                println!("{}", report.summary());
            }
            report.success()
        }
        Action::Check {
            inputs,
            selection,
            quick,
            recursive,
            max_depth,
        } => {
            let options = CheckOptions {
                members: selection.members.clone(),
                volumes: selection.volume.clone(),
                quick: *quick,
                recursive: *recursive,
                max_depth: *max_depth,
                password: selection.password()?,
                byte_limit,
            };
            let report = sdk::check(inputs, &options, cancel).await?;
            if request.json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                for archive in &report.archives {
                    println!("{:?}  {:?}", archive.status, archive.chain);
                    for issue in &archive.volumes.issues {
                        println!("  {issue:?}");
                    }
                    for path in &archive.volumes.missing {
                        println!("  缺少分卷 {path:?}");
                    }
                    for path in &archive.volumes.unreadable {
                        println!("  不可读 {path:?}");
                    }
                    for path in &archive.volumes.confirmed {
                        println!("  确认损坏 {path:?}");
                    }
                    for group in &archive.volumes.suspect_groups {
                        println!("  疑似组 {group:?}");
                    }
                    for item in &archive.members {
                        if !item.status.complete() {
                            println!("  #{} {:?}  {:?}", item.index, item.status, item.path);
                        }
                    }
                }
                println!("{}", report.summary());
            }
            report.success()
        }
        Action::Recover {
            input,
            output,
            selection,
            keep_incomplete,
            retry,
        } => {
            let options = RecoveryOptions {
                members: selection.members.clone(),
                volumes: selection.volume.clone(),
                keep_incomplete: *keep_incomplete,
                retry: *retry,
                password: selection.password()?,
                byte_limit,
            };
            let report = sdk::recover(input, output, &options, cancel).await?;
            if request.json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                for issue in &report.issues {
                    println!("  {issue:?}");
                }
                for item in &report.members {
                    if !item.status.complete() {
                        println!("#{} {:?}  {:?}", item.index, item.status, item.path);
                    }
                }
                println!("{}", report.summary());
            }
            report.success()
        }
    };
    super::command_exit(if ok { 0 } else { 2 })
}
