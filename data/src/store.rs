use crate::chart::kline::OpenInterestSeries;
use exchange::{
    Kline, PushFrequency, TickerInfo, Timeframe, Trade, UnixMs, Volume, adapter::StreamKind,
    adapter::StreamTicksize, depth::Depth,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry};
use std::sync::Arc;

const MAX_STORE_BYTES: usize = 256 << 20;
const MAX_UNUSED_TRADE_BYTES: usize = 64 << 20;
const EMERGENCY_UNUSED_HEADROOM: usize = 16 << 20;
const DISCONNECT_REPAIR_OVERLAP_MS: u64 = 2_000;
const MAX_TRACKED_EDITS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CandleSource {
    RestClosed,
    LiveOrResampled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DepthSubscription {
    pub ticker_info: TickerInfo,
    pub depth_aggr: StreamTicksize,
    pub push_freq: PushFrequency,
}

impl DepthSubscription {
    pub fn from_stream(stream: &StreamKind) -> Option<Self> {
        stream
            .as_depth_stream()
            .map(|(ticker_info, depth_aggr, push_freq)| Self {
                ticker_info,
                depth_aggr,
                push_freq,
            })
    }
}

#[derive(Debug, Clone)]
struct StoredDepth {
    depth: Arc<Depth>,
    seq: u64,
    time: UnixMs,
}

/// Identity of the retained rows for one ticker.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TradeRevision {
    generation: u64,
    tail: Option<(UnixMs, usize)>,
    last_time: Option<UnixMs>,
}

pub enum TradeChange {
    Unchanged,
    Appended(Vec<Trade>),
    Rebuild,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum CandleChange {
    #[default]
    Unchanged,
    Open,
    Appended(usize),
    Corrected,
    Reindexed,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StoredKline {
    pub kline: Kline,
    pub source: CandleSource,
}

pub struct KlineResampler {
    timeframe: Timeframe,
    from: UnixMs,
    to: UnixMs,
    last_1m_time: Option<UnixMs>,
    current: Option<Kline>,
    out: Vec<Kline>,
}

impl KlineResampler {
    pub fn new(timeframe: Timeframe, from: UnixMs, to: UnixMs) -> Self {
        Self {
            timeframe,
            from,
            to,
            last_1m_time: None,
            current: None,
            out: Vec::new(),
        }
    }

    pub fn push(&mut self, bar: Kline) {
        if self.last_1m_time.is_some_and(|prev| bar.time <= prev) {
            return;
        }
        self.last_1m_time = Some(bar.time);

        let bucket = bar.time.floor_to(self.timeframe);
        if bucket < self.from || bucket > self.to {
            return;
        }

        match &mut self.current {
            Some(acc) if acc.time == bucket => {
                acc.high = acc.high.max(bar.high);
                acc.low = acc.low.min(bar.low);
                acc.close = bar.close;
                acc.volume = add_volume(acc.volume, bar.volume);
            }
            Some(acc) => {
                self.out.push(*acc);
                *acc = Kline {
                    time: bucket,
                    ..bar
                };
            }
            None => {
                self.current = Some(Kline {
                    time: bucket,
                    ..bar
                });
            }
        }
    }

    pub fn finish(mut self) -> Vec<Kline> {
        if let Some(acc) = self.current.take() {
            self.out.push(acc);
        }
        self.out
    }
}

fn missing_bucket_ranges(
    times: impl Iterator<Item = UnixMs>,
    timeframe: Timeframe,
    from: UnixMs,
    to: UnixMs,
) -> Vec<(UnixMs, UnixMs)> {
    if from >= to {
        return Vec::new();
    }

    let mut missing = Vec::new();
    let mut cursor = from;
    for time in times {
        let bucket = time.floor_to(timeframe);
        if bucket > cursor {
            missing.push((cursor, bucket));
        }
        cursor = cursor.max(bucket.offset_by_timeframe(timeframe, 1).min(to));
    }
    if cursor < to {
        missing.push((cursor, to));
    }
    missing
}

fn add_volume(a: Volume, b: Volume) -> Volume {
    match (a, b) {
        (Volume::BuySell(b1, s1), Volume::BuySell(b2, s2)) => Volume::BuySell(b1 + b2, s1 + s2),
        (Volume::TotalOnly(t1), Volume::TotalOnly(t2)) => Volume::TotalOnly(t1 + t2),
        _ => Volume::TotalOnly(a.total() + b.total()),
    }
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
struct TradeMinute {
    rows: Vec<Trade>,
    attempted: Vec<(UnixMs, UnixMs)>,
    live_observed: Vec<(UnixMs, UnixMs)>,
    bytes: usize,
}

impl TradeMinute {
    fn covered_segment_start(&self, live_tail: Option<UnixMs>, mut cur: UnixMs) -> UnixMs {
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
struct LiveTradeSession {
    active_from: Option<UnixMs>,
    last_time: Option<UnixMs>,
}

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
struct TradeEditSpan {
    generation: u64,
    to_time: UnixMs,
}

#[derive(Debug, Default)]
struct TickerTradeEdits {
    edits: VecDeque<TradeEditSpan>,
    earliest_tracked_generation: u64,
}

impl TickerTradeEdits {
    fn record(&mut self, generation: u64, to_time: UnixMs) {
        if self.edits.len() == MAX_TRACKED_EDITS
            && let Some(popped) = self.edits.pop_front()
        {
            self.earliest_tracked_generation =
                self.earliest_tracked_generation.max(popped.generation);
        }
        self.edits.push_back(TradeEditSpan {
            generation,
            to_time,
        });
    }
}

#[derive(Debug, Default)]
pub(crate) struct StoredTrades {
    minutes: FxHashMap<TickerInfo, BTreeMap<UnixMs, TradeMinute>>,
    live_sessions: FxHashMap<TickerInfo, LiveTradeSession>,
    tick_edits: FxHashMap<TickerInfo, TickerTradeEdits>,
    bytes: usize,
    unused_bytes: usize,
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

    fn revision(&self, ticker: TickerInfo) -> TradeRevision {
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

    fn bytes(&self) -> usize {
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
}

impl StoredTrades {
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

    fn break_live_coverage(&mut self, ticker: TickerInfo) {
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

    fn drop_unused(&mut self, excess: usize) {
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

#[derive(Debug, Default)]
pub struct TickerStore {
    entries: FxHashMap<TickerInfo, TickerEntry>,
    pinned: FxHashSet<TickerInfo>,
    active_higher_tfs: FxHashMap<TickerInfo, FxHashSet<Timeframe>>,
    active_trade_streams: FxHashSet<TickerInfo>,
    access_seq: u64,
    depth_seq: u64,
    oi_seq: u64,
    next_series_generation: u64,
    trades: StoredTrades,
}

impl TickerStore {
    fn next_access(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1);
        self.access_seq
    }

    fn next_depth_seq(&mut self) -> u64 {
        self.depth_seq = self.depth_seq.wrapping_add(1);
        self.depth_seq
    }

    fn next_generation(&mut self) -> u64 {
        self.next_series_generation = self.next_series_generation.wrapping_add(1);
        self.next_series_generation
    }

    pub fn set_pinned(&mut self, tickers: impl IntoIterator<Item = TickerInfo>) {
        self.pinned.clear();
        self.pinned.extend(tickers);
    }

    pub fn is_pinned(&self, ticker_info: TickerInfo) -> bool {
        self.pinned.contains(&ticker_info)
    }

    pub fn set_active_higher_timeframes(
        &mut self,
        higher_tfs: FxHashMap<TickerInfo, FxHashSet<Timeframe>>,
    ) -> Vec<TickerInfo> {
        let mut newly_activated = Vec::new();
        for (&ticker, tfs) in &higher_tfs {
            let prev = self.active_higher_tfs.get(&ticker);
            if tfs
                .iter()
                .any(|tf| prev.is_none_or(|existing| !existing.contains(tf)))
            {
                newly_activated.push(ticker);
            }
        }
        self.active_higher_tfs = higher_tfs;
        newly_activated
    }

    pub fn active_higher_timeframes(
        &self,
        ticker_info: TickerInfo,
    ) -> Option<&FxHashSet<Timeframe>> {
        self.active_higher_tfs.get(&ticker_info)
    }

    pub fn set_active_trade_streams(&mut self, tickers: FxHashSet<TickerInfo>) {
        for &prev in &self.active_trade_streams {
            if !tickers.contains(&prev) {
                self.trades.break_live_coverage(prev);
            }
        }
        self.active_trade_streams = tickers;
    }

    pub fn break_live_trade_coverage(&mut self, ticker: TickerInfo) {
        self.trades.break_live_coverage(ticker);
    }

    pub fn kline_bars(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
    ) -> Option<&BTreeMap<UnixMs, StoredKline>> {
        self.entries
            .get(&ticker_info)?
            .klines
            .get(&timeframe)
            .map(|s| &s.bars)
    }

    pub fn candles(&self, ticker: TickerInfo, timeframe: Timeframe) -> Option<Candles> {
        let series = self.entries.get(&ticker)?.klines.get(&timeframe)?;
        let latest = series.bars.last_key_value()?.1.kline;
        let history = series.history.get_or_init(|| {
            series
                .bars
                .values()
                .take(series.bars.len() - 1)
                .map(|bar| bar.kline)
                .collect()
        });
        Some(Candles {
            history: history.clone(),
            latest,
            generation: series.generation,
            revision: series.rev,
            historical: series.historical,
        })
    }

    pub(crate) fn open_interest(
        &self,
        ticker: TickerInfo,
        timeframe: Timeframe,
    ) -> Option<DirectOiSeries> {
        self.entries.get(&ticker)?.oi.get(&timeframe).cloned()
    }

    pub fn kline_version(&self, ticker: TickerInfo, timeframe: Timeframe) -> Option<(u64, u64)> {
        let series = self.entries.get(&ticker)?.klines.get(&timeframe)?;
        Some((series.generation, series.rev))
    }

    pub fn oi_rev(&self, ticker_info: TickerInfo, timeframe: Timeframe) -> u64 {
        self.entries
            .get(&ticker_info)
            .and_then(|entry| entry.oi.get(&timeframe).map(|s| s.rev))
            .unwrap_or(0)
    }

    pub fn oi_latest_at_or_before(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        timestamp: UnixMs,
    ) -> Option<f64> {
        let series = self.entries.get(&ticker_info)?.oi.get(&timeframe)?;
        series
            .values
            .range(..=timestamp)
            .next_back()
            .map(|(_, &value)| value)
    }

    pub fn missing_kline_ranges(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        from: UnixMs,
        to: UnixMs,
    ) -> Vec<(UnixMs, UnixMs)> {
        let start = from.floor_to(timeframe);
        let end = to.floor_to(timeframe);
        if start >= end {
            return Vec::new();
        }

        let Some(entry) = self.entries.get(&ticker_info) else {
            return vec![(start, end)];
        };

        entry.klines.get(&timeframe).map_or_else(
            || vec![(start, end)],
            |series| series.missing_ranges(timeframe, start, end),
        )
    }

    pub fn missing_oi_ranges(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        from: UnixMs,
        to: UnixMs,
    ) -> Vec<(UnixMs, UnixMs)> {
        if from >= to {
            return Vec::new();
        }

        let Some(series) = self
            .entries
            .get(&ticker_info)
            .and_then(|entry| entry.oi.get(&timeframe))
        else {
            return vec![(from, to)];
        };
        missing_bucket_ranges(
            series
                .values
                .range(from.floor_to(timeframe)..to)
                .map(|(time, _)| *time),
            timeframe,
            from,
            to,
        )
    }

    pub fn last_closed_kline(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        bucket: UnixMs,
    ) -> Option<(UnixMs, CandleSource)> {
        let bars = self.kline_bars(ticker_info, timeframe)?;
        bars.range(..bucket)
            .next_back()
            .map(|(&start, bar)| (start, bar.source))
    }

    pub fn insert_kline_batch(
        &mut self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        klines: &[Kline],
    ) {
        if klines.is_empty() {
            return;
        }

        let seq = self.next_access();
        let next_gen = self.next_generation();
        let entry = self.entries.entry(ticker_info).or_default();
        entry.last_accessed = seq;

        let series = entry
            .klines
            .entry(timeframe)
            .or_insert_with(|| DirectKlineSeries::new(next_gen));
        for &bar in klines {
            series.write_kline(bar, CandleSource::RestClosed);
        }
    }

    pub fn insert_oi_batch(
        &mut self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        series: &OpenInterestSeries,
    ) {
        if series.is_empty() {
            return;
        }

        let seq = self.next_access();
        let entry = self.entries.entry(ticker_info).or_default();
        entry.last_accessed = seq;

        let oi = entry.oi.entry(timeframe).or_default();
        if oi.insert_batch(series) {
            self.oi_seq = self.oi_seq.wrapping_add(1).max(1);
            oi.rev = self.oi_seq;
        }
    }

    pub fn trade_change(&self, ticker: TickerInfo, previous: Option<TradeRevision>) -> TradeChange {
        let current = self.trade_revision(ticker);
        let Some(old) = previous.filter(|old| old.generation == current.generation) else {
            return TradeChange::Rebuild;
        };
        if old == current {
            return TradeChange::Unchanged;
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
        TradeChange::Appended(rows)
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

    pub fn first_uncovered_trade_gap(
        &self,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
    ) -> Option<(UnixMs, UnixMs)> {
        self.first_trade_gap(ticker, from, to, false)
    }

    pub fn first_fetchable_trade_gap(
        &self,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
    ) -> Option<(UnixMs, UnixMs)> {
        self.first_trade_gap(ticker, from, to, true)
    }

    fn active_live_tail(&self, ticker: TickerInfo) -> Option<UnixMs> {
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

    pub fn initial_tick_anchor(&self, ticker: TickerInfo) -> Option<TradeAnchor> {
        let minutes = self.trades.minutes.get(&ticker)?;
        let (&latest_min, latest_block) = minutes.iter().rev().find(|(_, b)| !b.rows.is_empty())?;
        let latest_time = latest_block.rows.last()?.time;
        let live_tail = self.active_live_tail(ticker);

        let end = latest_time.saturating_add(1);
        let mut start = latest_block.covered_segment_start(live_tail, end);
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
                let earlier = block.covered_segment_start(live_tail, minute);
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

    pub fn build_tick_cursor(
        &self,
        ticker: TickerInfo,
        anchor: TradeAnchor,
    ) -> Option<TickSessionCursor> {
        if !self.contains_tick_anchor(ticker, anchor) {
            return None;
        }
        let mut count = 0;
        self.for_each_trade_slice_from(ticker, anchor, |slice| count += slice.len());
        self.tick_cursor_with_count(ticker, anchor, count)
    }

    pub(crate) fn contains_tick_anchor(&self, ticker: TickerInfo, anchor: TradeAnchor) -> bool {
        self.trades
            .minutes
            .get(&ticker)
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
        let rows = &self.trades.minutes.get(&ticker)?.get(&minute)?.rows;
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
            && let Some(edits) = self.trades.tick_edits.get(&ticker)
            && (cursor.revision.generation < edits.earliest_tracked_generation
                || edits.edits.iter().any(|edit| {
                    edit.generation > cursor.revision.generation
                        && edit.to_time > cursor.anchor.time
                }))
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
        let Some(minutes) = self.trades.minutes.get(&ticker) else {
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

    pub fn for_each_trade_slice_in_range(
        &self,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
        mut f: impl FnMut(&[Trade]),
    ) {
        if from >= to {
            return;
        }
        let Some(minutes) = self.trades.minutes.get(&ticker) else {
            return;
        };
        for (_, block) in minutes.range(from.floor_to(Timeframe::M1)..to) {
            let lo = block.rows.partition_point(|row| row.time < from);
            let hi = block.rows.partition_point(|row| row.time < to);
            if lo < hi {
                f(&block.rows[lo..hi]);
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

    pub fn insert_depth(
        &mut self,
        subscription: DepthSubscription,
        depth: Arc<Depth>,
        update_t: UnixMs,
    ) -> Option<u64> {
        let seq = self.next_access();
        let depth_seq = self.next_depth_seq();
        let entry = self.entries.entry(subscription.ticker_info).or_default();
        entry.last_accessed = seq;
        let key = (subscription.depth_aggr, subscription.push_freq);
        if let Some(existing) = entry.depths.get(&key)
            && update_t < existing.time
        {
            return None;
        }
        // The store-wide depth sequence is the cursor: recreating an evicted
        // entry can never reuse a sequence a retained pane already applied.
        entry.depths.insert(
            key,
            StoredDepth {
                depth,
                seq: depth_seq,
                time: update_t,
            },
        );
        Some(depth_seq)
    }

    pub fn depth(&self, subscription: DepthSubscription) -> Option<(Arc<Depth>, u64, UnixMs)> {
        let stored = self
            .entries
            .get(&subscription.ticker_info)?
            .depths
            .get(&(subscription.depth_aggr, subscription.push_freq))?;
        Some((Arc::clone(&stored.depth), stored.seq, stored.time))
    }

    pub fn insert_1m_backfill(&mut self, ticker_info: TickerInfo, bars: &[Kline], now: UnixMs) {
        if bars.is_empty() {
            return;
        }

        let seq = self.next_access();
        let next_gen = self.next_generation();
        let entry = self.entries.entry(ticker_info).or_default();
        entry.last_accessed = seq;

        let series = entry
            .klines
            .entry(Timeframe::M1)
            .or_insert_with(|| DirectKlineSeries::new(next_gen));
        let accepted_times: Vec<_> = bars
            .iter()
            .filter_map(|&bar| {
                series
                    .write_kline(bar, CandleSource::RestClosed)
                    .then_some(bar.time)
            })
            .collect();

        if !accepted_times.is_empty() {
            self.sync_higher_timeframes_from_1m(ticker_info, &accepted_times, now);
        }
    }

    /// Returns `true` when a 1m kline starts a newer minute than previously stored.
    pub fn upsert_live_kline(
        &mut self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        kline: Kline,
        now: UnixMs,
    ) -> bool {
        let starts_new_minute = timeframe == Timeframe::M1
            && self
                .kline_bars(ticker_info, Timeframe::M1)
                .and_then(|bars| bars.keys().next_back())
                .is_none_or(|&last| kline.time > last);

        let seq = self.next_access();
        let next_gen = self.next_generation();
        let entry = self.entries.entry(ticker_info).or_default();
        entry.last_accessed = seq;

        let changed = entry
            .klines
            .entry(timeframe)
            .or_insert_with(|| DirectKlineSeries::new(next_gen))
            .write_kline(kline, CandleSource::LiveOrResampled);

        if changed && timeframe == Timeframe::M1 {
            self.sync_higher_timeframes_from_1m(ticker_info, &[kline.time], now);
        }

        starts_new_minute
    }

    fn sync_higher_timeframes_from_1m(
        &mut self,
        ticker_info: TickerInfo,
        accepted_1m_times: &[UnixMs],
        now: UnixMs,
    ) {
        let mut higher_tfs: FxHashSet<Timeframe> = self
            .active_higher_tfs
            .get(&ticker_info)
            .into_iter()
            .flatten()
            .copied()
            .filter(|&tf| tf != Timeframe::M1)
            .collect();

        if let Some(entry) = self.entries.get(&ticker_info) {
            for &tf in entry.klines.keys() {
                if tf != Timeframe::M1 {
                    higher_tfs.insert(tf);
                }
            }
        }

        for tf in higher_tfs {
            let current_bucket = now.floor_to(tf);
            let buckets: std::collections::BTreeSet<UnixMs> =
                accepted_1m_times.iter().map(|t| t.floor_to(tf)).collect();

            for bucket in buckets {
                let existing_source = self.entries.get(&ticker_info).and_then(|entry| {
                    entry
                        .klines
                        .get(&tf)
                        .and_then(|s| s.bars.get(&bucket))
                        .map(|s| s.source)
                });

                let should_resample = match existing_source {
                    Some(CandleSource::RestClosed) => false,
                    Some(CandleSource::LiveOrResampled) => true,
                    None => {
                        self.active_higher_tfs
                            .get(&ticker_info)
                            .is_some_and(|tfs| tfs.contains(&tf))
                            && bucket == current_bucket
                    }
                };

                if !should_resample {
                    continue;
                }

                if let Some(resampled) = self.resampled_live_kline(ticker_info, tf, bucket) {
                    let next_gen = self.next_generation();
                    if let Some(entry) = self.entries.get_mut(&ticker_info) {
                        entry
                            .klines
                            .entry(tf)
                            .or_insert_with(|| DirectKlineSeries::new(next_gen))
                            .write_kline(resampled, CandleSource::LiveOrResampled);
                    }
                }
            }
        }
    }

    fn resampled_live_kline(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        bucket: UnixMs,
    ) -> Option<Kline> {
        let entry = self.entries.get(&ticker_info)?;
        let series_1m = entry.klines.get(&Timeframe::M1)?;

        let bucket_end = bucket.offset_by_timeframe(timeframe, 1);

        let mut resampler = KlineResampler::new(timeframe, bucket, bucket);
        for (_, stored) in series_1m.bars.range(bucket..bucket_end) {
            resampler.push(stored.kline);
        }

        resampler.finish().into_iter().next()
    }

    fn total_bytes(&self) -> usize {
        self.entries
            .values()
            .map(TickerEntry::approx_bytes)
            .sum::<usize>()
            + self.trades.bytes()
    }

    /// Apply memory limits after the caller updates active chart protection.
    pub fn enforce_budget(&mut self, keep: Option<TickerInfo>) {
        self.enforce_budget_with_limits(keep, MAX_STORE_BYTES, MAX_UNUSED_TRADE_BYTES);
    }

    pub fn enforce_high_water(&mut self, keep: Option<TickerInfo>) {
        if self.trades.unused_bytes > MAX_UNUSED_TRADE_BYTES + EMERGENCY_UNUSED_HEADROOM {
            self.enforce_budget(keep);
        }
    }

    fn enforce_budget_with_limits(
        &mut self,
        keep: Option<TickerInfo>,
        total_limit: usize,
        unused_limit: usize,
    ) {
        let before = self.trades.bytes();
        let mut total = self.total_bytes();
        self.trades.drop_unused(
            self.trades
                .unused_bytes
                .saturating_sub(unused_limit)
                .max(total.saturating_sub(total_limit)),
        );
        total -= before - self.trades.bytes();
        if total <= total_limit {
            return;
        }

        let mut candidates: Vec<_> = self
            .entries
            .iter()
            .filter(|(ticker, _)| Some(**ticker) != keep && !self.pinned.contains(*ticker))
            .map(|(&ticker, entry)| (entry.last_accessed, ticker))
            .collect();
        candidates.sort_unstable();
        for (_, ticker) in candidates {
            if total <= total_limit {
                break;
            }
            if let Some(entry) = self.entries.remove(&ticker) {
                total -= entry.approx_bytes();
            }
        }
    }
}

#[derive(Clone, Copy)]
pub struct DepthView<'a> {
    store: &'a TickerStore,
}

impl<'a> DepthView<'a> {
    pub fn new(store: &'a TickerStore) -> Self {
        Self { store }
    }

    pub fn depth(&self, subscription: DepthSubscription) -> Option<(Arc<Depth>, u64, UnixMs)> {
        self.store.depth(subscription)
    }
}

impl TickerStore {
    pub fn depth_view(&self) -> DepthView<'_> {
        DepthView::new(self)
    }
}

#[derive(Debug, Default)]
struct TickerEntry {
    klines: FxHashMap<Timeframe, DirectKlineSeries>,
    oi: FxHashMap<Timeframe, DirectOiSeries>,
    depths: FxHashMap<(StreamTicksize, PushFrequency), StoredDepth>,
    last_accessed: u64,
}

impl TickerEntry {
    fn approx_bytes(&self) -> usize {
        let kline_bytes: usize = self
            .klines
            .values()
            .map(|s| {
                s.bars.len() * std::mem::size_of::<StoredKline>()
                    + s.history
                        .get()
                        .map_or(0, |h| std::mem::size_of_val(h.as_ref()))
            })
            .sum();
        let oi_bytes: usize = self
            .oi
            .values()
            .map(|s| s.values.len() * (std::mem::size_of::<UnixMs>() + std::mem::size_of::<f64>()))
            .sum();
        let depth_bytes: usize = self
            .depths
            .values()
            .map(|stored| {
                (stored.depth.bids.len() + stored.depth.asks.len())
                    * std::mem::size_of::<(exchange::unit::Price, exchange::unit::qty::Qty)>()
            })
            .sum();

        kline_bytes + oi_bytes + depth_bytes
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

#[derive(Clone)]
pub struct Candles {
    pub generation: u64,
    pub revision: u64,
    historical: u64,
    history: Arc<[Kline]>,
    pub latest: Kline,
}
impl Candles {
    pub fn change(current: Option<&Self>, previous: Option<&Self>) -> CandleChange {
        use CandleChange::*;
        let (Some(new), Some(old)) = (current, previous) else {
            return if current.is_none() && previous.is_none() {
                Unchanged
            } else {
                Reindexed
            };
        };
        if new.generation != old.generation {
            return Reindexed;
        }
        if new.revision == old.revision {
            return Unchanged;
        }
        if Arc::ptr_eq(&new.history, &old.history) {
            return Open;
        }
        if new.historical > old.revision {
            return if new.aligned_with(old) {
                Corrected
            } else {
                Reindexed
            };
        }
        Appended(old.history.len())
    }

    pub fn range(&self, from: UnixMs, to: UnixMs) -> impl Iterator<Item = Kline> + '_ {
        (self.before(from)..self.before(to)).filter_map(|index| self.get(index).copied())
    }
    pub(crate) fn len(&self) -> usize {
        self.history.len() + 1
    }
    pub(crate) fn get(&self, i: usize) -> Option<&Kline> {
        if i == self.history.len() {
            Some(&self.latest)
        } else {
            self.history.get(i)
        }
    }
    pub(crate) fn before(&self, t: UnixMs) -> usize {
        if self.latest.time < t {
            self.len()
        } else {
            self.history.partition_point(|k| k.time < t)
        }
    }
    pub(crate) fn through(&self, t: UnixMs) -> usize {
        if self.latest.time <= t {
            self.len()
        } else {
            self.history.partition_point(|k| k.time <= t)
        }
    }
    pub(crate) fn at(&self, t: UnixMs) -> Option<&Kline> {
        self.get(self.before(t)).filter(|k| k.time == t)
    }
    pub(crate) fn aligned_with(&self, old: &Self) -> bool {
        self.generation == old.generation
            && self.len() >= old.len()
            && (Arc::ptr_eq(&self.history, &old.history)
                || self
                    .history
                    .iter()
                    .zip(old.history.iter())
                    .all(|(a, b)| a.time == b.time))
            && self
                .get(old.history.len())
                .is_some_and(|k| k.time == old.latest.time)
    }
}

#[derive(Debug)]
struct DirectKlineSeries {
    bars: BTreeMap<UnixMs, StoredKline>,
    history: std::sync::OnceLock<Arc<[Kline]>>,
    generation: u64,
    historical: u64,
    rev: u64,
}

impl DirectKlineSeries {
    fn new(generation: u64) -> Self {
        Self {
            bars: BTreeMap::new(),
            history: Default::default(),
            generation,
            historical: 0,
            rev: 0,
        }
    }

    fn missing_ranges(
        &self,
        timeframe: Timeframe,
        start: UnixMs,
        end: UnixMs,
    ) -> Vec<(UnixMs, UnixMs)> {
        missing_bucket_ranges(
            self.bars.range(start..end).map(|(time, _)| *time),
            timeframe,
            start,
            end,
        )
    }

    fn should_replace_kline(incoming: Kline, source: CandleSource, existing: StoredKline) -> bool {
        match (source, existing.source) {
            (CandleSource::RestClosed, CandleSource::LiveOrResampled) => true,
            (CandleSource::LiveOrResampled, CandleSource::RestClosed) => false,
            (CandleSource::RestClosed, CandleSource::RestClosed) => {
                incoming.volume.total() > existing.kline.volume.total()
            }
            (CandleSource::LiveOrResampled, CandleSource::LiveOrResampled) => {
                incoming != existing.kline
            }
        }
    }

    fn write_kline(&mut self, kline: Kline, source: CandleSource) -> bool {
        let incoming = StoredKline { kline, source };
        let previous = match self.bars.entry(kline.time) {
            Entry::Vacant(entry) => {
                entry.insert(incoming);
                None
            }
            Entry::Occupied(mut entry) => {
                let existing = *entry.get();
                if !Self::should_replace_kline(kline, source, existing) {
                    return false;
                }

                entry.insert(incoming);
                Some(existing.kline)
            }
        };

        if previous == Some(kline) {
            return false;
        }
        if previous.is_none() || self.bars.keys().next_back() != Some(&kline.time) {
            self.history.take();
        }
        self.rev = self.rev.wrapping_add(1);
        if self.bars.keys().next_back() != Some(&kline.time) {
            self.historical = self.rev;
        }
        true
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct DirectOiSeries {
    pub values: Arc<BTreeMap<UnixMs, f64>>,
    pub rev: u64,
}

impl DirectOiSeries {
    fn insert_batch(&mut self, series: &OpenInterestSeries) -> bool {
        let mut changed = false;
        for (&time, &value) in &series.values {
            if value.is_finite() && self.values.get(&time) != Some(&value) {
                Arc::make_mut(&mut self.values).insert(time, value);
                changed = true;
            }
        }

        changed
    }
}

const TRADE_MINUTE_BYTES: usize = 64;
