use crate::progress::{TaskEvent, TaskEventKind, TaskEventSink};
use crate::task::TaskId;
use crate::ArchiveFormat;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Archive operation considered by backend routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveOperation {
    Probe,
    List,
    Test,
    Extract,
}

/// Concrete adapter metadata used by the router. This is deliberately limited
/// to decisions made by current production callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterCapabilities {
    pub operations: Vec<ArchiveOperation>,
    pub read_containers: Vec<ArchiveFormat>,
    pub supports_passwords: bool,
    pub supports_charset_override: bool,
}

impl AdapterCapabilities {
    pub fn supports(&self, operation: ArchiveOperation, container: Option<&ArchiveFormat>) -> bool {
        self.operations.contains(&operation)
            && container.is_none_or(|container| self.read_containers.contains(container))
    }
}

/// Archive facts consumed by routing. Codec observations are concrete strings
/// because they are only needed to scope task-local unsupported-codec cache hits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveFacts {
    pub container: Option<ArchiveFormat>,
    #[serde(default)]
    pub codecs: Vec<String>,
}

/// Request requirements used by current list/test/extract callers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveRequirements {
    pub password: bool,
    pub charset_override: bool,
    #[serde(default)]
    pub codecs: Vec<String>,
}

impl ArchiveRequirements {
    pub fn from_facts(facts: &ArchiveFacts) -> Self {
        Self {
            codecs: facts.codecs.clone(),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteCandidate {
    pub adapter_id: String,
    pub priority: i32,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedAdapter {
    pub adapter_id: String,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutePlan {
    pub operation: ArchiveOperation,
    pub container: Option<ArchiveFormat>,
    pub requirements: ArchiveRequirements,
    pub candidates: Vec<RouteCandidate>,
    pub rejected: Vec<RejectedAdapter>,
    pub forced_adapter: Option<String>,
}

/// Definitive task-local incompatibility. It is never persisted.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NegativeCapabilityKey {
    pub adapter_id: String,
    pub operation: ArchiveOperation,
    pub container: Option<ArchiveFormat>,
    pub codec: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TaskRouteContext {
    unsupported: HashMap<NegativeCapabilityKey, String>,
}

impl TaskRouteContext {
    pub fn record(&mut self, key: NegativeCapabilityKey, reason: impl Into<String>) {
        self.unsupported.insert(key, reason.into());
    }

    pub fn rejection(&self, key: &NegativeCapabilityKey) -> Option<&str> {
        self.unsupported.get(key).map(String::as_str)
    }
}

pub type VerifiedBytesSink = dyn Fn(
        u32,
        Vec<u8>,
        &std::path::Path,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
    + Send
    + Sync;

/// Per-workflow routing context. It keeps route observations and negative
/// decisions isolated when one router serves concurrent tasks.
#[derive(Clone)]
pub struct TaskExecutionContext {
    task_id: TaskId,
    sink: Arc<dyn TaskEventSink>,
    route: Arc<Mutex<TaskRouteContext>>,
    cancellation: tokio_util::sync::CancellationToken,
    archive_input: Option<crate::ArchiveInput>,
    output_budget: Option<Arc<dyn crate::OutputBudget>>,
    member_results: bool,
    sync_output: bool,
    verified_member: Option<Arc<dyn Fn(u32, &std::path::Path) + Send + Sync>>,
    verified_bytes: Option<Arc<VerifiedBytesSink>>,
    header_password: Option<Arc<str>>,
    signature_patterns: Option<Arc<Vec<Vec<u8>>>>,
    parked: Option<Arc<std::sync::atomic::AtomicBool>>,
    pause: Option<tokio::sync::watch::Receiver<bool>>,
}

struct DiscardingTaskEventSink;

impl TaskEventSink for DiscardingTaskEventSink {
    fn push(&self, _event: TaskEvent) {}
}

impl TaskExecutionContext {
    pub fn detached() -> Self {
        Self::detached_for(TaskId::new())
    }

    /// Detach a long-lived reader from a completed task's event sink without
    /// changing the native worker identity scoped to that task.
    pub fn detached_for(task_id: TaskId) -> Self {
        Self::new(task_id, Arc::new(DiscardingTaskEventSink))
    }

    pub fn new(task_id: TaskId, sink: Arc<dyn TaskEventSink>) -> Self {
        Self {
            task_id,
            sink,
            route: Arc::new(Mutex::new(TaskRouteContext::default())),
            cancellation: tokio_util::sync::CancellationToken::new(),
            archive_input: None,
            output_budget: None,
            member_results: false,
            sync_output: false,
            verified_member: None,
            verified_bytes: None,
            header_password: None,
            signature_patterns: None,
            parked: None,
            pause: None,
        }
    }

    pub fn with_cancellation(mut self, cancellation: tokio_util::sync::CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    pub fn with_archive_input(mut self, input: crate::ArchiveInput) -> Self {
        self.archive_input = Some(input);
        self
    }

    pub fn archive_input(&self) -> Option<&crate::ArchiveInput> {
        self.archive_input.as_ref()
    }

    pub fn with_output_budget(mut self, budget: Arc<dyn crate::OutputBudget>) -> Self {
        self.output_budget = Some(budget);
        self
    }

    /// Return verified output by index rather than failing the entire attempt.
    pub fn with_member_results(mut self) -> Self {
        self.member_results = true;
        self
    }

    /// Surface deferred remote write errors on the original file descriptor.
    pub fn with_output_sync(mut self, sync: bool) -> Self {
        self.sync_output = sync;
        self
    }

    pub fn sync_output(&self) -> bool {
        self.sync_output
    }

    pub fn member_results(&self) -> bool {
        self.member_results
    }

    pub fn with_pause(mut self, pause: tokio::sync::watch::Receiver<bool>) -> Self {
        self.pause = Some(pause);
        self
    }

    pub fn with_park_signal(mut self, signal: Arc<std::sync::atomic::AtomicBool>) -> Self {
        self.parked = Some(signal);
        self
    }

    pub fn worker_parked(&self, parked: bool) {
        if let Some(signal) = &self.parked {
            signal.store(parked, std::sync::atomic::Ordering::Release);
        }
    }

    pub fn pause(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        self.pause.clone()
    }

    pub fn on_verified_member(
        mut self,
        publish: Arc<dyn Fn(u32, &std::path::Path) + Send + Sync>,
    ) -> Self {
        self.verified_member = Some(publish);
        self
    }

    pub fn publish_verified_member(&self, index: u32, staged: &std::path::Path) -> bool {
        if let Some(publish) = &self.verified_member {
            publish(index, staged);
            true
        } else {
            false
        }
    }

    /// Optional fast path for a verified member that fits in one worker frame.
    pub fn on_verified_bytes(mut self, publish: Arc<VerifiedBytesSink>) -> Self {
        self.verified_bytes = Some(publish);
        self
    }

    pub fn verified_bytes(&self) -> Option<&VerifiedBytesSink> {
        self.verified_bytes.as_deref()
    }

    pub fn publishes_members(&self) -> bool {
        self.verified_member.is_some()
    }

    pub fn with_header_password(mut self, password: Arc<str>) -> Self {
        self.header_password = Some(password);
        self
    }

    pub fn header_password(&self) -> Option<&str> {
        self.header_password.as_deref()
    }

    pub fn with_signature_patterns(mut self, patterns: Arc<Vec<Vec<u8>>>) -> Self {
        self.signature_patterns = Some(patterns);
        self
    }

    pub fn signature_patterns(&self) -> Option<&[Vec<u8>]> {
        self.signature_patterns.as_deref().map(Vec::as_slice)
    }

    pub fn output_budget(&self) -> Option<Arc<dyn crate::OutputBudget>> {
        self.output_budget.clone()
    }

    /// Share this task's negative capability cache while routing a root's events
    /// and cancellation independently. Separate tasks still have separate caches.
    pub fn scoped(
        &self,
        sink: Arc<dyn TaskEventSink>,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> Self {
        Self {
            task_id: self.task_id.clone(),
            route: self.route.clone(),
            sink,
            cancellation,
            archive_input: self.archive_input.clone(),
            output_budget: self.output_budget.clone(),
            member_results: self.member_results,
            sync_output: self.sync_output,
            verified_member: self.verified_member.clone(),
            verified_bytes: self.verified_bytes.clone(),
            header_password: self.header_password.clone(),
            signature_patterns: self.signature_patterns.clone(),
            parked: self.parked.clone(),
            pause: self.pause.clone(),
        }
    }

    pub fn emit_progress(&self, progress: crate::TaskProgress) {
        self.sink.push(TaskEvent {
            task_id: self.task_id.clone(),
            kind: TaskEventKind::Progress(progress),
        });
    }

    pub fn task_id(&self) -> &TaskId {
        &self.task_id
    }

    pub fn cancellation_token(&self) -> tokio_util::sync::CancellationToken {
        self.cancellation.clone()
    }

    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    pub fn record_rejection(&self, key: NegativeCapabilityKey, reason: impl Into<String>) {
        self.route
            .lock()
            .expect("task route context lock poisoned")
            .record(key, reason);
    }

    pub fn rejection(&self, key: &NegativeCapabilityKey) -> Option<String> {
        self.route
            .lock()
            .expect("task route context lock poisoned")
            .rejection(key)
            .map(str::to_owned)
    }

    pub fn emit_route(&self, event: RouteEvent) {
        self.sink.push(TaskEvent {
            task_id: self.task_id.clone(),
            kind: TaskEventKind::Route(event),
        });
    }
}

/// Structured routing diagnostics. Payloads intentionally contain no command arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouteEvent {
    RoutePlanned { plan: RoutePlan },
    BackendAttemptStarted { adapter_id: String },
    BackendAttemptFailed { adapter_id: String, class: String },
    BackendAttemptCleaned { adapter_id: String },
    BackendSelected { adapter_id: String },
    RouteExhausted { attempted: Vec<String> },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_context_shares_cache_but_keeps_root_cancellation_independent() {
        let task = TaskExecutionContext::detached();
        let first = task.scoped(
            Arc::new(DiscardingTaskEventSink),
            task.cancellation_token().child_token(),
        );
        let second = task.scoped(
            Arc::new(DiscardingTaskEventSink),
            task.cancellation_token().child_token(),
        );
        let key = NegativeCapabilityKey {
            adapter_id: "backend".into(),
            operation: ArchiveOperation::Extract,
            container: None,
            codec: None,
        };
        first.record_rejection(key.clone(), "unsupported codec");
        assert_eq!(second.rejection(&key).as_deref(), Some("unsupported codec"));
        assert!(TaskExecutionContext::detached().rejection(&key).is_none());
        first.cancel();
        assert!(!second.is_cancelled());
        assert!(!task.is_cancelled());
        task.cancel();
        assert!(second.is_cancelled());
    }
}
