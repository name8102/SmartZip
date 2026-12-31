//! Core domain types for SmartZip.

pub mod embedded;
pub mod error;
mod names;
pub use names::NameRules;
pub mod progress;
pub mod routing;
pub mod source;
pub mod task;

pub use embedded::{
    BusinessContainerKind, DetectionAction, DetectionDecision, DetectionKind, EmbeddedScanMode,
    FindingSummary, PayloadRef,
};
pub use error::{io_category, Result, SmartZipError};
pub use progress::{
    EncodingCandidate, EncodingDetectionResult, TaskEvent, TaskEventKind, TaskEventSink,
    TaskProgress,
};
pub use routing::{
    AdapterCapabilities, ArchiveFacts, ArchiveOperation, ArchiveRequirements,
    NegativeCapabilityKey, RejectedAdapter, RouteCandidate, RouteEvent, RoutePlan,
    TaskExecutionContext, TaskRouteContext,
};
pub use source::{ArchiveInput, OutputBudget};
pub use task::{ArchiveFormat, EncodingMode, NodeId, TaskId};
