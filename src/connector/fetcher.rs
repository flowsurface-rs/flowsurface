use data::TickerStore;
use data::chart::kline::OpenInterestSeries;
use data::chart::kline::fetch_plan::supports_open_interest;
use data::store::CandleSource;
use exchange::adapter::{AdapterError, AdapterHandles, Exchange, KlinePage, TradePage};
use exchange::{Kline, TickerInfo, Timeframe, Trade, UnixMs};
use iced::{
    Task,
    task::{Handle, Straw, sipper},
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::PathBuf;
use std::sync::RwLock;
use uuid::Uuid;

use crate::connector::client::{DataSources, ServerClient};

pub use data::TradeFetchMode;
pub use data::chart::kline::FetchRange;

static TRADE_FETCH_MODE: RwLock<TradeFetchMode> = RwLock::new(TradeFetchMode::Off);

const ARROW_LIMIT: usize = 400_000;

/// Override the global trade-fetch mode at runtime.
pub fn set_trade_fetch_mode(mode: TradeFetchMode) {
    if let Ok(mut guard) = TRADE_FETCH_MODE.write() {
        *guard = mode;
    } else {
        log::error!("Trade fetch mode lock poisoned — resetting to Off");
    }
}

/// Return the current global trade-fetch mode.
pub fn trade_fetch_mode() -> TradeFetchMode {
    TRADE_FETCH_MODE
        .read()
        .map(|g| g.clone())
        .unwrap_or(TradeFetchMode::Off)
}

/// Returns `true` when a trade-fetch source (server or exchange API) is
/// active.
pub fn is_trade_fetch_enabled() -> bool {
    trade_fetch_mode() != TradeFetchMode::Off
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FetchKey {
    Kline {
        ticker: TickerInfo,
        timeframe: Timeframe,
    },
    OpenInterest {
        ticker: TickerInfo,
        timeframe: Timeframe,
    },
    Trades {
        ticker: TickerInfo,
    },
}

impl FetchKey {
    pub fn ticker(self) -> TickerInfo {
        match self {
            Self::Kline { ticker, .. }
            | Self::OpenInterest { ticker, .. }
            | Self::Trades { ticker } => ticker,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchDemand {
    pub key: FetchKey,
    pub from: UnixMs,
    pub to: UnixMs,
}

#[derive(Debug, Clone)]
pub enum FetchEvent {
    KlineBatch {
        id: Uuid,
        ticker: TickerInfo,
        timeframe: Timeframe,
        bars: Vec<Kline>,
    },
    KlinesFinished {
        id: Uuid,
        ticker: TickerInfo,
        timeframe: Timeframe,
    },
    KlineRangeFinished {
        id: Uuid,
        ticker: TickerInfo,
        timeframe: Timeframe,
        from: UnixMs,
        to: UnixMs,
        empty: bool,
    },
    OpenInterest {
        id: Uuid,
        ticker: TickerInfo,
        timeframe: Timeframe,
        from: UnixMs,
        to: UnixMs,
        series: OpenInterestSeries,
    },
    OpenInterestFinished {
        id: Uuid,
        ticker: TickerInfo,
        timeframe: Timeframe,
    },
    TradeBatch {
        id: Uuid,
        ticker: TickerInfo,
        batch: Vec<Trade>,
        from: UnixMs,
        to: UnixMs,
    },
    TradesFinished {
        id: Uuid,
        ticker: TickerInfo,
    },
    Failed {
        id: Option<Uuid>,
        key: FetchKey,
        error: String,
    },
}

impl FetchEvent {
    pub fn id(&self) -> Option<Uuid> {
        match self {
            Self::Failed { id, .. } => *id,
            Self::KlineBatch { id, .. }
            | Self::KlinesFinished { id, .. }
            | Self::KlineRangeFinished { id, .. }
            | Self::OpenInterest { id, .. }
            | Self::OpenInterestFinished { id, .. }
            | Self::TradeBatch { id, .. }
            | Self::TradesFinished { id, .. } => Some(*id),
        }
    }

    pub fn key(&self) -> FetchKey {
        match self {
            Self::KlineBatch {
                ticker, timeframe, ..
            }
            | Self::KlinesFinished {
                ticker, timeframe, ..
            }
            | Self::KlineRangeFinished {
                ticker, timeframe, ..
            } => FetchKey::Kline {
                ticker: *ticker,
                timeframe: *timeframe,
            },
            Self::OpenInterest {
                ticker, timeframe, ..
            }
            | Self::OpenInterestFinished {
                ticker, timeframe, ..
            } => FetchKey::OpenInterest {
                ticker: *ticker,
                timeframe: *timeframe,
            },
            Self::TradeBatch { ticker, .. } | Self::TradesFinished { ticker, .. } => {
                FetchKey::Trades { ticker: *ticker }
            }
            Self::Failed { key, .. } => *key,
        }
    }
}

enum RangeState {
    Pending {
        id: Uuid,
        ranges: Vec<(UnixMs, UnixMs)>,
        _handle: Handle,
        received_trades: usize,
    },
    Failed {
        from: UnixMs,
        to: UnixMs,
        failed_at: UnixMs,
    },
}

#[derive(Default)]
pub struct FetchCoordinator {
    entries: FxHashMap<FetchKey, Vec<RangeState>>,
}

impl FetchCoordinator {
    const RETRY_AFTER_MS: u64 = 30_000;

    pub fn dispatch(
        &mut self,
        sources: &DataSources,
        store: &TickerStore,
        demands: impl IntoIterator<Item = FetchDemand>,
    ) -> Task<FetchEvent> {
        let mut tasks = Vec::new();
        let now = UnixMs::now();

        for demand in demands {
            match demand.key {
                FetchKey::Kline { ticker, timeframe } => {
                    self.dispatch_kline(
                        sources,
                        store,
                        ticker,
                        timeframe,
                        demand.from,
                        demand.to,
                        now,
                        &mut tasks,
                    );
                }
                FetchKey::OpenInterest { ticker, timeframe } => {
                    self.dispatch_oi(
                        sources,
                        store,
                        ticker,
                        timeframe,
                        demand.from,
                        demand.to,
                        now,
                        &mut tasks,
                    );
                }
                FetchKey::Trades { ticker } => {
                    self.dispatch_trades(
                        sources,
                        store,
                        ticker,
                        demand.from,
                        demand.to,
                        now,
                        &mut tasks,
                    );
                }
            }
        }

        Task::batch(tasks)
    }

    pub fn dispatch_trade_interests(
        &mut self,
        sources: &DataSources,
        store: &TickerStore,
        gaps: impl IntoIterator<Item = FetchDemand>,
    ) -> Task<FetchEvent> {
        let fetch_enabled = is_trade_fetch_enabled();
        let interests = if fetch_enabled {
            store.trade_interests()
        } else {
            &[]
        };
        for (key, states) in &mut self.entries {
            if let FetchKey::Trades { ticker } = key {
                states.retain(|state| match state {
                    RangeState::Pending { ranges, .. } => interests.iter().any(|interest| {
                        ranges
                            .iter()
                            .any(|&(from, to)| interest.overlaps(*ticker, from, to))
                    }),
                    _ => true,
                });
            }
        }
        if fetch_enabled {
            let clipped: Vec<FetchDemand> = gaps
                .into_iter()
                .flat_map(|demand| {
                    let ticker = demand.key.ticker();
                    interests.iter().filter_map(move |interest| {
                        interest
                            .overlaps(ticker, demand.from, demand.to)
                            .then_some(FetchDemand {
                                key: demand.key,
                                from: demand.from.max(interest.range.0),
                                to: demand.to.min(interest.range.1),
                            })
                    })
                })
                .collect();
            self.dispatch(sources, store, clipped)
        } else {
            Task::none()
        }
    }

    pub fn on_event(&mut self, event: &FetchEvent) -> bool {
        let Some(id) = event.id() else {
            return true;
        };
        let key = event.key();
        let Some(states) = self.entries.get_mut(&key) else {
            return false;
        };
        let Some(pos) = states.iter().position(
            |s| matches!(s, RangeState::Pending { id: pending_id, .. } if *pending_id == id),
        ) else {
            return false;
        };

        match event {
            FetchEvent::KlineBatch { .. } => {}
            FetchEvent::KlineRangeFinished {
                from, to, empty, ..
            } => {
                if let RangeState::Pending { ranges, .. } = &mut states[pos] {
                    ranges.retain(|&range| range != (*from, *to));
                }
                if *empty {
                    states.push(RangeState::Failed {
                        from: *from,
                        to: *to,
                        failed_at: UnixMs::now(),
                    });
                }
                return false;
            }
            FetchEvent::KlinesFinished { .. }
            | FetchEvent::OpenInterestFinished { .. }
            | FetchEvent::TradesFinished { .. } => {
                states.remove(pos);
            }
            FetchEvent::OpenInterest { from, to, .. } => {
                if let RangeState::Pending { ranges, .. } = &mut states[pos] {
                    ranges.retain(|&range| range != (*from, *to));
                }
            }
            FetchEvent::TradeBatch { batch, to, .. } => {
                if let RangeState::Pending {
                    ranges,
                    received_trades,
                    ..
                } = &mut states[pos]
                {
                    *received_trades = received_trades.saturating_add(batch.len());
                    for (start, _) in ranges {
                        *start = *to;
                    }
                }
            }
            FetchEvent::Failed { .. } => {
                let removed = states.remove(pos);
                if let RangeState::Pending { ranges, .. } = removed {
                    let failed_at = UnixMs::now();
                    for (from, to) in ranges {
                        states.push(RangeState::Failed {
                            from,
                            to,
                            failed_at,
                        });
                    }
                }
            }
        }

        true
    }

    pub fn repair_live_klines(
        &mut self,
        sources: &DataSources,
        store: &TickerStore,
        ticker: TickerInfo,
        higher_timeframes: &FxHashSet<Timeframe>,
        now: UnixMs,
    ) -> Task<FetchEvent> {
        let mut tasks = Vec::new();
        let now_1m = now.floor_to(Timeframe::M1);
        if let Some(start) = higher_timeframes
            .iter()
            .map(|&tf| now_1m.floor_to(tf))
            .min()
        {
            let missing = store.missing_kline_ranges(ticker, Timeframe::M1, start, now_1m);
            self.dispatch_m1_tail(sources, ticker, missing, now, &mut tasks);
        }
        for &timeframe in higher_timeframes {
            if let Some(range) = self.incomplete_closed_kline_range(store, ticker, timeframe, now) {
                let key = FetchKey::Kline { ticker, timeframe };
                let ranges = self.subtract_tracked(key, vec![range], now);
                if !ranges.is_empty() {
                    self.spawn_kline_ranges(
                        sources.exchange.clone(),
                        ticker,
                        timeframe,
                        ranges,
                        &mut tasks,
                    );
                }
            }
        }
        Task::batch(tasks)
    }

    pub fn take_expired_failed_kline_tickers(&mut self, now: UnixMs) -> Vec<TickerInfo> {
        let mut tickers = Vec::new();
        for (key, states) in &mut self.entries {
            if let FetchKey::Kline { ticker, .. } = *key {
                let before = states.len();
                states.retain(|state| !Self::is_expired_failed(state, now));
                if states.len() < before && !tickers.contains(&ticker) {
                    tickers.push(ticker);
                }
            }
        }
        self.entries.retain(|_, states| !states.is_empty());
        tickers
    }

    pub fn reconcile(&mut self, active: &FxHashSet<FetchKey>) {
        for (key, states) in &mut self.entries {
            if !active.contains(key) {
                states.retain(|s| !matches!(s, RangeState::Pending { .. }));
            }
        }
        self.entries.retain(|_, states| !states.is_empty());
    }

    pub fn is_pending(&self, key: FetchKey) -> bool {
        self.entries.get(&key).is_some_and(|states| {
            states
                .iter()
                .any(|s| matches!(s, RangeState::Pending { .. }))
        })
    }

    pub fn pending_trade_count(&self, ticker: TickerInfo) -> Option<usize> {
        let states = self.entries.get(&FetchKey::Trades { ticker })?;
        states.iter().find_map(|s| match s {
            RangeState::Pending {
                received_trades, ..
            } => Some(*received_trades),
            _ => None,
        })
    }

    pub fn pending_ranges_for(&self, key: FetchKey) -> impl Iterator<Item = (UnixMs, UnixMs)> + '_ {
        self.entries
            .get(&key)
            .into_iter()
            .flat_map(|states| states.iter())
            .flat_map(|s| match s {
                RangeState::Pending { ranges, .. } => ranges.as_slice(),
                _ => &[],
            })
            .copied()
    }

    pub fn defer_ranges(&mut self, key: FetchKey, ranges: Vec<(UnixMs, UnixMs)>) {
        if !ranges.is_empty() {
            let failed_at = UnixMs::now();
            self.entries
                .entry(key)
                .or_default()
                .extend(ranges.into_iter().map(|(from, to)| RangeState::Failed {
                    from,
                    to,
                    failed_at,
                }));
        }
    }

    fn push_pending(
        &mut self,
        key: FetchKey,
        id: Uuid,
        ranges: Vec<(UnixMs, UnixMs)>,
        handle: Handle,
    ) {
        self.entries
            .entry(key)
            .or_default()
            .push(RangeState::Pending {
                id,
                ranges,
                _handle: handle.abort_on_drop(),
                received_trades: 0,
            });
    }

    fn is_expired_failed(state: &RangeState, now: UnixMs) -> bool {
        matches!(
            state,
            RangeState::Failed { failed_at, .. }
                if now.0.saturating_sub(failed_at.0) >= Self::RETRY_AFTER_MS
        )
    }

    fn prune_expired_failed(&mut self, key: FetchKey, now: UnixMs) {
        let remove = if let Some(states) = self.entries.get_mut(&key) {
            states.retain(|s| !Self::is_expired_failed(s, now));
            states.is_empty()
        } else {
            false
        };
        if remove {
            self.entries.remove(&key);
        }
    }

    fn subtract_tracked(
        &mut self,
        key: FetchKey,
        ranges: Vec<(UnixMs, UnixMs)>,
        now: UnixMs,
    ) -> Vec<(UnixMs, UnixMs)> {
        self.prune_expired_failed(key, now);
        let Some(states) = self.entries.get(&key) else {
            return ranges;
        };

        let mut remaining = ranges;
        for state in states {
            let single;
            let tracked = match state {
                RangeState::Pending { ranges, .. } => ranges.as_slice(),
                RangeState::Failed { from, to, .. } => {
                    single = [(*from, *to)];
                    &single
                }
            };
            for &(b_from, b_to) in tracked {
                let mut next = Vec::with_capacity(remaining.len());
                for (r_from, r_to) in remaining {
                    if r_to <= b_from || r_from >= b_to {
                        next.push((r_from, r_to));
                    } else {
                        if r_from < b_from {
                            next.push((r_from, b_from));
                        }
                        if r_to > b_to {
                            next.push((b_to, r_to));
                        }
                    }
                }
                remaining = next;
            }
        }
        remaining
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_kline(
        &mut self,
        sources: &DataSources,
        store: &TickerStore,
        ticker: TickerInfo,
        timeframe: Timeframe,
        raw_from: UnixMs,
        raw_to: UnixMs,
        now: UnixMs,
        tasks: &mut Vec<Task<FetchEvent>>,
    ) {
        let from = raw_from.floor_to(timeframe);
        let to = raw_to.floor_to(timeframe).min(now.floor_to(timeframe));
        if from >= to {
            return;
        }

        let now_1m = now.floor_to(Timeframe::M1);
        let missing = store.missing_kline_ranges(ticker, timeframe, from, to);

        let key = FetchKey::Kline { ticker, timeframe };
        let to_fetch = self.subtract_tracked(key, missing, now);
        if !to_fetch.is_empty() {
            self.spawn_kline_ranges(sources.exchange.clone(), ticker, timeframe, to_fetch, tasks);
        }

        let tail = self.missing_live_1m_tail(store, ticker, timeframe, to, now_1m);
        self.dispatch_m1_tail(sources, ticker, tail, now, tasks);
    }

    fn missing_live_1m_tail(
        &self,
        store: &TickerStore,
        ticker: TickerInfo,
        timeframe: Timeframe,
        to: UnixMs,
        now_1m: UnixMs,
    ) -> Vec<(UnixMs, UnixMs)> {
        if timeframe == Timeframe::M1 {
            return Vec::new();
        }

        let bucket_start = now_1m.floor_to(timeframe);
        if to < bucket_start || bucket_start >= now_1m {
            return Vec::new();
        }

        store.missing_kline_ranges(ticker, Timeframe::M1, bucket_start, now_1m)
    }

    fn incomplete_closed_kline_range(
        &self,
        store: &TickerStore,
        ticker: TickerInfo,
        timeframe: Timeframe,
        now: UnixMs,
    ) -> Option<(UnixMs, UnixMs)> {
        let current_bucket = now.floor_to(timeframe);
        let (start, source) = store.last_closed_kline(ticker, timeframe, current_bucket)?;
        if source == CandleSource::RestClosed {
            return None;
        }
        let end = start.offset_by_timeframe(timeframe, 1);
        (!store
            .missing_kline_ranges(ticker, Timeframe::M1, start, end)
            .is_empty())
        .then_some((start, end))
    }

    fn dispatch_m1_tail(
        &mut self,
        sources: &DataSources,
        ticker: TickerInfo,
        missing: Vec<(UnixMs, UnixMs)>,
        now: UnixMs,
        tasks: &mut Vec<Task<FetchEvent>>,
    ) {
        if missing.is_empty() {
            return;
        }
        let timeframe = Timeframe::M1;
        let key = FetchKey::Kline { ticker, timeframe };
        let ranges = self.subtract_tracked(key, missing, now);
        if !ranges.is_empty() {
            self.spawn_kline_ranges(sources.exchange.clone(), ticker, timeframe, ranges, tasks);
        }
    }

    fn spawn_kline_ranges(
        &mut self,
        handles: AdapterHandles,
        ticker: TickerInfo,
        timeframe: Timeframe,
        ranges: Vec<(UnixMs, UnixMs)>,
        tasks: &mut Vec<Task<FetchEvent>>,
    ) {
        let key = FetchKey::Kline { ticker, timeframe };
        let id = Uuid::new_v4();
        let tracked_ranges = ranges.clone();

        let (task, handle) = Task::sip(
            fetch_klines_ranges(handles, ticker, timeframe, ranges),
            move |progress| match progress {
                KlineRangeProgress::Page(bars) => FetchEvent::KlineBatch {
                    id,
                    ticker,
                    timeframe,
                    bars,
                },
                KlineRangeProgress::RangeFinished { from, to, has_data } => {
                    FetchEvent::KlineRangeFinished {
                        id,
                        ticker,
                        timeframe,
                        from,
                        to,
                        empty: !has_data,
                    }
                }
            },
            move |result| match result {
                Ok(()) => FetchEvent::KlinesFinished {
                    id,
                    ticker,
                    timeframe,
                },
                Err(err) => {
                    log::error!("Kline fetch failed: {err}");
                    FetchEvent::Failed {
                        id: Some(id),
                        key,
                        error: err.ui_message(),
                    }
                }
            },
        )
        .abortable();

        self.push_pending(key, id, tracked_ranges, handle);
        tasks.push(task);
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_oi(
        &mut self,
        sources: &DataSources,
        store: &TickerStore,
        ticker: TickerInfo,
        timeframe: Timeframe,
        from: UnixMs,
        to: UnixMs,
        now: UnixMs,
        tasks: &mut Vec<Task<FetchEvent>>,
    ) {
        if !supports_open_interest(ticker, timeframe) || from >= to {
            return;
        }

        let missing = store.missing_oi_ranges(ticker, timeframe, from, to);

        let key = FetchKey::OpenInterest { ticker, timeframe };
        let to_fetch = self.subtract_tracked(key, missing, now);
        if to_fetch.is_empty() {
            return;
        }

        let id = Uuid::new_v4();
        let tracked_ranges = to_fetch.clone();
        let handles = sources.exchange.clone();

        let (task, handle) = Task::sip(
            sipper(async move |mut progress| {
                for (from, to) in to_fetch {
                    let data = handles
                        .fetch_open_interest(ticker, timeframe, Some((from, to)))
                        .await?;
                    let series = OpenInterestSeries::from_points(
                        data.into_iter()
                            .filter(|point| {
                                from <= point.time && point.time < to && point.value.is_finite()
                            })
                            .map(|point| (point.time, point.value)),
                    );
                    progress.send((from, to, series)).await;
                }
                Ok::<(), AdapterError>(())
            }),
            move |(from, to, series)| FetchEvent::OpenInterest {
                id,
                ticker,
                timeframe,
                from,
                to,
                series,
            },
            move |result| match result {
                Ok(()) => FetchEvent::OpenInterestFinished {
                    id,
                    ticker,
                    timeframe,
                },
                Err(error) => {
                    log::error!("Open Interest fetch failed: {error}");
                    FetchEvent::Failed {
                        id: Some(id),
                        key,
                        error: error.ui_message(),
                    }
                }
            },
        )
        .abortable();

        self.push_pending(key, id, tracked_ranges, handle);
        tasks.push(task);
    }

    fn dispatch_trades(
        &mut self,
        sources: &DataSources,
        store: &TickerStore,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
        now: UnixMs,
        tasks: &mut Vec<Task<FetchEvent>>,
    ) {
        let to = to.min(now);
        if from >= to {
            return;
        }
        let key = FetchKey::Trades { ticker };
        if self.is_pending(key) {
            return;
        }
        let Some((span_from, span_to)) = self
            .subtract_tracked(key, vec![(from, to)], now)
            .into_iter()
            .rev()
            .filter_map(|(from, to)| store.first_fetchable_trade_gap(ticker, from, to))
            .find(|&(from, to)| from < to)
        else {
            return;
        };

        let is_binance = matches!(
            ticker.exchange(),
            Exchange::BinanceSpot | Exchange::BinanceLinear | Exchange::BinanceInverse
        );
        let mode = trade_fetch_mode();
        let server = sources.server.clone();
        let data_path = data::data_path(Some("market_data/binance/"));

        if server.is_none() {
            let error = if mode == TradeFetchMode::Server {
                log::error!(
                    "Server mode selected but server URL is invalid, check Network Manager settings"
                );
                Some("Server mode selected but the server URL is invalid.".to_string())
            } else if !is_binance {
                log::warn!(
                    "Trade fetch via exchange API is only supported for Binance, got {}",
                    ticker.exchange()
                );
                Some(format!(
                    "Trade fetch via exchange API is only supported for Binance, got {}",
                    ticker.exchange()
                ))
            } else {
                None
            };

            if let Some(error) = error {
                self.entries
                    .entry(key)
                    .or_default()
                    .push(RangeState::Failed {
                        from: span_from,
                        to: span_to,
                        failed_at: now,
                    });
                tasks.push(Task::done(FetchEvent::Failed {
                    id: None,
                    key,
                    error,
                }));
                return;
            }
        }

        let id = Uuid::new_v4();
        let (task, handle) = Task::sip(
            fetch_trades_paged(
                server,
                sources.exchange.clone(),
                ticker,
                span_from,
                span_to,
                data_path,
            ),
            move |(from, page)| FetchEvent::TradeBatch {
                id,
                ticker,
                batch: page.trades,
                from,
                to: page.next_from,
            },
            move |result| match result {
                Ok(()) => FetchEvent::TradesFinished { id, ticker },
                Err(err) => {
                    log::error!("Trade fetch failed: {err}");
                    FetchEvent::Failed {
                        id: Some(id),
                        key,
                        error: err.ui_message(),
                    }
                }
            },
        )
        .abortable();

        self.push_pending(key, id, vec![(span_from, span_to)], handle);
        tasks.push(task);
    }
}

enum KlineRangeProgress {
    Page(Vec<Kline>),
    RangeFinished {
        from: UnixMs,
        to: UnixMs,
        has_data: bool,
    },
}

fn fetch_klines_ranges(
    handles: AdapterHandles,
    ticker_info: TickerInfo,
    timeframe: Timeframe,
    ranges: Vec<(UnixMs, UnixMs)>,
) -> impl Straw<(), KlineRangeProgress, AdapterError> {
    sipper(async move |mut progress| {
        for (from_time, to_time) in ranges {
            let mut cursor = from_time;
            let mut range_has_data = false;

            while cursor < to_time {
                let page = handles
                    .fetch_klines_page(ticker_info, timeframe, cursor, to_time)
                    .await?;
                let next_cursor = advance_kline_page(cursor, to_time, &page)?;
                if !page.data.is_empty() {
                    range_has_data = true;
                    progress.send(KlineRangeProgress::Page(page.data)).await;
                }
                cursor = next_cursor;
            }

            progress
                .send(KlineRangeProgress::RangeFinished {
                    from: from_time,
                    to: to_time,
                    has_data: range_has_data,
                })
                .await;
        }

        Ok(())
    })
}

fn advance_kline_page(
    cursor: UnixMs,
    end: UnixMs,
    page: &KlinePage,
) -> Result<UnixMs, AdapterError> {
    if page.next_from <= cursor {
        return Err(AdapterError::ParseError(
            "Kline paging range did not advance".to_string(),
        ));
    }
    if page.next_from > end {
        return Err(AdapterError::ParseError(
            "Kline paging cursor exceeded requested end".to_string(),
        ));
    }
    Ok(page.next_from)
}

/// Stream each confirmed half-open interval before requesting the next page.
fn fetch_trades_paged(
    server: Option<ServerClient>,
    handles: AdapterHandles,
    ticker_info: TickerInfo,
    from: UnixMs,
    to: UnixMs,
    data_path: PathBuf,
) -> impl Straw<(), (UnixMs, TradePage), AdapterError> {
    sipper(async move |mut progress| {
        let mut cursor = from;
        while cursor < to {
            let page = if let Some(client) = &server {
                client
                    .fetch_trades_arrow(ticker_info, cursor, to, ARROW_LIMIT)
                    .await?
            } else {
                handles
                    .fetch_trades(ticker_info, cursor, to, Some(data_path.clone()))
                    .await?
            };

            let next_from = page.next_from;
            if next_from <= cursor || next_from > to {
                return Err(AdapterError::ParseError(
                    "Trade page could not confirm coverage past its starting timestamp".into(),
                ));
            }
            progress.send((cursor, page)).await;
            cursor = next_from;
        }
        Ok(())
    })
}
