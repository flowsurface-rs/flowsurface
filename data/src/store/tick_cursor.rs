use super::trades::{DISCONNECT_REPAIR_OVERLAP_MS, TradeRevision};
use super::{TickerStore, TradeAnchor, TradeChange};
use exchange::{TickerInfo, Timeframe, UnixMs};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TickSessionCursor {
    pub revision: TradeRevision,
    pub anchor: TradeAnchor,
    pub count: usize,
}

impl TickerStore {
    pub(crate) fn initial_tick_anchor(&self, ticker: TickerInfo) -> Option<TradeAnchor> {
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

    pub(crate) fn tick_session_change(
        &self,
        ticker: TickerInfo,
        cursor: &mut Option<TickSessionCursor>,
    ) -> TradeChange {
        let current = self.trade_revision(ticker);
        let Some(cursor) = cursor else {
            return if current.tail.is_some() {
                TradeChange::Rebuild
            } else {
                TradeChange::Unchanged
            };
        };

        let mut previous = cursor.revision;
        if !previous.is_same_generation(current) {
            let Some(history) = self.entries.get(&ticker).map(|entry| &entry.trades.history) else {
                return TradeChange::Rebuild;
            };
            let start = cursor.anchor.time.floor_to(Timeframe::M1);
            if current.tail.is_none()
                || previous.generation < history.initial_generation
                || history
                    .minutes
                    .range(start..)
                    .any(|(_, block)| block.last_edit_generation > previous.generation)
            {
                return TradeChange::Rebuild;
            }
            // Only minutes before the session changed. Its tail still names the same executions.
            previous.generation = current.generation;
        }
        cursor.revision = current;
        TradeChange::between(Some(previous), Some(current))
    }
}
