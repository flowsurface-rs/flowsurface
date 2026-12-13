use super::TickerStore;
use crate::chart::kline::OpenInterestSeries;
use exchange::{Kline, TickerInfo, Timeframe, UnixMs, Volume};
use rustc_hash::FxHashSet;
use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CandleSource {
    RestClosed,
    LiveOrResampled,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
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
        if new.historical > old.revision {
            return if new.aligned_with(old) {
                Corrected
            } else {
                Reindexed
            };
        }
        if new.latest.time == old.latest.time {
            Open
        } else {
            Appended(old.history.len())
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

    pub(crate) fn aligned_with(&self, old: &Self) -> bool {
        self.generation == old.generation
            && self.len() >= old.len()
            && self
                .history
                .iter()
                .zip(old.history.iter())
                .all(|(a, b)| a.time == b.time)
            && self
                .get(old.history.len())
                .is_some_and(|k| k.time == old.latest.time)
    }
}

#[derive(Debug)]
pub(super) struct DirectKlineSeries {
    pub(super) bars: BTreeMap<UnixMs, StoredKline>,
    pub(super) history: std::sync::OnceLock<Arc<[Kline]>>,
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
            historical: self.historical,
        })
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

fn resample_bucket(bucket: UnixMs, bars_1m: impl Iterator<Item = Kline>) -> Option<Kline> {
    let mut acc: Option<Kline> = None;
    for bar in bars_1m {
        match &mut acc {
            Some(current) => {
                current.high = current.high.max(bar.high);
                current.low = current.low.min(bar.low);
                current.close = bar.close;
                current.volume = add_volume(current.volume, bar.volume);
            }
            None => {
                acc = Some(Kline {
                    time: bucket,
                    ..bar
                });
            }
        }
    }
    acc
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
        self.entries
            .get(&ticker)?
            .klines
            .get(&timeframe)?
            .snapshot()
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

        resample_bucket(
            bucket,
            series_1m
                .bars
                .range(bucket..bucket_end)
                .map(|(_, stored)| stored.kline),
        )
    }
}
