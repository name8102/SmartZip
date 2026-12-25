use super::*;
use smartzip_sevenzip::{Entry, UpdateItem, WriteData};
use std::collections::HashMap;

pub(super) struct Plan {
    pub items: Vec<UpdateItem>,
    pub manifest: Manifest,
    pub inputs: Vec<(PathBuf, Version)>,
}

pub(super) fn entry(e: &Entry) -> Member {
    Member {
        original_index: Some(e.index),
        name: e.name.clone(),
        directory: e.is_dir,
        symlink: e.link.is_some() || e.unix_mode.is_some_and(|m| m & 0o170000 == 0o120000),
        unix_mode: e.unix_mode,
        size: e.size.unwrap_or(0),
        modified: e.modified,
        crc32: e.crc,
        blake3: None,
    }
}

pub fn name(s: &str) -> io::Result<String> {
    let normalized = s.replace('\\', "/");
    let path = crate::safety::safe_entry_path(normalized.as_bytes())
        .ok_or_else(|| invalid(format!("unsafe archive member: {s:?}")))?;
    if path.to_string_lossy() != normalized.trim_end_matches('/') {
        return Err(invalid(format!("ambiguous member name: {s:?}")));
    }
    Ok(path.to_string_lossy().into_owned())
}

struct Row {
    item: UpdateItem,
    original_index: Option<u32>,
    crc32: Option<u32>,
}
fn disk(path: &Path, member: String) -> io::Result<Row> {
    let m = fs::symlink_metadata(path)?;
    if !m.is_file() && !m.is_dir() && !m.is_symlink() {
        return Err(invalid(format!(
            "not a regular file or directory: {}",
            path.display()
        )));
    }
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        Some(m.permissions().mode() & 0o777)
    };
    #[cfg(not(unix))]
    let mode = None;
    let ticks = m
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or_else(|e| -(e.duration().as_nanos() as i128))
        / 100
        + 116444736000000000;
    Ok(Row {
        item: UpdateItem {
            name: member,
            size: if m.is_dir() { 0 } else { m.len() },
            unix_mode: mode,
            modified: u64::try_from(ticks).ok(),
            directory: m.is_dir(),
            data: if m.is_dir() {
                WriteData::Directory
            } else if m.is_symlink() {
                let target = fs::read_link(path)?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| invalid("link target is not valid UTF-8"))?;
                WriteData::Symlink(target)
            } else {
                WriteData::File(path.into())
            },
        },
        original_index: None,
        crc32: None,
    })
}
fn walk<'a>(root: &'a Path, base: &'a Path) -> impl Iterator<Item = io::Result<Row>> + 'a {
    walkdir::WalkDir::new(root)
        .follow_root_links(false)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| entry.path_is_symlink() || !super::worker::internal(entry.path()))
        .map(move |node| {
            let node = node?;
            let path = node.path();
            let mut sub = base.to_path_buf();
            if path != root {
                sub.push(path.strip_prefix(root).map_err(io::Error::other)?);
            }
            let n = name(
                sub.to_str()
                    .ok_or_else(|| invalid("file name is not valid UTF-8"))?,
            )?;
            disk(path, n)
        })
}

use crate::paths::{filters, selected};
fn original(e: &Entry) -> Row {
    Row {
        item: UpdateItem {
            name: e.name.clone(),
            size: e.size.unwrap_or(0),
            unix_mode: e.unix_mode,
            modified: e.modified,
            directory: e.is_dir,
            data: if let Some(target) = &e.link {
                WriteData::Symlink(target.clone())
            } else {
                WriteData::Original {
                    index: e.index,
                    rename: false,
                }
            },
        },
        original_index: Some(e.index),
        crc32: e.crc,
    }
}

pub(super) fn build(
    req: &WriteRequest,
    format: &str,
    entries: &[Entry],
    comment: Option<String>,
) -> io::Result<Plan> {
    let mut rows: BTreeMap<u32, Row> = entries.iter().map(|e| (e.index, original(e))).collect();
    let mut additions = vec![];
    let mut inputs = vec![];
    let mut warnings = vec![];
    for edit in &req.edits {
        let index = match edit {
            Edit::Mkdir { name: n } => {
                additions.push(Row {
                    item: UpdateItem {
                        name: name(n)?,
                        size: 0,
                        directory: true,
                        modified: None,
                        unix_mode: Some(0o755),
                        data: WriteData::Directory,
                    },
                    original_index: None,
                    crc32: None,
                });
                continue;
            }
            Edit::Add { path, name: n } => {
                for row in walk(path, Path::new(&name(n)?)) {
                    additions.push(row?);
                }
                continue;
            }
            Edit::Delete { index }
            | Edit::Replace { index, .. }
            | Edit::Copy { index, .. }
            | Edit::Rename { index, .. } => *index,
        };
        let row = rows
            .get_mut(&index)
            .ok_or_else(|| invalid(format!("missing or deleted member index: {index}")))?;
        match edit {
            Edit::Delete { .. } => {
                rows.remove(&index);
            }
            Edit::Rename { name: n, .. } => {
                row.item.name = name(n)?;
                if let WriteData::Original { rename, .. } = &mut row.item.data {
                    *rename = true
                }
            }
            Edit::Copy { name: n, .. } => {
                let mut item = row.item.clone();
                item.name = name(n)?;
                if let WriteData::Original { rename, .. } = &mut item.data {
                    *rename = true
                }
                additions.push(Row {
                    item,
                    original_index: row.original_index,
                    crc32: row.crc32,
                });
            }
            Edit::Replace { path, .. } => {
                let mut next = disk(path, row.item.name.clone())?;
                if row.item.directory || next.item.directory {
                    return Err(invalid("replace requires two files"));
                }
                next.original_index = Some(index);
                *row = next;
            }
            _ => unreachable!(),
        }
    }
    let mut rows: Vec<_> = rows.into_values().chain(additions).collect();
    let mut by_name = HashMap::new();
    for (i, row) in rows.iter_mut().enumerate() {
        row.item.name = name(&row.item.name)?;
        if by_name.insert(row.item.name.clone(), i).is_some() {
            return Err(invalid(format!("duplicate name after edits: {}; select members by index to rename or remove duplicates",row.item.name)));
        }
    }
    let mut incoming = std::collections::HashSet::new();
    let include = filters(&req.options.include)?;
    let exclude = filters(&req.options.exclude)?;
    let prefix = if req.options.prefix.is_empty() {
        PathBuf::new()
    } else {
        PathBuf::from(name(&req.options.prefix)?)
    };
    for input in &req.inputs {
        let absolute;
        let root = if input.file_name().is_some() {
            input
        } else {
            absolute = input.canonicalize()?;
            &absolute
        };
        if req.options.files_only && !fs::symlink_metadata(root)?.is_file() {
            return Err(invalid("only regular files are allowed"));
        }
        let strip = req.options.contents_only && fs::symlink_metadata(root)?.is_dir();
        let base = root
            .file_name()
            .ok_or_else(|| invalid("input must have a basename"))?;
        for next in walk(root, Path::new(base)) {
            let mut next = next?;
            let path = Path::new(&next.item.name);
            if !selected(path, &include, &exclude) {
                continue;
            }
            let relative = if strip {
                if path == Path::new(base) {
                    continue;
                }
                path.strip_prefix(base).map_err(io::Error::other)?
            } else if req.options.flatten {
                if next.item.directory {
                    continue;
                }
                if matches!(next.item.data, WriteData::Symlink(_)) {
                    return Err(invalid("cannot flatten links safely"));
                }
                Path::new(path.file_name().unwrap())
            } else {
                path
            };
            let n = name(prefix.join(relative).to_str().unwrap())?;
            next.item.name = n.clone();
            if !incoming.insert(n.clone()) {
                return Err(invalid(format!("two inputs use the same member name: {n}")));
            }

            if let Some(&ix) = by_name.get(&n) {
                let old = &mut rows[ix];
                if old.item.directory != next.item.directory {
                    return Err(invalid(format!("file/directory conflict at {n}")));
                }
                if !req
                    .options
                    .update
                    .accepts(Some(next.item.modified.cmp(&old.item.modified)))
                {
                    continue;
                }
                next.original_index = old.original_index;
                *old = next;
            } else if req.options.update.accepts(None) {
                by_name.insert(n, rows.len());
                rows.push(next);
            }
        }
    }
    if options::single(format) && (rows.len() != 1 || rows[0].item.directory) {
        return Err(invalid(
            "a single-stream format requires exactly one file; use tar.* for multiple members",
        ));
    }
    if rows.is_empty() && entries.is_empty() {
        return Err(invalid("no members to write"));
    }
    let mut members = Vec::with_capacity(rows.len());
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut path = row.item.name.as_str();
        while let Some((parent, _)) = path.rsplit_once('/') {
            if by_name
                .get(parent)
                .is_some_and(|ix| !rows[*ix].item.directory)
            {
                return Err(invalid(format!("a file blocks the directory {parent}")));
            }
            path = parent;
        }
    }
    let mut targets = std::collections::HashSet::new();
    for row in &rows {
        let p = Path::new(&row.item.name);
        if !matches!(row.item.data, WriteData::Symlink(_)) {
            targets.insert(p.to_owned());
        }
        targets.extend(
            p.ancestors()
                .skip(1)
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_owned),
        );
    }
    #[cfg(unix)]
    let mut independent_links = false;
    for row in rows {
        let mut item = row.item;
        if let WriteData::Symlink(target) = &mut item.data {
            if format == "wim" || options::single(format) {
                return Err(invalid("use TAR, ZIP or 7z to preserve symbolic links"));
            }
            let path = Path::new(&item.name);
            let resolved = crate::sevenzip::link_target(path, target, false)
                .filter(|p| targets.contains(p) && !path.starts_with(p))
                .ok_or_else(|| {
                    invalid(format!(
                        "unsafe, chained or unselected link target for {}",
                        item.name
                    ))
                })?;
            *target = crate::sevenzip::relative_link_target(path, &resolved)
                .to_string_lossy()
                .into_owned();
            item.size = target.len() as u64;
            item.unix_mode = Some(0o120777);
        }
        match &item.data {
            WriteData::File(path) => {
                let metadata = fs::symlink_metadata(path)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    independent_links |= metadata.nlink() > 1;
                }
                inputs.push((path.clone(), Version::from_metadata(&metadata)?));
            }
            WriteData::Original { index, .. } => {
                let e = &entries[*index as usize];
                if e.special
                    || e.link.is_some()
                    || e.hard_link.is_some()
                    || e.unix_mode
                        .is_some_and(|m| !matches!(m & 0o170000, 0 | 0o100000 | 0o040000))
                {
                    return Err(invalid(
                        "links and special entries cannot be rewritten as regular files",
                    ));
                }
            }
            _ => {}
        }
        members.push(Member {
            original_index: row.original_index,
            name: item.name.clone(),
            directory: item.directory,
            symlink: matches!(item.data, WriteData::Symlink(_)),
            unix_mode: item.unix_mode,
            size: item.size,
            modified: item.modified,
            crc32: row.crc32,
            blake3: None,
        });
        items.push(item);
    }
    #[cfg(unix)]
    if independent_links {
        warnings.push("hard-linked inputs are stored as independent files".into());
    }
    if options::single(format) {
        warnings.push("single-stream output may not preserve names, dates or permissions".into());
    }
    if format == "wim" {
        warnings.push("WIM may not preserve Unix permissions".into())
    }
    let manifest = Manifest {
        format: format.into(),
        members,
        comment,
        warnings,
    };
    Ok(Plan {
        items,
        inputs,
        manifest,
    })
}
