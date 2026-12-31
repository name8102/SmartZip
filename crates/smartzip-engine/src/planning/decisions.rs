use super::{selection::Selection, *};
use crate::member_output::{self, Names};
use smartzip_archive::{write::Version, ArchiveListing, EntryKind};
use std::collections::HashMap;

pub(crate) struct Planner<'a> {
    listing: &'a ArchiveListing,
    source: &'a Path,
    base: &'a Path,
    options: PlanOptions,
    selection: Selection,
}

impl Reservations {
    pub(crate) fn record(&mut self, plan: &ExtractionPlan) {
        let names = Names::new(&plan.base);
        if plan.base != plan.output {
            self.prefixes.insert(names.lock_key(&plan.output));
        }
        for row in &plan.paths {
            if matches!(
                row.action,
                PlanAction::Reject | PlanAction::Skip | PlanAction::Ask
            ) {
                continue;
            }
            if let Some(path) = &row.target {
                if !row.is_dir {
                    self.files.insert(names.lock_key(path));
                }
                for p in path
                    .ancestors()
                    .skip(usize::from(!row.is_dir))
                    .take_while(|p| *p != plan.base)
                {
                    if !self.directories.insert(names.lock_key(p)) {
                        break;
                    }
                }
            }
        }
    }
}

impl<'a> Planner<'a> {
    pub(crate) fn new(
        listing: &'a ArchiveListing,
        source: &'a Path,
        stem: &Path,
        base: &'a Path,
        mut options: PlanOptions,
        placement: Placement,
    ) -> Result<Self> {
        let selection = Selection::new(listing, source, stem, &options, placement)?;
        // Do not resolve a collision in a named set by renaming its files
        // independently. An explicit merge/exact destination opts out.
        if options.layout == Some(OutputLayoutPolicy::Smart)
            && matches!(
                options.destination,
                DestinationIntent::Parent | DestinationIntent::Beside
            )
            && !selection.layout.prefix.as_os_str().is_empty()
            && (selection.content_files != Some(1) || placement == Placement::SeparateChild)
        {
            options.independent = true;
        }
        Ok(Self {
            listing,
            source,
            base,
            options,
            selection,
        })
    }
    pub(crate) fn content_files(&self) -> Option<usize> {
        self.selection.content_files
    }

    pub(crate) fn lock_path(&self) -> PathBuf {
        let mut names = Names::new(self.base);
        let prefix = if self.options.independent {
            PathBuf::new()
        } else {
            names.directory(&self.selection.batch.join(&self.selection.layout.prefix))
        };
        names.lock_key(&self.base.join(prefix))
    }

    pub(crate) fn calculate(
        &self,
        reserved: &Reservations,
        protected: &HashSet<PathBuf>,
        answers: &BTreeMap<u32, Conflict>,
        prefetch: bool,
    ) -> Result<ExtractionPlan> {
        use PlanAction::*;
        let options = &self.options;
        let base = self.base;
        let mut names = Names::new(base);
        let protected: HashSet<_> = protected.iter().map(|p| names.lock_key(p)).collect();
        let layout = &self.selection.layout;
        let prefix = self.selection.batch.join(&layout.prefix);
        let mut paths = self.selection.paths.clone();
        let mut versions = BTreeMap::new();
        let mut prefix_conflicts = Vec::new();
        let mut prefix_actual = PathBuf::new();
        let mut at_root = true;
        let mut absent = false;
        for c in prefix.iter() {
            let name = names.name(&c.to_string_lossy(), "");
            if name != c.to_string_lossy() {
                prefix_conflicts.push(PathConflict::Normalized);
            }
            let natural = prefix_actual.join(name);
            let last = natural.components().count() == prefix.components().count();
            let isolated = last && !layout.prefix.as_os_str().is_empty();
            for n in 1.. {
                let current = if n == 1 {
                    natural.clone()
                } else {
                    names.alternate(&natural, n)
                };
                let absolute = base.join(&current);
                let key = names.lock_key(&absolute);
                if reserved.files.contains(&key)
                    || (isolated
                        && (reserved.prefixes.contains(&key)
                            || (options.independent && reserved.directories.contains(&key))))
                {
                    push(&mut prefix_conflicts, PathConflict::Batch);
                    continue;
                }
                if !absent {
                    match member_output::inspect(&absolute).map_err(|e| at(&absolute, e))? {
                        Some(m) if !m.is_dir() || (isolated && options.independent) => {
                            push(&mut prefix_conflicts, PathConflict::Disk);
                            continue;
                        }
                        None => absent = true,
                        _ => {}
                    }
                }
                prefix_actual = current;
                at_root = false;
                break;
            }
        }
        let output = if at_root {
            base.to_owned()
        } else {
            base.join(&prefix_actual)
        };
        let mut dirs = BTreeMap::<PathBuf, usize>::new();
        for row in &mut paths {
            if let Some(path) = row.target.as_ref() {
                let mapped = layout.map(path);
                let remainder = mapped.strip_prefix(&layout.prefix).unwrap_or(&mapped);
                if row.is_dir
                    && (layout.collapsed_parent(path)
                        || (remainder.as_os_str().is_empty()
                            && layout.prefix.as_os_str().is_empty()))
                {
                    row.action = Skip;
                    row.target = None;
                    row.reason = Some("collapsed directory".into());
                    continue;
                }
                let relative = prefix_actual.join(remainder);
                if row.is_dir {
                    dirs.entry(relative.clone()).or_default();
                } else {
                    *dirs
                        .entry(relative.parent().unwrap_or(Path::new("")).into())
                        .or_default() += 1;
                }
                row.target = Some(relative);
            }
        }
        let mut inventory = member_output::DirectoryInventory::default();
        let mut parents = HashMap::new();
        let mut folder_conflicts = HashMap::new();
        let keys = Names::new(base);
        let mut directory_keys = HashSet::new();
        let mut files = HashMap::new();
        let incremental = options.incremental.unwrap_or_default();
        for (path, demand) in dirs {
            let mut conflicts = prefix_conflicts.clone();
            let status = names.directory_with(&path, |candidate| {
                let absolute = base.join(candidate);
                let key = keys.lock_key(&absolute);
                if reserved.files.contains(&key) {
                    push(&mut conflicts, PathConflict::Batch);
                    return Ok(false);
                }
                if !absent
                    && candidate.starts_with(&prefix_actual)
                    && member_output::inspect(&absolute)?.is_some_and(|m| !m.is_dir())
                {
                    push(&mut conflicts, PathConflict::Disk);
                    return Ok(false);
                }
                Ok(true)
            });
            let mapped = names.directory(&path);
            if mapped != path && conflicts.is_empty() {
                conflicts.push(PathConflict::Normalized);
            }
            if prefetch && !absent && demand >= 32 && status.is_ok() {
                inventory.prefetch(&base.join(&mapped), demand);
            }
            for ancestor in mapped.ancestors() {
                if !directory_keys.insert(names.lock_key(ancestor)) {
                    break;
                }
            }
            folder_conflicts.insert(path.clone(), conflicts);
            parents.insert(path, status.err().map(|e| e.to_string()));
        }
        for (entry, row) in self.listing.entries.iter().zip(&mut paths) {
            let Some(relative) = row.target.take() else {
                continue;
            };
            let parent = if row.is_dir {
                &relative
            } else {
                relative.parent().unwrap_or(Path::new(""))
            };
            row.conflicts = folder_conflicts.get(parent).cloned().unwrap_or_default();
            if let Some(Some(reason)) = parents.get(parent) {
                row.action = Reject;
                row.reason = Some(reason.clone());
                row.conflicts.push(PathConflict::Unsafe);
                continue;
            }
            if row.is_dir {
                row.target = Some(base.join(names.directory(&relative)));
                continue;
            }
            let key = names.lock_key(&relative);
            if let Some(previous) = files.insert(key.clone(), relative.clone()) {
                push(
                    &mut row.conflicts,
                    if previous == relative {
                        PathConflict::Archive
                    } else {
                        PathConflict::Normalized
                    },
                );
            } else if directory_keys.contains(&key) {
                push(&mut row.conflicts, PathConflict::Archive);
            }
            let natural = names.file(&relative);
            if natural != relative && row.conflicts.is_empty() {
                row.conflicts.push(PathConflict::Normalized);
            }
            let regular = entry
                .native
                .as_ref()
                .is_some_and(|n| n.kind == EntryKind::File);
            for n in 1.. {
                let target = if n == 1 {
                    natural.clone()
                } else {
                    names.alternate(&natural, n)
                };
                let absolute = base.join(&target);
                let key = names.lock_key(&absolute);
                if protected.contains(&key) {
                    push(&mut row.conflicts, PathConflict::Protected);
                    continue;
                }
                if reserved.files.contains(&key) || reserved.directories.contains(&key) {
                    push(&mut row.conflicts, PathConflict::Batch);
                    continue;
                }
                if n > 1 && !names.claim(&target) {
                    continue;
                }
                let metadata = if absent {
                    None
                } else {
                    match inventory.inspect(&absolute) {
                        Ok(m) => m,
                        Err(e) => {
                            row.action = Reject;
                            row.reason = Some(e.to_string());
                            break;
                        }
                    }
                };
                if let Some(m) = metadata {
                    push(&mut row.conflicts, PathConflict::Disk);
                    let strategy = answers
                        .get(&row.index)
                        .copied()
                        .or(options.conflict)
                        .unwrap_or(Conflict::Rename);
                    if regular
                        && incremental != Incremental::Off
                        && member_output::already_present(
                            &absolute,
                            &m,
                            entry,
                            incremental == Incremental::Crc,
                        )
                        .unwrap_or(false)
                    {
                        row.action = if incremental == Incremental::Size {
                            row.nested_pending = false;
                            SkipSize
                        } else {
                            Reuse
                        };
                        versions.insert(
                            row.index,
                            Version::from_metadata(&m).map_err(|e| at(&absolute, e))?,
                        );
                    } else if n > 1
                        || row.conflicts.contains(&PathConflict::Batch)
                        || row.conflicts.contains(&PathConflict::Protected)
                    {
                        continue;
                    } else {
                        match strategy {
                            Conflict::Rename => continue,
                            Conflict::Skip => {
                                row.action = Skip;
                                row.reason = Some("existing target skipped".into());
                            }
                            Conflict::Ask => {
                                row.action = Ask;
                                if regular && m.is_file() {
                                    versions.insert(
                                        row.index,
                                        Version::from_metadata(&m).map_err(|e| at(&absolute, e))?,
                                    );
                                }
                            }
                            Conflict::Overwrite if regular && m.is_file() => {
                                row.action = Overwrite;
                                versions.insert(
                                    row.index,
                                    Version::from_metadata(&m).map_err(|e| at(&absolute, e))?,
                                );
                            }
                            Conflict::Overwrite => continue,
                        }
                    }
                }
                row.target = Some(absolute);
                break;
            }
        }
        Ok(ExtractionPlan {
            archive: self.source.to_owned(),
            base: base.to_owned(),
            output,
            paths,
            options: options.clone(),
            catalog_id: None,
            session_decisions: Vec::new(),
            overwrite_versions: versions,
        })
    }
}

fn push(conflicts: &mut Vec<PathConflict>, conflict: PathConflict) {
    if !conflicts.contains(&conflict) {
        conflicts.push(conflict);
    }
}
