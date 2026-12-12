use crate::chart::kline::OpenInterestSeries;
use exchange::{
    Kline, TickerInfo, Timeframe, Trade, UnixMs, Volume, depth::Depth, unit::price::Price,
    unit::qty::Qty,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::sync::Arc;

const MAX_STORE_BYTES: usize = 256 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DomainMask(u8);

impl DomainMask {
    pub const KLINES: Self = Self(1 << 0);
    pub const OPEN_INTEREST: Self = Self(1 << 1);
    pub const TRADES: Self = Self(1 << 2);
    pub const DEPTH: Self = Self(1 << 3);

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreChange {
    pub ticker: TickerInfo,
    pub domains: DomainMask,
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
pub enum OiLookup {
    Hit(OpenInterestSeries),
    Partial {
        cached: OpenInterestSeries,
        missing: Vec<(UnixMs, UnixMs)>,
    },
    Miss(UnixMs, UnixMs),
}

#[derive(Debug)]
pub struct DirectPlan {
    pub lookup: KlineLookup,
    pub missing_live_1m: Vec<(UnixMs, UnixMs)>,
}

#[derive(Debug)]
pub enum KlineFetchPlan {
    Direct(DirectPlan),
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

#[derive(Debug, Default)]
struct TradeMinute {
    rows: BTreeMap<UnixMs, Vec<Trade>>,
    bytes: usize,
}

#[derive(Debug, Default)]
pub(crate) struct StoredTrades {
    minutes: FxHashMap<TickerInfo, BTreeMap<UnixMs, TradeMinute>>,
    bytes: usize,
    next_revision: u64,
    changes: FxHashMap<TickerInfo, TradeChange>,
}

impl StoredTrades {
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
    fn minute_mut(&mut self, ticker: TickerInfo, minute: UnixMs) -> &mut TradeMinute {
        self.minutes
            .entry(ticker)
            .or_default()
            .entry(minute)
            .or_insert_with(|| {
                self.bytes += TRADE_MINUTE_BYTES;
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
            let block = self.minute_mut(ticker, minute);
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
            *appended_per_time.entry(trade.time).or_default() += 1;
        }
        let minutes = appended_per_time
            .keys()
            .map(|time| time.floor_to(Timeframe::M1))
            .collect();
        self.record_change(ticker, minutes, appended_per_time);
    }
}

const TRADE_MINUTE_BYTES: usize = 64;

fn trade_group_bytes(trades: &Vec<Trade>) -> usize {
    64 + trades.capacity() * std::mem::size_of::<Trade>()
}

#[derive(Debug, Clone)]
pub struct DepthSnapshot {
    pub depth: Arc<Depth>,
    pub updated_at: UnixMs,
    pub seq: u64,
}

impl DepthSnapshot {
    fn approx_bytes(&self) -> usize {
        (self.depth.bids.len() + self.depth.asks.len())
            * (std::mem::size_of::<Price>() + std::mem::size_of::<Qty>())
    }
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
    trades: StoredTrades,
}

impl TickerStore {
    fn next_access(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1);
        self.access_seq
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
    ) -> Option<&BTreeMap<UnixMs, Kline>> {
        let entry = self.entries.get(&ticker_info)?;
        match &entry.klines {
            TickerKlines::Direct(by_tf) => by_tf.get(&timeframe).map(|s| &s.bars),
        }
    }

    pub fn kline_rev(&self, ticker_info: TickerInfo, timeframe: Timeframe) -> u64 {
        self.entries
            .get(&ticker_info)
            .and_then(|entry| match &entry.klines {
                TickerKlines::Direct(by_tf) => by_tf.get(&timeframe).map(|s| s.rev),
            })
            .unwrap_or(0)
    }

    pub fn oi_rev(&self, ticker_info: TickerInfo, timeframe: Timeframe) -> u64 {
        self.entries
            .get(&ticker_info)
            .and_then(|entry| entry.oi.get(&timeframe).map(|s| s.rev))
            .unwrap_or(0)
    }

    pub fn oi_covered_range(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
    ) -> Option<(UnixMs, UnixMs)> {
        let series = self.entries.get(&ticker_info)?.oi.get(&timeframe)?;
        Some((
            *series.values.first_key_value()?.0,
            *series.values.last_key_value()?.0,
        ))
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

    pub fn depth_seq(&self, ticker_info: TickerInfo) -> u64 {
        self.entries
            .get(&ticker_info)
            .and_then(|entry| entry.depth.as_ref().map(|d| d.seq))
            .unwrap_or(0)
    }

    pub fn depth(&self, ticker_info: TickerInfo) -> Option<&DepthSnapshot> {
        self.entries
            .get(&ticker_info)
            .and_then(|entry| entry.depth.as_ref())
    }

    pub fn lookup_klines(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        from: UnixMs,
        to: UnixMs,
    ) -> KlineLookup {
        if from >= to {
            return KlineLookup::Hit(Vec::new());
        }

        let Some(entry) = self.entries.get(&ticker_info) else {
            return KlineLookup::Miss(from, to);
        };

        match &entry.klines {
            TickerKlines::Direct(by_timeframe) => by_timeframe
                .get(&timeframe)
                .map_or(KlineLookup::Miss(from, to), |series| {
                    series.lookup(from, to)
                }),
        }
    }

    pub fn lookup_oi(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        from: UnixMs,
        to: UnixMs,
    ) -> OiLookup {
        if from >= to {
            return OiLookup::Hit(OpenInterestSeries::default());
        }

        let Some(entry) = self.entries.get(&ticker_info) else {
            return OiLookup::Miss(from, to);
        };

        entry
            .oi
            .get(&timeframe)
            .map_or(OiLookup::Miss(from, to), |series| series.lookup(from, to))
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

        match self.lookup_klines(ticker_info, Timeframe::M1, bucket_start, now_1m) {
            KlineLookup::Hit(_) => Vec::new(),
            KlineLookup::Partial { missing, .. } => missing,
            KlineLookup::Miss(f, t) => vec![(f, t)],
        }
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
            return KlineFetchPlan::Direct(DirectPlan {
                lookup: KlineLookup::Hit(Vec::new()),
                missing_live_1m: Vec::new(),
            });
        }

        KlineFetchPlan::Direct(DirectPlan {
            lookup: self.lookup_klines(ticker_info, timeframe, from, to),
            missing_live_1m: self.missing_live_1m_tail(ticker_info, timeframe, to, now_1m),
        })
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
        let entry = self.entries.entry(ticker_info).or_default();
        entry.last_accessed = seq;

        match &mut entry.klines {
            TickerKlines::Direct(by_timeframe) => {
                by_timeframe
                    .entry(timeframe)
                    .or_default()
                    .insert_batch(timeframe, klines);
            }
        }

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

        entry
            .oi
            .entry(timeframe)
            .or_default()
            .insert_batch(timeframe, series);

        self.evict_lru(Some(ticker_info));
    }

    pub fn trade_revision(&self, ticker: TickerInfo) -> TradeRevision {
        self.trades.revision(ticker)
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

    pub fn set_depth(
        &mut self,
        ticker_info: TickerInfo,
        updated_at: UnixMs,
        depth: Arc<Depth>,
    ) -> u64 {
        let seq = self.next_access();
        let entry = self.entries.entry(ticker_info).or_default();
        entry.last_accessed = seq;

        let next_seq = entry.depth.as_ref().map_or(1, |d| d.seq.wrapping_add(1));
        entry.depth = Some(DepthSnapshot {
            depth,
            updated_at,
            seq: next_seq,
        });

        self.evict_lru(Some(ticker_info));
        next_seq
    }

    pub fn insert_tail_1m(&mut self, ticker_info: TickerInfo, bars: &[Kline]) {
        self.insert_kline_batch(ticker_info, Timeframe::M1, bars);
        if let Some(&last) = bars.last() {
            self.sync_higher_timeframes_from_1m(ticker_info, last.time);
        }
    }

    pub fn upsert_live_kline(
        &mut self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        kline: Kline,
    ) {
        let seq = self.next_access();
        let entry = self.entries.entry(ticker_info).or_default();
        entry.last_accessed = seq;

        match &mut entry.klines {
            TickerKlines::Direct(by_timeframe) => {
                by_timeframe
                    .entry(timeframe)
                    .or_default()
                    .upsert_live(timeframe, kline);
            }
        }

        if timeframe == Timeframe::M1 {
            self.sync_higher_timeframes_from_1m(ticker_info, kline.time);
        }
    }

    fn sync_higher_timeframes_from_1m(&mut self, ticker_info: TickerInfo, live_time: UnixMs) {
        let higher_tfs: Vec<Timeframe> = match self.entries.get(&ticker_info) {
            Some(entry) => match &entry.klines {
                TickerKlines::Direct(by_tf) => by_tf
                    .keys()
                    .copied()
                    .filter(|&tf| tf != Timeframe::M1)
                    .collect(),
            },
            None => return,
        };

        for tf in higher_tfs {
            if let Some(resampled) = self.resampled_live_kline(ticker_info, tf, live_time)
                && let Some(entry) = self.entries.get_mut(&ticker_info)
            {
                match &mut entry.klines {
                    TickerKlines::Direct(by_tf) => {
                        if let Some(series) = by_tf.get_mut(&tf) {
                            series.upsert_live(tf, resampled);
                        }
                    }
                }
            }
        }
    }

    pub fn resampled_live_kline(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        live_time: UnixMs,
    ) -> Option<Kline> {
        let entry = self.entries.get(&ticker_info)?;
        let series_1m = match &entry.klines {
            TickerKlines::Direct(by_timeframe) => by_timeframe.get(&Timeframe::M1)?,
        };

        let bucket = live_time.floor_to(timeframe);
        let bucket_end = bucket.offset_by_timeframe(timeframe, 1);

        let mut resampler = KlineResampler::new(timeframe, bucket, bucket);
        for (_, &bar) in series_1m.bars.range(bucket..bucket_end) {
            resampler.push(bar);
        }

        resampler.finish().into_iter().next()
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
    klines: TickerKlines,
    oi: FxHashMap<Timeframe, DirectOiSeries>,
    depth: Option<DepthSnapshot>,
    last_accessed: u64,
}

impl TickerEntry {
    fn approx_bytes(&self) -> usize {
        let kline_bytes = match &self.klines {
            TickerKlines::Direct(by_timeframe) => by_timeframe
                .values()
                .map(|s| s.bars.len() * std::mem::size_of::<Kline>())
                .sum::<usize>(),
        };
        let oi_bytes: usize = self
            .oi
            .values()
            .map(|s| s.values.len() * (std::mem::size_of::<UnixMs>() + std::mem::size_of::<f64>()))
            .sum();
        let depth_bytes = self.depth.as_ref().map_or(0, DepthSnapshot::approx_bytes);

        kline_bytes + oi_bytes + depth_bytes
    }
}

#[derive(Debug)]
enum TickerKlines {
    Direct(FxHashMap<Timeframe, DirectKlineSeries>),
}

impl Default for TickerKlines {
    fn default() -> Self {
        Self::Direct(FxHashMap::default())
    }
}

#[derive(Debug, Default)]
struct CoveredRanges {
    ranges: Vec<(UnixMs, UnixMs)>,
}

impl CoveredRanges {
    fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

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

#[derive(Debug, Default)]
struct DirectKlineSeries {
    bars: BTreeMap<UnixMs, Kline>,
    covered: CoveredRanges,
    rev: u64,
}

impl DirectKlineSeries {
    fn lookup(&self, from: UnixMs, to: UnixMs) -> KlineLookup {
        if from >= to {
            return KlineLookup::Hit(Vec::new());
        }

        if self.covered.is_empty() {
            return KlineLookup::Miss(from, to);
        }

        let missing = self.covered.missing(from, to);
        let cached: Vec<Kline> = self
            .bars
            .range(from..=to)
            .map(|(_, kline)| *kline)
            .collect();

        match (cached.is_empty(), missing.is_empty()) {
            (_, true) => KlineLookup::Hit(cached),
            (true, false) => KlineLookup::Miss(from, to),
            (false, false) => KlineLookup::Partial { cached, missing },
        }
    }

    fn insert_batch(&mut self, timeframe: Timeframe, klines: &[Kline]) {
        let mut min_time: Option<UnixMs> = None;
        let mut max_time: Option<UnixMs> = None;

        for &kline in klines {
            min_time = Some(min_time.map_or(kline.time, |m| m.min(kline.time)));
            max_time = Some(max_time.map_or(kline.time, |m| m.max(kline.time)));

            match self.bars.entry(kline.time) {
                Entry::Vacant(entry) => {
                    entry.insert(kline);
                }
                Entry::Occupied(mut entry) => {
                    if kline.volume.total() > entry.get().volume.total() {
                        *entry.get_mut() = kline;
                    }
                }
            }
        }

        if let (Some(start), Some(end)) = (min_time, max_time) {
            self.covered.add(start, end, timeframe);
            self.rev = self.rev.wrapping_add(1);
        }
    }

    fn upsert_live(&mut self, timeframe: Timeframe, kline: Kline) {
        self.bars.insert(kline.time, kline);
        self.covered.add(kline.time, kline.time, timeframe);
        self.rev = self.rev.wrapping_add(1);
    }
}

#[derive(Debug, Default)]
struct DirectOiSeries {
    values: BTreeMap<UnixMs, f64>,
    covered: CoveredRanges,
    rev: u64,
}

impl DirectOiSeries {
    fn lookup(&self, from: UnixMs, to: UnixMs) -> OiLookup {
        if from >= to {
            return OiLookup::Hit(OpenInterestSeries::default());
        }

        if self.covered.is_empty() {
            return OiLookup::Miss(from, to);
        }

        let missing = self.covered.missing(from, to);
        let cached =
            OpenInterestSeries::from_points(self.values.range(from..=to).map(|(&t, &v)| (t, v)));

        match (cached.is_empty(), missing.is_empty()) {
            (_, true) => OiLookup::Hit(cached),
            (true, false) => OiLookup::Miss(from, to),
            (false, false) => OiLookup::Partial { cached, missing },
        }
    }

    fn insert_batch(&mut self, timeframe: Timeframe, series: &OpenInterestSeries) {
        let mut min_time: Option<UnixMs> = None;
        let mut max_time: Option<UnixMs> = None;

        for (&time, &value) in &series.values {
            if value.is_finite() {
                min_time = Some(min_time.map_or(time, |m| m.min(time)));
                max_time = Some(max_time.map_or(time, |m| m.max(time)));
                self.values.insert(time, value);
            }
        }

        if let (Some(start), Some(end)) = (min_time, max_time) {
            self.covered.add(start, end, timeframe);
            self.rev = self.rev.wrapping_add(1);
        }
    }
}
