//! Thin CLI adapter. Passwords arrive via stdin; no credentials in argv.
use super::Command;
use clap::{Args, ValueEnum};
use serde::Deserialize;
use smartzip_archive::write::{
    self, Edit, Grouping, Source, UpdateMode, WriteOptions, WriteRequest,
};
use std::{
    io::{self, Read},
    path::PathBuf,
};
use tokio_util::sync::CancellationToken;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Args)]
pub(super) struct Create {
    #[command(flatten)]
    stdin: super::pipes::Input,
    /// Files and directories to include. Use - for one stdin payload.
    #[arg(required_unless_present_any=["json_stdin","list_formats"],conflicts_with_all=["json_stdin","list_formats"])]
    inputs: Vec<PathBuf>,
    /// Destination archive (- for stdout, requires a format) or grouping directory.
    #[arg(short='o',long,required_unless_present_any=["json_stdin","list_formats"],conflicts_with_all=["json_stdin","list_formats"])]
    output: Option<PathBuf>,
    #[arg(long, value_enum)]
    group: Option<Group>,
    /// Batch filenames can include {name}, {index}, {format}.
    #[arg(long)]
    template: Option<String>,
    /// Show the compression capabilities shared with desktop presets.
    #[arg(long, conflicts_with_all = ["json_stdin","stdin_name","max_input_bytes","events","json"])]
    list_formats: bool,
    /// Read one creation-only JSON request; never update or replace an existing file.
    #[arg(long,conflicts_with_all=["stdin_name","max_input_bytes","password_stdin","source_password_stdin","overwrite","format","group","template","level","method","dictionary_bytes","threads","solid","volume_bytes","comment","property","decrypt","encrypt_headers","recompress","dry_run","events","json","prefix","contents_only","flatten","include","exclude"])]
    json_stdin: bool,
    #[command(flatten)]
    options: Options,
}
#[derive(Debug, Clone, Copy, ValueEnum)]
enum Group {
    Together,
    Separate,
    ByDirectory,
}

#[derive(Debug, Args)]
pub(super) struct Update {
    #[command(flatten)]
    names: super::names::Changes,
    archive: PathBuf,
    inputs: Vec<PathBuf>,
    /// Save as a new archive instead of replacing the original.
    #[arg(short = 'o', long)]
    output: Option<PathBuf>,
    /// Remove an original member by its zero-based manifest index.
    #[arg(long)]
    delete: Vec<u32>,
    /// INDEX=NEW_PATH (zero-based manifest index).
    #[arg(long)]
    rename: Vec<String>,
    /// INDEX=NEW_PATH.
    #[arg(long)]
    copy: Vec<String>,
    /// INDEX=LOCAL_FILE.
    #[arg(long)]
    replace: Vec<String>,
    /// Create an empty directory.
    #[arg(long)]
    mkdir: Vec<String>,
    /// LOCAL_FILE=MEMBER_PATH.
    #[arg(long)]
    add: Vec<String>,
    /// Apply an ordered JSON array of edits read from a local file.
    #[arg(long)]
    edits: Option<PathBuf>,
    #[arg(long,value_enum,default_value_t=Mode::AddOrReplace)]
    mode: Mode,
    #[command(flatten)]
    options: Options,
}
#[derive(Debug, Clone, Copy, ValueEnum)]
enum Mode {
    AddOrReplace,
    Newer,
    ExistingOnly,
    NewOnly,
}
#[derive(Debug, Args)]
pub(super) struct Convert {
    #[command(flatten)]
    names: super::names::Changes,
    archive: PathBuf,
    #[arg(short = 'o', long)]
    output: PathBuf,
    #[command(flatten)]
    options: Options,
}
#[derive(Debug, Args)]
pub(super) struct Options {
    /// 7z, zip, tar, wim, gz, bz2, xz, zst or tar.{gz,bz2,xz,zst}.
    #[arg(short = 'f', long)]
    format: Option<String>,
    #[arg(long)]
    level: Option<u8>,
    #[arg(long)]
    method: Option<String>,
    #[arg(long)]
    dictionary_bytes: Option<u64>,
    #[arg(long)]
    threads: Option<u32>,
    #[arg(long,action=clap::ArgAction::Set)]
    solid: Option<bool>,
    #[arg(long)]
    volume_bytes: Option<u64>,
    #[arg(long)]
    comment: Option<String>,
    /// Advanced format-specific ISetProperties NAME=VALUE; repeatable.
    #[arg(long)]
    property: Vec<String>,
    /// Include matching input paths (glob, e.g. **/*.txt); repeatable.
    #[arg(long)]
    include: Vec<String>,
    /// Exclude matching input paths (glob); repeatable.
    #[arg(long)]
    exclude: Vec<String>,
    /// Place inputs below this relative path inside the archive.
    #[arg(long)]
    prefix: Option<String>,
    /// Strip the top-level directory of each input.
    #[arg(long, conflicts_with = "flatten")]
    contents_only: bool,
    /// Store only basenames; never silently replace a duplicate.
    #[arg(long)]
    flatten: bool,
    /// Read a single line as the output archive password.
    #[arg(long)]
    password_stdin: bool,
    /// Read a single line as the input archive password (first if both).
    #[arg(long)]
    source_password_stdin: bool,
    /// Permit unencrypted output from an encrypted input.
    #[arg(long, conflicts_with = "password_stdin")]
    decrypt: bool,
    #[arg(long,action=clap::ArgAction::Set)]
    encrypt_headers: Option<bool>,
    #[arg(long)]
    recompress: bool,
    /// Allow replacing the requested output; implicit only for update in place.
    #[arg(long)]
    overwrite: bool,
    /// Show the planned manifest instead of writing.
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json: bool,
    /// Newline-delimited progress and result events.
    #[arg(long)]
    events: bool,
}
#[derive(Debug, Args)]
pub(super) struct Manifest {
    #[command(flatten)]
    names: super::names::Changes,
    archive: PathBuf,
    #[arg(long)]
    source_password_stdin: bool,
    /// Include a BLAKE3 digest of each verified regular file.
    #[arg(long)]
    digest: bool,
}
#[derive(Debug, Args)]
pub(super) struct Compare {
    left: PathBuf,
    right: PathBuf,
    /// Read one line per archive, left then right; empty means unencrypted.
    #[arg(long)]
    passwords_stdin: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceCreate {
    output: PathBuf,
    inputs: Vec<PathBuf>,
    #[serde(default)]
    options: WriteOptions,
}

pub(super) fn binary(command: &Command) -> bool {
    matches!(command,Command::Write(a) if a.output.as_deref().is_some_and(super::pipes::dash))
}

impl Options {
    fn settings(&self, cancel: &CancellationToken) -> Result<WriteOptions> {
        let mut properties = std::collections::BTreeMap::new();
        for item in &self.property {
            let (k, v) = item
                .split_once('=')
                .ok_or("expected a property NAME=VALUE")?;
            if properties.insert(k.to_lowercase(), v.to_owned()).is_some() {
                return Err("duplicate property".into());
            }
        }
        let password = super::pipes::password(self.password_stdin, cancel)?;
        if self.password_stdin && password.is_none() {
            return Err("empty output password".into());
        }
        Ok(WriteOptions {
            format: self.format.clone().unwrap_or_default(),
            level: self.level,
            method: self.method.clone(),
            dictionary_bytes: self.dictionary_bytes,
            threads: self.threads,
            solid: self.solid,
            volume_bytes: self.volume_bytes,
            password,
            encrypt_headers: self.encrypt_headers,
            comment: self.comment.clone(),
            decrypt: self.decrypt,
            include: self.include.clone(),
            exclude: self.exclude.clone(),
            prefix: self.prefix.clone().unwrap_or_default(),
            contents_only: self.contents_only,
            flatten: self.flatten,
            recompress: self.recompress,
            properties,
            ..Default::default()
        })
    }
}
fn edits(a: &Update) -> Result<Vec<Edit>> {
    let mut edits: Vec<Edit> = match &a.edits {
        None => Vec::new(),
        Some(p) => {
            serde_json::from_reader(std::fs::File::open(p)?).map_err(|_| "invalid edit list")?
        }
    };
    edits.extend(a.delete.iter().map(|&index| Edit::Delete { index }));
    for x in &a.rename {
        let (i, n) = x.split_once('=').ok_or("expected INDEX=NEW_PATH")?;
        edits.push(Edit::Rename {
            index: i.parse()?,
            name: n.into(),
        });
    }
    for x in &a.copy {
        let (i, n) = x.split_once('=').ok_or("expected INDEX=NEW_PATH")?;
        edits.push(Edit::Copy {
            index: i.parse()?,
            name: n.into(),
        });
    }
    for x in &a.replace {
        let (i, n) = x.split_once('=').ok_or("expected INDEX=LOCAL_FILE")?;
        edits.push(Edit::Replace {
            index: i.parse()?,
            path: n.into(),
        });
    }
    for x in &a.add {
        let (path, name) = x.split_once('=').ok_or("expected LOCAL_FILE=MEMBER_PATH")?;
        edits.push(Edit::Add {
            path: path.into(),
            name: name.into(),
        });
    }
    edits.extend(
        a.mkdir
            .iter()
            .map(|name| Edit::Mkdir { name: name.clone() }),
    );
    Ok(edits)
}

pub(super) fn events(c: &Command) -> Option<super::stream::Events> {
    let (command, binary) = match c {
        Command::Write(a) if a.options.events => {
            ("write", a.output.as_deref().is_some_and(super::pipes::dash))
        }
        Command::Update(a) if a.options.events => ("update", false),
        Command::Convert(a) if a.options.events => ("convert", false),
        _ => return None,
    };
    Some(super::stream::Events { command, binary })
}

pub(super) fn json(c: &Command) -> bool {
    match c {
        Command::Write(a) => {
            !a.json_stdin && (a.options.json || a.options.events || a.options.dry_run)
        }
        Command::Update(a) => a.options.json || a.options.events || a.options.dry_run,
        Command::Convert(a) => a.options.json || a.options.events || a.options.dry_run,
        Command::Manifest(_) | Command::Compare(_) => true,
        _ => false,
    }
}

pub(super) async fn run(command: &Command, explain: bool, max_bytes: Option<u64>) -> Result<()> {
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let signal = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            stop.cancel()
        }
    });
    let result = execute(command, explain, max_bytes, cancel.clone()).await;
    signal.abort();
    if result.is_err() && cancel.is_cancelled() {
        return Err(smartzip_core::SmartZipError::Cancelled.into());
    }
    result
}

async fn execute(
    command: &Command,
    explain: bool,
    max_bytes: Option<u64>,
    cancel: CancellationToken,
) -> Result<()> {
    let _stdin;
    let sink = events(command);
    let (mut requests, options) = match command {
        Command::Write(a) if a.list_formats => {
            println!("{}", serde_json::to_string(write::CAPABILITIES)?);
            return Ok(());
        }
        Command::Write(a) if a.json_stdin => {
            const MAX: u64 = 64 * 1024 * 1024;
            let mut bytes = Vec::new();
            io::stdin().take(MAX + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX {
                return Err("creation request too large".into());
            }
            let request: ServiceCreate =
                serde_json::from_slice(&bytes).map_err(|_| "invalid creation request")?;
            if request.inputs.is_empty() || request.options.volume_bytes.is_some() {
                return Err("expected inputs and a single output".into());
            }
            let req = WriteRequest {
                inputs: request.inputs,
                output: request.output,
                options: request.options,
                ..Default::default()
            };
            if explain {
                println!(
                    "{}",
                    serde_json::to_string(&write::preview(req, cancel).await?)?
                );
            } else {
                println!(
                    "{}",
                    serde_json::to_string(&write::execute(req, cancel, |_| {}).await?)?
                );
            }
            return Ok(());
        }
        Command::Write(a) => {
            if a.options.source_password_stdin || a.options.decrypt {
                return Err("creating a new archive has no source archive".into());
            }
            let group = match a.group.unwrap_or(Group::Together) {
                Group::Together => Grouping::Together,
                Group::Separate => Grouping::Separate,
                Group::ByDirectory => Grouping::ByDirectory,
            };
            if group == Grouping::Together && a.template.is_some() {
                return Err("--template is for separate or by-directory output".into());
            }
            let output = a.output.as_deref().ok_or("missing output")?;
            let stdout = super::pipes::dash(output);
            let mut inputs = a.inputs.clone();
            let stdin = inputs.iter().any(|p| super::pipes::dash(p));
            if stdin && (a.options.password_stdin || group != Grouping::Together) {
                return Err(
                    "stdin payload requires together mode and cannot share stdin with credentials"
                        .into(),
                );
            }
            if stdout
                && (a.options.format.is_none()
                    || group != Grouping::Together
                    || a.options.volume_bytes.is_some()
                    || a.options.overwrite
                    || explain
                    || a.options.dry_run
                    || a.options.json)
            {
                return Err("stdout requires one explicit format; no --json, dry-run, overwrite or split output".into());
            }
            _stdin = a.stdin.spool(&mut inputs, "stdin", cancel.clone()).await?;
            let mut options = a.options.settings(&cancel)?;
            if stdout {
                let cap = max_bytes
                    .filter(|v| *v > 0)
                    .unwrap_or(smartzip_archive::session::DEFAULT_BYTE_LIMIT);
                options.max_unpacked_bytes = Some(cap);
                let tmp = super::pipes::private_dir(".smartzip-stdout-")?;
                let path = tmp.path().join("payload");
                let req = WriteRequest {
                    inputs,
                    options,
                    output: path.clone(),
                    ..Default::default()
                };
                let report = write::execute(req, cancel.clone(), |p| {
                    if let Some(s) = sink {
                        if s.emit(serde_json::json!({"event":"progress","index":0,"progress":p}))
                            .is_err()
                        {
                            cancel.cancel();
                        }
                    }
                })
                .await?;
                if report.outputs.len() != 1 {
                    return Err("expected one streamable archive".into());
                }
                let count = super::pipes::output(std::fs::File::open(path)?, cap, cancel).await?;
                if sink.is_some() {
                    super::stream::binary_result("write", count)?;
                }
                return Ok(());
            }
            let mut reqs = write::plan_batch_named(
                inputs,
                output,
                group,
                options,
                a.template.as_deref().unwrap_or("{name}.{format}"),
            )?;
            for req in &mut reqs {
                req.replace = a.options.overwrite;
            }
            (reqs, &a.options)
        }
        Command::Update(a) => {
            let mut source = Source::capture(
                &a.archive,
                super::pipes::password(a.options.source_password_stdin, &cancel)?,
            )?;
            source.name_rules = a.names.rules(None)?;
            let mut options = a.options.settings(&cancel)?;
            options.update = match a.mode {
                Mode::AddOrReplace => UpdateMode::AddOrReplace,
                Mode::Newer => UpdateMode::Newer,
                Mode::ExistingOnly => UpdateMode::ExistingOnly,
                Mode::NewOnly => UpdateMode::NewOnly,
            };
            let changes = edits(a)?;
            if a.output.is_none()
                && changes.is_empty()
                && a.inputs.is_empty()
                && options.comment.is_none()
                && a.names.empty()
                && options.password.is_none()
                && !options.decrypt
                && !options.recompress
                && options.volume_bytes.is_none()
                && options.level.is_none()
                && options.method.is_none()
                && options.dictionary_bytes.is_none()
                && options.solid.is_none()
                && options.encrypt_headers.is_none()
                && options.properties.is_empty()
            {
                return Err("no changes requested; use --recompress to rebuild".into());
            }
            let req = WriteRequest {
                source: Some(source),
                edits: changes,
                options,
                output: a.output.clone().unwrap_or_else(|| a.archive.clone()),
                replace: a.output.is_none() || a.options.overwrite,
                inputs: a.inputs.clone(),
            };
            (vec![req], &a.options)
        }
        Command::Convert(a) => {
            let mut source = Source::capture(
                &a.archive,
                super::pipes::password(a.options.source_password_stdin, &cancel)?,
            )?;
            source.name_rules = a.names.rules(None)?;
            let mut options = a.options.settings(&cancel)?;
            if !options.include.is_empty()
                || !options.exclude.is_empty()
                || !options.prefix.is_empty()
                || options.contents_only
                || options.flatten
            {
                return Err("input filters and path options apply to added files only; use update for member edits".into());
            }
            options.recompress = true;
            (
                vec![WriteRequest {
                    source: Some(source),
                    output: a.output.clone(),
                    options,
                    replace: a.options.overwrite,
                    ..Default::default()
                }],
                &a.options,
            )
        }
        Command::Manifest(a) => {
            let mut source = Source::capture(
                &a.archive,
                super::pipes::password(a.source_password_stdin, &cancel)?,
            )?;
            source.name_rules = a.names.rules(None)?;
            let table = if a.digest {
                write::verified_manifest(source, cancel).await?
            } else {
                write::inspect(source, cancel).await?
            };
            println!("{}", serde_json::to_string(&table)?);
            return Ok(());
        }
        Command::Compare(a) => {
            let left =
                Source::capture(&a.left, super::pipes::password(a.passwords_stdin, &cancel)?)?;
            let right = Source::capture(
                &a.right,
                super::pipes::password(a.passwords_stdin, &cancel)?,
            )?;
            println!(
                "{}",
                serde_json::to_string(&write::compare(left, right, cancel).await?)?
            );
            return Ok(());
        }
        Command::RecoverWrite { directory } => {
            if !explain {
                write::recover(directory)?;
            }
            return Ok(());
        }
        _ => unreachable!(),
    };
    let mut reports = vec![];
    let mut errors = 0;
    for (i, req) in requests.iter_mut().enumerate() {
        if cancel.is_cancelled() {
            return Err(smartzip_core::SmartZipError::Cancelled.into());
        }
        req.options.max_unpacked_bytes = max_bytes.filter(|v| *v > 0);
        let output = req.output.clone();
        let request = std::mem::take(req);
        let result = if explain || options.dry_run {
            write::preview(request, cancel.clone())
                .await
                .map(|m| serde_json::json!({"plan":m,"output":output}))
        } else {
            write::execute(request, cancel.clone(), |p| {
                if let Some(s) = sink {
                    if s.emit(serde_json::json!({"event":"progress","index":i,"progress":p}))
                        .is_err()
                    {
                        cancel.cancel();
                    }
                }
            })
            .await
            .map(|r| serde_json::json!(r))
        };
        let value = match result {
            Ok(value) => value,
            Err(_) if cancel.is_cancelled() => {
                return Err(smartzip_core::SmartZipError::Cancelled.into())
            }
            Err(e) => {
                errors += 1;
                if !options.json && !options.events {
                    eprintln!("{}: {e}", output.display());
                }
                serde_json::json!({"output":output,"error":e.to_string(),"category":smartzip_core::io_category(&e)})
            }
        };
        if let Some(s) = sink {
            let code = i32::from(value.get("error").is_some());
            s.emit(serde_json::json!({"event":"result","index":i,"status":super::stream::status(code),"exit_code":code,"category":value.get("category"),"result":value}))?;
        } else if options.json || explain || options.dry_run {
            reports.push(value);
        } else if let Some(outputs) = value["outputs"].as_array() {
            for path in outputs {
                println!("{}", path.as_str().unwrap_or_default());
            }
            if let Some(warnings) = value["warnings"].as_array() {
                for w in warnings {
                    eprintln!("warning: {w}")
                }
            }
        }
    }
    if !reports.is_empty() {
        println!("{}", serde_json::to_string(&reports)?);
    }
    if errors > 0 {
        return Err(super::CommandExit(if errors == requests.len() { 1 } else { 2 }).into());
    }
    Ok(())
}

pub(super) fn apply_preset(command: &mut Command, preset: &smartzip_config::Preset) -> Result<()> {
    use smartzip_config::PresetGroup;
    let options = match command {
        Command::Write(a) if !a.json_stdin && !a.list_formats => {
            a.group.get_or_insert(match preset.group {
                PresetGroup::Together => Group::Together,
                PresetGroup::Separate => Group::Separate,
                PresetGroup::ByDirectory => Group::ByDirectory,
            });
            if a.template.is_none() && !matches!(a.group, Some(Group::Together)) {
                a.template = preset.template.clone();
            }
            &mut a.options
        }
        Command::Convert(a) => &mut a.options,
        _ => return Err("a compression preset requires write or convert".into()),
    };
    if preset.requires_password() && !options.password_stdin {
        return Err("encrypted preset requires --password-stdin".into());
    }
    let p = WriteOptions::from_preset(serde_json::to_value(
        preset
            .compression
            .as_ref()
            .ok_or("missing creation preset settings")?,
    )?)?;
    if options.format.is_none() && !p.format.is_empty() {
        options.format = Some(p.format);
    }
    options.level = options.level.or(p.level);
    options.method = options.method.take().or(p.method);
    options.dictionary_bytes = options.dictionary_bytes.or(p.dictionary_bytes);
    options.threads = options.threads.or(p.threads);
    options.solid = options.solid.or(p.solid);
    options.volume_bytes = options.volume_bytes.or(p.volume_bytes);
    options.encrypt_headers = options.encrypt_headers.or(p.encrypt_headers);
    if options.include.is_empty() {
        options.include = p.include
    }
    if options.exclude.is_empty() {
        options.exclude = p.exclude
    }
    if !options.contents_only && !options.flatten {
        options.contents_only = p.contents_only;
        options.flatten = p.flatten;
    }
    for (k, v) in p.properties {
        if !options.property.iter().any(|s| {
            s.split_once('=')
                .is_some_and(|(existing, _)| k.eq_ignore_ascii_case(existing))
        }) {
            options.property.push(format!("{k}={v}"))
        }
    }
    Ok(())
}
