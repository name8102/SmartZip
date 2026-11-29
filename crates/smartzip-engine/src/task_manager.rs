//! Live batch controls and process-local admission. SQLite does not schedule work.
use smartzip_core::{NodeId, Result, SmartZipError, TaskEvent, TaskEventKind};
use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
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
}

impl RootControl {
    pub async fn ready(&self) -> Result<()> {
        let mut pause = self.pause.subscribe();
        tokio::select! {
            biased;
            _ = self.token.cancelled() => Err(SmartZipError::Cancelled),
            _ = pause.wait_for(|paused| !paused) => Ok(()),
        }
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
        let control = RootControl {
            token,
            pause: watch::channel(false).0,
            priority: Arc::default(),
        };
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
        self.update(root, |control, _| {
            control.priority.store(
                NEXT_PRIORITY.fetch_add(1, Ordering::Relaxed),
                Ordering::Relaxed,
            );
        })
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

pub(crate) async fn admitted<T>(
    control: &RootControl,
    path: &Path,
    operation: impl Future<Output = Result<T>>,
) -> Result<T> {
    control.ready().await?;
    let device = device_slots(path);
    let _permit = acquire(&device, control, false).await?;
    operation.await
}

pub(crate) async fn decode_admitted<T>(
    control: &RootControl,
    path: &Path,
    operation: impl FnOnce(watch::Receiver<bool>) -> T,
) -> Result<T::Output>
where
    T: Future,
{
    let slots = device_slots(path);
    let mut permit = acquire(&slots, control, true).await?;
    let mut requested = control.pause.subscribe();
    let (pause, receiver) = watch::channel(*requested.borrow());
    let operation = operation(receiver);
    tokio::pin!(operation);
    loop {
        tokio::select! {
            value = &mut operation => return Ok(value),
            _ = control.token.cancelled() => return Ok(operation.await),
            // Drop the watch Ref before awaiting readmission; resume needs a writer.
            _ = async { let _ = requested.wait_for(|paused| *paused).await; } => {
                pause.send_replace(true);
                drop(permit);
                let admission = acquire(&slots, control, true);
                tokio::select! {
                    value = &mut operation => return Ok(value),
                    next = admission => {
                        match next {
                            Ok(next) => { permit = next; pause.send_replace(false); }
                            Err(SmartZipError::Cancelled) => return Ok(operation.await),
                            Err(error) => return Err(error),
                        }
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct DeviceQueue {
    active: usize,
    next: u64,
    waiting: Vec<(u64, bool, RootControl)>,
}

struct DeviceAdmission {
    queue: Mutex<DeviceQueue>,
    revision: watch::Sender<()>,
    limit: usize,
}

struct Ticket<'a> {
    device: &'a DeviceAdmission,
    order: u64,
    admitted: bool,
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        let mut queue = self.device.queue.lock().unwrap();
        if self.admitted {
            queue.active -= 1;
        } else {
            queue.waiting.retain(|(order, _, _)| *order != self.order);
        }
        self.device.revision.send_replace(());
    }
}

struct Permit<'a> {
    _device: Ticket<'a>,
    _cpu: OwnedSemaphorePermit,
}

async fn acquire<'a>(
    device: &'a DeviceAdmission,
    control: &RootControl,
    decode: bool,
) -> Result<Permit<'a>> {
    let mut revision = device.revision.subscribe();
    let mut pause = control.pause.subscribe();
    let mut ticket = {
        let mut queue = device.queue.lock().unwrap();
        queue.next += 1;
        let order = queue.next;
        queue.waiting.push((order, decode, control.clone()));
        Ticket {
            device,
            order,
            admitted: false,
        }
    };
    loop {
        control.ready().await?;
        let _ = pause.borrow_and_update();
        let admitted = {
            let mut queue = device.queue.lock().unwrap();
            let next = queue
                .waiting
                .iter()
                .filter(|(_, _, c)| !*c.pause.borrow() && !c.token.is_cancelled())
                .min_by_key(|(order, decode, c)| {
                    (
                        !*decode,
                        std::cmp::Reverse(c.priority.load(Ordering::Relaxed)),
                        *order,
                    )
                });
            if queue.active < device.limit
                && next.is_some_and(|(order, _, _)| *order == ticket.order)
            {
                queue.waiting.retain(|(order, _, _)| *order != ticket.order);
                queue.active += 1;
                ticket.admitted = true;
                true
            } else {
                false
            }
        };
        if admitted {
            break;
        }
        tokio::select! {
            _ = control.token.cancelled() => return Err(SmartZipError::Cancelled),
            _ = revision.changed() => {},
            _ = pause.changed() => { device.revision.send_replace(()); },
        }
    }
    device.revision.send_replace(());
    static CPU: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let cpu = CPU
        .get_or_init(|| Arc::new(Semaphore::new(cpu_count())))
        .clone();
    let permit = tokio::select! {
        _ = control.token.cancelled() => return Err(SmartZipError::Cancelled),
        permit = cpu.acquire_owned() => permit.unwrap(),
    };
    Ok(Permit {
        _device: ticket,
        _cpu: permit,
    })
}

fn cpu_count() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

fn device_slots(path: &Path) -> Arc<DeviceAdmission> {
    static DEVICES: OnceLock<Mutex<HashMap<u64, Arc<DeviceAdmission>>>> = OnceLock::new();
    #[cfg(unix)]
    let device = {
        use std::os::unix::fs::MetadataExt;
        path.ancestors()
            .find_map(|p| std::fs::metadata(p).ok().map(|m| m.dev()))
            .unwrap_or(0)
    };
    #[cfg(not(unix))]
    let device = 0;
    DEVICES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .entry(device)
        .or_insert_with(|| {
            Arc::new(DeviceAdmission {
                queue: Mutex::default(),
                revision: watch::channel(()).0,
                // Paired APFS runs favored two slots over four or one per CPU.
                limit: cpu_count().min(2),
            })
        })
        .clone()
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
