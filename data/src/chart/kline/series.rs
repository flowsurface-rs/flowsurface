use super::BarChange;
use super::tick_aggr::TickAggr;
use super::viewport::{BarUnitWindow, TickIndex, XAxis};
use crate::TickerStore;
use crate::chart::Basis;
use crate::chart::kline::footprint::{ClusterKind, KlineTrades};
use crate::chart::kline::poc::{NPoc, NakedPocIndex, PocFillAt, PocLineTracker, PointOfControl};
pub use crate::chart::kline::studies::big_trades::BigTradeEntry;
use crate::chart::kline::studies::big_trades::BigTradesCache;
use crate::chart::kline::studies::volume_profile::{
    AnchoredProfileDistribution, ProfileAccumulator, ProfileDistribution, ProfileLevel,
};
use crate::chart::kline::{LineStrokeStyle, MAX_LINE_WIDTH, MIN_LINE_WIDTH};
use crate::config::theme::{ThemeAccent, ThemeColor, ThemeColorRole, ThemeColorShade};
use crate::store::{Candles, TickSessionCursor, TradeAnchor, TradeChange};
use exchange::{
    Kline, TickerInfo, Timeframe, Trade, UnixMs,
    unit::{Price, PriceStep, qty::Qty},
};
use indicator_engine::{ChartFrame, IndicatorFrame, InstrumentContext, TimeOrTick, TradeAggregate};

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, LazyLock};

static EMPTY_FOOTPRINT: LazyLock<KlineTrades> = LazyLock::new(KlineTrades::new);

const NAKED_POC_LINE_END: UnixMs = UnixMs::new(u64::MAX);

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

    fn add_trade(&mut self, trade: &Trade) {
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
    }

    fn append(&mut self, trades: &[Trade]) {
        let interval = self.interval;
        for session in
            trades.chunk_by(|a, b| a.time.floor_to(interval) == b.time.floor_to(interval))
        {
            let start = session[0].time.floor_to(interval);
            for trade in session {
                self.add_trade(trade);
            }
            self.poc_lines.process_profile(&mut self.profiles, start);
        }
    }

    fn clear(&mut self) {
        self.profiles.clear();
        self.poc_lines = PocLineTracker::default();
    }

    fn push_slice(&mut self, trades: &[Trade]) {
        for trade in trades {
            self.add_trade(trade);
        }
    }

    fn finalize_poc_lines(&mut self) {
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

pub struct KlineSeriesPoints<'a> {
    series: &'a KlineSeries,
    indices: Range<usize>,
}
impl<'a> Iterator for KlineSeriesPoints<'a> {
    type Item = KlineSeriesPoint<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        self.series.point_at(self.indices.next()?)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.indices.size_hint()
    }
}
impl DoubleEndedIterator for KlineSeriesPoints<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.series.point_at(self.indices.next_back()?)
    }
}
impl ExactSizeIterator for KlineSeriesPoints<'_> {}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum TradeUpdate {
    #[default]
    Unchanged,
    Live,
    Historical,
}

#[derive(Default, Clone, PartialEq, Eq)]
pub struct SeriesChanges {
    pub candles: BarChange,
    pub trades: TradeUpdate,
}

impl SeriesChanges {
    pub fn historical(&self) -> bool {
        self.candles.historical() || self.trades == TradeUpdate::Historical
    }
}

struct TimeKlineSeries {
    interval: Timeframe,
    tick_size: PriceStep,
    footprints: BTreeMap<UnixMs, KlineTrades>,
    candles: Option<Candles>,
    applied_trade_revision: Option<crate::store::TradeRevision>,
}

impl TimeKlineSeries {
    fn new(interval: Timeframe, tick_size: PriceStep) -> Self {
        Self {
            interval,
            tick_size,
            footprints: BTreeMap::new(),
            candles: None,
            applied_trade_revision: None,
        }
    }

    fn append_footprints(
        &mut self,
        trades: &[Trade],
        visible: &mut Option<VisibleTradeProfileCache>,
    ) {
        let Some(bars) = &self.candles else { return };
        for batch in
            trades.chunk_by(|a, b| a.time.floor_to(self.interval) == b.time.floor_to(self.interval))
        {
            let time = batch[0].time.floor_to(self.interval);
            if bars
                .get(bars.before(time))
                .is_none_or(|bar| bar.time != time)
            {
                continue;
            }
            let fp = self.footprints.entry(time).or_default();
            let mut cache = visible
                .as_mut()
                .filter(|c| (c.earliest..=c.latest).contains(&time));
            if let Some(c) = &mut cache {
                c.apply_footprint(fp, -1);
            }
            for trade in batch {
                fp.add_trade_to_nearest_bin(trade, self.tick_size);
            }
            fp.calculate_poc();
            if let Some(c) = cache {
                c.apply_footprint(fp, 1);
            }
        }
    }

    fn rebuild_footprints(&mut self, store: &TickerStore, ticker: TickerInfo, reindex: bool) {
        let Some(bars) = &self.candles else {
            self.footprints.clear();
            return;
        };
        let edits = self
            .applied_trade_revision
            .filter(|_| !reindex && self.interval >= Timeframe::M1)
            .and_then(|previous| store.changed_trade_minutes_since(ticker, previous));
        if let Some(minutes) = edits {
            let mut previous = None;
            for minute in minutes {
                let time = minute.floor_to(self.interval);
                if previous.replace(time) != Some(time) && bars.at(time).is_some() {
                    self.footprints.remove(&time);
                    self.footprints
                        .extend(self.footprint_for_bar(store, ticker, time));
                }
            }
        } else {
            self.footprints.clear();
            self.load_bars(store, ticker, 0);
        }
    }

    fn footprint_for_bar(
        &self,
        store: &TickerStore,
        ticker: TickerInfo,
        time: UnixMs,
    ) -> Option<(UnixMs, KlineTrades)> {
        let end = time.offset_by_timeframe(self.interval, 1);
        let mut rows = store.trades_in_range(ticker, time, end).peekable();
        rows.peek()?;
        let mut footprint = KlineTrades::new();
        for trade in rows {
            footprint.add_trade_to_nearest_bin(trade, self.tick_size);
        }
        footprint.calculate_poc();
        Some((time, footprint))
    }

    fn load_bars(&mut self, store: &TickerStore, ticker: TickerInfo, start: usize) {
        let Some(bars) = &self.candles else { return };
        for index in start..bars.len() {
            let time = bars.get(index).unwrap().time;
            self.footprints
                .extend(self.footprint_for_bar(store, ticker, time));
        }
    }

    fn change_tick_size(&mut self, tick_size: PriceStep) {
        self.tick_size = tick_size;
        for fp in self.footprints.values_mut() {
            fp.regroup(tick_size);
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
    drawing_sequence: uuid::Uuid,
    aggr: TickAggr,
    session: Option<TickSessionCursor>,
}

impl TickKlineSeries {
    fn new(interval: crate::chart::TickCount, tick_size: PriceStep) -> Self {
        Self {
            drawing_sequence: uuid::Uuid::new_v4(),
            aggr: TickAggr::new(interval, tick_size),
            session: None,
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
    recurring_profile_caches: BTreeMap<(Timeframe, PriceStep), RecurringProfileProjection>,
    visible_profile_cache: Option<VisibleTradeProfileCache>,
    big_trades_cache: Option<BigTradesCache>,
}

impl KlineSeries {
    pub fn bar_unit_window(
        &self,
        x_axis: XAxis,
        min_x_unit: i64,
        max_x_unit: i64,
    ) -> BarUnitWindow {
        let (start_index, end_index) = match x_axis {
            XAxis::Time { .. } => {
                let Some((earliest, latest)) = x_axis
                    .bucket_start(min_x_unit)
                    .zip(x_axis.bucket_end(max_x_unit))
                else {
                    return BarUnitWindow::from_units(Vec::new(), 0);
                };
                let range = self.time_index_range(earliest, latest);
                (range.start, range.end)
            }
            XAxis::Tick { .. } => {
                let point_count = self.point_count();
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
                    .time_at_index(index)
                    .map(|time| x_axis.unit_from_time(time)),
                XAxis::Tick { .. } => {
                    let point_count = self.point_count();
                    let from_latest = point_count.saturating_sub(1).saturating_sub(index) as u64;
                    Some(x_axis.unit_from_tick(TickIndex::from_u64(from_latest)))
                }
            })
            .collect();

        BarUnitWindow::from_units(values, start_index)
    }

    pub fn bar_at_or_before_unit(&self, x_axis: XAxis, target_unit: i64) -> Option<&Kline> {
        match x_axis {
            XAxis::Time { .. } => {
                let bucket_end = x_axis.bucket_end(target_unit)?;
                self.bar_at_or_before_time(bucket_end)
            }
            XAxis::Tick { .. } => {
                let point_count = self.point_count();
                let from_latest = x_axis
                    .tick_from_unit(target_unit)
                    .map(|index| index.as_u64())
                    .and_then(|index| usize::try_from(index).ok())
                    .unwrap_or_default();
                let index = point_count.checked_sub(from_latest.checked_add(1)?)?;
                self.point_at(index).map(|point| point.kline)
            }
        }
    }

    pub fn bar_unit_at_index(&self, axis: XAxis, point_index: usize) -> Option<i64> {
        let point_count = self.point_count();
        if point_index >= point_count {
            return None;
        }
        match axis {
            XAxis::Time { .. } => self
                .time_at_index(point_index)
                .map(|time| axis.unit_from_time(time)),
            XAxis::Tick { .. } => Some(axis.unit_from_tick(TickIndex::from_u64(
                point_count.saturating_sub(1).saturating_sub(point_index) as u64,
            ))),
        }
    }

    pub fn bar_index_at_or_before_unit(&self, axis: XAxis, target_unit: i64) -> Option<usize> {
        match axis {
            XAxis::Time { .. } => self.bar_index_at_or_before_time(axis.bucket_end(target_unit)?),
            XAxis::Tick { .. } => {
                let from_latest = axis
                    .tick_from_unit(target_unit)
                    .and_then(|index| usize::try_from(index.as_u64()).ok())
                    .unwrap_or_default();
                self.point_count().checked_sub(from_latest.checked_add(1)?)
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

    pub(super) fn candles(&self) -> Option<&Candles> {
        match &self.data {
            KlinePlotData::TimeBased(series) => series.candles.as_ref(),
            KlinePlotData::TickBased(_) => None,
        }
    }
    pub fn has_snapshot(&self) -> bool {
        match &self.data {
            KlinePlotData::TimeBased(series) => series.candles.is_some(),
            KlinePlotData::TickBased(tick) => tick.session.is_some_and(|s| s.range.is_some()),
        }
    }

    pub fn trade_revision(&self) -> Option<crate::store::TradeRevision> {
        match &self.data {
            KlinePlotData::TimeBased(s) => s.applied_trade_revision,
            KlinePlotData::TickBased(_) => None,
        }
    }
    pub fn first_time(&self) -> Option<UnixMs> {
        self.time_at_index(0)
    }
    pub fn latest_time(&self) -> Option<UnixMs> {
        self.time_at_index(self.point_count().checked_sub(1)?)
    }
    pub fn point_count(&self) -> usize {
        match &self.data {
            KlinePlotData::TimeBased(_) => self.candles().map_or(0, Candles::len),
            KlinePlotData::TickBased(series) => series.aggr.datapoints.len(),
        }
    }

    pub fn time_index_range(&self, earliest: UnixMs, latest: UnixMs) -> Range<usize> {
        if earliest > latest {
            return 0..0;
        }

        self.candles()
            .map_or(0..0, |bars| bars.before(earliest)..bars.through(latest))
    }

    pub fn trade_bounds(&self) -> Option<(UnixMs, UnixMs)> {
        self.candles().map(Candles::trade_bounds)
    }

    pub fn points(&self) -> KlineSeriesPoints<'_> {
        KlineSeriesPoints {
            series: self,
            indices: 0..self.point_count(),
        }
    }
    fn bar_at_or_before_time(&self, time: UnixMs) -> Option<&Kline> {
        self.candles()?.get(self.bar_index_at_or_before_time(time)?)
    }
    fn bar_index_at_or_before_time(&self, time: UnixMs) -> Option<usize> {
        self.candles()?.through(time).checked_sub(1)
    }
    pub fn point_at<'a>(&'a self, index: usize) -> Option<KlineSeriesPoint<'a>> {
        match &self.data {
            KlinePlotData::TimeBased(series) => {
                let kline = series.candles.as_ref()?.get(index)?;
                Some(KlineSeriesPoint {
                    index,
                    kline,
                    footprint: series
                        .footprints
                        .get(&kline.time)
                        .unwrap_or(&EMPTY_FOOTPRINT),
                })
            }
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

    pub fn latest_point<'a>(&'a self) -> Option<KlineSeriesPoint<'a>> {
        self.points().next_back()
    }

    pub(crate) fn committed_points<'a>(&'a self) -> impl Iterator<Item = KlineSeriesPoint<'a>> {
        self.points().take(self.point_count().saturating_sub(1))
    }

    pub fn is_empty(&self) -> bool {
        self.point_count() == 0
    }

    pub fn max_cluster_qty_in_point_range(
        &self,
        cluster_kind: ClusterKind,
        point_range: Range<usize>,
        lowest: Price,
        highest: Price,
    ) -> Qty {
        if lowest > highest {
            return Qty::ZERO;
        }

        let point_count = self.point_count();
        let start = point_range.start.min(point_count);
        let end = point_range.end.min(point_count);
        if start >= end {
            return Qty::ZERO;
        }

        match &self.data {
            KlinePlotData::TimeBased(series) => {
                let Some(first_time) = self.time_at_index(start) else {
                    return Qty::ZERO;
                };
                let Some(last_time) = self.time_at_index(end - 1) else {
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

    pub fn tick_drawing_sequence(&self) -> Option<uuid::Uuid> {
        match &self.data {
            KlinePlotData::TickBased(tick) => Some(tick.drawing_sequence),
            KlinePlotData::TimeBased(_) => None,
        }
    }

    pub(super) fn set_aggregation_basis(&mut self, basis: Basis, store: &TickerStore) {
        let tick_size = self.tick_size();
        if let (KlinePlotData::TickBased(tick), Basis::Tick(interval)) = (&mut self.data, basis) {
            tick.aggr.interval = interval;
            tick.aggr.tick_size = tick_size;
            self.rebuild_tick_session(store);
        } else {
            self.data = match basis {
                Basis::Time(interval) => {
                    KlinePlotData::TimeBased(TimeKlineSeries::new(interval, tick_size))
                }
                Basis::Tick(interval) => {
                    KlinePlotData::TickBased(TickKlineSeries::new(interval, tick_size))
                }
            };
            self.reset_big_trades_cache();
        }
        self.clear_profile_caches();
        self.rebuild_footprint_pocs();
    }

    pub fn has_directional_volume(&self, trade_data_enabled: bool) -> bool {
        self.points().any(|point| {
            point.kline.volume.is_directional()
                || (trade_data_enabled && point.footprint.trade_summary().is_some())
        })
    }

    fn indicator_chart_frame(
        &self,
        index: usize,
        time: UnixMs,
        trade_data_enabled: bool,
    ) -> ChartFrame {
        let point = match self.basis() {
            Basis::Time(_) => match &self.data {
                KlinePlotData::TimeBased(series) => {
                    self.candles().and_then(|bars| bars.at(time)).map(|kline| {
                        (
                            kline,
                            series.footprints.get(&time).unwrap_or(&EMPTY_FOOTPRINT),
                        )
                    })
                }
                KlinePlotData::TickBased(_) => None,
            },
            Basis::Tick(_) => self
                .point_at(index)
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
    ) -> IndicatorFrame {
        IndicatorFrame {
            index,
            time: time.as_u64() as i64,
            basis: self.indicator_frame_basis(),
            instrument: InstrumentContext {
                min_tick: Some(self.ticker_info.min_ticksize.as_f64()),
            },
            chart: self.indicator_chart_frame(index, time, trade_data_enabled),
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

    pub fn time_at_index(&self, index: usize) -> Option<UnixMs> {
        match &self.data {
            KlinePlotData::TimeBased(_) => Some(self.candles()?.get(index)?.time),
            KlinePlotData::TickBased(series) => series
                .aggr
                .datapoints
                .get(index)
                .map(|point| point.kline.time),
        }
    }

    pub fn indicator_source_index_for_visual(&self, visual_index: usize) -> Option<usize> {
        (visual_index < self.point_count()).then_some(visual_index)
    }

    pub(super) fn refresh_time(
        &mut self,
        store: &TickerStore,
        enabled: bool,
        selection: crate::store::CandleSelection,
    ) -> SeriesChanges {
        let KlinePlotData::TimeBased(series) = &mut self.data else {
            return SeriesChanges::default();
        };
        let ticker = self.ticker_info;
        let interval = series.interval;
        let old_bounds = series.candles.as_ref().map(Candles::trade_bounds);
        let old = series.candles.as_ref().map(|c| c.latest);
        let start = series.candles.as_ref().map_or(0, |c| c.len() - 1);
        let candles = store.refresh_candles(ticker, interval, selection, &mut series.candles);

        let bounds = series.candles.as_ref().map(Candles::trade_bounds);
        let revision = enabled.then(|| store.trade_revision(ticker));
        let delta = TradeChange::between(series.applied_trade_revision, revision);

        if old_bounds == bounds
            && candles == BarChange::Unchanged
            && matches!(delta, TradeChange::Unchanged)
        {
            return SeriesChanges::default();
        }

        let narrowed = old
            .zip(series.candles.as_ref().and_then(|bars| bars.get(start)))
            .is_some_and(|(a, b)| b.low > a.low || b.high < a.high);
        let reindex = matches!(candles, BarChange::Remapped(_) | BarChange::Reset);
        let first_new = series
            .candles
            .as_ref()
            .and_then(|bars| bars.get(start + 1))
            .map(|bar| bar.time);
        let rebuild = matches!(delta, TradeChange::Rebuild);
        let mut trades = TradeUpdate::Unchanged;
        if !enabled {
            series.footprints.clear();
        } else if reindex || rebuild {
            series.rebuild_footprints(store, ticker, reindex || first_new.is_some());
        }
        if reindex || rebuild {
            self.visible_profile_cache = None;
        }
        if let TradeChange::Appended(from) = delta {
            for rows in store.chart_trade_slices(ticker, from, bounds) {
                if trades == TradeUpdate::Unchanged {
                    trades = TradeUpdate::Live;
                }
                if old.is_some_and(|bar| rows[0].time < bar.time) {
                    trades = TradeUpdate::Historical;
                }
                if !reindex {
                    let split = first_new.map_or(rows.len(), |from| {
                        rows.partition_point(|trade| trade.time < from)
                    });
                    series.append_footprints(&rows[..split], &mut self.visible_profile_cache);
                }
                for cache in self.recurring_profile_caches.values_mut() {
                    cache.append(rows);
                }
                if let Some(cache) = &mut self.big_trades_cache {
                    cache.append(rows, &ticker, Basis::Time(interval));
                }
            }
        }
        if enabled
            && !rebuild
            && !reindex
            && let Some(from) = first_new
        {
            // A trade can arrive before its candle. Read the complete new buckets once.
            series.load_bars(store, ticker, start + 1);
            if let Some(cache) = &mut self.visible_profile_cache {
                cache.apply_range(series, from.max(cache.earliest), cache.latest, 1);
            }
        }
        series.applied_trade_revision = revision;
        if rebuild {
            trades = TradeUpdate::Historical;
        }
        if rebuild || old_bounds != bounds {
            self.rebuild_trade_study_caches(store, ticker, interval, enabled);
        }
        let changes = SeriesChanges { candles, trades };
        if !enabled {
            self.naked_pocs.clear();
        } else if changes.historical() || narrowed {
            self.rebuild_footprint_pocs();
        } else if changes.candles != BarChange::Unchanged {
            self.update_footprint_pocs(start..self.point_count());
        }
        changes
    }

    fn rebuild_tick_session(&mut self, store: &TickerStore) {
        let KlinePlotData::TickBased(tick) = &mut self.data else {
            return;
        };
        let ticker = self.ticker_info;
        let next = store.tick_cursor(ticker);
        if let Some(old) = tick.session
            && next.is_none_or(|new| !old.same_session(new))
        {
            tick.drawing_sequence = uuid::Uuid::new_v4();
        }
        tick.session = next;

        let basis = Basis::Tick(tick.aggr.interval);
        tick.aggr.datapoints.clear();
        self.naked_pocs.clear();
        for cache in self.recurring_profile_caches.values_mut() {
            cache.clear();
        }
        if let Some(cache) = &mut self.big_trades_cache {
            cache.clear();
        }

        if let Some(cursor) = next {
            for slice in store.tick_slices(ticker, None, cursor) {
                tick.aggr.insert_trades_raw(slice);
                for cache in self.recurring_profile_caches.values_mut() {
                    cache.push_slice(slice);
                }
                if let Some(cache) = &mut self.big_trades_cache {
                    cache.append(slice, &ticker, basis);
                }
            }
        }
        tick.aggr.finalize_pocs(0);
        for cache in self.recurring_profile_caches.values_mut() {
            cache.finalize_poc_lines();
        }
    }

    pub(super) fn refresh_ticks(&mut self, store: &TickerStore) -> SeriesChanges {
        let KlinePlotData::TickBased(tick) = &mut self.data else {
            return SeriesChanges::default();
        };
        let ticker = self.ticker_info;
        let basis = Basis::Tick(tick.aggr.interval);

        match (tick.session, store.tick_cursor(ticker)) {
            (old, new) if old == new => SeriesChanges::default(),
            (Some(old), Some(new)) if old.same_session(new) => {
                tick.session = Some(new);
                let old_len = tick.aggr.datapoints.len();
                let mut first_updated = None;
                for slice in store.tick_slices(ticker, Some(old), new) {
                    let updated = tick.aggr.insert_trades_raw(slice);
                    first_updated = first_updated.or(updated);
                    for cache in self.recurring_profile_caches.values_mut() {
                        cache.append(slice);
                    }
                    if let Some(cache) = &mut self.big_trades_cache {
                        cache.append(slice, &ticker, basis);
                    }
                }
                let start = first_updated.unwrap_or(old_len);
                tick.aggr.finalize_pocs(start);
                self.visible_profile_cache = None;
                self.update_footprint_pocs(start..self.point_count());
                SeriesChanges {
                    candles: if self.point_count() > old_len {
                        BarChange::Appended(old_len.saturating_sub(1))
                    } else {
                        BarChange::Open
                    },
                    trades: TradeUpdate::Live,
                }
            }
            _ => {
                self.rebuild_tick_session(store);
                self.visible_profile_cache = None;
                self.update_footprint_pocs(0..self.point_count());
                SeriesChanges {
                    candles: BarChange::Reset,
                    trades: TradeUpdate::Historical,
                }
            }
        }
    }

    fn rebuild_trade_study_caches(
        &mut self,
        store: &TickerStore,
        ticker: TickerInfo,
        interval: Timeframe,
        enabled: bool,
    ) {
        for cache in self.recurring_profile_caches.values_mut() {
            cache.clear();
        }
        if let Some(cache) = &mut self.big_trades_cache {
            cache.clear();
        }
        if enabled && (!self.recurring_profile_caches.is_empty() || self.big_trades_cache.is_some())
        {
            for trades in
                store.chart_trade_slices(ticker, TradeAnchor::default(), self.trade_bounds())
            {
                for cache in self.recurring_profile_caches.values_mut() {
                    cache.push_slice(trades);
                }
                if let Some(cache) = &mut self.big_trades_cache {
                    cache.append(trades, &ticker, Basis::Time(interval));
                }
            }
        }
        for cache in self.recurring_profile_caches.values_mut() {
            cache.finalize_poc_lines();
        }
    }

    pub fn set_tick_size(&mut self, tick_size: PriceStep) {
        if self.tick_size() == tick_size {
            return;
        }
        match &mut self.data {
            KlinePlotData::TimeBased(series) => series.change_tick_size(tick_size),
            KlinePlotData::TickBased(series) => series.aggr.change_tick_size(tick_size),
        }
        self.rebuild_footprint_pocs();
        self.visible_profile_cache = None;
    }

    pub(super) fn configure_trade_studies(
        &mut self,
        intervals: &[(Timeframe, PriceStep)],
        threshold: Option<u64>,
        store: &TickerStore,
    ) {
        let basis = self.basis();
        let ticker = self.ticker_info;

        self.recurring_profile_caches
            .retain(|key, _| intervals.contains(key));
        let mut missing_projections = Vec::new();
        for &(interval, step) in intervals {
            if !self
                .recurring_profile_caches
                .contains_key(&(interval, step))
            {
                missing_projections.push((interval, step));
            }
        }
        if !missing_projections.is_empty() {
            let mut created: Vec<_> = missing_projections
                .iter()
                .map(|&(interval, step)| {
                    (
                        interval,
                        step,
                        RecurringProfileProjection::new(interval, step),
                    )
                })
                .collect();
            stream_series_trades(&self.data, ticker, store, |slice| {
                for (_, _, proj) in &mut created {
                    proj.push_slice(slice);
                }
            });
            for (interval, step, mut proj) in created {
                proj.finalize_poc_lines();
                self.recurring_profile_caches.insert((interval, step), proj);
            }
        }
        if self
            .big_trades_cache
            .as_ref()
            .map(BigTradesCache::threshold)
            != threshold
        {
            self.big_trades_cache = threshold.map(|value| {
                let mut cache = BigTradesCache::new_empty(value);
                stream_series_trades(&self.data, ticker, store, |slice| {
                    cache.append(slice, &ticker, basis);
                });
                cache
            });
        }
    }

    pub fn footprint_poc_lines(&self, earliest: UnixMs, latest: UnixMs) -> Vec<FootprintPocLine> {
        if earliest > latest {
            return Vec::new();
        }
        let tick_basis = matches!(self.basis(), Basis::Tick(_));
        self.points()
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

    fn footprint_mut(&mut self, index: usize) -> Option<&mut KlineTrades> {
        match &mut self.data {
            KlinePlotData::TimeBased(series) => series
                .footprints
                .get_mut(&series.candles.as_ref()?.get(index)?.time),
            KlinePlotData::TickBased(series) => {
                Some(&mut series.aggr.datapoints.get_mut(index)?.footprint)
            }
        }
    }

    fn register_footprint_poc(&mut self, index: usize) {
        let Some(poc) = self.footprint_mut(index).and_then(|fp| fp.poc.as_mut()) else {
            return;
        };
        if poc.status != NPoc::None {
            return;
        }
        poc.status = NPoc::Naked;
        let price = poc.price;
        self.naked_pocs.insert(price, index);
    }

    fn update_footprint_pocs(&mut self, activation_range: Range<usize>) {
        let count = self.point_count();
        if activation_range.start >= count {
            return;
        }
        let step = self.tick_size();
        if let Some(previous) = activation_range.start.checked_sub(1) {
            self.register_footprint_poc(previous);
        }
        for index in activation_range.start..count {
            let Some(point) = self.point_at(index) else {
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
                if let Some(fp) = self.footprint_mut(touched) {
                    fp.set_poc_status(NPoc::Filled { at });
                }
            }
            // Only a subsequent candle can touch this candle's POC.
            if index < activation_range.end && index + 1 < count {
                self.register_footprint_poc(index);
            }
            if index + 1 >= activation_range.end && self.naked_pocs.is_empty() {
                break;
            }
        }
    }

    fn rebuild_footprint_pocs(&mut self) {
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
        self.update_footprint_pocs(0..self.point_count());
    }

    fn clear_profile_caches(&mut self) {
        self.recurring_profile_caches.clear();
        self.visible_profile_cache = None;
    }

    pub fn trade_time_range(&self) -> Option<(UnixMs, UnixMs)> {
        match &self.data {
            KlinePlotData::TimeBased(_) => None,
            KlinePlotData::TickBased(tick) => tick.session.and_then(|s| s.range),
        }
    }

    pub fn tick_cursor(&self) -> Option<TickSessionCursor> {
        match &self.data {
            KlinePlotData::TimeBased(_) => None,
            KlinePlotData::TickBased(tick) => tick.session,
        }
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

    fn reset_big_trades_cache(&mut self) {
        if let Some(cache) = self.big_trades_cache.as_mut() {
            cache.clear();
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
            .get(&(interval, tick_size))
            .map(|projection| projection.visible_profiles(earliest, latest))
            .unwrap_or_default()
    }
}

fn stream_series_trades(
    data: &KlinePlotData,
    ticker: TickerInfo,
    store: &TickerStore,
    f: impl FnMut(&[Trade]),
) {
    match data {
        KlinePlotData::TimeBased(series) => store
            .chart_trade_slices(
                ticker,
                TradeAnchor::default(),
                series.candles.as_ref().map(Candles::trade_bounds),
            )
            .for_each(f),
        KlinePlotData::TickBased(tick) => {
            if let Some(session) = tick.session {
                store.tick_slices(ticker, None, session).for_each(f);
            }
        }
    }
}

fn empty_plot_data(basis: Basis, tick_size: PriceStep) -> KlinePlotData {
    match basis {
        Basis::Time(interval) => {
            KlinePlotData::TimeBased(TimeKlineSeries::new(interval, tick_size))
        }
        Basis::Tick(interval) => {
            KlinePlotData::TickBased(TickKlineSeries::new(interval, tick_size))
        }
    }
}

pub struct KlineWindows<'a> {
    pub series: &'a [KlineSeries],
    pub windows: &'a [BarUnitWindow],
    pub axis: XAxis,
}

impl KlineWindows<'_> {
    pub fn for_each_point(
        &self,
        min_x_unit: i64,
        max_x_unit: i64,
        mut f: impl FnMut(usize, usize, &KlineSeries, i64, KlineSeriesPoint<'_>),
    ) {
        for (series_index, series) in self.series.iter().enumerate() {
            let Some(units) = self.windows.get(series_index) else {
                continue;
            };
            let range = units.index_range(min_x_unit, max_x_unit);
            let (start, end) = (range.start, range.end);
            let end = end.min(series.point_count().saturating_sub(units.start_index()));
            if start >= end {
                continue;
            }

            let global_range = units.global_range(start..end);
            for index in global_range {
                let Some(point) = series.point_at(index) else {
                    continue;
                };
                let Some(local_index) = point.index.checked_sub(units.start_index()) else {
                    continue;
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
            }
        }
    }

    pub fn unit_at_index(&self, series_index: usize, point_index: usize) -> Option<i64> {
        let series = self.series.get(series_index)?;
        if point_index >= series.point_count() {
            return None;
        }
        self.windows
            .get(series_index)
            .and_then(|units| units.unit_at_global_index(point_index))
            .or_else(|| series.bar_unit_at_index(self.axis, point_index))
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
            .point_count()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chart::TickCount;
    use exchange::{Ticker, adapter::Exchange};

    #[test]
    fn incremental_and_late_readers_replay_the_same_tick_bars() {
        let t = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        let mut store = TickerStore::default();
        store.set_pinned([t]);
        store.set_trade_streams(
            [(t, crate::store::TradeRetention::Ticks)]
                .into_iter()
                .collect(),
        );
        let basis = Basis::Tick(TickCount(2));
        let mut first =
            KlineSeries::new_with_basis(t, Default::default(), basis, PriceStep { units: 1 });
        first.refresh_ticks(&store);
        let drawing = first.tick_drawing_sequence();
        let now = UnixMs::now();
        for i in 0..5 {
            if i == 2 {
                let stream = exchange::adapter::StreamKind::Trades { ticker_info: t };
                store.stream_disconnected(&stream);
                store.stream_connected(&stream, now);
            }
            let time = if i < 2 {
                now.saturating_sub(7_200_000)
            } else {
                now
            };
            store.push_trades(
                t,
                Box::new([Trade {
                    time,
                    price: Price::from_units(i + 1),
                    qty: Qty::from_units(1),
                    is_sell: false,
                }]),
            );
            if i == 2 {
                first.configure_trade_studies(&[], Some(0), &store);
                assert_eq!(first.big_trades_in_index_range(0, 10).len(), 2);
            }
            first.refresh_ticks(&store);
        }
        assert_eq!(first.big_trades_in_index_range(0, 10).len(), 5);
        assert_eq!(first.tick_drawing_sequence(), drawing);
        let mut late = KlineSeries::new_with_basis(
            t,
            Default::default(),
            Basis::Tick(TickCount(3)),
            PriceStep { units: 1 },
        );
        late.refresh_ticks(&store);
        assert_eq!(late.point_count(), 2);
        late.set_aggregation_basis(basis, &store);
        assert_eq!(late.point_count(), 3);
        assert_eq!(first.point_count(), 3);
        for i in 0..3 {
            assert_eq!(
                first.point_at(i).unwrap().kline,
                late.point_at(i).unwrap().kline
            );
        }
        store.set_trade_streams(Default::default());
        first.refresh_ticks(&store);
        assert_eq!(first.point_count(), 0);
        assert!(first.big_trades_in_index_range(0, 10).is_empty());
        assert_ne!(first.tick_drawing_sequence(), drawing);
    }
}
