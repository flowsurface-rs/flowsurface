use super::viewport::{BarUnitWindow, TickIndex, XAxis};
use crate::TickerStore;
use crate::aggr::ticks::{TickAccumulation, TickAggr};
use crate::chart::Basis;
use crate::chart::kline::IndicatorUpdateScope;
use crate::chart::kline::footprint::{ClusterKind, KlineTrades};
use crate::chart::kline::poc::{NPoc, NakedPocIndex, PocFillAt, PocLineTracker, PointOfControl};
pub use crate::chart::kline::studies::big_trades::BigTradeEntry;
use crate::chart::kline::studies::big_trades::BigTradesCache;
use crate::chart::kline::studies::volume_profile::{
    AnchoredProfileDistribution, ProfileAccumulator, ProfileDistribution, ProfileLevel,
};
use crate::chart::kline::{LineStrokeStyle, MAX_LINE_WIDTH, MIN_LINE_WIDTH};
use crate::config::theme::{ThemeAccent, ThemeColor, ThemeColorRole, ThemeColorShade};
use crate::store::{KlineIndexSnapshot, StoredKline, TradeRevision};
use exchange::{
    Kline, TickerInfo, Timeframe, Trade, UnixMs,
    unit::{Price, PriceStep, qty::Qty},
};
use indicator_engine::{ChartFrame, IndicatorFrame, InstrumentContext, TimeOrTick, TradeAggregate};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::{Arc, LazyLock};

static EMPTY_FOOTPRINT: LazyLock<KlineTrades> = LazyLock::new(KlineTrades::new);
static EMPTY_BARS: LazyLock<BTreeMap<UnixMs, StoredKline>> = LazyLock::new(BTreeMap::new);

const NAKED_POC_LINE_END: UnixMs = UnixMs::new(u64::MAX);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KlineIndexChange {
    None,
    Prefix(usize),
    Explicit(Vec<Option<usize>>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KlineUpdate {
    pub scope: IndicatorUpdateScope,
    pub index_change: KlineIndexChange,
}

/// Identities of the inputs a series' derived state was last reconciled
/// against. Updated only after a successful sync or rebuild.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SeriesInputIdentity {
    pub candle_generation: Option<u64>,
    pub candle_revision: Option<u64>,
    pub trade_revision: Option<crate::store::TradeRevision>,
    pub tick_trade_log_len: Option<usize>,
    pub tick_size: PriceStep,
    pub basis: Basis,
}

/// Dependency-specific coherence of derived state against the current store.
/// An open-interest or trade change never invalidates candle-only outputs,
/// and a candle change never invalidates tick-local state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputCoherence {
    pub candles_current: bool,
    pub trades_current: bool,
}

/// Borrowed render input binding the shared candle map and time index to the
/// derived state being displayed. The constructor is the one place that
/// checks applied identities against the current store; it borrows shared
/// data without copying bar maps into panes.
pub struct ChartRenderInput<'a> {
    series: &'a KlineSeries,
    store: &'a TickerStore,
    identity: SeriesInputIdentity,
    coherence: InputCoherence,
}

impl<'a> ChartRenderInput<'a> {
    pub fn new(
        series: &'a KlineSeries,
        store: &'a TickerStore,
        trade_data_enabled: bool,
    ) -> Option<Self> {
        let coherence = series.input_coherence(store, trade_data_enabled);
        (coherence.candles_current && coherence.trades_current).then(|| Self {
            series,
            store,
            identity: series.input_identity(),
            coherence,
        })
    }

    pub fn series(&self) -> &'a KlineSeries {
        self.series
    }

    pub fn store(&self) -> &'a TickerStore {
        self.store
    }

    pub fn identity(&self) -> SeriesInputIdentity {
        self.identity
    }

    pub fn coherence(&self) -> InputCoherence {
        self.coherence
    }

    pub fn is_current(&self, trade_data_enabled: bool) -> bool {
        let coherence = self.series.input_coherence(self.store, trade_data_enabled);
        coherence.candles_current
            && coherence.trades_current
            && self.identity == self.series.input_identity()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum SeriesColor {
    Theme(ThemeColor),
    Custom(iced_core::Color),
}

impl SeriesColor {
    pub const fn theme(accent: Option<ThemeAccent>, shade: ThemeColorShade) -> Self {
        Self::Theme(ThemeColor::with_accent(
            ThemeColorRole::Neutral,
            accent,
            shade,
        ))
    }

    pub const fn with_accent(accent: ThemeAccent) -> Self {
        Self::theme(Some(accent), ThemeColorShade::Base)
    }

    pub fn theme_color(self) -> Option<ThemeColor> {
        match self {
            Self::Theme(color) => Some(color),
            Self::Custom(_) => None,
        }
    }

    pub fn accent_value(self) -> Option<ThemeAccent> {
        self.theme_color().and_then(|color| color.accent)
    }

    pub fn is_default(self) -> bool {
        self == Self::default()
    }
}

impl Default for SeriesColor {
    fn default() -> Self {
        Self::with_accent(ThemeAccent::Four)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FootprintPocLine {
    pub start: UnixMs,
    pub poc: PointOfControl,
}

struct RecurringProfileCache {
    interval: Timeframe,
    exact_profiles: BTreeMap<UnixMs, FxHashMap<Price, (Qty, Qty)>>,
    projections: BTreeMap<PriceStep, RecurringProfileProjection>,
}

impl RecurringProfileCache {
    fn new(interval: Timeframe) -> Self {
        Self {
            interval,
            exact_profiles: BTreeMap::new(),
            projections: BTreeMap::new(),
        }
    }

    fn insert_trades(&mut self, trades: &[Trade]) {
        for trade in trades {
            let row = self
                .exact_profiles
                .entry(trade.time.floor_to(self.interval))
                .or_default()
                .entry(trade.price)
                .or_default();
            if trade.is_sell {
                row.1 += trade.qty;
            } else {
                row.0 += trade.qty;
            }
        }
        for projection in self.projections.values_mut() {
            projection.insert_trades(trades);
        }
    }

    fn configure_steps(&mut self, steps: &BTreeSet<PriceStep>) {
        self.projections.retain(|step, _| steps.contains(step));
        for &step in steps {
            if self.projections.contains_key(&step) {
                continue;
            }
            let mut projection = RecurringProfileProjection::new(self.interval, step);
            for (&start, rows) in &self.exact_profiles {
                let mut profile = ProfileAccumulator::new(step);
                for (&price, &(buy, sell)) in rows {
                    profile.add_volume(price.round_to_step(step), buy, sell);
                }
                projection.profiles.insert(start, profile);
            }
            projection.rebuild_poc_statuses();
            self.projections.insert(step, projection);
        }
    }
}

struct RecurringProfileProjection {
    interval: Timeframe,
    tick_size: PriceStep,
    profiles: BTreeMap<UnixMs, ProfileAccumulator>,
    poc_lines: PocLineTracker,
}

impl RecurringProfileProjection {
    fn new(interval: Timeframe, tick_size: PriceStep) -> Self {
        Self {
            interval,
            tick_size,
            profiles: BTreeMap::new(),
            poc_lines: PocLineTracker::default(),
        }
    }

    fn add_trade(&mut self, trade: &Trade) -> UnixMs {
        let start = trade.time.floor_to(self.interval);
        let price = trade.price.round_to_step(self.tick_size);
        let (buy_qty, sell_qty) = if trade.is_sell {
            (Qty::ZERO, trade.qty)
        } else {
            (trade.qty, Qty::ZERO)
        };
        self.profiles
            .entry(start)
            .or_insert_with(|| ProfileAccumulator::new(self.tick_size))
            .add_volume(price, buy_qty, sell_qty);
        start
    }

    fn insert_trades(&mut self, trades: &[Trade]) {
        let mut affected_starts = BTreeSet::new();
        for trade in trades {
            affected_starts.insert(self.add_trade(trade));
        }

        if affected_starts.len() == 1
            && self.profiles.keys().next_back().copied() == affected_starts.first().copied()
        {
            let start = affected_starts
                .first()
                .copied()
                .expect("affected profile is present");
            self.poc_lines.process_profile(&mut self.profiles, start);
        } else if !affected_starts.is_empty() {
            self.rebuild_poc_statuses();
        }
    }

    fn rebuild_poc_statuses(&mut self) {
        self.poc_lines.rebuild(&mut self.profiles);
    }

    fn visible_profiles(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
    ) -> Vec<AnchoredProfileDistribution> {
        if earliest > latest {
            return Vec::new();
        }

        let visible_starts =
            self.poc_lines
                .visible_starts(self.interval, earliest, latest, &self.profiles);

        visible_starts
            .into_iter()
            .filter_map(|start| {
                self.profiles
                    .get(&start)
                    .map(|profile| AnchoredProfileDistribution {
                        start,
                        end: start.saturating_add(self.interval.to_milliseconds()),
                        distribution: profile.distribution(),
                    })
            })
            .collect()
    }
}

#[derive(Default)]
struct VisibleTradeProfileRow {
    buy_qty: Qty,
    sell_qty: Qty,
    footprint_rows: usize,
}

struct VisibleTradeProfileCache {
    earliest: UnixMs,
    latest: UnixMs,
    price_step: PriceStep,
    rows: BTreeMap<Price, VisibleTradeProfileRow>,
    snapshot: Option<Arc<ProfileDistribution>>,
}

impl VisibleTradeProfileCache {
    fn new(earliest: UnixMs, latest: UnixMs, price_step: PriceStep) -> Self {
        Self {
            earliest,
            latest,
            price_step,
            rows: BTreeMap::new(),
            snapshot: None,
        }
    }

    fn adjust_volume(&mut self, price: Price, buy: Qty, sell: Qty, footprint_rows: isize) {
        if buy.is_zero() && sell.is_zero() && footprint_rows == 0 {
            return;
        }
        let row = self.rows.entry(price).or_default();
        row.buy_qty += buy;
        row.sell_qty += sell;
        // Count footprint entries so zero-volume rows retain full-rebuild semantics.
        row.footprint_rows = row
            .footprint_rows
            .checked_add_signed(footprint_rows)
            .expect("visible profile footprint count underflowed");
        if row.footprint_rows == 0 {
            assert!(row.buy_qty.is_zero() && row.sell_qty.is_zero());
            self.rows.remove(&price);
        }
        self.snapshot = None;
    }

    fn apply_footprint(&mut self, footprint: &KlineTrades, direction: isize) {
        for (&price, group) in &footprint.trades {
            let (buy, sell) = if direction > 0 {
                (group.buy_qty, group.sell_qty)
            } else {
                (Qty::ZERO - group.buy_qty, Qty::ZERO - group.sell_qty)
            };
            self.adjust_volume(price.floor_to_step(self.price_step), buy, sell, direction);
        }
    }

    fn apply_range(
        &mut self,
        series: &TimeKlineSeries,
        earliest: UnixMs,
        latest: UnixMs,
        direction: isize,
    ) {
        if earliest <= latest {
            for (_, footprint) in series.footprints.range(earliest..=latest) {
                self.apply_footprint(footprint, direction);
            }
        }
    }

    fn move_range(&mut self, series: &TimeKlineSeries, earliest: UnixMs, latest: UnixMs) {
        if earliest > self.earliest {
            self.apply_range(
                series,
                self.earliest,
                self.latest.min(earliest.saturating_sub(1)),
                -1,
            );
        }
        if latest < self.latest {
            self.apply_range(
                series,
                self.earliest.max(latest.saturating_add(1)),
                self.latest,
                -1,
            );
        }
        if earliest < self.earliest {
            self.apply_range(
                series,
                earliest,
                latest.min(self.earliest.saturating_sub(1)),
                1,
            );
        }
        if latest > self.latest {
            self.apply_range(
                series,
                earliest.max(self.latest.saturating_add(1)),
                latest,
                1,
            );
        }
        self.earliest = earliest;
        self.latest = latest;
    }

    fn distribution(&mut self) -> Option<Arc<ProfileDistribution>> {
        if self.rows.is_empty() {
            return None;
        }
        if self.snapshot.is_none() {
            let mut distribution = ProfileDistribution {
                levels: Vec::with_capacity(self.rows.len()),
                price_step: self.price_step,
                ..ProfileDistribution::default()
            };
            for (&price, row) in &self.rows {
                let volume = row.buy_qty + row.sell_qty;
                distribution.max_qty = distribution.max_qty.max(volume);
                if distribution.poc.is_none_or(|poc| {
                    volume > poc.volume || (volume == poc.volume && price > poc.price)
                }) {
                    distribution.poc = Some(PointOfControl {
                        price,
                        volume,
                        status: NPoc::None,
                    });
                }
                distribution.levels.push(ProfileLevel {
                    price,
                    positive_qty: row.buy_qty,
                    negative_qty: row.sell_qty,
                });
            }
            self.snapshot = Some(Arc::new(distribution));
        }
        self.snapshot.clone()
    }
}

#[derive(Clone, Copy)]
pub struct KlineSeriesPoint<'a> {
    pub index: usize,
    pub kline: &'a Kline,
    pub footprint: &'a KlineTrades,
}

pub enum KlineSeriesPoints<'a> {
    Time {
        bars: std::iter::Enumerate<std::collections::btree_map::Iter<'a, UnixMs, StoredKline>>,
        footprints: &'a BTreeMap<UnixMs, KlineTrades>,
    },
    Tick(std::iter::Enumerate<std::slice::Iter<'a, TickAccumulation>>),
}

impl<'a> Iterator for KlineSeriesPoints<'a> {
    type Item = KlineSeriesPoint<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Time { bars, footprints } => {
                bars.next().map(|(index, (time, stored))| KlineSeriesPoint {
                    index,
                    kline: &stored.kline,
                    footprint: footprints.get(time).unwrap_or(&EMPTY_FOOTPRINT),
                })
            }
            Self::Tick(iter) => iter.next().map(|(index, point)| KlineSeriesPoint {
                index,
                kline: &point.kline,
                footprint: &point.footprint,
            }),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Time { bars, .. } => bars.size_hint(),
            Self::Tick(iter) => iter.size_hint(),
        }
    }
}

impl<'a> DoubleEndedIterator for KlineSeriesPoints<'a> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            Self::Time { bars, footprints } => {
                bars.next_back()
                    .map(|(index, (time, stored))| KlineSeriesPoint {
                        index,
                        kline: &stored.kline,
                        footprint: footprints.get(time).unwrap_or(&EMPTY_FOOTPRINT),
                    })
            }
            Self::Tick(iter) => iter.next_back().map(|(index, point)| KlineSeriesPoint {
                index,
                kline: &point.kline,
                footprint: &point.footprint,
            }),
        }
    }
}

impl<'a> ExactSizeIterator for KlineSeriesPoints<'a> {
    fn len(&self) -> usize {
        match self {
            Self::Time { bars, .. } => bars.len(),
            Self::Tick(iter) => iter.len(),
        }
    }
}

struct TimeKlineSeries {
    interval: Timeframe,
    tick_size: PriceStep,
    footprints: BTreeMap<UnixMs, KlineTrades>,
    applied_index: Option<KlineIndexSnapshot>,
    applied_trade_revision: Option<crate::store::TradeRevision>,
    pending_trade_buckets: BTreeSet<UnixMs>,
    trade_studies_dirty: bool,
}

impl TimeKlineSeries {
    fn new(interval: Timeframe, tick_size: PriceStep) -> Self {
        Self {
            interval,
            tick_size,
            footprints: BTreeMap::new(),
            applied_index: None,
            applied_trade_revision: None,
            pending_trade_buckets: BTreeSet::new(),
            trade_studies_dirty: false,
        }
    }

    fn timerange(bars: &BTreeMap<UnixMs, StoredKline>) -> (UnixMs, UnixMs) {
        let earliest = bars.keys().next().copied().unwrap_or(UnixMs::ZERO);
        let latest = bars.keys().next_back().copied().unwrap_or(UnixMs::ZERO);
        (earliest, latest)
    }

    fn replace_trade_footprints(
        &mut self,
        bars: &BTreeMap<UnixMs, StoredKline>,
        trades: &[Trade],
        buckets: Option<&BTreeSet<UnixMs>>,
        store: &TickerStore,
        ticker: TickerInfo,
    ) -> (Option<UnixMs>, BTreeMap<UnixMs, Option<Price>>) {
        let mut replacements = BTreeMap::<_, KlineTrades>::new();
        for trade in trades {
            let time = trade.time.floor_to(self.interval);
            if buckets.is_none_or(|buckets| buckets.contains(&time)) && bars.contains_key(&time) {
                replacements
                    .entry(time)
                    .or_default()
                    .add_trade_to_nearest_bin(trade, self.tick_size);
            }
        }
        let scope_times: BTreeSet<UnixMs> = match buckets {
            Some(buckets) => buckets
                .iter()
                .copied()
                .filter(|time| bars.contains_key(time))
                .collect(),
            None => bars.keys().copied().collect(),
        };
        let mut earliest = None;
        let mut inserted_times = BTreeSet::new();
        let mut previous_poc_prices = BTreeMap::new();
        for (time, mut footprint) in replacements {
            let previous = self.footprints.get(&time).and_then(|old| old.poc);
            earliest.get_or_insert(time);
            footprint.calculate_poc();
            if previous.map(|poc| poc.price) == footprint.poc_price() {
                if let Some(poc) = previous {
                    footprint.set_poc_status(poc.status);
                }
            } else {
                previous_poc_prices.insert(time, previous.map(|poc| poc.price));
            }
            self.footprints.insert(time, footprint);
            inserted_times.insert(time);
        }
        for time in scope_times.difference(&inserted_times) {
            let Some(removed) = self.footprints.remove(time) else {
                continue;
            };
            if let Some(poc) = removed.poc {
                previous_poc_prices.entry(*time).or_insert(Some(poc.price));
            }
            earliest = Some(earliest.map_or(*time, |current| current.min(*time)));
        }
        (earliest, previous_poc_prices)
    }

    fn change_tick_size(&mut self, tick_size: PriceStep) {
        self.tick_size = tick_size;
        for fp in self.footprints.values_mut() {
            fp.regroup(tick_size);
        }
    }

    fn suggest_trade_fetch_range(
        &self,
        bars: &BTreeMap<UnixMs, StoredKline>,
        visible_earliest: UnixMs,
        visible_latest: UnixMs,
    ) -> Option<(UnixMs, UnixMs)> {
        if bars.is_empty() {
            return None;
        }

        self.find_trade_gap(bars)
            .and_then(|(last_t_before_gap, first_t_after_gap)| {
                if last_t_before_gap.is_none() && first_t_after_gap.is_none() {
                    return None;
                }
                let (data_earliest, data_latest) = Self::timerange(bars);

                let gap_start = last_t_before_gap.map_or(data_earliest, |t| t.saturating_add(1));

                let fetch_from = gap_start
                    .max(visible_earliest)
                    .floor_to(self.interval)
                    .max(gap_start);

                let fetch_to = match first_t_after_gap {
                    Some(t) => t.saturating_sub(1),
                    None => data_latest.min(visible_latest),
                };

                if fetch_from < fetch_to {
                    if gap_start < visible_earliest {
                        let interval_ms = self.interval.to_milliseconds();
                        if fetch_to.as_u64().saturating_sub(fetch_from.as_u64()) < interval_ms {
                            return None;
                        }
                    }
                    Some((fetch_from, fetch_to))
                } else {
                    None
                }
            })
    }

    fn find_trade_gap(
        &self,
        bars: &BTreeMap<UnixMs, StoredKline>,
    ) -> Option<(Option<UnixMs>, Option<UnixMs>)> {
        let empty_kline_time = bars
            .keys()
            .rev()
            .find(|time| {
                self.footprints
                    .get(time)
                    .is_none_or(|fp| fp.trades.is_empty())
            })
            .copied();

        if let Some(target_time) = empty_kline_time {
            let last_t_before_gap = self
                .footprints
                .range(..target_time)
                .rev()
                .find_map(|(_, fp)| fp.last_trade_t());

            let first_t_after_gap = self
                .footprints
                .range(target_time.saturating_add(1)..)
                .find_map(|(_, fp)| fp.first_trade_t());

            Some((last_t_before_gap, first_t_after_gap))
        } else {
            None
        }
    }

    fn max_qty_ts_range(
        &self,
        cluster_kind: ClusterKind,
        earliest: UnixMs,
        latest: UnixMs,
        highest: Price,
        lowest: Price,
    ) -> Qty {
        let mut max_cluster_qty = Qty::default();
        for (_, fp) in self.footprints.range(earliest..=latest) {
            max_cluster_qty =
                max_cluster_qty.max(fp.max_cluster_qty(cluster_kind, highest, lowest));
        }
        max_cluster_qty
    }
}

struct TickKlineSeries {
    aggr: TickAggr,
    trade_log: Vec<Trade>,
    trade_time_range: Option<(UnixMs, UnixMs)>,
}

impl TickKlineSeries {
    fn new(interval: crate::aggr::TickCount, tick_size: PriceStep, trade_log: Vec<Trade>) -> Self {
        let trade_time_range = calculate_trade_time_range(&trade_log);
        let aggr = TickAggr::new(interval, tick_size, &trade_log);
        Self {
            aggr,
            trade_log,
            trade_time_range,
        }
    }
}

enum KlinePlotData {
    TimeBased(TimeKlineSeries),
    TickBased(TickKlineSeries),
}

impl KlinePlotData {
    fn basis(&self) -> Basis {
        match self {
            Self::TimeBased(series) => Basis::Time(series.interval),
            Self::TickBased(series) => Basis::Tick(series.aggr.interval),
        }
    }

    fn tick_size(&self) -> PriceStep {
        match self {
            Self::TimeBased(series) => series.tick_size,
            Self::TickBased(series) => series.aggr.tick_size,
        }
    }
}

pub struct KlineSeries {
    pub ticker_info: TickerInfo,
    data: KlinePlotData,
    naked_pocs: NakedPocIndex<usize>,
    color: SeriesColor,
    line_width: u8,
    stroke_style: LineStrokeStyle,
    trade_sequence_id: uuid::Uuid,
    recurring_profile_caches: BTreeMap<Timeframe, RecurringProfileCache>,
    visible_profile_cache: Option<VisibleTradeProfileCache>,
    big_trades_cache: Option<BigTradesCache>,
}

impl KlineSeries {
    pub fn bar_unit_window(
        &self,
        x_axis: XAxis,
        min_x_unit: i64,
        max_x_unit: i64,
        ticker_store: &TickerStore,
    ) -> BarUnitWindow {
        let (start_index, end_index) = match x_axis {
            XAxis::Time { .. } => {
                let Some((earliest, latest)) = x_axis
                    .bucket_start(min_x_unit)
                    .zip(x_axis.bucket_end(max_x_unit))
                else {
                    return BarUnitWindow::from_units(Vec::new(), 0);
                };
                let range = self.time_index_range(earliest, latest, ticker_store);
                (range.start, range.end)
            }
            XAxis::Tick { .. } => {
                let point_count = self.point_count(ticker_store);
                let point_count_i64 = i64::try_from(point_count).unwrap_or(i64::MAX);
                let start = min_x_unit
                    .saturating_add(point_count_i64.saturating_sub(1))
                    .max(0);
                let end = max_x_unit
                    .saturating_add(point_count_i64)
                    .min(point_count_i64);
                (
                    usize::try_from(start)
                        .unwrap_or(point_count)
                        .min(point_count),
                    usize::try_from(end).unwrap_or(point_count).min(point_count),
                )
            }
        };

        let values = (start_index..end_index)
            .filter_map(|index| match x_axis {
                XAxis::Time { .. } => self
                    .time_at_index(index, ticker_store)
                    .map(|time| x_axis.unit_from_time(time)),
                XAxis::Tick { .. } => {
                    let point_count = self.point_count(ticker_store);
                    let from_latest = point_count.saturating_sub(1).saturating_sub(index) as u64;
                    Some(x_axis.unit_from_tick(TickIndex::from_u64(from_latest)))
                }
            })
            .collect();

        BarUnitWindow::from_units(values, start_index)
    }

    pub fn bar_at_or_before_unit<'a>(
        &'a self,
        x_axis: XAxis,
        target_unit: i64,
        ticker_store: &'a TickerStore,
    ) -> Option<&'a Kline> {
        match x_axis {
            XAxis::Time { .. } => {
                let bucket_end = x_axis.bucket_end(target_unit)?;
                self.bar_at_or_before_time(bucket_end, ticker_store)
            }
            XAxis::Tick { .. } => {
                let point_count = self.point_count(ticker_store);
                let from_latest = x_axis
                    .tick_from_unit(target_unit)
                    .map(|index| index.as_u64())
                    .and_then(|index| usize::try_from(index).ok())
                    .unwrap_or_default();
                let index = point_count.checked_sub(from_latest.checked_add(1)?)?;
                self.point_at(index, ticker_store).map(|point| point.kline)
            }
        }
    }

    pub fn bar_unit_at_index(
        &self,
        axis: XAxis,
        point_index: usize,
        ticker_store: &TickerStore,
    ) -> Option<i64> {
        let point_count = self.point_count(ticker_store);
        if point_index >= point_count {
            return None;
        }
        match axis {
            XAxis::Time { .. } => self
                .time_at_index(point_index, ticker_store)
                .map(|time| axis.unit_from_time(time)),
            XAxis::Tick { .. } => Some(axis.unit_from_tick(TickIndex::from_u64(
                point_count.saturating_sub(1).saturating_sub(point_index) as u64,
            ))),
        }
    }

    pub fn bar_index_at_or_before_unit(
        &self,
        axis: XAxis,
        target_unit: i64,
        ticker_store: &TickerStore,
    ) -> Option<usize> {
        match axis {
            XAxis::Time { .. } => {
                self.bar_index_at_or_before_time(axis.bucket_end(target_unit)?, ticker_store)
            }
            XAxis::Tick { .. } => {
                let from_latest = axis
                    .tick_from_unit(target_unit)
                    .and_then(|index| usize::try_from(index.as_u64()).ok())
                    .unwrap_or_default();
                self.point_count(ticker_store)
                    .checked_sub(from_latest.checked_add(1)?)
            }
        }
    }

    pub fn new_with_basis(
        ticker_info: TickerInfo,
        color: SeriesColor,
        basis: Basis,
        tick_size: PriceStep,
    ) -> Self {
        Self {
            ticker_info,
            data: empty_plot_data(basis, tick_size),
            naked_pocs: NakedPocIndex::default(),
            color,
            line_width: MIN_LINE_WIDTH,
            stroke_style: LineStrokeStyle::Solid,
            trade_sequence_id: uuid::Uuid::new_v4(),
            recurring_profile_caches: BTreeMap::new(),
            visible_profile_cache: None,
            big_trades_cache: None,
        }
    }

    pub fn color(&self) -> SeriesColor {
        self.color
    }

    pub fn basis(&self) -> Basis {
        self.data.basis()
    }

    pub fn tick_size(&self) -> PriceStep {
        self.data.tick_size()
    }

    fn time_bars<'a>(&self, ticker_store: &'a TickerStore) -> &'a BTreeMap<UnixMs, StoredKline> {
        let KlinePlotData::TimeBased(series) = &self.data else {
            return &EMPTY_BARS;
        };
        ticker_store
            .kline_bars(self.ticker_info, series.interval)
            .unwrap_or(&EMPTY_BARS)
    }

    fn store_time_index<'a>(&self, ticker_store: &'a TickerStore) -> &'a [UnixMs] {
        let KlinePlotData::TimeBased(series) = &self.data else {
            return &[];
        };
        ticker_store.kline_time_index(self.ticker_info, series.interval)
    }

    pub fn input_identity(&self) -> SeriesInputIdentity {
        match &self.data {
            KlinePlotData::TimeBased(series) => SeriesInputIdentity {
                candle_generation: series
                    .applied_index
                    .as_ref()
                    .map(|applied| applied.generation),
                candle_revision: series
                    .applied_index
                    .as_ref()
                    .map(|applied| applied.revision),
                trade_revision: series.applied_trade_revision,
                tick_trade_log_len: None,
                tick_size: series.tick_size,
                basis: Basis::Time(series.interval),
            },
            KlinePlotData::TickBased(tick) => SeriesInputIdentity {
                candle_generation: None,
                candle_revision: None,
                trade_revision: None,
                tick_trade_log_len: Some(tick.trade_log.len()),
                tick_size: tick.aggr.tick_size,
                basis: Basis::Tick(tick.aggr.interval),
            },
        }
    }

    pub fn input_coherence(
        &self,
        ticker_store: &TickerStore,
        trade_data_enabled: bool,
    ) -> InputCoherence {
        match &self.data {
            KlinePlotData::TickBased(_) => InputCoherence {
                candles_current: true,
                trades_current: true,
            },
            KlinePlotData::TimeBased(series) => {
                let candles_current = match (
                    &series.applied_index,
                    ticker_store.kline_version(self.ticker_info, series.interval),
                ) {
                    (Some(applied), Some((generation, revision))) => {
                        applied.generation == generation && applied.revision == revision
                    }
                    (None, None) => true,
                    _ => false,
                };
                let trades_current = !trade_data_enabled
                    || (series.applied_trade_revision
                        == Some(ticker_store.trade_revision(self.ticker_info))
                        && series.pending_trade_buckets.is_empty());
                InputCoherence {
                    candles_current,
                    trades_current,
                }
            }
        }
    }

    pub fn render_input<'a>(
        &'a self,
        ticker_store: &'a TickerStore,
        trade_data_enabled: bool,
    ) -> Option<ChartRenderInput<'a>> {
        ChartRenderInput::new(self, ticker_store, trade_data_enabled)
    }

    pub fn applied_latest_time(&self) -> Option<UnixMs> {
        match &self.data {
            KlinePlotData::TimeBased(series) => series
                .applied_index
                .as_ref()
                .and_then(|snapshot| snapshot.times.last().copied()),
            KlinePlotData::TickBased(series) => {
                series.aggr.datapoints.last().map(|point| point.kline.time)
            }
        }
    }

    pub fn first_time(&self, ticker_store: &TickerStore) -> Option<UnixMs> {
        match &self.data {
            KlinePlotData::TimeBased(_) => self.store_time_index(ticker_store).first().copied(),
            KlinePlotData::TickBased(series) => {
                series.aggr.datapoints.first().map(|point| point.kline.time)
            }
        }
    }

    pub fn latest_time(&self, ticker_store: &TickerStore) -> Option<UnixMs> {
        match &self.data {
            KlinePlotData::TimeBased(_) => self.store_time_index(ticker_store).last().copied(),
            KlinePlotData::TickBased(series) => {
                series.aggr.datapoints.last().map(|point| point.kline.time)
            }
        }
    }

    pub fn point_count(&self, ticker_store: &TickerStore) -> usize {
        match &self.data {
            KlinePlotData::TimeBased(_) => self.store_time_index(ticker_store).len(),
            KlinePlotData::TickBased(series) => series.aggr.datapoints.len(),
        }
    }

    pub fn time_index_range(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
        ticker_store: &TickerStore,
    ) -> Range<usize> {
        if earliest > latest {
            return 0..0;
        }

        let index = self.store_time_index(ticker_store);
        index.partition_point(|time| *time < earliest)
            ..index.partition_point(|time| *time <= latest)
    }

    pub fn points<'a>(&'a self, ticker_store: &'a TickerStore) -> KlineSeriesPoints<'a> {
        match &self.data {
            KlinePlotData::TimeBased(series) => KlineSeriesPoints::Time {
                bars: self.time_bars(ticker_store).iter().enumerate(),
                footprints: &series.footprints,
            },
            KlinePlotData::TickBased(series) => {
                KlineSeriesPoints::Tick(series.aggr.datapoints.iter().enumerate())
            }
        }
    }

    fn bar_at_or_before_time<'a>(
        &'a self,
        time: UnixMs,
        ticker_store: &'a TickerStore,
    ) -> Option<&'a Kline> {
        let KlinePlotData::TimeBased(_) = &self.data else {
            return None;
        };
        self.time_bars(ticker_store)
            .range(..=time)
            .next_back()
            .map(|(_, stored)| &stored.kline)
    }

    fn bar_index_at_or_before_time(
        &self,
        time: UnixMs,
        ticker_store: &TickerStore,
    ) -> Option<usize> {
        matches!(&self.data, KlinePlotData::TimeBased(_))
            .then(|| {
                self.store_time_index(ticker_store)
                    .partition_point(|candidate| *candidate <= time)
            })
            .and_then(|index| index.checked_sub(1))
    }

    pub fn point_at<'a>(
        &'a self,
        index: usize,
        ticker_store: &'a TickerStore,
    ) -> Option<KlineSeriesPoint<'a>> {
        match &self.data {
            KlinePlotData::TimeBased(series) => self
                .store_time_index(ticker_store)
                .get(index)
                .and_then(|time| {
                    self.time_bars(ticker_store)
                        .get(time)
                        .map(|stored| KlineSeriesPoint {
                            index,
                            kline: &stored.kline,
                            footprint: series.footprints.get(time).unwrap_or(&EMPTY_FOOTPRINT),
                        })
                }),
            KlinePlotData::TickBased(series) => {
                series
                    .aggr
                    .datapoints
                    .get(index)
                    .map(|point| KlineSeriesPoint {
                        index,
                        kline: &point.kline,
                        footprint: &point.footprint,
                    })
            }
        }
    }

    pub fn for_each_point_in_range<F>(
        &self,
        point_range: Range<usize>,
        time_range: Option<(UnixMs, UnixMs)>,
        ticker_store: &TickerStore,
        mut f: F,
    ) where
        F: FnMut(KlineSeriesPoint<'_>),
    {
        let end = point_range.end.min(self.point_count(ticker_store));
        if point_range.start >= end {
            return;
        }

        match &self.data {
            KlinePlotData::TimeBased(series) => {
                let Some((start_time, end_time)) = time_range else {
                    return;
                };
                for (index, (time, stored)) in (point_range.start..end)
                    .zip(self.time_bars(ticker_store).range(start_time..=end_time))
                {
                    f(KlineSeriesPoint {
                        index,
                        kline: &stored.kline,
                        footprint: series.footprints.get(time).unwrap_or(&EMPTY_FOOTPRINT),
                    });
                }
            }
            KlinePlotData::TickBased(series) => {
                for (offset, point) in series.aggr.datapoints[point_range.start..end]
                    .iter()
                    .enumerate()
                {
                    f(KlineSeriesPoint {
                        index: point_range.start + offset,
                        kline: &point.kline,
                        footprint: &point.footprint,
                    });
                }
            }
        }
    }

    pub fn first_point<'a>(
        &'a self,
        ticker_store: &'a TickerStore,
    ) -> Option<KlineSeriesPoint<'a>> {
        self.points(ticker_store).next()
    }

    pub fn latest_point<'a>(
        &'a self,
        ticker_store: &'a TickerStore,
    ) -> Option<KlineSeriesPoint<'a>> {
        self.points(ticker_store).next_back()
    }

    pub fn committed_points<'a>(
        &'a self,
        ticker_store: &'a TickerStore,
    ) -> impl Iterator<Item = KlineSeriesPoint<'a>> {
        self.points(ticker_store)
            .take(self.point_count(ticker_store).saturating_sub(1))
    }

    pub fn is_empty(&self, ticker_store: &TickerStore) -> bool {
        self.point_count(ticker_store) == 0
    }

    pub fn max_cluster_qty_in_point_range(
        &self,
        cluster_kind: ClusterKind,
        point_range: Range<usize>,
        lowest: Price,
        highest: Price,
        ticker_store: &TickerStore,
    ) -> Qty {
        if lowest > highest {
            return Qty::ZERO;
        }

        let point_count = self.point_count(ticker_store);
        let start = point_range.start.min(point_count);
        let end = point_range.end.min(point_count);
        if start >= end {
            return Qty::ZERO;
        }

        match &self.data {
            KlinePlotData::TimeBased(series) => {
                let time_index = self.store_time_index(ticker_store);
                let Some(first_time) = time_index.get(start).copied() else {
                    return Qty::ZERO;
                };
                let Some(last_time) = time_index.get(end - 1).copied() else {
                    return Qty::ZERO;
                };
                series.max_qty_ts_range(cluster_kind, first_time, last_time, highest, lowest)
            }
            KlinePlotData::TickBased(series) => {
                let reverse_start = point_count - end;
                let reverse_end = point_count - start;
                series.aggr.max_qty_idx_range(
                    cluster_kind,
                    reverse_start,
                    reverse_end - 1,
                    highest,
                    lowest,
                )
            }
        }
    }

    pub fn trade_sequence_id(&self) -> uuid::Uuid {
        self.trade_sequence_id
    }

    pub fn set_aggregation_basis(
        &mut self,
        basis: Basis,
        preserve_tick_trades: bool,
        ticker_store: &TickerStore,
    ) {
        let tick_size = self.tick_size();
        let old = std::mem::replace(
            &mut self.data,
            KlinePlotData::TimeBased(TimeKlineSeries::new(Timeframe::M1, tick_size)),
        );
        let was_tick = matches!(old, KlinePlotData::TickBased(_));
        let preserved_log = match (old, basis) {
            (KlinePlotData::TickBased(tick), Basis::Tick(_)) if preserve_tick_trades => {
                tick.trade_log
            }
            _ => Vec::new(),
        };
        let preserved_tick_log =
            preserve_tick_trades && was_tick && matches!(basis, Basis::Tick(_));
        self.data = match basis {
            Basis::Time(interval) => {
                KlinePlotData::TimeBased(TimeKlineSeries::new(interval, tick_size))
            }
            Basis::Tick(interval) => {
                KlinePlotData::TickBased(TickKlineSeries::new(interval, tick_size, preserved_log))
            }
        };
        if !preserved_tick_log {
            self.trade_sequence_id = uuid::Uuid::new_v4();
            self.reset_big_trades_cache();
        }
        self.clear_profile_caches();
        self.rebuild_footprint_pocs(ticker_store);
    }

    pub fn has_directional_volume(
        &self,
        trade_data_enabled: bool,
        ticker_store: &TickerStore,
    ) -> bool {
        self.points(ticker_store).any(|point| {
            point.kline.volume.is_directional()
                || (trade_data_enabled && point.footprint.trade_summary().is_some())
        })
    }

    fn indicator_chart_frame(
        &self,
        index: usize,
        time: UnixMs,
        trade_data_enabled: bool,
        ticker_store: &TickerStore,
    ) -> ChartFrame {
        let point = match self.basis() {
            Basis::Time(_) => match &self.data {
                KlinePlotData::TimeBased(series) => {
                    self.time_bars(ticker_store).get(&time).map(|stored| {
                        (
                            &stored.kline,
                            series.footprints.get(&time).unwrap_or(&EMPTY_FOOTPRINT),
                        )
                    })
                }
                KlinePlotData::TickBased(_) => None,
            },
            Basis::Tick(_) => self
                .point_at(index, ticker_store)
                .map(|point| (point.kline, point.footprint)),
        };
        let footprint = point.as_ref().map(|(_, footprint)| *footprint);
        let trade = trade_data_enabled
            .then(|| self.trade_totals(footprint))
            .flatten();
        let trade_buy_qty = trade.map_or(0.0, |trade| trade.buy_qty);
        let trade_sell_qty = trade.map_or(0.0, |trade| trade.sell_qty);
        let (buy_qty, sell_qty, directional_volume_available) = point
            .as_ref()
            .and_then(|(kline, _)| kline.volume.buy_sell())
            .map(|(buy, sell)| (buy.to_f64(), sell.to_f64(), true))
            .unwrap_or((trade_buy_qty, trade_sell_qty, trade.is_some()));
        ChartFrame {
            open: point.as_ref().map(|(kline, _)| kline.open.to_f64()),
            high: point.as_ref().map(|(kline, _)| kline.high.to_f64()),
            low: point.as_ref().map(|(kline, _)| kline.low.to_f64()),
            close: point.as_ref().map(|(kline, _)| kline.close.to_f64()),
            volume: point
                .as_ref()
                .map(|(kline, _)| kline.volume.total().to_f64()),
            directional_volume_available,
            buy_qty,
            sell_qty,
            trade,
        }
    }

    fn indicator_frame_basis(&self) -> TimeOrTick {
        match self.basis() {
            Basis::Time(_) => TimeOrTick::Time,
            Basis::Tick(_) => TimeOrTick::Tick,
        }
    }

    fn trade_totals(&self, footprint: Option<&KlineTrades>) -> Option<TradeAggregate> {
        let summary = footprint?.trade_summary()?;
        Some(TradeAggregate {
            buy_qty: summary.buy_qty.to_f64(),
            sell_qty: summary.sell_qty.to_f64(),
            buy_count: summary.buy_count,
            sell_count: summary.sell_count,
        })
    }

    pub fn indicator_frame(
        &self,
        index: usize,
        time: UnixMs,
        open_interest: Option<f64>,
        trade_data_enabled: bool,
        ticker_store: &TickerStore,
    ) -> IndicatorFrame {
        IndicatorFrame {
            index,
            time: time.as_u64() as i64,
            basis: self.indicator_frame_basis(),
            instrument: InstrumentContext {
                min_tick: Some(self.ticker_info.min_ticksize.as_f64()),
            },
            chart: self.indicator_chart_frame(index, time, trade_data_enabled, ticker_store),
            open_interest,
            series_inputs: Vec::new().into(),
        }
    }

    pub fn set_color(&mut self, color: iced_core::Color) -> bool {
        self.set_series_color(SeriesColor::Custom(color))
    }

    pub fn set_series_color(&mut self, color: SeriesColor) -> bool {
        if self.color == color {
            return false;
        }

        self.color = color;
        true
    }

    pub fn line_width(&self) -> u8 {
        self.line_width
    }

    pub fn stroke_style(&self) -> LineStrokeStyle {
        self.stroke_style
    }

    pub fn set_line_width(&mut self, width: u8) -> bool {
        let width = width.clamp(MIN_LINE_WIDTH, MAX_LINE_WIDTH);
        if self.line_width == width {
            return false;
        }
        self.line_width = width;
        true
    }

    pub fn set_stroke_style(&mut self, stroke_style: LineStrokeStyle) -> bool {
        if self.stroke_style == stroke_style {
            return false;
        }
        self.stroke_style = stroke_style;
        true
    }

    pub fn time_at_index(&self, index: usize, ticker_store: &TickerStore) -> Option<UnixMs> {
        match &self.data {
            KlinePlotData::TimeBased(_) => self.store_time_index(ticker_store).get(index).copied(),
            KlinePlotData::TickBased(series) => series
                .aggr
                .datapoints
                .get(index)
                .map(|point| point.kline.time),
        }
    }

    pub fn insert_klines(
        &mut self,
        basis: Basis,
        ticker_store: &TickerStore,
    ) -> Option<KlineUpdate> {
        if self.basis() != basis {
            self.set_aggregation_basis(basis, false, ticker_store);
        }

        match &self.data {
            KlinePlotData::TimeBased(_) => self.sync_from_store(ticker_store),
            KlinePlotData::TickBased(_) => Some(KlineUpdate {
                scope: IndicatorUpdateScope::Full,
                index_change: KlineIndexChange::None,
            }),
        }
    }

    pub fn insert_time_trades(
        &mut self,
        trades: &[Trade],
        ticker_store: &TickerStore,
    ) -> IndicatorUpdateScope {
        if !matches!(self.data, KlinePlotData::TimeBased(_)) {
            return IndicatorUpdateScope::From(self.point_count(ticker_store));
        }
        if trades.is_empty() {
            return IndicatorUpdateScope::From(self.point_count(ticker_store));
        }
        self.sync_time_trades(ticker_store)
            .unwrap_or_else(|| IndicatorUpdateScope::From(self.point_count(ticker_store)))
    }

    pub fn sync_from_store(&mut self, ticker_store: &TickerStore) -> Option<KlineUpdate> {
        let interval = match &self.data {
            KlinePlotData::TimeBased(series) => series.interval,
            KlinePlotData::TickBased(_) => return None,
        };
        let Some(current) = ticker_store.kline_index_snapshot(self.ticker_info, interval) else {
            let had_applied = match &mut self.data {
                KlinePlotData::TimeBased(series) => series.applied_index.take().is_some(),
                KlinePlotData::TickBased(_) => false,
            };
            if !had_applied {
                return None;
            }
            self.reset_candle_footprints();
            return Some(KlineUpdate {
                scope: IndicatorUpdateScope::Full,
                index_change: KlineIndexChange::Explicit(Vec::new()),
            });
        };

        let previous_identity = match &self.data {
            KlinePlotData::TimeBased(series) => series.applied_index.as_ref().map(|previous| {
                (
                    previous.generation,
                    previous.revision,
                    previous.times.last().copied(),
                )
            }),
            KlinePlotData::TickBased(_) => None,
        };
        if let Some((generation, revision, _)) = previous_identity {
            if generation != current.generation {
                if let KlinePlotData::TimeBased(series) = &mut self.data {
                    series.applied_index = None;
                }
                self.reset_candle_footprints();
            } else if revision == current.revision {
                return None;
            }
        }

        let last_write = ticker_store.last_candle_write(self.ticker_info, interval);
        // POC fill status is decided independently of the indicator scope: a
        // proven single tail edit that contracts the candle range can undo a
        // previous fill, which the incremental fill path cannot represent.
        let tail_contracted = match (previous_identity, last_write) {
            (Some((generation, previous_revision, Some(last_time))), Some(write))
                if generation == current.generation
                    && write.from_revision == previous_revision
                    && write.to_revision == current.revision
                    && !write.is_new_time
                    && write.time == last_time =>
            {
                let step = self.tick_size();
                write.previous.is_some_and(|previous| {
                    ticker_store
                        .kline_bars(self.ticker_info, interval)
                        .and_then(|bars| bars.get(&write.time))
                        .is_some_and(|stored| {
                            let current_bar = stored.kline;
                            current_bar.low.round_to_step(step) > previous.low.round_to_step(step)
                                || current_bar.high.round_to_step(step)
                                    < previous.high.round_to_step(step)
                        })
                })
            }
            _ => false,
        };
        let (index_change, scope, newborn) = self.diff_and_commit_index(current, last_write);
        if let KlinePlotData::TimeBased(series) = &mut self.data
            && series.applied_trade_revision.is_some()
        {
            series.pending_trade_buckets.extend(newborn.iter().copied());
        }
        if tail_contracted {
            self.rebuild_footprint_pocs(ticker_store);
        } else {
            match scope {
                IndicatorUpdateScope::From(start) => {
                    let end = self.point_count(ticker_store);
                    self.update_footprint_pocs(start..end, ticker_store);
                }
                IndicatorUpdateScope::Full => {
                    self.rebuild_footprint_pocs(ticker_store);
                }
            }
        }

        Some(KlineUpdate {
            scope,
            index_change,
        })
    }

    fn diff_and_commit_index(
        &mut self,
        current: KlineIndexSnapshot,
        last_write: Option<crate::store::CandleWriteSpan>,
    ) -> (KlineIndexChange, IndicatorUpdateScope, Vec<UnixMs>) {
        let revision = current.revision;
        let cur_times = Arc::clone(&current.times);
        let KlinePlotData::TimeBased(series) = &mut self.data else {
            unreachable!("index diff requires a time-based series");
        };
        let Some(previous) = series.applied_index.replace(current) else {
            let newborn = (*cur_times).clone();
            let mapping = vec![None; cur_times.len()];
            return (
                KlineIndexChange::Explicit(mapping),
                IndicatorUpdateScope::Full,
                newborn,
            );
        };

        let prev_times = previous.times;
        if Arc::ptr_eq(&prev_times, &cur_times) {
            let tail_edit = last_write.is_some_and(|write| {
                write.from_revision == previous.revision
                    && write.to_revision == revision
                    && !write.is_new_time
                    && Some(write.time) == prev_times.last().copied()
            });
            let scope = if tail_edit {
                IndicatorUpdateScope::From(prev_times.len().saturating_sub(1))
            } else {
                IndicatorUpdateScope::Full
            };
            return (KlineIndexChange::None, scope, Vec::new());
        }

        if cur_times.len() > prev_times.len() && cur_times.starts_with(&prev_times) {
            let newborn = cur_times[prev_times.len()..].to_vec();
            let scope = if revision.wrapping_sub(previous.revision) == newborn.len() as u64 {
                IndicatorUpdateScope::From(prev_times.len().saturating_sub(1))
            } else {
                IndicatorUpdateScope::Full
            };
            return (KlineIndexChange::None, scope, newborn);
        }

        if cur_times.len() > prev_times.len() && cur_times.ends_with(&prev_times) {
            let prefix = cur_times.len() - prev_times.len();
            let newborn = cur_times[..prefix].to_vec();
            return (
                KlineIndexChange::Prefix(prefix),
                IndicatorUpdateScope::Full,
                newborn,
            );
        }

        let mut prev_idx = 0;
        let mut mapping = Vec::with_capacity(cur_times.len());
        let mut newborn = Vec::new();
        for &time in cur_times.iter() {
            while prev_idx < prev_times.len() && prev_times[prev_idx] < time {
                prev_idx += 1;
            }
            if prev_idx < prev_times.len() && prev_times[prev_idx] == time {
                mapping.push(Some(prev_idx));
                prev_idx += 1;
            } else {
                mapping.push(None);
                newborn.push(time);
            }
        }

        (
            KlineIndexChange::Explicit(mapping),
            IndicatorUpdateScope::Full,
            newborn,
        )
    }

    pub fn indicator_source_index_for_visual(
        &self,
        visual_index: usize,
        ticker_store: &TickerStore,
    ) -> Option<usize> {
        (visual_index < self.point_count(ticker_store)).then_some(visual_index)
    }

    pub fn insert_tick_trades(&mut self, trades: &[Trade]) -> IndicatorUpdateScope {
        let empty_store = TickerStore::default();
        if !matches!(self.data, KlinePlotData::TickBased(_)) {
            return IndicatorUpdateScope::From(self.point_count(&empty_store));
        }
        if trades.is_empty() {
            return IndicatorUpdateScope::From(self.point_count(&empty_store));
        }
        let first_updated = {
            let KlinePlotData::TickBased(tick) = &mut self.data else {
                unreachable!("tick basis checked above");
            };
            merge_trade_time_range(&mut tick.trade_time_range, trades);
            tick.trade_log.extend_from_slice(trades);
            tick.aggr
                .insert_trades(trades)
                .unwrap_or(tick.aggr.datapoints.len())
        };
        self.fold_big_trades_cache();
        self.recurring_profile_caches.clear();
        self.update_footprint_pocs(first_updated..self.point_count(&empty_store), &empty_store);
        IndicatorUpdateScope::From(first_updated)
    }

    pub fn time_trades_are_current(&self, store: &TickerStore) -> bool {
        match &self.data {
            KlinePlotData::TimeBased(series) => {
                series.applied_trade_revision == Some(store.trade_revision(self.ticker_info))
                    && series.pending_trade_buckets.is_empty()
            }
            KlinePlotData::TickBased(_) => false,
        }
    }

    pub fn sync_time_trades(&mut self, store: &TickerStore) -> Option<IndicatorUpdateScope> {
        let KlinePlotData::TimeBased(series) = &mut self.data else {
            return None;
        };
        let revision = store.trade_revision(self.ticker_info);
        let applied = series.applied_trade_revision;
        let trades_changed = applied != Some(revision);
        let mut buckets = std::mem::take(&mut series.pending_trade_buckets);
        if !trades_changed && buckets.is_empty() && !series.trade_studies_dirty {
            return None;
        }

        let ticker = self.ticker_info;
        let interval = series.interval;
        let bars = store.kline_bars(ticker, interval).unwrap_or(&EMPTY_BARS);
        let empty_minutes = BTreeSet::new();
        let changed_minutes = applied.and_then(|applied| {
            if trades_changed {
                store.changed_trade_minutes(ticker, applied)
            } else {
                Some(&empty_minutes)
            }
        });
        let new_live: Vec<_> = applied
            .and_then(|applied| store.appended_trades(ticker, applied))
            .unwrap_or_default();
        let has_trade_caches =
            !self.recurring_profile_caches.is_empty() || self.big_trades_cache.is_some();
        let rebuild_studies = has_trade_caches && (trades_changed || series.trade_studies_dirty);
        let all_trades =
            (changed_minutes.is_none() || rebuild_studies).then(|| store.time_chart_trades(ticker));
        let (earliest, previous_poc_prices) = if let Some(minutes) = changed_minutes {
            buckets.extend(minutes.iter().map(|time| time.floor_to(interval)));
            buckets.retain(|time| bars.contains_key(time));
            if let Some((&first, &last)) = buckets.first().zip(buckets.last()) {
                if let Some(trades) = &all_trades {
                    let end = last.offset_by_timeframe(interval, 1);
                    let start_index = trades.partition_point(|trade| trade.time < first);
                    let end_index = trades.partition_point(|trade| trade.time < end);
                    series.replace_trade_footprints(
                        bars,
                        &trades[start_index..end_index],
                        Some(&buckets),
                        store,
                        ticker,
                    )
                } else {
                    let trades = store.trades_in_buckets(ticker, &buckets, interval);
                    series.replace_trade_footprints(bars, &trades, Some(&buckets), store, ticker)
                }
            } else {
                (None, BTreeMap::new())
            }
        } else {
            series.replace_trade_footprints(
                bars,
                all_trades.as_deref().unwrap_or_default(),
                None,
                store,
                ticker,
            )
        };

        series.trade_studies_dirty = false;
        series.applied_trade_revision = Some(revision);
        if trades_changed {
            self.trade_sequence_id = uuid::Uuid::new_v4();
        }
        if earliest.is_some() {
            self.visible_profile_cache = None;
        }
        if changed_minutes.is_some() {
            self.update_changed_footprint_pocs(&previous_poc_prices, store);
        } else {
            self.rebuild_footprint_pocs(store);
        }
        if rebuild_studies && let Some(trades) = all_trades {
            for (&interval, cache) in &mut self.recurring_profile_caches {
                let steps = cache.projections.keys().copied().collect();
                *cache = RecurringProfileCache::new(interval);
                cache.insert_trades(&trades);
                cache.configure_steps(&steps);
            }
            if let Some(cache) = &mut self.big_trades_cache {
                cache.clear();
                cache.fold(&trades, &ticker, Basis::Time(interval));
            }
        }

        if changed_minutes.is_none() {
            Some(IndicatorUpdateScope::Full)
        } else {
            earliest.map(|time| IndicatorUpdateScope::From(self.first_bar_at_or_after(time, store)))
        }
    }

    pub fn set_tick_size(&mut self, tick_size: PriceStep, ticker_store: &TickerStore) {
        if self.tick_size() == tick_size {
            return;
        }
        match &mut self.data {
            KlinePlotData::TimeBased(series) => series.change_tick_size(tick_size),
            KlinePlotData::TickBased(series) => series.aggr.change_tick_size(tick_size),
        }
        self.rebuild_footprint_pocs(ticker_store);
        self.visible_profile_cache = None;
    }

    pub fn configure_recurring_profile_intervals(
        &mut self,
        intervals: &[(Timeframe, PriceStep)],
        ticker_store: &TickerStore,
    ) {
        let trades = self.explicit_trade_input(ticker_store);
        let mut desired = BTreeMap::<Timeframe, BTreeSet<PriceStep>>::new();
        for &(interval, step) in intervals {
            desired.entry(interval).or_default().insert(step);
        }
        self.recurring_profile_caches
            .retain(|interval, _| desired.contains_key(interval));
        for (interval, steps) in desired {
            if !self.recurring_profile_caches.contains_key(&interval) {
                if let KlinePlotData::TimeBased(series) = &mut self.data {
                    series.trade_studies_dirty = true;
                }
                let cache = self.build_recurring_profile_cache(interval, &trades);
                self.recurring_profile_caches.insert(interval, cache);
            }
            self.recurring_profile_caches
                .get_mut(&interval)
                .expect("recurring source initialized")
                .configure_steps(&steps);
        }
    }

    pub fn footprint_poc_lines(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
        ticker_store: &TickerStore,
    ) -> Vec<FootprintPocLine> {
        if earliest > latest {
            return Vec::new();
        }
        let tick_basis = matches!(self.basis(), Basis::Tick(_));
        self.points(ticker_store)
            .filter_map(|point| {
                let start = if tick_basis {
                    UnixMs::new(point.index as u64)
                } else {
                    point.kline.time
                };
                let poc = point.footprint.poc?;
                let end = match poc.status {
                    NPoc::None | NPoc::Naked => NAKED_POC_LINE_END,
                    NPoc::Filled {
                        at: PocFillAt::Time(time),
                    } => time,
                    NPoc::Filled {
                        at: PocFillAt::TickBar(index),
                    } => UnixMs::new(index as u64),
                };
                (start <= latest && end >= earliest).then_some(FootprintPocLine { start, poc })
            })
            .collect()
    }

    fn footprint_mut(&mut self, index: usize, ticker_store: &TickerStore) -> &mut KlineTrades {
        let time = match &self.data {
            KlinePlotData::TimeBased(series) => {
                ticker_store.kline_time_index(self.ticker_info, series.interval)[index]
            }
            KlinePlotData::TickBased(_) => UnixMs::ZERO,
        };
        match &mut self.data {
            KlinePlotData::TimeBased(series) => series.footprints.entry(time).or_default(),
            KlinePlotData::TickBased(series) => &mut series.aggr.datapoints[index].footprint,
        }
    }

    fn register_footprint_poc(&mut self, index: usize, ticker_store: &TickerStore) {
        let Some(poc) = self.footprint_mut(index, ticker_store).poc.as_mut() else {
            return;
        };
        if poc.status != NPoc::None {
            return;
        }
        poc.status = NPoc::Naked;
        let price = poc.price;
        self.naked_pocs.insert(price, index);
    }

    fn update_changed_footprint_pocs(
        &mut self,
        previous_prices: &BTreeMap<UnixMs, Option<Price>>,
        ticker_store: &TickerStore,
    ) {
        let Some((&first, _)) = previous_prices.first_key_value() else {
            return;
        };
        let start = self
            .time_index(first, ticker_store)
            .expect("changed POC candle exists");
        let mut end = start;
        // Keep unrelated POCs out of the historical scan, including those born later.
        let mut unaffected = std::mem::take(&mut self.naked_pocs);
        for (&time, &previous_price) in previous_prices {
            let index = self
                .time_index(time, ticker_store)
                .expect("changed POC candle exists");
            end = index + 1;
            if let Some(price) = previous_price {
                unaffected.remove(price, &index);
            }
        }
        self.update_footprint_pocs(start..end, ticker_store);
        unaffected.extend(std::mem::take(&mut self.naked_pocs));
        self.naked_pocs = unaffected;
    }

    fn update_footprint_pocs(
        &mut self,
        activation_range: Range<usize>,
        ticker_store: &TickerStore,
    ) {
        let count = self.point_count(ticker_store);
        if activation_range.start >= count {
            return;
        }
        let step = self.tick_size();
        if let Some(previous) = activation_range.start.checked_sub(1) {
            self.register_footprint_poc(previous, ticker_store);
        }
        for index in activation_range.start..count {
            let Some(point) = self.point_at(index, ticker_store) else {
                continue;
            };
            let bar = *point.kline;
            let at = match self.basis() {
                Basis::Time(_) => PocFillAt::Time(bar.time),
                Basis::Tick(_) => PocFillAt::TickBar(index),
            };
            for touched in self
                .naked_pocs
                .take_touched(bar.low.round_to_step(step), bar.high.round_to_step(step))
            {
                self.footprint_mut(touched, ticker_store)
                    .set_poc_status(NPoc::Filled { at });
            }
            // Only a subsequent candle can touch this candle's POC.
            if index < activation_range.end && index + 1 < count {
                self.register_footprint_poc(index, ticker_store);
            }
            if index + 1 >= activation_range.end && self.naked_pocs.is_empty() {
                break;
            }
        }
    }

    fn rebuild_footprint_pocs(&mut self, ticker_store: &TickerStore) {
        self.naked_pocs.clear();
        match &mut self.data {
            KlinePlotData::TimeBased(series) => {
                for fp in series.footprints.values_mut() {
                    fp.set_poc_status(NPoc::None);
                }
            }
            KlinePlotData::TickBased(series) => {
                for point in &mut series.aggr.datapoints {
                    point.set_poc_status(NPoc::None);
                }
            }
        }
        self.update_footprint_pocs(0..self.point_count(ticker_store), ticker_store);
    }

    fn clear_profile_caches(&mut self) {
        self.recurring_profile_caches.clear();
        self.visible_profile_cache = None;
    }

    fn reset_candle_footprints(&mut self) {
        self.naked_pocs.clear();
        self.visible_profile_cache = None;
        if let KlinePlotData::TimeBased(series) = &mut self.data {
            series.pending_trade_buckets.clear();
            series.applied_trade_revision = None;
            series.footprints.clear();
        }
    }

    fn explicit_trade_input(&self, ticker_store: &TickerStore) -> Vec<Trade> {
        match &self.data {
            KlinePlotData::TimeBased(_) => ticker_store.time_chart_trades(self.ticker_info),
            KlinePlotData::TickBased(tick) => tick.trade_log.clone(),
        }
    }

    fn build_recurring_profile_cache(
        &self,
        interval: Timeframe,
        trades: &[Trade],
    ) -> RecurringProfileCache {
        let mut cache = RecurringProfileCache::new(interval);
        cache.insert_trades(trades);
        cache
    }

    pub fn trade_time_range(&self) -> Option<(UnixMs, UnixMs)> {
        match &self.data {
            KlinePlotData::TimeBased(_) => None,
            KlinePlotData::TickBased(tick) => tick.trade_time_range,
        }
    }

    /// Rebuilds the big-trade cache for `threshold`, or drops it when no study needs it.
    /// Linear in the explicit trade input, which is the cost the caller opts into off the live path.
    pub fn configure_big_trades_threshold(
        &mut self,
        threshold: Option<u64>,
        ticker_store: &TickerStore,
    ) {
        let Some(threshold) = threshold else {
            self.big_trades_cache = None;
            return;
        };
        if self
            .big_trades_cache
            .as_ref()
            .is_some_and(|cache| cache.threshold() == threshold)
        {
            return;
        }
        if let KlinePlotData::TimeBased(series) = &mut self.data {
            series.trade_studies_dirty = true;
        }
        let trades = self.explicit_trade_input(ticker_store);
        self.big_trades_cache = Some(BigTradesCache::new(
            threshold,
            &trades,
            &self.ticker_info,
            self.basis(),
        ));
    }

    /// Requires a time-based series; tick-series entries follow trade arrival order.
    pub fn big_trades_in_time_range(&self, start: UnixMs, end: UnixMs) -> &[BigTradeEntry] {
        if start > end {
            return &[];
        }
        self.big_trades_cache
            .as_ref()
            .map_or(&[], |cache| cache.in_time_range(start, end))
    }

    pub fn big_trades_in_index_range(&self, lo: usize, hi: usize) -> &[BigTradeEntry] {
        if lo >= hi {
            return &[];
        }
        self.big_trades_cache
            .as_ref()
            .map_or(&[], |cache| cache.in_index_range(lo, hi))
    }

    fn fold_big_trades_cache(&mut self) {
        let Self {
            data,
            ticker_info,
            big_trades_cache,
            ..
        } = self;
        let (KlinePlotData::TickBased(tick), Some(cache)) = (data, big_trades_cache) else {
            return;
        };
        let basis = Basis::Tick(tick.aggr.interval);
        cache.fold(&tick.trade_log, ticker_info, basis);
    }

    fn reset_big_trades_cache(&mut self) {
        if let Some(cache) = self.big_trades_cache.as_mut() {
            cache.clear();
        }
    }

    /// Tick trade log in arrival order; empty for time-based series, which read trades from the store.
    pub fn tick_trade_log(&self) -> &[Trade] {
        match &self.data {
            KlinePlotData::TimeBased(_) => &[],
            KlinePlotData::TickBased(tick) => &tick.trade_log,
        }
    }

    pub fn suggest_trade_fetch_range(
        &self,
        visible_earliest: UnixMs,
        visible_latest: UnixMs,
        ticker_store: &TickerStore,
    ) -> Option<(UnixMs, UnixMs)> {
        match &self.data {
            KlinePlotData::TimeBased(series) => series.suggest_trade_fetch_range(
                self.time_bars(ticker_store),
                visible_earliest,
                visible_latest,
            ),
            KlinePlotData::TickBased(_) => None,
        }
    }

    pub fn prepare_trade_price_distribution(
        &mut self,
        earliest: UnixMs,
        latest: UnixMs,
        tick_size: PriceStep,
    ) {
        if earliest > latest {
            self.visible_profile_cache = None;
            return;
        }
        if let KlinePlotData::TimeBased(series) = &self.data {
            let cached = &mut self.visible_profile_cache;
            if cached
                .as_ref()
                .is_none_or(|cache| cache.price_step != tick_size)
            {
                let mut cache = VisibleTradeProfileCache::new(earliest, latest, tick_size);
                cache.apply_range(series, earliest, latest, 1);
                *cached = Some(cache);
            }
            let cache = cached.as_mut().expect("visible profile cache initialized");
            cache.move_range(series, earliest, latest);
            cache.distribution();
        }
    }

    pub fn trade_price_distribution(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
        tick_size: PriceStep,
    ) -> Option<Arc<ProfileDistribution>> {
        if earliest > latest {
            return None;
        }
        if let Some(cache) = &self.visible_profile_cache
            && (cache.earliest, cache.latest, cache.price_step) == (earliest, latest, tick_size)
            && (cache.snapshot.is_some() || cache.rows.is_empty())
        {
            return cache.snapshot.clone();
        }

        self.calculate_trade_price_distribution(earliest, latest, tick_size)
            .map(Arc::new)
    }

    fn calculate_trade_price_distribution(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
        tick_size: PriceStep,
    ) -> Option<ProfileDistribution> {
        let mut profile = ProfileAccumulator::new(tick_size);

        match &self.data {
            KlinePlotData::TimeBased(series) => {
                for (_, footprint) in series.footprints.range(earliest..=latest) {
                    for (&price, group) in &footprint.trades {
                        profile.add_volume(
                            price.floor_to_step(tick_size),
                            group.buy_qty,
                            group.sell_qty,
                        );
                    }
                }
            }
            KlinePlotData::TickBased(series) => {
                for (index, point) in series.aggr.datapoints.iter().enumerate() {
                    let index = index as u64;
                    if index >= earliest.as_u64() && index <= latest.as_u64() {
                        for (&price, group) in &point.footprint.trades {
                            profile.add_volume(
                                price.floor_to_step(tick_size),
                                group.buy_qty,
                                group.sell_qty,
                            );
                        }
                    }
                }
            }
        }

        profile.finish()
    }

    pub fn recurring_trade_price_distributions(
        &self,
        interval: Timeframe,
        tick_size: PriceStep,
        earliest: UnixMs,
        latest: UnixMs,
    ) -> Vec<AnchoredProfileDistribution> {
        self.recurring_profile_caches
            .get(&interval)
            .and_then(|cache| cache.projections.get(&tick_size))
            .map(|projection| projection.visible_profiles(earliest, latest))
            .unwrap_or_default()
    }

    fn time_index(&self, time: UnixMs, ticker_store: &TickerStore) -> Option<usize> {
        self.store_time_index(ticker_store)
            .binary_search(&time)
            .ok()
    }
    fn first_bar_at_or_after(&self, time: UnixMs, ticker_store: &TickerStore) -> usize {
        self.store_time_index(ticker_store)
            .partition_point(|candidate| *candidate < time)
    }
}

fn empty_plot_data(basis: Basis, tick_size: PriceStep) -> KlinePlotData {
    match basis {
        Basis::Time(interval) => {
            KlinePlotData::TimeBased(TimeKlineSeries::new(interval, tick_size))
        }
        Basis::Tick(interval) => {
            KlinePlotData::TickBased(TickKlineSeries::new(interval, tick_size, Vec::new()))
        }
    }
}

fn calculate_trade_time_range(trades: &[Trade]) -> Option<(UnixMs, UnixMs)> {
    trades
        .iter()
        .map(|trade| trade.time)
        .fold(None, |range, time| {
            Some(match range {
                Some((min, max)) => (min.min(time), max.max(time)),
                None => (time, time),
            })
        })
}

fn merge_trade_time_range(range: &mut Option<(UnixMs, UnixMs)>, trades: &[Trade]) {
    let Some((batch_min, batch_max)) =
        trades
            .iter()
            .map(|trade| trade.time)
            .fold(None::<(UnixMs, UnixMs)>, |range, time| {
                Some(match range {
                    Some((min, max)) => (min.min(time), max.max(time)),
                    None => (time, time),
                })
            })
    else {
        return;
    };
    *range = Some(match *range {
        Some((min, max)) => (min.min(batch_min), max.max(batch_max)),
        None => (batch_min, batch_max),
    });
}

pub struct KlineWindows<'a> {
    pub series: &'a [KlineSeries],
    pub windows: &'a [BarUnitWindow],
    pub axis: XAxis,
    pub ticker_store: &'a TickerStore,
}

impl KlineWindows<'_> {
    pub fn for_each_point(
        &self,
        min_x_unit: i64,
        max_x_unit: i64,
        ticker_store: &TickerStore,
        mut f: impl FnMut(usize, usize, &KlineSeries, i64, KlineSeriesPoint<'_>),
    ) {
        for (series_index, series) in self.series.iter().enumerate() {
            let Some(units) = self.windows.get(series_index) else {
                continue;
            };
            let range = units.index_range(min_x_unit, max_x_unit);
            let (start, end) = (range.start, range.end);
            let end = end.min(
                series
                    .point_count(ticker_store)
                    .saturating_sub(units.start_index()),
            );
            if start >= end {
                continue;
            }

            let time_range = match self.axis {
                XAxis::Time { .. } => self
                    .axis
                    .bucket_start(units.values()[start])
                    .zip(self.axis.bucket_end(units.values()[end - 1])),
                XAxis::Tick { .. } => None,
            };
            let global_range = units.global_range(start..end);
            series.for_each_point_in_range(global_range, time_range, ticker_store, |point| {
                let Some(local_index) = point.index.checked_sub(units.start_index()) else {
                    return;
                };
                if (start..end).contains(&local_index) {
                    f(
                        series_index,
                        point.index,
                        series,
                        units.values()[local_index],
                        point,
                    );
                }
            });
        }
    }

    pub fn unit_at_index(&self, series_index: usize, point_index: usize) -> Option<i64> {
        let series = self.series.get(series_index)?;
        if point_index >= series.point_count(self.ticker_store) {
            return None;
        }
        self.windows
            .get(series_index)
            .and_then(|units| units.unit_at_global_index(point_index))
            .or_else(|| series.bar_unit_at_index(self.axis, point_index, self.ticker_store))
    }

    pub fn for_each_output(
        &self,
        min: i64,
        max: i64,
        offset: i64,
        mut f: impl FnMut(&KlineSeries, usize, i64),
    ) {
        let Some(series) = self.series.first() else {
            return;
        };
        let Some(units) = self.windows.first() else {
            return;
        };
        let end = series
            .point_count(self.ticker_store)
            .saturating_sub(units.start_index())
            .min(units.values().len());
        for local_index in units.output_range(self.axis, min, max, offset, end) {
            let Some(index) = units.global_index(local_index) else {
                continue;
            };
            f(
                series,
                index,
                self.axis.output_unit(units.values()[local_index], offset),
            );
        }
    }
}
