mod live;

use super::TickerStore;
use exchange::{TickerInfo, Timeframe, Trade, UnixMs};
use live::LiveTradeBuffer;
pub use live::{TickSessionCursor, TradeRetention};
use rustc_hash::FxHashSet;
use std::collections::BTreeMap;
use std::sync::Arc;

const DISCONNECT_REPAIR_OVERLAP_MS: u64 = 2_000;

/// Position between executions, stable across edits to earlier milliseconds.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TradeAnchor {
    pub time: UnixMs,
    pub offset_in_ms: usize,
}

/// Identity of the retained rows for one ticker.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TradeRevision {
    pub(super) generation: u64,
    pub(super) tail: Option<TradeAnchor>,
}

impl TradeRevision {
    pub fn tail(self) -> Option<TradeAnchor> {
        self.tail
    }

    pub fn is_same_generation(self, other: Self) -> bool {
        self.generation == other.generation
    }
}

pub(crate) enum TradeChange {
    Unchanged,
    Appended(TradeAnchor),
    Rebuild,
}

impl TradeChange {
    pub(crate) fn between(previous: Option<TradeRevision>, current: Option<TradeRevision>) -> Self {
        match (previous, current) {
            (old, new) if old == new => Self::Unchanged,
            (Some(old), Some(new)) if old.is_same_generation(new) => {
                Self::Appended(old.tail.unwrap_or_default())
            }
            _ => Self::Rebuild,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct TradeMinute {
    last_live_seq: u64,
    pub(super) last_edit_generation: u64,
    pub(super) rows: Vec<Trade>,
    pub(super) attempted: Vec<(UnixMs, UnixMs)>,
    pub(super) live_observed: Vec<(UnixMs, UnixMs)>,
}

impl TradeMinute {
    fn tail(&self) -> Option<TradeAnchor> {
        let time = self.rows.last()?.time;
        let offset_in_ms = self.rows.len() - self.rows.partition_point(|row| row.time < time);
        Some(TradeAnchor { time, offset_in_ms })
    }

    fn byte_size(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.rows.capacity() * std::mem::size_of::<Trade>()
            + self.attempted.capacity() * std::mem::size_of::<(UnixMs, UnixMs)>()
            + self.live_observed.capacity() * std::mem::size_of::<(UnixMs, UnixMs)>()
    }
}

#[derive(Debug, Default, Clone, Copy)]
enum LiveTradeSession {
    #[default]
    Inactive,
    AwaitingFirstTrade {
        since: UnixMs,
    },
    Streaming {
        first: UnixMs,
        last: UnixMs,
    },
}

#[derive(Debug, Default)]
pub(super) struct StoredTrades {
    pub(super) live: LiveTradeBuffer,
    pub(super) history: TradeHistory,
}

impl StoredTrades {
    pub(super) fn approx_bytes(&self) -> usize {
        self.live.bytes()
            + self
                .history
                .minutes
                .values()
                .map(TradeMinute::byte_size)
                .sum::<usize>()
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LiveTradeCursor(u64);

#[derive(Debug, Default)]
pub(super) struct TradeHistory {
    pub(super) minutes: BTreeMap<UnixMs, TradeMinute>,
    session: LiveTradeSession,
    revision: TradeRevision,
    pub(super) initial_generation: u64,
}

impl TradeHistory {
    fn from_live(live: &LiveTradeBuffer, generation: u64) -> Self {
        let mut history = Self {
            initial_generation: generation,
            ..Self::default()
        };

        // Retained executions don't establish continuous coverage across reconnects.
        for (seq, rows) in live.replay_batches() {
            for group in rows
                .chunk_by(|a, b| a.time.floor_to(Timeframe::M1) == b.time.floor_to(Timeframe::M1))
            {
                let minute = group[0].time.floor_to(Timeframe::M1);
                let block = history.minutes.entry(minute).or_default();
                block.rows.extend_from_slice(group);
                block.last_live_seq = seq;
            }
        }
        for block in history.minutes.values_mut() {
            block.rows.sort_by_key(|row| row.time);
        }
        history.reset_revision(generation);
        history
    }

    fn is_active(&self) -> bool {
        self.initial_generation != 0
    }

    fn reset_revision(&mut self, generation: u64) {
        self.revision = TradeRevision {
            generation,
            tail: self.minutes.values().rev().find_map(TradeMinute::tail),
        };
    }

    fn confirmed(&self, time: UnixMs) -> bool {
        let spans = self.attempted_spans(time.floor_to(Timeframe::M1));
        spans
            .get(spans.partition_point(|&(_, end)| end <= time))
            .is_some_and(|&(start, _)| start <= time)
    }

    fn attempted_spans(&self, minute: UnixMs) -> &[(UnixMs, UnixMs)] {
        self.minutes
            .get(&minute)
            .map_or(&[][..], |block| block.attempted.as_slice())
    }

    fn unconfirmed_spans(&self, minute: UnixMs, from: UnixMs, to: UnixMs) -> Vec<(UnixMs, UnixMs)> {
        let mut cursor = from;
        let mut spans = Vec::new();
        for &(att_start, att_end) in self.attempted_spans(minute) {
            if att_end <= cursor {
                continue;
            }
            if att_start >= to {
                break;
            }
            if cursor < att_start {
                spans.push((cursor, att_start));
            }
            cursor = cursor.max(att_end);
        }
        if cursor < to {
            spans.push((cursor, to));
        }
        spans
    }

    fn append_trades(&mut self, generation: u64, trades: impl IntoIterator<Item = Trade>) {
        let mut revision = self.revision;
        let mut reset = false;
        let mut batch_bounds: Option<(UnixMs, UnixMs)> = None;

        for trade in trades {
            batch_bounds = Some(match batch_bounds {
                Some((min_t, max_t)) => (min_t.min(trade.time), max_t.max(trade.time)),
                None => (trade.time, trade.time),
            });

            if self.confirmed(trade.time) {
                continue;
            }
            let minute = trade.time.floor_to(Timeframe::M1);
            let out_of_order = revision.tail.is_some_and(|last| trade.time < last.time);
            let block = self.minutes.entry(minute).or_default();
            block.last_live_seq = generation;
            if out_of_order {
                let pos = block.rows.partition_point(|row| row.time <= trade.time);
                block.rows.insert(pos, trade);
                block.last_edit_generation = generation;
                reset = true;
            } else {
                block.rows.push(trade);
                let offset_in_ms = revision
                    .tail
                    .filter(|last| last.time == trade.time)
                    .map_or(1, |last| last.offset_in_ms + 1);
                revision.tail = Some(TradeAnchor {
                    time: trade.time,
                    offset_in_ms,
                });
            }
        }

        if let Some((batch_min, batch_max)) = batch_bounds {
            self.advance_live_coverage(batch_min, batch_max);
        }

        if reset {
            self.reset_revision(generation);
        } else {
            self.revision = revision;
        }
    }

    fn advance_live_coverage(&mut self, batch_min: UnixMs, batch_max: UnixMs) {
        const MAX_LIVE_GAP_MS: u64 = 60 * 60 * 1_000;

        if let LiveTradeSession::Streaming { last, .. } = self.session {
            if batch_max <= last {
                return;
            }
            if batch_max.saturating_diff(last) > MAX_LIVE_GAP_MS {
                self.break_live_coverage();
            }
        }

        // Keep the executions, but leave long gaps within a batch open for backfill.
        let start = if batch_max.saturating_diff(batch_min) > MAX_LIVE_GAP_MS {
            batch_max
        } else {
            batch_min
        };
        let (first, previous) = match self.session {
            LiveTradeSession::Streaming { first, last } => (first, last),
            _ => (start, start),
        };
        self.session = LiveTradeSession::Streaming {
            first,
            last: batch_max,
        };
        // The stream may have joined partway through its first millisecond.
        let mut cursor = previous.max(first.saturating_add(1));
        let to = batch_max.saturating_add(1);
        while cursor < to {
            let minute = cursor.floor_to(Timeframe::M1);
            let end = minute.saturating_add(60_000).min(to);

            let block = self.minutes.entry(minute).or_default();
            merge_span(&mut block.live_observed, cursor, end);
            cursor = end;
        }
    }

    fn break_live_coverage(&mut self) {
        let LiveTradeSession::Streaming { last, .. } = std::mem::take(&mut self.session) else {
            return;
        };
        let trim_to = last.saturating_add(1);
        let trim_from = trim_to.saturating_sub(DISCONNECT_REPAIR_OVERLAP_MS);

        let mut cursor = trim_from;
        while cursor < trim_to {
            let minute = cursor.floor_to(Timeframe::M1);
            let end = minute.saturating_add(60_000).min(trim_to);
            if let Some(block) = self.minutes.get_mut(&minute) {
                subtract_span(&mut block.live_observed, cursor, end);
            }
            cursor = end;
        }
    }

    fn insert_history(&mut self, generation: u64, from: UnixMs, to: UnixMs, mut rows: Vec<Trade>) {
        rows.retain(|row| (from..to).contains(&row.time));
        if !rows.is_sorted_by_key(|row| row.time) {
            rows.sort_by_key(|row| row.time);
        }

        let mut revision = self.revision;
        let mut reset = false;
        let mut cursor = from;
        let mut inc_idx = 0;

        while cursor < to {
            let minute = cursor.floor_to(Timeframe::M1);
            let end = minute.saturating_add(60_000).min(to);
            while inc_idx < rows.len() && rows[inc_idx].time < cursor {
                inc_idx += 1;
            }
            let minute_inc_start = inc_idx;
            while inc_idx < rows.len() && rows[inc_idx].time < end {
                inc_idx += 1;
            }
            let minute_rows = &rows[minute_inc_start..inc_idx];

            for (sub_from, sub_to) in self.unconfirmed_spans(minute, cursor, end) {
                let inc_lo = minute_rows.partition_point(|row| row.time < sub_from);
                let inc_hi = minute_rows.partition_point(|row| row.time < sub_to);
                let incoming_slice = &minute_rows[inc_lo..inc_hi];

                let rows = self
                    .minutes
                    .get(&minute)
                    .map_or(&[][..], |block| block.rows.as_slice());
                let lo = rows.partition_point(|row| row.time < sub_from);
                let hi = rows.partition_point(|row| row.time < sub_to);
                let same = hi - lo == incoming_slice.len()
                    && rows[lo..hi].iter().zip(incoming_slice).all(|(a, b)| {
                        a.time == b.time
                            && a.price == b.price
                            && a.qty == b.qty
                            && a.is_sell == b.is_sell
                    });
                if same {
                    continue;
                }

                let pure_tail_append = !reset
                    && lo == rows.len()
                    && revision.tail.is_none_or(|tail| tail.time < sub_from);

                let block = self.minutes.entry(minute).or_default();
                block.rows.splice(lo..hi, incoming_slice.iter().copied());
                if pure_tail_append {
                    revision.tail = block.tail();
                } else {
                    reset = true;
                    block.last_edit_generation = generation;
                }
            }

            let block = self.minutes.entry(minute).or_default();
            merge_span(&mut block.attempted, cursor, end);
            cursor = end;
        }

        if reset {
            self.reset_revision(generation);
        } else {
            self.revision = revision;
        }
    }
}

fn covered_spans(block: Option<&TradeMinute>) -> impl Iterator<Item = (UnixMs, UnixMs)> + '_ {
    block
        .into_iter()
        .flat_map(|b| b.attempted.iter().chain(&b.live_observed).copied())
}

fn merge_span(spans: &mut Vec<(UnixMs, UnixMs)>, from: UnixMs, to: UnixMs) {
    if from >= to
        || spans
            .iter()
            .any(|&(start, stop)| start <= from && stop >= to)
    {
        return;
    }
    let left = spans.partition_point(|&(_, stop)| stop < from);
    let right = spans.partition_point(|&(start, _)| start <= to);
    let range = if left < right {
        (from.min(spans[left].0), to.max(spans[right - 1].1))
    } else {
        (from, to)
    };
    spans.splice(left..right, [range]);
}

fn subtract_span(spans: &mut Vec<(UnixMs, UnixMs)>, from: UnixMs, to: UnixMs) {
    if from >= to || spans.is_empty() {
        return;
    }
    let left = spans.partition_point(|&(_, stop)| stop <= from);
    let right = spans.partition_point(|&(start, _)| start < to);
    if left >= right {
        return;
    }
    let mut replacement = Vec::new();
    if spans[left].0 < from {
        replacement.push((spans[left].0, from));
    }
    if spans[right - 1].1 > to {
        replacement.push((to, spans[right - 1].1));
    }
    spans.splice(left..right, replacement);
}

impl TickerStore {
    pub fn set_historical_trade_tickers(&mut self, mut tickers: FxHashSet<TickerInfo>) {
        for (ticker, entry) in &mut self.entries {
            if entry.trades.history.is_active() && !tickers.remove(ticker) {
                entry.trades.history = TradeHistory::default();
            }
        }
        for ticker in tickers {
            let (entry, generation) = self.entry_mut(ticker);
            entry.trades.history = TradeHistory::from_live(&entry.trades.live, generation);
        }
    }

    pub fn live_trade_snapshot(
        &self,
        ticker: TickerInfo,
        cutoff: UnixMs,
    ) -> (LiveTradeCursor, Vec<Arc<[Trade]>>) {
        let Some(entry) = self.entries.get(&ticker) else {
            return Default::default();
        };
        entry.trades.live.snapshot(cutoff)
    }

    pub fn live_trades_evicted(&self, ticker: TickerInfo, cursor: LiveTradeCursor) -> bool {
        self.entries
            .get(&ticker)
            .is_some_and(|entry| entry.trades.live.evicted(cursor.0))
    }

    /// Marks all returned batches as read. New or lagging readers start at the oldest retained batch.
    pub fn live_trades<'a>(
        &'a self,
        ticker: TickerInfo,
        cursor: &mut LiveTradeCursor,
    ) -> impl Iterator<Item = (u64, &'a [Trade])> + use<'a> {
        self.entries
            .get(&ticker)
            .map(|entry| {
                let prev = cursor.0;
                cursor.0 = cursor.0.max(entry.trades.live.tail());
                entry.trades.live.batches_after(prev)
            })
            .into_iter()
            .flatten()
    }

    pub(super) fn begin_live_trade_session(&mut self, ticker: TickerInfo, now: UnixMs) {
        if let Some(entry) = self.entries.get_mut(&ticker)
            && entry.trades.history.is_active()
        {
            entry.trades.history.break_live_coverage();
            entry.trades.history.session = LiveTradeSession::AwaitingFirstTrade { since: now };
        }
    }

    pub(super) fn break_live_trade_coverage(&mut self, ticker: TickerInfo) {
        if let Some(entry) = self.entries.get_mut(&ticker) {
            entry.trades.history.break_live_coverage();
        }
    }

    pub(crate) fn changed_trade_minutes_since(
        &self,
        ticker: TickerInfo,
        previous: TradeRevision,
    ) -> Option<impl Iterator<Item = UnixMs> + '_> {
        let history = &self.entries.get(&ticker)?.trades.history;
        let tail = previous.tail?.time.floor_to(Timeframe::M1);
        if !history.is_active() || previous.generation < history.initial_generation {
            return None;
        }
        // The same refresh can observe both a backfill and new live executions.
        let appended = previous.tail != history.revision.tail;
        Some(history.minutes.iter().filter_map(move |(&minute, block)| {
            (block.last_edit_generation > previous.generation || (appended && minute >= tail))
                .then_some(minute)
        }))
    }

    pub fn trade_slices_from(
        &self,
        ticker: TickerInfo,
        from: TradeAnchor,
    ) -> impl Iterator<Item = &[Trade]> {
        let first = from.time.floor_to(Timeframe::M1);
        self.entries
            .get(&ticker)
            .into_iter()
            .flat_map(move |entry| entry.trades.history.minutes.range(first..))
            .filter_map(move |(&minute, block)| {
                let start = if minute == first {
                    block.rows.partition_point(|row| row.time < from.time) + from.offset_in_ms
                } else {
                    0
                };
                block.rows.get(start..).filter(|rows| !rows.is_empty())
            })
    }

    pub fn chart_trade_slices(
        &self,
        ticker: TickerInfo,
        from: TradeAnchor,
        bounds: Option<(UnixMs, UnixMs)>,
    ) -> impl Iterator<Item = &[Trade]> {
        let (start, end) = bounds.unwrap_or_default();
        let anchor = from.max(TradeAnchor {
            time: start,
            offset_in_ms: 0,
        });
        self.trade_slices_from(ticker, anchor)
            .take_while(move |rows| rows[0].time < end)
            .map(move |rows| &rows[..rows.partition_point(|row| row.time < end)])
    }

    pub fn trade_revision(&self, ticker: TickerInfo) -> TradeRevision {
        self.entries
            .get(&ticker)
            .map(|e| e.trades.history.revision)
            .unwrap_or_default()
    }

    pub fn has_live_trade_coverage(&self, ticker: TickerInfo) -> bool {
        self.active_live_span(ticker).is_some()
    }

    pub(super) fn active_live_span(&self, ticker: TickerInfo) -> Option<(UnixMs, UnixMs)> {
        match self.entries.get(&ticker)?.trades.history.session {
            LiveTradeSession::Streaming { first, last } => Some((first, last)),
            _ => None,
        }
    }

    pub fn first_fetchable_trade_gap(
        &self,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
    ) -> Option<(UnixMs, UnixMs)> {
        let Some(entry) = self.entries.get(&ticker) else {
            return (from < to).then_some((from, to));
        };
        // Local connection time only defers backfill while quiet. It cannot prove
        // coverage. The first trade or disconnect makes the join gap fetchable again.
        let to = match entry.trades.history.session {
            LiveTradeSession::AwaitingFirstTrade { since } => to.min(since),
            LiveTradeSession::Streaming { last, .. } => to.min(last),
            LiveTradeSession::Inactive => to,
        };

        let mut cursor = from;
        let mut missing = None;
        while cursor < to {
            let minute = cursor.floor_to(Timeframe::M1);
            let end = minute.saturating_add(60_000).min(to);

            let (stop, covered) = {
                let block = entry.trades.history.minutes.get(&minute);
                let mut next_uncovered_stop = end;
                let mut covered_stop = None;
                for (start, stop) in covered_spans(block) {
                    if stop <= cursor {
                        continue;
                    }
                    if start <= cursor {
                        covered_stop = Some(covered_stop.map_or(stop, |c: UnixMs| c.max(stop)));
                    } else {
                        next_uncovered_stop = next_uncovered_stop.min(start);
                    }
                }
                match covered_stop {
                    Some(stop) => (stop.min(end), true),
                    None => (next_uncovered_stop.min(end), false),
                }
            };
            if covered {
                if let Some(start) = missing.take()
                    && start < cursor
                {
                    return Some((start, cursor));
                }
            } else {
                missing.get_or_insert(cursor);
            }
            cursor = stop;
        }
        missing.map(|start| (start, to))
    }

    pub(crate) fn trades_in_range(
        &self,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
    ) -> impl Iterator<Item = &Trade> {
        self.entries
            .get(&ticker)
            .map(|entry| &entry.trades.history.minutes)
            .filter(|_| from < to)
            .into_iter()
            .flat_map(move |history| history.range(from.floor_to(Timeframe::M1)..to))
            .flat_map(move |(_, block)| {
                let lo = block.rows.partition_point(|row| row.time < from);
                let hi = block.rows.partition_point(|row| row.time < to);
                &block.rows[lo..hi]
            })
    }

    pub fn live_trade_cursor(&self) -> LiveTradeCursor {
        LiveTradeCursor(self.seq)
    }

    pub fn insert_trade_history(
        &mut self,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
        rows: Vec<Trade>,
        dispatched: LiveTradeCursor,
    ) {
        let Some(entry) = self
            .entries
            .get(&ticker)
            .filter(|entry| entry.trades.history.is_active())
        else {
            return;
        };
        // A page cannot confirm executions that arrived after dispatch. Leave
        // the conflicting suffix fetchable, including the whole first affected ms.
        let mut to = self
            .active_live_span(ticker)
            .map_or(to, |(_, last)| to.min(last));
        if from >= to {
            return;
        }
        if let Some((&minute, _)) = entry
            .trades
            .history
            .minutes
            .range(from.floor_to(Timeframe::M1)..to)
            .find(|(_, block)| block.last_live_seq > dispatched.0)
        {
            let live = &entry.trades.live;
            if live.evicted(dispatched.0) {
                // The bounded buffer no longer proves which timestamps raced.
                to = to.min(minute);
            }
            for (_, batch) in live.batches_after(dispatched.0) {
                for row in batch {
                    if row.time >= from {
                        to = to.min(row.time);
                    }
                }
            }
        }
        if from < to {
            let (entry, generation) = self.entry_mut(ticker);
            entry
                .trades
                .history
                .insert_history(generation, from, to, rows);
        }
    }

    pub fn push_trades(&mut self, ticker: TickerInfo, batch: Box<[Trade]>) {
        const MAX_LIVE_SKEW_MS: u64 = 24 * 60 * 60 * 1_000;

        let now = UnixMs::now().as_u64();
        let mut batch = batch.into_vec();
        batch.retain(|trade| trade.time.as_u64().abs_diff(now) <= MAX_LIVE_SKEW_MS);
        if batch.is_empty() {
            return;
        }

        let pinned = self.pinned.contains(&ticker);
        let (entry, seq) = self.entry_mut(ticker);
        let trades = &mut entry.trades;
        if trades.history.is_active() {
            trades.history.append_trades(seq, batch.iter().copied());
        }
        trades.live.push(seq, batch.into(), pinned);
    }
}
