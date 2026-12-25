use super::TickerStore;
use crate::chart::kline::{BarChange, OpenInterestSeries};
use exchange::{Kline, TickerInfo, Timeframe, UnixMs, Volume};
use rustc_hash::FxHashMap;
use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq)]
enum CandleSource {
    RestClosed,
    Live,
}

#[derive(Debug, Default)]
pub(super) struct StoredKlines(FxHashMap<Timeframe, DirectKlineSeries>);

impl StoredKlines {
    pub(super) fn approx_bytes(&self) -> usize {
        self.0
            .values()
            .map(|s| {
                s.bars.len() * std::mem::size_of::<StoredKline>()
                    + s.history
                        .get()
                        .map_or(0, |h| std::mem::size_of_val(h.as_ref()))
                    + s.all_bars
                        .get()
                        .map_or(0, |h| std::mem::size_of_val(h.as_ref()))
            })
            .sum()
    }
}

#[derive(Debug, Default)]
pub(super) struct StoredOi(FxHashMap<Timeframe, DirectOiSeries>);

impl StoredOi {
    pub(super) fn approx_bytes(&self) -> usize {
        self.0
            .values()
            .map(|s| s.values.len() * (std::mem::size_of::<UnixMs>() + std::mem::size_of::<f64>()))
            .sum()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct StoredKline {
    kline: Kline,
    source: CandleSource,
}

#[derive(Clone)]
pub struct Candles {
    pub generation: u64,
    pub revision: u64,
    corrected: u64,
    direct_len: usize,
    history: Arc<[Kline]>,
    pub latest: Kline,
}

impl Candles {
    fn timestamps(&self) -> impl Iterator<Item = UnixMs> {
        self.history
            .iter()
            .chain([&self.latest])
            .map(|bar| bar.time)
    }

    fn change_from(&self, old: &Self) -> BarChange {
        use BarChange::*;
        let remap = || BarChange::from_ordered_keys(old.timestamps(), self.timestamps());
        let last = old.history.len();
        if self.generation != old.generation
            || self.get(last).is_none_or(|bar| bar.time != old.latest.time)
        {
            return remap();
        }
        // REST may replace synthesized history without moving any candle.
        let mut corrected = self.corrected > old.revision;
        for i in old.direct_len.saturating_sub(1)..last {
            let previous = &old.history[i];
            let Some(current) = self.get(i) else {
                return remap();
            };
            if current.time != previous.time {
                return remap();
            }
            corrected |= current != previous;
        }
        if corrected {
            return Corrected;
        }
        if self.len() > old.len() {
            Appended(last)
        } else if self.latest != old.latest {
            Open
        } else {
            Unchanged
        }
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
}

#[derive(Debug)]
struct DirectKlineSeries {
    bars: BTreeMap<UnixMs, StoredKline>,
    history: OnceLock<Arc<[Kline]>>,
    all_bars: OnceLock<Arc<[Kline]>>,
    generation: u64,
    corrected: u64,
    rev: u64,
}

impl DirectKlineSeries {
    fn new(generation: u64) -> Self {
        Self {
            bars: BTreeMap::new(),
            history: OnceLock::new(),
            all_bars: OnceLock::new(),
            generation,
            corrected: 0,
            rev: 0,
        }
    }

    fn all_bars_slice(&self) -> Arc<[Kline]> {
        self.all_bars
            .get_or_init(|| self.bars.values().map(|bar| bar.kline).collect())
            .clone()
    }

    fn snapshot(&self) -> Option<Candles> {
        let latest = self.bars.last_key_value()?.1.kline;
        let history = self.history.get_or_init(|| {
            self.bars
                .values()
                .take(self.bars.len() - 1)
                .map(|bar| bar.kline)
                .collect()
        });
        Some(Candles {
            history: history.clone(),
            latest,
            generation: self.generation,
            revision: self.rev,
            corrected: self.corrected,
            direct_len: self.bars.len(),
        })
    }

    fn missing_ranges(
        &self,
        timeframe: Timeframe,
        start: UnixMs,
        end: UnixMs,
    ) -> Vec<(UnixMs, UnixMs)> {
        missing_bucket_ranges(
            self.bars
                .range(start..end)
                .filter(|(_, bar)| bar.source == CandleSource::RestClosed)
                .map(|(time, _)| *time),
            timeframe,
            start,
            end,
        )
    }

    fn should_replace_kline(incoming: Kline, source: CandleSource, existing: StoredKline) -> bool {
        match (source, existing.source) {
            (CandleSource::RestClosed, CandleSource::Live) => true,
            (CandleSource::Live, CandleSource::RestClosed) => false,
            _ => incoming != existing.kline,
        }
    }

    fn write_kline(&mut self, kline: Kline, source: CandleSource, rev: u64) -> bool {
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
        self.all_bars.take();
        if previous.is_none() || self.bars.keys().next_back() != Some(&kline.time) {
            self.history.take();
        }
        self.rev = rev;
        if self.bars.keys().next_back() != Some(&kline.time) {
            if previous.is_none() {
                self.generation = rev;
            } else {
                self.corrected = rev;
            }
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

impl TickerStore {
    pub fn trailing_kline_start(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        now: UnixMs,
    ) -> UnixMs {
        let current = now.floor_to(timeframe);
        let start = current.offset_by_timeframe(timeframe, -60);
        let Some(series) = self
            .entries
            .get(&ticker_info)
            .and_then(|entry| entry.klines.0.get(&timeframe))
        else {
            return current;
        };
        series
            .bars
            .range(start..current)
            .rev()
            .find(|(_, bar)| bar.source == CandleSource::RestClosed)
            .or_else(|| series.bars.first_key_value())
            .map_or(current, |(&time, _)| time.clamp(start, current))
    }

    pub fn refresh_candles(
        &self,
        ticker: TickerInfo,
        timeframe: Timeframe,
        cached: &mut Option<Candles>,
    ) -> BarChange {
        let version = cached.as_ref().map(|bars| (bars.generation, bars.revision));
        if self.kline_version(ticker, timeframe) == version {
            return BarChange::Unchanged;
        }
        let current = self.candles(ticker, timeframe);
        let change = match (&current, &*cached) {
            (Some(new), Some(old)) => new.change_from(old),
            _ => BarChange::Reset,
        };
        *cached = current;
        change
    }

    fn candle_sources(
        &self,
        ticker: TickerInfo,
        timeframe: Timeframe,
    ) -> (Option<&DirectKlineSeries>, Option<&DirectKlineSeries>) {
        let Some(entry) = self.entries.get(&ticker) else {
            return (None, None);
        };
        let series = |tf| entry.klines.0.get(&tf).filter(|s| !s.bars.is_empty());
        let direct = series(timeframe);
        if timeframe == Timeframe::M1 {
            return (direct, None);
        }
        let tail = series(Timeframe::M1).filter(|m1| match direct {
            Some(tf) => {
                let last = tf.bars.last_key_value().unwrap().0;
                m1.bars
                    .range(last.offset_by_timeframe(timeframe, 1)..)
                    .next()
                    .is_some()
            }
            None => has_synthesizable_trailing(m1, timeframe),
        });
        (direct, tail)
    }

    pub fn candles(&self, ticker: TickerInfo, timeframe: Timeframe) -> Option<Candles> {
        let (tf_series, tail) = self.candle_sources(ticker, timeframe);
        let (generation, revision) = candle_version(tf_series, tail)?;
        let Some(m1) = tail else {
            return tf_series?.snapshot();
        };
        let trailing = synthesize_trailing(tf_series, m1, timeframe);
        let Some((&latest, provisional)) = trailing.split_last() else {
            let mut direct = tf_series?.snapshot()?;
            direct.revision = revision;
            direct.generation = generation;
            return Some(direct);
        };
        let Some(tf) = tf_series else {
            return Some(Candles {
                generation,
                revision,
                corrected: 0,
                direct_len: 0,
                history: Arc::from(provisional),
                latest,
            });
        };
        let history = if provisional.is_empty() {
            tf.all_bars_slice()
        } else {
            tf.bars
                .values()
                .map(|bar| bar.kline)
                .chain(provisional.iter().copied())
                .collect()
        };
        Some(Candles {
            generation,
            revision,
            corrected: tf.corrected,
            direct_len: tf.bars.len(),
            history,
            latest,
        })
    }

    pub(crate) fn open_interest(
        &self,
        ticker: TickerInfo,
        timeframe: Timeframe,
    ) -> Option<DirectOiSeries> {
        self.entries.get(&ticker)?.oi.0.get(&timeframe).cloned()
    }

    fn kline_version(&self, ticker: TickerInfo, timeframe: Timeframe) -> Option<(u64, u64)> {
        let (direct, tail) = self.candle_sources(ticker, timeframe);
        candle_version(direct, tail)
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

        entry.klines.0.get(&timeframe).map_or_else(
            || vec![(start, end)],
            |series| series.missing_ranges(timeframe, start, end),
        )
    }

    pub fn uncovered_kline_ranges(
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

        let (direct, tail) = self.candle_sources(ticker_info, timeframe);
        let direct_times = direct
            .into_iter()
            .flat_map(|series| series.bars.range(start..end).map(|(&time, _)| time));
        let trailing = tail
            .map(|m1| synthesize_trailing(direct, m1, timeframe))
            .unwrap_or_default();
        let trailing_times = trailing
            .into_iter()
            .map(|bar| bar.time)
            .filter(|&time| time >= start && time < end);

        missing_bucket_ranges(direct_times.chain(trailing_times), timeframe, start, end)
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
            .and_then(|entry| entry.oi.0.get(&timeframe))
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

    pub fn insert_kline_batch(
        &mut self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        klines: &[Kline],
    ) {
        if klines.is_empty() {
            return;
        }

        let (entry, seq) = self.entry_mut(ticker_info);

        let series = entry
            .klines
            .0
            .entry(timeframe)
            .or_insert_with(|| DirectKlineSeries::new(seq));
        for &bar in klines {
            series.write_kline(bar, CandleSource::RestClosed, seq);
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

        let (entry, seq) = self.entry_mut(ticker_info);

        let oi = entry.oi.0.entry(timeframe).or_default();
        if oi.insert_batch(series) {
            oi.rev = seq;
        }
    }

    pub fn upsert_live_kline(
        &mut self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        kline: Kline,
    ) {
        let (entry, seq) = self.entry_mut(ticker_info);

        entry
            .klines
            .0
            .entry(timeframe)
            .or_insert_with(|| DirectKlineSeries::new(seq))
            .write_kline(kline, CandleSource::Live, seq);
    }
}

fn candle_version(
    direct: Option<&DirectKlineSeries>,
    tail: Option<&DirectKlineSeries>,
) -> Option<(u64, u64)> {
    let base = direct.or(tail)?;
    Some((
        tail.map_or(base.generation, |m1| base.generation.max(m1.generation)),
        tail.map_or(base.rev, |m1| base.rev.max(m1.rev)),
    ))
}

fn has_synthesizable_trailing(m1: &DirectKlineSeries, timeframe: Timeframe) -> bool {
    let mut minutes = m1.bars.keys().copied().peekable();
    while let Some(time) = minutes.next() {
        let bucket = time.floor_to(timeframe);
        let end = bucket.offset_by_timeframe(timeframe, 1);
        let mut contiguous = time == bucket;
        let mut expected = time.offset_by_timeframe(Timeframe::M1, 1);
        while let Some(next) = minutes.next_if(|&next| next < end) {
            contiguous &= next == expected;
            expected = next.offset_by_timeframe(Timeframe::M1, 1);
        }
        if contiguous && (expected == end || minutes.peek().is_none()) {
            return true;
        }
    }
    false
}

fn synthesize_trailing(
    tf_series: Option<&DirectKlineSeries>,
    m1: &DirectKlineSeries,
    timeframe: Timeframe,
) -> Vec<Kline> {
    let tail_start = tf_series
        .and_then(|tf| tf.bars.last_key_value())
        .map_or(UnixMs::ZERO, |(last, _)| {
            last.offset_by_timeframe(timeframe, 1)
        });
    let mut out = Vec::new();
    let mut minutes = m1.bars.range(tail_start..).peekable();
    while let Some((&time, stored)) = minutes.next() {
        let bucket = time.floor_to(timeframe);
        let end = bucket.offset_by_timeframe(timeframe, 1);
        let mut combined = stored.kline;
        let mut contiguous = time == bucket;
        let mut expected = time.offset_by_timeframe(Timeframe::M1, 1);
        while let Some((&next, stored)) = minutes.next_if(|&(&next, _)| next < end) {
            contiguous &= next == expected;
            expected = next.offset_by_timeframe(Timeframe::M1, 1);
            let bar = stored.kline;
            combined.high = combined.high.max(bar.high);
            combined.low = combined.low.min(bar.low);
            combined.close = bar.close;
            combined.volume = add_volume(combined.volume, bar.volume);
        }
        // Only the live preview may end early. Never commit a prefix when
        // the next bucket arrives before the missing minutes are repaired.
        if contiguous && (expected == end || minutes.peek().is_none()) {
            out.push(combined);
        }
    }
    out
}
