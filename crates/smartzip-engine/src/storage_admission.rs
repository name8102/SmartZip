//! Process-local admission of CPU capacity and every backing storage resource of an operation.

use crate::{events::EventSink, task_manager::RootControl};
use smartzip_core::{ArchiveInput, Result, SmartZipError, TaskEvent, TaskEventKind, TaskId};
use smartzip_platform::storage::{StorageInfo, StorageResource};
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    future::Future,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::sync::{watch, Semaphore};

// Keep the measured two-slot policy. Topology changes which jobs share slots,
// not the capacity for any particular kind of storage.
const STORAGE_SLOTS: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Resource {
    Identified(StorageResource),
    Unresolved,
}

pub(crate) struct IoPlan {
    reads: Vec<StorageInfo>,
    writes: Vec<StorageInfo>,
    resources: Arc<[Resource]>,
}

pub(crate) fn archive_paths(input: &ArchiveInput) -> impl Iterator<Item = &Path> {
    std::iter::once(input.path.as_path()).chain(input.volumes.values().map(|p| p.as_path()))
}

impl IoPlan {
    pub fn new<'a>(
        mut probe: impl FnMut(&Path) -> StorageInfo,
        reads: impl IntoIterator<Item = &'a Path>,
        writes: impl IntoIterator<Item = &'a Path>,
    ) -> Self {
        fn collect<'a>(
            paths: impl IntoIterator<Item = &'a Path>,
            probe: &mut impl FnMut(&Path) -> StorageInfo,
        ) -> Vec<StorageInfo> {
            let mut storage = Vec::new();
            let mut seen = HashSet::new();
            for path in paths.into_iter().filter(|path| seen.insert(*path)) {
                let info = probe(path);
                if !storage.contains(&info) {
                    storage.push(info);
                }
            }
            storage
        }
        Self::from_storage(collect(reads, &mut probe), collect(writes, &mut probe))
    }

    pub fn read<'a>(
        probe: impl FnMut(&Path) -> StorageInfo,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> Self {
        Self::new(probe, paths, [])
    }

    fn from_storage(reads: Vec<StorageInfo>, writes: Vec<StorageInfo>) -> Self {
        let mut resources = HashSet::new();
        for storage in reads.iter().chain(&writes) {
            if storage.resources().is_empty() {
                resources.insert(Resource::Unresolved);
            } else {
                resources.extend(
                    storage
                        .resources()
                        .iter()
                        .cloned()
                        .map(Resource::Identified),
                );
            }
        }
        Self {
            reads,
            writes,
            resources: resources.into_iter().collect(),
        }
    }

    pub fn primary_write(&self) -> Option<&StorageInfo> {
        self.writes.first()
    }

    pub fn report(&self, events: &EventSink, task: &TaskId, operation: &str, source: &Path) {
        fn topology(storage: &StorageInfo) -> serde_json::Value {
            serde_json::json!({
                "kind": storage.kind().as_str(),
                "locality": storage.locality().as_str(),
                "filesystem": storage.fs_type(),
                "mount": storage.mount_point().map(Path::to_string_lossy),
                "devices": storage.device_ids().collect::<Vec<_>>(),
                "network_server": storage.network_server(),
                "resource_count": storage.resources().len(),
            })
        }
        let relationships: Vec<Vec<_>> = self
            .reads
            .iter()
            .map(|read| {
                self.writes
                    .iter()
                    .map(|w| read.relation(w).as_str())
                    .collect()
            })
            .collect();
        events.push(TaskEvent {
            task_id: task.clone(),
            kind: TaskEventKind::Decision {
                stage: "storage_admission".into(),
                action: "plan".into(),
                reason: operation.into(),
                policy_key: "io_concurrency".into(),
                source: "storage_probe".into(),
                detail: Some(
                    serde_json::json!({
                        "source": source.to_string_lossy(),
                        "reads": self.reads.iter().map(topology).collect::<Vec<_>>(),
                        "writes": self.writes.iter().map(topology).collect::<Vec<_>>(),
                        "read_write_relationships": relationships,
                        "cpu_slots": admission().cpu_limit,
                        "slots_per_resource": STORAGE_SLOTS,
                        "claimed_resources": self.resources.len(),
                    })
                    .to_string(),
                ),
            },
        });
    }

    pub async fn run<T>(
        &self,
        control: &RootControl,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let _permit = self.acquire(control).await?;
        operation.await
    }

    pub async fn acquire(&self, control: &RootControl) -> Result<impl Drop + '_> {
        admission().acquire(self, control, false).await
    }

    /// A producer with asynchronous writes must submit only while unpaused
    /// and keep one semaphore permit with each job through publication.
    /// It must also handle cancellation while paused without submitting work.
    pub async fn decode<T>(
        &self,
        control: &RootControl,
        drain: Option<(&Semaphore, u32)>,
        operation: impl FnOnce(watch::Receiver<bool>) -> T,
    ) -> Result<T::Output>
    where
        T: Future,
    {
        self.decode_with(admission(), control, drain, operation)
            .await
    }

    async fn decode_with<T>(
        &self,
        admission: &Admission,
        control: &RootControl,
        drain: Option<(&Semaphore, u32)>,
        operation: impl FnOnce(watch::Receiver<bool>) -> T,
    ) -> Result<T::Output>
    where
        T: Future,
    {
        let mut permit = admission.acquire(self, control, true).await?;
        control
            .parked
            .store(false, std::sync::atomic::Ordering::Release);
        let mut requested = control.pause.subscribe();
        let (pause, receiver) = watch::channel(*requested.borrow());
        let operation = operation(receiver);
        tokio::pin!(operation);
        loop {
            tokio::select! {
                value = &mut operation => return Ok(value),
                _ = control.token.cancelled() => return Ok(operation.await),
                // Do not hold the watch Ref while waiting for a resume.
                _ = async { let _ = requested.wait_for(|paused| *paused).await; } => {
                    pause.send_replace(true);
                    let drained = if let Some((semaphore, capacity)) = drain {
                        // Keep polling the operation to forward control to its
                        // worker, but retain admission until pending writes finish.
                        let permits = tokio::select! {
                            value = &mut operation => return Ok(value),
                            _ = control.token.cancelled() => return Ok(operation.await),
                            permits = semaphore.acquire_many(capacity) => permits,
                        };
                        Some(permits.map_err(|_| SmartZipError::BackendProtocolError {
                            backend: "storage admission".into(),
                            detail: "paused writer semaphore closed before drain".into(),
                        })?)
                    } else {
                        None
                    };
                    drop(permit);
                    // The producer remains paused until it holds all I/O seats
                    // again, and cancellation can still finish its own drain.
                    drop(drained);
                    let _drain_guard = crate::task_manager::Flag::set(&control.drained);
                    tokio::select! {
                        value = &mut operation => return Ok(value),
                        next = admission.acquire(self, control, true) => {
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
}

struct Waiter {
    order: u64,
    decode: bool,
    control: RootControl,
    resources: Arc<[Resource]>,
}

#[derive(Default)]
struct Queue {
    active: usize,
    occupied: HashMap<Resource, usize>,
    next: u64,
    waiting: Vec<Waiter>,
}

impl Queue {
    fn fits(&self, resources: &[Resource]) -> bool {
        resources
            .iter()
            .all(|r| self.occupied.get(r).copied().unwrap_or(0) < STORAGE_SLOTS)
    }

    fn remove_waiter(&mut self, order: u64) {
        if let Some(index) = self.waiting.iter().position(|w| w.order == order) {
            self.waiting.swap_remove(index);
        }
    }
}

struct Admission {
    queue: Mutex<Queue>,
    revision: watch::Sender<()>,
    cpu_limit: usize,
}

static ADMISSION: OnceLock<Admission> = OnceLock::new();

fn admission() -> &'static Admission {
    ADMISSION
        .get_or_init(|| Admission::new(std::thread::available_parallelism().map_or(1, usize::from)))
}

pub(crate) fn priority_changed() {
    if let Some(admission) = ADMISSION.get() {
        admission.revision.send_replace(());
    }
}

struct Ticket<'a> {
    admission: &'a Admission,
    resources: &'a [Resource],
    order: u64,
    granted: bool,
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        let mut queue = self.admission.queue.lock().unwrap();
        if self.granted {
            queue.active -= 1;
            for resource in self.resources {
                if let std::collections::hash_map::Entry::Occupied(mut entry) =
                    queue.occupied.entry(resource.clone())
                {
                    *entry.get_mut() -= 1;
                    if *entry.get() == 0 {
                        entry.remove();
                    }
                }
            }
        } else {
            queue.remove_waiter(self.order);
        }
        self.admission.revision.send_replace(());
    }
}

impl Admission {
    fn new(cpu_limit: usize) -> Self {
        Self {
            queue: Mutex::default(),
            revision: watch::channel(()).0,
            cpu_limit,
        }
    }

    async fn acquire<'a>(
        &'a self,
        plan: &'a IoPlan,
        control: &RootControl,
        decode: bool,
    ) -> Result<Ticket<'a>> {
        let mut revision = self.revision.subscribe();
        let mut pause = control.pause.subscribe();
        let mut ticket = {
            let mut queue = self.queue.lock().unwrap();
            let order = queue.next;
            queue.next += 1;
            queue.waiting.push(Waiter {
                order,
                decode,
                control: control.clone(),
                resources: Arc::clone(&plan.resources),
            });
            Ticket {
                admission: self,
                resources: &plan.resources,
                order,
                granted: false,
            }
        };
        loop {
            if control.token.is_cancelled() {
                return Err(SmartZipError::Cancelled);
            }
            if !control.drained.load(std::sync::atomic::Ordering::Acquire) && *pause.borrow() {
                control.ready().await?;
            }
            {
                let mut queue = self.queue.lock().unwrap();
                if !*pause.borrow()
                    && queue.active < self.cpu_limit
                    && queue.fits(ticket.resources)
                    && queue
                        .waiting
                        .iter()
                        .filter(|w| {
                            !w.control.token.is_cancelled()
                                && !*w.control.pause.borrow()
                                && queue.fits(&w.resources)
                        })
                        .min_by_key(|w| (!w.decode, Reverse(w.control.priority()), w.order))
                        .is_some_and(|w| w.order == ticket.order)
                {
                    queue.remove_waiter(ticket.order);
                    queue.active += 1;
                    for resource in ticket.resources {
                        *queue.occupied.entry(resource.clone()).or_insert(0) += 1;
                    }
                    ticket.granted = true;
                    self.revision.send_replace(());
                    return Ok(ticket);
                }
            }
            tokio::select! {
                _ = control.token.cancelled() => return Err(SmartZipError::Cancelled),
                _ = revision.changed() => {},
                _ = pause.changed() => { self.revision.send_replace(()); },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::task::Poll;

    use super::*;
    use futures_util::poll;
    use smartzip_platform::storage::StorageKind;
    use tokio_util::sync::CancellationToken;

    fn disk(mount: &str, devices: &[&str]) -> StorageInfo {
        StorageInfo::synthetic(StorageKind::SolidState, Some(mount), devices)
    }

    fn control() -> RootControl {
        RootControl::new(CancellationToken::new())
    }

    #[tokio::test]
    async fn joint_waiter_holds_neither_cpu_nor_its_free_destination() {
        let admission = Admission::new(4);
        let control = control();
        let a = disk("/source", &["a"]);
        let a_alias = disk("/different-mount-on-a", &["a"]);
        let b = disk("/target", &["b"]);
        let source = IoPlan::from_storage(vec![a.clone()], vec![]);
        let target = IoPlan::from_storage(vec![b.clone()], vec![]);
        let extraction = IoPlan::from_storage(vec![a_alias], vec![b]);

        let source_1 = admission.acquire(&source, &control, false).await.unwrap();
        let _source_2 = admission.acquire(&source, &control, false).await.unwrap();
        let mut extract = std::pin::pin!(admission.acquire(&extraction, &control, true));
        assert!(poll!(&mut extract).is_pending());
        let mut target_1 = std::pin::pin!(admission.acquire(&target, &control, false));
        let Poll::Ready(Ok(target_1)) = poll!(&mut target_1) else {
            panic!("a blocked read/write job must not reserve an available endpoint");
        };
        let mut target_2 = std::pin::pin!(admission.acquire(&target, &control, false));
        let Poll::Ready(Ok(_target_2)) = poll!(&mut target_2) else {
            panic!("a blocked read/write job must not reserve a CPU slot either");
        };

        drop(source_1);
        assert!(poll!(&mut extract).is_pending());
        drop(target_1);
        let Poll::Ready(Ok(_joint)) = poll!(&mut extract) else {
            panic!("joint operation should enter once both endpoints and CPU fit");
        };
        assert!(poll!(std::pin::pin!(admission.acquire(&source, &control, false))).is_pending());
        assert!(poll!(std::pin::pin!(admission.acquire(&target, &control, false))).is_pending());
    }

    #[tokio::test]
    async fn overlapping_multi_device_claims_count_each_device_once() {
        let admission = Admission::new(5);
        let control = control();
        let a = disk("/a", &["a"]);
        let b = disk("/b", &["b"]);
        let ab = disk("/ab", &["a", "b"]);
        let bc = disk("/bc", &["b", "c"]);
        let first = IoPlan::from_storage(vec![ab], vec![a.clone()]);
        let second = IoPlan::from_storage(vec![bc], vec![]);
        let only_a = IoPlan::from_storage(vec![a], vec![]);
        let only_b = IoPlan::from_storage(vec![b], vec![]);

        assert_eq!(first.resources.len(), 2);
        let _first = admission.acquire(&first, &control, true).await.unwrap();
        let _second = admission.acquire(&second, &control, false).await.unwrap();
        let mut a_waiter = std::pin::pin!(admission.acquire(&only_a, &control, false));
        let Poll::Ready(Ok(_a)) = poll!(&mut a_waiter) else {
            panic!("sharing B does not merge the A+B and B+C pools into one device");
        };
        assert!(poll!(std::pin::pin!(admission.acquire(&only_b, &control, false))).is_pending());
    }

    #[tokio::test]
    async fn decode_precedes_input_work_and_cancelled_head_releases_its_place() {
        let admission = Admission::new(1);
        let scan_control = control();
        let decode_control = control();
        let plan = IoPlan::from_storage(vec![disk("/source", &["a"])], vec![]);
        let other = IoPlan::from_storage(vec![disk("/other", &["b"])], vec![]);
        let holding = admission
            .acquire(&other, &scan_control, false)
            .await
            .unwrap();
        let mut scan = std::pin::pin!(admission.acquire(&plan, &scan_control, false));
        let mut decode = std::pin::pin!(admission.acquire(&plan, &decode_control, true));
        assert!(poll!(&mut scan).is_pending());
        assert!(poll!(&mut decode).is_pending());
        drop(holding);
        assert!(poll!(&mut scan).is_pending());
        decode_control.token.cancel();
        assert!(matches!(
            poll!(&mut decode),
            Poll::Ready(Err(SmartZipError::Cancelled))
        ));
        assert!(matches!(poll!(&mut scan), Poll::Ready(Ok(_))));
    }

    #[tokio::test]
    async fn pause_releases_joint_seats_and_resume_waits_for_both_again() {
        let admission = Admission::new(4);
        let decode_control = control();
        let reader = control();
        let a = disk("/source", &["a"]);
        let b = disk("/target", &["b"]);
        let source = IoPlan::from_storage(vec![a.clone()], vec![]);
        let target = IoPlan::from_storage(vec![b.clone()], vec![]);
        let extraction = IoPlan::from_storage(vec![a], vec![b]);

        let mut decode = std::pin::pin!(extraction.decode_with(
            &admission,
            &decode_control,
            None,
            |mut pause| async move {
                let _ = pause.wait_for(|p| *p).await.unwrap();
                let _ = pause.wait_for(|p| !*p).await.unwrap();
            },
        ));
        assert!(poll!(&mut decode).is_pending());
        decode_control.pause.send_replace(true);
        assert!(poll!(&mut decode).is_pending());
        let source_1 = admission.acquire(&source, &reader, false).await.unwrap();
        let _source_2 = admission.acquire(&source, &reader, false).await.unwrap();
        let target_1 = admission.acquire(&target, &reader, false).await.unwrap();
        let _target_2 = admission.acquire(&target, &reader, false).await.unwrap();

        decode_control.pause.send_replace(false);
        assert!(poll!(&mut decode).is_pending());
        drop(source_1);
        assert!(poll!(&mut decode).is_pending());
        drop(target_1);
        assert!(matches!(poll!(&mut decode), Poll::Ready(Ok(()))));
    }

    #[tokio::test]
    async fn pause_waits_for_async_writes_even_if_resume_arrives_during_drain() {
        let admission = Admission::new(1);
        let decode_control = control();
        let competing_control = control();
        let plan = IoPlan::from_storage(vec![disk("/source", &["a"])], vec![]);
        let writers = Semaphore::new(2);

        let mut decode = std::pin::pin!(plan.decode_with(
            &admission,
            &decode_control,
            Some((&writers, 2)),
            |mut pause| async move {
                let _ = pause.wait_for(|p| *p).await.unwrap();
                let _ = pause.wait_for(|p| !*p).await.unwrap();
            },
        ));
        assert!(poll!(&mut decode).is_pending());
        let pending_write = writers.acquire().await.unwrap();
        decode_control.pause.send_replace(true);
        assert!(poll!(&mut decode).is_pending());
        let mut competitor = std::pin::pin!(admission.acquire(&plan, &competing_control, true));
        assert!(poll!(&mut competitor).is_pending());

        decode_control.pause.send_replace(false);
        assert!(poll!(&mut decode).is_pending());
        assert!(poll!(&mut competitor).is_pending());
        drop(pending_write);
        assert!(poll!(&mut decode).is_pending());
        // No publication permits should remain held while suspended.
        assert_eq!(writers.available_permits(), 2);
        let Poll::Ready(Ok(competitor)) = poll!(&mut competitor) else {
            panic!("an older ready decoder should acquire before the resuming decoder");
        };
        assert!(poll!(&mut decode).is_pending());
        drop(competitor);
        assert!(matches!(poll!(&mut decode), Poll::Ready(Ok(()))));
    }

    #[tokio::test]
    async fn cancelled_while_draining_retains_admission_until_operation_finishes() {
        let admission = Admission::new(1);
        let decode_control = control();
        let competing_control = control();
        let plan = IoPlan::from_storage(vec![disk("/source", &["a"])], vec![]);
        let writers = Semaphore::new(2);

        let mut decode = std::pin::pin!(plan.decode_with(
            &admission,
            &decode_control,
            Some((&writers, 2)),
            |_| async {
                decode_control.token.cancelled().await;
                let _drained = writers.acquire_many(2).await.unwrap();
            },
        ));
        assert!(poll!(&mut decode).is_pending());
        let pending_write = writers.acquire().await.unwrap();
        decode_control.pause.send_replace(true);
        assert!(poll!(&mut decode).is_pending());
        let mut competitor = std::pin::pin!(admission.acquire(&plan, &competing_control, true));
        assert!(poll!(&mut competitor).is_pending());

        decode_control.token.cancel();
        assert!(poll!(&mut decode).is_pending());
        assert!(poll!(&mut competitor).is_pending());
        drop(pending_write);
        assert!(matches!(poll!(&mut decode), Poll::Ready(Ok(()))));
        assert!(matches!(poll!(&mut competitor), Poll::Ready(Ok(_))));
    }

    #[tokio::test]
    async fn forced_drop_runs_operation_cleanup_before_releasing_admission() {
        struct Cleanup<'a>(&'a Admission);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                assert_eq!(self.0.queue.lock().unwrap().active, 1);
            }
        }
        let admission = Admission::new(1);
        let decode_control = control();
        let plan = IoPlan::from_storage(vec![disk("/source", &["a"])], vec![]);
        let writers = Semaphore::new(2);
        let mut decode = Box::pin(plan.decode_with(
            &admission,
            &decode_control,
            Some((&writers, 2)),
            |_| async {
                let _cleanup = Cleanup(&admission);
                std::future::pending::<()>().await;
            },
        ));
        assert!(poll!(&mut decode).is_pending());
        let pending_write = writers.acquire().await.unwrap();
        decode_control.pause.send_replace(true);
        assert!(poll!(&mut decode).is_pending());
        drop(decode); // forced drop during pause/drain, not a graceful cancellation
        assert_eq!(admission.queue.lock().unwrap().active, 0);
        drop(pending_write);
        assert_eq!(writers.available_permits(), 2);
    }

    #[tokio::test]
    async fn cancelled_suspended_operation_finishes_without_resuming_or_readmitting() {
        let admission = Admission::new(1);
        let decode_control = control();
        let competing_control = control();
        let plan = IoPlan::from_storage(vec![disk("/source", &["a"])], vec![]);
        let writers = Semaphore::new(2);
        let mut decode = std::pin::pin!(plan.decode_with(
            &admission,
            &decode_control,
            Some((&writers, 2)),
            |mut pause| {
                let token = &decode_control.token;
                let writers = &writers;
                async move {
                    let _ = pause.wait_for(|p| *p).await.unwrap();
                    token.cancelled().await;
                    assert!(*pause.borrow());
                    let _drained = writers.acquire_many(2).await.unwrap();
                }
            },
        ));
        assert!(poll!(&mut decode).is_pending());
        decode_control.pause.send_replace(true);
        assert!(poll!(&mut decode).is_pending());
        let _competitor = admission
            .acquire(&plan, &competing_control, true)
            .await
            .unwrap();

        decode_control.token.cancel();
        assert!(matches!(poll!(&mut decode), Poll::Ready(Ok(()))));
    }

    #[test]
    fn diagnostics_distinguish_same_server_from_same_mount_and_report_backing_devices() {
        let network_read = StorageInfo::synthetic(StorageKind::Network, Some("/in"), &["nas"]);
        let network_write = StorageInfo::synthetic(StorageKind::Network, Some("/out"), &["nas"]);
        let local = disk("/local", &["a", "b"]);
        let plan = IoPlan::from_storage(vec![network_read, local], vec![network_write]);
        let events = EventSink::new(None);
        plan.report(&events, &TaskId::new(), "extract", Path::new("/in/a.zip"));
        let events = events.snapshot();
        let TaskEventKind::Decision {
            detail: Some(detail),
            ..
        } = &events[0].kind
        else {
            panic!("expected an admission decision");
        };
        let detail: serde_json::Value = serde_json::from_str(detail).unwrap();
        assert_eq!(detail["reads"][0]["network_server"], "nas");
        assert_eq!(detail["reads"][1]["devices"], serde_json::json!(["a", "b"]));
        assert_eq!(detail["read_write_relationships"][0][0], "same_server");
        assert_eq!(detail["read_write_relationships"][1][0], "unknown");
        assert_eq!(detail["claimed_resources"], 3);
    }

    #[tokio::test]
    async fn unresolved_paths_share_fallback_without_claiming_known_devices() {
        let admission = Admission::new(3);
        let control = control();
        let unknown =
            IoPlan::from_storage(vec![StorageInfo::default()], vec![StorageInfo::default()]);
        let known = IoPlan::from_storage(vec![disk("/mounted", &["b"])], vec![]);
        let _unknown_1 = admission.acquire(&unknown, &control, true).await.unwrap();
        let _unknown_2 = admission.acquire(&unknown, &control, false).await.unwrap();
        let mut waiting = std::pin::pin!(admission.acquire(&unknown, &control, false));
        assert!(poll!(&mut waiting).is_pending());
        let mut known = std::pin::pin!(admission.acquire(&known, &control, false));
        assert!(matches!(poll!(&mut known), Poll::Ready(Ok(_))));
    }
}
