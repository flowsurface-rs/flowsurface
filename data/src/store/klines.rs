use super::TickerStore;
use crate::chart::kline::{BarChange, OpenInterestSeries};
use exchange::{Kline, TickerInfo, Timeframe, UnixMs, Volume};
use rustc_hash::FxHashMap;
use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::{Arc, OnceLock};

const LIVE_BRIDGE_BARS: i64 = 2;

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

type Window = (UnixMs, UnixMs);

#[derive(Debug, Default, Clone)]
struct Coverage(Vec<Window>);

impl Coverage {
    fn include(&mut self, (mut from, mut to): Window) -> bool {
        if from >= to {
            return false;
        }
        let first = self.0.partition_point(|&(_, end)| end < from);
        let last = self.0.partition_point(|&(start, _)| start <= to);
        if first < last {
            if self.0[first].0 <= from && self.0[first].1 >= to {
                return false;
            }
            from = from.min(self.0[first].0);
            to = to.max(self.0[last - 1].1);
        }
        self.0.splice(first..last, [(from, to)]);
        true
    }
    fn containing(&self, target: UnixMs) -> Option<Window> {
        self.0
            .get(self.0.partition_point(|&(_, end)| end <= target))
            .copied()
            .filter(|&(start, _)| start <= target)
    }

    fn last_before(&self, target: UnixMs) -> Option<Window> {
        self.0
            .partition_point(|&(_, end)| end <= target)
            .checked_sub(1)
            .map(|i| self.0[i])
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CandleSelection {
    #[default]
    Live,
    Historical(UnixMs),
    Within(UnixMs, UnixMs),
}

#[derive(Clone)]
pub struct Candles {
    selection: CandleSelection,
    bounds: Window,
    indices: std::ops::Range<usize>,
    pub generation: u64,
    pub revision: u64,
    corrected: u64,
    direct_len: usize,
    history: Arc<[Kline]>,
    pub latest: Kline,
}

impl Candles {
    pub fn bounds(&self) -> Window {
        self.bounds
    }
    pub(crate) fn trade_bounds(&self) -> Window {
        match self.selection {
            CandleSelection::Live => (self.bounds.0, UnixMs::new(u64::MAX)),
            _ => self.bounds,
        }
    }

    fn history(&self) -> &[Kline] {
        &self.history[self.indices.clone()]
    }

    fn timestamps(&self) -> impl Iterator<Item = UnixMs> {
        self.history()
            .iter()
            .chain([&self.latest])
            .map(|bar| bar.time)
    }

    fn change_from(&self, old: &Self) -> BarChange {
        use BarChange::*;
        let remap = || BarChange::from_ordered_keys(old.timestamps(), self.timestamps());
        let last = old.history().len();
        if self.bounds.0 >= old.bounds.1 || old.bounds.0 >= self.bounds.1 {
            return Reset;
        }
        if self.generation != old.generation
            && self.history() == old.history()
            && self.latest == old.latest
        {
            return Unchanged;
        }
        if self.generation != old.generation
            || self.get(last).is_none_or(|bar| bar.time != old.latest.time)
        {
            return remap();
        }
        // REST may replace synthesized history without moving any candle.
        let mut corrected = self.corrected > old.revision && self.history() != old.history();
        for i in old.direct_len.saturating_sub(1)..last {
            let previous = &old.history()[i];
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
        // Joining an older view to a cached run needs background replay.
        if self.len() > old.len() + 1 && matches!(self.selection, CandleSelection::Historical(_)) {
            return remap();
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
        self.history().len() + 1
    }

    pub(crate) fn get(&self, i: usize) -> Option<&Kline> {
        if i == self.history().len() {
            Some(&self.latest)
        } else {
            self.history().get(i)
        }
    }

    pub(crate) fn before(&self, t: UnixMs) -> usize {
        if self.latest.time < t {
            self.len()
        } else {
            self.history().partition_point(|k| k.time < t)
        }
    }

    pub(crate) fn through(&self, t: UnixMs) -> usize {
        if self.latest.time <= t {
            self.len()
        } else {
            self.history().partition_point(|k| k.time <= t)
        }
    }

    pub(crate) fn at(&self, t: UnixMs) -> Option<&Kline> {
        self.get(self.before(t)).filter(|k| k.time == t)
    }
}

#[derive(Debug)]
struct DirectKlineSeries {
    coverage: Coverage,
    live_end: Option<UnixMs>,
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
            coverage: Coverage::default(),
            live_end: None,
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
            selection: CandleSelection::Live,
            indices: 0..history.len(),
            bounds: (UnixMs::ZERO, UnixMs::new(u64::MAX)),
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
        selection: CandleSelection,
        cached: &mut Option<Candles>,
    ) -> BarChange {
        let version = cached.as_ref().map(|bars| (bars.generation, bars.revision));
        if self.kline_version(ticker, timeframe) == version
            && cached
                .as_ref()
                .is_none_or(|bars| bars.selection == selection)
        {
            return BarChange::Unchanged;
        }
        let current = self.candles(ticker, timeframe, selection);
        let change = match (&current, &*cached) {
            (Some(new), Some(old)) => new.change_from(old),
            (None, None) => BarChange::Unchanged,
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

    pub fn candles(
        &self,
        ticker: TickerInfo,
        timeframe: Timeframe,
        selection: CandleSelection,
    ) -> Option<Candles> {
        let (direct, tail) = self.candle_sources(ticker, timeframe);
        let mut bars = Self::snapshot(direct, tail, timeframe)?;
        let mut coverage = direct.map_or_else(
            || std::borrow::Cow::Owned(Coverage::default()),
            |s| std::borrow::Cow::Borrowed(&s.coverage),
        );
        let mut prev_tail: Option<(UnixMs, UnixMs)> = None;
        for i in bars.direct_len..bars.len() {
            let t = bars.get(i)?.time;
            let end = t.offset_by_timeframe(timeframe, 1);
            let from = if i == bars.direct_len {
                if let Some(series) = direct {
                    if let Some(prev) = series.live_end
                        && prev < t
                        && prev.offset_by_timeframe(timeframe, LIVE_BRIDGE_BARS) >= t
                    {
                        prev
                    } else if series.live_end.is_none()
                        && let Some((_, prev_end)) = coverage.last_before(t)
                        && prev_end < t
                        && prev_end.offset_by_timeframe(timeframe, 1) >= t
                    {
                        prev_end
                    } else {
                        t
                    }
                } else {
                    t
                }
            } else if let Some((prev_t, prev_end)) = prev_tail
                && prev_end < t
                && tail
                    .is_some_and(|m1| m1.coverage.containing(prev_t) == m1.coverage.containing(t))
            {
                prev_end
            } else {
                t
            };
            coverage.to_mut().include((from, end));
            prev_tail = Some((t, end));
        }
        let (from, to) = match selection {
            CandleSelection::Live => coverage.containing(bars.latest.time)?,
            CandleSelection::Historical(t) => coverage.containing(t)?,
            CandleSelection::Within(from, to) => (from, to),
        };
        let start = bars.before(from);
        let end = bars.before(to);
        if start >= end {
            return None;
        }
        bars.latest = *bars.get(end - 1)?;
        bars.indices = start..end - 1;
        bars.direct_len = bars.direct_len.min(end).saturating_sub(start);
        bars.bounds = (from, to);
        bars.selection = selection;
        Some(bars)
    }

    pub fn candle_in_window(
        &self,
        ticker: TickerInfo,
        timeframe: Timeframe,
        from: UnixMs,
        to: UnixMs,
    ) -> Option<UnixMs> {
        let series = self.entries.get(&ticker)?.klines.0.get(&timeframe)?;
        series.bars.range(from..to).next().map(|(&time, _)| time)
    }

    pub fn has_candle(&self, ticker: TickerInfo, timeframe: Timeframe, target: UnixMs) -> bool {
        if self
            .candle_in_window(
                ticker,
                timeframe,
                target,
                target.offset_by_timeframe(timeframe, 1),
            )
            .is_some()
        {
            return true;
        }
        // Historical jumps must survive the live tail being replaced by direct candles.
        timeframe != Timeframe::M1
            && target == UnixMs::now().floor_to(timeframe)
            && self
                .candles(ticker, timeframe, CandleSelection::Live)
                .is_some_and(|bars| bars.latest.time == target)
    }

    fn snapshot(
        tf_series: Option<&DirectKlineSeries>,
        tail: Option<&DirectKlineSeries>,
        timeframe: Timeframe,
    ) -> Option<Candles> {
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
                indices: 0..provisional.len(),
                bounds: (UnixMs::ZERO, UnixMs::new(u64::MAX)),
                selection: CandleSelection::Live,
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
            indices: 0..history.len(),
            bounds: (UnixMs::ZERO, UnixMs::new(u64::MAX)),
            selection: CandleSelection::Live,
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

    pub fn insert_kline_page(
        &mut self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        page: Window,
        klines: &[Kline],
    ) {
        let (entry, seq) = self.entry_mut(ticker_info);

        let series = entry
            .klines
            .0
            .entry(timeframe)
            .or_insert_with(|| DirectKlineSeries::new(seq));
        let mut changed = series.coverage.include(page);
        if let Some(live_end) = series.live_end
            && page.1 < live_end
            && let Some((live_start, _)) = series.coverage.containing(live_end.saturating_sub(1))
            && page.1 < live_start
            && page.1.offset_by_timeframe(timeframe, 1) >= live_start
        {
            changed |= series.coverage.include((page.1, live_start));
        }
        if changed {
            series.rev = seq;
        }
        for &bar in klines {
            if bar.time < page.0 || bar.time >= page.1 {
                continue;
            }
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

        let series = entry
            .klines
            .0
            .entry(timeframe)
            .or_insert_with(|| DirectKlineSeries::new(seq));
        let end = kline.time.offset_by_timeframe(timeframe, 1);
        let bridged_live = series
            .live_end
            .filter(|&prev| prev.offset_by_timeframe(timeframe, LIVE_BRIDGE_BARS) >= kline.time);
        let from = if let Some(prev) = bridged_live {
            if prev < kline.time { prev } else { kline.time }
        } else if let Some((_, prev_end)) = series.coverage.last_before(kline.time)
            && prev_end.offset_by_timeframe(timeframe, 1) >= kline.time
        {
            prev_end
        } else {
            kline.time
        };
        series.coverage.include((from, end));
        series.live_end = Some(bridged_live.map_or(end, |prev| prev.max(end)));
        series.write_kline(kline, CandleSource::Live, seq);
    }

    pub(super) fn break_live_kline_coverage(&mut self, ticker: TickerInfo, timeframe: Timeframe) {
        if let Some(series) = self
            .entries
            .get_mut(&ticker)
            .and_then(|entry| entry.klines.0.get_mut(&timeframe))
        {
            series.live_end = None;
        }
    }

    pub fn retain_live_kline_streams(
        &mut self,
        active: &rustc_hash::FxHashSet<(TickerInfo, Timeframe)>,
    ) {
        for (&ticker, entry) in &mut self.entries {
            for (&timeframe, series) in &mut entry.klines.0 {
                if !active.contains(&(ticker, timeframe)) {
                    series.live_end = None;
                }
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chart::{
        Basis,
        kline::{DataRequirements, KlineData},
    };
    use exchange::TickMultiplier;

    fn ticker() -> TickerInfo {
        TickerInfo::new(
            exchange::Ticker::new("BTCUSDT", exchange::adapter::Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }
    fn time(n: u64) -> UnixMs {
        UnixMs::new(n * 60_000)
    }
    fn bar(n: u64) -> exchange::Kline {
        let price = 100. + (n % 100) as f64;
        exchange::Kline::new(
            time(n),
            price,
            price + 1.,
            price - 1.,
            price,
            exchange::Volume::TotalOnly(exchange::unit::Qty::from_f64(1.)),
            ticker().min_ticksize,
        )
    }

    #[test]
    fn only_completed_pages_connect_sparse_history() {
        let mut store = TickerStore::default();
        let tf = Timeframe::M1;
        let mut view = None;
        store.insert_kline_page(ticker(), tf, (time(60), time(90)), &[bar(61), bar(89)]);
        store.refresh_candles(ticker(), tf, CandleSelection::Live, &mut view);
        store.insert_kline_page(ticker(), tf, (time(0), time(20)), &[bar(0), bar(19)]);
        assert_eq!(
            store.refresh_candles(ticker(), tf, CandleSelection::Live, &mut view),
            BarChange::Unchanged
        );
        store.insert_kline_page(ticker(), tf, (time(40), time(60)), &[]);
        assert_eq!(
            store
                .candles(ticker(), tf, CandleSelection::Live)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            store.refresh_candles(
                ticker(),
                tf,
                CandleSelection::Historical(time(19)),
                &mut view
            ),
            BarChange::Reset
        );
        assert_eq!(view.as_ref().unwrap().latest.time, time(19));
        store.insert_kline_page(ticker(), tf, (time(20), time(41)), &[]);
        assert_eq!(
            store
                .candles(ticker(), tf, CandleSelection::Live)
                .unwrap()
                .len(),
            4
        );
        assert!(
            !store
                .missing_kline_ranges(ticker(), tf, time(20), time(40))
                .is_empty()
        );
    }

    #[test]
    fn synthesis_keeps_disconnected_minutes_separate() {
        let mut store = TickerStore::default();
        for n in [0, 600] {
            store.insert_kline_page(
                ticker(),
                Timeframe::M1,
                (time(n), time(n + 10)),
                &(n..n + 10).map(bar).collect::<Vec<_>>(),
            );
        }
        let tf = Timeframe::M5;
        let live = store.candles(ticker(), tf, CandleSelection::Live).unwrap();
        assert_eq!(live.len(), 2);
        assert_eq!(live.get(0).unwrap().time, time(600));
        let old = store
            .candles(ticker(), tf, CandleSelection::Historical(time(0)))
            .unwrap();
        assert_eq!(old.latest.time, time(5));
    }

    #[test]
    fn shared_fetch_keeps_live_replay_isolated_until_the_bridge_arrives() {
        let mut store = TickerStore::default();
        let tf = Timeframe::M1;
        let basis = Basis::Time(tf);
        let mut pane = KlineData::new(ticker(), TickMultiplier(1));
        pane.add_ticker(ticker(), basis);
        let page = |store: &mut TickerStore, from, to| {
            store.insert_kline_page(
                ticker(),
                tf,
                (time(from), time(to)),
                &(from..to).map(bar).collect::<Vec<_>>(),
            )
        };
        page(&mut store, 120, 130);
        let refresh = |pane: &mut KlineData, store: &TickerStore| {
            pane.refresh(store, basis, DataRequirements::default())
        };
        refresh(&mut pane, &store);
        let live = pane.committed_indicator_frames(basis, false);
        page(&mut store, 0, 10);
        assert_eq!(
            refresh(&mut pane, &store).base.candles,
            BarChange::Unchanged
        );
        assert_eq!(pane.committed_indicator_frames(basis, false), live);
        pane.select_history(Some(time(5)));
        assert_eq!(refresh(&mut pane, &store).base.candles, BarChange::Reset);
        assert_eq!(pane.committed_indicator_frames(basis, false)[0].time, 0);
        store.upsert_live_kline(ticker(), tf, bar(130));
        assert_eq!(
            refresh(&mut pane, &store).base.candles,
            BarChange::Unchanged
        );
        page(&mut store, 10, 120);
        assert!(refresh(&mut pane, &store).base.candles.historical());
        let joined = pane.committed_indicator_frames(basis, false);
        let mut complete = TickerStore::default();
        page(&mut complete, 0, 131);
        pane.select_history(None);
        refresh(&mut pane, &complete);
        let expected = pane.committed_indicator_frames(basis, false);
        assert_eq!(joined.len(), 130);
        assert_eq!(joined, expected);
        let script=indicator_engine::compile(r#"language(1)
indicator("Replay", id = "test.replay", max_bars_back = 5)
format(precision = "base_ticker_min_tick")
state total = 0.0
total := total + chart.close
plot(total, id = "sum")
plot(ta.sma(chart.close, 3), id = "rolling")
plot(ta.avwap(chart.close, chart.volume, "Week"), id = "anchor")
if bar_index == 0 {
    region(id = "zone", key = 1, left_index = 0, right_index = 0, upper = chart.high, lower = chart.low, persistent = true, extend_right = true)
}"#,"replay.ind").unwrap();
        let run = |frames: &[indicator_engine::IndicatorFrame]| {
            let mut runtime = script
                .instantiate_with_limits(
                    Default::default(),
                    indicator_engine::RuntimeLimits::untrusted(),
                )
                .unwrap();
            frames
                .iter()
                .map(|frame| runtime.evaluate_closed(frame.clone()).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(run(&joined), run(&expected));
        assert_ne!(run(&live)[0].region_updates, run(&joined)[0].region_updates);
    }
}
