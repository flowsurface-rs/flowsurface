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

fn floor_to_span(time: UnixMs, span: u64) -> UnixMs {
    let span = span.max(1);
    UnixMs::from_millis((time.as_u64() / span) * span)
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
    pub historical: bool,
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
        let anchor_start = self
            .history_requirement
            .history_start()
            .map(|start| start.floor_to(timeframe));
        let page_span =
            |ticker: TickerInfo| default_fetch_bars(ticker.exchange()).saturating_mul(dt);
        let warmup_span = indicator_warmup_bars.saturating_mul(dt);
        let history_start = |window_start: UnixMs, end: UnixMs| {
            let rolling_start = window_start.saturating_sub(warmup_span);
            let start = if rolling_start < end {
                floor_to_span(rolling_start, page_span(self.base_ticker))
            } else {
                end
            };
            anchor_start.map_or(start, |anchor| anchor.min(start))
        };

        let mut batches = Vec::new();
        let now_aligned = self.now.floor_to(timeframe);
        let initial_window = now_aligned.saturating_sub(visible_points.saturating_mul(dt));
        let window = visible_window(
            self.series,
            self.horizontal_offset,
            timeframe,
            self.visible_points,
        );
        for series in self.series.iter().filter(|series| series.is_empty()) {
            if let Some((left, right)) = window
                && series.ticker_info != self.base_ticker
            {
                let start = left.floor_to(timeframe);
                let end = right
                    .floor_to(timeframe)
                    .offset_by_timeframe(timeframe, 1)
                    .min(now_aligned);
                if start < end {
                    batches.push(FetchBatch {
                        range: FetchRange::Kline(start, end),
                        tickers: vec![series.ticker_info],
                    });
                }
                continue;
            }
            let span = page_span(series.ticker_info);
            let default_start = now_aligned.saturating_sub(span);
            let start = if series.ticker_info == self.base_ticker {
                history_start(initial_window, default_start)
            } else if initial_window < default_start {
                floor_to_span(initial_window, span)
            } else {
                default_start
            };
            if start < now_aligned {
                batches.push(FetchBatch {
                    range: FetchRange::Kline(start, now_aligned),
                    tickers: vec![series.ticker_info],
                });
            }
        }

        if let Some((window_min, window_max)) = window {
            let window_start = window_min.floor_to(timeframe);
            let rolling_start = window_start.saturating_sub(warmup_span);
            let warmup_start = anchor_start.map_or(rolling_start, |start| start.min(rolling_start));

            let visible_span = window_max.as_u64().saturating_sub(window_min.as_u64());
            let prefetch_earliest = window_min.saturating_sub(visible_span);
            let window_end = window_max
                .floor_to(timeframe)
                .offset_by_timeframe(timeframe, 1)
                .min(now_aligned);

            for series in self.series {
                let Some(series_min) = series.first_time() else {
                    continue;
                };

                let series_end = series_min.floor_to(timeframe);
                if window_max < series_min {
                    let start = if series.ticker_info == self.base_ticker {
                        warmup_start.min(prefetch_earliest)
                    } else {
                        prefetch_earliest
                    }
                    .floor_to(timeframe);
                    let end = window_end.min(series_end);
                    for (from, to) in self.ticker_store.missing_kline_ranges(
                        series.ticker_info,
                        timeframe,
                        start,
                        end,
                    ) {
                        batches.push(FetchBatch {
                            range: FetchRange::Kline(from, to),
                            tickers: vec![series.ticker_info],
                        });
                    }
                    continue;
                }

                let start = if series.ticker_info == self.base_ticker && window_start >= series_end
                {
                    history_start(window_start, series_end)
                } else if window_start < series_end {
                    floor_to_span(window_start, page_span(series.ticker_info))
                } else {
                    continue;
                };

                if start < series_end {
                    batches.push(FetchBatch {
                        range: FetchRange::Kline(start, series_end),
                        tickers: vec![series.ticker_info],
                    });
                }
            }

            for series in self.series {
                let ticker = series.ticker_info;
                let (Some(earliest), Some(series_latest)) =
                    (series.first_time(), series.latest_time())
                else {
                    continue;
                };
                if window_max < earliest {
                    continue;
                }
                let start = if ticker == self.base_ticker {
                    warmup_start.min(prefetch_earliest)
                } else {
                    prefetch_earliest
                };
                let check_start = start.max(earliest).floor_to(timeframe);
                let check_end = if self.historical || ticker != self.base_ticker {
                    window_end
                } else {
                    window_end.min(series_latest.floor_to(timeframe))
                };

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

                let from = prefetch_earliest.floor_to(timeframe);
                let to = window_end.min(
                    kline_latest
                        .floor_to(timeframe)
                        .offset_by_timeframe(timeframe, 1),
                );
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

        let (earliest, latest) = visible_window(
            std::slice::from_ref(target_series),
            self.horizontal_offset,
            timeframe,
            self.visible_points.max(2),
        )?;

        let from = earliest
            .floor_to(timeframe)
            .offset_by_timeframe(timeframe, -1)
            .max(target_series.first_time()?);
        let to = latest
            .floor_to(timeframe)
            .offset_by_timeframe(timeframe, 2)
            .min(
                target_series
                    .latest_time()?
                    .offset_by_timeframe(timeframe, 1),
            )
            .min(self.now);
        (from < to).then_some((from, to))
    }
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
