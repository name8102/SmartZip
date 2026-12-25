use crate::{Catalog, Column, NodeId, Order, ROOT};
use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
};

/// Position-based selection gestures over stable IDs. The range anchor stays
/// fixed across reversals; a new sort moves the anchor with its member.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    pub current: Option<NodeId>,
    pub selected: HashSet<NodeId>,
    anchor: Option<NodeId>,
}
impl Selection {
    pub fn range(anchor: usize, cursor: usize) -> std::ops::RangeInclusive<usize> {
        anchor.min(cursor)..=anchor.max(cursor)
    }
    pub fn pick(&mut self, rows: &[NodeId], pos: usize, toggle: bool, range: bool) {
        let Some(&id) = rows.get(pos) else { return };
        if range {
            let anchor = self.anchor.or(self.current).unwrap_or(id);
            let start = rows.iter().position(|&n| n == anchor).unwrap_or(pos);
            if !toggle {
                self.selected.clear();
            }
            self.selected
                .extend(rows[Self::range(start, pos)].iter().copied());
            self.anchor = Some(anchor);
        } else {
            self.anchor = Some(id);
            if !toggle {
                self.selected.clear();
            }
            if toggle && !self.selected.insert(id) {
                self.selected.remove(&id);
            } else {
                self.selected.insert(id);
            }
        }
        self.current = Some(id);
    }
    pub fn all(&mut self, rows: &[NodeId]) {
        self.selected = rows.iter().copied().collect();
        if self.current.is_none() {
            self.current = rows.first().copied();
        }
        self.anchor = self.current;
    }
    pub fn only(&mut self, id: NodeId) {
        self.current = Some(id);
        self.anchor = Some(id);
        self.selected.clear();
        self.selected.insert(id);
    }
}

#[derive(Debug, Clone, Default)]
pub struct Location {
    pub directory: NodeId,
    pub flat: bool,
    pub query: String,
    pub selection: Selection,
    /// Restored by the host after a list/grid relayout.
    pub first_visible: usize,
}

#[derive(Debug)]
pub struct Navigation {
    pub catalog: Arc<Catalog>,
    pub location: Location,
    pub order: Order,
    pub expanded: HashSet<NodeId>,
    pub rows: Arc<[NodeId]>,
    pub tree: Arc<[(NodeId, usize)]>,
    past: VecDeque<Location>,
    future: Vec<Location>,
    position: Option<usize>,
}
impl Navigation {
    pub fn new(catalog: Arc<Catalog>) -> Self {
        let mut this = Self {
            catalog,
            location: Location::default(),
            order: Order::default(),
            expanded: HashSet::new(),
            rows: Arc::default(),
            tree: Arc::default(),
            past: VecDeque::new(),
            future: vec![],
            position: None,
        };
        this.refresh();
        this
    }
    fn refresh(&mut self) {
        let dir = self.location.directory;
        self.expanded.extend(self.catalog.ancestors(dir));
        self.tree = self.catalog.folder_tree(&self.expanded).into();
        self.refresh_rows();
    }
    fn refresh_rows(&mut self) {
        let l = &mut self.location;
        self.rows = self
            .catalog
            .rows(l.directory, l.flat, &l.query, self.order)
            .into();
        self.position = l
            .selection
            .current
            .and_then(|n| self.rows.iter().position(|&i| i == n));
        if self.position.is_none() {
            l.selection = Selection::default();
            if let Some(&first) = self.rows.first() {
                l.selection.only(first);
                self.position = Some(0);
            }
        } else if l.selection.selected.len() > 1 {
            let visible: HashSet<_> = self.rows.iter().copied().collect();
            l.selection.selected.retain(|id| visible.contains(id));
        }
    }
    pub fn toggle_tree(&mut self, id: NodeId) {
        if !self.expanded.insert(id) {
            self.expanded.remove(&id);
        }
        self.tree = self.catalog.folder_tree(&self.expanded).into();
    }
    pub fn sort(&mut self, column: Column) {
        self.order = Order {
            column,
            descending: self.order.column == column && !self.order.descending,
        };
        self.refresh_rows();
    }
    pub fn filter(&mut self, query: &str) {
        if self.location.query != query {
            self.location.query = query.to_owned();
            self.location.first_visible = 0;
            self.refresh_rows();
        }
    }
    pub fn current(&self) -> Option<NodeId> {
        self.location.selection.current
    }
    pub fn position(&self) -> Option<usize> {
        self.position
    }
    pub fn pick(&mut self, pos: usize, toggle: bool, range: bool) {
        if pos < self.rows.len() {
            self.location.selection.pick(&self.rows, pos, toggle, range);
            self.position = Some(pos);
        }
    }
    pub fn advance(&mut self, delta: isize, range: bool, files_only: bool) -> bool {
        let Some(last) = self.rows.len().checked_sub(1) else {
            return false;
        };
        let here = self.position.unwrap_or(0);
        let mut to = here.saturating_add_signed(delta).min(last);
        if files_only {
            while self.catalog.get(self.rows[to]).directory {
                let next = to.saturating_add_signed(delta.signum()).min(last);
                if next == to {
                    return false;
                }
                to = next;
            }
        }
        if here == to {
            return false;
        }
        self.pick(to, false, range);
        true
    }
    pub fn visit(&mut self, id: NodeId, flat: bool) {
        if !self.catalog.get(id).directory {
            return;
        }
        if self.location.directory == id
            && self.location.flat == flat
            && self.location.query.is_empty()
        {
            return;
        }
        let mut next = Location {
            directory: id,
            flat,
            ..Location::default()
        };
        if self.catalog.get(self.location.directory).parent == id && self.location.directory != ROOT
        {
            next.selection.only(self.location.directory);
        }
        if self.past.len() == 64 {
            self.past.pop_front();
        }
        self.past
            .push_back(std::mem::replace(&mut self.location, next));
        self.future.clear();
        self.refresh();
    }
    pub fn parent(&mut self) -> bool {
        let dir = self.location.directory;
        if dir == ROOT && !self.location.flat && self.location.query.is_empty() {
            return false;
        }
        self.visit(self.catalog.get(dir).parent, false);
        true
    }
    pub fn can_back(&self) -> bool {
        !self.past.is_empty()
    }
    pub fn can_forward(&self) -> bool {
        !self.future.is_empty()
    }
    pub fn back(&mut self) -> bool {
        let Some(prev) = self.past.pop_back() else {
            return false;
        };
        self.future
            .push(std::mem::replace(&mut self.location, prev));
        self.refresh();
        true
    }
    pub fn forward(&mut self) -> bool {
        let Some(next) = self.future.pop() else {
            return false;
        };
        self.past
            .push_back(std::mem::replace(&mut self.location, next));
        self.refresh();
        true
    }
    pub fn selected_members(&self, files_only: bool) -> Vec<u64> {
        self.catalog
            .members(self.location.selection.selected.iter().copied(), files_only)
    }
    /// Refresh after a rename, encoding change, or edit without selecting an
    /// unrelated item by its old row position.
    pub fn replace_catalog(&mut self, new: Arc<Catalog>) {
        let old = std::mem::replace(&mut self.catalog, new);
        let translate = |id| {
            old.get(id)
                .index()
                .and_then(|k| self.catalog.by_index(k))
                .or_else(|| {
                    old.get(id)
                        .directory
                        .then(|| self.catalog.directory(&old.path(id)))
                        .flatten()
                })
        };
        let translate_location = |loc: &mut Location| {
            loc.directory = translate(loc.directory)
                .filter(|&i| self.catalog.get(i).directory)
                .unwrap_or(ROOT);
            loc.selection.selected = loc
                .selection
                .selected
                .iter()
                .copied()
                .filter_map(translate)
                .collect();
            loc.selection.current = loc.selection.current.and_then(translate);
            loc.selection.anchor = loc.selection.anchor.and_then(translate);
        };
        translate_location(&mut self.location);
        self.past
            .iter_mut()
            .chain(&mut self.future)
            .for_each(translate_location);
        self.expanded = self
            .expanded
            .iter()
            .copied()
            .filter_map(translate)
            .collect();
        self.refresh();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Entry;
    fn sample() -> Arc<Catalog> {
        Arc::new(Catalog::new(
            [
                "相片/10.jpg",
                "相片/2.jpg",
                "相片/2.jpg",
                "b.txt",
                "相片/",
                "另一个/2.jpg",
            ]
            .into_iter()
            .enumerate()
            .map(|(id, p)| Entry {
                path: p.into(),
                index: id as u64,
                directory: p.ends_with('/'),
                size: Some(id as u64 * 1024),
                ..Entry::default()
            }),
        ))
    }
    #[test]
    fn duplicate_navigation_history_and_filter() {
        let c = sample();
        let dir = c.directory("相片").unwrap();
        assert_eq!(c.members([dir, c.by_index(1).unwrap()], true), [0, 1, 2]);
        let mut n = Navigation::new(c.clone());
        n.visit(dir, false);
        assert_eq!(
            n.rows
                .iter()
                .map(|&k| c.get(k).index().unwrap())
                .collect::<Vec<_>>(),
            [1, 2, 0]
        );
        n.pick(1, false, false);
        n.location.first_visible = 1;
        n.visit(ROOT, true);
        n.filter("ext:JPG 相片 size:>1k");
        assert_eq!(n.rows.len(), 1);
        assert_eq!(n.selected_members(true), [2]);
        assert!(n.back());
        assert_eq!(n.location.first_visible, 1);
        assert_eq!(n.selected_members(true), [2]);
        assert!(n.forward());
        assert_eq!(n.location.query, "ext:JPG 相片 size:>1k");
        n.replace_catalog(sample());
        assert_eq!(n.selected_members(true), [2]);
    }
    #[test]
    fn reversals_keep_anchor_and_clamp_at_last() {
        let mut n = Navigation::new(sample());
        n.visit(ROOT, true);
        n.pick(1, false, false);
        n.advance(3, true, true);
        assert_eq!(n.location.selection.selected.len(), 4);
        n.advance(-2, true, true);
        assert_eq!(n.location.selection.selected.len(), 2);
        n.advance(50, false, true);
        assert!(!n.advance(1, false, true));
        assert_eq!(n.position(), Some(n.rows.len() - 1));
        n.sort(Column::Size);
        assert_eq!(n.current(), n.rows.get(n.position().unwrap()).copied());
    }
    #[test]
    fn labels_never_escape_hierarchy() {
        let c = Catalog::new([
            Entry {
                path: "../escape".into(),
                index: 120,
                ..Entry::default()
            },
            Entry {
                path: "empty/".into(),
                directory: true,
                index: 121,
                ..Entry::default()
            },
        ]);
        assert_eq!(c.get(ROOT).children.len(), 2);
        assert_eq!(c.path(c.by_index(120).unwrap()), "../escape");
        assert_eq!(c.members([ROOT], true), [120]);
    }
}
