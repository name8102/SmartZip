//! Overlap NFS writeback for small, already authenticated native members.
//! Each job uses the attempt's private numeric path. Only a complete synced
//! file is linked/renamed into the visible namespace.
use super::members::Publisher;
use smartzip_core::TaskExecutionContext;
use std::{
    path::PathBuf,
    sync::{mpsc, Arc, Mutex},
    thread,
};

const WRITERS: usize = 8;

pub(super) struct WritePolicy {
    pub sync: bool,
    pub writers: usize,
}
impl WritePolicy {
    pub fn select<'a>(
        storage: Option<&smartzip_platform::storage::StorageInfo>,
        limits: &crate::budget::ExtractionLimits,
        members: impl Iterator<Item = &'a smartzip_archive::ArchiveEntry>,
    ) -> Self {
        use smartzip_platform::storage::StorageLocality;
        let sync = storage.is_some_and(|s| s.locality() == StorageLocality::Network);
        let mut writers = 0;
        if matches!(storage.and_then(|s| s.fs_type()), Some("nfs" | "nfs4"))
            && limits.max_output_bytes == 0
            && limits.max_files == 0
            && limits.min_free_bytes == 0
        {
            for member in members {
                // A payload-backed symlink needs its staged file for target validation.
                if member
                    .native
                    .as_ref()
                    .is_none_or(|n| n.kind != smartzip_archive::EntryKind::File)
                {
                    writers = 0;
                    break;
                }
                if member
                    .uncompressed_size
                    .is_some_and(|n| n > 0 && n <= smartzip_archive::worker::DATA_CHUNK as u64)
                {
                    writers = WRITERS.min(writers + 1);
                }
            }
        }
        Self { sync, writers }
    }

    pub fn description(&self) -> (&'static str, String) {
        if self.writers > 1 {
            (
                "parallel_verified_write",
                format!("NFS: {} writers, private staged publication", self.writers),
            )
        } else if self.sync {
            (
                "sync_staged_write",
                "sync remote data before staged publication".into(),
            )
        } else {
            ("staged_write", "verified staged publication".into())
        }
    }
}

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

type Job = (u32, Vec<u8>, PathBuf, OwnedSemaphorePermit);

pub(super) struct Writers {
    send: Option<Arc<mpsc::SyncSender<Job>>>,
    threads: Vec<thread::JoinHandle<()>>,
}
impl Writers {
    pub fn start(publisher: &Arc<Publisher>, n: usize) -> std::io::Result<Self> {
        let (send, receive) = mpsc::sync_channel(n);
        let receive = Arc::new(Mutex::new(receive));
        let mut pool = Self {
            send: Some(Arc::new(send)),
            threads: vec![],
        };
        for _ in 0..n {
            let receive = receive.clone();
            let publisher = publisher.clone();
            pool.threads
                .push(
                    thread::Builder::new()
                        .name("smartzip-nfs".into())
                        .spawn(move || loop {
                            let job = receive.lock().unwrap().recv();
                            let Ok((index, bytes, staged, _permit)) = job else {
                                break;
                            };
                            publisher.publish_bytes(index, &bytes, &staged);
                        })?,
                );
        }
        Ok(pool)
    }

    pub fn attach(
        &self,
        context: TaskExecutionContext,
        slots: Arc<Semaphore>,
    ) -> TaskExecutionContext {
        let send = Arc::downgrade(self.send.as_ref().unwrap());
        let paused = context
            .pause()
            .expect("decode admission supplies pause receiver");
        let token = context.cancellation_token();
        context.on_verified_bytes(Arc::new(move |index, bytes, root| {
            let path = root.join(index.to_string());
            let (mut paused, token, slots, send) =
                (paused.clone(), token.clone(), slots.clone(), send.clone());
            Box::pin(async move {
                let admit = async {
                    loop {
                        paused.wait_for(|p| !*p).await.ok()?;
                        let permit = slots.clone().acquire_owned().await.ok()?;
                        if !*paused.borrow() {
                            return Some(permit);
                        }
                    }
                };
                let permit = tokio::select! { biased;
                    _ = token.cancelled() => return,
                    permit = admit => permit,
                };
                if let (Some(send), Some(permit)) = (send.upgrade(), permit) {
                    // Each queued/running job owns a slot; the bounded queue always fits.
                    send.try_send((index, bytes, path, permit))
                        .expect("network writers exited");
                }
            })
        }))
    }
}
impl Drop for Writers {
    fn drop(&mut self) {
        self.send.take();
        for thread in self.threads.drain(..) {
            thread.join().expect("network writer panicked");
        }
    }
}
