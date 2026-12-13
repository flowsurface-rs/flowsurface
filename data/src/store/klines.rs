use super::TickerStore;
use crate::chart::kline::OpenInterestSeries;
use exchange::{Kline, TickerInfo, Timeframe, UnixMs, Volume};
use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq)]
enum CandleSource {
    RestClosed,
    Live,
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
pub(super) struct StoredKline {
    pub(super) kline: Kline,
    source: CandleSource,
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
        let last = old.history.len();
        if new.get(last).is_none_or(|bar| bar.time != old.latest.time) {
            return Reindexed;
        }
        if new.historical > old.revision && new.history[..last] != *old.history {
            return if new.history[..last]
                .iter()
                .zip(old.history.iter())
                .all(|(a, b)| a.time == b.time)
            {
                Corrected
            } else {
                Reindexed
            };
        }
        if new.len() > old.len() {
            Appended(last)
        } else {
            Open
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
pub(super) struct DirectKlineSeries {
    pub(super) bars: BTreeMap<UnixMs, StoredKline>,
    pub(super) history: OnceLock<Arc<[Kline]>>,
    pub(super) all_bars: OnceLock<Arc<[Kline]>>,
    generation: u64,
    historical: u64,
    rev: u64,
}

impl DirectKlineSeries {
    fn new(generation: u64) -> Self {
        Self {
            bars: BTreeMap::new(),
            history: OnceLock::new(),
            all_bars: OnceLock::new(),
            generation,
            historical: 0,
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
            (CandleSource::RestClosed, CandleSource::Live) => true,
            (CandleSource::Live, CandleSource::RestClosed) => false,
            (CandleSource::RestClosed, CandleSource::RestClosed) => {
                incoming.volume.total() > existing.kline.volume.total()
            }
            (CandleSource::Live, CandleSource::Live) => incoming != existing.kline,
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
            self.historical = rev;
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
    pub fn latest_kline_time(
        &self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
    ) -> Option<UnixMs> {
        self.entries
            .get(&ticker_info)?
            .klines
            .get(&timeframe)?
            .bars
            .keys()
            .next_back()
            .copied()
    }

    pub(crate) fn refresh_candles(
        &self,
        ticker: TickerInfo,
        timeframe: Timeframe,
        cached: &mut Option<Candles>,
    ) -> CandleChange {
        let version = cached.as_ref().map(|bars| (bars.generation, bars.revision));
        if self.kline_version(ticker, timeframe) == version {
            return CandleChange::Unchanged;
        }
        let current = self.candles(ticker, timeframe);
        let change = Candles::change(current.as_ref(), cached.as_ref());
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
        let series = |tf| entry.klines.get(&tf).filter(|s| !s.bars.is_empty());
        let direct = series(timeframe);
        if timeframe == Timeframe::M1 {
            return (direct, None);
        }
        let tail = series(Timeframe::M1).filter(|m1| {
            direct.is_none_or(|tf| {
                let last = tf.bars.last_key_value().unwrap().0;
                m1.bars
                    .range(last.offset_by_timeframe(timeframe, 1)..)
                    .next()
                    .is_some()
            })
        });
        (direct, tail)
    }

    pub fn candles(&self, ticker: TickerInfo, timeframe: Timeframe) -> Option<Candles> {
        let (tf_series, tail) = self.candle_sources(ticker, timeframe);
        let Some(m1) = tail else {
            let mut direct = tf_series?.snapshot()?;
            // Closed REST bars can replace several previously synthesized buckets.
            if timeframe != Timeframe::M1 {
                direct.historical = direct.revision;
            }
            return Some(direct);
        };
        let trailing = synthesize_trailing(tf_series, m1, timeframe);
        if let Some(tf) = tf_series {
            let revision = tf.rev.max(m1.rev);
            let historical = if trailing.len() > 1 {
                tf.rev.max(m1.historical)
            } else {
                tf.rev
            };
            let (history, latest) = if trailing.len() == 1 {
                (tf.all_bars_slice(), trailing[0])
            } else {
                let history: Arc<[Kline]> = tf
                    .bars
                    .values()
                    .map(|bar| bar.kline)
                    .chain(trailing[..trailing.len() - 1].iter().copied())
                    .collect();
                (history, *trailing.last().expect("trailing non-empty"))
            };
            Some(Candles {
                generation: tf.generation,
                revision,
                historical,
                history,
                latest,
            })
        } else {
            Some(Candles {
                generation: m1.generation,
                revision: m1.rev,
                historical: m1.historical,
                history: Arc::from([]),
                latest: trailing[0],
            })
        }
    }

    pub(crate) fn open_interest(
        &self,
        ticker: TickerInfo,
        timeframe: Timeframe,
    ) -> Option<DirectOiSeries> {
        self.entries.get(&ticker)?.oi.get(&timeframe).cloned()
    }

    pub fn kline_version(&self, ticker: TickerInfo, timeframe: Timeframe) -> Option<(u64, u64)> {
        let (direct, tail) = self.candle_sources(ticker, timeframe);
        let base = direct.or(tail)?;
        Some((
            base.generation,
            tail.map_or(base.rev, |m1| base.rev.max(m1.rev)),
        ))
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
        let rev = self.next_kline_rev();
        let entry = self.entries.entry(ticker_info).or_default();
        entry.last_accessed = seq;

        let series = entry
            .klines
            .entry(timeframe)
            .or_insert_with(|| DirectKlineSeries::new(next_gen));
        for &bar in klines {
            series.write_kline(bar, CandleSource::RestClosed, rev);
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

    pub fn upsert_live_kline(
        &mut self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        kline: Kline,
    ) {
        let seq = self.next_access();
        let next_gen = self.next_generation();
        let rev = self.next_kline_rev();
        let entry = self.entries.entry(ticker_info).or_default();
        entry.last_accessed = seq;

        entry
            .klines
            .entry(timeframe)
            .or_insert_with(|| DirectKlineSeries::new(next_gen))
            .write_kline(kline, CandleSource::Live, rev);
    }
}

fn synthesize_trailing(
    tf_series: Option<&DirectKlineSeries>,
    m1: &DirectKlineSeries,
    timeframe: Timeframe,
) -> Vec<Kline> {
    let mut out = Vec::new();
    if let Some(last_closed) = tf_series.and_then(|tf| tf.bars.keys().next_back().copied()) {
        let tail_start = last_closed.offset_by_timeframe(timeframe, 1);
        let mut current_bucket: Option<UnixMs> = None;
        let mut acc: Option<Kline> = None;

        for (&time, stored) in m1.bars.range(tail_start..) {
            let bucket = time.floor_to(timeframe);
            if current_bucket == Some(bucket) {
                if let Some(current) = &mut acc {
                    current.high = current.high.max(stored.kline.high);
                    current.low = current.low.min(stored.kline.low);
                    current.close = stored.kline.close;
                    current.volume = add_volume(current.volume, stored.kline.volume);
                }
            } else {
                if let Some(finished) = acc.take() {
                    out.push(finished);
                }
                current_bucket = Some(bucket);
                acc = Some(Kline {
                    time: bucket,
                    ..stored.kline
                });
            }
        }
        if let Some(finished) = acc {
            out.push(finished);
        }
    } else if let Some(&m1_last) = m1.bars.keys().next_back() {
        let bucket = m1_last.floor_to(timeframe);
        let bucket_end = bucket.offset_by_timeframe(timeframe, 1);
        if let Some(resampled) = resample_bucket(
            bucket,
            m1.bars.range(bucket..bucket_end).map(|(_, s)| s.kline),
        ) {
            out.push(resampled);
        }
    }
    out
}
