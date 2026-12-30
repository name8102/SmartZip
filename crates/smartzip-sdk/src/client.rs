//! A supervised, selection-scoped SmartZip workflow. Every attempt owns
//! its staging directory until a verified delivery is explicitly retained.
//! Dropping the future kills the worker; dropping a delivery rolls it back.
mod control;
use crate::probe::{self, Detection, Probe};
use crate::{Archive, Group, Operation, Report, Request, Rules};
use anyhow::{ensure, Context, Result};
pub use control::{Control, State};
use std::{
    collections::HashSet,
    fs,
    future::Future,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
};

const MAX_REPORT: u64 = 128 << 20;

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
        f.write_str(match self {
            Self::Required => "压缩包需要密码",
            Self::Wrong => "压缩包密码不正确",
            Self::Indeterminate => "无法验证密码或加密数据，请核对密码和文件完整性",
        })
    }
}
impl std::error::Error for ArchivePassword {}

fn failure(category: &str) -> anyhow::Error {
    if let Some(error) = ArchivePassword::category(category) {
        return error.into();
    }
    let message = match category {
        "incomplete_volumes" => "分卷不完整，请一起选择所有分卷",
        "ambiguous_volumes" => "分卷顺序不明确，请检查选择的文件",
        "corrupt_archive" => "压缩包损坏或下载不完整",
        "unsupported_method" | "unsupported_format" => "未发现可解压的归档或不支持此格式",
        "unsafe_path" => "压缩包包含不安全的路径或链接",
        "resource_limit" | "no_space" => "解压超出容量或成员数量限制",
        "backend_unavailable" => "SmartZip 解码器不可用",
        "permission_denied" => "SmartZip 无权读取来源或写入解压目录",
        "io" => "SmartZip 读写失败，请检查来源和解压目录",
        "name_too_long" => "解压后的文件名太长",
        "output_conflict" => "解压目录存在同名文件",
        "cancelled" => "解压已取消",
        _ => "SmartZip 未完成任务，请检查压缩包及可用空间",
    };
    anyhow::anyhow!(message)
}

fn check(report: &Report, success: bool, expected: &str) -> Result<()> {
    if success && report.status == expected {
        return Ok(());
    }
    // Do not expose raw diagnostics: the request can contain credentials.
    if let Some(error) = report.categories().find_map(ArchivePassword::category) {
        return Err(error.into());
    }
    Err(failure(report.categories().next().unwrap_or_default()))
}

/// Ordered physical inputs for one logical archive. Only SmartZip groups them.
impl Group {
    pub fn paths(&self) -> &[PathBuf] {
        &self.inputs
    }
    fn request(&self, op: Operation) -> Result<Request> {
        if let Some(issue) = &self.category {
            return Err(failure(issue));
        }
        Ok(Request::selected(op, self.paths().to_vec()))
    }
}

#[derive(Clone, Copy)]
pub enum Mode<'a> {
    /// Expand archive trees, retaining domain containers for their consumer.
    Recursive { keep: &'a [&'a str] },
    /// Expand exactly one intact layer; the consumer decides if it is a wrapper.
    Layer,
}

#[must_use = "Retain the delivery only after publication succeeds"]
pub struct Delivery {
    stage: tempfile::TempDir,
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
    min_free_bytes: u64,
    detection: Detection,
    temporary_password: bool,
}

impl Client {
    /// State is private to this caller. The worker uses history.sqlite
    /// here; its executable defaults to smartzip or the SMARTZIP override.
    pub fn new(state: impl Into<PathBuf>) -> Self {
        Self {
            state: state.into(),
            observer: None,
            control: None,
            depth: 0,
            min_free_bytes: 1 << 30,
            detection: Detection::Auto,
            temporary_password: false,
        }
    }

    /// Read existing candidates but never save credentials supplied to extract.
    /// Explicit library edits via add_password are unaffected.
    pub fn with_temporary_password(mut self) -> Self {
        self.temporary_password = true;
        self
    }

    pub fn with_detection(mut self, detection: Detection) -> Self {
        self.detection = detection;
        self
    }

    /// For domain importers that already ruled out a finished product.
    /// Named archives and volume sets go straight to the actual decoder.
    pub async fn is_archive(&self, group: &Group) -> Result<bool> {
        self.checkpoint().await?;
        if group.paths().len() != 1
            || group.category.is_some()
            || probe::archive_name(&group.paths()[0])
        {
            return Ok(true);
        }
        let path = group.paths()[0].clone();
        let policy = self.detection;
        let evidence = tokio::task::spawn_blocking(move || {
            let mut file = fs::File::open(path)?;
            let size = file.metadata()?.len();
            probe::probe(&mut file, size, policy)
        })
        .await??;
        match evidence {
            Probe::NoHint => Ok(false),
            Probe::Direct => Ok(true),
            Probe::Inspect => self.detect(group).await,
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
        let mut cmd =
            Command::new(std::env::var_os("SMARTZIP").unwrap_or_else(|| "smartzip".into()));
        cmd.current_dir(&state)
            .env("HOME", &state)
            .env("XDG_CONFIG_HOME", &state)
            .env("XDG_DATA_HOME", &state)
            .env("XDG_STATE_HOME", &state)
            .arg("--db")
            .arg(state.join("history.sqlite"))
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

    async fn call(&self, request: Request) -> Result<(bool, Report)> {
        self.checkpoint().await?;
        let mut bytes = request.encode()?;
        let mut cmd = self.command()?;
        if let Some(out) = request.output {
            cmd.env("TMPDIR", out);
        }
        cmd.arg("service");
        let control = self.control.as_ref().filter(|_| request.events);
        if control.is_some() {
            cmd.arg("--controlled");
            bytes.push(b'\n');
        }
        let mut child = cmd
            .stdout(Stdio::piped())
            .spawn()
            .context("无法启动 SmartZip")?;
        let mut input = child.stdin.take().unwrap();
        input.write_all(&bytes).await?;
        let stdout = child.stdout.take().unwrap();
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
        let status = child.wait().await?;
        self.checkpoint().await?;
        Ok((status.success(), report))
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
                        + e.depth.filter(|n| *n <= 16).context("SmartZip 层数无效")?,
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
        ensure!(!paths.is_empty(), "请选择文件");
        if let [path] = paths {
            return Ok(vec![Group {
                inputs: vec![path.clone()],
                category: None,
            }]);
        }
        self.phase(Phase::Grouping);
        let (success, report) = self
            .call(Request::selected(Operation::Groups, paths.to_vec()))
            .await?;
        check(&report, success, "completed")?;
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

    /// A negative probe alone permits automatic callers to keep a loose file.
    pub async fn detect(&self, group: &Group) -> Result<bool> {
        self.phase(Phase::Detecting);
        let (success, report) = self.call(group.request(Operation::Detect)?).await?;
        if success && report.status == "not_found" {
            return Ok(false);
        }
        check(&report, success, "detected")?;
        // Executable section tables are also readable by 7-Zip. An actual
        // embedded archive has its own format and remains a positive result.
        let format = report
            .detected_format
            .as_ref()
            .and_then(|v| v["Unknown"].as_str());
        Ok(!matches!(
            format,
            Some("pe" | "elf" | "macho" | "coff" | "te")
        ))
    }

    /// Peel a chain of single logical payloads, not every archive found in a
    /// product tree. Each layer may be split or embedded and has to commit
    /// before becoming a source. A negative root probe leaves no output.
    pub async fn unpack_wrappers(
        &self,
        inputs: &[PathBuf],
        out: &Path,
        secret: Option<&str>,
        on_challenge: impl Future<Output = Result<Option<String>>>,
        force: bool,
        discard: impl Fn(&Path) -> bool,
    ) -> Result<bool> {
        let mut paths = inputs.to_vec();
        let mut previous = None;
        let mut secret = secret.filter(|s| !s.is_empty()).map(str::to_owned);
        let mut fallback = Some(on_challenge);
        let parent = out.parent().context("缺少解压暂存目录")?;
        fs::create_dir_all(parent)?;
        ensure!(!out.try_exists()?, "预览解压目录已存在");
        let mut layer = self.clone();
        for depth in 0..=16 {
            layer.depth = depth;
            if paths.is_empty() || paths.iter().any(|p| p.parent() != paths[0].parent()) {
                ensure!(!force || depth != 0, "请选择一个完整归档或同一组分卷");
                break;
            }
            let groups = layer.groups(&paths).await?;
            let [group] = groups.as_slice() else {
                ensure!(!force || depth != 0, "请选择一个完整归档或同一组分卷");
                if let Some(issue) = groups.iter().find_map(|g| g.category.as_deref()) {
                    return Err(failure(issue));
                }
                break;
            };
            if !(force && depth == 0) && !layer.is_archive(group).await? {
                break;
            }
            ensure!(depth < 16, "归档包装层数过多");
            let delivery = loop {
                match layer
                    .extract(group, parent, secret.as_deref(), Mode::Layer)
                    .await
                {
                    Ok(delivery) => break delivery,
                    Err(error) if error.is::<ArchivePassword>() && secret.is_none() => {
                        let Some(fetch) = fallback.take() else {
                            return Err(error);
                        };
                        layer.phase(Phase::CheckingPassword);
                        let Some(value) = fetch.await? else {
                            return Err(error);
                        };
                        secret = Some(value);
                    }
                    Err(error) => return Err(error),
                }
            };
            paths.clear();
            for (path, _) in delivery.files {
                if discard(&path) {
                    fs::remove_file(path)?;
                } else {
                    paths.push(path);
                }
            }
            ensure!(!paths.is_empty(), "压缩包内没有可用文件");
            previous = Some((delivery.stage, delivery.root));
        }
        self.checkpoint().await?;
        if let Some((_stage, root)) = previous {
            fs::rename(root, out)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Decode a group inside a fresh directory below an existing parent.
    /// Failed attempts never become a source for a retry.
    pub async fn extract(
        &self,
        group: &Group,
        parent: &Path,
        secret: Option<&str>,
        mode: Mode<'_>,
    ) -> Result<Delivery> {
        let mut request = group.request(Operation::Extract)?;
        ensure!(
            parent.canonicalize()? == parent,
            "解压目录包含链接或相对路径"
        );
        let stage = tempfile::Builder::new()
            .prefix("expanded-")
            .tempdir_in(parent)?;
        request.output = Some(stage.path().to_owned());
        if let Some(value) = secret.filter(|s| !s.is_empty()) {
            password(value)?;
            request.password = Some(value.to_owned());
            request.temporary = self.temporary_password;
        }
        let mut rules = Rules {
            min_free_bytes: Some(self.min_free_bytes),
            reject_links: Some(true),
            scan_embedded: Some(self.detection != Detection::Skip),
            ..Default::default()
        };
        match mode {
            Mode::Recursive { keep } => {
                rules.recursive = true;
                rules.max_files = Some(100_000);
                rules.max_depth = Some(16);
                rules.max_nested_candidates = Some(4096);
                rules.keep_extensions = keep.iter().map(|s| s.to_string()).collect();
                rules.keep_nested = Some(false);
            }
            Mode::Layer => {
                rules.max_files = Some(250_000);
                rules.layout = Some("raw".into());
            }
        }
        request.rules = rules;
        request.events = self.observer.is_some() || self.control.is_some();
        self.phase(Phase::Detecting);
        let (success, report) = self.call(request).await?;
        check(&report, success, "completed")?;
        self.phase(Phase::Verifying);
        let raw = matches!(mode, Mode::Layer);
        let carrier = match group.paths() {
            [path] => Some(path.clone()),
            _ => None,
        };
        let delivery =
            tokio::task::spawn_blocking(move || manifest(stage, report, raw, carrier.as_deref()))
                .await??;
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

// Multiple roots are only meaningful for distinct byte ranges in the
// *requested* carrier. Do not infer that relationship from output names.
fn embedded_roots(
    target: &Path,
    roots: &[&Archive],
    carrier: Option<&Path>,
) -> Result<HashSet<PathBuf>> {
    let input = carrier.context("多个解压根必须来自同一输入文件")?;
    let meta = input.symlink_metadata()?;
    ensure!(meta.is_file(), "载体不是普通文件");
    let mut ranges = Vec::with_capacity(roots.len());
    let mut dirs = HashSet::new();
    for archive in roots {
        let candidate = &archive.candidate;
        ensure!(
            candidate.source.as_deref() == Some("EmbeddedFinding")
                && candidate.path == input
                && archive.volumes.as_slice() == [input],
            "多个解压根的载体与所选文件不一致"
        );
        let start = candidate.embedded_offset.context("缺少内嵌归档起点")?;
        let end = candidate
            .embedded_size
            .and_then(|size| start.checked_add(size))
            .filter(|&end| end > start && end <= meta.len())
            .context("内嵌归档范围无效")?;
        ranges.push((start, end));
        let dir = output_dir(target, archive)?;
        ensure!(
            dir != target && dirs.insert(dir.to_owned()),
            "内嵌归档输出目录冲突"
        );
    }
    ranges.sort_unstable();
    ensure!(
        ranges.windows(2).all(|pair| pair[0].1 <= pair[1].0),
        "内嵌归档范围重叠"
    );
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
    carrier: Option<&Path>,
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
    let mut root = target.to_owned();
    let embedded = if let [single] = roots.as_slice() {
        if raw {
            root = output_dir(target, single)?.to_owned();
        }
        None
    } else {
        Some(embedded_roots(target, &roots, carrier)?)
    };
    // Extracting a nested input does not imply removing it. In particular
    // an embedded payload leaves its carrier intact. Verify it like any
    // other written member, but publish only the leaves.
    let consumed: HashSet<_> = report
        .archive_results
        .iter()
        .filter(|a| a.candidate.depth > 0 && a.status == "extracted")
        .flat_map(|a| std::iter::once(&a.candidate.path).chain(&a.volumes))
        .cloned()
        .collect();
    let mut files = Vec::new();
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
            if m.status == "directory" && embedded.is_none() {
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
                ensure!(path.is_dir(), "缺少清单目录");
                continue;
            }
            ensure!(m.status == "written", "有未确认写入的解压成员");
            written += 1;
            ensure!(expected.insert(path.clone()), "重复的解压成员");
            if !consumed.contains(&path) {
                files.push((path, m.index));
            }
        }
        ensure!(written == archive.written, "SmartZip 成员清单不完整");
    }
    ensure!(!files.is_empty(), "没有可交付的解压结果");
    ensure!(
        embedded.is_none() || consumed.is_subset(&expected),
        "嵌套来源不在解压清单中"
    );
    verify_tree(target, expected, &consumed)?;
    Ok(Delivery {
        stage,
        task,
        root,
        files,
    })
}

fn verify_tree(
    target: &Path,
    mut expected: HashSet<PathBuf>,
    consumed: &HashSet<PathBuf>,
) -> Result<()> {
    let mut stack = vec![target.to_owned()];
    while let Some(dir) = stack.pop() {
        for item in dir.read_dir()? {
            let entry = item?;
            let path = entry.path();
            let meta = path.symlink_metadata()?;
            if meta.is_dir() {
                stack.push(path);
            } else {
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
    // The engine may reclaim whole inner archives after decoding.
    expected.retain(|path| !consumed.contains(path));
    ensure!(expected.is_empty(), "解压结果缺少清单成员");
    Ok(())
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
                "candidate":{"path":"input","depth":0},
                "output":stage, "status":"extracted", "written":1,
                "manifest":[{
                    "original":"entry", "output":stage.join("entry"),
                    "index":0, "status":"written"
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
                root.volumes.push(input.clone());
                data.archive_results.push(root);
            }
            let mut carrier = Some(input.as_path());
            let [a, b] = data.archive_results.as_mut_slice() else {
                unreachable!()
            };
            match invalid {
                "valid" => (),
                "multiple inputs" => carrier = None,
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
        for mode in ["retained", "removed", "link", "extra", "missing"] {
            let stage = tempfile::tempdir()?;
            let root = stage.path();
            let input = root.join("entry");
            let leaf = root.join("page");
            let mut data = report(root);
            data.archive_results
                .push(serde_json::from_value(serde_json::json!({
                    "candidate":{"path":input, "depth":1},
                    "output":root, "status":"extracted", "written":1,
                    "manifest":[{"original":"page","output":leaf,"status":"written"}]
                }))?);
            if mode != "missing" {
                fs::write(&leaf, b"page")?;
            }
            match mode {
                "removed" => (),
                "link" => std::os::unix::fs::symlink(&leaf, &input)?,
                "extra" => fs::write(root.join("unlisted"), b"extra")?,
                _ => fs::write(input, b"carrier")?,
            }
            let result = manifest(stage, data, false, None);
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
            let delivery = manifest(stage, data, true, None);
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
            let error = check(&data, false, "completed").unwrap_err();
            assert!(error.is::<ArchivePassword>());
            assert_eq!(error.downcast_ref::<ArchivePassword>(), Some(&expected));
            assert_eq!(failure(category).to_string(), expected.to_string());
        }
    }
}
