use super::TickerStore;
use super::trades::{DISCONNECT_REPAIR_OVERLAP_MS, TradeRevision};
use exchange::{TickerInfo, Timeframe, Trade, UnixMs};
use std::collections::VecDeque;

const MAX_TRACKED_EDITS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TradeAnchor {
    pub time: UnixMs,
    pub offset_in_ms: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickSessionCursor {
    pub revision: TradeRevision,
    pub anchor: TradeAnchor,
    pub end: TradeAnchor,
    pub count: usize,
}

impl TickSessionCursor {
    pub fn last_time(&self) -> UnixMs {
        self.end.time
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickSessionChange {
    Unchanged,
    Acknowledge(TradeRevision),
    Appended {
        from: TradeAnchor,
        next: TickSessionCursor,
    },
    Rebuild,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct TradeEditSpan {
    generation: u64,
    from_time: UnixMs,
    to_time: UnixMs,
}

#[derive(Debug, Default)]
pub(super) struct TickerTradeEdits {
    edits: VecDeque<TradeEditSpan>,
    pub(super) earliest_tracked_generation: u64,
}

impl TickerTradeEdits {
    pub(super) fn record(&mut self, generation: u64, from_time: UnixMs, to_time: UnixMs) {
        if self.edits.len() == MAX_TRACKED_EDITS
            && let Some(popped) = self.edits.pop_front()
        {
            self.earliest_tracked_generation =
                self.earliest_tracked_generation.max(popped.generation);
        }
        self.edits.push_back(TradeEditSpan {
            generation,
            from_time,
            to_time,
        });
    }
}

impl TickerStore {
    /// Historical edits and ordinary tail appends can arrive between the same two
    /// pane refreshes. Keep the tail separate to avoid scanning the gap between them.
    pub(crate) fn footprint_repairs(
        &self,
        ticker: TickerInfo,
        previous: TradeRevision,
    ) -> Option<Vec<(UnixMs, UnixMs)>> {
        let history = &self.entries.get(&ticker)?.trades.history;
        let journal = &history.tick_edits;
        if previous.generation < journal.earliest_tracked_generation {
            return None;
        }
        let mut spans: Vec<_> = journal
            .edits
            .iter()
            .filter(|edit| edit.generation > previous.generation)
            .map(|edit| (edit.from_time, edit.to_time))
            .collect();
        if spans.is_empty() {
            return None;
        }
        let current = self.trade_revision(ticker);
        if previous.tail != current.tail {
            let start = previous.last_time?;
            let end = current.last_time?.saturating_add(1);
            if start < end {
                spans.push((start, end));
            }
        }
        Some(spans)
    }

    pub fn initial_tick_anchor(&self, ticker: TickerInfo) -> Option<TradeAnchor> {
        let minutes = &self.entries.get(&ticker)?.trades.history.minutes;
        let (&latest_min, latest_block) = minutes.iter().rev().find(|(_, b)| !b.rows.is_empty())?;
        let latest_time = latest_block.rows.last()?.time;
        let live = self.active_live_span(ticker);

        let end = latest_time.saturating_add(1);
        let mut start = latest_block.covered_segment_start(live, end);
        if start == end {
            // Disconnect repair retracts coverage but keeps the executions available for a warm start.
            let floor = end.saturating_sub(DISCONNECT_REPAIR_OVERLAP_MS);
            start = minutes
                .range(floor.floor_to(Timeframe::M1)..=latest_min)
                .flat_map(|(_, block)| block.attempted.iter().chain(&block.live_observed))
                .map(|&(_, stop)| stop)
                .filter(|&stop| stop <= latest_time)
                .fold(floor, UnixMs::max);
        } else {
            let mut minute = latest_min;
            while start <= minute && minute != UnixMs::ZERO {
                let previous = minute.saturating_sub(60_000);
                let Some(block) = minutes.get(&previous) else {
                    break;
                };
                let earlier = block.covered_segment_start(live, minute);
                if earlier >= minute {
                    break;
                }
                start = earlier;
                minute = previous;
            }
            start = start.max(minute);
        }

        let anchor_time = minutes
            .range(start.floor_to(Timeframe::M1)..)
            .find_map(|(_, block)| {
                let idx = block.rows.partition_point(|r| r.time < start);
                block.rows.get(idx).map(|r| r.time)
            })
            .unwrap_or(latest_time);

        Some(TradeAnchor {
            time: anchor_time,
            offset_in_ms: 0,
        })
    }

    pub(crate) fn contains_tick_anchor(&self, ticker: TickerInfo, anchor: TradeAnchor) -> bool {
        self.entries
            .get(&ticker)
            .map(|entry| &entry.trades.history.minutes)
            .and_then(|minutes| minutes.get(&anchor.time.floor_to(Timeframe::M1)))
            .is_some_and(|block| {
                let start = block.rows.partition_point(|r| r.time < anchor.time);
                block.rows[start..]
                    .get(anchor.offset_in_ms)
                    .is_some_and(|r| r.time == anchor.time)
            })
    }

    pub(crate) fn tick_cursor_with_count(
        &self,
        ticker: TickerInfo,
        anchor: TradeAnchor,
        count: usize,
    ) -> Option<TickSessionCursor> {
        let revision = self.trade_revision(ticker);
        let time = revision.last_time?;
        let (minute, len) = revision.tail?;
        let rows = &self
            .entries
            .get(&ticker)?
            .trades
            .history
            .minutes
            .get(&minute)?
            .rows;
        let offset_in_ms = len - rows.partition_point(|row| row.time < time);
        Some(TickSessionCursor {
            revision,
            anchor,
            end: TradeAnchor { time, offset_in_ms },
            count,
        })
    }

    pub fn tick_session_change(
        &self,
        ticker: TickerInfo,
        cursor: Option<TickSessionCursor>,
    ) -> TickSessionChange {
        let Some(cursor) = cursor else {
            return if self.trade_revision(ticker).tail.is_some() {
                TickSessionChange::Rebuild
            } else {
                TickSessionChange::Unchanged
            };
        };

        let current_rev = self.trade_revision(ticker);
        if cursor.revision == current_rev {
            return TickSessionChange::Unchanged;
        }

        if cursor.revision.generation != current_rev.generation
            && self.entries.get(&ticker).is_none_or(|entry| {
                let edits = &entry.trades.history.tick_edits;
                current_rev.tail.is_none()
                    || cursor.revision.generation < edits.earliest_tracked_generation
                    || edits.edits.iter().any(|edit| {
                        edit.generation > cursor.revision.generation
                            && edit.to_time > cursor.anchor.time
                    })
            })
        {
            return TickSessionChange::Rebuild;
        }

        let mut count = cursor.count;
        self.for_each_trade_slice_from(ticker, cursor.end, |slice| count += slice.len());
        if count == cursor.count {
            return TickSessionChange::Acknowledge(current_rev);
        }
        match self.tick_cursor_with_count(ticker, cursor.anchor, count) {
            Some(next) => TickSessionChange::Appended {
                from: cursor.end,
                next,
            },
            None => TickSessionChange::Rebuild,
        }
    }

    pub fn for_each_trade_slice_from(
        &self,
        ticker: TickerInfo,
        from: TradeAnchor,
        mut f: impl FnMut(&[Trade]),
    ) {
        let Some(minutes) = self
            .entries
            .get(&ticker)
            .map(|entry| &entry.trades.history.minutes)
        else {
            return;
        };
        let start_min = from.time.floor_to(Timeframe::M1);
        for (&minute, block) in minutes.range(start_min..) {
            if block.rows.is_empty() {
                continue;
            }
            let slice = if minute == start_min {
                let start = block.rows.partition_point(|r| r.time < from.time) + from.offset_in_ms;
                if start >= block.rows.len() {
                    continue;
                }
                &block.rows[start..]
            } else {
                &block.rows
            };
            f(slice);
        }
    }
}
