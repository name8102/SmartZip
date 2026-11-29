//! Describe and rank physical payloads without turning carrier size into a gate.
use smartzip_core::{
    DetectionAction, DetectionDecision, DetectionKind, EmbeddedScanMode, FindingSummary,
};
use smartzip_scanner::EmbeddedArchiveFinding;

pub fn compute_ratio(file_size: u64, finding: &EmbeddedArchiveFinding) -> Option<f64> {
    (file_size != 0).then(|| {
        finding
            .size
            .unwrap_or(file_size.saturating_sub(finding.offset)) as f64
            / file_size as f64
    })
}

pub fn select_embedded_action(
    file_size: u64,
    findings: &[EmbeddedArchiveFinding],
    mode: EmbeddedScanMode,
    archive_extension: bool,
) -> DetectionDecision {
    let selected = findings.iter().enumerate().max_by_key(|(_, f)| {
        (
            f.size.unwrap_or(file_size.saturating_sub(f.offset)),
            f.confidence,
            std::cmp::Reverse(f.offset),
        )
    });
    let (kind, action, reason) = match selected {
        None => (
            DetectionKind::NotArchive,
            DetectionAction::ReportOnly,
            "no embedded findings",
        ),
        Some(_) if mode == EmbeddedScanMode::Ignore => (
            DetectionKind::EmbeddedPayload,
            DetectionAction::SkipByDefault,
            "deep scan disabled",
        ),
        Some((_, f)) if findings.len() == 1 && f.offset == 0 => (
            if archive_extension {
                DetectionKind::DirectArchive
            } else {
                DetectionKind::DirectArchiveDisguised
            },
            DetectionAction::ExtractDirect,
            "archive data begins at file start",
        ),
        Some(_) => (
            if findings.len() > 1 {
                DetectionKind::MultiPayload
            } else {
                DetectionKind::EmbeddedPayload
            },
            if mode == EmbeddedScanMode::Ask {
                DetectionAction::AskUser
            } else {
                DetectionAction::CarveAndExtract
            },
            "physical archive signatures within the carrier",
        ),
    };
    DetectionDecision {
        kind,
        action,
        selected_index: selected.map(|(i, _)| i),
        findings_summary: findings
            .iter()
            .map(|f| FindingSummary {
                offset: f.offset,
                size: f.size,
                format: f.format.as_str().into(),
                confidence: format!("{:?}", f.confidence).to_ascii_lowercase(),
                ratio: compute_ratio(file_size, f),
            })
            .collect(),
        archive_ratio: selected.and_then(|(_, f)| compute_ratio(file_size, f)),
        reason: reason.into(),
    }
}
