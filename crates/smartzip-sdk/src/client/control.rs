use anyhow::Result;
use tokio::{io::AsyncWriteExt, process::ChildStdin, sync::watch};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Running,
    Pausing,
    Paused,
    Cancelling,
    Cancelled,
}

/// One handle per sequential workflow, shared with its controller. The caller
/// still owns the final publication decision and must await the workflow.
#[derive(Clone)]
pub struct Control(watch::Sender<(u64, State)>);

impl Default for Control {
    fn default() -> Self {
        Self(watch::channel((0, State::Running)).0)
    }
}

impl Control {
    pub fn state(&self) -> State {
        self.0.borrow().1
    }

    /// Request a pause immediately. The future reports whether that same
    /// request reached a safe stop. A resumed or cancelled pause cannot
    /// borrow a later acknowledgement, even if the receiver missed updates.
    /// The future does not keep a dropped workflow alive.
    pub fn request_pause(&self) -> impl std::future::Future<Output = bool> + Send + 'static {
        let mut updates = self.0.subscribe();
        let requested = self.request(State::Pausing);
        async move {
            updates
                .wait_for(|&(epoch, state)| epoch != requested || state != State::Pausing)
                .await
                .is_ok_and(|snapshot| *snapshot == (requested, State::Paused))
        }
    }

    pub fn resume(&self) {
        self.request(State::Running);
    }
    pub fn cancel(&self) {
        self.request(State::Cancelling);
    }

    fn request(&self, next: State) -> u64 {
        let mut requested = 0;
        self.0.send_if_modified(|(epoch, current)| {
            let changed = !matches!(current, State::Cancelling | State::Cancelled)
                && *current != next
                && !(next == State::Pausing && *current == State::Paused);
            if changed {
                *epoch += 1;
                *current = next;
            }
            requested = *epoch;
            changed
        });
        requested
    }

    fn parked(&self, epoch: u64) {
        self.0.send_if_modified(|(n, state)| {
            if *n != epoch || *state != State::Pausing {
                return false;
            }
            *state = State::Paused;
            true
        });
    }

    /// Called only between children, never while a process can still write.
    pub(super) async fn checkpoint(&self) -> Result<()> {
        let mut updates = self.0.subscribe();
        loop {
            let (epoch, state) = *updates.borrow_and_update();
            match state {
                State::Running => return Ok(()),
                State::Pausing => self.parked(epoch),
                State::Paused => {
                    updates.changed().await?;
                }
                State::Cancelling | State::Cancelled => {
                    self.0.send_replace((epoch, State::Cancelled));
                    return Err(super::failure("cancelled"));
                }
            }
        }
    }
}

/// Match the service's command sequence to the caller's intent. A delayed
/// acknowledgment from before a resume must not satisfy a later pause.
#[derive(Default)]
pub(super) struct Session(std::sync::Mutex<(u64, u64)>);
impl Session {
    pub(super) fn acknowledge(&self, control: &Control, sequence: u64) {
        let (sent, epoch) = *self.0.lock().unwrap();
        if sent == sequence && sent != 0 {
            control.parked(epoch);
        }
    }

    fn sent(&self, epoch: u64) {
        let mut seq = self.0.lock().unwrap();
        seq.0 += 1;
        seq.1 = epoch;
    }

    pub(super) async fn drive(&self, control: &Control, mut input: ChildStdin) {
        let mut updates = control.0.subscribe();
        let mut last = None;
        loop {
            let (epoch, state) = *updates.borrow_and_update();
            if last != Some(epoch) && !(last.is_none() && state == State::Running) {
                let byte = match state {
                    State::Cancelling | State::Cancelled => b'c',
                    State::Running => b'r',
                    _ => b'p',
                };
                self.sent(epoch);
                if input.write_all(&[byte]).await.is_err() {
                    break;
                }
            }
            last = Some(epoch);
            if updates.changed().await.is_err() {
                break;
            }
        }
        // A broken command pipe can race a successful result. Read it to EOF.
        std::future::pending().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn pause_waiters_follow_their_own_epoch_without_retaining_the_workflow() {
        let handle = Control::default();
        let stale = handle.request_pause();
        handle.resume();
        let current = handle.request_pause();
        let epoch = handle.0.borrow().0;
        handle.parked(epoch);
        assert!(!stale.await);
        assert!(current.await);
        assert!(handle.request_pause().await);
        handle.resume();
        let cancelled = handle.request_pause();
        handle.cancel();
        assert!(!cancelled.await);
        let handle = Control::default();
        let abandoned = handle.request_pause();
        drop(handle);
        assert!(!abandoned.await);
    }

    #[test]
    fn pause_receipts_only_count_for_the_current_request() {
        // Enumerate user intent, delivery of the latest command, and both
        // fresh and stale receipts. The model tracks a pending wire number,
        // independently of how many user changes were coalesced in watch.
        for trace in 0..6u32.pow(6) {
            let handle = Control::default();
            let session = Session::default();
            let mut expected = State::Running;
            let mut wire = 0;
            let mut pending = None;
            let mut actions = trace;
            for _ in 0..6 {
                match actions % 6 {
                    0 => {
                        drop(handle.request_pause());
                        if expected == State::Running {
                            expected = State::Pausing;
                        }
                    }
                    1 => {
                        handle.resume();
                        if expected != State::Cancelling {
                            expected = State::Running;
                            pending = None;
                        }
                    }
                    2 => {
                        handle.cancel();
                        expected = State::Cancelling;
                        pending = None;
                    }
                    3 => {
                        wire += 1;
                        session.sent(handle.0.borrow().0);
                        pending = (expected == State::Pausing).then_some(wire);
                    }
                    action => {
                        let reply = if action == 4 { wire } else { 1 };
                        session.acknowledge(&handle, reply);
                        if pending == Some(reply) {
                            expected = State::Paused;
                            pending = None;
                        }
                    }
                }
                assert_eq!(
                    handle.state(),
                    expected,
                    "trace {trace}, remaining {actions}"
                );
                actions /= 6;
            }
        }
    }
}
