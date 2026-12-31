use super::*;
use crate::{layout::Layout, member_output};
use smartzip_archive::{
    paths::{filters, selected},
    ArchiveListing, EntryKind,
};

pub(super) struct Selection {
    pub paths: Vec<PlannedPath>,
    pub layout: Layout,
    pub batch: PathBuf,
    /// None means that even a single complete volume set has sibling content.
    pub content_files: Option<usize>,
}

fn checked(path: &Path) -> Result<PathBuf> {
    smartzip_archive::safety::safe_entry_path(path.to_string_lossy().as_bytes()).ok_or_else(|| {
        SmartZipError::UnsafeArchivePath {
            entry: path.display().to_string(),
        }
    })
}

pub(crate) fn system(path: &Path) -> bool {
    path.iter().filter_map(|c| c.to_str()).any(|c| {
        c == "__MACOSX"
            || c == ".DS_Store"
            || c.starts_with("._")
            || c.eq_ignore_ascii_case("Thumbs.db")
            || c.eq_ignore_ascii_case("desktop.ini")
    })
}

fn batch_suffix(source: &Path, root: &Option<PathBuf>) -> Result<PathBuf> {
    let Some(root) = root else {
        return Ok(PathBuf::new());
    };
    let actual = source.canonicalize().map_err(|e| at(source, e))?;
    let root = root.canonicalize().map_err(|e| at(root, e))?;
    actual
        .parent()
        .and_then(|parent| parent.strip_prefix(root).ok())
        .map(PathBuf::from)
        .ok_or_else(|| invalid("source is outside batch root"))
}

impl Selection {
    pub fn new(
        listing: &ArchiveListing,
        source: &Path,
        stem: &Path,
        options: &PlanOptions,
        placement: Placement,
    ) -> Result<Self> {
        use PlanAction::*;
        let mut selected_ids: HashSet<_> = options.indices.iter().copied().collect();
        let mut unknown: HashSet<_> = selected_ids
            .iter()
            .chain(options.renames.keys())
            .chain(&options.omit_indices)
            .copied()
            .collect();
        let mut directories = options
            .directories
            .iter()
            .map(|p| checked(p))
            .collect::<Result<HashSet<_>>>()?;
        let mut indexed_dirs = Vec::new();
        let mut changed_dirs = BTreeMap::new();
        let relative = options.relative_to.as_deref().map(checked).transpose()?;
        let include = filters(&options.include).map_err(|e| SmartZipError::io(None, e))?;
        let mut patterns = options.exclude.clone();
        patterns.extend(options.clean_patterns.iter().cloned());
        let exclude = filters(&patterns).map_err(|e| SmartZipError::io(None, e))?;
        let mut ids = HashSet::new();
        for entry in listing.entries.iter() {
            let Some(native) = entry.native.as_ref() else {
                continue;
            };
            let id = native.reference.index;
            if !ids.insert(id) {
                return Err(invalid("duplicate native catalog index"));
            }
            unknown.remove(&id);
            if entry.is_dir {
                if let Some(path) = member_output::usable(entry) {
                    // Keep the directory's index. Its path grants access only to
                    // strict descendants, never a same-named file or peer directory.
                    if directories.contains(&path) {
                        selected_ids.insert(id);
                    } else if selected_ids.contains(&id) {
                        indexed_dirs.push(path.clone());
                    }
                    if let Some(name) = options.renames.get(&id) {
                        changed_dirs.insert(path, checked(name)?);
                    }
                }
            }
        }
        if let Some(id) = unknown.iter().next() {
            return Err(invalid(format!("no catalog member with index {id}")));
        }
        directories.extend(indexed_dirs);
        let restrict = !options.indices.is_empty() || !directories.is_empty();
        let mut paths = Vec::with_capacity(listing.entries.len());
        let mut nonempty = HashSet::new();
        for (ordinal, entry) in listing.entries.iter().enumerate() {
            let index = entry
                .native
                .as_ref()
                .map_or(ordinal as u32, |n| n.reference.index);
            let mut row = PlannedPath {
                index,
                source: entry.path.clone(),
                target: None,
                is_dir: entry.is_dir,
                action: Skip,
                nested_pending: false,
                conflicts: vec![],
                reason: None,
            };
            if entry.is_dir && entry.path.components().eq([std::path::Component::CurDir]) {
                paths.push(row);
                continue;
            }
            let path = member_output::usable(entry);
            if restrict
                && !selected_ids.contains(&index)
                && !path
                    .as_ref()
                    .is_some_and(|p| p.ancestors().skip(1).any(|p| directories.contains(p)))
            {
                paths.push(row);
                continue;
            }
            if options.omit_indices.contains(&index) {
                row.reason = Some("omitted".into());
                paths.push(row);
                continue;
            }
            let Some(path) = path.filter(|_| entry.native.is_some()) else {
                row.action = Reject;
                row.conflicts.push(PathConflict::Unsafe);
                row.reason =
                    Some("unsafe archive path, special member or missing native index".into());
                paths.push(row);
                continue;
            };
            if !selected(&path, &include, &exclude) || (options.clean_system && system(&path)) {
                row.reason = Some("filtered".into());
                paths.push(row);
                continue;
            }
            let mut target = if let Some(relative) = &relative {
                match path.strip_prefix(relative) {
                    Ok(rest) if !rest.as_os_str().is_empty() => rest.to_owned(),
                    _ => {
                        paths.push(row);
                        continue;
                    }
                }
            } else {
                path.clone()
            };
            if let Some(name) = options.renames.get(&index) {
                target = checked(name)?;
            } else if !changed_dirs.is_empty() {
                if let Some((parent, new)) = path
                    .ancestors()
                    .skip(1)
                    .find_map(|p| changed_dirs.get(p).map(|new| (p, new)))
                {
                    target = new.join(path.strip_prefix(parent).unwrap());
                }
            }
            if options.flatten {
                if entry.is_dir {
                    paths.push(row);
                    continue;
                }
                target = target.file_name().unwrap().into();
            }
            if !entry.is_dir && options.clean_empty {
                nonempty.extend(target.ancestors().skip(1).map(Path::to_owned));
            }
            row.target = Some(target);
            row.action = if entry.is_dir { Directory } else { Write };
            row.nested_pending = entry
                .native
                .as_ref()
                .is_some_and(|n| n.kind == EntryKind::File);
            paths.push(row);
        }
        if options.clean_empty {
            for row in &mut paths {
                if row.is_dir && row.target.as_ref().is_some_and(|t| !nonempty.contains(t)) {
                    row.action = Skip;
                    row.target = None;
                    row.reason = Some("empty directory".into());
                }
            }
        }
        let explicit = options
            .name
            .as_deref()
            .map(Path::new)
            .map(checked)
            .transpose()?;
        if explicit
            .as_ref()
            .is_some_and(|p| p.components().count() != 1)
        {
            return Err(invalid("the output name must be a single component"));
        }
        let stem = checked(stem).unwrap_or_else(|_| PathBuf::from("archive"));
        let policy = options.layout.unwrap_or_default();
        // A hidden companion may be kept, but must not change either the
        // logical root or the number of children used to classify a wrapper.
        // Count selected content *before* disk conflicts and decoder outcomes.
        let content = paths.iter().filter_map(|row| {
            let target = row.target.as_deref()?;
            (!system(&row.source)).then_some((target, row.is_dir))
        });
        let mut files = content.clone().filter(|(_, dir)| !dir).map(|(p, _)| p);
        let first = files.next();
        let count = usize::from(first.is_some()) + files.count();
        // A volume set must share one parent, so any directory outside
        // the first member's ancestor chain prevents a single-child collapse.
        let content_files = first.and_then(|first| {
            content
                .clone()
                .all(|(p, dir)| !dir || first.starts_with(p))
                .then_some(count)
        });
        let mut layout = Layout::new(content, &stem, policy, options.naming.unwrap_or_default());
        if !options.renames.is_empty() {
            layout = Layout::direct(stem.clone());
        }
        if options.destination == DestinationIntent::Merge || options.flatten || relative.is_some()
        {
            layout = Layout::direct(PathBuf::new());
        }
        if options.destination == DestinationIntent::Exact {
            layout.prefix.clear();
        } else if let Some(name) = explicit {
            layout.prefix = name;
        } else if placement == Placement::SeparateChild
            || (placement == Placement::Root
                && options.independent
                && options.destination != DestinationIntent::Merge
                && layout.prefix.as_os_str().is_empty())
        {
            layout.prefix = stem;
        } else if matches!(placement, Placement::SingleChild | Placement::BoundChild)
            && options.naming != Some(SingleRootNamePolicy::PreserveBoth)
            && (policy == OutputLayoutPolicy::FlatSingle
                || policy == OutputLayoutPolicy::Smart && placement == Placement::BoundChild)
        {
            layout.prefix.clear();
        }
        let batch = batch_suffix(source, &options.batch_root)?;
        Ok(Self {
            paths,
            layout,
            batch,
            content_files,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_subset_selects_exactly_its_members_and_descendants() {
        // Declare the edges independently of path matching. Index order is
        // deliberately different from catalog order. Two nodes share "a/".
        let tree: &[(&str, bool, &[u32])] = &[
            ("a", false, &[]),
            ("a", true, &[2, 3, 4]),
            ("a/b", false, &[]),
            ("a/b", true, &[4]),
            ("a/b/c", false, &[]),
            ("a", true, &[2, 3, 4]),
            ("ab/d", false, &[]),
            ("empty", true, &[]),
        ];
        let listing: ArchiveListing = serde_json::from_value(serde_json::json!({
            "format":"Zip", "entries":tree.iter().enumerate().rev().map(|(index,(path,dir,_))| {
                serde_json::json!({"path":path, "is_dir":dir, "native":{
                    "reference":{"catalog_id":"catalog","index":index},
                    "kind":if *dir {"Directory"} else {"File"}
                }})
            }).collect::<Vec<_>>()
        }))
        .unwrap();
        let select = |options: PlanOptions| {
            Selection::new(
                &listing,
                Path::new("a.zip"),
                Path::new("a"),
                &options,
                Placement::Root,
            )
            .unwrap()
            .paths
            .into_iter()
            .filter(|p| p.target.is_some())
            .map(|p| p.index)
            .collect::<HashSet<_>>()
        };
        for mask in 1..1u32 << tree.len() {
            let indices: Vec<_> = (0..tree.len() as u32)
                .filter(|i| mask & (1 << i) != 0)
                .collect();
            let expected = indices
                .iter()
                .flat_map(|&i| std::iter::once(i).chain(tree[i as usize].2.iter().copied()))
                .collect();
            assert_eq!(
                select(PlanOptions {
                    indices,
                    ..Default::default()
                }),
                expected,
                "mask {mask}"
            );
        }
        assert_eq!(
            select(PlanOptions {
                directories: vec!["a".into()],
                ..Default::default()
            }),
            HashSet::from([1, 2, 3, 4, 5])
        );
        assert!(Selection::new(
            &listing,
            Path::new("a.zip"),
            Path::new("a"),
            &PlanOptions {
                indices: vec![99],
                ..Default::default()
            },
            Placement::Root
        )
        .is_err());
    }
}
