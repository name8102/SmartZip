//! Supervised layer traversal. Only the root selection crosses the grouping
//! boundary as paths. Every subsequent group is a partition of a delivery.
use super::*;
use crate::OutputGroup;
use std::{collections::HashMap, future::Future};
use tempfile::TempDir;

pub const STAGE_PREFIX: &str = ".smartzip-expand-";

pub enum Selection<'a> {
    Paths(&'a [PathBuf]),
    /// A receiver already froze one identified group (e.g. a receipt).
    Identified(&'a Group),
}

/// One sibling group and the complete same-layer context. Positions are
/// local to this call; no path supplied by a callback becomes a new input.
pub struct Layer<'a> {
    pub depth: usize,
    pub group: &'a Group,
    pub siblings: &'a [Group],
}

#[derive(Clone, Copy)]
pub enum Decision {
    Keep,
    Probe,
    ProbeWith(Detection),
    Open,
    OpenAndKeep,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    Layer,
    SingleChain,
}

pub struct Peel<'a> {
    pub inputs: &'a [PathBuf],
    pub parent: &'a Path,
    pub boundary: Boundary,
}

pub struct Leaf {
    pub path: PathBuf,
    pub relative: PathBuf,
    /// All original selection indices, shared by descendants of a volume set.
    pub sources: Arc<[usize]>,
    pub extracted: bool,
}

#[must_use = "Retain only after durable receipt or publication"]
pub struct Expanded {
    pub files: Vec<Leaf>,
    stage: Option<TempDir>,
}

impl Expanded {
    pub fn directory(&self) -> Option<&Path> {
        self.stage.as_ref().map(TempDir::path)
    }
    pub fn keep(self) -> Option<PathBuf> {
        self.stage.map(TempDir::keep)
    }
    pub fn into_stage(self) -> Option<TempDir> {
        self.stage
    }
}

pub(super) fn resolve_groups(
    groups: Vec<OutputGroup>,
    files: &[(PathBuf, Option<u32>)],
) -> Result<Vec<Group>> {
    let mut seen = vec![false; files.len()];
    let mut resolved = Vec::with_capacity(groups.len());
    for group in groups {
        ensure!(!group.members.is_empty(), "分卷组为空");
        let mut inputs = Vec::with_capacity(group.members.len());
        for i in group.members {
            let used = seen.get_mut(i).context("分卷超出本层清单")?;
            ensure!(!*used, "成员出现在多个分卷组中");
            *used = true;
            inputs.push(files[i].0.clone());
        }
        resolved.push(Group {
            inputs,
            category: group.category,
        });
    }
    ensure!(seen.into_iter().all(|used| used), "分卷组遗漏成员");
    Ok(resolved)
}

struct Walk<F> {
    client: Client,
    password: Option<String>,
    challenge: Option<F>,
}

impl<F: Future<Output = Result<Option<String>>>> Walk<F> {
    fn new(client: &Client, password: Option<&str>, challenge: F) -> Self {
        Self {
            client: client.clone(),
            password: password.filter(|s| !s.is_empty()).map(str::to_owned),
            challenge: Some(challenge),
        }
    }

    async fn should_open(
        &mut self,
        group: &Group,
        decision: Decision,
        depth: usize,
    ) -> Result<bool> {
        self.client.checkpoint().await?;
        let mut probe = self.client.clone();
        probe.depth = depth;
        probe.detection = match decision {
            Decision::Keep => return Ok(false),
            Decision::Open | Decision::OpenAndKeep => return Ok(true),
            Decision::ProbeWith(policy) => policy,
            Decision::Probe if depth > 0 => probe.nested_detection,
            Decision::Probe => probe.detection,
        };
        let evidence = probe.inspect_metered(group).await?;
        self.client.scan_remaining = probe.scan_remaining;
        Ok(evidence.should_open())
    }

    /// Only retry the challenged group. Completed siblings and parent layers
    /// stay private and continue to count against the same budget.
    async fn open(
        &mut self,
        group: &Group,
        parent: &Path,
        depth: usize,
        regroup: bool,
        decision: Decision,
    ) -> Result<Delivery> {
        ensure!(depth <= self.client.limits.depth, "超出归档层数限制");
        let mut layer = self.client.clone();
        layer.depth = depth;
        if let Decision::ProbeWith(policy) = decision {
            layer.detection = policy;
        } else if depth > 0 {
            layer.detection = layer.nested_detection;
        }
        let delivery = loop {
            match layer
                .decode(
                    group,
                    parent,
                    self.password.as_deref(),
                    Extraction::default(),
                    regroup,
                )
                .await
            {
                Ok(delivery) => break delivery,
                Err(error) if error.is::<ArchivePassword>() && self.password.is_none() => {
                    let Some(challenge) = self.challenge.take() else {
                        return Err(error);
                    };
                    layer.phase(Phase::CheckingPassword);
                    let Some(value) = challenge.await? else {
                        return Err(error);
                    };
                    password(&value)?;
                    self.password = Some(value);
                }
                Err(error) => return Err(error),
            }
        };
        self.client.limits = layer.limits;
        self.client.stage_remaining = layer.stage_remaining;
        self.client.scan_remaining = layer.scan_remaining;
        Ok(delivery)
    }
}

struct Frame {
    base: PathBuf,
    prefix: PathBuf,
    sources: Option<Arc<[usize]>>,
}
impl Frame {
    fn relative(&self, path: &Path) -> Result<PathBuf> {
        Ok(if self.sources.is_none() {
            PathBuf::from(path.file_name().context("缺少来源文件名")?)
        } else {
            self.prefix.join(path.strip_prefix(&self.base)?)
        })
    }
}

impl Client {
    /// Walk all selected groups. The receiver decides only at group boundaries;
    /// the SDK owns ordering, volume coverage, staging, limits and cancellation.
    pub async fn expand(
        &self,
        selection: Selection<'_>,
        parent: &Path,
        password: Option<&str>,
        on_challenge: impl Future<Output = Result<Option<String>>>,
        mut decide: impl FnMut(Layer<'_>) -> Result<Decision>,
    ) -> Result<Expanded> {
        let (paths, groups, identified) = match selection {
            Selection::Paths(paths) => (paths, self.authorized_groups(paths).await?, false),
            Selection::Identified(group) => (group.paths(), vec![group.clone()], true),
        };
        let index: HashMap<_, _> = paths.iter().enumerate().map(|(i, p)| (p, i)).collect();
        ensure!(
            !paths.is_empty() && index.len() == paths.len(),
            "请选择不重复的文件"
        );
        let mut walk = Walk::new(self, password, on_challenge);
        let mut out = Expanded {
            files: Vec::new(),
            stage: None,
        };
        let mut queue = crate::schedule::Schedule::new(
            groups,
            Frame {
                base: PathBuf::new(),
                prefix: PathBuf::new(),
                sources: None,
            },
            Some(self.limits.depth),
        );
        while let Some(batch) = queue.pop() {
            let frame = batch.context;
            let depth = batch.depth;
            for group in &batch.siblings {
                group.validate()?;
                let sources = match &frame.sources {
                    Some(sources) => sources.clone(),
                    None => {
                        let mut positions =
                            group.paths().iter().map(|p| index[p]).collect::<Vec<_>>();
                        positions.sort_unstable();
                        positions.into()
                    }
                };
                let decision = if batch.leaf_only {
                    Decision::Keep
                } else if depth == 0 && identified {
                    Decision::Open
                } else {
                    decide(Layer {
                        depth,
                        group,
                        siblings: &batch.siblings,
                    })?
                };
                let open = walk.should_open(group, decision, depth).await?;
                if !open || matches!(decision, Decision::OpenAndKeep) {
                    for path in group.paths() {
                        out.files.push(Leaf {
                            path: path.clone(),
                            relative: frame.relative(path)?,
                            sources: sources.clone(),
                            extracted: depth != 0,
                        });
                    }
                }
                if !open {
                    continue;
                }
                let prefix = if depth == 0 {
                    PathBuf::new()
                } else {
                    frame.relative(&group.paths()[0])?.with_extension("")
                };
                if out.stage.is_none() {
                    ensure!(
                        parent.canonicalize()? == parent,
                        "解压目录包含链接或相对路径"
                    );
                    out.stage = Some(
                        tempfile::Builder::new()
                            .prefix(STAGE_PREFIX)
                            .rand_bytes(24)
                            .tempdir_in(parent)?,
                    );
                }
                let mut delivery = walk
                    .open(group, out.directory().unwrap(), depth, true, decision)
                    .await?;
                let groups = delivery.groups.take().context("缺少同层分组")?;
                let base = delivery.root.clone();
                // Transfer ownership to the outer guard, never to a child callback.
                delivery.keep();
                queue.children(
                    depth,
                    groups,
                    Frame {
                        base,
                        prefix,
                        sources: Some(sources),
                    },
                );
            }
        }
        self.checkpoint().await?;
        Ok(out)
    }

    /// Stop at the first product boundary. A sibling set or different parent
    /// directories end a chain, never trigger independent recursive extraction.
    pub async fn peel(
        &self,
        request: Peel<'_>,
        password: Option<&str>,
        on_challenge: impl Future<Output = Result<Option<String>>>,
        mut decide: impl FnMut(Layer<'_>) -> Result<Decision>,
        discard: impl Fn(&Path) -> bool,
    ) -> Result<Option<Delivery>> {
        let mut walk = Walk::new(self, password, on_challenge);
        let Peel {
            inputs,
            parent,
            boundary,
        } = request;
        let mut groups = self.authorized_groups(inputs).await?;
        let mut previous: Option<Delivery> = None;
        let mut depth = 0;
        loop {
            for group in &groups {
                group.validate()?;
            }
            let [group] = groups.as_slice() else {
                ensure!(
                    depth != 0 || boundary == Boundary::SingleChain,
                    "请选择一个完整归档或同一组分卷"
                );
                break;
            };
            let decision = decide(Layer {
                depth,
                group,
                siblings: &groups,
            })?;
            ensure!(
                !matches!(decision, Decision::OpenAndKeep),
                "剥离单链不能同时交付包装层"
            );
            if !walk.should_open(group, decision, depth).await? {
                break;
            }
            let chain = boundary == Boundary::SingleChain;
            let mut delivery = walk.open(group, parent, depth, chain, decision).await?;
            if !chain {
                return Ok(Some(delivery));
            }
            groups = delivery.groups.take().context("缺少同层分组")?;
            let mut keep = HashSet::new();
            for group in &groups {
                group.validate()?;
                let count = group.paths().iter().filter(|p| discard(p)).count();
                ensure!(
                    count == 0 || count == group.paths().len(),
                    "不能丢弃部分分卷"
                );
                if count == 0 {
                    keep.extend(group.paths().iter().cloned())
                }
            }
            ensure!(!keep.is_empty(), "压缩包内没有可用文件");
            for (path, _) in &delivery.files {
                if !keep.contains(path) {
                    let size = fs::symlink_metadata(path)?.len();
                    fs::remove_file(path)?;
                    delivery.staged_bytes = delivery
                        .staged_bytes
                        .checked_sub(size)
                        .context("暂存文件大小变化")?;
                    if let Some(remaining) = &mut walk.client.stage_remaining {
                        *remaining += size;
                    }
                }
            }
            delivery.files.retain(|(path, _)| keep.contains(path));
            groups.retain(|g| keep.contains(&g.inputs[0]));
            let first = delivery.files[0].0.parent();
            let same_parent = delivery.files.iter().all(|(p, _)| p.parent() == first);
            if let Some(old) = previous {
                old.stage.close()?;
                if let Some(remaining) = &mut walk.client.stage_remaining {
                    *remaining += old.staged_bytes;
                }
            }
            previous = Some(delivery);
            if !same_parent || depth == self.limits.depth {
                break;
            }
            depth += 1;
        }
        self.checkpoint().await?;
        Ok(previous)
    }
}
