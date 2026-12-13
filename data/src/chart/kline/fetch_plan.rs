use super::IndicatorHistoryRequirement;
use super::series::KlineSeries;
use crate::TickerStore;
use crate::chart::Basis;
use exchange::adapter::Exchange;
use exchange::{TickerInfo, Timeframe, UnixMs};

const MAX_DEFAULT_FETCH_BARS: u64 = 1_000;

fn default_fetch_bars(exchange: Exchange) -> u64 {
    exchange.max_kline_fetch_bars().min(MAX_DEFAULT_FETCH_BARS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchRange {
    Kline(UnixMs, UnixMs),
    ProfileKline {
        timeframe: Timeframe,
        from: UnixMs,
        to: UnixMs,
    },
    OpenInterest {
        from: UnixMs,
        to: UnixMs,
    },
    Trades(UnixMs, UnixMs),
}

impl FetchRange {
    pub const fn open_interest(from: UnixMs, to: UnixMs) -> Self {
        Self::OpenInterest { from, to }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchBatch {
    pub range: FetchRange,
    pub tickers: Vec<TickerInfo>,
}

#[derive(Clone, Copy)]
pub struct FetchPlanInput<'a> {
    pub basis: Basis,
    pub horizontal_offset: f32,
    pub base_ticker: TickerInfo,
    pub series: &'a [KlineSeries],
    pub ticker_store: &'a TickerStore,
    pub open_interest_required: bool,
    pub trade_data_required: bool,
    pub trade_fetch_enabled: bool,
    pub visible_points: u64,
    pub history_requirement: IndicatorHistoryRequirement,
    pub now: UnixMs,
}

impl FetchPlanInput<'_> {
    pub fn desired_fetch_batches(self) -> Vec<FetchBatch> {
        let Basis::Time(timeframe) = self.basis else {
            return Vec::new();
        };

        let dt = timeframe.to_milliseconds().max(1);
        let visible_points = self.visible_points.max(2);

        let indicator_warmup_bars = self.history_requirement.warmup_bars();

        let required_history_bars =
            indicator_warmup_bars.max(self.history_requirement.history_bars());
        let base_default_bars = default_fetch_bars(self.base_ticker.exchange());
        let base_fetch_bars = base_default_bars.max(visible_points + required_history_bars);
        let base_span = base_fetch_bars.saturating_mul(dt);
        let default_span = |exchange: Exchange| {
            default_fetch_bars(exchange)
                .max(visible_points)
                .saturating_mul(dt)
        };

        let mut batches = Vec::new();
        let now_aligned = self.now.floor_to(timeframe);
        for series in self.series.iter().filter(|series| series.is_empty()) {
            let span = default_span(series.ticker_info.exchange());
            let start = now_aligned.saturating_sub(span).floor_to(timeframe);
            if start < now_aligned {
                batches.push(FetchBatch {
                    range: FetchRange::Kline(start, now_aligned),
                    tickers: vec![series.ticker_info],
                });
            }
        }

        if let Some((window_min, window_max)) = visible_window(
            self.series,
            self.horizontal_offset,
            timeframe,
            self.visible_points,
        ) {
            let indicator_warmup_start = if indicator_warmup_bars > 0 {
                window_min
                    .saturating_sub(indicator_warmup_bars.saturating_mul(dt))
                    .floor_to(timeframe)
            } else {
                window_min
            };
            let warmup_start = self
                .history_requirement
                .history_start()
                .map(|start| start.min(indicator_warmup_start))
                .unwrap_or(indicator_warmup_start);

            let mut base_boundary_fetch_pending = false;
            for series in self.series {
                let Some(series_min) = series.first_time() else {
                    continue;
                };

                let series_span = default_span(series.ticker_info.exchange());
                let (target_min, fetch_span, fetching_base_history) =
                    if series.ticker_info == self.base_ticker && window_min >= series_min {
                        (warmup_start, base_span, true)
                    } else {
                        (window_min, series_span, false)
                    };

                if target_min < series_min {
                    let end = series_min.floor_to(timeframe);
                    let start = end.saturating_sub(fetch_span).floor_to(timeframe);
                    if start < end {
                        batches.push(FetchBatch {
                            range: FetchRange::Kline(start, end),
                            tickers: vec![series.ticker_info],
                        });
                        base_boundary_fetch_pending |= fetching_base_history;
                    }
                }
            }

            let visible_span = window_max.as_u64().saturating_sub(window_min.as_u64());
            let prefetch_earliest = window_min.saturating_sub(visible_span);
            for series in self.series {
                let ticker = series.ticker_info;
                if ticker == self.base_ticker && base_boundary_fetch_pending {
                    continue;
                }
                let (Some(earliest), Some(series_latest)) =
                    (series.first_time(), series.latest_time())
                else {
                    continue;
                };
                let start = if ticker == self.base_ticker {
                    warmup_start.min(prefetch_earliest)
                } else {
                    prefetch_earliest
                };
                let check_start = start.max(earliest).floor_to(timeframe);
                let check_end = window_max
                    .floor_to(timeframe)
                    .offset_by_timeframe(timeframe, 1)
                    .min(series_latest.floor_to(timeframe))
                    .min(now_aligned);

                for (from, to) in self.ticker_store.missing_kline_ranges(
                    ticker,
                    timeframe,
                    check_start,
                    check_end,
                ) {
                    batches.push(FetchBatch {
                        range: FetchRange::Kline(from, to),
                        tickers: vec![ticker],
                    });
                }
            }

            if self.open_interest_required {
                let Some(base_series) = self
                    .series
                    .iter()
                    .find(|series| series.ticker_info == self.base_ticker)
                else {
                    return batches;
                };
                let Some(kline_latest) = base_series.latest_time() else {
                    return batches;
                };
                let visible_window = visible_window(
                    self.series,
                    self.horizontal_offset,
                    timeframe,
                    self.visible_points,
                );
                let visible_earliest = visible_window.map(|(start, _)| start).unwrap_or(window_min);
                let visible_span = visible_window
                    .map(|(start, end)| end.as_u64().saturating_sub(start.as_u64()))
                    .unwrap_or(base_span);
                let prefetch_earliest = visible_earliest.saturating_sub(visible_span);

                let from = prefetch_earliest.floor_to(timeframe);
                let to = kline_latest
                    .floor_to(timeframe)
                    .offset_by_timeframe(timeframe, 1)
                    .min(self.now.floor_to(timeframe));
                if from < to {
                    batches.push(FetchBatch {
                        range: FetchRange::open_interest(from, to),
                        tickers: vec![self.base_ticker],
                    });
                }
            }
        }

        batches
    }

    pub fn trade_demand(self, target_ticker: TickerInfo) -> Option<(UnixMs, UnixMs)> {
        if target_ticker != self.base_ticker {
            return None;
        }
        let Basis::Time(timeframe) = self.basis else {
            return None;
        };

        if !self.trade_data_required || !self.trade_fetch_enabled {
            return None;
        }

        let target_series = self
            .series
            .iter()
            .find(|series| series.ticker_info == target_ticker)?;
        if target_series.is_empty() {
            return None;
        }

        let (from, to) = padded_trade_window(
            std::slice::from_ref(target_series),
            self.horizontal_offset,
            timeframe,
            self.visible_points,
        )?;
        let data_earliest = target_series.first_time()?;
        let data_latest = target_series
            .latest_time()?
            .offset_by_timeframe(timeframe, 1);
        let from = from.max(data_earliest);
        let to = to.min(data_latest).min(self.now);
        (from < to).then_some((from, to))
    }

    pub fn desired_trade_fetch_range(
        self,
        target_ticker: TickerInfo,
        (from, to): (UnixMs, UnixMs),
    ) -> Option<FetchRange> {
        let (gap_from, gap_to) =
            self.ticker_store
                .first_fetchable_trade_gap(target_ticker, from, to)?;
        (gap_from < gap_to).then_some(FetchRange::Trades(gap_from, gap_to))
    }
}

pub fn padded_trade_window(
    series: &[KlineSeries],
    horizontal_offset: f32,
    timeframe: Timeframe,
    visible_points: u64,
) -> Option<(UnixMs, UnixMs)> {
    let (earliest, latest) =
        visible_window(series, horizontal_offset, timeframe, visible_points.max(2))?;
    let half_interval = timeframe.to_milliseconds().max(1) / 2;
    let half_visible_span = latest.saturating_diff(earliest) / 2;
    let earliest = earliest.saturating_sub(half_visible_span.saturating_add(half_interval));
    let latest = latest.saturating_add(half_interval);
    (earliest < latest).then_some((earliest, latest))
}

pub fn visible_window(
    series: &[KlineSeries],
    horizontal_offset: f32,
    timeframe: Timeframe,
    visible_points: u64,
) -> Option<(UnixMs, UnixMs)> {
    let max_seen = series
        .iter()
        .filter_map(|series| series.latest_time())
        .max()?;

    let dt = timeframe.to_milliseconds().max(1);
    let span_units = visible_points.saturating_sub(1);
    let right_offset = (f64::from(horizontal_offset) * dt as f64)
        .round()
        .clamp(i64::MIN as f64, i64::MAX as f64) as i64;
    let right = super::ChartCoord::from_unix_ms(max_seen).saturating_add_i64(right_offset);
    let span_offset = span_units.saturating_mul(dt);
    let left = right.saturating_sub_i64(i64::try_from(span_offset).unwrap_or(i64::MAX));

    Some((
        left.to_unix_ms_non_negative(),
        right.to_unix_ms_non_negative(),
    ))
}

/// Provider capability predicates shared by fetch planning and indicators.
pub fn supports_open_interest(ticker_info: TickerInfo, timeframe: Timeframe) -> bool {
    supports_open_interest_exchange(ticker_info.exchange())
        && supports_open_interest_timeframe(timeframe)
}

pub fn supports_open_interest_exchange(exchange: Exchange) -> bool {
    matches!(
        exchange,
        Exchange::BinanceLinear
            | Exchange::BinanceInverse
            | Exchange::BybitLinear
            | Exchange::BybitInverse
            | Exchange::OkexLinear
            | Exchange::OkexInverse
    )
}

pub fn supports_open_interest_timeframe(timeframe: Timeframe) -> bool {
    timeframe >= Timeframe::M5 && timeframe <= Timeframe::H4 && timeframe != Timeframe::H2
}
