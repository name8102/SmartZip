//! Live batch controls and process-local admission. SQLite does not schedule work.
use smartzip_core::{NodeId, Result, SmartZipError, TaskEvent, TaskEventKind};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq)]
pub struct FileTaskSnapshot {
    pub volumes: Option<crate::root_inputs::VolumeGroupDetails>,
    pub events: Vec<String>,
    pub node_id: NodeId,
    pub root_id: NodeId,
    pub parent_id: Option<NodeId>,
    pub path: PathBuf,
    pub depth: usize,
    pub state: String,
    pub stage: String,
    pub progress: Option<f32>,
    pub backend: String,
    pub output: Option<PathBuf>,
    pub committed: bool,
    pub root_outcome: Option<String>,
    pub root_activity: Option<(String, String)>,
    pub pause_requested: bool,
    pub cancel_requested: bool,
}

#[derive(Clone)]
pub(crate) struct RootControl {
    pub token: CancellationToken,
    pub pause: watch::Sender<bool>,
    priority: Arc<AtomicU64>,
    checkpoint: Arc<AtomicBool>,
    pub parked: Arc<AtomicBool>,
    pub drained: Arc<AtomicBool>,
}

impl RootControl {
    pub fn new(token: CancellationToken) -> Self {
        Self {
            token,
            pause: watch::channel(false).0,
            priority: Arc::default(),
            checkpoint: Arc::default(),
            parked: Arc::default(),
            drained: Arc::default(),
        }
    }

    pub fn priority(&self) -> u64 {
        self.priority.load(Ordering::Relaxed)
    }

    pub async fn ready(&self) -> Result<()> {
        let mut pause = self.pause.subscribe();
        if !*pause.borrow() && !self.token.is_cancelled() {
            return Ok(());
        }
        let _guard = Flag::set(&self.checkpoint);
        tokio::select! {
            biased;
            _ = self.token.cancelled() => Err(SmartZipError::Cancelled),
            _ = pause.wait_for(|paused| !paused) => Ok(()),
        }
    }
}

pub(crate) struct Flag<'a>(&'a AtomicBool);
impl<'a> Flag<'a> {
    pub fn set(value: &'a AtomicBool) -> Self {
        value.store(true, Ordering::Release);
        Self(value)
    }
}
impl Drop for Flag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Default)]
pub struct TaskManager {
    roots: Mutex<Vec<(RootControl, FileTaskSnapshot)>>,
    revision: std::sync::atomic::AtomicU64,
}

impl TaskManager {
    pub fn revision(&self) -> u64 {
        self.revision.load(std::sync::atomic::Ordering::Acquire)
    }

    fn changed(&self) {
        self.revision
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    pub fn snapshot(&self) -> Vec<FileTaskSnapshot> {
        self.roots
            .lock()
            .unwrap()
            .iter()
            .map(|(_, snapshot)| {
                let mut live = snapshot.clone();
                if live.pause_requested && live.root_outcome.is_none() {
                    live.state = "paused".into();
                }
                live
            })
            .collect()
    }

    pub(crate) fn register(
        &self,
        group: crate::root_inputs::VolumeGroupDetails,
        token: CancellationToken,
    ) -> (NodeId, RootControl) {
        let node_id = NodeId::new();
        let control = RootControl::new(token);
        let path = group.inputs[0].clone();
        self.roots.lock().unwrap().push((
            control.clone(),
            FileTaskSnapshot {
                volumes: Some(group),
                events: vec![],
                root_id: node_id.clone(),
                node_id: node_id.clone(),
                parent_id: None,
                path,
                depth: 0,
                state: "queued".into(),
                stage: String::new(),
                progress: None,
                backend: String::new(),
                output: None,
                committed: false,
                root_outcome: None,
                root_activity: None,
                pause_requested: false,
                cancel_requested: false,
            },
        ));
        self.changed();
        (node_id, control)
    }

    /// Apply a service-wide intent also to roots registered since the last poll.
    /// An idle decoder may acknowledge only after pending writes have drained.
    pub fn pause_batch(&self, paused: bool) -> bool {
        let mut roots = self.roots.lock().unwrap();
        let mut live = false;
        let mut stopped = true;
        for (control, node) in roots.iter_mut() {
            if node.root_outcome.is_some() || control.token.is_cancelled() {
                continue;
            }
            live = true;
            if node.pause_requested != paused {
                control.pause.send_replace(paused);
                node.pause_requested = paused;
                self.changed();
            }
            stopped &= control.checkpoint.load(Ordering::Acquire)
                || (control.drained.load(Ordering::Acquire)
                    && control.parked.load(Ordering::Acquire));
        }
        live && paused && stopped
    }

    pub fn set_paused(&self, root: &NodeId, paused: bool) -> bool {
        self.update(root, |control, node| {
            if node.root_outcome.is_none() && !control.token.is_cancelled() {
                control.pause.send_replace(paused);
                node.pause_requested = paused;
            }
        })
    }

    /// Promote a logical archive ahead of other waiting work of the same kind.
    pub fn prioritize(&self, root: &NodeId) -> bool {
        static NEXT_PRIORITY: AtomicU64 = AtomicU64::new(1);
        let found = self.update(root, |control, _| {
            control.priority.store(
                NEXT_PRIORITY.fetch_add(1, Ordering::Relaxed),
                Ordering::Relaxed,
            );
        });
        if found {
            crate::storage_admission::priority_changed();
        }
        found
    }

    pub fn cancel(&self, root: &NodeId) -> bool {
        self.update(root, |control, node| {
            if node.root_outcome.is_none() {
                control.token.cancel();
                control.pause.send_replace(false);
                node.pause_requested = false;
                node.cancel_requested = true;
            }
        })
    }

    fn update(&self, root: &NodeId, f: impl FnOnce(&RootControl, &mut FileTaskSnapshot)) -> bool {
        let mut roots = self.roots.lock().unwrap();
        let Some((control, node)) = roots.iter_mut().find(|(_, n)| &n.root_id == root) else {
            return false;
        };
        f(control, node);
        self.changed();
        true
    }

    pub(crate) fn stage(&self, root: &NodeId, state: &str, stage: &str) {
        self.update(root, |_, node| {
            node.state = state.into();
            node.stage = stage.into();
            node.progress = None;
        });
    }

    pub(crate) fn finish(&self, root: &NodeId, state: &str) {
        self.update(root, |_, node| {
            node.state = state.into();
            node.root_outcome = Some(state.into());
            node.pause_requested = false;
        });
    }

    pub(crate) fn selected(&self, root: &NodeId, paths: Vec<PathBuf>) {
        self.update(root, |_, node| {
            if let Some(group) = &mut node.volumes {
                group.selected.push(paths);
            }
        });
    }

    pub(crate) fn event(&self, root: &NodeId, event: &TaskEvent) {
        self.update(root, |_, node| match &event.kind {
            TaskEventKind::ExtractPhase { phase, .. } => {
                node.state = "running".into();
                node.stage.clone_from(phase);
                node.progress = None;
            }
            TaskEventKind::Progress(p) => {
                node.progress = p.percent;
                node.stage.clone_from(&p.message);
            }
            TaskEventKind::Route(smartzip_core::RouteEvent::BackendSelected { adapter_id }) => {
                node.backend.clone_from(adapter_id);
            }
            TaskEventKind::OutputCreated { path } => {
                node.output = Some(path.clone());
                node.committed = true;
            }
            TaskEventKind::Warning { message } => node.events.push(message.clone()),
            TaskEventKind::Failed { error } => node.events.push(error.to_string()),
            _ => {}
        });
    }
}

#[derive(Default)]
struct OutputLocks {
    active: Vec<PathBuf>,
    changed: Option<watch::Sender<()>>,
}
static OUTPUTS: Mutex<OutputLocks> = Mutex::new(OutputLocks {
    active: Vec::new(),
    changed: None,
});

pub(crate) struct OutputLock(PathBuf);

impl OutputLock {
    pub async fn acquire(path: PathBuf, control: &RootControl) -> Result<Self> {
        loop {
            control.ready().await?;
            let mut changed = {
                let mut outputs = OUTPUTS.lock().unwrap();
                if !outputs
                    .active
                    .iter()
                    .any(|p| p.starts_with(&path) || path.starts_with(p))
                {
                    outputs.active.push(path.clone());
                    return Ok(Self(path));
                }
                outputs
                    .changed
                    .get_or_insert_with(|| watch::channel(()).0)
                    .subscribe()
            };
            tokio::select! {
                _ = control.token.cancelled() => return Err(SmartZipError::Cancelled),
                _ = changed.changed() => {}
            }
        }
    }
}

impl Drop for OutputLock {
    fn drop(&mut self) {
        let mut outputs = OUTPUTS.lock().unwrap();
        outputs.active.retain(|path| *path != self.0);
        if let Some(changed) = &outputs.changed {
            changed.send_replace(());
        }
    }
}
