use super::TickerStore;
use super::tick_cursor::TickerTradeEdits;
use exchange::{TickerInfo, Timeframe, Trade, UnixMs};
use rustc_hash::FxHashMap;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const MAX_UNUSED_TRADE_BYTES: usize = 64 << 20;
pub(super) const DISCONNECT_REPAIR_OVERLAP_MS: u64 = 2_000;
const TRADE_MINUTE_BYTES: usize = 64;

/// Identity of the retained rows for one ticker.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TradeRevision {
    pub(super) generation: u64,
    pub(super) tail: Option<(UnixMs, usize)>,
    pub(super) last_time: Option<UnixMs>,
}

pub enum TradeChange {
    Unchanged,
    Appended(Vec<Trade>),
    Rebuild,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TradeInterest {
    pub ticker: TickerInfo,
    pub range: (UnixMs, UnixMs),
}

impl TradeInterest {
    pub fn overlaps(&self, ticker: TickerInfo, from: UnixMs, to: UnixMs) -> bool {
        self.ticker == ticker
            && from < to
            && self.range.0 < self.range.1
            && self.range.0 < to
            && from < self.range.1
    }
}

#[derive(Debug, Default)]
pub(super) struct TradeMinute {
    pub(super) rows: Vec<Trade>,
    pub(super) attempted: Vec<(UnixMs, UnixMs)>,
    pub(super) live_observed: Vec<(UnixMs, UnixMs)>,
    bytes: usize,
}

impl TradeMinute {
    pub(super) fn covered_segment_start(
        &self,
        live_tail: Option<UnixMs>,
        mut cur: UnixMs,
    ) -> UnixMs {
        loop {
            let mut next = cur;
            for (s, e) in self
                .attempted
                .iter()
                .copied()
                .chain(self.live_observed.iter().copied())
                .chain(live_tail.map(|t| (t, UnixMs::new(u64::MAX))))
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
pub(super) struct LiveTradeSession {
    active_from: Option<UnixMs>,
    last_time: Option<UnixMs>,
}

#[derive(Debug, Default)]
pub(crate) struct StoredTrades {
    pub(super) minutes: FxHashMap<TickerInfo, BTreeMap<UnixMs, TradeMinute>>,
    live_sessions: FxHashMap<TickerInfo, LiveTradeSession>,
    pub(super) tick_edits: FxHashMap<TickerInfo, TickerTradeEdits>,
    bytes: usize,
    pub(super) unused_bytes: usize,
    unused_minutes: BTreeSet<(UnixMs, TickerInfo)>,
    trade_interests: Vec<TradeInterest>,
    next_revision: u64,
    changes: FxHashMap<TickerInfo, TradeRevision>,
}

impl StoredTrades {
    fn is_protected(&self, ticker: TickerInfo, minute: UnixMs) -> bool {
        let index = self.trade_interests.partition_point(|interest| {
            interest.ticker < ticker || (interest.ticker == ticker && interest.range.1 <= minute)
        });
        self.trade_interests.get(index).is_some_and(|interest| {
            interest.overlaps(ticker, minute, minute.offset_by_timeframe(Timeframe::M1, 1))
        })
    }

    fn set_interests(&mut self, mut interests: Vec<TradeInterest>) -> bool {
        interests.retain(|interest| interest.range.0 < interest.range.1);
        interests.sort_unstable();
        let mut merged: Vec<TradeInterest> = Vec::new();
        for interest in interests {
            if let Some(previous) = merged.last_mut()
                && previous.ticker == interest.ticker
                && interest.range.0 <= previous.range.1
            {
                previous.range.1 = previous.range.1.max(interest.range.1);
            } else {
                merged.push(interest);
            }
        }

        if self.trade_interests == merged {
            return false;
        }
        self.trade_interests = merged;
        self.unused_bytes = 0;
        self.unused_minutes.clear();
        for (&ticker, minutes) in &self.minutes {
            for (&time, minute) in minutes {
                if !self.is_protected(ticker, time) {
                    self.unused_bytes += minute.bytes;
                    self.unused_minutes.insert((time, ticker));
                }
            }
        }
        true
    }

    fn interests(&self) -> &[TradeInterest] {
        &self.trade_interests
    }

    pub(super) fn revision(&self, ticker: TickerInfo) -> TradeRevision {
        self.changes.get(&ticker).copied().unwrap_or_default()
    }

    fn reset_revision(&mut self, ticker: TickerInfo) -> u64 {
        self.next_revision += 1;
        let generation = self.next_revision;
        let (tail, last_time) = self
            .minutes
            .get(&ticker)
            .and_then(|minutes| {
                minutes
                    .iter()
                    .rev()
                    .find(|(_, m)| !m.rows.is_empty())
                    .map(|(&minute, m)| ((minute, m.rows.len()), m.rows.last().map(|t| t.time)))
            })
            .map_or((None, None), |(tail, last_time)| (Some(tail), last_time));
        self.changes.insert(
            ticker,
            TradeRevision {
                generation,
                tail,
                last_time,
            },
        );
        generation
    }

    fn confirmed(&self, ticker: TickerInfo, time: UnixMs) -> bool {
        let spans = self.attempted_spans(ticker, time.floor_to(Timeframe::M1));
        spans
            .get(spans.partition_point(|&(_, end)| end <= time))
            .is_some_and(|&(start, _)| start <= time)
    }

    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    fn admits_minute(&self, ticker: TickerInfo, minute: UnixMs) -> bool {
        self.is_protected(ticker, minute)
            || self
                .minutes
                .get(&ticker)
                .is_some_and(|minutes| minutes.contains_key(&minute))
            || self.unused_bytes < MAX_UNUSED_TRADE_BYTES
            || self
                .unused_minutes
                .first()
                .is_some_and(|&(oldest_min, oldest_ticker)| {
                    (minute, ticker) > (oldest_min, oldest_ticker)
                })
    }

    fn attempted_spans(&self, ticker: TickerInfo, minute: UnixMs) -> &[(UnixMs, UnixMs)] {
        self.minutes
            .get(&ticker)
            .and_then(|history| history.get(&minute))
            .map_or(&[][..], |block| block.attempted.as_slice())
    }

    fn live_observed_spans(&self, ticker: TickerInfo, minute: UnixMs) -> &[(UnixMs, UnixMs)] {
        self.minutes
            .get(&ticker)
            .and_then(|history| history.get(&minute))
            .map_or(&[][..], |block| block.live_observed.as_slice())
    }

    fn collect_range(&self, ticker: TickerInfo, from: UnixMs, to: UnixMs, out: &mut Vec<Trade>) {
        if let Some(history) = self.minutes.get(&ticker) {
            for (_, block) in history.range(from.floor_to(Timeframe::M1)..to) {
                let lo = block.rows.partition_point(|row| row.time < from);
                let hi = block.rows.partition_point(|row| row.time < to);
                out.extend_from_slice(&block.rows[lo..hi]);
            }
        }
    }

    fn sync_minute_bytes(&mut self, ticker: TickerInfo, minute: UnixMs, unused: bool) {
        let Some(block) = self
            .minutes
            .get_mut(&ticker)
            .and_then(|m| m.get_mut(&minute))
        else {
            return;
        };
        let new_bytes = block.byte_size();
        let old_bytes = block.bytes;
        if new_bytes == old_bytes {
            return;
        }
        block.bytes = new_bytes;
        self.bytes = self.bytes - old_bytes + new_bytes;
        if unused {
            self.unused_bytes = self.unused_bytes - old_bytes + new_bytes;
        }
    }

    fn minute_mut(&mut self, ticker: TickerInfo, minute: UnixMs, unused: bool) -> &mut TradeMinute {
        self.minutes
            .entry(ticker)
            .or_default()
            .entry(minute)
            .or_insert_with(|| {
                self.bytes += TRADE_MINUTE_BYTES;
                if unused {
                    self.unused_bytes += TRADE_MINUTE_BYTES;
                    self.unused_minutes.insert((minute, ticker));
                }
                TradeMinute {
                    bytes: TRADE_MINUTE_BYTES,
                    ..TradeMinute::default()
                }
            })
    }

    fn append_trades(&mut self, ticker: TickerInfo, trades: impl IntoIterator<Item = Trade>) {
        let mut revision = self.revision(ticker);
        let mut reset = false;
        let mut max_ooo_time: Option<UnixMs> = None;
        let mut batch_bounds: Option<(UnixMs, UnixMs)> = None;

        for trade in trades {
            batch_bounds = Some(match batch_bounds {
                Some((min_t, max_t)) => (min_t.min(trade.time), max_t.max(trade.time)),
                None => (trade.time, trade.time),
            });

            if self.confirmed(ticker, trade.time) {
                continue;
            }
            let minute = trade.time.floor_to(Timeframe::M1);
            let unused = !self.is_protected(ticker, minute);
            let out_of_order = revision.last_time.is_some_and(|last| trade.time < last);
            let block = self.minute_mut(ticker, minute, unused);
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
            self.sync_minute_bytes(ticker, minute, unused);
        }

        if let Some((batch_min, batch_max)) = batch_bounds {
            let session = self.live_sessions.entry(ticker).or_default();
            let span_from = match session.last_time {
                Some(prev) if batch_max >= prev => prev.min(batch_min),
                _ => batch_min,
            };
            let span_to = batch_max.saturating_add(1);
            if session.active_from.is_none() {
                session.active_from = Some(batch_min);
            }
            session.last_time = Some(session.last_time.map_or(batch_max, |p| p.max(batch_max)));
            self.record_live_observed(ticker, span_from, span_to);
        }

        if reset {
            let generation = self.reset_revision(ticker);
            if let Some(to) = max_ooo_time.map(|t| t.saturating_add(1)) {
                self.tick_edits
                    .entry(ticker)
                    .or_default()
                    .record(generation, to);
            }
        } else {
            self.changes.insert(ticker, revision);
        }
    }

    fn record_live_observed(&mut self, ticker: TickerInfo, from: UnixMs, to: UnixMs) {
        let mut cursor = from;
        while cursor < to {
            let minute = cursor.floor_to(Timeframe::M1);
            let end = minute.saturating_add(60_000).min(to);
            if self.admits_minute(ticker, minute) {
                let unused = !self.is_protected(ticker, minute);
                let block = self.minute_mut(ticker, minute, unused);
                if merge_span(&mut block.live_observed, cursor, end) {
                    self.sync_minute_bytes(ticker, minute, unused);
                }
            }
            cursor = end;
        }
    }

    pub(super) fn break_live_coverage(&mut self, ticker: TickerInfo) {
        let Some(session) = self.live_sessions.get_mut(&ticker) else {
            return;
        };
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
            let unused = !self.is_protected(ticker, minute);
            if let Some(block) = self
                .minutes
                .get_mut(&ticker)
                .and_then(|m| m.get_mut(&minute))
                && subtract_span(&mut block.live_observed, cursor, end)
            {
                self.sync_minute_bytes(ticker, minute, unused);
            }
            cursor = end;
        }
    }

    fn insert_history(
        &mut self,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
        mut rows: Vec<Trade>,
    ) {
        rows.retain(|row| (from..to).contains(&row.time));
        if !rows.is_sorted_by_key(|row| row.time) {
            rows.sort_by_key(|row| row.time);
        }

        let mut revision = self.revision(ticker);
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

            if self.admits_minute(ticker, minute) {
                let unused = !self.is_protected(ticker, minute);
                let has_later_rows = self.minutes.get(&ticker).is_some_and(|minutes| {
                    minutes
                        .range(minute.saturating_add(60_000)..)
                        .any(|(_, m)| !m.rows.is_empty())
                });

                let mut sub_cursor = cursor;
                let mut unconfirmed: Vec<(UnixMs, UnixMs)> = Vec::new();
                for &(att_start, att_end) in self.attempted_spans(ticker, minute) {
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
                        .get(&ticker)
                        .and_then(|minutes| minutes.get(&minute))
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

                    let block = self.minute_mut(ticker, minute, unused);
                    block.rows.splice(lo..hi, incoming_slice.iter().copied());
                    if pure_tail_append {
                        revision.tail = Some((minute, block.rows.len()));
                        revision.last_time = block.rows.last().map(|row| row.time);
                    } else {
                        reset = true;
                        edited_to_time = Some(edited_to_time.map_or(sub_to, |t| t.max(sub_to)));
                    }
                    self.sync_minute_bytes(ticker, minute, unused);
                }

                let block = self.minute_mut(ticker, minute, unused);
                if merge_span(&mut block.attempted, cursor, end) {
                    self.sync_minute_bytes(ticker, minute, unused);
                }
            }
            cursor = end;
        }
        if reset {
            let generation = self.reset_revision(ticker);
            if let Some(to) = edited_to_time {
                self.tick_edits
                    .entry(ticker)
                    .or_default()
                    .record(generation, to);
            }
        } else {
            self.changes.insert(ticker, revision);
        }
    }

    pub(super) fn drop_unused(&mut self, excess: usize) {
        let target = self.unused_bytes.saturating_sub(excess);
        if self.unused_bytes <= target {
            return;
        }

        let mut changed = FxHashMap::<TickerInfo, UnixMs>::default();
        while self.unused_bytes > target {
            let (minute, ticker) = self
                .unused_minutes
                .pop_first()
                .expect("unused minutes are indexed");
            let minutes = self
                .minutes
                .get_mut(&ticker)
                .expect("candidate ticker exists");
            let removed = minutes.remove(&minute).expect("candidate minute exists");
            if minutes.is_empty() {
                self.minutes.remove(&ticker);
            }
            if !removed.rows.is_empty() {
                let to_time = minute.saturating_add(60_000);
                changed
                    .entry(ticker)
                    .and_modify(|prev| *prev = (*prev).max(to_time))
                    .or_insert(to_time);
            }
            if let Some(session) = self.live_sessions.get_mut(&ticker)
                && session
                    .last_time
                    .is_some_and(|last| last.floor_to(Timeframe::M1) == minute)
            {
                session.active_from = None;
                session.last_time = None;
            }
            self.bytes -= removed.bytes;
            self.unused_bytes -= removed.bytes;
        }
        for (ticker, to_time) in changed {
            let generation = self.reset_revision(ticker);
            self.tick_edits
                .entry(ticker)
                .or_default()
                .record(generation, to_time);
        }
    }
}

fn merge_span(spans: &mut Vec<(UnixMs, UnixMs)>, from: UnixMs, to: UnixMs) -> bool {
    if from >= to
        || spans
            .iter()
            .any(|&(start, stop)| start <= from && stop >= to)
    {
        return false;
    }
    let left = spans.partition_point(|&(_, stop)| stop < from);
    let right = spans.partition_point(|&(start, _)| start <= to);
    let range = if left < right {
        (from.min(spans[left].0), to.max(spans[right - 1].1))
    } else {
        (from, to)
    };
    spans.splice(left..right, [range]);
    true
}

fn subtract_span(spans: &mut Vec<(UnixMs, UnixMs)>, from: UnixMs, to: UnixMs) -> bool {
    if from >= to || spans.is_empty() {
        return false;
    }
    let left = spans.partition_point(|&(_, stop)| stop <= from);
    let right = spans.partition_point(|&(start, _)| start < to);
    if left >= right {
        return false;
    }
    let mut replacement = Vec::new();
    if spans[left].0 < from {
        replacement.push((spans[left].0, from));
    }
    if spans[right - 1].1 > to {
        replacement.push((to, spans[right - 1].1));
    }
    spans.splice(left..right, replacement);
    true
}

impl TickerStore {
    pub fn break_live_trade_coverage(&mut self, ticker: TickerInfo) {
        self.trades.break_live_coverage(ticker);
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
        if let Some(minutes) = self.trades.minutes.get(&ticker) {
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
        self.trades.revision(ticker)
    }

    pub fn set_trade_interests(&mut self, interests: Vec<TradeInterest>) -> bool {
        self.trades.set_interests(interests)
    }

    pub fn trade_interests(&self) -> &[TradeInterest] {
        self.trades.interests()
    }

    pub fn first_fetchable_trade_gap(
        &self,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
    ) -> Option<(UnixMs, UnixMs)> {
        self.first_trade_gap(ticker, from, to, true)
    }

    pub(super) fn active_live_tail(&self, ticker: TickerInfo) -> Option<UnixMs> {
        // An active, connected trade stream covers the quiet interval after its latest execution.
        self.active_trade_streams
            .contains(&ticker)
            .then(|| self.trades.live_sessions.get(&ticker))
            .flatten()
            .filter(|session| session.active_from.is_some())
            .and_then(|session| session.last_time)
    }

    fn first_trade_gap(
        &self,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
        apply_admission: bool,
    ) -> Option<(UnixMs, UnixMs)> {
        let live_tail = self.active_live_tail(ticker);

        let mut cursor = from;
        let mut missing = None;
        while cursor < to {
            let minute = cursor.floor_to(Timeframe::M1);
            let end = minute.saturating_add(60_000).min(to);
            let unadmitted = apply_admission && !self.trades.admits_minute(ticker, minute);
            let (stop, covered) = if unadmitted {
                (end, true)
            } else {
                let att = self
                    .trades
                    .attempted_spans(ticker, minute)
                    .iter()
                    .find(|&&(_, stop)| stop > cursor)
                    .copied();
                let live = self
                    .trades
                    .live_observed_spans(ticker, minute)
                    .iter()
                    .find(|&&(_, stop)| stop > cursor)
                    .copied();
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
        let Some(minutes) = self.trades.minutes.get(&ticker) else {
            return;
        };
        for block in minutes.values() {
            if !block.rows.is_empty() {
                f(&block.rows);
            }
        }
    }

    pub(crate) fn retained_trades(&self, ticker: TickerInfo) -> impl Iterator<Item = &Trade> {
        self.trades
            .minutes
            .get(&ticker)
            .into_iter()
            .flat_map(|history| history.values())
            .flat_map(|minute| minute.rows.iter())
    }

    pub fn time_chart_trades(&self, ticker: TickerInfo) -> Vec<Trade> {
        self.retained_trades(ticker).copied().collect()
    }

    pub fn time_chart_trades_in_range(
        &self,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
    ) -> Vec<Trade> {
        let mut trades = Vec::new();
        if from < to {
            self.trades.collect_range(ticker, from, to, &mut trades);
        }
        trades
    }

    pub fn insert_trade_history(
        &mut self,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
        rows: Vec<Trade>,
    ) {
        self.trades.insert_history(ticker, from, to, rows);
    }

    pub fn push_trades(&mut self, ticker: TickerInfo, batch: &[Trade]) {
        if batch.is_empty() {
            return;
        }
        let seq = self.next_access();
        if let Some(entry) = self.entries.get_mut(&ticker) {
            entry.last_accessed = seq;
        }
        self.trades.append_trades(ticker, batch.iter().copied());
    }
}
