pub mod alias;
mod explicit;
pub use explicit::ExplicitVolumes;
pub mod directory;
pub mod fingerprint;
pub mod sequence;

use directory::{DirectoryIndexCache, DirectoryVolumeIndex};
use sequence::{generate_single_token_hypotheses, SequenceHypothesis};
use smartzip_archive::volume_probe::{probe_volume_structure, VolumeProbeResult};
use smartzip_core::ArchiveFormat;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, serde::Serialize, Clone, PartialEq, Eq)]
pub enum VolumeWarning {
    UnverifiedLength,
    Incomplete { reason: String },
    FilenameGap { from: u64, to: u64 },
    PrefixClipped { clipped: usize },
    SuffixClipped { clipped: usize },
}

#[derive(Debug, serde::Serialize, Clone)]
pub struct VolumeProblem {
    pub reason: String,
    pub format: Option<ArchiveFormat>,
}

#[derive(Debug, serde::Serialize, Clone)]
pub struct VolumeMember {
    pub path: PathBuf,
    pub filename_ordinal: Option<u64>,
    pub logical_index: Option<u32>,
}

#[derive(Debug, serde::Serialize, Clone, PartialEq, Eq)]
pub enum ZipSplitKind {
    Spanned, // .z01 + .zip (ZIP's own multi-disk)
    Raw,     // .zip.001 style (raw byte split, e.g., 7z -v)
    Unknown, // not proven
}
#[derive(Debug, serde::Serialize, Clone)]
pub struct VolumeSet {
    pub format: ArchiveFormat,
    pub entrypoint: PathBuf,
    pub members: Vec<VolumeMember>,
    pub expected_volume_count: Option<u32>,
    pub expected_logical_size: Option<u64>,
    pub zip_kind: Option<ZipSplitKind>,
}

#[derive(Debug, serde::Serialize, Clone)]
pub struct VolumeSetHypothesis {
    /// A complete, structurally plausible grouping available for extraction trials.
    pub trial_set: Option<VolumeSet>,
    pub format: ArchiveFormat,
    pub members: Vec<VolumeMember>,
    pub warnings: Vec<VolumeWarning>,
}

#[derive(Debug, serde::Serialize, Clone)]
#[serde(tag = "status", content = "details", rename_all = "snake_case")]
pub enum VolumeResolution {
    Single,
    Resolved(VolumeSet),
    ResolvedWithWarnings {
        set: VolumeSet,
        warnings: Vec<VolumeWarning>,
    },
    Incomplete(VolumeProblem),
    GroupingAmbiguous {
        hypotheses: Vec<VolumeSetHypothesis>,
    },
}

impl std::fmt::Display for VolumeWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Incomplete { reason } => write!(f, "分卷不完整：{reason}"),
            Self::UnverifiedLength => {
                f.write_str("流格式没有总卷数或总长度，请核对末卷；保留所有源卷")
            }
            Self::FilenameGap { from, to } => write!(f, "编号从 {from} 跳到 {to}，请核对顺序"),
            Self::PrefixClipped { clipped } => write!(f, "已排除开头 {clipped} 个无关文件"),
            Self::SuffixClipped { clipped } => write!(f, "已排除末尾 {clipped} 个无关文件"),
        }
    }
}

impl VolumeResolution {
    /// Borrow a resolved set without making callers distinguish warning variants.
    pub fn resolved_set(&self) -> Option<&VolumeSet> {
        match self {
            Self::Resolved(set) | Self::ResolvedWithWarnings { set, .. } => Some(set),
            _ => None,
        }
    }

    /// Preserve unresolved diagnostics for the caller instead of discarding them.
    pub fn into_resolved_parts(self) -> Result<(VolumeSet, Vec<VolumeWarning>), Self> {
        match self {
            Self::Resolved(set) => Ok((set, Vec::new())),
            Self::ResolvedWithWarnings { set, warnings } => Ok((set, warnings)),
            other => Err(other),
        }
    }

    fn resolved(set: VolumeSet, warnings: Vec<VolumeWarning>) -> Self {
        if warnings.is_empty() {
            Self::Resolved(set)
        } else {
            Self::ResolvedWithWarnings { set, warnings }
        }
    }
}

/// Resolved logical volume names for list and extract callers, without filesystem aliases.
#[derive(Clone)]
pub enum VolumePreparation {
    Single(crate::types::ExtractionCandidate),
    Resolved {
        candidate: crate::types::ExtractionCandidate,
        archive_path: PathBuf,
        set: VolumeSet,
        warnings: Vec<VolumeWarning>,
        input: smartzip_core::ArchiveInput,
    },
    Incomplete {
        candidate: crate::types::ExtractionCandidate,
        problem: VolumeProblem,
    },
    GroupingAmbiguous {
        candidate: crate::types::ExtractionCandidate,
        hypotheses: Vec<VolumeSetHypothesis>,
    },
}

impl VolumePreparation {
    pub fn candidate(&self) -> &crate::types::ExtractionCandidate {
        match self {
            Self::Single(candidate)
            | Self::Incomplete { candidate, .. }
            | Self::GroupingAmbiguous { candidate, .. }
            | Self::Resolved { candidate, .. } => candidate,
        }
    }
}

/// Shared resolver producing canonical outcomes.
/// This is the single resolution layer for list/extract and nested candidates.
/// Directory enumeration is cached within a task via DirectoryIndexCache.
pub struct VolumeResolver {
    cache: DirectoryIndexCache,
    selected: Option<HashMap<PathBuf, DirectoryVolumeIndex>>,
    directory_evidence: std::collections::HashMap<PathBuf, (std::time::SystemTime, bool)>,
}

impl Default for VolumeResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl VolumeResolver {
    pub fn new() -> Self {
        Self {
            cache: DirectoryIndexCache::default(),
            selected: None,
            directory_evidence: Default::default(),
        }
    }

    pub(crate) fn for_selection(paths: &[PathBuf]) -> Self {
        let mut dirs = HashMap::<PathBuf, Vec<PathBuf>>::new();
        for path in paths {
            if let Some(dir) = path.parent() {
                dirs.entry(dir.into()).or_default().push(path.clone());
            }
        }
        let indexes = dirs
            .into_iter()
            .map(|(dir, files)| {
                let index = DirectoryVolumeIndex::from_paths(&dir, files);
                (dir, index)
            })
            .collect();
        Self {
            selected: Some(indexes),
            ..Self::new()
        }
    }

    /// Resolve a seed path (physical file selected by user or nested).
    /// Embedded findings at non-zero offset bypass sibling discovery.
    pub fn resolve(&mut self, candidate: &crate::types::ExtractionCandidate) -> VolumeResolution {
        if candidate.embedded_offset.is_some_and(|off| off > 0)
            || (candidate.source == crate::types::CandidateSource::EmbeddedFinding
                && candidate.embedded_offset.is_some())
        {
            return VolumeResolution::Single;
        }
        let path = &candidate.path;
        let Some(parent) = path.parent() else {
            return VolumeResolution::Single;
        };
        // Path::parent("a.001") is "", which cannot be passed to read_dir.
        if parent.as_os_str().is_empty() {
            let mut absolute = candidate.clone();
            let Ok(path) = std::path::absolute(path) else {
                return VolumeResolution::Single;
            };
            absolute.path = path;
            return self.resolve(&absolute);
        }

        // Check if file exists and is regular file.
        match std::fs::symlink_metadata(path) {
            Ok(m) if m.is_file() => {}
            _ => return VolumeResolution::Single,
        };
        // Ordinary headers (JPEG, PDF, etc.) can also occur at the start of a
        // raw continuation. Use the directory's actual volume anchor below.
        let probe = probe_volume_structure(path);
        match &probe {
            VolumeProbeResult::Standalone(_) => {
                // Strong standalone structure should bypass sibling discovery entirely.
                return VolumeResolution::Single;
            }
            VolumeProbeResult::NotApplicable => {
                // No strong evidence; continue to check if filename hypothesis exists.
                // If no hypothesis, then Single.
            }
            VolumeProbeResult::MultiVolume(_) | VolumeProbeResult::PossiblyMultiVolume(_) => {
                // Need directory hypothesis path. If probe is definite MultiVolume and we later find no hypothesis, we will return Incomplete.
            }
        }

        let selection = self.selected.as_ref().and_then(|dirs| dirs.get(parent));
        if let Some(resolution) = standard_stream_parts(path, selection) {
            return resolution;
        }
        // Plain unnumbered files cannot belong to any ordinal hypothesis.
        // Avoid probing the entire Downloads directory for every user input.
        if probe == VolumeProbeResult::NotApplicable {
            use unicode_normalization::UnicodeNormalization;
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .nfkc()
                .collect::<String>();
            if sequence::parse_ordinal_tokens(&name).is_empty()
                && !matches!(
                    path.extension()
                        .and_then(|s| s.to_str())
                        .map(str::to_ascii_lowercase)
                        .as_deref(),
                    Some("rar" | "zip")
                )
            {
                return VolumeResolution::Single;
            }
        }
        // A raw continuation can be paired only with an actual volume anchor.
        // Cache negative directory evidence before generating name hypotheses:
        // numbered ordinary members (e.g. thousands of text files) share it.
        if probe == VolumeProbeResult::NotApplicable && !self.has_volume_anchor(parent) {
            return orphan_resolution(path);
        }

        // Need directory index only when sibling discovery required.
        // For NotApplicable but possibly raw continuation (7z chunk without header), we still need hypothesis if ordinal exists.
        // So attempt to load directory index and generate hypotheses.
        let index = match &self.selected {
            Some(dirs) => &dirs[parent],
            None => match self.cache.get_or_index(parent) {
                Ok(idx) => idx,
                Err(_) => return VolumeResolution::Single,
            },
        };

        // If probe was Standalone we already returned. For NotApplicable without sequence evidence, return Single.
        // Native ZIP disk names change extension (.z01 ... .zip), not a token
        // in the basename. Prefer that family before interpreting basename
        // digits (or the digits in .z01) as an unrelated sequence. Structural
        // validation below still checks completeness and archive format.
        let zip_hypothesis = index.find_file(path).and_then(|file| {
            let (base, ext) = split_base_ext(&file.normalized_name)?;
            is_zip_volume_extension(ext).then(|| zip_fallback_hypothesis(base, index))?
        });
        let mut hypotheses = match zip_hypothesis {
            Some(hypothesis) => vec![hypothesis],
            None => generate_single_token_hypotheses(path, index),
        };
        if hypotheses.is_empty() {
            // Try format-specific fallback for ZIP/RAR split where extensions differ, but still validate via same structural path.
            if let Some(fallback_hyp) = try_fallback_hypothesis(path, index, &probe) {
                hypotheses = vec![fallback_hyp];
            } else {
                match probe {
                    VolumeProbeResult::MultiVolume(structure) => {
                        return VolumeResolution::Incomplete(VolumeProblem {
                            reason: format!(
                                "archive requires additional volumes ({} probe)",
                                structure.format.as_str()
                            ),
                            format: Some(structure.format),
                        });
                    }
                    _ => return VolumeResolution::Single,
                }
            }
        }

        // For each filename hypothesis, try each candidate archive format separately (format is part of hypothesis, not global first-hit)
        let mut resolved_hypotheses = Vec::new();
        let mut incomplete_reasons = Vec::new();
        let mut ambiguous_hypotheses = Vec::new();

        // One snapshot per resolution, never reused for a later open or write.
        let mut probes = HashMap::from([(path.as_path(), probe.clone())]);
        for hyp in hypotheses {
            let formats = collect_candidate_formats(&hyp, &probe, &mut probes);
            if formats.is_empty() {
                continue;
            }
            let slots = candidate_slots(&hyp, index);
            for &path in slots.values().flatten() {
                probes
                    .entry(path)
                    .or_insert_with(|| probe_volume_structure(path));
            }
            for format in formats {
                let outcome = resolve_hypothesis(&slots, hyp.has_gap, &probe, &probes, format);
                match outcome {
                    HypothesisOutcome::Resolved { set, warnings } => {
                        resolved_hypotheses.push((set, warnings))
                    }
                    HypothesisOutcome::Incomplete(problem) => incomplete_reasons.push(problem),
                    HypothesisOutcome::Ambiguous(hypo) => ambiguous_hypotheses.push(hypo),
                    HypothesisOutcome::NotViable => {}
                }
            }
        }

        // P1-6/7: any plausible alternative (ambiguous or incomplete with different grouping) makes GroupingAmbiguous.
        if !ambiguous_hypotheses.is_empty()
            || (!incomplete_reasons.is_empty() && !resolved_hypotheses.is_empty())
        {
            let mut hypos = ambiguous_hypotheses;
            for (set, warnings) in resolved_hypotheses {
                hypos.push(VolumeSetHypothesis {
                    trial_set: Some(set.clone()),
                    format: set.format.clone(),
                    members: set.members.clone(),
                    warnings,
                });
            }
            for prob in incomplete_reasons {
                // Represent incomplete as a hypothesis with empty members but with problem as warning for debugging
                hypos.push(VolumeSetHypothesis {
                    trial_set: None,
                    format: prob
                        .format
                        .clone()
                        .unwrap_or(ArchiveFormat::Unknown("unknown".into())),
                    members: Vec::new(),
                    warnings: vec![VolumeWarning::Incomplete {
                        reason: prob.reason,
                    }],
                });
            }
            return VolumeResolution::GroupingAmbiguous { hypotheses: hypos };
        }
        if !incomplete_reasons.is_empty() {
            return VolumeResolution::Incomplete(incomplete_reasons.into_iter().next().unwrap());
        }
        if resolved_hypotheses.len() == 1 {
            let (set, warnings) = resolved_hypotheses.into_iter().next().unwrap();
            return VolumeResolution::resolved(set, warnings);
        }
        if resolved_hypotheses.len() > 1 {
            // Multiple distinct plausible groupings -> GroupingAmbiguous
            // Need to distinguish if they are actually same member set (coalesced) – then treat as one.
            // Coalesce identical logical streams, never different orders of the same files.
            let mut unique: Vec<VolumeSet> = Vec::new();
            for (set, _) in &resolved_hypotheses {
                if !unique.iter().any(|u| same_member_set(u, set)) {
                    unique.push(set.clone());
                }
            }
            if unique.len() == 1 {
                let (set, warnings) = resolved_hypotheses.into_iter().next().unwrap();
                return VolumeResolution::resolved(set, warnings);
            }
            let hypos: Vec<VolumeSetHypothesis> = resolved_hypotheses
                .into_iter()
                .map(|(set, warnings)| VolumeSetHypothesis {
                    trial_set: Some(set.clone()),
                    format: set.format.clone(),
                    members: set.members.clone(),
                    warnings,
                })
                .collect();
            return VolumeResolution::GroupingAmbiguous { hypotheses: hypos };
        }
        // No plausible hypothesis
        orphan_resolution(path)
    }

    /// Resolve one candidate through the shared integration path.
    fn has_volume_anchor(&mut self, directory: &Path) -> bool {
        let Ok(modified) = std::fs::metadata(directory).and_then(|m| m.modified()) else {
            return true;
        };
        if let Some((saved, evidence)) = self.directory_evidence.get(directory) {
            if *saved == modified {
                return *evidence;
            }
        }
        if let Some(dirs) = &self.selected {
            let evidence = dirs[directory].files.iter().any(|file| {
                matches!(
                    probe_volume_structure(&file.path),
                    VolumeProbeResult::MultiVolume(_) | VolumeProbeResult::PossiblyMultiVolume(_)
                )
            });
            self.directory_evidence
                .insert(directory.into(), (modified, evidence));
            return evidence;
        }
        let Ok(entries) = std::fs::read_dir(directory) else {
            return true;
        };
        let evidence = entries.into_iter().any(|entry| {
            let Ok(entry) = entry else {
                return true;
            };
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                return false;
            }
            matches!(
                probe_volume_structure(&entry.path()),
                VolumeProbeResult::MultiVolume(_) | VolumeProbeResult::PossiblyMultiVolume(_)
            )
        });
        self.directory_evidence
            .insert(directory.to_path_buf(), (modified, evidence));
        evidence
    }

    pub fn prepare(&mut self, candidate: crate::types::ExtractionCandidate) -> VolumePreparation {
        let resolution = self.resolve(&candidate);
        self.prepare_resolution(candidate, resolution)
    }

    /// Prepare a resolution already produced by this resolver. Root
    /// coalescing uses this to avoid resolving the same explicit volume member
    /// twice before the workflow loop.
    pub fn prepare_resolution(
        &mut self,
        mut candidate: crate::types::ExtractionCandidate,
        resolution: VolumeResolution,
    ) -> VolumePreparation {
        match resolution.into_resolved_parts() {
            Ok((set, warnings)) => prepare_resolved(&mut candidate, set, warnings),
            Err(VolumeResolution::Single) => VolumePreparation::Single(candidate),
            Err(VolumeResolution::Incomplete(problem)) => {
                VolumePreparation::Incomplete { candidate, problem }
            }
            Err(VolumeResolution::GroupingAmbiguous { hypotheses }) => {
                VolumePreparation::GroupingAmbiguous {
                    candidate,
                    hypotheses,
                }
            }
            Err(VolumeResolution::Resolved(_) | VolumeResolution::ResolvedWithWarnings { .. }) => {
                unreachable!("resolved variants are returned as Ok")
            }
        }
    }
}

fn split_suffix(path: &Path) -> Option<&str> {
    let suffix = path.extension()?.to_str()?;
    (suffix.len() >= 3 && suffix.bytes().all(|b| b.is_ascii_digit())).then_some(suffix)
}

fn orphan_resolution(path: &Path) -> VolumeResolution {
    if let Some(suffix) = split_suffix(path) {
        if let Some(format) = path
            .file_stem()
            .and_then(crate::nested::format_from_extension)
        {
            if suffix.parse::<u32>().is_ok_and(|n| n > 1) {
                return VolumeResolution::Incomplete(VolumeProblem {
                    reason: "no matching first part for this continuation".into(),
                    format: Some(format),
                });
            }
        }
    }
    VolumeResolution::Single
}

/// Raw compressed streams do not contain a volume table. Require both a
/// conventional numeric suffix and a matching first-part signature. Never
/// mix these weaker naming observations with the 7z/ZIP/RAR hypotheses.
fn standard_stream_parts(
    path: &Path,
    selection: Option<&DirectoryVolumeIndex>,
) -> Option<VolumeResolution> {
    use smartzip_archive::volumes::{VolumeFamily, VolumeSet as Observed};
    split_suffix(path)?;
    let format = crate::nested::format_from_extension(path.file_stem()?)?;
    if matches!(
        format,
        ArchiveFormat::SevenZip | ArchiveFormat::Zip | ArchiveFormat::Rar
    ) {
        return None;
    }
    let observed = match selection {
        None => Observed::collect(path),
        Some(index) => Observed::selected(path, index.files.iter().map(|f| f.path.as_path())),
    }
    .ok()?;
    if observed.family != VolumeFamily::ByteSplit || observed.format.as_ref() != Some(&format) {
        return None;
    }
    if observed.ambiguous || !observed.missing.is_empty() || !observed.unreadable.is_empty() {
        let reason = observed
            .missing
            .first()
            .or_else(|| observed.unreadable.first())
            .map(|p| format!("missing or unreadable volume {}", p.display()))
            .unwrap_or_else(|| observed.issues.join("; "));
        return Some(VolumeResolution::Incomplete(VolumeProblem {
            reason,
            format: Some(format),
        }));
    }
    if observed.members.len() < 2 {
        return None;
    }
    let members = observed
        .members
        .into_iter()
        .map(|m| VolumeMember {
            path: m.path,
            filename_ordinal: Some(m.number.into()),
            logical_index: m.number.checked_sub(1),
        })
        .collect();
    Some(VolumeResolution::ResolvedWithWarnings {
        set: VolumeSet {
            format,
            entrypoint: observed.entrypoint,
            members,
            expected_volume_count: None,
            expected_logical_size: None,
            zip_kind: None,
        },
        warnings: vec![VolumeWarning::UnverifiedLength],
    })
}

fn prepare_resolved(
    candidate: &mut crate::types::ExtractionCandidate,
    set: VolumeSet,
    warnings: Vec<VolumeWarning>,
) -> VolumePreparation {
    let (archive_path, input) = volume_input(&set);
    candidate.detected_format = Some(set.format.clone());
    VolumePreparation::Resolved {
        candidate: candidate.clone(),
        archive_path,
        set,
        warnings,
        input,
    }
}

fn volume_input(set: &VolumeSet) -> (PathBuf, smartzip_core::ArchiveInput) {
    let raw_zip = set.zip_kind == Some(ZipSplitKind::Raw);
    let total = set.members.len();
    let mut volumes = std::collections::BTreeMap::new();
    let mut names = Vec::with_capacity(total);
    let stream_name = set
        .entrypoint
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| crate::nested::format_from_extension(stem).as_ref() == Some(&set.format))
        .map(str::to_owned)
        .unwrap_or_else(|| format!("payload.{}", set.format.as_str()));
    for (index, member) in set.members.iter().enumerate() {
        let seq = index + 1;
        let name = match set.format {
            ArchiveFormat::SevenZip => format!("payload.7z.{seq:03}"),
            ArchiveFormat::Rar => format!("payload.part{seq:02}.rar"),
            ArchiveFormat::Zip if raw_zip => format!("payload.zip.{seq:03}"),
            ArchiveFormat::Zip if seq == total => "payload.zip".into(),
            ArchiveFormat::Zip => format!("payload.z{seq:02}"),
            _ => format!("{stream_name}.{seq:03}"),
        };
        volumes.insert(name.clone(), member.path.clone());
        names.push(name);
    }
    let index = if set.format == ArchiveFormat::Zip && !raw_zip {
        total - 1
    } else {
        0
    };
    (
        PathBuf::from(&names[index]),
        smartzip_core::ArchiveInput {
            path: set.members[index].path.clone(),
            offset: 0,
            length: None,
            volumes,
        },
    )
}

enum HypothesisOutcome {
    Resolved {
        set: VolumeSet,
        warnings: Vec<VolumeWarning>,
    },
    Incomplete(VolumeProblem),
    Ambiguous(VolumeSetHypothesis),
    NotViable,
}

type Slots<'a> = BTreeMap<u64, Vec<&'a Path>>;
type Probes<'a> = HashMap<&'a Path, VolumeProbeResult>;

fn collect_candidate_formats<'a>(
    hyp: &SequenceHypothesis<'a>,
    seed_probe: &VolumeProbeResult,
    probes: &mut Probes<'a>,
) -> Vec<ArchiveFormat> {
    let mut standalone = None;
    let mut formats: Vec<ArchiveFormat> = Vec::new();
    let mut seen: HashSet<ArchiveFormat> = HashSet::new();
    let mut add = |fmt: ArchiveFormat| {
        if seen.insert(fmt.clone()) {
            formats.push(fmt);
        }
    };
    match seed_probe {
        VolumeProbeResult::MultiVolume(s) | VolumeProbeResult::PossiblyMultiVolume(s) => {
            add(s.format.clone())
        }
        VolumeProbeResult::Standalone(f) => add(f.clone()),
        _ => {}
    }
    for files in hyp.groups.values() {
        for f in files {
            match probes
                .entry(f.path.as_path())
                .or_insert_with(|| probe_volume_structure(&f.path))
            {
                VolumeProbeResult::MultiVolume(s) | VolumeProbeResult::PossiblyMultiVolume(s) => {
                    add(s.format.clone())
                }
                VolumeProbeResult::Standalone(f) if standalone.is_none() => {
                    standalone = Some(f.clone())
                }
                _ => {}
            }
        }
    }
    if formats.is_empty() {
        formats.extend(standalone);
    }
    formats
}

fn candidate_slots<'a>(hyp: &SequenceHypothesis<'a>, index: &'a DirectoryVolumeIndex) -> Slots<'a> {
    let mut slots: Slots = hyp
        .groups
        .iter()
        .map(|(&ord, files)| (ord, files.iter().map(|f| f.path.as_path()).collect()))
        .collect();
    for (path, stripped_norm) in
        alias::collect_alias_candidates(&index.files, &hyp.prefix, &hyp.suffix)
    {
        let mid_start = hyp.prefix.len();
        let mid_end = stripped_norm.len() - hyp.suffix.len();
        if mid_start > mid_end {
            continue;
        }
        let mid = stripped_norm[mid_start..mid_end].trim();
        if mid.is_empty() {
            continue;
        }
        let parsed = mid.parse::<u64>().ok().or_else(|| {
            use chinese_number::{ChineseCountMethod, ChineseToNumber};
            <&str as ChineseToNumber<u64>>::to_number(&mid, ChineseCountMethod::TenThousand)
                .or_else(|_| <&str as ChineseToNumber<u64>>::to_number_naive(&mid))
                .ok()
        });
        let Some(v) = parsed else { continue };
        // Aliases can fill a gap or extend the current run by one, never create a distant slot.
        let min = *slots.keys().next().unwrap_or(&v);
        let max = *slots.keys().next_back().unwrap_or(&v);
        if (min.saturating_sub(1)..=max.saturating_add(1)).contains(&v) {
            let entry = slots.entry(v).or_default();
            entry.push(path);
            entry.sort();
            entry.dedup();
        }
    }
    slots
}

fn resolve_hypothesis(
    slots: &Slots<'_>,
    has_gap: bool,
    seed_probe: &VolumeProbeResult,
    probes: &Probes<'_>,
    format: ArchiveFormat,
) -> HypothesisOutcome {
    if matches!(format, ArchiveFormat::Unknown(_)) {
        return HypothesisOutcome::NotViable;
    }
    let Some((mut start, mut end)) = compute_clip_indices(slots, probes, &format) else {
        return HypothesisOutcome::Ambiguous(VolumeSetHypothesis {
            trial_set: None,
            format,
            members: Vec::new(),
            warnings: Vec::new(),
        });
    };
    let ordinals: Vec<_> = slots.keys().copied().collect();
    let foreign = |path: &Path| matches!(&probes[path], VolumeProbeResult::MultiVolume(s) if s.format != format);
    for (i, (&ord, paths)) in slots.iter().enumerate() {
        if !paths.is_empty() && paths.iter().all(|p| foreign(p)) {
            if i == 0 || start == Some(ord) {
                start = Some(
                    ordinals
                        .get(i + 1)
                        .copied()
                        .unwrap_or_else(|| ord.saturating_add(1)),
                );
            }
            if i + 1 == ordinals.len() || end == Some(ord) {
                end = Some(
                    i.checked_sub(1)
                        .map_or_else(|| ord.saturating_sub(1), |j| ordinals[j]),
                );
            }
        }
    }
    let prefix_clipped = ordinals.partition_point(|&o| start.is_some_and(|s| o < s));
    let stop = ordinals.partition_point(|&o| end.is_none_or(|e| o <= e));
    if prefix_clipped >= stop {
        return HypothesisOutcome::NotViable;
    }
    let clipped_ordinals = &ordinals[prefix_clipped..stop];
    let suffix_clipped = ordinals.len() - stop;
    let mut warnings = Vec::new();
    if prefix_clipped > 0 {
        warnings.push(VolumeWarning::PrefixClipped {
            clipped: prefix_clipped,
        });
    }
    if suffix_clipped > 0 {
        warnings.push(VolumeWarning::SuffixClipped {
            clipped: suffix_clipped,
        });
    }

    // Check for gaps -> warnings, not incomplete.
    if has_gap {
        // Determine gap ranges for warnings
        for w in clipped_ordinals.windows(2) {
            if w[1] != w[0] + 1 {
                warnings.push(VolumeWarning::FilenameGap {
                    from: w[0],
                    to: w[1],
                });
            }
        }
    }

    let mut filtered = Vec::with_capacity(clipped_ordinals.len());
    for &ord in clipped_ordinals {
        let paths = &slots[&ord];
        if clipped_ordinals.len() > 1
            && paths
                .iter()
                .any(|&p| matches!(probes[p], VolumeProbeResult::Standalone(_)))
        {
            return HypothesisOutcome::NotViable;
        }
        let candidates: Vec<_> = paths.iter().copied().filter(|p| !foreign(p)).collect();
        if !candidates.is_empty() {
            filtered.push((ord, candidates));
        }
    }
    if filtered.is_empty() {
        return HypothesisOutcome::NotViable;
    }
    if format == ArchiveFormat::Rar && filtered.len() > 1 && filtered.iter().any(|(_, paths)| {
        !paths.iter().any(|&p| matches!(&probes[p], VolumeProbeResult::MultiVolume(s) | VolumeProbeResult::PossiblyMultiVolume(s) if s.format == ArchiveFormat::Rar))
    }) {
        return HypothesisOutcome::NotViable;
    }

    let mut final_members = Vec::with_capacity(filtered.len());
    let mut ambiguous = false;
    for (ord, candidates) in filtered {
        match eliminate_candidates(&candidates) {
            CandidateElimination::Single(path) => {
                let logical_index = match &probes[path] {
                    VolumeProbeResult::MultiVolume(s) if s.format == format => {
                        s.logical_volume_index
                    }
                    _ => None,
                };
                final_members.push(VolumeMember {
                    path: path.to_owned(),
                    filename_ordinal: Some(ord),
                    logical_index,
                });
            }
            CandidateElimination::Ambiguous => ambiguous = true,
            CandidateElimination::InvalidAll => {
                return HypothesisOutcome::Incomplete(VolumeProblem {
                    reason: format!("all candidates for slot {ord} invalid"),
                    format: Some(format),
                })
            }
        }
    }

    let mut agg_expected_count = None;
    let mut agg_expected_logical = None;
    let evidence = final_members
        .iter()
        .map(|m| &probes[m.path.as_path()])
        .chain(std::iter::once(seed_probe));
    for probe in evidence {
        if let VolumeProbeResult::MultiVolume(s) = probe {
            if s.format == format {
                if let Some(count) = s.expected_volume_count {
                    ambiguous |= agg_expected_count
                        .replace(count)
                        .is_some_and(|old| old != count);
                }
                if let Some(size) = s.expected_logical_size {
                    ambiguous |= agg_expected_logical
                        .replace(size)
                        .is_some_and(|old| old != size);
                }
            }
        }
    }
    if ambiguous {
        return HypothesisOutcome::Ambiguous(VolumeSetHypothesis {
            trial_set: None,
            format,
            members: final_members,
            warnings,
        });
    }
    if let Some(exp) = agg_expected_count {
        if (final_members.len() as u32) < exp {
            return HypothesisOutcome::Incomplete(VolumeProblem {
                reason: format!("expected {} volumes, found {}", exp, final_members.len()),
                format: Some(format),
            });
        }
        if (final_members.len() as u32) > exp {
            // More members than expected -> possible overfull, treat as ambiguous if not exact
            return HypothesisOutcome::Ambiguous(VolumeSetHypothesis {
                trial_set: None,
                format,
                members: final_members,
                warnings,
            });
        }
    }
    if let Some(exp_size) = agg_expected_logical {
        if format == ArchiveFormat::SevenZip {
            // For 7z, expected is 32 + NextHeaderOffset + NextHeaderSize = logical archive size.
            // Sum of physical volume file sizes should equal expected when set is complete.
            // Use cumulative size to detect missing or to find strong end anchor.
            let mut cumulative: u64 = 0;
            let mut keep = final_members.len();
            for (i, m) in final_members.iter().enumerate() {
                let sz = std::fs::metadata(&m.path).map(|md| md.len()).unwrap_or(0);
                cumulative = cumulative.saturating_add(sz);
                if cumulative == exp_size {
                    keep = i + 1;
                    break;
                } else if cumulative > exp_size {
                    return HypothesisOutcome::Ambiguous(VolumeSetHypothesis {
                        trial_set: None,
                        format,
                        members: final_members,
                        warnings,
                    });
                }
            }
            if cumulative < exp_size {
                return HypothesisOutcome::Incomplete(VolumeProblem {
                    reason: format!(
                        "7z logical size {} > cumulative {} (missing volumes)",
                        exp_size, cumulative
                    ),
                    format: Some(format),
                });
            }
            if keep < final_members.len() {
                warnings.push(VolumeWarning::SuffixClipped {
                    clipped: final_members.len() - keep,
                });
                final_members.truncate(keep);
            }
        } else {
            let total_size: u64 = final_members
                .iter()
                .filter_map(|m| std::fs::metadata(&m.path).ok().map(|md| md.len()))
                .sum();
            if total_size < exp_size {
                return HypothesisOutcome::Incomplete(VolumeProblem {
                    reason: format!(
                        "expected logical size {} > cumulative {}",
                        exp_size, total_size
                    ),
                    format: Some(format),
                });
            }
        }
    }

    // Check single-member incomplete via definite structure: already handled above for no hypothesis case.
    // If we have only one visible member and seed probe says MultiVolume with is_last == Some(false), then Incomplete.
    if final_members.len() == 1 {
        match seed_probe {
            VolumeProbeResult::MultiVolume(s) if s.is_last_volume == Some(false) => {
                return HypothesisOutcome::Incomplete(VolumeProblem {
                    reason: "single volume is not last, additional volumes required".into(),
                    format: Some(format),
                });
            }
            _ => {}
        }
    }

    // If we have members but not all slots filled (gaps), we already warned but not incomplete. So proceed to resolved.

    // Authoritative ordering and gap proof via logical indices (RAR/ZIP)
    let has_all_logical = final_members.iter().all(|m| m.logical_index.is_some());
    if has_all_logical {
        let mut seen = HashSet::new();
        for m in &final_members {
            if !seen.insert(m.logical_index.unwrap()) {
                return HypothesisOutcome::Ambiguous(VolumeSetHypothesis {
                    trial_set: None,
                    format,
                    members: final_members,
                    warnings,
                });
            }
        }
        final_members.sort_unstable_by_key(|m| m.logical_index);
        let first = final_members[0].logical_index.unwrap();
        if first != 0 {
            return HypothesisOutcome::Incomplete(VolumeProblem {
                reason: format!("logical volume gap: missing volume 0 (found min {first})"),
                format: Some(format),
            });
        }
        for pair in final_members.windows(2) {
            let [a, b] = [
                pair[0].logical_index.unwrap(),
                pair[1].logical_index.unwrap(),
            ];
            if b != a + 1 {
                return HypothesisOutcome::Incomplete(VolumeProblem {
                    reason: format!("logical volume gap: missing {} between {a} and {b}", a + 1),
                    format: Some(format),
                });
            }
        }
    }
    // Without complete logical indices the ordered slots already give filename order.

    // Determine ZIP split mechanism via structural evidence; raw requires cross-member logical closure.
    let zip_kind = if format == ArchiveFormat::Zip {
        if final_members.iter().any(|m| matches!(&probes[m.path.as_path()], VolumeProbeResult::MultiVolume(s) if s.format == ArchiveFormat::Zip && s.expected_volume_count.is_some_and(|c| c > 1))) {
            Some(ZipSplitKind::Spanned)
        } else if is_zip_raw_logical_closure(&final_members) {
            Some(ZipSplitKind::Raw)
        } else {
            Some(ZipSplitKind::Unknown)
        }
    } else {
        None
    };
    if zip_kind == Some(ZipSplitKind::Unknown) && final_members.len() == 1 {
        let path = &final_members[0].path;
        let numbered = split_suffix(path).is_some()
            || path
                .extension()
                .and_then(|s| s.to_str())
                .and_then(zip_disk_number)
                .is_some();
        if numbered {
            return HypothesisOutcome::Incomplete(VolumeProblem {
                reason: "ZIP part has no matching end disk or complete directory".into(),
                format: Some(format),
            });
        }
        return HypothesisOutcome::NotViable;
    }
    if zip_kind == Some(ZipSplitKind::Unknown) && final_members.len() > 1 {
        return HypothesisOutcome::Ambiguous(VolumeSetHypothesis {
            trial_set: None,
            format,
            members: final_members,
            warnings,
        });
    }
    // Determine entrypoint per format and split kind: ZIP spanned last is entry, ZIP raw first is entry, 7z/RAR first.
    let entrypoint = match (&format, &zip_kind) {
        (ArchiveFormat::Zip, Some(ZipSplitKind::Raw)) => final_members[0].path.clone(),
        (ArchiveFormat::Zip, _) => final_members
            .last()
            .map(|m| m.path.clone())
            .unwrap_or_else(|| final_members[0].path.clone()),
        _ => final_members[0].path.clone(),
    };

    let set = VolumeSet {
        format,
        entrypoint,
        members: final_members,
        expected_volume_count: agg_expected_count,
        expected_logical_size: agg_expected_logical,
        zip_kind,
    };
    HypothesisOutcome::Resolved { set, warnings }
}
fn same_member_set(a: &VolumeSet, b: &VolumeSet) -> bool {
    a.format == b.format
        && a.zip_kind == b.zip_kind
        && a.members
            .iter()
            .map(|m| &m.path)
            .eq(b.members.iter().map(|m| &m.path))
}

// Two distinct strong anchors for the same boundary make the grouping ambiguous.
fn compute_clip_indices(
    slots: &Slots<'_>,
    probes: &Probes<'_>,
    format: &ArchiveFormat,
) -> Option<(Option<u64>, Option<u64>)> {
    let mut start = None;
    let mut end = None;
    for (&ord, paths) in slots {
        for &path in paths {
            let (first, last) = match &probes[path] {
                VolumeProbeResult::MultiVolume(s) if s.format == *format => (
                    s.logical_volume_index == Some(0) || *format == ArchiveFormat::SevenZip,
                    s.is_last_volume == Some(true),
                ),
                VolumeProbeResult::Standalone(_) if *format == ArchiveFormat::Zip => (false, true),
                _ => continue,
            };
            if (first && start.replace(ord).is_some_and(|prev| prev != ord))
                || (last && end.replace(ord).is_some_and(|prev| prev != ord))
            {
                return None;
            }
        }
    }
    Some((start, end))
}

fn is_zip_raw_logical_closure(members: &[VolumeMember]) -> bool {
    let Some(first) = members.first() else {
        return false;
    };
    let input = smartzip_core::ArchiveInput {
        path: first.path.clone(),
        offset: 0,
        length: None,
        volumes: members
            .iter()
            .enumerate()
            .map(|(i, m)| (format!("payload.zip.{:03}", i + 1), m.path.clone()))
            .collect(),
    };
    smartzip_archive::source::InputReader::open(&input)
        .is_ok_and(|mut reader| smartzip_archive::volumes::complete_byte_zip(&mut reader))
}

fn try_fallback_hypothesis<'a>(
    seed_path: &Path,
    index: &'a DirectoryVolumeIndex,
    _probe: &VolumeProbeResult,
) -> Option<SequenceHypothesis<'a>> {
    let seed_file = index.find_file(seed_path)?;
    let seed_norm = &seed_file.normalized_name;
    let (seed_base, seed_ext) = split_base_ext(seed_norm)?;
    let is_zip_seed = is_zip_volume_extension(seed_ext);
    let is_rar_old_seed = seed_ext == "rar"
        || (seed_ext.starts_with('r')
            && seed_ext[1..].chars().all(|c| c.is_ascii_digit())
            && seed_ext.len() == 3);
    if is_zip_seed {
        if let Some(hyp) = zip_fallback_hypothesis(seed_base, index) {
            return Some(hyp);
        }
    }
    if is_rar_old_seed {
        if let Some(hyp) = rar_old_fallback_hypothesis(seed_base, index) {
            return Some(hyp);
        }
    }
    None
}

fn is_zip_volume_extension(ext: &str) -> bool {
    ext.eq_ignore_ascii_case("zip") || zip_disk_number(ext).is_some()
}

fn zip_disk_number(ext: &str) -> Option<u64> {
    let digits = ext.strip_prefix('z').or_else(|| ext.strip_prefix('Z'))?;
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok().filter(|&number| number > 0)
}

fn zip_fallback_hypothesis<'a>(
    seed_base: &str,
    index: &'a DirectoryVolumeIndex,
) -> Option<SequenceHypothesis<'a>> {
    let mut groups: BTreeMap<u64, Vec<&directory::DirectoryFile>> = BTreeMap::new();
    let mut max_z: Option<u64> = None;
    for file in &index.files {
        let Some((base, ext)) = split_base_ext(&file.normalized_name) else {
            continue;
        };
        if base != seed_base {
            continue;
        }
        if let Some(v) = zip_disk_number(ext) {
            groups.entry(v).or_default().push(file);
            max_z = Some(max_z.map_or(v, |m| m.max(v)));
        }
    }
    for file in &index.files {
        let Some((base, ext)) = split_base_ext(&file.normalized_name) else {
            continue;
        };
        if base == seed_base && ext.eq_ignore_ascii_case("zip") {
            let zip_ord = max_z.unwrap_or(0).checked_add(1)?;
            groups.entry(zip_ord).or_default().push(file);
            break;
        }
    }
    if groups.len() < 2 {
        return None;
    }
    // Check duplicates already handled via groups entry (should be 1 per ordinal for fallback, else ambiguous will be handled later)
    let has_gap = {
        let keys: Vec<u64> = groups.keys().cloned().collect();
        keys.windows(2).any(|w| w[1] != w[0] + 1)
    };
    Some(SequenceHypothesis {
        varying_token_idx: 0,
        varying_token_value_seed: 0,
        prefix: format!("{}.", seed_base),
        suffix: String::new(),
        groups,
        has_gap,
    })
}
fn rar_old_fallback_hypothesis<'a>(
    seed_base: &str,
    index: &'a DirectoryVolumeIndex,
) -> Option<SequenceHypothesis<'a>> {
    let mut groups: BTreeMap<u64, Vec<&directory::DirectoryFile>> = BTreeMap::new();
    for file in &index.files {
        let Some((base, ext)) = split_base_ext(&file.normalized_name) else {
            continue;
        };
        if base != seed_base {
            continue;
        }
        let ord = if ext == "rar" {
            Some(0)
        } else if ext.starts_with('r')
            && ext.len() == 3
            && ext[1..].chars().all(|c| c.is_ascii_digit())
        {
            ext[1..].parse::<u64>().ok().map(|v| v + 1)
        } else {
            None
        };
        if let Some(o) = ord {
            groups.entry(o).or_default().push(file);
        }
    }
    if groups.len() < 2 {
        return None;
    }
    let has_gap = {
        let keys: Vec<u64> = groups.keys().cloned().collect();
        keys.windows(2).any(|w| w[1] != w[0] + 1)
    };
    Some(SequenceHypothesis {
        varying_token_idx: 0,
        varying_token_value_seed: 0,
        prefix: format!("{}.", seed_base),
        suffix: String::new(),
        groups,
        has_gap,
    })
}
fn split_base_ext(normalized: &str) -> Option<(&str, &str)> {
    let pos = normalized.rfind('.')?;
    Some((&normalized[..pos], &normalized[pos + 1..]))
}

enum CandidateElimination<'a> {
    Single(&'a Path),
    Ambiguous,
    InvalidAll,
}

fn eliminate_candidates<'a>(paths: &[&'a Path]) -> CandidateElimination<'a> {
    use std::io::Read;
    // A lone raw continuation can legitimately start with an ordinary file header.
    if let [only] = paths {
        return CandidateElimination::Single(only);
    }
    let mut valid = paths.iter().copied().filter_map(|path| {
        let mut header = [0; 8192];
        let ordinary = std::fs::File::open(path)
            .and_then(|mut f| f.read(&mut header))
            .is_ok_and(|n| crate::detect::detect_non_archive_header(&header[..n]));
        let size = std::fs::metadata(path).ok().map(|m| m.len());
        (!ordinary && size != Some(0)).then_some((path, size))
    });
    let Some((first, size)) = valid.next() else {
        return CandidateElimination::InvalidAll;
    };
    // There is only one usable outcome: every surviving copy agrees. Compare
    // against the first lazily; distinct sizes never need a fingerprint.
    let mut fingerprint = None;
    for (path, other) in valid {
        if size != other || size.is_none() {
            return CandidateElimination::Ambiguous;
        }
        let expected =
            fingerprint.get_or_insert_with(|| fingerprint::sampled_fingerprint(first).ok());
        if expected.is_none() || fingerprint::sampled_fingerprint(path).ok() != *expected {
            return CandidateElimination::Ambiguous;
        }
    }
    CandidateElimination::Single(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use tempfile::TempDir;

    fn create_fake_rar(path: &Path) {
        // RAR5 magic + minimal header that probe will treat as PossiblyMultiVolume
        let mut f = fs::File::create(path).unwrap();
        f.write_all(b"Rar!\x1a\x07\x01\x00").unwrap();
        f.write_all(&vec![0u8; 64]).unwrap();
    }
    fn create_rar_volume(path: &Path, vol_num: Option<u32>) {
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(b"Rar!\x1a\x07\x01\x00").unwrap();
        let mut hdr = Vec::new();
        hdr.extend_from_slice(&[0, 0, 0, 0]); // CRC placeholder
        hdr.push(0x07); // hSize
        hdr.push(0x01); // type=1
        hdr.push(0x01); // hdrFlags extra
        hdr.push(0x00); // extraSize 0
        let arc_flags: u64 = if let Some(n) = vol_num {
            if n == 0 {
                0x01
            } else {
                0x03
            }
        } else {
            0x00
        };
        // encode arcFlags as vint
        let mut v = arc_flags;
        loop {
            let mut b = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
                hdr.push(b);
            } else {
                hdr.push(b);
                break;
            }
        }
        if let Some(n) = vol_num {
            if n != 0 {
                let mut v = n as u64;
                loop {
                    let mut b = (v & 0x7F) as u8;
                    v >>= 7;
                    if v != 0 {
                        b |= 0x80;
                        hdr.push(b);
                    } else {
                        hdr.push(b);
                        break;
                    }
                }
            }
        }
        let crc = crc32fast::hash(&hdr[4..]);
        hdr[0..4].copy_from_slice(&crc.to_le_bytes());
        f.write_all(&hdr).unwrap();
        f.write_all(&vec![0u8; 100]).unwrap();
    }
    fn create_raw_file(path: &Path, content: &[u8]) {
        fs::write(path, content).unwrap();
    }
    fn make_candidate(path: PathBuf) -> crate::types::ExtractionCandidate {
        crate::types::ExtractionCandidate {
            path: path.clone(),
            relative_path: path
                .file_name()
                .map(|n| PathBuf::from(n))
                .unwrap_or(path.clone()),
            depth: 0,
            source: crate::types::CandidateSource::RootInput,
            detected_format: None,
            embedded_offset: None,
            embedded_size: None,
        }
    }
    #[test]
    fn native_zip_family_resolves_all_entries_and_rejects_missing_disks() {
        let dir = TempDir::new().unwrap();
        let paths: Vec<_> = ["backup2026.Z01", "backup2026.z02", "backup2026.zip"]
            .iter()
            .map(|name| dir.path().join(name))
            .collect();
        create_raw_file(&paths[0], b"PK\x07\x08split payload one");
        create_raw_file(&paths[1], b"split payload two");
        let mut eocd = vec![0u8; 22];
        eocd[..4].copy_from_slice(b"PK\x05\x06");
        eocd[4..6].copy_from_slice(&2u16.to_le_bytes());
        eocd[6..8].copy_from_slice(&2u16.to_le_bytes());
        fs::write(&paths[2], &eocd).unwrap();
        for path in &paths {
            match VolumeResolver::new().resolve(&make_candidate(path.clone())) {
                VolumeResolution::Resolved(set)
                | VolumeResolution::ResolvedWithWarnings { set, .. } => {
                    assert_eq!(set.members.len(), 3);
                    assert_eq!(set.entrypoint, paths[2]);
                    assert_eq!(set.zip_kind, Some(ZipSplitKind::Spanned));
                }
                other => panic!("native ZIP family should resolve from {path:?}: {other:?}"),
            }
        }
        fs::remove_file(&paths[1]).unwrap();
        assert!(matches!(
            VolumeResolver::new().resolve(&make_candidate(paths[2].clone())),
            VolumeResolution::Incomplete(_)
        ));

        // A complete standalone ZIP must not absorb a similarly named .z01.
        eocd[4..8].fill(0);
        fs::write(&paths[2], eocd).unwrap();
        assert!(matches!(
            VolumeResolver::new().resolve(&make_candidate(paths[2].clone())),
            VolumeResolution::Single
        ));
    }

    #[test]
    fn native_prepared_volume_keeps_candidate_identity_without_aliases() {
        let dir = TempDir::new().unwrap();
        let p1 = dir.path().join("inner.part01.rar");
        let p2 = dir.path().join("inner.part02.rar");
        for path in [&p1, &p2] {
            create_fake_rar(path);
        }
        let mut resolver = VolumeResolver::new();
        let preparation = resolver.prepare(make_candidate(p1.clone()));
        match preparation {
            VolumePreparation::Resolved {
                candidate,
                archive_path,
                input,
                ..
            } => {
                assert_eq!(candidate.path, p1);
                assert_eq!(archive_path, PathBuf::from("payload.part01.rar"));
                assert_eq!(input.path, p1);
                assert_eq!(input.volumes["payload.part01.rar"], p1);
                assert_eq!(input.volumes["payload.part02.rar"], p2);
                assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
            }
            other => panic!("expected resolved volume, got {:?}", other.candidate()),
        }
    }

    #[test]
    fn rar_numbering_resolves_the_same_order_from_every_seed() {
        for names in [
            [
                "archive.part01.rar",
                "archive.part02.rar",
                "archive.part03.rar",
            ],
            ["file０1.dat", "file０2.dat", "file０3.dat"],
            ["archive①.rar", "archive②.rar", "archive③.rar"],
            ["第一卷.rar", "第二卷.rar", "第三卷.rar"],
        ] {
            let dir = TempDir::new().unwrap();
            let paths = names.map(|name| dir.path().join(name));
            for path in &paths {
                create_fake_rar(path);
            }
            for seed in &paths {
                let resolution = VolumeResolver::new().resolve(&make_candidate(seed.clone()));
                let set = resolution
                    .resolved_set()
                    .unwrap_or_else(|| panic!("{seed:?}: {resolution:?}"));
                assert_eq!(set.format, ArchiveFormat::Rar);
                assert_eq!(set.entrypoint, paths[0]);
                assert!(
                    set.members.iter().map(|m| &m.path).eq(&paths),
                    "{seed:?}: {set:?}"
                );
            }
        }
    }
    #[test]
    fn disguised_extension_still_resolves() {
        let dir = TempDir::new().unwrap();
        // 7z split disguised as jpg, using NFKC ordinal ①②③
        let p1 = dir.path().join("\u{8cc7}\u{6e90}\u{2460}.jpg"); // 资源①.jpg
        let p2 = dir.path().join("\u{8cc7}\u{6e90}\u{2461}.jpg");
        let p3 = dir.path().join("\u{8cc7}\u{6e90}\u{2462}.jpg");
        // First is 7z start, others raw. Create header with expected equal to sum of all 3 file sizes (132 + 18 + 18 = 168)
        // So NextHeaderOffset+NextHeaderSize = 136 (168-32)
        {
            let mut header = [0u8; 32];
            header[0..6].copy_from_slice(b"\x37\x7a\xbc\xaf\x27\x1c");
            header[12..20].copy_from_slice(&68u64.to_le_bytes());
            header[20..28].copy_from_slice(&68u64.to_le_bytes());
            let crc = crc32fast::hash(&header[12..32]);
            header[8..12].copy_from_slice(&crc.to_le_bytes());
            let mut f = fs::File::create(&p1).unwrap();
            f.write_all(&header).unwrap();
            f.write_all(&vec![0u8; 100]).unwrap(); // file len 132, expected 168
        }
        create_raw_file(&p2, b"raw continuation 2");
        create_raw_file(&p3, b"raw continuation 3");
        let mut resolver = VolumeResolver::new();
        let cand = make_candidate(p2.clone()); // middle member
        match resolver.resolve(&cand) {
            VolumeResolution::Resolved(set)
            | VolumeResolution::ResolvedWithWarnings { set, .. } => {
                assert_eq!(set.members.len(), 3);
            }
            other => panic!("disguised should resolve, got {:?}", other),
        }
    }
    #[test]
    fn gap_is_warning_not_incomplete() {
        let dir = TempDir::new().unwrap();
        let p1 = dir.path().join("file01.rar");
        let p2 = dir.path().join("file02.rar");
        let p4 = dir.path().join("file04.rar"); // gap at 03
        for p in &[&p1, &p2, &p4] {
            create_fake_rar(p);
        }
        let mut resolver = VolumeResolver::new();
        let cand = make_candidate(p1.clone());
        match resolver.resolve(&cand) {
            VolumeResolution::ResolvedWithWarnings { set, warnings } => {
                assert_eq!(set.members.len(), 3);
                assert!(warnings
                    .iter()
                    .any(|w| matches!(w, VolumeWarning::FilenameGap { .. })));
            }
            VolumeResolution::Resolved(set) => {
                // Gap may still be considered warning, but if no warning, still resolved (gap allowed)
                assert_eq!(set.members.len(), 3);
            }
            other => panic!("gap should be warning not incomplete, got {:?}", other),
        }
    }
    #[test]
    fn alternate_copies_must_agree_after_invalid_files_are_discarded() {
        for extension in ["rar", "dat"] {
            let dir = TempDir::new().unwrap();
            let paths = [1, 2, 3, 4].map(|i| dir.path().join(format!("file{i:02}.{extension}")));
            for path in &paths {
                create_fake_rar(path);
            }
            let copy = dir.path().join(format!("file03_1.{extension}"));
            let other = dir.path().join(format!("file03_2.{extension}"));
            fs::copy(&paths[2], &copy).unwrap();
            let resolve = || VolumeResolver::new().resolve(&make_candidate(paths[0].clone()));
            let mut bytes = fs::read(&copy).unwrap();
            for invalid in [b"".as_slice(), b"\xFF\xD8\xFF\xE0abcdefghij"] {
                fs::write(&other, invalid).unwrap();
                let resolution = resolve();
                let set = resolution
                    .resolved_set()
                    .unwrap_or_else(|| panic!("{resolution:?}"));
                assert!(set.members.iter().map(|m| &m.path).eq(&paths), "{set:?}");
            }
            // A group of identical copies must not outvote a distinct survivor.
            *bytes.last_mut().unwrap() = 1;
            for n in [bytes.len(), bytes.len() - 1] {
                fs::write(&other, &bytes[..n]).unwrap();
                assert!(matches!(
                    resolve(),
                    VolumeResolution::GroupingAmbiguous { .. }
                ));
            }
        }
    }
    #[test]
    fn two_member_set_resolves_with_structural_evidence() {
        let dir = TempDir::new().unwrap();
        let p1 = dir.path().join("video.001");
        let p2 = dir.path().join("video.002");
        // 7z split with only 2 members, first has header, second raw. Sum = 132 + 12 =144, expected 144 => offset 56, size 56
        {
            let mut header = [0u8; 32];
            header[0..6].copy_from_slice(b"\x37\x7a\xbc\xaf\x27\x1c");
            header[12..20].copy_from_slice(&56u64.to_le_bytes());
            header[20..28].copy_from_slice(&56u64.to_le_bytes());
            let crc = crc32fast::hash(&header[12..32]);
            header[8..12].copy_from_slice(&crc.to_le_bytes());
            let mut f = fs::File::create(&p1).unwrap();
            f.write_all(&header).unwrap();
            f.write_all(&vec![0u8; 100]).unwrap(); // 132
        }
        create_raw_file(&p2, b"continuation"); // 12
        let mut resolver = VolumeResolver::new();
        let cand = make_candidate(p1.clone());
        match resolver.resolve(&cand) {
            VolumeResolution::Resolved(set)
            | VolumeResolution::ResolvedWithWarnings { set, .. } => {
                assert_eq!(set.members.len(), 2)
            }
            other => panic!("two-member should resolve, got {:?}", other),
        }
    }
    #[test]
    fn standard_seven_zip_split_resolves_from_every_member() {
        for extension in ["7z", "7Z"] {
            let dir = TempDir::new().unwrap();
            let paths: Vec<_> = (1..=3)
                .map(|n| dir.path().join(format!("archive.{extension}.{n:03}")))
                .collect();
            // A valid start header declares 168 logical bytes across 132/18/18.
            let mut first = vec![0u8; 132];
            first[..6].copy_from_slice(b"\x37\x7a\xbc\xaf\x27\x1c");
            first[12..20].copy_from_slice(&100u64.to_le_bytes());
            first[20..28].copy_from_slice(&36u64.to_le_bytes());
            let crc = crc32fast::hash(&first[12..32]);
            first[8..12].copy_from_slice(&crc.to_le_bytes());
            fs::write(&paths[0], first).unwrap();
            for path in &paths[1..] {
                create_raw_file(path, b"raw continuation!!");
            }
            for path in &paths {
                let mut resolver = VolumeResolver::new();
                let set = match resolver.resolve(&make_candidate(path.clone())) {
                    VolumeResolution::Resolved(set)
                    | VolumeResolution::ResolvedWithWarnings { set, .. } => set,
                    other => panic!("{} should resolve, got {other:?}", path.display()),
                };
                assert_eq!(set.format, ArchiveFormat::SevenZip);
                assert_eq!(
                    set.members.iter().map(|m| &m.path).collect::<Vec<_>>(),
                    paths.iter().collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn definite_missing_single_member_is_incomplete() {
        let dir = TempDir::new().unwrap();
        let p1 = dir.path().join("single.7z.001");
        // Create 7z start with expected beyond file (split) but no other files
        {
            let mut header = [0u8; 32];
            header[0..6].copy_from_slice(b"\x37\x7a\xbc\xaf\x27\x1c");
            header[12..20].copy_from_slice(&5000u64.to_le_bytes());
            header[20..28].copy_from_slice(&5000u64.to_le_bytes());
            let crc = crc32fast::hash(&header[12..32]);
            header[8..12].copy_from_slice(&crc.to_le_bytes());
            let mut f = fs::File::create(&p1).unwrap();
            f.write_all(&header).unwrap();
            f.write_all(&vec![0u8; 100]).unwrap();
        }
        let mut resolver = VolumeResolver::new();
        let cand = make_candidate(p1.clone());
        // Directory has only one file, but probe says MultiVolume with missing continuation.
        // However our single-file 7z with expected beyond file will be considered MultiVolume, but hypothesis will have only one member (since no other files).
        // Our resolve logic for single member with is_last false should return Incomplete.
        match resolver.resolve(&cand) {
            VolumeResolution::Incomplete(_) => {}
            other => panic!("single missing should be incomplete, got {:?}", other),
        }
    }
    #[test]
    fn grouping_ambiguous_when_multiple_hypotheses() {
        let dir = TempDir::new().unwrap();
        // Files where two tokens each could be varying dimension: e.g., "a1b1", "a1b2", "a2b1", "a2b2" – seed "a1b1" has tokens 1 and 1, varying each yields different groups, both plausible.
        let names = ["a1b1.rar", "a1b2.rar", "a2b1.rar", "a2b2.rar"];
        for n in &names {
            let p = dir.path().join(n);
            create_fake_rar(&p);
        }
        let mut resolver = VolumeResolver::new();
        let cand = make_candidate(dir.path().join("a1b1.rar"));
        match resolver.resolve(&cand) {
            VolumeResolution::GroupingAmbiguous { .. } => {}
            other => panic!("should be ambiguous, got {:?}", other),
        }
    }
    #[test]
    fn ordinary_jpeg_sequence_does_not_trigger_volume() {
        let dir = TempDir::new().unwrap();
        // Create JPEG files with sequence names but JPEG magic
        for i in 1..=3 {
            let p = dir.path().join(format!("photo{:02}.jpg", i));
            let mut f = fs::File::create(&p).unwrap();
            f.write_all(b"\xFF\xD8\xFF\xE0").unwrap();
            f.write_all(&vec![0u8; 100]).unwrap();
        }
        let mut resolver = VolumeResolver::new();
        let cand = make_candidate(dir.path().join("photo01.jpg"));
        match resolver.resolve(&cand) {
            VolumeResolution::Single => {}
            other => panic!("jpeg sequence should be Single, got {:?}", other),
        }
    }
    #[test]
    fn prefix_suffix_clipping_via_strong_evidence() {
        let dir = TempDir::new().unwrap();
        // Create 5 files 01..05, but real set is 02..05 where 02 is 7z start. Use small expected matching sum of 02..05 (132 + 3*3 =141 => offset+size=109)
        for i in 1..=5 {
            let p = dir.path().join(format!("clip{:02}.dat", i));
            if i == 2 {
                let mut header = [0u8; 32];
                header[0..6].copy_from_slice(b"\x37\x7a\xbc\xaf\x27\x1c");
                header[12..20].copy_from_slice(&54u64.to_le_bytes());
                header[20..28].copy_from_slice(&55u64.to_le_bytes());
                let crc = crc32fast::hash(&header[12..32]);
                header[8..12].copy_from_slice(&crc.to_le_bytes());
                let mut f = fs::File::create(&p).unwrap();
                f.write_all(&header).unwrap();
                f.write_all(&vec![0u8; 100]).unwrap(); // 132, expected 141 matches 02..05 sum
            } else {
                create_raw_file(&p, b"raw");
            }
        }
        // Also need to make files 02..04 have RAR magic? Actually our clipping currently only uses 7z start detection for clipping. For this test, we use 7z start at 02, so prefix before 02 (01) should be clipped if strong evidence.
        // Our current compute_clip_indices only clips if it finds start via probe; it will find start at ord 2, so clip prefix.
        // But does it also clip suffix after logical end? We don't have strong end evidence, so suffix 05 may remain.
        // For this test we just check that resolver still resolves and clips prefix.
        let mut resolver = VolumeResolver::new();
        let cand = make_candidate(dir.path().join("clip03.dat"));
        match resolver.resolve(&cand) {
            VolumeResolution::Resolved(set)
            | VolumeResolution::ResolvedWithWarnings { set, .. } => {
                // Should have clipped 01
                assert!(!set.members.iter().any(|m| m.path.ends_with("clip01.dat")));
            }
            other => panic!("clipping should still resolve, got {:?}", other),
        }
    }
    #[test]
    fn foreign_prefix_with_raw_seed_resolves_zip() {
        let dir = TempDir::new().unwrap();
        let p1 = dir.path().join("pack01.dat");
        create_rar_volume(&p1, Some(0));
        // Create a minimal ZIP and split into 3 raw parts for 02,03,04
        let zip_data = {
            let mut buf = Vec::new();
            let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = zip::write::FileOptions::<()>::default()
                .compression_method(zip::CompressionMethod::Stored);
            w.start_file("hello.txt", opts).unwrap();
            w.write_all(b"hello world").unwrap();
            w.finish().unwrap();
            buf
        };
        let total = zip_data.len();
        let part = total / 3;
        let p2 = dir.path().join("pack02.dat");
        let p3 = dir.path().join("pack03.dat");
        let p4 = dir.path().join("pack04.dat");
        std::fs::write(&p2, &zip_data[0..part]).unwrap();
        std::fs::write(&p3, &zip_data[part..2 * part]).unwrap();
        std::fs::write(&p4, &zip_data[2 * part..]).unwrap();
        let mut resolver = VolumeResolver::new();
        let cand = make_candidate(p3.clone()); // seed is raw continuation
        match resolver.resolve(&cand) {
            VolumeResolution::Resolved(set)
            | VolumeResolution::ResolvedWithWarnings { set, .. } => {
                assert_eq!(set.format, ArchiveFormat::Zip);
                assert_eq!(set.members.len(), 3);
                assert!(set.members.iter().any(|m| m.path == p2));
                assert!(set.members.iter().any(|m| m.path == p3));
                assert!(set.members.iter().any(|m| m.path == p4));
                assert!(!set.members.iter().any(|m| m.path == p1));
            }
            other => panic!(
                "should resolve ZIP raw 02,03,04 despite RAR prefix, got {:?}",
                other
            ),
        }
    }
    #[test]
    fn foreign_alternate_in_same_slot_is_filtered() {
        // pack02 has two alternates: one valid ZIP continuation, one foreign RAR volume mapped to same slot via alias
        let dir = TempDir::new().unwrap();
        let p1 = dir.path().join("pack01.dat");
        let p2 = dir.path().join("pack02.dat");
        let p2_alt = dir.path().join("pack02 (1).dat");
        let p3 = dir.path().join("pack03.dat");
        // Create valid ZIP raw split for 01,02,03
        let zip_data = {
            let mut buf = Vec::new();
            let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = zip::write::FileOptions::<()>::default()
                .compression_method(zip::CompressionMethod::Stored);
            w.start_file("hello.txt", opts).unwrap();
            w.write_all(b"hello world").unwrap();
            w.finish().unwrap();
            buf
        };
        let part = zip_data.len() / 3;
        std::fs::write(&p1, &zip_data[0..part]).unwrap();
        std::fs::write(&p2, &zip_data[part..2 * part]).unwrap();
        std::fs::write(&p3, &zip_data[2 * part..]).unwrap();
        // Create foreign RAR for same slot 02
        create_rar_volume(&p2_alt, Some(2));
        let mut resolver = VolumeResolver::new();
        let cand = make_candidate(p1.clone());
        match resolver.resolve(&cand) {
            VolumeResolution::Resolved(set)
            | VolumeResolution::ResolvedWithWarnings { set, .. } => {
                assert_eq!(set.members.len(), 3);
                assert!(set.members.iter().any(|m| m.path == p2));
                assert!(!set.members.iter().any(|m| m.path == p2_alt));
            }
            other => panic!("foreign alternate should be filtered, got {:?}", other),
        }
    }
}
