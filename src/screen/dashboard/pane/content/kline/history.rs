use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

const HISTORY_LIMIT: usize = 100;

pub(super) fn next_edit_seq() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy)]
pub(super) enum Direction {
    Undo,
    Redo,
}

impl Direction {
    pub(super) fn next(self, local: Option<u64>, shared: Option<u64>) -> Option<u64> {
        let sequences = local.into_iter().chain(shared);
        match self {
            Self::Undo => sequences.max(),
            Self::Redo => sequences.min(),
        }
    }
}

pub(super) struct History<T> {
    undo: VecDeque<(u64, T)>,
    redo: Vec<(u64, T)>,
}

impl<T> Default for History<T> {
    fn default() -> Self {
        Self {
            undo: VecDeque::new(),
            redo: Vec::new(),
        }
    }
}

impl<T> History<T> {
    pub(super) fn record(&mut self, seq: u64, before: T) {
        self.clear_redo();
        if self.undo.len() == HISTORY_LIMIT {
            self.undo.pop_front();
        }
        self.undo.push_back((seq, before));
    }

    pub(super) fn clear_redo(&mut self) {
        self.redo.clear();
    }

    pub(super) fn sequence(&self, direction: Direction) -> Option<u64> {
        match direction {
            Direction::Undo => self.undo.back(),
            Direction::Redo => self.redo.last(),
        }
        .map(|(seq, _)| *seq)
    }

    pub(super) fn step(&mut self, direction: Direction, current: &mut T) {
        match direction {
            Direction::Undo => {
                if let Some((seq, before)) = self.undo.pop_back() {
                    self.redo.push((seq, std::mem::replace(current, before)));
                }
            }
            Direction::Redo => {
                if let Some((seq, after)) = self.redo.pop() {
                    self.undo
                        .push_back((seq, std::mem::replace(current, after)));
                }
            }
        }
    }
}
