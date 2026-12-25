use super::BarChange;
use super::indicators::{IndicatorHost, IndicatorInputCoverage};
use super::series::{KlineSeries, SeriesChanges};
use super::{
    IndicatorInstanceId, IndicatorInstanceStore, KlineStudy, LineStrokeStyle, MIN_LINE_WIDTH,
    SeriesColor, StudyDataSource, ThemeAccent,
};
use crate::chart::Basis;
use crate::{TickerStore, store::CandleSelection};
use exchange::{TickMultiplier, TickerInfo, Timeframe, UnixMs, unit::PriceStep};
use indicator_engine::IndicatorFrame;
use rustc_hash::FxHashMap;
use std::sync::Arc;

#[derive(Default, PartialEq, Eq)]
pub struct ChartChanges {
    pub base: SeriesChanges,
    pub comparisons: SeriesChanges,
    pub oi: bool,
}

impl ChartChanges {
    pub fn historical(&self) -> bool {
        self.base.historical() || self.comparisons.historical() || self.oi
    }
}

/// Worker results remain usable while the captured committed frames are a prefix of the current input.
pub struct IndicatorCapture {
    pub committed: Arc<[IndicatorFrame]>,
}

impl IndicatorCapture {
    pub fn accepts_prefix(&self, current: &Self) -> bool {
        current.committed.starts_with(&self.committed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DataRequirements {
    pub trades: bool,
    pub open_interest: bool,
}

pub struct KlineData {
    selection: CandleSelection,
    series: Vec<KlineSeries>,
    oi: Option<crate::store::DirectOiSeries>,
    indicator_host: IndicatorHost,
    output_generation: u64,
    base_ticker: TickerInfo,
    series_index: FxHashMap<TickerInfo, usize>,
    tick_multiplier: TickMultiplier,
}

impl KlineData {
    pub fn new(base_ticker: TickerInfo, tick_multiplier: TickMultiplier) -> Self {
        Self {
            selection: CandleSelection::Live,
            series: Vec::new(),
            oi: None,
            indicator_host: IndicatorHost::default(),
            output_generation: 0,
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

    pub fn output_generation(&self) -> u64 {
        self.output_generation
    }
    pub fn indicator_host(&self) -> &IndicatorHost {
        &self.indicator_host
    }

    pub fn capture_indicator_frames(
        &self,
        basis: Basis,
        trade_data_enabled: bool,
    ) -> IndicatorCapture {
        IndicatorCapture {
            committed: self.committed_indicator_frames(basis, trade_data_enabled),
        }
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
        self.output_generation = self.output_generation.wrapping_add(1);
    }

    pub fn clear_indicator_outputs(&mut self) {
        self.indicator_host.drop_all_outputs();
        self.output_generation = self.output_generation.wrapping_add(1);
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

    pub fn configure_trade_studies(
        &mut self,
        intervals: &[(Timeframe, PriceStep)],
        threshold: Option<u64>,
        ticker_store: &TickerStore,
    ) {
        if let Some(base_series) = self.base_series_mut() {
            base_series.configure_trade_studies(intervals, threshold, ticker_store);
        }
    }

    pub fn prepare_trade_price_distribution(&mut self, earliest: UnixMs, latest: UnixMs) {
        let tick_size = self.tick_size();
        if let Some(series) = self.base_series_mut() {
            series.prepare_trade_price_distribution(earliest, latest, tick_size);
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

    pub fn configure_indicators(
        &mut self,
        indicators: &IndicatorInstanceStore,
        active_indicators: &[IndicatorInstanceId],
    ) -> Vec<IndicatorInstanceId> {
        self.indicator_host
            .set_active(active_indicators, indicators)
    }

    pub fn committed_indicator_frames(
        &self,
        basis: Basis,
        trade_data_enabled: bool,
    ) -> Arc<[IndicatorFrame]> {
        let Some(base_series) = self.base_series() else {
            return Arc::from([]);
        };
        let frames = base_series
            .committed_points()
            .map(|point| {
                self.indicator_frame(point.index, point.kline.time, basis, trade_data_enabled)
            })
            .collect::<Vec<_>>();
        frames.into()
    }

    pub fn latest_indicator_frame(
        &self,
        basis: Basis,
        trade_data_enabled: bool,
    ) -> Option<IndicatorFrame> {
        let base_series = self.base_series()?;
        let point = base_series.latest_point()?;
        Some(self.indicator_frame(point.index, point.kline.time, basis, trade_data_enabled))
    }

    pub fn indicator_input_coverage_for_frames(
        &self,
        committed_frames: &[IndicatorFrame],
        basis: Basis,
        trade_data_enabled: bool,
    ) -> IndicatorInputCoverage {
        let mut frames = committed_frames.to_vec();
        if let Some(latest) = self.latest_indicator_frame(basis, trade_data_enabled) {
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
    ) -> bool {
        let Some(frame) = self.latest_indicator_frame(basis, trade_data_enabled) else {
            return false;
        };
        self.indicator_host.preview_open_selected(ids, &frame);
        true
    }

    fn evaluate_closed_append_from(
        &mut self,
        start: usize,
        indicator_ids: &[IndicatorInstanceId],
        basis: Basis,
        trade_data_enabled: bool,
    ) -> Vec<IndicatorFrame> {
        let Some(series) = self.base_series() else {
            return Vec::new();
        };
        let end = series.point_count().saturating_sub(1);
        let mut frames = Vec::with_capacity(end.saturating_sub(start));
        for index in start..end {
            let time = self
                .base_series()
                .and_then(|base| base.time_at_index(index))
                .expect("committed candle");
            let frame = self.indicator_frame(index, time, basis, trade_data_enabled);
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
    ) -> IndicatorFrame {
        let base_series = self
            .base_series()
            .expect("indicator frame requires a base series");
        // Open interest is an as-of input; plot offsets are presentation metadata.
        let open_interest = match basis {
            Basis::Time(_) => self.oi.as_ref().and_then(|oi| {
                oi.values
                    .range(self.candle_bounds()?.0..=time)
                    .next_back()
                    .map(|(_, v)| *v)
            }),
            Basis::Tick(_) => None,
        };
        base_series.indicator_frame(index, time, open_interest, trade_data_enabled)
    }

    pub fn select_history(&mut self, target: Option<UnixMs>) {
        self.selection = target.map_or(CandleSelection::Live, CandleSelection::Historical);
    }

    pub fn history_target(&self) -> Option<UnixMs> {
        match self.selection {
            CandleSelection::Historical(t) => Some(t),
            _ => None,
        }
    }

    pub fn candle_bounds(&self) -> Option<(UnixMs, UnixMs)> {
        self.base_series()?.candles().map(|bars| bars.bounds())
    }

    pub fn refresh(
        &mut self,
        store: &TickerStore,
        basis: Basis,
        requirements: DataRequirements,
    ) -> ChartChanges {
        let mut changes = ChartChanges::default();
        let oi = match basis {
            Basis::Time(tf) if requirements.open_interest => {
                store.open_interest(self.base_ticker, tf)
            }
            _ => None,
        };
        changes.oi = self.oi.as_ref().map(|v| v.rev) != oi.as_ref().map(|v| v.rev);
        self.oi = oi;

        let mut clear = false;
        let mut selection = self.selection;
        let base = self.series_index.get(&self.base_ticker).copied();
        for index in base
            .into_iter()
            .chain((0..self.series.len()).filter(|i| Some(*i) != base))
        {
            let series = &mut self.series[index];
            let ticker = series.ticker_info;
            if series.basis() != basis {
                series.set_aggregation_basis(basis, store);
                clear = true;
            }
            series.set_tick_size(self.tick_multiplier.multiply_with_min_tick_step(ticker));
            let update = match basis {
                Basis::Time(_) => series.refresh_time(
                    store,
                    ticker == self.base_ticker && requirements.trades,
                    selection,
                ),
                Basis::Tick(_) => series.refresh_ticks(store),
            };
            if ticker == self.base_ticker {
                if let Some(bars) = series.candles() {
                    let (from, to) = bars.bounds();
                    selection = CandleSelection::Within(from, to);
                }
                clear |= update.candles == BarChange::Reset;
                changes.base = update;
            } else if !changes.comparisons.historical() && update != SeriesChanges::default() {
                changes.comparisons = update;
            }
        }

        if clear {
            self.clear_indicator_outputs();
        } else if let BarChange::Remapped(mapping) = &changes.base.candles {
            self.indicator_host.remap_outputs(mapping);
            self.output_generation = self.output_generation.wrapping_add(1);
        }
        changes
    }

    pub fn advance_indicators(
        &mut self,
        start: Option<usize>,
        basis: Basis,
        ids: &[IndicatorInstanceId],
        enabled: bool,
    ) -> Vec<IndicatorFrame> {
        let mut frames = start.map_or_else(Vec::new, |i| {
            self.evaluate_closed_append_from(i, ids, basis, enabled)
        });
        if start.is_some() {
            self.preview_indicator_open_for(ids, basis, enabled);
        }
        if let Some(frame) = self.latest_indicator_frame(basis, enabled) {
            frames.push(frame);
        }
        frames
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
