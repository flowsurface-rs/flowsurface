use data::TickerStore;
use data::chart::kline::OpenInterestSeries;
use data::chart::kline::fetch_plan::supports_open_interest;
use data::store::KlineLookup;
use exchange::adapter::{AdapterError, AdapterHandles, Exchange, KlinePage};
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

/// Maximum trades to request per Arrow IPC call to server.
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
        id: Option<Uuid>,
        ticker: TickerInfo,
        timeframe: Timeframe,
        bars: Vec<Kline>,
        is_done: bool,
        has_data: bool,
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
        series: OpenInterestSeries,
    },
    TradeBatch {
        id: Uuid,
        ticker: TickerInfo,
        batch: Vec<Trade>,
        until_time: UnixMs,
        is_done: bool,
        has_data: bool,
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
            Self::KlineBatch { id, .. } | Self::Failed { id, .. } => *id,
            Self::KlineRangeFinished { id, .. }
            | Self::OpenInterest { id, .. }
            | Self::TradeBatch { id, .. } => Some(*id),
        }
    }

    pub fn key(&self) -> FetchKey {
        match self {
            Self::KlineBatch {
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
            } => FetchKey::OpenInterest {
                ticker: *ticker,
                timeframe: *timeframe,
            },
            Self::TradeBatch { ticker, .. } => FetchKey::Trades { ticker: *ticker },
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
                    self.dispatch_trades(sources, ticker, demand.from, demand.to, now, &mut tasks);
                }
            }
        }

        Task::batch(tasks)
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
            FetchEvent::KlineBatch { is_done: false, .. } => {}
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
            FetchEvent::KlineBatch { is_done: true, .. } => {
                states.remove(pos);
            }
            FetchEvent::OpenInterest { series, .. } => {
                let removed = states.remove(pos);
                if series.is_empty()
                    && let RangeState::Pending { ranges, .. } = removed
                {
                    for (from, to) in ranges {
                        states.push(RangeState::Failed {
                            from,
                            to,
                            failed_at: UnixMs::now(),
                        });
                    }
                }
            }
            FetchEvent::TradeBatch {
                batch,
                is_done: false,
                ..
            } => {
                if let RangeState::Pending {
                    received_trades, ..
                } = &mut states[pos]
                {
                    *received_trades = received_trades.saturating_add(batch.len());
                }
            }
            FetchEvent::TradeBatch {
                is_done: true,
                has_data,
                ..
            } => {
                let removed = states.remove(pos);
                if !has_data && let RangeState::Pending { ranges, .. } = removed {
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
            if let Some(range) = store.incomplete_closed_kline_range(ticker, timeframe, now) {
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

    fn prune_expired_failed(&mut self, key: FetchKey, now: UnixMs) {
        if let Some(states) = self.entries.get_mut(&key) {
            states.retain(|s| match s {
                RangeState::Failed { failed_at, .. } => {
                    now.0.saturating_sub(failed_at.0) < Self::RETRY_AFTER_MS
                }
                _ => true,
            });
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
        let plan = store.plan_kline_fetch(ticker, timeframe, from, to, now_1m);

        let (cached, missing) = match plan.lookup {
            KlineLookup::Hit(cached) => (cached, Vec::new()),
            KlineLookup::Partial { cached, missing } => (cached, missing),
            KlineLookup::Miss(f, t) => (Vec::new(), vec![(f, t)]),
        };

        let key = FetchKey::Kline { ticker, timeframe };
        let to_fetch = self.subtract_tracked(key, missing, now);
        if !cached.is_empty() {
            tasks.push(Task::done(FetchEvent::KlineBatch {
                id: None,
                ticker,
                timeframe,
                bars: cached,
                is_done: to_fetch.is_empty(),
                has_data: true,
            }));
        }
        if !to_fetch.is_empty() {
            self.spawn_kline_ranges(sources.exchange.clone(), ticker, timeframe, to_fetch, tasks);
        }

        self.dispatch_m1_tail(sources, ticker, plan.missing_live_1m, now, tasks);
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
                    id: Some(id),
                    ticker,
                    timeframe,
                    bars,
                    is_done: false,
                    has_data: true,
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
                Ok(has_data) => FetchEvent::KlineBatch {
                    id: Some(id),
                    ticker,
                    timeframe,
                    bars: Vec::new(),
                    is_done: true,
                    has_data,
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

        self.entries
            .entry(key)
            .or_default()
            .push(RangeState::Pending {
                id,
                ranges: tracked_ranges,
                _handle: handle.abort_on_drop(),
                received_trades: 0,
            });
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

        let fetch = async move {
            let mut combined = OpenInterestSeries::default();
            for (f, t) in to_fetch {
                let data = handles
                    .fetch_open_interest(ticker, timeframe, Some((f, t)))
                    .await?;
                combined.extend(data.into_iter().map(|point| (point.time, point.value)));
            }
            Ok::<OpenInterestSeries, AdapterError>(combined)
        };

        let (task, handle) = Task::perform(
            iced::futures::TryFutureExt::map_err(fetch, move |err| {
                log::error!("Open Interest fetch failed: {err}");
                err.ui_message()
            }),
            move |result| match result {
                Ok(series) => FetchEvent::OpenInterest {
                    id,
                    ticker,
                    timeframe,
                    series,
                },
                Err(error) => FetchEvent::Failed {
                    id: Some(id),
                    key,
                    error,
                },
            },
        )
        .abortable();

        self.entries
            .entry(key)
            .or_default()
            .push(RangeState::Pending {
                id,
                ranges: tracked_ranges,
                _handle: handle.abort_on_drop(),
                received_trades: 0,
            });
        tasks.push(task);
    }

    fn dispatch_trades(
        &mut self,
        sources: &DataSources,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
        now: UnixMs,
        tasks: &mut Vec<Task<FetchEvent>>,
    ) {
        if from >= to {
            return;
        }

        let key = FetchKey::Trades { ticker };
        if self.is_pending(key) {
            return;
        }

        let to_fetch = self.subtract_tracked(key, vec![(from, to)], now);
        let Some(&(span_from, span_to)) = to_fetch.first() else {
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
            move |batch| FetchEvent::TradeBatch {
                id,
                ticker,
                batch,
                until_time: span_to,
                is_done: false,
                has_data: true,
            },
            move |result| match result {
                Ok(has_data) => FetchEvent::TradeBatch {
                    id,
                    ticker,
                    batch: Vec::new(),
                    until_time: span_to,
                    is_done: true,
                    has_data,
                },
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

        self.entries
            .entry(key)
            .or_default()
            .push(RangeState::Pending {
                id,
                ranges: vec![(span_from, span_to)],
                _handle: handle.abort_on_drop(),
                received_trades: 0,
            });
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
) -> impl Straw<bool, KlineRangeProgress, AdapterError> {
    sipper(async move |mut progress| {
        let mut had_any_data = false;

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
                    had_any_data = true;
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

        Ok(had_any_data)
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

/// Fetch trades from the configured source using a single forward-paging
/// loop (oldest → newest).
///
/// Returns `Ok(true)` when at least one trade was received, `Ok(false)`
/// when the source confirmed the range has no data.
pub fn fetch_trades_paged(
    server: Option<ServerClient>,
    handles: AdapterHandles,
    ticker_info: TickerInfo,
    from_time: UnixMs,
    to_time: UnixMs,
    data_path: PathBuf,
) -> impl Straw<bool, Vec<Trade>, AdapterError> {
    sipper(async move |mut progress| {
        let mut cursor = from_time;
        let mut had_data = false;

        while cursor < to_time {
            let prev_cursor = cursor;

            if let Some(ref client) = server {
                let parsed = client
                    .fetch_trades_arrow(ticker_info, cursor, to_time, ARROW_LIMIT)
                    .await?;

                let is_empty = parsed.raw_row_count == 0;
                if !is_empty {
                    had_data = had_data || !parsed.trades.is_empty();
                    cursor = parsed.last_ts.map_or(cursor, |t| t.saturating_add(1));
                }
                if !parsed.trades.is_empty() {
                    progress.send(parsed.trades).await;
                }
                if is_empty {
                    break;
                }
            } else {
                let batch = handles
                    .fetch_trades(ticker_info, cursor, Some(data_path.clone()))
                    .await?;

                if batch.is_empty() {
                    break;
                }

                had_data = true;
                cursor = batch.last().map_or(cursor, |t| t.time.saturating_add(1));
                progress.send(batch).await;
            }

            if cursor <= prev_cursor {
                log::error!(
                    "paging cursor did not advance past {prev_cursor:?} despite a non-empty response; \
             aborting to avoid an infinite loop (source may be malformed)"
                );
                return Err(AdapterError::ParseError(
                    "Source may be malformed. Check logs for details.".to_string(),
                ));
            }
        }

        Ok(had_data)
    })
}
