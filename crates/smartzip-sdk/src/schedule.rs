//! Breadth-first scheduling within an authorized selection. A batch is one
//! producer's output, never a directory rescan. Keep its context (volume
//! resolver or source receipt) alive until the last sibling has run.
use std::collections::VecDeque;

pub struct Schedule<T, C> {
    pending: VecDeque<Batch<T, C>>,
    limit: usize,
}

pub struct Batch<T, C> {
    pub siblings: Vec<T>,
    pub context: C,
    pub depth: usize,
    pub leaf_only: bool,
}

impl<T, C> Schedule<T, C> {
    /// Explicit roots retain selection order. Depth zero opens only roots.
    pub fn new(roots: Vec<T>, context: C, limit: Option<usize>) -> Self {
        Self {
            pending: VecDeque::from([Batch {
                siblings: roots,
                context,
                depth: 0,
                leaf_only: false,
            }]),
            limit: limit.unwrap_or(usize::MAX),
        }
    }

    pub fn pop(&mut self) -> Option<Batch<T, C>> {
        self.pending.pop_front()
    }

    pub fn can_descend(&self, depth: usize) -> bool {
        depth < self.limit
    }

    /// Preserve producer order (manifest index, first occurrence of each group). Never sort
    /// on stage paths or reorder volumes. Beyond the boundary only leaf delivery is allowed.
    pub fn children(&mut self, depth: usize, siblings: Vec<T>, context: C) {
        if !siblings.is_empty() {
            self.pending.push_back(Batch {
                siblings,
                context,
                depth: depth + 1,
                leaf_only: !self.can_descend(depth),
            });
        }
    }
}
