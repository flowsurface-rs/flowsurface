use crate::chart::kline::OpenInterestSeries;
use exchange::{
    Kline, PushFrequency, TickerInfo, Timeframe, Trade, UnixMs, Volume, adapter::StreamKind,
    adapter::StreamTicksize, depth::Depth,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::sync::Arc;

const MAX_STORE_BYTES: usize = 256 << 20;
const MAX_UNUSED_TRADE_BYTES: usize = 64 << 20;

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

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StoredKline {
    pub kline: Kline,
    pub source: CandleSource,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CandleChange {
    pub kline: Kline,
    pub previous: Option<Kline>,
}

/// Revision span of the last accepted candle write in one series. Lets pane
/// reconciliation prove a single tail append or edit without diffing payloads.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CandleWriteSpan {
    pub from_revision: u64,
    pub to_revision: u64,
    pub time: UnixMs,
    pub is_new_time: bool,
    pub previous: Option<Kline>,
}

#[derive(Debug)]
pub enum KlineLookup {
    Hit(Vec<Kline>),
    Partial {
        cached: Vec<Kline>,
        missing: Vec<(UnixMs, UnixMs)>,
    },
    Miss(UnixMs, UnixMs),
}

#[derive(Debug)]
pub struct KlineFetchPlan {
    pub missing: Vec<(UnixMs, UnixMs)>,
    pub missing_live_1m: Vec<(UnixMs, UnixMs)>,
}

/// Identity of the retained rows for one ticker.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TradeRevision(u64);

#[derive(Debug, Default)]
struct TradeChange {
    previous: TradeRevision,
    current: TradeRevision,
    minutes: BTreeSet<UnixMs>,
    appended_per_time: BTreeMap<UnixMs, usize>,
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
    rows: BTreeMap<UnixMs, Vec<Trade>>,
    attempted: Vec<(UnixMs, UnixMs)>,
    bytes: usize,
}

#[derive(Debug, Default)]
pub(crate) struct StoredTrades {
    minutes: FxHashMap<TickerInfo, BTreeMap<UnixMs, TradeMinute>>,
    bytes: usize,
    unused_bytes: usize,
    unused_minutes: BTreeSet<(UnixMs, TickerInfo)>,
    trade_interests: Vec<TradeInterest>,
    trade_budget_floor: Option<(UnixMs, TickerInfo)>,
    next_revision: u64,
    changes: FxHashMap<TickerInfo, TradeChange>,
    evicted_trade_ranges: FxHashMap<TickerInfo, CoveredRanges>,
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
        self.trade_budget_floor = None;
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
        self.changes
            .get(&ticker)
            .map_or(TradeRevision::default(), |change| change.current)
    }

    fn record_change(
        &mut self,
        ticker: TickerInfo,
        minutes: BTreeSet<UnixMs>,
        appended_per_time: BTreeMap<UnixMs, usize>,
    ) {
        if minutes.is_empty() {
            return;
        }
        self.next_revision += 1;
        let change = self.changes.entry(ticker).or_default();
        *change = TradeChange {
            previous: change.current,
            current: TradeRevision(self.next_revision),
            minutes,
            appended_per_time,
        };
    }

    fn bytes(&self) -> usize {
        self.bytes
    }

    fn collect_range(&self, ticker: TickerInfo, from: UnixMs, to: UnixMs, out: &mut Vec<Trade>) {
        if let Some(history) = self.minutes.get(&ticker) {
            out.extend(
                history
                    .range(from.floor_to(Timeframe::M1)..to)
                    .flat_map(|(_, block)| block.rows.range(from..to))
                    .flat_map(|(_, rows)| rows.iter().copied()),
            );
        }
    }
}

impl StoredTrades {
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
        let mut appended_per_time = BTreeMap::new();
        for trade in trades {
            let minute = trade.time.floor_to(Timeframe::M1);
            let unused = !self.is_protected(ticker, minute);
            let block = self.minute_mut(ticker, minute, unused);
            let mut bytes_before = 0;
            let group = block
                .rows
                .entry(trade.time)
                .and_modify(|group| {
                    bytes_before = trade_group_bytes(group);
                })
                .or_default();
            group.push(trade);
            let added_bytes = trade_group_bytes(group) - bytes_before;
            block.bytes += added_bytes;
            self.bytes += added_bytes;
            if unused {
                self.unused_bytes += added_bytes;
            }
            *appended_per_time.entry(trade.time).or_default() += 1;
        }
        let minutes = appended_per_time
            .keys()
            .map(|time| time.floor_to(Timeframe::M1))
            .collect();
        self.record_change(ticker, minutes, appended_per_time);
    }

    fn admits_minute(&self, ticker: TickerInfo, minute: UnixMs) -> bool {
        self.is_protected(ticker, minute)
            || self
                .minutes
                .get(&ticker)
                .is_some_and(|minutes| minutes.contains_key(&minute))
            || !self
                .trade_budget_floor
                .is_some_and(|floor| (minute, ticker) <= floor)
    }

    fn attempted_spans(&self, ticker: TickerInfo, minute: UnixMs) -> &[(UnixMs, UnixMs)] {
        self.minutes
            .get(&ticker)
            .and_then(|history| history.get(&minute))
            .map_or(&[][..], |block| block.attempted.as_slice())
    }

    fn insert_history(&mut self, ticker: TickerInfo, from: UnixMs, to: UnixMs, rows: Vec<Trade>) {
        let accepted: Vec<_> = rows
            .into_iter()
            .filter(|trade| {
                from <= trade.time && trade.time < to && {
                    let minute = trade.time.floor_to(Timeframe::M1);
                    if !self.admits_minute(ticker, minute) {
                        return false;
                    }
                    let attempted = self.attempted_spans(ticker, minute);
                    let index = attempted.partition_point(|&(_, stop)| stop <= trade.time);
                    attempted
                        .get(index)
                        .is_none_or(|&(start, _)| trade.time < start)
                }
            })
            .collect();
        self.append_trades(ticker, accepted);

        let mut cursor = from;
        while cursor < to {
            let minute = cursor.floor_to(Timeframe::M1);
            let end = minute.saturating_add(60_000).min(to);
            if self.admits_minute(ticker, minute) {
                let unused = !self.is_protected(ticker, minute);
                let block = self.minute_mut(ticker, minute, unused);
                let attempted = &mut block.attempted;
                if !attempted
                    .iter()
                    .any(|&(start, stop)| start <= cursor && stop >= end)
                {
                    let left = attempted.partition_point(|&(_, stop)| stop < cursor);
                    let right = attempted.partition_point(|&(start, _)| start <= end);
                    let range = if left < right {
                        (
                            cursor.min(attempted[left].0),
                            end.max(attempted[right - 1].1),
                        )
                    } else {
                        (cursor, end)
                    };
                    let before = attempted.capacity();
                    attempted.splice(left..right, [range]);
                    let added_bytes =
                        (attempted.capacity() - before) * std::mem::size_of::<(UnixMs, UnixMs)>();
                    block.bytes += added_bytes;
                    self.bytes += added_bytes;
                    if unused {
                        self.unused_bytes += added_bytes;
                    }
                }
            }
            cursor = end;
        }
    }

    fn drop_unused(&mut self, excess: usize) {
        let target = self.unused_bytes.saturating_sub(excess);
        if self.unused_bytes <= target {
            return;
        }

        let mut changed = FxHashMap::<_, BTreeSet<_>>::default();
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
                changed.entry(ticker).or_default().insert(minute);
            }
            self.evicted_trade_ranges
                .entry(ticker)
                .or_default()
                .record_trade_minute(minute);
            self.trade_budget_floor = self.trade_budget_floor.max(Some((minute, ticker)));
            self.bytes -= removed.bytes;
            self.unused_bytes -= removed.bytes;
        }
        for (ticker, minutes) in changed {
            self.record_change(ticker, minutes, BTreeMap::new());
        }
    }}

const TRADE_MINUTE_BYTES: usize = 64;

fn trade_group_bytes(trades: &Vec<Trade>) -> usize {
    64 + trades.capacity() * std::mem::size_of::<Trade>()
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

#[derive(Debug, Default)]
pub struct TickerStore {
    entries: FxHashMap<TickerInfo, TickerEntry>,
    pinned: FxHashSet<TickerInfo>,
    access_seq: u64,
    oi_seq: u64,
    depth_seq: u64,
    trades: StoredTrades,
    next_series_generation: u64,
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
        self.evict_lru(None);
    }

    pub fn is_pinned(&self, ticker_info: TickerInfo) -> bool {
        self.pinned.contains(&ticker_info)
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

    pub fn klines_in_range(
        &self,
        ticker: TickerInfo,
        timeframe: Timeframe,
        start: UnixMs,
        end: UnixMs,
    ) -> impl Iterator<Item = Kline> + '_ {
        self.kline_bars(ticker, timeframe)
            .into_iter()
            .flat_map(move |bars| bars.range(start..end.max(start)))
            .map(|(_, stored)| stored.kline)
    }

    pub fn kline_version(&self, ticker: TickerInfo, timeframe: Timeframe) -> Option<(u64, u64)> {
        let series = self.entries.get(&ticker)?.klines.get(&timeframe)?;
        Some((series.generation, series.rev))
    }

    pub fn kline_time_index(&self, ticker_info: TickerInfo, timeframe: Timeframe) -> &[UnixMs] {
        self.entries
            .get(&ticker_info)
            .and_then(|entry| entry.klines.get(&timeframe))
            .map_or(&[], |s| s.time_index.as_slice())
    }

    pub(crate) fn kline_index_snapshot(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
    ) -> Option<KlineIndexSnapshot> {
        let series = self.entries.get(&ticker_info)?.klines.get(&timeframe)?;
        Some(KlineIndexSnapshot {
            generation: series.generation,
            revision: series.rev,
            times: Arc::clone(&series.time_index),
        })
    }

    pub fn last_candle_write(
        &self,
        ticker: TickerInfo,
        timeframe: Timeframe,
    ) -> Option<CandleWriteSpan> {
        self.entries
            .get(&ticker)?
            .klines
            .get(&timeframe)?
            .last_write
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

    pub fn lookup_klines(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        from: UnixMs,
        to: UnixMs,
    ) -> KlineLookup {
        let start = from.floor_to(timeframe);
        let end = to.floor_to(timeframe);
        if start >= end {
            return KlineLookup::Hit(Vec::new());
        }

        let Some(entry) = self.entries.get(&ticker_info) else {
            return KlineLookup::Miss(start, end);
        };

        entry
            .klines
            .get(&timeframe)
            .map_or(KlineLookup::Miss(start, end), |series| {
                series.lookup(timeframe, start, end)
            })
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

    fn missing_live_1m_tail(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        to: UnixMs,
        now_1m: UnixMs,
    ) -> Vec<(UnixMs, UnixMs)> {
        if timeframe == Timeframe::M1 {
            return Vec::new();
        }

        let bucket_start = now_1m.floor_to(timeframe);
        if to < bucket_start || bucket_start >= now_1m {
            return Vec::new();
        }

        self.missing_kline_ranges(ticker_info, Timeframe::M1, bucket_start, now_1m)
    }

    pub fn incomplete_closed_kline_range(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        now: UnixMs,
    ) -> Option<(UnixMs, UnixMs)> {
        let current_bucket = now.floor_to(timeframe);
        let bars = self.kline_bars(ticker_info, timeframe)?;
        let (&start, bar) = bars.range(..current_bucket).next_back()?;
        if bar.source == CandleSource::RestClosed {
            return None;
        }
        let end = start.offset_by_timeframe(timeframe, 1);
        (!self
            .missing_kline_ranges(ticker_info, Timeframe::M1, start, end)
            .is_empty())
        .then_some((start, end))
    }

    pub fn plan_kline_fetch(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        from: UnixMs,
        to: UnixMs,
        now_1m: UnixMs,
    ) -> KlineFetchPlan {
        if from >= to {
            return KlineFetchPlan {
                missing: Vec::new(),
                missing_live_1m: Vec::new(),
            };
        }

        KlineFetchPlan {
            missing: self.missing_kline_ranges(ticker_info, timeframe, from, to),
            missing_live_1m: self.missing_live_1m_tail(ticker_info, timeframe, to, now_1m),
        }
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

        entry
            .klines
            .entry(timeframe)
            .or_insert_with(|| DirectKlineSeries::new(next_gen))
            .insert_batch(klines, CandleSource::RestClosed);

        self.evict_lru(Some(ticker_info));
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

        self.evict_lru(Some(ticker_info));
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

    /// The affected minutes when the caller observed the immediately preceding revision.
    pub fn changed_trade_minutes(
        &self,
        ticker: TickerInfo,
        applied: TradeRevision,
    ) -> Option<&BTreeSet<UnixMs>> {
        let change = self.trades.changes.get(&ticker)?;
        (change.previous == applied).then_some(&change.minutes)
    }

    /// Rows appended in the last change when it contained no evictions.
    pub(crate) fn appended_trades(
        &self,
        ticker: TickerInfo,
        applied: TradeRevision,
    ) -> Option<Vec<Trade>> {
        let change = self.trades.changes.get(&ticker)?;
        if change.previous != applied || change.appended_per_time.is_empty() {
            return None;
        }
        let minutes = self.trades.minutes.get(&ticker)?;
        Some(
            change
                .appended_per_time
                .iter()
                .flat_map(|(&time, &count)| {
                    let group = &minutes[&time.floor_to(Timeframe::M1)].rows[&time];
                    group[group.len() - count..].iter().copied()
                })
                .collect(),
        )
    }

    pub fn time_chart_trades(&self, ticker: TickerInfo) -> Vec<Trade> {
        self.time_chart_trades_in_range(ticker, UnixMs::ZERO, UnixMs::new(u64::MAX))
    }

    /// Retained trades in exactly the requested candle buckets.
    pub fn trades_in_buckets(
        &self,
        ticker: TickerInfo,
        buckets: &BTreeSet<UnixMs>,
        interval: Timeframe,
    ) -> Vec<Trade> {
        let mut trades = Vec::new();
        for &bucket in buckets {
            self.trades.collect_range(
                ticker,
                bucket,
                bucket.offset_by_timeframe(interval, 1),
                &mut trades,
            );
        }
        trades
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

    pub fn first_fetchable_trade_gap(
        &self,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
    ) -> Option<(UnixMs, UnixMs)> {
        self.first_trade_gap(ticker, from, to, |_| true)
    }

    /// Recover a previously retained minute even when its enclosing candle still has trades.
    pub fn first_evicted_trade_gap(
        &self,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
    ) -> Option<(UnixMs, UnixMs)> {
        let evicted = self.trades.evicted_trade_ranges.get(&ticker)?;
        let start = from.floor_to(Timeframe::M1);
        let index = evicted.ranges.partition_point(|&(_, last)| last < start);
        evicted.ranges[index..]
            .iter()
            .take_while(|&&(first, _)| first < to)
            .find_map(|&(first, last)| {
                self.first_trade_gap(
                    ticker,
                    from.max(first),
                    to.min(last.offset_by_timeframe(Timeframe::M1, 1)),
                    |minute| {
                        self.trades.is_protected(ticker, minute)
                            && self
                                .trades
                                .minutes
                                .get(&ticker)
                                .and_then(|minutes| minutes.get(&minute))
                                .is_none_or(|block| block.rows.is_empty())
                    },
                )
            })
    }

    fn first_trade_gap(
        &self,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
        eligible: impl Fn(UnixMs) -> bool,
    ) -> Option<(UnixMs, UnixMs)> {
        let mut cursor = from;
        let mut missing = None;
        while cursor < to {
            let minute = cursor.floor_to(Timeframe::M1);
            let end = minute.saturating_add(60_000).min(to);
            let covered = !eligible(minute) || !self.trades.admits_minute(ticker, minute);
            let attempted = self.trades.attempted_spans(ticker, minute);
            let span = attempted.iter().find(|&&(_, stop)| stop > cursor);
            let (stop, covered) = match span {
                _ if covered => (end, true),
                Some(&(start, _)) if cursor < start => (start.min(end), false),
                Some(&(_, stop)) => (stop.min(end), true),
                None => (end, false),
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

    pub fn push_trades(&mut self, ticker: TickerInfo, batch: &[Trade]) {
        if batch.is_empty() {
            return;
        }
        let seq = self.next_access();
        if let Some(entry) = self.entries.get_mut(&ticker) {
            entry.last_accessed = seq;
        }
        self.trades.append_trades(ticker, batch.iter().copied());
        self.evict_lru(Some(ticker));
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
        self.evict_lru(Some(subscription.ticker_info));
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

    pub fn insert_1m_backfill(
        &mut self,
        ticker_info: TickerInfo,
        bars: &[Kline],
        active_higher_tfs: &FxHashSet<Timeframe>,
        now: UnixMs,
    ) -> FxHashSet<(TickerInfo, Timeframe)> {
        let mut wakeups: FxHashSet<(TickerInfo, Timeframe)> = FxHashSet::default();
        if bars.is_empty() {
            return wakeups;
        }

        let seq = self.next_access();
        let next_gen = self.next_generation();
        let entry = self.entries.entry(ticker_info).or_default();
        entry.last_accessed = seq;

        let accepted_m1 = entry
            .klines
            .entry(Timeframe::M1)
            .or_insert_with(|| DirectKlineSeries::new(next_gen))
            .insert_batch(bars, CandleSource::RestClosed);

        if !accepted_m1.is_empty() {
            let accepted_times: Vec<UnixMs> = accepted_m1.iter().map(|c| c.kline.time).collect();
            wakeups.insert((ticker_info, Timeframe::M1));
            self.sync_higher_timeframes_from_1m(
                ticker_info,
                &accepted_times,
                active_higher_tfs,
                now,
                &mut wakeups,
            );
        }

        self.evict_lru(Some(ticker_info));
        wakeups
    }

    pub fn upsert_live_kline(
        &mut self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        kline: Kline,
        active_higher_tfs: &FxHashSet<Timeframe>,
        now: UnixMs,
    ) -> FxHashSet<(TickerInfo, Timeframe)> {
        let mut wakeups: FxHashSet<(TickerInfo, Timeframe)> = FxHashSet::default();
        let seq = self.next_access();
        let next_gen = self.next_generation();
        let entry = self.entries.entry(ticker_info).or_default();
        entry.last_accessed = seq;

        let change = entry
            .klines
            .entry(timeframe)
            .or_insert_with(|| DirectKlineSeries::new(next_gen))
            .write_kline(kline, CandleSource::LiveOrResampled);

        if change.is_some() {
            wakeups.insert((ticker_info, timeframe));
            if timeframe == Timeframe::M1 {
                self.sync_higher_timeframes_from_1m(
                    ticker_info,
                    &[kline.time],
                    active_higher_tfs,
                    now,
                    &mut wakeups,
                );
            }
        }

        self.evict_lru(Some(ticker_info));
        wakeups
    }

    fn sync_higher_timeframes_from_1m(
        &mut self,
        ticker_info: TickerInfo,
        accepted_1m_times: &[UnixMs],
        active_higher_tfs: &FxHashSet<Timeframe>,
        now: UnixMs,
        wakeups: &mut FxHashSet<(TickerInfo, Timeframe)>,
    ) {
        let mut higher_tfs: FxHashSet<Timeframe> = active_higher_tfs
            .iter()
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
                    None => active_higher_tfs.contains(&tf) && bucket == current_bucket,
                };

                if !should_resample {
                    continue;
                }

                if let Some(resampled) = self.resampled_live_kline(ticker_info, tf, bucket) {
                    let next_gen = self.next_generation();
                    if let Some(entry) = self.entries.get_mut(&ticker_info) {
                        let change = entry
                            .klines
                            .entry(tf)
                            .or_insert_with(|| DirectKlineSeries::new(next_gen))
                            .write_kline(resampled, CandleSource::LiveOrResampled);
                        if change.is_some() {
                            wakeups.insert((ticker_info, tf));
                        }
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
    fn evict_lru(&mut self, keep: Option<TickerInfo>) {
        let mut total_bytes: usize = self.entries.values().map(TickerEntry::approx_bytes).sum::<usize>() + self.trades.bytes();

        while total_bytes > MAX_STORE_BYTES {
            let victim = self
                .entries
                .iter()
                .filter(|(k, _)| Some(**k) != keep && !self.pinned.contains(*k))
                .min_by_key(|(_, entry)| entry.last_accessed)
                .map(|(k, _)| *k);

            let Some(victim) = victim else {
                break;
            };

            if let Some(removed) = self.entries.remove(&victim) {
                total_bytes = total_bytes.saturating_sub(removed.approx_bytes());
            }
        }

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
            .map(|s| s.bars.len() * std::mem::size_of::<StoredKline>())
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

#[derive(Debug, Default)]
struct CoveredRanges {
    ranges: Vec<(UnixMs, UnixMs)>,
}

impl CoveredRanges {
    fn add(&mut self, start: UnixMs, end: UnixMs, timeframe: Timeframe) {
        self.ranges.push((start, end));
        self.ranges.sort_by_key(|&(s, _)| s);

        let mut merged: Vec<(UnixMs, UnixMs)> = Vec::with_capacity(self.ranges.len());
        for (s, e) in self.ranges.drain(..) {
            if let Some(last) = merged.last_mut()
                && s <= last.1.offset_by_timeframe(timeframe, 1)
            {
                if e > last.1 {
                    last.1 = e;
                }
            } else {
                merged.push((s, e));
            }
        }
        self.ranges = merged;
    }

    fn record_trade_minute(&mut self, minute: UnixMs) {
        if let Some(last) = self.ranges.last_mut()
            && last.0 <= minute
            && minute <= last.1.saturating_add(60_000)
        {
            last.1 = last.1.max(minute);
        } else if !self.intersects_trade_minutes(minute, minute.saturating_add(60_000)) {
            self.add(minute, minute, Timeframe::M1);
        }
    }

    fn intersects_trade_minutes(&self, start: UnixMs, end: UnixMs) -> bool {
        let start = start.floor_to(Timeframe::M1);
        let index = self.ranges.partition_point(|&(_, last)| last < start);
        self.ranges
            .get(index)
            .is_some_and(|&(first, _)| first < end)
    }
    fn missing(&self, from: UnixMs, to: UnixMs) -> Vec<(UnixMs, UnixMs)> {
        let mut missing = Vec::new();
        let mut cursor = from;
        for &(c_start, c_end) in &self.ranges {
            if c_end < cursor {
                continue;
            }
            if c_start > to {
                break;
            }
            if c_start > cursor {
                missing.push((cursor, c_start));
            }
            if c_end >= to {
                cursor = to;
                break;
            }
            cursor = c_end;
        }
        if cursor < to {
            missing.push((cursor, to));
        }
        missing
    }
}

pub(crate) struct KlineIndexSnapshot {
    pub generation: u64,
    pub revision: u64,
    pub times: Arc<Vec<UnixMs>>,
}

#[derive(Debug)]
struct DirectKlineSeries {
    bars: BTreeMap<UnixMs, StoredKline>,
    time_index: Arc<Vec<UnixMs>>,
    generation: u64,
    rev: u64,
    last_write: Option<CandleWriteSpan>,
}

impl DirectKlineSeries {
    fn new(generation: u64) -> Self {
        Self {
            bars: BTreeMap::new(),
            time_index: Arc::new(Vec::new()),
            generation,
            rev: 0,
            last_write: None,
        }
    }

    fn insert_time_index_key(&mut self, time: UnixMs) {
        if self.time_index.last().is_none_or(|&last| time > last) {
            Arc::make_mut(&mut self.time_index).push(time);
            return;
        }
        if let Err(pos) = self.time_index.binary_search(&time) {
            Arc::make_mut(&mut self.time_index).insert(pos, time);
        }
    }

    fn insert_time_index_keys(&mut self, mut new_times: Vec<UnixMs>) {
        if new_times.is_empty() {
            return;
        }
        new_times.sort_unstable();
        new_times.dedup();

        if self
            .time_index
            .last()
            .is_none_or(|&last| new_times[0] > last)
        {
            Arc::make_mut(&mut self.time_index).extend(new_times);
            return;
        }

        let existing = &self.time_index;
        let mut merged = Vec::with_capacity(existing.len().saturating_add(new_times.len()));
        let (mut i, mut j) = (0, 0);
        while i < existing.len() && j < new_times.len() {
            match existing[i].cmp(&new_times[j]) {
                std::cmp::Ordering::Less => {
                    merged.push(existing[i]);
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    merged.push(new_times[j]);
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    merged.push(existing[i]);
                    i += 1;
                    j += 1;
                }
            }
        }
        merged.extend_from_slice(&existing[i..]);
        merged.extend_from_slice(&new_times[j..]);
        self.time_index = Arc::new(merged);
    }
    fn missing_ranges(
        &self,
        timeframe: Timeframe,
        start: UnixMs,
        end: UnixMs,
    ) -> Vec<(UnixMs, UnixMs)> {
        if start >= end {
            return Vec::new();
        }

        let mut missing = Vec::new();
        let mut cursor = start;
        for (&time, _) in self.bars.range(start..end) {
            let aligned = time.floor_to(timeframe);
            if aligned > cursor {
                missing.push((cursor, aligned));
            }
            let next = aligned.offset_by_timeframe(timeframe, 1).min(end);
            if next > cursor {
                cursor = next;
            }
        }
        if cursor < end {
            missing.push((cursor, end));
        }
        missing
    }

    fn lookup(&self, timeframe: Timeframe, start: UnixMs, end: UnixMs) -> KlineLookup {
        if start >= end {
            return KlineLookup::Hit(Vec::new());
        }

        let missing = self.missing_ranges(timeframe, start, end);
        let cached: Vec<Kline> = self
            .bars
            .range(start..end)
            .map(|(_, stored)| stored.kline)
            .collect();

        match (cached.is_empty(), missing.is_empty()) {
            (_, true) => KlineLookup::Hit(cached),
            (true, false) => KlineLookup::Miss(start, end),
            (false, false) => KlineLookup::Partial { cached, missing },
        }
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

    fn merge_kline(&mut self, kline: Kline, source: CandleSource) -> Option<CandleChange> {
        let incoming = StoredKline { kline, source };
        let previous = match self.bars.entry(kline.time) {
            Entry::Vacant(entry) => {
                entry.insert(incoming);
                None
            }
            Entry::Occupied(mut entry) => {
                let existing = *entry.get();
                if !Self::should_replace_kline(kline, source, existing) {
                    return None;
                }

                entry.insert(incoming);
                Some(existing.kline)
            }
        };

        if previous == Some(kline) {
            return None;
        }
        let from_revision = self.rev;
        self.rev = self.rev.wrapping_add(1);
        self.last_write = Some(CandleWriteSpan {
            from_revision,
            to_revision: self.rev,
            time: kline.time,
            is_new_time: previous.is_none(),
            previous,
        });
        Some(CandleChange { kline, previous })
    }

    fn write_kline(&mut self, kline: Kline, source: CandleSource) -> Option<CandleChange> {
        let change = self.merge_kline(kline, source)?;
        if change.previous.is_none() {
            self.insert_time_index_key(kline.time);
        }
        Some(change)
    }

    fn insert_batch(&mut self, klines: &[Kline], source: CandleSource) -> Vec<CandleChange> {
        let mut changes = Vec::new();
        let mut new_times = Vec::new();
        for &kline in klines {
            if let Some(change) = self.merge_kline(kline, source) {
                if change.previous.is_none() {
                    new_times.push(kline.time);
                }
                changes.push(change);
            }
        }
        self.insert_time_index_keys(new_times);
        changes
    }
}

#[derive(Debug, Default)]
struct DirectOiSeries {
    values: BTreeMap<UnixMs, f64>,
    rev: u64,
}

impl DirectOiSeries {
    fn insert_batch(&mut self, series: &OpenInterestSeries) -> bool {
        let mut changed = false;
        for (&time, &value) in &series.values {
            if value.is_finite() && self.values.insert(time, value) != Some(value) {
                changed = true;
            }
        }

        changed
    }
}
