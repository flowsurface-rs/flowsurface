use super::TickerStore;
use super::tick_cursor::TickerTradeEdits;
use exchange::{TickerInfo, Timeframe, Trade, UnixMs};
use rustc_hash::FxHashSet;
use std::collections::{BTreeMap, VecDeque};

pub(super) const DISCONNECT_REPAIR_OVERLAP_MS: u64 = 2_000;
const TRADE_MINUTE_BYTES: usize = 64;

/// Identity of the retained rows for one ticker.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TradeRevision {
    pub(super) generation: u64,
    pub(super) tail: Option<(UnixMs, usize)>,
    pub(super) last_time: Option<UnixMs>,
}

impl TradeRevision {
    pub fn is_same_generation(self, other: Self) -> bool {
        self.generation == other.generation
    }
}

pub enum TradeChange {
    Unchanged,
    Appended(Vec<Trade>),
    Rebuild,
}

#[derive(Debug, Default)]
pub(super) struct TradeMinute {
    last_live_seq: u64,
    pub(super) rows: Vec<Trade>,
    pub(super) attempted: Vec<(UnixMs, UnixMs)>,
    pub(super) live_observed: Vec<(UnixMs, UnixMs)>,
}

impl TradeMinute {
    pub(super) fn covered_segment_start(
        &self,
        live: Option<(UnixMs, UnixMs)>,
        mut cur: UnixMs,
    ) -> UnixMs {
        loop {
            let mut next = cur;
            for (s, e) in self
                .attempted
                .iter()
                .copied()
                .chain(self.live_observed.iter().copied())
                // Tick sessions can use the provisional first millisecond before REST confirms it.
                .chain(live.map(|(first, _)| (first, first.saturating_add(1))))
                .chain(live.map(|(_, last)| (last, UnixMs::new(u64::MAX))))
            {
                if s < next && e >= cur {
                    next = s;
                }
            }
            if next == cur {
                return cur;
            }
            cur = next;
        }
    }

    fn byte_size(&self) -> usize {
        TRADE_MINUTE_BYTES
            + self.rows.capacity() * std::mem::size_of::<Trade>()
            + self.attempted.capacity() * std::mem::size_of::<(UnixMs, UnixMs)>()
            + self.live_observed.capacity() * std::mem::size_of::<(UnixMs, UnixMs)>()
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct LiveTradeSession {
    active_from: Option<UnixMs>,
    last_time: Option<UnixMs>,
}

#[derive(Debug, Default)]
pub(super) struct StoredTrades {
    live: LiveTradeBuffer,
    pub(super) history: TradeHistory,
    retain_history: bool,
}

impl StoredTrades {
    pub(super) fn approx_bytes(&self) -> usize {
        self.live.bytes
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

#[derive(Debug)]
struct LiveBatch {
    seq: u64,
    rows: Box<[Trade]>,
}

impl LiveBatch {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + std::mem::size_of_val(&*self.rows)
    }
}

#[derive(Debug, Default)]
struct LiveTradeBuffer {
    batches: VecDeque<LiveBatch>,
    bytes: usize,
    evicted_through: u64,
}

impl LiveTradeBuffer {
    fn push(&mut self, batch: LiveBatch) {
        const MAX_LIVE_BYTES: usize = 1 << 20;
        self.bytes += batch.bytes();
        // Always keep the newest batch intact, even if it exceeds the target.
        while self.bytes > MAX_LIVE_BYTES
            && let Some(oldest) = self.batches.pop_front()
        {
            self.bytes -= oldest.bytes();
            self.evicted_through = oldest.seq;
        }
        self.batches.push_back(batch);
    }
}

#[derive(Debug, Default)]
pub(super) struct TradeHistory {
    pub(super) minutes: BTreeMap<UnixMs, TradeMinute>,
    session: LiveTradeSession,
    revision: TradeRevision,
    pub(super) tick_edits: TickerTradeEdits,
}

impl TradeHistory {
    fn initialize(&mut self, generation: u64) {
        // A recreated ticker must invalidate cursors from its previous lifetime.
        if self.revision.generation == 0 {
            self.revision.generation = generation;
            self.tick_edits.earliest_tracked_generation = generation;
        }
    }

    fn reset_revision(&mut self, generation: u64) {
        let tail = self.minutes.iter().rev().find(|(_, m)| !m.rows.is_empty());
        self.revision = TradeRevision {
            generation,
            tail: tail.map(|(&minute, block)| (minute, block.rows.len())),
            last_time: tail.and_then(|(_, block)| block.rows.last().map(|row| row.time)),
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

    fn append_trades(&mut self, generation: u64, trades: impl IntoIterator<Item = Trade>) {
        let mut revision = self.revision;
        let mut reset = false;
        let mut max_ooo_time: Option<UnixMs> = None;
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
            let out_of_order = revision.last_time.is_some_and(|last| trade.time < last);
            let block = self.minutes.entry(minute).or_default();
            block.last_live_seq = generation;
            if out_of_order {
                let pos = block.rows.partition_point(|row| row.time <= trade.time);
                block.rows.insert(pos, trade);
                reset = true;
                max_ooo_time = Some(max_ooo_time.map_or(trade.time, |m| m.max(trade.time)));
            } else {
                block.rows.push(trade);
                revision.tail = Some((minute, block.rows.len()));
                revision.last_time = Some(trade.time);
            }
        }

        if let Some((batch_min, batch_max)) = batch_bounds {
            let session = &mut self.session;
            let span_from = match session.last_time {
                Some(prev) if batch_max >= prev => prev.min(batch_min),
                _ => batch_min,
            };
            let span_to = batch_max.saturating_add(1);
            // The stream may have joined partway through its first millisecond.
            let first = *session.active_from.get_or_insert(batch_min);
            let span_from = span_from.max(first.saturating_add(1));
            session.last_time = Some(session.last_time.map_or(batch_max, |p| p.max(batch_max)));
            self.record_live_observed(span_from, span_to);
        }

        if reset {
            self.reset_revision(generation);
            if let Some(to) = max_ooo_time.map(|t| t.saturating_add(1)) {
                self.tick_edits
                    .record(generation, batch_bounds.unwrap().0, to);
            }
        } else {
            self.revision = revision;
        }
    }

    fn record_live_observed(&mut self, from: UnixMs, to: UnixMs) {
        let mut cursor = from;
        while cursor < to {
            let minute = cursor.floor_to(Timeframe::M1);
            let end = minute.saturating_add(60_000).min(to);

            let block = self.minutes.entry(minute).or_default();
            merge_span(&mut block.live_observed, cursor, end);
            cursor = end;
        }
    }

    fn break_live_coverage(&mut self) {
        let session = &mut self.session;
        let Some(last_time) = session.last_time else {
            session.active_from = None;
            return;
        };
        let trim_to = last_time.saturating_add(1);
        let trim_from = trim_to.saturating_sub(DISCONNECT_REPAIR_OVERLAP_MS);
        session.active_from = None;
        session.last_time = None;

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
        let mut edited_to_time: Option<UnixMs> = None;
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

            let has_later_rows = revision.tail.is_some_and(|(tail, _)| tail > minute);

            let mut sub_cursor = cursor;
            let mut unconfirmed: Vec<(UnixMs, UnixMs)> = Vec::new();
            for &(att_start, att_end) in self.attempted_spans(minute) {
                if att_end <= sub_cursor {
                    continue;
                }
                if att_start >= end {
                    break;
                }
                if sub_cursor < att_start {
                    unconfirmed.push((sub_cursor, att_start));
                }
                sub_cursor = sub_cursor.max(att_end);
            }
            if sub_cursor < end {
                unconfirmed.push((sub_cursor, end));
            }

            for (sub_from, sub_to) in unconfirmed {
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
                    && !has_later_rows
                    && hi == rows.len()
                    && lo == hi
                    && incoming_slice.first().is_some_and(|first| {
                        revision.last_time.is_none_or(|prev| first.time >= prev)
                    });

                let block = self.minutes.entry(minute).or_default();
                block.rows.splice(lo..hi, incoming_slice.iter().copied());
                if pure_tail_append {
                    revision.tail = Some((minute, block.rows.len()));
                    revision.last_time = block.rows.last().map(|row| row.time);
                } else {
                    reset = true;
                    edited_to_time = Some(edited_to_time.map_or(sub_to, |t| t.max(sub_to)));
                }
            }

            let block = self.minutes.entry(minute).or_default();
            merge_span(&mut block.attempted, cursor, end);
            cursor = end;
        }

        if reset {
            self.reset_revision(generation);
            if let Some(to) = edited_to_time {
                self.tick_edits.record(generation, from, to);
            }
        } else {
            self.revision = revision;
        }
    }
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
    pub fn set_historical_trade_tickers(&mut self, tickers: FxHashSet<TickerInfo>) {
        for (ticker, entry) in &mut self.entries {
            if entry.trades.retain_history && !tickers.contains(ticker) {
                entry.trades.retain_history = false;
                entry.trades.history = TradeHistory::default();
            }
        }
        for ticker in tickers {
            self.entries
                .entry(ticker)
                .or_default()
                .trades
                .retain_history = true;
        }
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
                let batches = &entry.trades.live.batches;
                let start = batches.partition_point(|batch| batch.seq <= cursor.0);
                if let Some(latest) = batches.back() {
                    cursor.0 = cursor.0.max(latest.seq);
                }
                batches
                    .range(start..)
                    .map(|batch| (batch.seq, batch.rows.as_ref()))
            })
            .into_iter()
            .flatten()
    }

    pub fn break_live_trade_coverage(&mut self, ticker: TickerInfo) {
        if let Some(entry) = self.entries.get_mut(&ticker) {
            entry.trades.history.break_live_coverage();
        }
    }

    pub fn trade_changes_since(
        &self,
        ticker: TickerInfo,
        previous: Option<TradeRevision>,
    ) -> (TradeRevision, TradeChange) {
        let current = self.trade_revision(ticker);
        let Some(old) = previous.filter(|old| old.generation == current.generation) else {
            return (current, TradeChange::Rebuild);
        };
        if old == current {
            return (current, TradeChange::Unchanged);
        }
        let mut rows = Vec::new();
        if let Some(minutes) = self
            .entries
            .get(&ticker)
            .map(|entry| &entry.trades.history.minutes)
        {
            match old.tail {
                Some((from_minute, offset)) => {
                    for (&minute, block) in minutes.range(from_minute..) {
                        let start = if minute == from_minute { offset } else { 0 };
                        rows.extend_from_slice(&block.rows[start..]);
                    }
                }
                None => {
                    for block in minutes.values() {
                        rows.extend_from_slice(&block.rows);
                    }
                }
            }
        }
        (current, TradeChange::Appended(rows))
    }

    pub fn trade_revision(&self, ticker: TickerInfo) -> TradeRevision {
        self.entries
            .get(&ticker)
            .map(|e| e.trades.history.revision)
            .unwrap_or_default()
    }

    pub(super) fn active_live_span(&self, ticker: TickerInfo) -> Option<(UnixMs, UnixMs)> {
        let session = &self.entries.get(&ticker)?.trades.history.session;
        Some((session.active_from?, session.last_time?))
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
        // The open millisecond stays covered until a later execution makes it repairable.
        let live_tail = self.active_live_span(ticker).map(|(_, last)| last);

        let mut cursor = from;
        let mut missing = None;
        while cursor < to {
            let minute = cursor.floor_to(Timeframe::M1);
            let end = minute.saturating_add(60_000).min(to);

            let (stop, covered) = {
                let block = entry.trades.history.minutes.get(&minute);
                let att = block.and_then(|b| {
                    b.attempted
                        .iter()
                        .find(|&&(_, stop)| stop > cursor)
                        .copied()
                });
                let live = block.and_then(|b| {
                    b.live_observed
                        .iter()
                        .find(|&&(_, stop)| stop > cursor)
                        .copied()
                });
                let tail = live_tail
                    .filter(|_| end > cursor)
                    .map(|t| (t, UnixMs::new(u64::MAX)));

                let mut next_uncovered_stop = end;
                let mut covered_stop = None;
                for span in [att, live, tail].into_iter().flatten() {
                    if span.0 <= cursor {
                        covered_stop = Some(covered_stop.map_or(span.1, |c: UnixMs| c.max(span.1)));
                    } else {
                        next_uncovered_stop = next_uncovered_stop.min(span.0);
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

    pub fn for_each_trade_slice(&self, ticker: TickerInfo, mut f: impl FnMut(&[Trade])) {
        let Some(minutes) = self
            .entries
            .get(&ticker)
            .map(|entry| &entry.trades.history.minutes)
        else {
            return;
        };
        for block in minutes.values() {
            if !block.rows.is_empty() {
                f(&block.rows);
            }
        }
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
        mut dispatched: LiveTradeCursor,
    ) {
        let Some(entry) = self
            .entries
            .get(&ticker)
            .filter(|entry| entry.trades.retain_history)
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
            if live.evicted_through > dispatched.0 {
                // The bounded buffer no longer proves which timestamps raced.
                to = to.min(minute);
            }
            for (_, batch) in self.live_trades(ticker, &mut dispatched) {
                for row in batch {
                    if row.time >= from {
                        to = to.min(row.time);
                    }
                }
            }
        }
        if from < to {
            let (entry, generation) = self.entry_mut(ticker);
            entry.trades.history.initialize(generation);
            entry
                .trades
                .history
                .insert_history(generation, from, to, rows);
        }
    }

    pub fn push_trades(&mut self, ticker: TickerInfo, batch: Box<[Trade]>) {
        if batch.is_empty() {
            return;
        }
        let (entry, seq) = self.entry_mut(ticker);
        let trades = &mut entry.trades;
        if trades.retain_history {
            trades.history.initialize(seq);
            trades.history.append_trades(seq, batch.iter().copied());
        }
        trades.live.push(LiveBatch { seq, rows: batch });
    }
}
