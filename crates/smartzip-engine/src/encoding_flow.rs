//! Encoding mode resolve, zip assessment, mojibake heuristics.

use smartzip_core::EncodingMode;
use std::path::Path;

use crate::interactive::{
    EncodingConfirmationChoice, EncodingConfirmationContext, InteractiveEncodingPrompter,
};

pub(crate) fn encoding_mode_label(mode: &EncodingMode) -> String {
    match mode {
        EncodingMode::Auto => "auto".to_string(),
        EncodingMode::Override(name) => name.clone(),
        EncodingMode::PerMember(_) => "mixed".into(),
    }
}

pub(crate) fn applied_encoding_label(
    mode: &EncodingMode,
    assessment: Option<&EncodingConfirmationContext>,
) -> String {
    if *mode == EncodingMode::Auto {
        if let Some(assessment) = assessment.filter(|a| a.native_names) {
            return encoding_mode_label(&assessment.detected.selected);
        }
    }
    encoding_mode_label(mode)
}

pub(crate) async fn resolve_encoding_mode(
    archive_path: &Path,
    prepared: &crate::types::PreparedArchive,
    prompter: Option<&dyn InteractiveEncodingPrompter>,
) -> smartzip_core::Result<Option<EncodingMode>> {
    let requested = prepared.encoding_mode.clone();
    let force = prompter.is_some_and(|p| p.force_preview());
    let explicit = if force
        && prepared.zip_encoding_assessment.is_none()
        && prepared.candidate.detected_format == Some(smartzip_core::ArchiveFormat::Zip)
    {
        assess_zip_encoding(&prepared.input)
    } else {
        None
    };
    let assessment = prepared
        .zip_encoding_assessment
        .as_ref()
        .or(explicit.as_ref());
    if !force && requested != EncodingMode::Auto {
        return Ok(Some(requested));
    }

    let Some(assessment) = assessment else {
        return Ok(Some(requested));
    };

    if force || !assessment.suspicious_reasons.is_empty() {
        if let Some(prompter) = prompter {
            match prompter.prompt(archive_path, assessment).await {
                EncodingConfirmationChoice::RequireDecision => {
                    return Err(smartzip_core::SmartZipError::NameDecisionRequired);
                }
                EncodingConfirmationChoice::AcceptDetected => {}
                EncodingConfirmationChoice::Override(encoding) => {
                    return Ok(Some(EncodingMode::Override(encoding)));
                }
                EncodingConfirmationChoice::SkipArchive => {
                    return Ok(None);
                }
            }
        }
    }

    Ok(Some(if assessment.native_names {
        EncodingMode::Auto
    } else {
        assessment.detected.selected.clone()
    }))
}

pub(crate) fn assess_zip_encoding(
    input: &smartzip_core::ArchiveInput,
) -> Option<EncodingConfirmationContext> {
    assess_zip_names(&smartzip_archive::zip_names::read(input).ok()?)
}

pub fn assess_zip_names(
    entries: &[smartzip_archive::zip_names::ZipName],
) -> Option<EncodingConfirmationContext> {
    if entries.is_empty() {
        return None;
    }
    let (analysis, indices) = smartzip_archive::zip_names::assess(entries, 6);
    let native_names = analysis.counts.is_empty();
    let mixed = analysis.counts.len() > 1 || analysis.has_mixed_paths();
    let selected = if mixed {
        EncodingMode::PerMember(Default::default())
    } else {
        EncodingMode::Override(
            analysis
                .counts
                .keys()
                .next()
                .copied()
                .unwrap_or("UTF-8")
                .to_owned(),
        )
    };
    let preview_names: Vec<_> = indices
        .iter()
        .filter_map(|&index| {
            let i = index as usize;
            analysis.decode(
                i,
                smartzip_encoding::NameInput {
                    raw: &entries[i].raw_name,
                    native: entries[i].native_name(),
                },
            )
        })
        .collect();
    let mut suspicious_reasons = Vec::new();
    if mixed {
        suspicious_reasons.push("mixed filename encodings; identified per entry".into());
    }
    if analysis.confidence < 0.7 {
        suspicious_reasons.push(format!(
            "ambiguous filename(s), minimum confidence {:.0}%",
            analysis.confidence * 100.0
        ));
    }
    if preview_names
        .iter()
        .any(|s| smartzip_encoding::diagnose(s) != smartzip_encoding::Damage::None)
    {
        suspicious_reasons
            .push("possible previous decoding damage; review reversible repairs".into());
    }
    let mut candidates = Vec::new();
    let mut alternatives = Vec::new();
    let total = analysis.counts.values().sum::<usize>();
    for (&label, &count) in &analysis.counts {
        let confidence = if mixed {
            count as f32 / total as f32
        } else {
            analysis.confidence
        };
        candidates.push(smartzip_core::EncodingCandidate {
            name: label.to_owned(),
            confidence,
        });
    }
    if native_names {
        candidates.push(smartzip_core::EncodingCandidate {
            name: "UTF-8".into(),
            confidence: 1.0,
        });
    }
    if !native_names {
        for &label in smartzip_encoding::CANDIDATES {
            let Some(names) = indices
                .iter()
                .map(|&i| entries[i as usize].decode(label).map(|v| v.into_owned()))
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            if names != preview_names && !alternatives.iter().any(|(_, v)| v == &names) {
                alternatives.push((label.to_owned(), names));
            }
        }
    }
    Some(EncodingConfirmationContext {
        detected: smartzip_core::EncodingDetectionResult {
            selected,
            confidence: analysis.confidence,
            candidates,
        },
        preview_names,
        alternatives,
        suspicious_reasons,
        native_names,
    })
}
