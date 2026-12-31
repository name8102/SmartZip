//! A one-shot, local handoff: the recursive workflow owns decoding, this
//! module owns only the private tree and its no-replace publication.
use super::*;
use crate::{history::TaskCompletionStatus, CompiledRunPolicy};
use smartzip_archive::{
    paths::{inspect, NoReplace},
    write::Version,
    ArchiveExecutor,
};
use smartzip_config::Cleanup;
use std::{fs, sync::Arc};
use tokio_util::sync::CancellationToken;

pub struct ExactPreview {
    stage: Stage,
    source: Version,
    parent: PathBuf,
    plan: Arc<ExtractionPlan>,
    entries: BTreeMap<PathBuf, Option<Version>>,
    archives: usize,
}

// TempDir normally deletes by pathname. A parent can be moved or a stage
// replaced while the user studies the preview; never remove the replacement.
struct Stage {
    dir: tempfile::TempDir,
    parent: fs::File,
    handle: fs::File,
}
impl Stage {
    fn new(base: &Path) -> Result<Self> {
        let parent = fs::File::open(base).map_err(|e| at(base, e))?;
        let mut builder = tempfile::Builder::new();
        builder.prefix(".smartzip-preview-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir_in(base).map_err(|e| at(base, e))?;
        let handle = fs::File::open(dir.path()).map_err(|e| at(dir.path(), e))?;
        Ok(Self {
            dir,
            parent,
            handle,
        })
    }
    fn path(&self) -> &Path {
        self.dir.path()
    }
    fn intact(&self) -> bool {
        same_directory(&self.parent, self.path().parent().unwrap())
            && same_directory(&self.handle, self.path())
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        if !self.intact() {
            self.dir.disable_cleanup(true);
        }
    }
}

fn check_cancel(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(SmartZipError::Cancelled)
    } else {
        Ok(())
    }
}

fn snapshot(root: &Path, cancel: &CancellationToken) -> Result<BTreeMap<PathBuf, Option<Version>>> {
    let mut pending = vec![root.to_owned()];
    let mut entries = BTreeMap::new();
    while let Some(dir) = pending.pop() {
        for child in fs::read_dir(&dir).map_err(|e| at(&dir, e))? {
            check_cancel(cancel)?;
            let path = child.map_err(|e| at(&dir, e))?.path();
            let meta = fs::symlink_metadata(&path).map_err(|e| at(&path, e))?;
            let version = if meta.is_dir() {
                pending.push(path.clone());
                None
            } else {
                Some(Version::from_metadata(&meta).map_err(|e| at(&path, e))?)
            };
            entries.insert(path, version);
        }
    }
    Ok(entries)
}

impl ExactPreview {
    /// Only a fresh, single root can be published as one operation. No DB,
    /// interaction callbacks, sibling volume discovery or source recycling.
    pub async fn prepare(
        backend: &dyn ArchiveExecutor,
        policy: &CompiledRunPolicy,
        request: ExtractWorkflowRequest,
        options: PlanOptions,
        cancel: CancellationToken,
    ) -> Result<Self> {
        check_cancel(&cancel)?;
        let request = policy
            .resolve_request(request)
            .map_err(|e| SmartZipError::io(None, e))?;
        let [archive] = request.inputs.as_slice() else {
            return Err(invalid("精确预览需要单个归档"));
        };
        if options.destination != DestinationIntent::Parent
            || options.batch_root.is_some()
            || options.flatten
            || options.indexed()
        {
            return Err(invalid(
                "精确预览需要在目标下新建独立目录，不支持批次层次、平铺或按序号选取",
            ));
        }
        let mut config = policy.resolved().clone();
        let c = &mut config.values;
        if c.extraction.cleanup.sources != Cleanup::Keep
            || c.extraction.cleanup.nested_archives == Cleanup::Trash
        {
            return Err(invalid(
                "精确预览不支持回收或删除原包，也不能将临时内层包移入回收站",
            ));
        }
        if !c.extraction.recursion.enabled || request.recursion_limit == Some(0) {
            return Err(invalid("请先启用递归解压"));
        }
        let source = Version::read(archive).map_err(|e| at(archive, e))?;
        let parent = request.output_dir.clone();
        let base = destination(&parent)?;
        let stage = Stage::new(&base)?;
        c.extraction.output.destination = smartzip_config::Destination::Directory;
        c.extraction.output.directory = Some(stage.path().to_owned());
        c.state.mode = smartzip_config::StateMode::Off;
        let limits = &mut c.limits;
        fn cap<T: Ord + Default>(limit: &mut T, ceiling: T) {
            if *limit == T::default() || *limit > ceiling {
                *limit = ceiling;
            }
        }
        cap(&mut limits.max_output_bytes, 2 << 30);
        cap(&mut limits.max_files, 50_000);
        cap(&mut limits.max_nested_candidates, 256);
        let isolated = CompiledRunPolicy::compile(config)
            .map_err(|e| SmartZipError::io(None, e))?
            .without_root_discovery()
            .with_scan_read_limit(Some(
                policy.scan_read_limit.unwrap_or(u64::MAX).min(512 << 20),
            ));
        let archive = archive.clone();
        let result = crate::PreparedExtractTask::new(isolated, request)
            .map_err(|e| SmartZipError::io(None, e))?
            .run(
                SmartZipEngine::default()
                    .with_plan_options(options.clone())
                    .with_manifest(true)
                    .with_cancellation_token(cancel.clone()),
                backend,
                None,
                Default::default(),
                Default::default(),
            )
            .await?;
        check_cancel(&cancel)?;
        if let Some(bad) = result.archive_results.iter().find(|r| {
            r.status != "extracted" || r.incremental != 0 || !r.member_failures.is_empty()
        }) {
            return Err(invalid(format!(
                "无法完整展开 {}：{}",
                bad.candidate.path.display(),
                bad.error
                    .as_deref()
                    .or_else(|| bad.member_failures.first().map(|f| f.reason.as_str()))
                    .unwrap_or(&bad.status)
            )));
        }
        if result.status != TaskCompletionStatus::Completed
            || result.processed.is_empty()
            || !result.skipped.is_empty()
        {
            return Err(invalid("部分归档未完成，无法精确预览"));
        }
        if !stage.intact() {
            return Err(invalid("暂存目录已更换"));
        }
        let entries = snapshot(stage.path(), &cancel)?;
        let mut roots = entries.keys().filter(|p| p.parent() == Some(stage.path()));
        let root = roots.next().ok_or_else(|| invalid("没有可发布的内容"))?;
        if roots.next().is_some() {
            return Err(invalid("展开后有多个顶层项目，请指定一个新根目录名再预览"));
        }
        let output = base.join(root.file_name().unwrap());
        let mut origins = BTreeMap::new();
        for report in &result.archive_results {
            let container = report
                .candidate
                .path
                .strip_prefix(stage.path())
                .unwrap_or_else(|_| Path::new(""));
            for member in report.manifest.iter().flatten().filter(|m| m.present) {
                let path = member
                    .output
                    .as_ref()
                    .ok_or_else(|| invalid("缺少已验证的输出路径"))?;
                let is_file = match member.status.as_str() {
                    "written" => true,
                    "directory" => false,
                    _ => return Err(invalid("部分成员没有完成验证")),
                };
                if entries
                    .get(path)
                    .is_none_or(|entry| entry.is_some() != is_file)
                {
                    return Err(invalid("已验证的暂存项目缺失或类型已变化"));
                }
                if origins
                    .insert(path, container.join(&member.original))
                    .is_some()
                    && is_file
                {
                    return Err(invalid("多个成员共用同一暂存文件，无法确认交付"));
                }
            }
        }
        let mut paths = Vec::with_capacity(entries.len());
        for (path, version) in &entries {
            let relative = path.strip_prefix(stage.path()).unwrap();
            let is_dir = version.is_none();
            if !is_dir && !origins.contains_key(path) {
                return Err(invalid("暂存中有未验证的项目，请重新预览"));
            }
            paths.push(PlannedPath {
                index: paths.len() as u32,
                source: origins.remove(path).unwrap_or_else(|| relative.to_owned()),
                target: Some(base.join(relative)),
                is_dir,
                nested_pending: false,
                action: if is_dir {
                    PlanAction::Directory
                } else {
                    PlanAction::Write
                },
                conflicts: vec![],
                reason: None,
            });
        }
        let plan = Arc::new(ExtractionPlan {
            archive,
            output,
            paths,
            options,
            base,
            catalog_id: None,
            session_decisions: vec![],
            overwrite_versions: Default::default(),
        });
        let preview = Self {
            stage,
            source,
            parent,
            plan,
            entries,
            archives: result.processed.len(),
        };
        preview.validate()?;
        Ok(preview)
    }

    pub fn plan(&self) -> &Arc<ExtractionPlan> {
        &self.plan
    }
    pub fn archives(&self) -> usize {
        self.archives
    }

    fn validate(&self) -> Result<()> {
        let plan = &self.plan;
        if destination(&self.parent)? != plan.base
            || !self.stage.intact()
            || Version::read(&plan.archive).as_ref().ok() != Some(&self.source)
        {
            return Err(invalid("源归档或目标目录已变化，请重新预览"));
        }
        if inspect(&plan.output)
            .map_err(|e| at(&plan.output, e))?
            .is_some()
        {
            return Err(invalid(format!(
                "已存在 {}，请选择新名称或返回普通预览",
                plan.output.display()
            )));
        }
        Ok(())
    }

    /// Consume the approval. Failure cannot fall back to a new extraction.
    pub fn publish(
        self,
        options: &PlanOptions,
        parent: &Path,
        cancel: &CancellationToken,
    ) -> Result<PathBuf> {
        check_cancel(cancel)?;
        self.validate()?;
        if options != &self.plan.options
            || parent != self.parent
            || snapshot(self.stage.path(), cancel)? != self.entries
        {
            return Err(invalid("选区、目标或暂存已变化，请重新预览"));
        }
        self.validate()?;
        check_cancel(cancel)?;
        let output = &self.plan.output;
        NoReplace::default()
            .commit(&self.stage.path().join(output.file_name().unwrap()), output)
            .map_err(|e| at(output, e))?;
        Ok(output.clone())
    }
}

fn same_directory(anchor: &fs::File, path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        matches!((anchor.metadata(),fs::symlink_metadata(path)),(Ok(a),Ok(b)) if (a.dev(),a.ino()) == (b.dev(),b.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = (anchor, path);
        false
    }
}
