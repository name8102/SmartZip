//! A supervised, selection-scoped SmartZip workflow. Every attempt owns
//! its staging directory until a verified delivery is explicitly retained.
//! Dropping the future kills the worker; dropping a delivery rolls it back.
mod catalog;
mod control;
pub use catalog::{Catalog, Discovery, Listing, Target};
mod traversal;
use crate::probe::{self, Detection, Probe};
use crate::{Archive, Group, HitAction, Operation, Report, Request, Rules, ScanScope, Usage};
use anyhow::{ensure, Context, Result};
pub use control::{Control, State};
use std::{
    collections::{HashMap, HashSet},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
};
pub use traversal::{Boundary, Decision, Expanded, Layer, Leaf, Peel, Selection, STAGE_PREFIX};

const MAX_REPORT: u64 = 128 << 20;

// A host may drop its future on timeout. A decoder must not outlive
// its service and continue writing into a stage the host is reclaiming.
struct Worker(tokio::process::Child);
impl Worker {
    fn kill_group(&self) {
        if let Some(id) = self.0.id() {
            // SAFETY: the child was started in a fresh group led by its PID;
            // Child::id is None once its exit has been reaped.
            unsafe {
                libc::kill(-(id as i32), libc::SIGKILL);
            }
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.kill_group();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchivePassword {
    Required,
    Wrong,
    Indeterminate,
}

impl ArchivePassword {
    fn category(category: &str) -> Option<Self> {
        match category {
            "password_required" => Some(Self::Required),
            "wrong_password" => Some(Self::Wrong),
            "password_indeterminate" => Some(Self::Indeterminate),
            _ => None,
        }
    }
}

impl std::fmt::Display for ArchivePassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}
impl ArchivePassword {
    fn message(self) -> &'static str {
        match self {
            Self::Required => "压缩包需要密码",
            Self::Wrong => "压缩包密码不正确",
            Self::Indeterminate => "无法验证密码或加密数据，请核对密码和文件完整性",
        }
    }
}
impl std::error::Error for ArchivePassword {}

mod problem;
use problem::{check, failure};
pub use problem::{NextStep, Scope, ServiceFailure};

/// Ordered physical inputs for one logical archive. Only SmartZip groups them.
impl Group {
    pub fn paths(&self) -> &[PathBuf] {
        &self.inputs
    }
    fn validate(&self) -> Result<()> {
        ensure!(!self.inputs.is_empty(), "请选择文件");
        if let Some(issue) = &self.category {
            return Err(failure(issue));
        }
        Ok(())
    }
    fn request(&self, op: Operation) -> Result<Request> {
        self.validate()?;
        Ok(Request::selected(op, self.paths().to_vec()))
    }
}

/// Detection evidence, not an assertion that the payload will decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    Volumes,
    Named,
    Header,
    /// A bounded probe found nothing. This is not a negative deep scan.
    NoHint,
    Detected,
    NotDetected,
}
impl Evidence {
    /// Convert a negative probe to a structured failure only when the caller
    /// requires an archive. A bounded miss must not be reported as absence.
    pub fn require_archive(self) -> Result<()> {
        match self {
            Self::NoHint => Err(failure("scan_incomplete")),
            Self::NotDetected => Err(failure("not_found")),
            _ => Ok(()),
        }
    }
    pub fn should_open(self) -> bool {
        !matches!(self, Self::NoHint | Self::NotDetected)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Traversal {
    #[default]
    Layer,
    Recursive,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Layout {
    #[default]
    Raw,
    Smart,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Extraction<'a> {
    pub traversal: Traversal,
    pub layout: Layout,
    pub keep_extensions: &'a [&'a str],
    pub keep_nested: bool,
    pub target: Target<'a>,
}

/// Limits cover a whole invocation, not each layer independently.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub files: u64,
    pub bytes: Option<u64>,
    /// Deepest archive to open. Depth zero opens only the root.
    pub depth: usize,
    pub nested: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            files: 100_000,
            bytes: None,
            depth: 16,
            nested: 4096,
        }
    }
}

impl Limits {
    // Zero means unlimited on the wire, so never submit an exhausted budget.
    fn check(self, charge_nested: bool) -> Result<()> {
        ensure!(
            self.files > 0 && self.bytes != Some(0) && (!charge_nested || self.nested > 0),
            failure("resource_limit")
        );
        Ok(())
    }

    fn charge(&mut self, usage: Usage) -> Result<()> {
        self.nested = self
            .nested
            .checked_sub(usage.nested_candidates)
            .ok_or_else(|| failure("resource_limit"))?;
        self.files = self
            .files
            .checked_sub(usage.files)
            .ok_or_else(|| failure("resource_limit"))?;
        if let Some(bytes) = &mut self.bytes {
            *bytes = bytes
                .checked_sub(usage.bytes)
                .ok_or_else(|| failure("resource_limit"))?;
        }
        Ok(())
    }
}

#[must_use = "Retain the delivery only after publication succeeds"]
pub struct Delivery {
    stage: tempfile::TempDir,
    groups: Option<Vec<Group>>,
    staged_bytes: u64,
    pub task: String,
    /// A single raw layer uses its own directory. Independent embedded
    /// archives retain separate subdirectories below this common root.
    pub root: PathBuf,
    pub files: Vec<(PathBuf, Option<u32>)>,
}

impl Delivery {
    /// The private directory enclosing all verified output paths.
    pub fn directory(&self) -> &Path {
        self.stage.path()
    }

    /// Hand ownership to a durable consumer without changing reported paths.
    pub fn keep(self) -> PathBuf {
        self.stage.keep()
    }
}

/// Percent belongs to the current operation on one layer, not the whole job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub phase: Phase,
    /// Zero for the outer archive.
    pub depth: usize,
    pub percent: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Grouping,
    Detecting,
    ReadingCatalog,
    CheckingVolumes,
    CheckingPassword,
    Extracting,
    Finalizing,
    Verifying,
}

#[derive(serde::Deserialize)]
struct Event {
    event: String,
    sequence: Option<u64>,
    state: Option<String>,
    phase: Option<Phase>,
    depth: Option<usize>,
    percent: Option<f32>,
    result: Option<Report>,
}

#[derive(Clone)]
pub struct Client {
    control: Option<Control>,
    observer: Option<Arc<dyn Fn(Progress) + Send + Sync>>,
    depth: usize,
    state: PathBuf,
    program: PathBuf,
    database: Option<(PathBuf, bool)>,
    min_free_bytes: u64,
    detection: Detection,
    nested_detection: Detection,
    root_action: Option<HitAction>,
    nested_action: Option<HitAction>,
    limits: Limits,
    stage_remaining: Option<u64>,
    scan_remaining: Option<u64>,
    temporary_password: bool,
    require_name_decision: bool,
    encoding: Option<String>,
}

fn scan(policy: Detection) -> Option<ScanScope> {
    match policy {
        Detection::Skip => Some(ScanScope::Off),
        Detection::Deep => Some(ScanScope::Deep),
        Detection::Auto => None,
    }
}

impl Client {
    /// State is private to this caller. The worker uses history.sqlite
    /// here; its executable defaults to smartzip or the SMARTZIP override.
    pub fn new(state: impl Into<PathBuf>) -> Self {
        Self {
            state: state.into(),
            program: std::env::var_os("SMARTZIP")
                .unwrap_or_else(|| "smartzip".into())
                .into(),
            database: None,
            observer: None,
            control: None,
            depth: 0,
            min_free_bytes: 1 << 30,
            detection: Detection::Auto,
            nested_detection: Detection::Auto,
            root_action: None,
            nested_action: None,
            limits: Limits::default(),
            stage_remaining: None,
            scan_remaining: None,
            temporary_password: false,
            require_name_decision: false,
            encoding: None,
        }
    }

    /// Pin the executable per host, without changing process-wide environment.
    pub fn with_program(mut self, program: impl Into<PathBuf>) -> Self {
        self.program = program.into();
        self
    }

    /// Use another private SQLite file without sharing the worker's HOME.
    pub fn with_database(mut self, path: impl Into<PathBuf>) -> Self {
        self.database = Some((path.into(), false));
        self
    }

    /// Use a pre-provisioned, group-writable local database. Never creates it.
    pub fn with_shared_database(mut self, path: impl Into<PathBuf>) -> Self {
        self.database = Some((path.into(), true));
        self
    }

    /// Read existing candidates but never save credentials supplied to extract.
    /// Explicit library edits via add_password are unaffected.
    pub fn with_temporary_password(mut self) -> Self {
        self.temporary_password = true;
        self
    }

    /// Use a reviewed decoder for this operation, including its catalog.
    pub fn with_encoding(mut self, label: impl Into<String>) -> Self {
        self.encoding = Some(label.into());
        self
    }

    pub fn require_name_decision(mut self) -> Self {
        self.require_name_decision = true;
        self
    }

    fn credential(&self, request: &mut Request, secret: Option<&str>) -> Result<()> {
        if let Some(value) = secret.filter(|s| !s.is_empty()) {
            password(value)?;
            request.password = Some(value.to_owned());
            request.temporary = self.temporary_password;
        }
        Ok(())
    }

    pub fn with_detection(mut self, detection: Detection) -> Self {
        self.detection = detection;
        self.nested_detection = detection;
        self
    }

    pub fn with_nested_detection(mut self, detection: Detection) -> Self {
        self.nested_detection = detection;
        self
    }

    pub fn with_hit_actions(mut self, root: Option<HitAction>, nested: Option<HitAction>) -> Self {
        self.root_action = root;
        self.nested_action = nested;
        self
    }

    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Bound decoded file bytes still owned by one invocation. A service call
    /// conservatively reserves against all writes until its receipt is checked.
    /// This is not an allocation-block quota or a limit on backend scratch files.
    pub fn with_stage_limit(mut self, bytes: u64) -> Self {
        self.stage_remaining = Some(bytes);
        self
    }

    /// Per invocation, including repeated reads and failed attempts.
    /// Decoder, history, and volume-resolution reads are separate.
    pub fn with_scan_read_limit(mut self, bytes: u64) -> Self {
        self.scan_remaining = Some(bytes);
        self
    }

    fn charge_scan(&mut self, bytes: u64) -> Result<()> {
        if let Some(remaining) = &mut self.scan_remaining {
            *remaining = remaining
                .checked_sub(bytes)
                .ok_or_else(|| failure("resource_limit"))?;
        }
        Ok(())
    }

    /// For domain importers that already ruled out a finished product.
    /// Named archives and volume sets go straight to the actual decoder.
    pub async fn inspect(&self, group: &Group) -> Result<Evidence> {
        self.clone().inspect_metered(group).await
    }

    async fn inspect_metered(&mut self, group: &Group) -> Result<Evidence> {
        self.checkpoint().await?;
        if let Some(issue) = &group.category {
            return Err(failure(issue));
        }
        ensure!(!group.paths().is_empty(), "所选卷组为空");
        if group.paths().len() != 1 {
            return Ok(Evidence::Volumes);
        }
        if probe::archive_name(&group.paths()[0]) {
            return Ok(Evidence::Named);
        }
        let path = group.paths()[0].clone();
        let policy = self.detection;
        let limit = self.scan_remaining;
        let (evidence, read) = tokio::task::spawn_blocking(move || -> Result<_> {
            let file = fs::File::open(path)?;
            let size = file.metadata()?.len();
            let meter = crate::scan::ReadBudget::new(limit);
            let evidence = probe::probe(&mut meter.reader(file), size, policy).map_err(|e| {
                if e.get_ref()
                    .is_some_and(|e| e.is::<crate::scan::Exhausted>())
                {
                    problem::classify("resource_limit", Phase::Detecting, false)
                } else {
                    e.into()
                }
            })?;
            Ok((evidence, meter.used()))
        })
        .await??;
        self.charge_scan(read)?;
        match evidence {
            Probe::NoHint => Ok(Evidence::NoHint),
            Probe::Direct => Ok(Evidence::Header),
            Probe::Inspect => {
                let discovery = self.discover(group).await?;
                let coverage = discovery
                    .coverage
                    .ok_or_else(|| failure("protocol_mismatch"))?;
                self.charge_scan(coverage.read_bytes)?;
                Ok(discovery.evidence)
            }
        }
    }

    pub fn with_control(mut self, control: Control) -> Self {
        self.control = Some(control);
        self
    }

    async fn checkpoint(&self) -> Result<()> {
        if let Some(control) = &self.control {
            control.checkpoint().await?;
        }
        Ok(())
    }

    pub fn min_free_bytes(mut self, bytes: u64) -> Self {
        self.min_free_bytes = bytes;
        self
    }

    /// The callback runs inline. It receives no paths, messages or credentials.
    pub fn on_progress(mut self, observer: impl Fn(Progress) + Send + Sync + 'static) -> Self {
        self.observer = Some(Arc::new(observer));
        self
    }

    fn phase(&self, phase: Phase) {
        if let Some(observer) = &self.observer {
            observer(Progress {
                phase,
                depth: self.depth,
                percent: None,
            });
        }
    }

    fn command(&self) -> Result<Command> {
        fs::create_dir_all(&self.state)?;
        let state = self.state.canonicalize()?;
        let mut cmd = Command::new(&self.program);
        if let Some((path, shared)) = &self.database {
            ensure!(
                path.is_absolute(),
                "SmartZip database path must be absolute"
            );
            cmd.arg("--db").arg(path);
            if *shared {
                cmd.arg("--shared-db");
            }
        } else {
            cmd.arg("--db").arg(state.join("history.sqlite"));
        }
        cmd.current_dir(&state)
            .env("HOME", &state)
            .env("XDG_CONFIG_HOME", &state)
            .env("XDG_DATA_HOME", &state)
            .env("XDG_STATE_HOME", &state)
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        Ok(cmd)
    }

    pub async fn add_password(&self, value: &str, source: &str) -> Result<()> {
        password(value)?;
        let mut child = self
            .command()?
            .args(["--no-config", "library"])
            .stdout(Stdio::null())
            .spawn()?;
        let bytes =
            serde_json::to_vec(&serde_json::json!({"op":"add","value":value,"source":source}))?;
        child.stdin.take().unwrap().write_all(&bytes).await?;
        ensure!(child.wait().await?.success(), "未导入密码");
        Ok(())
    }

    /// Run a test or extract into a host-owned private stage. The host owns
    /// admission and publication; only a complete, matching receipt may pass.
    /// Member indices here designate files (not directory expansion).
    pub async fn execute(&self, mut request: Request) -> Result<()> {
        let phase = match request.op {
            Operation::Test => Phase::Verifying,
            Operation::Extract => {
                request.events |= self.control.is_some() || self.observer.is_some();
                Phase::Extracting
            }
            _ => anyhow::bail!("需要测试或解压请求"),
        };
        let (status, report) = self.call(&request).await?;
        check(&report, status.success(), phase)?;
        if report.exit_code != Some(0) {
            return Err(failure("protocol_mismatch"));
        }
        if request.op == Operation::Test {
            return Ok(());
        }
        if report.failed_count != Some(0)
            || !report.archive_results.iter().any(|a| a.written > 0)
            || !report.archive_results.iter().all(|a| {
                matches!(
                    a.status.as_str(),
                    "extracted" | "business_container" | "batch_duplicate"
                )
            })
        {
            return Err(failure("archive_incomplete"));
        }
        if request.catalog_id.is_some() || request.payload.is_some() {
            let root = report
                .selected_root(request.payload.as_deref())
                .map_err(|_| failure("stale_catalog"))?;
            if let Some(id) = &request.catalog_id {
                use crate::CatalogSelection;
                let selection = request
                    .members
                    .as_deref()
                    .map_or(CatalogSelection::Whole, CatalogSelection::Files);
                root.verify_selection(id, selection)
                    .map_err(|_| failure("stale_catalog"))?;
            }
        }
        Ok(())
    }

    async fn call(&self, request: &Request) -> Result<(std::process::ExitStatus, Report)> {
        self.checkpoint().await?;
        request.validate()?;
        let mut bytes = request.encode().map_err(|_| failure("resource_limit"))?;
        let mut cmd = self.command()?;
        if let Some(out) = request.output.as_ref().filter(|p| p.is_dir()) {
            cmd.env("TMPDIR", out);
        }
        cmd.process_group(0).args(["--no-config", "service"]);
        let control = self.control.as_ref().filter(|_| request.events);
        if control.is_some() {
            cmd.arg("--controlled");
            bytes.push(b'\n');
        }
        let mut worker = Worker(
            cmd.stdout(Stdio::piped())
                .spawn()
                .map_err(|_| failure("backend_unavailable"))?,
        );
        let child = &mut worker.0;
        let mut input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let result: Result<Report> = async {
            input.write_all(&bytes).await?;
            drop(bytes);
            let session = control::Session::default();
            let report = if let Some(control) = control {
                tokio::select! {
                    report=self.events(stdout,&session)=>report?,
                    ()=session.drive(control,input)=>unreachable!(),
                }
            } else if request.events {
                drop(input);
                self.events(stdout, &session).await?
            } else {
                drop(input);
                let mut response = Vec::new();
                stdout
                    .take(MAX_REPORT + 1)
                    .read_to_end(&mut response)
                    .await?;
                ensure!(response.len() as u64 <= MAX_REPORT, "SmartZip 成员清单过大");
                tokio::task::spawn_blocking(move || serde_json::from_slice(&response))
                    .await?
                    .context("SmartZip 没有返回有效报告")?
            };
            Ok(report)
        }
        .await;
        // Even a truncated or malformed stream must not leave a writer
        // running while the caller rolls the private directory back.
        if result.is_err() {
            worker.kill_group();
        }
        let status = worker.0.wait().await?;
        self.checkpoint().await?;
        Ok((status, result?))
    }

    async fn events(
        &self,
        stdout: impl tokio::io::AsyncRead + Unpin,
        session: &control::Session,
    ) -> Result<Report> {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        let mut current = Progress {
            phase: Phase::Detecting,
            depth: self.depth,
            percent: None,
        };
        let mut result = None;
        loop {
            line.clear();
            let len = (&mut reader)
                .take(MAX_REPORT + 1)
                .read_until(b'\n', &mut line)
                .await?;
            if len == 0 {
                break;
            }
            ensure!(
                len as u64 <= MAX_REPORT && result.is_none(),
                "SmartZip 事件流无效"
            );
            let e: Event = if len > 65536 {
                let bytes = std::mem::take(&mut line);
                tokio::task::spawn_blocking(move || serde_json::from_slice(&bytes)).await?
            } else {
                serde_json::from_slice(&line)
            }
            .context("SmartZip 事件无效")?;
            let next = match e.event.as_str() {
                "control" => {
                    if let (Some(control), Some("paused"), Some(seq)) =
                        (&self.control, e.state.as_deref(), e.sequence)
                    {
                        session.acknowledge(control, seq);
                    }
                    continue;
                }
                "result" => {
                    result = Some(e.result.context("SmartZip 没有返回有效报告")?);
                    continue;
                }
                "phase" => Progress {
                    phase: e.phase.context("SmartZip 缺少阶段")?,
                    depth: self.depth
                        + e.depth
                            .filter(|n| *n <= self.limits.depth)
                            .context("SmartZip 层数无效")?,
                    percent: None,
                },
                "progress" => Progress {
                    percent: e.percent.map(|p| p.clamp(0., 100.) as u8),
                    ..current
                },
                _ => continue,
            };
            if next != current {
                current = next;
                if let Some(observer) = &self.observer {
                    observer(next);
                }
            }
        }
        result.context("SmartZip 没有返回有效报告")
    }

    pub async fn groups(&self, paths: &[PathBuf]) -> Result<Vec<Group>> {
        if let [path] = paths {
            if !probe::archive_name(path) {
                return Ok(vec![Group {
                    inputs: vec![path.clone()],
                    category: None,
                }]);
            }
        }
        self.authorized_groups(paths).await
    }

    async fn authorized_groups(&self, paths: &[PathBuf]) -> Result<Vec<Group>> {
        ensure!(!paths.is_empty(), "请选择文件");
        if paths.len() > 1 {
            self.phase(Phase::Grouping);
        }
        let (status, report) = self
            .call(&Request::selected(Operation::Groups, paths.to_vec()))
            .await?;
        check(&report, status.success(), Phase::Grouping)?;
        let mut unmatched: HashSet<_> = paths.iter().collect();
        ensure!(
            unmatched.len() == paths.len()
                && report
                    .groups
                    .iter()
                    .all(|g| !g.inputs.is_empty() && g.inputs.iter().all(|p| unmatched.remove(p)))
                && unmatched.is_empty(),
            "SmartZip 分组与所选文件不一致"
        );
        Ok(report.groups)
    }

    /// Request complete discovery even when an automatic probe would stop early.
    pub async fn discover(&self, group: &Group) -> Result<Discovery> {
        self.phase(Phase::Detecting);
        let mut request = group.request(Operation::Detect)?;
        request.rules.root_scan = Some(ScanScope::Deep);
        request.rules.max_scan_read_bytes = self.scan_remaining;
        let (status, report) = self.call(&request).await?;
        let success = status.success();
        if success && report.status == "not_found" {
            return Ok(Discovery {
                coverage: report.scan_coverage,
                evidence: Evidence::NotDetected,
                payloads: vec![],
            });
        }
        check(&report, success, Phase::Detecting)?;
        let format = report
            .detected_format
            .as_ref()
            .and_then(|v| v["Unknown"].as_str());
        // 7-Zip can open bare executable sections; an actual payload takes precedence.
        let evidence = if report.payloads.is_empty()
            && matches!(format, Some("pe" | "elf" | "macho" | "coff" | "te"))
        {
            Evidence::NotDetected
        } else {
            Evidence::Detected
        };
        Ok(Discovery {
            coverage: report.scan_coverage,
            evidence,
            payloads: report.payloads,
        })
    }

    /// Decode a group inside a fresh directory below an existing parent.
    /// Failed attempts never become a source for a retry.
    pub async fn extract(
        &self,
        group: &Group,
        parent: &Path,
        secret: Option<&str>,
        options: Extraction<'_>,
    ) -> Result<Delivery> {
        self.clone()
            .decode(group, parent, secret, options, false)
            .await
    }

    async fn decode(
        &mut self,
        group: &Group,
        parent: &Path,
        secret: Option<&str>,
        options: Extraction<'_>,
        group_outputs: bool,
    ) -> Result<Delivery> {
        let recursive = options.traversal == Traversal::Recursive;
        ensure!(
            recursive || (options.keep_extensions.is_empty() && !options.keep_nested),
            "单层解包不接受递归保留策略"
        );
        let nested_layer = self.depth != 0;
        let charge_nested = nested_layer || (recursive && self.limits.depth > 0);
        self.limits.check(charge_nested)?;
        ensure!(self.stage_remaining != Some(0), failure("resource_limit"));
        let mut request = group.request(Operation::Extract)?;
        let bound = options.target.bind(&mut request)?;
        ensure!(
            parent.canonicalize()? == parent,
            "解压目录包含链接或相对路径"
        );
        let stage = tempfile::Builder::new()
            .prefix("expanded-")
            .tempdir_in(parent)?;
        request.output = Some(stage.path().to_owned());
        self.credential(&mut request, secret)?;
        request.rules = Rules {
            min_free_bytes: Some(self.min_free_bytes),
            reject_links: Some(true),
            root_scan: scan(self.detection),
            root_action: if nested_layer {
                self.nested_action
            } else {
                self.root_action
            },
            nested_action: if recursive { self.nested_action } else { None },
            nested_scan: recursive.then(|| scan(self.nested_detection)).flatten(),
            group_outputs,
            require_name_decision: self.require_name_decision,
            encoding: match options.target {
                Target::Members { catalog, .. } => catalog.encoding.clone(),
                _ => self.encoding.clone(),
            },
            recursive,
            max_files: Some(self.limits.files),
            max_scan_read_bytes: self.scan_remaining,
            max_depth: recursive.then_some(self.limits.depth),
            max_output_bytes: self
                .limits
                .bytes
                .into_iter()
                .chain(self.stage_remaining)
                .min(),
            nested_layer,
            max_nested_candidates: charge_nested.then_some(self.limits.nested),
            layout: Some(
                match options.layout {
                    Layout::Raw => "raw",
                    Layout::Smart => "smart",
                }
                .into(),
            ),
            keep_extensions: options
                .keep_extensions
                .iter()
                .map(|s| s.to_string())
                .collect(),
            keep_nested: recursive.then_some(options.keep_nested),
            ..Default::default()
        };
        request.events = self.observer.is_some() || self.control.is_some();
        self.phase(Phase::Detecting);
        let (status, report) = self.call(&request).await?;
        let success = status.success();
        // Charge *before* returning a password challenge. The abandoned
        // attempt may already have produced some unencrypted members.
        if let Some(usage) = report.usage {
            let opened = report
                .archive_results
                .iter()
                .filter(|a| (nested_layer || a.candidate.depth > 0) && a.status == "extracted")
                .count();
            ensure!(
                usage.nested_candidates >= opened,
                "解包候选用量少于已打开数量"
            );
            self.charge_scan(usage.scan_read_bytes)?;
            self.limits.charge(usage)?;
        } else if success
            || report
                .categories()
                .any(|c| ArchivePassword::category(c).is_some())
        {
            return Err(failure("protocol_mismatch"));
        }
        check(&report, success, Phase::Extracting)?;
        self.phase(Phase::Verifying);
        bound.verify(&report)?;
        ensure!(
            report.output_groups.is_some() == group_outputs,
            "SmartZip 分组回执不完整"
        );
        let deepest = if recursive { self.limits.depth } else { 0 };
        ensure!(
            report
                .archive_results
                .iter()
                .all(|archive| archive.candidate.depth <= deepest),
            "解包结果超过指定层数"
        );
        let raw = !recursive && options.layout == Layout::Raw;
        let inputs = group.inputs.clone();
        let delivery =
            tokio::task::spawn_blocking(move || manifest(stage, report, raw, &inputs)).await??;
        if let Some(remaining) = &mut self.stage_remaining {
            *remaining = remaining
                .checked_sub(delivery.staged_bytes)
                .ok_or_else(|| failure("resource_limit"))?;
        }
        self.checkpoint().await?;
        Ok(delivery)
    }
}

fn password(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= 2048 && !value.contains(['\n', '\r', '\0']),
        "需要单行密码"
    );
    Ok(())
}

fn output_dir<'a>(target: &Path, archive: &'a Archive) -> Result<&'a Path> {
    let dir = archive.output.as_deref().context("缺少解压根目录")?;
    ensure!(
        dir.starts_with(target) && dir.is_dir() && dir.canonicalize()? == dir,
        "解压根目录无效"
    );
    Ok(dir)
}

// A range belongs to a physical file, not an output directory. Validate
// sibling findings together, including carriers in a recursive delivery.
fn verify_sources(archives: &[Archive], inputs: &[PathBuf], target: &Path) -> Result<()> {
    let mut ranges: HashMap<&Path, Vec<(u64, Option<u64>)>> = HashMap::new();
    for archive in archives.iter().filter(|a| a.status == "extracted") {
        let c = &archive.candidate;
        // A spanned ZIP may open via its last volume, not its first.
        ensure!(archive.volumes.contains(&c.path), "归档入口与分卷不一致");
        if c.depth == 0 {
            ensure!(archive.volumes == inputs, "归档来源与所选文件不一致");
        }
        if c.source.as_deref() == Some("EmbeddedFinding") {
            ensure!(
                archive.volumes.len() == 1
                    && (c.depth == 0
                        || c.path.starts_with(target) && c.path.canonicalize()? == c.path),
                "内嵌归档载体无效"
            );
            ranges.entry(&c.path).or_default().push((
                c.embedded_offset.context("缺少内嵌归档起点")?,
                c.embedded_size,
            ));
        } else {
            let source = if c.depth == 0 {
                "RootInput"
            } else {
                "ExtractedFile"
            };
            ensure!(
                c.source.as_deref() == Some(source)
                    && c.embedded_offset.is_none()
                    && c.embedded_size.is_none(),
                "归档来源无效"
            );
        }
    }
    for (input, mut spans) in ranges {
        let meta = input.symlink_metadata()?;
        ensure!(meta.is_file(), "载体不是普通文件");
        spans.sort_unstable();
        let single = spans.len() == 1;
        let mut end = 0;
        for (start, size) in spans {
            ensure!(start >= end, "内嵌归档范围重叠");
            end = match size {
                Some(size) => start.checked_add(size),
                None if single => Some(meta.len()),
                None => None,
            }
            .filter(|&end| end > start && end <= meta.len())
            .context("内嵌归档范围无效")?;
        }
    }
    Ok(())
}

fn embedded_roots(target: &Path, roots: &[&Archive]) -> Result<HashSet<PathBuf>> {
    let mut dirs = HashSet::new();
    for archive in roots {
        ensure!(
            archive.candidate.source.as_deref() == Some("EmbeddedFinding"),
            "多个解压根必须来自同一输入文件"
        );
        let dir = output_dir(target, archive)?;
        ensure!(
            dir != target && dirs.insert(dir.to_owned()),
            "内嵌归档输出目录冲突"
        );
    }
    ensure!(
        dirs.iter()
            .all(|dir| !dir.ancestors().skip(1).any(|p| dirs.contains(p))),
        "内嵌归档输出目录重叠"
    );
    Ok(dirs)
}

fn manifest(
    stage: tempfile::TempDir,
    report: Report,
    raw: bool,
    inputs: &[PathBuf],
) -> Result<Delivery> {
    let target = stage.path();
    let task = report
        .task_id
        .filter(|s| !s.is_empty())
        .context("缺少解压任务标识")?;
    ensure!(report.failed_count == Some(0), "解压未全部完成");
    let roots: Vec<_> = report
        .archive_results
        .iter()
        .filter(|a| a.candidate.depth == 0)
        .collect();
    ensure!(!roots.is_empty(), "缺少解压根归档");
    ensure!(
        !raw || roots.len() == report.archive_results.len(),
        "需要恰好一层归档"
    );
    verify_sources(&report.archive_results, inputs, target)?;
    let mut root = target.to_owned();
    let embedded = if let [single] = roots.as_slice() {
        if raw {
            root = output_dir(target, single)?.to_owned();
        }
        None
    } else {
        Some(embedded_roots(target, &roots)?)
    };
    // Child inputs must belong to the delivered tree. Whether they remain
    // on disk and whether the receiver wants them are separate engine facts.
    let child_sources: HashSet<_> = report
        .archive_results
        .iter()
        .filter(|a| a.candidate.depth > 0 && a.status == "extracted")
        .flat_map(|a| std::iter::once(&a.candidate.path).chain(&a.volumes))
        .cloned()
        .collect();
    let mut files = Vec::new();
    let mut listed = HashMap::new();
    let mut expected = HashSet::new();
    for mut archive in report.archive_results {
        if archive.candidate.depth > 0
            && matches!(
                archive.status.as_str(),
                "business_container" | "batch_duplicate"
            )
            && archive.written == 0
            && archive.manifest.as_ref().is_none_or(Vec::is_empty)
        {
            continue;
        }
        ensure!(archive.status == "extracted", "压缩包未完整展开");
        let depth = archive.candidate.depth;
        if depth > 0 {
            ensure!(
                archive
                    .volumes
                    .iter()
                    .all(|p| listed.get(p) == Some(&(depth - 1))),
                "嵌套来源不在上层解压清单中"
            );
        }
        let members = archive.manifest.take().context("缺少解压清单")?;
        let base = if let Some(dirs) = &embedded {
            let output = output_dir(target, &archive)?;
            if archive.candidate.depth > 0 {
                let owner = output
                    .ancestors()
                    .find(|p| dirs.contains(*p))
                    .context("嵌套输出不属于任何内嵌归档")?;
                ensure!(
                    archive.candidate.path.starts_with(owner)
                        && archive.volumes.iter().all(|p| p.starts_with(owner)),
                    "嵌套归档跨越解压根目录"
                );
            }
            output
        } else {
            root.as_path()
        };
        let mut written = 0;
        for m in members {
            if m.status == "filtered" {
                ensure!(
                    !m.deliver && !m.present && m.output.is_none(),
                    "未选中成员被写出"
                );
                continue;
            }
            let path = m.output.context("解压成员缺少实际位置")?;
            let relative = path.strip_prefix(base).context("成员超出解压目录")?;
            ensure!(
                relative
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
                    && (!raw || relative == m.original),
                "路径超出解压目录或布局已变化"
            );
            if m.status == "directory" {
                ensure!(!m.deliver && m.present && path.is_dir(), "缺少清单目录");
                continue;
            }
            ensure!(m.status == "written", "有未确认写入的解压成员");
            written += 1;
            ensure!(
                listed.insert(path.clone(), depth).is_none(),
                "重复的解压成员"
            );
            ensure!(
                m.deliver || child_sources.contains(&path),
                "无来源的中间成员"
            );
            ensure!(!m.deliver || m.present, "待交付成员已被清理");
            if m.present {
                expected.insert(path.clone());
            }
            if m.deliver {
                files.push((path, m.index));
            }
        }
        ensure!(written == archive.written, "SmartZip 成员清单不完整");
    }
    ensure!(!files.is_empty(), "没有可交付的解压结果");
    let actual = verify_tree(target, expected)?;
    if let Some(usage) = report.usage {
        ensure!(
            usage.files >= actual.files && usage.bytes >= actual.bytes,
            "解包用量少于实际产物"
        );
    }
    let groups = report
        .output_groups
        .map(|groups| traversal::resolve_groups(groups, &files))
        .transpose()?;
    Ok(Delivery {
        staged_bytes: actual.bytes,
        stage,
        groups,
        task,
        root,
        files,
    })
}

fn verify_tree(target: &Path, mut expected: HashSet<PathBuf>) -> Result<Usage> {
    let mut usage = Usage::default();
    let mut stack = vec![target.to_owned()];
    while let Some(dir) = stack.pop() {
        for item in dir.read_dir()? {
            let entry = item?;
            let path = entry.path();
            let meta = path.symlink_metadata()?;
            usage.files = usage.files.checked_add(1).context("成员数溢出")?;
            if meta.is_dir() {
                stack.push(path);
            } else {
                usage.bytes = usage
                    .bytes
                    .checked_add(meta.len())
                    .context("解包大小溢出")?;
                let relative = path.strip_prefix(target)?;
                ensure!(
                    meta.is_file(),
                    "解压结果含链接或特殊文件：{}",
                    relative.display()
                );
                ensure!(
                    meta.nlink() == 1,
                    "解压结果含硬链接：{}",
                    relative.display()
                );
                ensure!(
                    expected.remove(&path),
                    "解压清单未报告成员：{}",
                    relative.display()
                );
            }
        }
    }
    ensure!(expected.is_empty(), "解压结果缺少清单成员");
    Ok(usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_is_layer_local_and_never_substitutes_for_a_report() -> Result<()> {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let events = seen.clone();
        let mut client = Client::new(".").on_progress(move |p| events.lock().unwrap().push(p));
        client.depth = 1;
        let frames = br#"{"event":"phase","phase":"extracting","depth":1}
{"event":"progress","percent":32.6}
{"event":"progress","percent":32.8}
{"event":"phase","phase":"finalizing","depth":1}
"#;
        let rt = tokio::runtime::Builder::new_current_thread().build()?;
        assert!(rt
            .block_on(client.events(&frames[..], &control::Session::default()))
            .is_err());
        let actual = seen.lock().unwrap();
        assert_eq!(actual.len(), 3);
        assert_eq!(
            actual[1],
            Progress {
                phase: Phase::Extracting,
                percent: Some(32),
                depth: 2
            }
        );
        assert_eq!(actual[2].percent, None);
        drop(actual);
        let result = br#"{"event":"result","result":{"status":"completed"}}"#;
        assert_eq!(
            rt.block_on(client.events(&result[..], &control::Session::default()))?
                .status,
            "completed"
        );
        Ok(())
    }

    fn report(stage: &Path) -> Report {
        serde_json::from_value(serde_json::json!({
            "status":"completed", "task_id":"test", "failed_count":0,
            "archive_results":[{
                "candidate":{"path":"input","depth":0,"source":"RootInput"},"volumes":["input"],
                "output":stage, "status":"extracted", "written":1,
                "manifest":[{
                    "original":"entry", "output":stage.join("entry"),
                    "index":0, "status":"written", "present":true, "deliver":true
                }]
            }]
        }))
        .unwrap()
    }

    #[test]
    fn only_independent_embedded_roots_share_a_delivery() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let input = tmp.path().join("input");
        fs::write(&input, [0; 100])?;
        for invalid in [
            "valid",
            "multiple inputs",
            "different file",
            "extra volume",
            "ordinary root",
            "missing offset",
            "unknown size",
            "empty range",
            "overlap",
            "past end",
            "overflow",
            "same directory",
            "nested directory",
            "swapped files",
            "partial",
            "renamed",
            "missing",
            "unlisted",
            "nested output",
        ] {
            let stage = tempfile::tempdir_in(tmp.path())?;
            let target = stage.path().to_owned();
            let mut data = report(&target);
            data.archive_results.clear();
            for n in [1, 0] {
                let dir = target.join(n.to_string());
                fs::create_dir(&dir)?;
                fs::write(dir.join("entry"), [n])?;
                let mut root = report(&dir).archive_results.pop().unwrap();
                root.candidate.path = input.clone();
                root.candidate.source = Some("EmbeddedFinding".into());
                root.candidate.embedded_offset = Some(u64::from(n) * 50);
                root.candidate.embedded_size = Some(50);
                root.volumes = vec![input.clone()];
                data.archive_results.push(root);
            }
            let mut carrier = std::slice::from_ref(&input);
            let [a, b] = data.archive_results.as_mut_slice() else {
                unreachable!()
            };
            match invalid {
                "valid" => (),
                "multiple inputs" => carrier = &[],
                "different file" => a.candidate.path = tmp.path().join("unselected"),
                "extra volume" => a.volumes.push(tmp.path().join("other")),
                "ordinary root" => a.candidate.source = Some("RootInput".into()),
                "missing offset" => a.candidate.embedded_offset = None,
                "unknown size" => a.candidate.embedded_size = None,
                "empty range" => a.candidate.embedded_size = Some(0),
                "overlap" => a.candidate.embedded_offset = Some(49),
                "past end" => a.candidate.embedded_size = Some(51),
                "overflow" => a.candidate.embedded_size = Some(u64::MAX),
                "same directory" => a.output = b.output.clone(),
                "nested directory" => {
                    let nested = target.join("0/nested");
                    fs::rename(target.join("1"), &nested)?;
                    a.manifest.as_mut().unwrap()[0].output = Some(nested.join("entry"));
                    a.output = Some(nested);
                }
                "swapped files" => std::mem::swap(&mut a.manifest, &mut b.manifest),
                "partial" => a.written += 1,
                "renamed" => a.manifest.as_mut().unwrap()[0].original = "other".into(),
                "missing" => fs::remove_file(target.join("0/entry"))?,
                "unlisted" => fs::write(target.join("extra"), b"x")?,
                "nested output" => a.candidate.depth = 1,
                _ => unreachable!(),
            }
            let delivery = manifest(stage, data, true, carrier);
            if invalid == "valid" {
                let delivery = delivery?;
                assert_eq!(delivery.root, target);
                assert_eq!(delivery.files.len(), 2);
            } else {
                assert!(delivery.is_err(), "{invalid}");
                assert!(!target.exists());
            }
        }
        Ok(())
    }

    #[test]
    fn nested_carriers_are_verified_but_not_published() -> Result<()> {
        for mode in [
            "retained",
            "removed",
            "removed_but_present",
            "outside_range",
            "wrong_source",
            "retained_but_missing",
            "link",
            "extra",
            "missing",
        ] {
            let stage = tempfile::tempdir()?;
            let root = stage.path();
            let input = root.join("entry");
            let leaf = root.join("page");
            let mut data = report(root);
            let inner = &mut data.archive_results[0].manifest.as_mut().unwrap()[0];
            inner.deliver = false;
            inner.present = !matches!(mode, "removed" | "removed_but_present");
            data.archive_results
                .push(serde_json::from_value(serde_json::json!({
                    "candidate":{"path":input, "depth":1, "source":"ExtractedFile"},"volumes":[input],
                    "output":root, "status":"extracted", "written":1,
                    "manifest":[{"original":"page","output":leaf,"status":"written", "present":true, "deliver":true}]
                }))?);
            if mode != "missing" {
                fs::write(&leaf, b"page")?;
            }
            match mode {
                "removed" | "retained_but_missing" => (),
                "link" => std::os::unix::fs::symlink(&leaf, &input)?,
                "extra" => fs::write(root.join("unlisted"), b"extra")?,
                _ => fs::write(input, b"carrier")?,
            }
            if mode == "outside_range" {
                let candidate = &mut data.archive_results[1].candidate;
                candidate.source = Some("EmbeddedFinding".into());
                candidate.embedded_offset = Some(10);
                candidate.embedded_size = Some(1);
            }
            if mode == "wrong_source" {
                data.archive_results[0].candidate.path = "other".into();
                data.archive_results[0].volumes = vec!["other".into()];
            }
            let result = manifest(stage, data, false, &["input".into()]);
            if matches!(mode, "retained" | "removed") {
                assert_eq!(result?.files, [(leaf, None)]);
            } else {
                assert!(result.is_err(), "{mode}");
            }
        }
        Ok(())
    }

    #[test]
    fn only_verified_delivery_can_be_kept() -> Result<()> {
        let parent = tempfile::tempdir()?;
        for invalid in [
            "missing", "extra", "symlink", "hardlink", "partial", "renamed", "valid",
        ] {
            let stage = tempfile::tempdir_in(parent.path())?;
            let path = stage.path().to_path_buf();
            let input = path.join("entry");
            let mut data = report(&path);
            fs::write(&input, b"fixture")?;
            match invalid {
                "missing" => fs::remove_file(input)?,
                "extra" => fs::write(path.join("extra"), b"")?,
                "symlink" => {
                    fs::remove_file(&input)?;
                    std::os::unix::fs::symlink("missing", input)?;
                }
                "hardlink" => fs::hard_link(input, parent.path().join("outside"))?,
                "partial" => data.failed_count = Some(1),
                "renamed" => {
                    data.archive_results[0].manifest.as_mut().unwrap()[0].original = "other".into()
                }
                _ => {}
            }
            let delivery = manifest(stage, data, true, &["input".into()]);
            if invalid == "valid" {
                assert_eq!(delivery?.keep(), path);
                assert_eq!(fs::read(path.join("entry"))?, b"fixture");
            } else {
                assert!(delivery.is_err(), "{invalid}");
                assert!(!path.exists(), "{invalid}");
            }
        }
        Ok(())
    }

    #[test]
    fn missing_parts_take_precedence_over_an_uncertain_password() {
        let mut report: Report = serde_json::from_value(serde_json::json!({
            "status":"failed", "exit_code":1,
            "files":[{"password_status":"rejected","missing_volumes":[]},
                     {"password_status":"indeterminate","missing_volumes":["x.002"]}]
        }))
        .unwrap();
        let next = |r: &Report| {
            check(r, false, Phase::Verifying)
                .unwrap_err()
                .downcast_ref::<ServiceFailure>()
                .unwrap()
                .next
        };
        assert_eq!(next(&report), NextStep::SelectVolumes);
        report.files.pop();
        assert_eq!(next(&report), NextStep::ProvidePassword);
    }

    #[test]
    fn structured_member_challenge_is_not_a_format_fallback() {
        let mut data = report(Path::new("out"));
        data.archive_results[0]
            .member_failures
            .push(crate::Issue { category: None });
        data.category = Some("backend_error".into());
        for (category, expected) in [
            ("password_required", ArchivePassword::Required),
            ("wrong_password", ArchivePassword::Wrong),
            ("password_indeterminate", ArchivePassword::Indeterminate),
        ] {
            data.archive_results[0].member_failures[0].category = Some(category.into());
            let error = check(&data, false, Phase::Extracting).unwrap_err();
            let problem = error.downcast_ref::<ServiceFailure>().unwrap();
            assert_eq!(
                (problem.phase, problem.scope, problem.next),
                (
                    Phase::CheckingPassword,
                    Scope::Member,
                    NextStep::ProvidePassword
                )
            );
            assert!(error.is::<ArchivePassword>());
            assert_eq!(error.downcast_ref::<ArchivePassword>(), Some(&expected));
            assert_eq!(failure(category).to_string(), expected.to_string());
        }
    }
}
