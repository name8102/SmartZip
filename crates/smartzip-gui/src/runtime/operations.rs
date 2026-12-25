//! Desktop commands with no live engine task graph. Store only the repeatable
//! intent. Write requests are constructed on the worker and can contain secrets.
use super::*;
use serde::{Deserialize, Serialize};
use smartzip_archive::write::{self, Grouping, WriteOptions, WriteRequest};
use smartzip_config::{compression::CompressionPreset, Preset, PresetGroup};
use smartzip_engine::integrity::{self, Algorithm, Status};
use std::io;

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Creation {
    pub codec: CompressionPreset,
    pub group: PresetGroup,
    pub template: String,
    pub encrypted: bool,
    pub comment: Option<String>,
    pub prefix: String,
    pub verify: bool,
    pub reveal: bool,
}

impl Creation {
    pub fn from_preset(p: Preset) -> Result<Self, &'static str> {
        let encrypted = p.requires_password();
        let codec = p.compression.ok_or("这个预设没有压缩配置")?;
        Ok(Self {
            encrypted,
            codec,
            group: p.group,
            template: p.template.unwrap_or_default(),
            ..Self::default()
        })
    }
    pub fn preset(self, title: String) -> Preset {
        Preset {
            action: smartzip_config::PresetAction::Create,
            label: title,
            encrypted: self.encrypted,
            overrides: Default::default(),
            compression: Some(self.codec),
            group: self.group,
            template: (!self.template.is_empty()).then_some(self.template),
        }
    }
    pub fn options(&self, password: Option<String>) -> io::Result<WriteOptions> {
        let mut codec = self.codec.clone();
        // A preset may require an encrypted header, but never supplies its secret.
        let headers = codec.encrypt_headers.take();
        let mut options = WriteOptions::from_preset(serde_json::to_value(codec)?)?;
        options.encrypt_headers = headers;
        options.comment = self.comment.clone();
        options.prefix = self.prefix.clone();
        options.password = password;
        if self.encrypted && options.password.as_ref().is_none_or(String::is_empty) {
            return Err(io::Error::other("请输入新归档的密码，不会改为明文创建"));
        }
        Ok(options)
    }
    pub fn output_name(&self, paths: &[PathBuf]) -> io::Result<String> {
        let first = paths
            .first()
            .ok_or_else(|| io::Error::other("请先添加文件或目录"))?;
        let base = if paths.len() == 1 {
            Some(first.as_path())
        } else {
            first.parent()
        }
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .unwrap_or("Archive");
        let format = if self.codec.format.is_empty() {
            "7z"
        } else {
            &self.codec.format
        };
        let template = if self.template.is_empty() {
            "{name}.{format}"
        } else {
            &self.template
        };
        let name = template
            .replace("{index}", "1")
            .replace("{format}", format)
            .replace("{name}", base);
        if name.is_empty() || name.contains(['/', '\\', '\0']) || matches!(&*name, "." | "..") {
            return Err(io::Error::other("名称模板只能生成文件名，不能含路径"));
        }
        Ok(name)
    }
    pub fn batch(
        &self,
        paths: &[PathBuf],
        dest: Option<&Path>,
        password: Option<String>,
    ) -> io::Result<Vec<WriteRequest>> {
        let first = paths
            .first()
            .ok_or_else(|| io::Error::other("请先添加文件或目录"))?;
        let absolute = std::path::absolute(first)?;
        let folder = dest
            .or_else(|| absolute.parent())
            .ok_or_else(|| io::Error::other("请指定目标文件夹"))?;
        if !folder.is_dir() {
            return Err(io::Error::other("请选择已存在的目标文件夹"));
        }
        let group = match self.group {
            PresetGroup::Together => Grouping::Together,
            PresetGroup::Separate => Grouping::Separate,
            PresetGroup::ByDirectory => Grouping::ByDirectory,
        };
        let target = if group == Grouping::Together {
            folder.join(self.output_name(paths)?)
        } else {
            folder.to_owned()
        };
        let options = self.options(password)?;
        write::plan_batch_named(
            paths.to_vec(),
            &target,
            group,
            options,
            if self.template.is_empty() {
                "{name}.{format}"
            } else {
                &self.template
            },
        )
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Tools {
    pub quick: bool,
    pub recursive: bool,
    pub members: Vec<u32>,
    pub volumes: Vec<PathBuf>,
    pub retry: bool,
    pub keep_incomplete: bool,
    pub algorithm: Algorithm,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct Report {
    pub outputs: Vec<PathBuf>,
    pub lines: Vec<String>,
    pub failures: usize,
}

impl Report {
    fn fail(&mut self, line: String) {
        self.lines.push(line);
        self.failures += 1;
    }
    fn outcome(self, cancelled: bool) -> JobOutcome {
        let status = if cancelled {
            "cancelled"
        } else if self.failures == 0 {
            "completed"
        } else if self.outputs.is_empty() {
            "failed"
        } else {
            "partial"
        };
        JobOutcome {
            status: status.into(),
            detail: JobDetail::Work(self),
            warnings: vec![],
        }
    }
}

pub(super) fn status_label(status: Status) -> &'static str {
    match status {
        Status::Verified => "验证通过",
        Status::Reused => "复用已验证文件",
        Status::Headers => "目录可读，未校验数据",
        Status::Corrupt => "确认损坏",
        Status::Suspect => "疑似损坏",
        Status::Missing => "缺少分卷",
        Status::Unreadable => "无法读取",
        Status::PasswordRequired => "需要正确密码",
        Status::Unchecked => "未检查",
        Status::Limit => "达到资源限制",
        Status::Unsupported => "不支持此格式",
        Status::InvalidMember => "无效的成员编号",
    }
}

fn problem(path: &Path, status: Status) -> String {
    format!("{} · {}", path.display(), status_label(status))
}

impl Mailbox {
    fn step(&self, stage: String, progress: Option<f32>) {
        self.push(JobMessage::Step(stage, progress.map(|x| x.clamp(0., 100.))));
    }
}

async fn create(
    request: &JobRequest,
    mailbox: &Mailbox,
    cancel: &CancellationToken,
) -> Result<Report, Box<dyn std::error::Error>> {
    let opt = request.settings.creation.as_ref().ok_or("缺少压缩配置")?;
    let password = opt
        .encrypted
        .then(|| request.settings.passwords.first().cloned())
        .flatten();
    let batch = opt.batch(
        &request.paths,
        request.settings.output.as_deref(),
        password.clone(),
    )?;
    let mut result = Report::default();
    let total = batch.len();
    for (i, item) in batch.into_iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let path = item.output.clone();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let stage = format!("正在压缩 {name} · {}/{}", i + 1, total);
        mailbox.step(stage.clone(), None);
        let report = match write::execute(item, cancel.clone(), |p| {
            let progress = p
                .total
                .filter(|&n| n != 0)
                .map(|n| 100. * (i as f32 + p.completed as f32 / n as f32) / total as f32);
            mailbox.step(stage.clone(), progress);
        })
        .await
        {
            Ok(report) => report,
            Err(e) => {
                result.fail(format!("{name} · {e}"));
                continue;
            }
        };
        result.lines.push(format!(
            "{} · {} 项 · {} 字节",
            name, report.members, report.bytes
        ));
        result.lines.extend(report.warnings);
        result.outputs.extend(report.outputs.iter().cloned());
        if opt.verify && !cancel.is_cancelled() {
            mailbox.step(format!("正在校验 {name}"), None);
            let options = integrity::CheckOptions {
                password: password.clone(),
                volumes: report.outputs.iter().skip(1).cloned().collect(),
                ..Default::default()
            };
            match integrity::check(&report.outputs[..1], &options, cancel.clone()).await {
                Ok(r) if r.success() => result.lines.push(r.summary()),
                Ok(r) => result.fail(format!("写后校验未通过 · {}", r.summary())),
                Err(e) => result.fail(format!("写后校验失败 · {e}")),
            }
        }
    }
    Ok(result)
}

pub(super) async fn run(
    request: &JobRequest,
    mailbox: &Mailbox,
    cancel: &CancellationToken,
) -> Result<JobOutcome, Box<dyn std::error::Error>> {
    use TaskOperation::*;
    let mut result = Report::default();
    let settings = &request.settings;
    let tools = &settings.tools;
    let first = &request.paths[0];
    let output = || settings.output.as_deref().ok_or("请指定输出位置");
    let password = settings.passwords.first().cloned();
    let limit = request
        .resolved
        .as_ref()
        .map_or(0, |p| p.values.limits.max_output_bytes);
    mailbox.step(request.operation.label().into(), None);
    match request.operation {
        Create => result = create(request, mailbox, cancel).await?,
        Selection => result = super::plans::execute(request, cancel.clone()).await?,
        Check => {
            let mut options = integrity::CheckOptions {
                quick: tools.quick,
                recursive: tools.recursive,
                volumes: tools.volumes.clone(),
                members: tools.members.clone(),
                password,
                ..Default::default()
            };
            if limit > 0 {
                options.byte_limit = limit;
            }
            let checked = integrity::check(&request.paths, &options, cancel.clone()).await?;
            result.lines.push(checked.summary());
            if !checked.success() {
                result.failures = 1;
            }
            for archive in checked.archives {
                let name = archive
                    .chain
                    .iter()
                    .map(|x| x.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" › ");
                result
                    .lines
                    .push(format!("{} · {}", name, status_label(archive.status)));
                for path in &archive.volumes.missing {
                    result.lines.push(problem(path, Status::Missing));
                }
                for path in &archive.volumes.unreadable {
                    result.lines.push(problem(path, Status::Unreadable));
                }
                for path in &archive.volumes.confirmed {
                    result.lines.push(problem(path, Status::Corrupt));
                }
                for group in &archive.volumes.suspect_groups {
                    result.lines.push(format!(
                        "疑似受损的卷组 · {}",
                        group
                            .iter()
                            .map(|p| p.to_string_lossy())
                            .collect::<Vec<_>>()
                            .join("、")
                    ));
                }
                result.lines.extend(archive.volumes.issues);
                for m in archive.members.into_iter().filter(|m| !m.status.complete()) {
                    result.lines.push(problem(&m.path, m.status));
                }
            }
        }
        Recover => {
            let mut options = integrity::RecoveryOptions {
                keep_incomplete: tools.keep_incomplete,
                retry: tools.retry,
                volumes: tools.volumes.clone(),
                members: tools.members.clone(),
                password,
                ..Default::default()
            };
            if limit > 0 {
                options.byte_limit = limit;
            }
            let root = output()?;
            let r = integrity::recover(first, root, &options, cancel.clone()).await?;
            result.lines.push(r.summary());
            if !r.success() {
                result.failures = 1;
            }
            if r.members
                .iter()
                .any(|m| m.output.is_some() || m.incomplete.is_some())
            {
                result.outputs.push(root.to_owned());
            }
            result.lines.extend(r.issues);
            for m in r.members.into_iter().filter(|m| !m.status.complete()) {
                result.lines.push(problem(&m.path, m.status));
            }
        }
        Digest => {
            for (i, path) in request.paths.iter().enumerate() {
                if cancel.is_cancelled() {
                    break;
                }
                mailbox.step(
                    format!("计算摘要 · {}", path.display()),
                    Some(100. * i as f32 / request.paths.len() as f32),
                );
                match integrity::digest_file(path, tools.algorithm, cancel) {
                    Ok(value) => result.lines.push(format!("{value}  {}", path.display())),
                    Err(e) => result.fail(format!("{} · {e}", path.display())),
                }
            }
        }
        Manifest => {
            let dest = output()?;
            let n = integrity::create_manifest(first, dest, tools.algorithm, cancel)?;
            result.lines.push(format!("已生成 {n} 项校验清单"));
            result.outputs.push(dest.to_owned());
        }
        VerifyManifest => {
            let r = integrity::verify_manifest(first, output()?, cancel)?;
            result.lines.push(r.summary());
            for f in r
                .files
                .into_iter()
                .filter(|f| f.status != integrity::FileStatus::Matched)
            {
                let reason = match f.status {
                    integrity::FileStatus::Mismatch => "内容不符",
                    integrity::FileStatus::Missing => "文件缺失",
                    _ => "无法读取",
                };
                result.fail(format!("{} · {}", f.path.display(), reason));
            }
        }
        _ => unreachable!(),
    }
    Ok(result.outcome(cancel.is_cancelled()))
}
