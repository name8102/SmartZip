//! A pending file has an immutable identity, not just a path. A copy can
//! itself be renamed or deleted before saving. Collapse this view to SDK
//! edits only at the commit boundary, before the source version is checked.
use smartzip_archive::write::{member_name, Edit, EditHistory, UpdateMode, Version};
use smartzip_files::{Catalog, Entry, Navigation, NodeId};
use std::{
    collections::{BTreeMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

pub const NEW: u64 = u32::MAX as u64 + 1;

#[derive(Clone, Debug)]
pub enum Content {
    Archive(u32),
    Disk(PathBuf, Version),
    Link(PathBuf, PathBuf),
    Directory,
}
impl Content {
    pub fn file(&self) -> Option<&Path> {
        if let Self::Disk(path, ..) = self {
            Some(path)
        } else {
            None
        }
    }
    fn check(&self) -> io::Result<()> {
        let path = match self {
            Self::Disk(p, v) if &Version::read(p)? != v => p,
            Self::Link(p, t) if &fs::read_link(p)? != t => p,
            _ => return Ok(()),
        };
        Err(io::Error::other(format!(
            "输入已更改，请重新添加：{}",
            path.display()
        )))
    }
}
#[derive(Clone, Debug)]
pub struct Row {
    pub entry: Entry,
    pub content: Content,
}
impl Row {
    pub fn from_path(path: &Path, name: &str) -> io::Result<Self> {
        let m = fs::symlink_metadata(path)?;
        let content = if m.is_dir() {
            Content::Directory
        } else if m.is_symlink() {
            Content::Link(path.into(), fs::read_link(path)?)
        } else {
            Content::Disk(path.into(), Version::read(path)?)
        };
        Ok(Self {
            entry: Entry {
                path: member_name(name)?,
                size: (!m.is_dir()).then_some(m.len()),
                directory: m.is_dir(),
                modified: m
                    .modified()
                    .ok()
                    .and_then(|v| v.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64),
                ..Default::default()
            },
            content,
        })
    }
}
#[derive(Clone, Debug)]
enum Change {
    Set(Row),
    Delete(u64),
    Comment(String),
}
#[derive(Default)]
pub struct Draft {
    history: EditHistory<Change>,
    changed: BTreeMap<u64, Option<Row>>,
    next: u64,
    pub comment: Option<String>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Naming {
    Rename,
    Move,
    Copy,
}

pub fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.into()
    } else {
        format!("{folder}/{name}")
    }
}
fn substitute(template: &str, name: &str, number: usize) -> String {
    let p = Path::new(name);
    // Never interpret substitutions inside a literal filename.
    let mut tail = template;
    let mut result = String::new();
    while let Some((before, after)) = tail.split_once('{') {
        result.push_str(before);
        if let Some(v) = after.strip_prefix("n}") {
            result.push_str(&number.to_string());
            tail = v
        } else if let Some(v) = after.strip_prefix("name}") {
            result.push_str(name);
            tail = v
        } else if let Some(v) = after.strip_prefix("stem}") {
            result.push_str(p.file_stem().and_then(|s| s.to_str()).unwrap_or(name));
            tail = v
        } else if let Some(v) = after.strip_prefix("ext}") {
            result.push_str(p.extension().and_then(|s| s.to_str()).unwrap_or(""));
            tail = v
        } else {
            result.push('{');
            tail = after
        }
    }
    result
}
pub fn roots(nav: &Navigation) -> Vec<NodeId> {
    let chosen = &nav.location.selection.selected;
    nav.rows
        .iter()
        .copied()
        .filter(|id| {
            chosen.contains(id)
                && !nav
                    .catalog
                    .ancestors(nav.catalog.get(*id).parent)
                    .iter()
                    .any(|i| chosen.contains(i))
        })
        .collect()
}

impl Draft {
    pub fn dirty(&self) -> bool {
        !self.changed.is_empty() || self.comment.is_some()
    }
    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }
    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }
    pub fn count(&self) -> usize {
        self.changed.len() + usize::from(self.comment.is_some())
    }
    pub fn contains(&self, id: u64) -> bool {
        self.changed.contains_key(&id)
    }
    fn new_id(&mut self) -> u64 {
        self.next += 1;
        NEW + self.next
    }
    pub fn undo(&mut self, redo: bool) -> bool {
        let done = if redo {
            self.history.redo()
        } else {
            self.history.undo()
        };
        if done {
            self.rebuild()
        }
        done
    }
    fn push(&mut self, items: Vec<Change>) {
        self.history.push(items);
        self.rebuild()
    }
    fn rebuild(&mut self) {
        self.changed.clear();
        self.comment = None;
        for item in self.history.applied() {
            match item {
                Change::Set(row) => {
                    self.changed.insert(row.entry.index, Some(row.clone()));
                }
                Change::Delete(index) if *index >= NEW => {
                    self.changed.remove(index);
                }
                Change::Delete(index) => {
                    self.changed.insert(*index, None);
                }
                Change::Comment(s) => self.comment = Some(s.clone()),
            }
        }
    }
    pub fn catalog(&self, base: &Arc<Catalog>) -> Arc<Catalog> {
        if self.changed.is_empty() {
            return base.clone();
        }
        let kept = base
            .entries()
            .filter(|e| !self.changed.contains_key(&e.index))
            .cloned();
        let modified = self.changed.values().flatten().map(|r| r.entry.clone());
        Arc::new(Catalog::new(kept.chain(modified)))
    }
    pub fn content(&self, id: u64) -> Option<Content> {
        match self.changed.get(&id) {
            Some(row) => row.as_ref().map(|r| r.content.clone()),
            None => u32::try_from(id).ok().map(Content::Archive),
        }
    }
    pub fn delete(&mut self, nav: &Navigation) {
        self.push(
            nav.selected_members(false)
                .into_iter()
                .map(Change::Delete)
                .collect(),
        )
    }
    pub fn mkdir(&mut self, name: &str) -> io::Result<()> {
        let index = self.new_id();
        let row = Row {
            entry: Entry {
                index,
                path: member_name(name)?,
                directory: true,
                ..Default::default()
            },
            content: Content::Directory,
        };
        self.push(vec![Change::Set(row)]);
        Ok(())
    }
    pub fn rename(&mut self, nav: &Navigation, how: Naming, template: &str) -> io::Result<()> {
        let mut batch = Vec::new();
        let selected = roots(nav);
        for (number, id) in selected.iter().copied().enumerate() {
            let catalog = &nav.catalog;
            let node = catalog.get(id);
            let from = catalog.path(id);
            let dest = match how {
                Naming::Rename if selected.len() == 1 => template.into(),
                Naming::Rename => join(
                    &catalog.path(node.parent),
                    &substitute(template, &node.name, number + 1),
                ),
                _ => join(template.trim_end_matches('/'), &node.name),
            };
            let dest = member_name(&dest)?;
            if node.directory && dest.starts_with(&format!("{from}/")) {
                return Err(io::Error::other("不能把文件夹放入自身"));
            }
            for index in catalog.members([id], false) {
                let Some(entry) = catalog
                    .by_index(index)
                    .and_then(|k| catalog.get(k).entry.clone())
                else {
                    continue;
                };
                let Some(content) = self.content(index) else {
                    continue;
                };
                let suffix = entry
                    .path
                    .strip_prefix(&from)
                    .ok_or_else(|| io::Error::other("无法确定相对路径"))?;
                let path = member_name(&format!("{dest}{suffix}"))?;
                if path == entry.path && how != Naming::Copy {
                    continue;
                }
                let index = if how == Naming::Copy {
                    self.new_id()
                } else {
                    index
                };
                batch.push(Change::Set(Row {
                    entry: Entry {
                        index,
                        path,
                        ..entry
                    },
                    content,
                }));
            }
        }
        self.push(batch);
        Ok(())
    }
    /// Resolve against the visible draft, not just the original index. One
    /// user action, including an entire dropped tree, is undone in one step.
    pub fn merge(
        &mut self,
        catalog: &Catalog,
        rows: Vec<Row>,
        mode: UpdateMode,
    ) -> io::Result<(usize, usize, usize)> {
        let mut by_name = std::collections::HashMap::new();
        for entry in catalog.entries() {
            by_name
                .entry(entry.path.trim_end_matches('/'))
                .and_modify(|old| *old = None)
                .or_insert(Some(entry));
        }
        let mut incoming = HashSet::new();
        let mut batch = Vec::with_capacity(rows.len());
        let (mut added, mut replaced, mut skipped) = (0, 0, 0);
        for mut row in rows {
            let name = row.entry.path.trim_end_matches('/');
            if !incoming.insert(name.to_owned()) {
                return Err(io::Error::other(format!("多个输入使用相同的路径：{name}")));
            }
            let old = match by_name.get(name) {
                Some(Some(entry)) => Some(*entry),
                Some(None) => {
                    return Err(io::Error::other(format!(
                        "归档内有多个同名成员，请选中其中一个替换：{name}"
                    )))
                }
                None => None,
            };
            if old.is_some_and(|e| e.directory != row.entry.directory)
                || !row.entry.directory && catalog.directory(name).is_some()
            {
                return Err(io::Error::other(format!("文件和目录重名：{name}")));
            }
            if row.entry.directory && catalog.directory(name).is_some() {
                continue;
            }
            if !mode.accepts(old.map(|e| row.entry.modified.cmp(&e.modified))) {
                skipped += 1;
                continue;
            }
            if let Some(entry) = old {
                replaced += 1;
                if matches!(row.content, Content::Link(..)) && entry.index < NEW {
                    batch.push(Change::Delete(entry.index));
                    row.entry.index = self.new_id();
                } else {
                    row.entry.index = entry.index;
                }
            } else {
                added += 1;
                row.entry.index = self.new_id();
            }
            batch.push(Change::Set(row));
        }
        if !batch.is_empty() {
            self.push(batch);
        }
        Ok((added, replaced, skipped))
    }
    pub fn replace(&mut self, catalog: &Catalog, files: &[(u64, PathBuf)]) -> io::Result<()> {
        let mut batch = vec![];
        for (index, path) in files {
            let id = catalog
                .by_index(*index)
                .ok_or_else(|| io::Error::other("目标成员不存在"))?;
            let mut row = Row::from_path(path, &catalog.path(id))?;
            if catalog.get(id).directory || !matches!(row.content, Content::Disk(..)) {
                return Err(io::Error::other("仅能替换普通文件"));
            }
            row.entry.index = *index;
            batch.push(Change::Set(row));
        }
        self.push(batch);
        Ok(())
    }
    pub fn set_comment(&mut self, text: String) {
        self.push(vec![Change::Comment(text)])
    }

    /// Copies read original data, so they must precede replacements and
    /// deletions of their source. Copies of replacements point to disk.
    pub fn commands(&self) -> io::Result<Vec<Edit>> {
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for (&id, op) in &self.changed {
            let Some(row) = op else {
                after.push(Edit::Delete { index: id as u32 });
                continue;
            };
            row.content.check()?;
            let name = row.entry.path.clone();
            if id >= NEW {
                match &row.content {
                    Content::Archive(index) => before.push(Edit::Copy {
                        index: *index,
                        name,
                    }),
                    Content::Disk(path, _) | Content::Link(path, _) => after.push(Edit::Add {
                        path: path.clone(),
                        name,
                    }),
                    Content::Directory => after.push(Edit::Mkdir { name }),
                }
            } else {
                let index = id as u32;
                after.push(Edit::Rename { index, name });
                if let Content::Disk(path, _) = &row.content {
                    after.push(Edit::Replace {
                        index,
                        path: path.clone(),
                    })
                }
            }
        }
        before.extend(after);
        Ok(before)
    }
    pub fn conflicts(&self, catalog: &Catalog) -> usize {
        let mut seen = HashSet::new();
        catalog
            .entries()
            .filter(|e| !seen.insert(e.path.trim_end_matches('/')))
            .count()
    }
}
pub fn enumerate(
    paths: Vec<PathBuf>,
    target: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> io::Result<Vec<Row>> {
    fn file_name(p: &Path) -> io::Result<&str> {
        p.file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| io::Error::other("文件名需要是有效 UTF-8"))
    }
    let mut stack = Vec::new();
    for path in paths {
        let name = join(target, file_name(&path)?);
        stack.push((path, name));
    }
    let mut rows = Vec::new();
    while let Some((path, name)) = stack.pop() {
        if cancel.is_cancelled() {
            return Err(io::Error::other("已取消"));
        }
        let row = Row::from_path(&path, &name)?;
        if row.entry.directory {
            for child in fs::read_dir(&path)? {
                let child = child?.path();
                let name = join(&name, file_name(&child)?);
                stack.push((child, name));
            }
        }
        rows.push(row);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn base() -> Arc<Catalog> {
        Arc::new(Catalog::new(
            ["文件夹/a.txt", "文件夹/b.txt", "重复", "重复"]
                .into_iter()
                .enumerate()
                .map(|(index, path)| Entry {
                    index: index as u64,
                    path: path.into(),
                    ..Default::default()
                }),
        ))
    }
    #[test]
    fn subtree_copy_survives_removing_the_original() {
        let original = base();
        let mut nav = Navigation::new(original.clone());
        let mut draft = Draft::default();
        draft.rename(&nav, Naming::Copy, "副本").unwrap();
        nav.replace_catalog(draft.catalog(&original));
        draft.delete(&nav);
        assert_eq!(draft.catalog(&original).count(), 4);
        let cmds = draft.commands().unwrap();
        assert!(matches!(&cmds[0],Edit::Copy{index:0,name} if name=="副本/文件夹/a.txt"));
        assert!(matches!(cmds[2], Edit::Delete { index: 0 }));
        assert!(draft.undo(false));
        assert_eq!(draft.catalog(&original).count(), 6);
        assert!(draft.undo(false));
        assert!(!draft.dirty());
        draft.mkdir("空目录").unwrap();
        assert!(!draft.can_redo());
        assert!(draft.mkdir("../越界").is_err());
    }
    #[test]
    fn update_modes_apply_to_the_visible_draft_as_one_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("file");
        fs::write(&p, b"bytes").unwrap();
        let old = Arc::new(Catalog::new([Entry {
            index: 9,
            path: "old".into(),
            modified: Some(200),
            ..Default::default()
        }]));
        for (mode, expected) in [
            (UpdateMode::AddOrReplace, (1, 1, 0)),
            (UpdateMode::Newer, (1, 0, 1)),
            (UpdateMode::NewOnly, (1, 0, 1)),
            (UpdateMode::ExistingOnly, (0, 1, 1)),
        ] {
            let mut draft = Draft::default();
            let mut updated = Row::from_path(&p, "old").unwrap();
            updated.entry.modified = Some(100);
            let other = Row::from_path(&p, "new").unwrap();
            assert_eq!(
                draft.merge(&old, vec![updated, other], mode).unwrap(),
                expected
            );
            assert_eq!(draft.catalog(&old).count(), 1 + expected.0);
            assert_eq!(
                draft
                    .commands()
                    .unwrap()
                    .iter()
                    .filter(|e| matches!(e, Edit::Replace { index: 9, .. }))
                    .count(),
                expected.1
            );
            assert!(draft.undo(false));
            assert!(!draft.dirty());
        }
        let mut draft = Draft::default();
        let first = Row::from_path(&p, "same").unwrap();
        assert!(draft
            .merge(
                &old,
                vec![first.clone(), first.clone()],
                UpdateMode::AddOrReplace
            )
            .is_err());
        assert!(!draft.dirty());
        draft
            .merge(&old, vec![first.clone()], UpdateMode::NewOnly)
            .unwrap();
        let current = draft.catalog(&old);
        assert_eq!(
            draft
                .merge(&current, vec![first], UpdateMode::ExistingOnly)
                .unwrap(),
            (0, 1, 0)
        );
        assert!(matches!(
            draft.commands().unwrap().as_slice(),
            [Edit::Add { .. }]
        ));
    }
    #[test]
    fn changed_disk_input_blocks_save() {
        let temp = tempfile::tempdir().unwrap();
        let p = temp.path().join("a");
        fs::write(&p, b"v1").unwrap();
        let mut draft = Draft::default();
        draft.replace(&base(), &[(0, p.clone())]).unwrap();
        fs::write(p, b"v2 changed").unwrap();
        assert!(draft.commands().is_err())
    }
}
