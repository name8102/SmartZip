use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum EmbeddedScanMode {
    #[default]
    Auto,
    Ask,
    Largest,
    Aggressive,
    All,
    Ignore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DetectionKind {
    DirectArchive,
    DirectArchiveDisguised,
    PrependedCarrier,
    EmbeddedPayload,
    MultiPayload,
    BusinessContainer,
    NotArchive,
    Ambiguous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DetectionAction {
    ExtractDirect,
    CarveAndExtract,
    AskUser,
    SkipByDefault,
    ReportOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectionDecision {
    pub kind: DetectionKind,
    pub action: DetectionAction,
    pub selected_index: Option<usize>,
    pub findings_summary: Vec<FindingSummary>,
    pub archive_ratio: Option<f64>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FindingSummary {
    pub offset: u64,
    pub size: Option<u64>,
    pub format: String,
    pub confidence: String,
    pub ratio: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BusinessContainerKind {
    OfficeDocx,
    OfficeXlsx,
    OfficePptx,
    OpenDocument,
    WindowsPackage,
    Epub,
    Apk,
    Jar,
    Cbz,
    Cbr,
}

/// A version-bound choice. Offset and size are display evidence, not authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadRef {
    pub id: String,
    pub offset: u64,
    pub size: Option<u64>,
    pub format: crate::ArchiveFormat,
}
