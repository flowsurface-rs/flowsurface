use super::indicators::{IndicatorHost, IndicatorInputCoverage};
use super::series::KlineSeries;
use super::{
    IndicatorInstanceId, IndicatorInstanceStore, IndicatorUpdateScope, KlineIndexChange,
    KlineStudy, KlineUpdate, LineStrokeStyle, MIN_LINE_WIDTH, SeriesColor, StudyDataSource,
    ThemeAccent,
};
use crate::TickerStore;
use crate::chart::Basis;
use exchange::{TickMultiplier, TickerInfo, Timeframe, Trade, UnixMs, unit::PriceStep};
use indicator_engine::IndicatorFrame;
use rustc_hash::FxHashMap;
use std::sync::Arc;

pub struct LiveIndicatorUpdate {
    pub committed_bar: bool,
    pub rebuild_scope: Option<IndicatorUpdateScope>,
    pub trade_scope: Option<IndicatorUpdateScope>,
    pub coverage_frames: Vec<IndicatorFrame>,
    pub index_change: KlineIndexChange,
}

pub struct KlineData {
    series: Vec<KlineSeries>,
    indicator_host: IndicatorHost,
    base_ticker: TickerInfo,
    series_index: FxHashMap<TickerInfo, usize>,
    tick_multiplier: TickMultiplier,
}

impl KlineData {
    pub fn new(base_ticker: TickerInfo, tick_multiplier: TickMultiplier) -> Self {
        Self {
            series: Vec::new(),
            indicator_host: IndicatorHost::default(),
            base_ticker,
            series_index: FxHashMap::default(),
            tick_multiplier,
        }
    }

    pub fn base_ticker(&self) -> TickerInfo {
        self.base_ticker
    }

    pub fn selected_tickers(&self) -> Vec<TickerInfo> {
        self.series
            .iter()
            .map(|series| series.ticker_info)
            .collect()
    }

    pub fn series(&self) -> &[KlineSeries] {
        &self.series
    }

    pub fn indicator_host(&self) -> &IndicatorHost {
        &self.indicator_host
    }

    pub fn merge_indicator_host(
        &mut self,
        rebuilt: IndicatorHost,
        replaced_ids: &[IndicatorInstanceId],
        active_ids: &[IndicatorInstanceId],
        indicators: &IndicatorInstanceStore,
    ) {
        self.indicator_host
            .merge_rebuilt(rebuilt, replaced_ids, active_ids, indicators);
    }

    pub fn remap_indicator_outputs(&mut self, change: KlineIndexChange) {
        match change {
            KlineIndexChange::None => {}
            KlineIndexChange::Prefix(prefix) => self.indicator_host.remap_outputs_prefix(prefix),
            KlineIndexChange::Explicit(previous_indices) => {
                self.indicator_host.remap_outputs(&previous_indices)
            }
        }
    }

    pub fn dependent_indicator_ids(
        &self,
        roots: &[IndicatorInstanceId],
    ) -> Vec<IndicatorInstanceId> {
        self.indicator_host.dependent_ids(roots)
    }

    pub fn calculation_indicator_ids(
        &self,
        roots: &[IndicatorInstanceId],
    ) -> Vec<IndicatorInstanceId> {
        self.indicator_host.calculation_ids(roots)
    }

    pub fn has_indicator_entries(&self, ids: &[IndicatorInstanceId]) -> bool {
        self.indicator_host.has_entries(ids)
    }

    pub fn tick_multiplier(&self) -> TickMultiplier {
        self.tick_multiplier
    }

    pub fn base_series(&self) -> Option<&KlineSeries> {
        let idx = self.series_index.get(&self.base_ticker).copied()?;
        self.series.get(idx)
    }

    fn base_series_mut(&mut self) -> Option<&mut KlineSeries> {
        let idx = self.series_index.get(&self.base_ticker).copied()?;
        self.series.get_mut(idx)
    }

    pub fn configure_recurring_profile_intervals(
        &mut self,
        intervals: &[(Timeframe, PriceStep)],
        ticker_store: &TickerStore,
    ) {
        if let Some(base_series) = self.base_series_mut() {
            base_series.configure_recurring_profile_intervals(intervals, ticker_store);
        }
    }

    pub fn prepare_trade_price_distribution(&mut self, earliest: UnixMs, latest: UnixMs) {
        let tick_size = self.tick_size();
        if let Some(series) = self.base_series_mut() {
            series.prepare_trade_price_distribution(earliest, latest, tick_size);
        }
    }

    pub fn configure_big_trades_threshold(
        &mut self,
        threshold: Option<u64>,
        ticker_store: &TickerStore,
    ) {
        if let Some(base_series) = self.base_series_mut() {
            base_series.configure_big_trades_threshold(threshold, ticker_store);
        }
    }

    pub fn set_tick_multiplier(&mut self, multiplier: TickMultiplier) -> bool {
        if self.tick_multiplier == multiplier {
            return false;
        }
        self.tick_multiplier = multiplier;
        true
    }

    pub fn tick_size(&self) -> PriceStep {
        self.tick_multiplier
            .multiply_with_min_tick_step(self.base_ticker)
    }

    pub fn set_series_color(&mut self, ticker_info: TickerInfo, color: SeriesColor) -> bool {
        let Some(idx) = self.series_index.get(&ticker_info).copied() else {
            return false;
        };

        self.series[idx].set_series_color(color)
    }

    pub fn set_series_line_width(&mut self, ticker_info: TickerInfo, width: u8) -> bool {
        let Some(idx) = self.series_index.get(&ticker_info).copied() else {
            return false;
        };

        self.series[idx].set_line_width(width)
    }

    pub fn set_series_stroke_style(
        &mut self,
        ticker_info: TickerInfo,
        stroke_style: LineStrokeStyle,
    ) -> bool {
        let Some(idx) = self.series_index.get(&ticker_info).copied() else {
            return false;
        };

        self.series[idx].set_stroke_style(stroke_style)
    }

    pub fn reset_series_style(&mut self, ticker_info: TickerInfo) -> bool {
        let Some(index) = self.series_index.get(&ticker_info).copied() else {
            return false;
        };

        let color = self.default_series_color(index);
        let series = &mut self.series[index];
        let color_changed = series.set_series_color(color);
        let width_changed = series.set_line_width(MIN_LINE_WIDTH);
        let stroke_changed = series.set_stroke_style(LineStrokeStyle::Solid);

        color_changed || width_changed || stroke_changed
    }

    fn default_series_color(&self, index: usize) -> SeriesColor {
        if self.series[index].ticker_info == self.base_ticker {
            return SeriesColor::default();
        }

        SeriesColor::with_accent(self.next_unused_accent(Some(index)))
    }

    pub fn add_ticker(&mut self, ticker_info: TickerInfo, basis: Basis) -> bool {
        if self.series_index.contains_key(&ticker_info) {
            return false;
        }

        let idx = self.series.len();
        let tick_size = self
            .tick_multiplier
            .multiply_with_min_tick_step(ticker_info);
        let color = if ticker_info == self.base_ticker {
            SeriesColor::default()
        } else {
            SeriesColor::with_accent(self.next_unused_accent(None))
        };
        let series = KlineSeries::new_with_basis(ticker_info, color, basis, tick_size);

        self.series.push(series);
        self.series_index.insert(ticker_info, idx);
        true
    }

    /// The first accent no series uses, ignoring `excluding` when a single series is
    /// being recolored.
    fn next_unused_accent(&self, excluding: Option<usize>) -> ThemeAccent {
        let is_used = |accent: ThemeAccent| {
            self.series.iter().enumerate().any(|(index, series)| {
                Some(index) != excluding && series.color().accent_value() == Some(accent)
            })
        };

        ThemeAccent::ALL
            .into_iter()
            .find(|accent| !is_used(*accent))
            .unwrap_or(ThemeAccent::One)
    }

    pub fn remove_ticker(&mut self, ticker_info: TickerInfo) -> bool {
        let Some(idx) = self.series_index.remove(&ticker_info) else {
            return false;
        };

        self.series.remove(idx);
        self.rebuild_series_index();
        true
    }

    fn rebuild_series_index(&mut self) {
        self.series_index.clear();
        for (idx, series) in self.series.iter().enumerate() {
            self.series_index.insert(series.ticker_info, idx);
        }
    }

    pub fn reset_for_basis(
        &mut self,
        basis: Basis,
        preserve_tick_trades: bool,
        ticker_store: &TickerStore,
    ) {
        for series in &mut self.series {
            series.set_aggregation_basis(basis, preserve_tick_trades, ticker_store);
        }
    }

    pub fn configure_series_for_basis(&mut self, basis: Basis, ticker_store: &TickerStore) {
        for series in &mut self.series {
            let tick_size = self
                .tick_multiplier
                .multiply_with_min_tick_step(series.ticker_info);
            if series.basis() != basis {
                series.set_aggregation_basis(basis, true, ticker_store);
            }
            series.set_tick_size(tick_size, ticker_store);
        }
    }

    pub fn configure_indicators(
        &mut self,
        indicators: &IndicatorInstanceStore,
        active_indicators: &[IndicatorInstanceId],
    ) -> Vec<IndicatorInstanceId> {
        self.indicator_host
            .set_active(active_indicators, indicators)
    }

    pub fn can_recalculate_incrementally(
        &self,
        ids: &[IndicatorInstanceId],
        scope: IndicatorUpdateScope,
        ticker_store: &TickerStore,
    ) -> bool {
        let IndicatorUpdateScope::From(start) = scope else {
            return false;
        };
        self.indicator_host.can_append_from(ids, start)
            && self.base_series().is_none_or(|series| {
                series
                    .point_count(ticker_store)
                    .saturating_sub(1)
                    .saturating_sub(start)
                    <= 1
            })
    }

    pub fn append_indicator_frames(
        &mut self,
        indicator_ids: &[IndicatorInstanceId],
        start: usize,
        basis: Basis,
        trade_data_enabled: bool,
        ticker_store: &TickerStore,
    ) -> Arc<[IndicatorFrame]> {
        let frames = self.evaluate_closed_append_from(
            start,
            indicator_ids,
            basis,
            trade_data_enabled,
            ticker_store,
        );
        self.preview_indicator_open_for(indicator_ids, basis, trade_data_enabled, ticker_store);
        frames.into()
    }

    pub fn committed_indicator_frames(
        &self,
        basis: Basis,
        trade_data_enabled: bool,
        ticker_store: &TickerStore,
    ) -> Arc<[IndicatorFrame]> {
        let Some(base_series) = self.base_series() else {
            return Arc::from([]);
        };
        let frames = base_series
            .committed_points(ticker_store)
            .map(|point| {
                self.indicator_frame(
                    point.index,
                    point.kline.time,
                    basis,
                    trade_data_enabled,
                    ticker_store,
                )
            })
            .collect::<Vec<_>>();
        frames.into()
    }

    pub fn latest_indicator_frame(
        &self,
        basis: Basis,
        trade_data_enabled: bool,
        ticker_store: &TickerStore,
    ) -> Option<IndicatorFrame> {
        let base_series = self.base_series()?;
        let point = base_series.latest_point(ticker_store)?;
        Some(self.indicator_frame(
            point.index,
            point.kline.time,
            basis,
            trade_data_enabled,
            ticker_store,
        ))
    }

    pub fn indicator_input_coverage_for_frames(
        &self,
        committed_frames: &[IndicatorFrame],
        basis: Basis,
        trade_data_enabled: bool,
        ticker_store: &TickerStore,
    ) -> IndicatorInputCoverage {
        let mut frames = committed_frames.to_vec();
        if let Some(latest) = self.latest_indicator_frame(basis, trade_data_enabled, ticker_store) {
            if let Some(existing) = frames.iter_mut().find(|frame| frame.index == latest.index) {
                *existing = latest;
            } else {
                frames.push(latest);
            }
        }
        IndicatorInputCoverage::from_frames(&frames)
    }

    pub fn preview_indicator_open_for(
        &mut self,
        ids: &[IndicatorInstanceId],
        basis: Basis,
        trade_data_enabled: bool,
        ticker_store: &TickerStore,
    ) -> bool {
        let Some(frame) = self.latest_indicator_frame(basis, trade_data_enabled, ticker_store)
        else {
            return false;
        };
        self.indicator_host.preview_open_selected(ids, &frame);
        true
    }

    fn evaluate_closed_previous_frame(
        &mut self,
        time: Option<exchange::UnixMs>,
        indicator_ids: &[IndicatorInstanceId],
        basis: Basis,
        trade_data_enabled: bool,
        ticker_store: &TickerStore,
    ) -> Option<IndicatorFrame> {
        let time = time?;
        let base_series = self.base_series()?;

        let committed_len = base_series.point_count(ticker_store).saturating_sub(1);
        let point = base_series
            .points(ticker_store)
            .take(committed_len)
            .next_back()
            .filter(|point| point.kline.time == time)?;

        let frame = self.indicator_frame(
            point.index,
            point.kline.time,
            basis,
            trade_data_enabled,
            ticker_store,
        );

        self.indicator_host
            .evaluate_closed_selected(indicator_ids, &frame);
        Some(frame)
    }

    fn evaluate_closed_append_from(
        &mut self,
        start: usize,
        indicator_ids: &[IndicatorInstanceId],
        basis: Basis,
        trade_data_enabled: bool,
        ticker_store: &TickerStore,
    ) -> Vec<IndicatorFrame> {
        let points = self
            .base_series()
            .map(|series| {
                series
                    .committed_points(ticker_store)
                    .skip(start)
                    .map(|point| (point.index, point.kline.time))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut frames = Vec::with_capacity(points.len());
        for (index, time) in points {
            let frame = self.indicator_frame(index, time, basis, trade_data_enabled, ticker_store);
            self.indicator_host
                .evaluate_closed_selected(indicator_ids, &frame);
            frames.push(frame);
        }
        frames
    }

    fn indicator_frame(
        &self,
        index: usize,
        time: exchange::UnixMs,
        basis: Basis,
        trade_data_enabled: bool,
        ticker_store: &TickerStore,
    ) -> IndicatorFrame {
        let base_series = self
            .base_series()
            .expect("indicator frame requires a base series");
        // Open interest is an as-of input; plot offsets are presentation metadata.
        let open_interest = match basis {
            Basis::Time(timeframe) => {
                ticker_store.oi_latest_at_or_before(base_series.ticker_info, timeframe, time)
            }
            Basis::Tick(_) => None,
        };
        base_series.indicator_frame(index, time, open_interest, trade_data_enabled, ticker_store)
    }

    fn committed_indicator_frames_from(
        &self,
        start: usize,
        basis: Basis,
        trade_data_enabled: bool,
        ticker_store: &TickerStore,
    ) -> Vec<IndicatorFrame> {
        self.base_series()
            .map(|series| {
                series
                    .committed_points(ticker_store)
                    .skip(start)
                    .map(|point| {
                        self.indicator_frame(
                            point.index,
                            point.kline.time,
                            basis,
                            trade_data_enabled,
                            ticker_store,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Dependency-specific coherence of the base series against the store,
    /// for publication while dependent overlays rebuild.
    pub fn publishing_state(
        &self,
        ticker_store: &TickerStore,
        trade_data_enabled: bool,
    ) -> super::series::InputCoherence {
        self.base_series().map_or(
            super::series::InputCoherence {
                candles_current: true,
                trades_current: true,
            },
            |series| series.input_coherence(ticker_store, trade_data_enabled),
        )
    }

    pub fn render_input<'a>(
        &'a self,
        ticker_store: &'a TickerStore,
        trade_data_enabled: bool,
    ) -> Option<super::series::ChartRenderInput<'a>> {
        self.base_series()
            .and_then(|series| series.render_input(ticker_store, trade_data_enabled))
    }

    pub fn sync_from_store(
        &mut self,
        ticker_store: &TickerStore,
    ) -> Vec<(TickerInfo, KlineUpdate)> {
        let mut updates = Vec::new();
        for series in &mut self.series {
            if let Some(update) = series.sync_from_store(ticker_store) {
                updates.push((series.ticker_info, update));
            }
        }
        updates
    }

    pub fn sync_time_trades(
        &mut self,
        ticker_store: &TickerStore,
    ) -> Vec<(TickerInfo, IndicatorUpdateScope)> {
        self.series
            .iter_mut()
            .filter_map(|series| {
                series
                    .sync_time_trades(ticker_store)
                    .map(|scope| (series.ticker_info, scope))
            })
            .collect()
    }

    /// Derives previous-bar commitment from reconciled store inputs: if the
    /// latest candle time advanced past the previously applied latest time,
    /// the previous bar is committed. Evaluates its closed frame and previews
    /// the new open bar, mirroring the former live-candle path.
    pub fn committed_bar_transition(
        &mut self,
        previous_latest: Option<UnixMs>,
        basis: Basis,
        indicator_ids: &[IndicatorInstanceId],
        trade_data_enabled: bool,
        ticker_store: &TickerStore,
    ) -> (bool, Vec<IndicatorFrame>) {
        let Some(new_latest) = self
            .base_series()
            .and_then(|series| series.latest_time(ticker_store))
        else {
            return (false, Vec::new());
        };
        if previous_latest.is_none_or(|previous| new_latest <= previous) {
            return (false, Vec::new());
        }
        let committed_frame = self.evaluate_closed_previous_frame(
            previous_latest,
            indicator_ids,
            basis,
            trade_data_enabled,
            ticker_store,
        );
        self.preview_indicator_open_for(indicator_ids, basis, trade_data_enabled, ticker_store);
        (true, committed_frame.into_iter().collect())
    }

    pub fn ingest_tick_trades(
        &mut self,
        ticker_info: &TickerInfo,
        trades: &[Trade],
        basis: Basis,
        indicator_ids: &[IndicatorInstanceId],
        trade_data_enabled: bool,
        ticker_store: &TickerStore,
    ) -> Option<LiveIndicatorUpdate> {
        if trades.is_empty() || basis.is_time() {
            return None;
        }
        let index = self.series_index.get(ticker_info).copied()?;

        let is_base = *ticker_info == self.base_ticker;
        let previous_committed_len = if is_base {
            self.base_series()
                .map(|series| series.point_count(ticker_store).saturating_sub(1))
                .unwrap_or_default()
        } else {
            0
        };
        let scope = self.series[index].insert_tick_trades(trades);
        let committed_len = if is_base {
            self.base_series()
                .map(|series| series.point_count(ticker_store).saturating_sub(1))
                .unwrap_or_default()
        } else {
            previous_committed_len
        };
        let deferred_append = committed_len.saturating_sub(previous_committed_len) > 1;
        let newly_committed_frames = if deferred_append {
            self.committed_indicator_frames_from(
                previous_committed_len,
                basis,
                trade_data_enabled,
                ticker_store,
            )
        } else if committed_len > previous_committed_len {
            let frames = self.evaluate_closed_append_from(
                previous_committed_len,
                indicator_ids,
                basis,
                trade_data_enabled,
                ticker_store,
            );
            self.preview_indicator_open_for(indicator_ids, basis, trade_data_enabled, ticker_store);
            frames
        } else {
            Vec::new()
        };
        Some(LiveIndicatorUpdate {
            committed_bar: committed_len > previous_committed_len,
            rebuild_scope: if is_base && scope.is_full() {
                Some(IndicatorUpdateScope::Full)
            } else if deferred_append {
                Some(IndicatorUpdateScope::From(previous_committed_len))
            } else {
                None
            },
            trade_scope: None,
            coverage_frames: newly_committed_frames,
            index_change: KlineIndexChange::None,
        })
    }

    pub fn recurring_profile_cache_requirements(
        &self,
        studies: impl IntoIterator<Item = KlineStudy>,
        basis: Basis,
    ) -> Vec<(Timeframe, PriceStep)> {
        let tick_size = self.tick_size();
        let mut recurring_intervals = studies
            .into_iter()
            .filter(|study| study.source() == StudyDataSource::Trades)
            .filter_map(|study| {
                study
                    .recurring_profile_interval()
                    .filter(|_| study.is_interval_available(basis))
                    .map(|interval| (interval, tick_size))
            })
            .collect::<Vec<_>>();
        recurring_intervals.sort_unstable();
        recurring_intervals.dedup();
        recurring_intervals
    }
}
