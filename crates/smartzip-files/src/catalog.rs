use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// Internal node keys never travel to a decoder. Only the host-issued member
/// index does. In particular two items with identical paths are not aliases.
pub type NodeId = usize;
pub const ROOT: NodeId = 0;

#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub index: u64,
    pub path: String,
    pub directory: bool,
    pub size: Option<u64>,
    pub packed: Option<u64>,
    /// Unix seconds (not FILETIME).
    pub modified: Option<i64>,
    pub method: Option<String>,
    pub encrypted: bool,
    pub crc: Option<u32>,
}

#[derive(Debug)]
pub struct Node {
    pub parent: NodeId,
    pub name: Arc<str>,
    pub directory: bool,
    pub entry: Option<Entry>,
    pub children: Vec<NodeId>,
    key: String,
}
impl Node {
    pub fn index(&self) -> Option<u64> {
        self.entry.as_ref().map(|e| e.index)
    }
    pub fn size(&self) -> Option<u64> {
        self.entry.as_ref().and_then(|e| e.size)
    }
    pub fn packed(&self) -> Option<u64> {
        self.entry.as_ref().and_then(|e| e.packed)
    }
    pub fn modified(&self) -> Option<i64> {
        self.entry.as_ref().and_then(|e| e.modified)
    }
    pub fn extension(&self) -> &str {
        self.key
            .rsplit_once('.')
            .filter(|(p, _)| !p.is_empty())
            .map(|(_, e)| e)
            .unwrap_or("")
    }
    pub fn protected(&self) -> bool {
        self.entry.as_ref().is_some_and(|e| e.encrypted)
    }
    fn new(parent: NodeId, name: &str, directory: bool) -> Self {
        Self {
            parent,
            name: name.into(),
            key: name.to_lowercase(),
            directory,
            entry: None,
            children: vec![],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Column {
    #[default]
    Name,
    Size,
    Packed,
    Modified,
    Type,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Order {
    pub column: Column,
    pub descending: bool,
}

#[derive(Debug)]
pub struct Catalog {
    nodes: Vec<Node>,
    indices: HashMap<u64, NodeId>,
    directories: HashMap<(NodeId, Arc<str>), NodeId>,
    files: Vec<NodeId>,
}

impl Catalog {
    pub fn new(entries: impl IntoIterator<Item = Entry>) -> Self {
        let mut this = Self {
            nodes: vec![Node::new(0, "", true)],
            indices: HashMap::new(),
            directories: HashMap::new(),
            files: vec![],
        };
        for entry in entries {
            let mut current = ROOT;
            let mut parts = entry
                .path
                .splitn(128, ['/', '\\'])
                .filter(|p| !p.is_empty() && *p != ".")
                .peekable();
            while let Some(name) = parts.next() {
                let is_dir = parts.peek().is_some() || entry.directory;
                // The hierarchy is only a display index. Never resolve ".."
                // or use these labels to construct paths on the host.
                current = this.insert(current, name, is_dir);
            }
            if current == ROOT {
                current = this.insert(ROOT, &format!("#{}", entry.index), entry.directory);
            } else if this.nodes[current].entry.is_some() {
                // Keep even a repeated explicit empty directory addressable.
                let parent = this.nodes[current].parent;
                let name = this.nodes[current].name.clone();
                current = this.push(parent, &name, true);
            }
            this.indices.insert(entry.index, current);
            this.nodes[current].entry = Some(entry);
        }
        let mut children: Vec<_> = this.directories.values().copied().collect();
        children.push(ROOT);
        for i in children {
            let mut rows = std::mem::take(&mut this.nodes[i].children);
            this.sort(&mut rows, Order::default());
            this.nodes[i].children = rows;
        }
        this
    }
    fn insert(&mut self, parent: NodeId, name: &str, is_dir: bool) -> NodeId {
        if is_dir {
            let key = (parent, Arc::from(name));
            if let Some(&i) = self.directories.get(&key) {
                return i;
            }
            let i = self.push(parent, name, true);
            self.directories.insert(key, i);
            i
        } else {
            let i = self.push(parent, name, false);
            self.files.push(i);
            i
        }
    }
    fn push(&mut self, parent: NodeId, name: &str, directory: bool) -> NodeId {
        let i = self.nodes.len();
        self.nodes.push(Node::new(parent, name, directory));
        self.nodes[parent].children.push(i);
        i
    }
    pub fn get(&self, id: NodeId) -> &Node {
        &self.nodes[id]
    }
    pub fn by_index(&self, index: u64) -> Option<NodeId> {
        self.indices.get(&index).copied()
    }
    pub fn directory(&self, path: &str) -> Option<NodeId> {
        path.split(['/', '\\'])
            .filter(|p| !p.is_empty() && *p != ".")
            .try_fold(ROOT, |parent, name| {
                self.directories.get(&(parent, Arc::from(name))).copied()
            })
    }
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.nodes.iter().filter_map(|node| node.entry.as_ref())
    }
    pub fn count(&self) -> usize {
        self.indices.len()
    }
    pub fn ancestors(&self, mut id: NodeId) -> Vec<NodeId> {
        let mut path = vec![];
        while id != ROOT {
            path.push(id);
            id = self.nodes[id].parent;
        }
        path.reverse();
        path
    }
    pub fn path(&self, id: NodeId) -> String {
        if let Some(e) = &self.nodes[id].entry {
            return e.path.clone();
        }
        self.ancestors(id)
            .into_iter()
            .map(|i| self.nodes[i].name.as_ref())
            .collect::<Vec<_>>()
            .join("/")
    }
    pub fn folder_tree(&self, expanded: &HashSet<NodeId>) -> Vec<(NodeId, usize)> {
        let mut visible = vec![];
        let mut pending = vec![(ROOT, 0)];
        while let Some((parent, depth)) = pending.pop() {
            visible.push((parent, depth));
            if parent == ROOT || expanded.contains(&parent) {
                let children = &self.get(parent).children;
                let n = children.partition_point(|&i| self.get(i).directory);
                pending.extend(children[..n].iter().rev().map(|&i| (i, depth + 1)));
            }
        }
        visible
    }
    /// Resolve explicit and implicit directories once, independent of order or
    /// overlapping selections. No name-based lookup is needed for duplicates.
    pub fn members(
        &self,
        selected: impl IntoIterator<Item = NodeId>,
        files_only: bool,
    ) -> Vec<u64> {
        let mut pending = selected.into_iter().collect::<Vec<_>>();
        let mut seen = HashSet::new();
        let mut result = vec![];
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let node = &self.nodes[id];
            if let Some(e) = &node.entry {
                if !files_only || !node.directory {
                    result.push(e.index);
                }
            }
            pending.extend_from_slice(&node.children);
        }
        result.sort_unstable();
        result
    }
    pub fn rows(&self, dir: NodeId, flat: bool, filter: &str, order: Order) -> Vec<NodeId> {
        let normalized = filter.trim().to_lowercase();
        let mut rows = if !normalized.is_empty() {
            let terms: Vec<_> = normalized.split_whitespace().map(Term::parse).collect();
            self.nodes
                .iter()
                .enumerate()
                .skip(1)
                .filter(|(_, n)| !flat || !n.directory)
                .filter_map(|(i, node)| {
                    terms
                        .iter()
                        .all(|term| term.matches(self, i, node))
                        .then_some(i)
                })
                .collect()
        } else if flat {
            self.files.clone()
        } else {
            let rows = self.nodes[dir].children.clone();
            if order == Order::default() {
                return rows;
            }
            rows
        };
        self.sort(&mut rows, order);
        rows
    }
    fn sort(&self, rows: &mut [NodeId], order: Order) {
        rows.sort_unstable_by(|&a, &b| {
            let left = &self.nodes[a];
            let right = &self.nodes[b];
            right.directory.cmp(&left.directory).then_with(|| {
                let primary = match order.column {
                    Column::Name => Ordering::Equal,
                    Column::Size => left.size().cmp(&right.size()),
                    Column::Packed => left.packed().cmp(&right.packed()),
                    Column::Modified => left.modified().cmp(&right.modified()),
                    Column::Type => left.extension().cmp(right.extension()),
                };
                let compared = primary
                    .then_with(|| natural(&left.key, &right.key))
                    .then_with(|| a.cmp(&b));
                if order.descending {
                    compared.reverse()
                } else {
                    compared
                }
            })
        })
    }
}

/// Order runs of digits by magnitude, without parsing attacker-sized integers.
fn natural(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    while let (Some(&first), Some(&second)) = (a.first(), b.first()) {
        if first.is_ascii_digit() && second.is_ascii_digit() {
            let la = a.iter().take_while(|v| v.is_ascii_digit()).count();
            let lb = b.iter().take_while(|v| v.is_ascii_digit()).count();
            let x = &a[..la];
            let y = &b[..lb];
            let x = &x[x.iter().take_while(|&&d| d == b'0').count()..];
            let y = &y[y.iter().take_while(|&&d| d == b'0').count()..];
            let ord = x
                .len()
                .cmp(&y.len())
                .then_with(|| x.cmp(y))
                .then_with(|| la.cmp(&lb));
            if ord != Ordering::Equal {
                return ord;
            }
            a = &a[la..];
            b = &b[lb..];
        } else if first != second {
            return first.cmp(&second);
        } else {
            a = &a[1..];
            b = &b[1..];
        }
    }
    a.len().cmp(&b.len())
}

enum Term<'a> {
    Path(&'a str),
    Name(&'a str),
    Ext(&'a str),
    Size(char, u64),
    Type(&'a str),
    Method(&'a str),
    Crc(&'a str),
    Encrypted(bool),
}
impl<'a> Term<'a> {
    fn parse(t: &'a str) -> Self {
        if let Some((key, v)) = t.split_once([':', '：']) {
            match key {
                "name" | "名称" => return Self::Name(v),
                "path" | "路径" => return Self::Path(v),
                "ext" | "扩展名" => return Self::Ext(v.trim_start_matches('.')),
                "type" | "类型" => return Self::Type(v),
                "method" | "算法" => return Self::Method(v),
                "crc" => return Self::Crc(v),
                "encrypted" | "加密" => {
                    return Self::Encrypted(!matches!(v, "0" | "false" | "否" | "no"))
                }
                "size" | "大小" => {
                    let op = v
                        .chars()
                        .next()
                        .filter(|c| matches!(c, '<' | '>'))
                        .unwrap_or('=');
                    let v = v.trim_start_matches(['<', '>', '=']);
                    let n = v.trim_end_matches(|c: char| c.is_ascii_alphabetic());
                    let factor = match &v[n.len()..] {
                        "k" | "kb" | "kib" => 1024,
                        "m" | "mb" | "mib" => 1024 * 1024,
                        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
                        _ => 1,
                    };
                    if let Ok(n) = n.parse::<u64>() {
                        return Self::Size(op, n.saturating_mul(factor));
                    }
                }
                _ => {}
            }
        }
        Self::Path(t)
    }
    fn matches(&self, c: &Catalog, mut i: NodeId, n: &Node) -> bool {
        match self {
            Self::Name(x) => n.key.contains(x),
            Self::Ext(x) => !n.directory && n.extension() == *x,
            Self::Type(x) => match *x {
                "folder" | "dir" | "目录" => n.directory,
                "file" | "文件" => !n.directory,
                _ => n.extension() == *x,
            },
            Self::Size(op, size) => n.size().is_some_and(|v| match op {
                '<' => v < *size,
                '>' => v > *size,
                _ => v == *size,
            }),
            Self::Encrypted(want) => n.protected() == *want,
            Self::Method(x) => n
                .entry
                .as_ref()
                .and_then(|e| e.method.as_ref())
                .is_some_and(|m| m.to_lowercase().contains(x)),
            Self::Crc(x) => n
                .entry
                .as_ref()
                .and_then(|e| e.crc)
                .is_some_and(|crc| format!("{crc:08x}").contains(x)),
            Self::Path(x) if x.contains('/') => {
                c.path(i).replace('\\', "/").to_lowercase().contains(x)
            }
            Self::Path(x) => {
                while i != ROOT {
                    let item = c.get(i);
                    if item.key.contains(x) {
                        return true;
                    }
                    i = item.parent;
                }
                false
            }
        }
    }
}
