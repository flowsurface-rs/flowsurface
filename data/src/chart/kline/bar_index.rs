use std::cmp::Ordering;
use std::sync::Arc;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum BarChange {
    #[default]
    Unchanged,
    Open,
    Appended(usize),
    Corrected,
    Remapped(BarIndexMap),
    Reset,
}

impl BarChange {
    pub fn historical(&self) -> bool {
        matches!(self, Self::Corrected | Self::Remapped(_) | Self::Reset)
    }

    /// Reconcile changed history using strictly increasing, stable bar identities.
    /// Identical keys mean the bars kept their positions but their values may differ.
    pub(crate) fn from_ordered_keys<K: Ord>(
        previous: impl Iterator<Item = K>,
        current: impl Iterator<Item = K>,
    ) -> Self {
        let mut old = previous.enumerate().peekable();
        let mut new = current.enumerate().peekable();
        let mut runs: Vec<BarRun> = Vec::new();
        let mut changed = false;
        while let (Some((i, a)), Some((j, b))) = (old.peek(), new.peek()) {
            match a.cmp(b) {
                Ordering::Less => {
                    changed = true;
                    old.next();
                }
                Ordering::Greater => {
                    changed = true;
                    new.next();
                }
                Ordering::Equal => {
                    if let Some(run) = runs.last_mut()
                        && run.previous + run.len == *i
                        && run.current + run.len == *j
                    {
                        run.len += 1;
                    } else {
                        runs.push(BarRun {
                            previous: *i,
                            current: *j,
                            len: 1,
                        });
                    }
                    old.next();
                    new.next();
                }
            }
        }
        if runs.is_empty() {
            Self::Reset
        } else if !changed && old.peek().is_none() && new.peek().is_none() {
            Self::Corrected
        } else {
            Self::Remapped(BarIndexMap(runs.into()))
        }
    }
}

/// Matching runs are ordered and disjoint in both snapshots. Gaps have no counterpart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarIndexMap(Arc<[BarRun]>);

#[derive(Debug, PartialEq, Eq)]
struct BarRun {
    previous: usize,
    current: usize,
    len: usize,
}

impl BarIndexMap {
    pub(super) fn current_index(&self, index: usize) -> Option<usize> {
        let n = self.0.partition_point(|run| run.previous <= index);
        let run = self.0[..n].last()?;
        let offset = index - run.previous;
        (offset < run.len).then(|| run.current + offset)
    }

    pub(super) fn previous_index(&self, index: usize) -> Option<usize> {
        let n = self.0.partition_point(|run| run.current <= index);
        let run = self.0[..n].last()?;
        let offset = index - run.current;
        (offset < run.len).then(|| run.previous + offset)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Intersect runs in the intermediate snapshot if another update arrives during a rebuild.
    pub(super) fn then(&self, next: &Self) -> Self {
        let mut runs = Vec::new();
        let mut left = self.0.iter().peekable();
        let mut right = next.0.iter().peekable();
        while let (Some(a), Some(b)) = (left.peek(), right.peek()) {
            let start = a.current.max(b.previous);
            let end = (a.current + a.len).min(b.previous + b.len);
            if start < end {
                runs.push(BarRun {
                    previous: a.previous + (start - a.current),
                    current: b.current + (start - b.previous),
                    len: end - start,
                });
            }
            if a.current + a.len == end {
                left.next();
            }
            if b.previous + b.len == end {
                right.next();
            }
        }
        Self(runs.into())
    }

    pub(super) fn remap_values<T: Default + Copy>(&self, previous: &[T]) -> Vec<T> {
        let capacity = self.0.last().map_or(0, |run| run.current + run.len);
        let mut values = Vec::with_capacity(capacity);
        for run in self.0.iter() {
            if run.previous >= previous.len() {
                break;
            }
            values.resize(run.current, T::default());
            let end = (run.previous + run.len).min(previous.len());
            values.extend_from_slice(&previous[run.previous..end]);
        }
        values
    }
}
