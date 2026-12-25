use data::TickerStore;
use data::chart::kline::OpenInterestSeries;
use data::chart::kline::fetch_plan::supports_open_interest;
use exchange::adapter::{AdapterError, AdapterHandles, Exchange, TradePage};
use exchange::{Kline, TickerInfo, Timeframe, UnixMs};
use iced::{
    Task,
    task::{Handle, Straw, sipper},
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::PathBuf;
use std::sync::RwLock;
use uuid::Uuid;

use super::server::ServerClient;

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

impl FetchDemand {
    pub fn with_live_tail(self, now: UnixMs) -> impl Iterator<Item = Self> {
        std::iter::once(self).chain(self.live_tail(now))
    }

    fn live_tail(self, now: UnixMs) -> Option<Self> {
        let FetchKey::Kline { ticker, timeframe } = self.key else {
            return None;
        };
        if timeframe == Timeframe::M1 || self.to.floor_to(timeframe) < now.floor_to(timeframe) {
            return None;
        }
        let settled = now.saturating_sub(FetchCoordinator::KLINE_SETTLE_MS);
        let from = settled.floor_to(timeframe);
        let to = settled.floor_to(Timeframe::M1);
        (from < to).then_some(Self {
            key: FetchKey::Kline {
                ticker,
                timeframe: Timeframe::M1,
            },
            from,
            to,
        })
    }
}

#[derive(Debug, Clone)]
pub enum FetchEvent {
    KlineBatch {
        id: Uuid,
        ticker: TickerInfo,
        timeframe: Timeframe,
        page: (UnixMs, UnixMs),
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
        dispatched: data::store::LiveTradeCursor,
        id: Uuid,
        ticker: TickerInfo,
        from: UnixMs,
        pages: Vec<TradePage>,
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

pub struct TradeInterest {
    pub pane: Uuid,
    pub ticker: TickerInfo,
    pub windows: Vec<(UnixMs, UnixMs)>,
}

impl TradeInterest {
    fn owner(
        interests: &[Self],
        ticker: TickerInfo,
        previous: Option<Uuid>,
        remaining: &[(UnixMs, UnixMs)],
    ) -> Option<Uuid> {
        let mut matching = interests.iter().filter(|i| i.ticker == ticker);
        if let Some(owner) = previous
            && matching.clone().any(|i| i.pane == owner)
        {
            return Some(owner);
        }
        matching
            .find(|i| {
                remaining.iter().all(|&(from, to)| {
                    i.windows
                        .iter()
                        .any(|&(start, end)| start <= from && to <= end)
                })
            })
            .map(|i| i.pane)
    }
}

enum RangeState {
    Pending {
        id: Uuid,
        ranges: Vec<(UnixMs, UnixMs)>,
        started_from: Option<UnixMs>,
        visible_ranges: Option<Vec<(UnixMs, UnixMs)>>,
        _handle: Handle,
        trade_owner: Option<Uuid>,
        received_trades: usize,
    },
    NoData {
        from: UnixMs,
        to: UnixMs,
    },
    Failed {
        from: UnixMs,
        to: UnixMs,
        failed_at: UnixMs,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KlineRangeStatus {
    Pending,
    Failed,
    Idle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TradeFetchProgress {
    pub from: UnixMs,
    pub to: UnixMs,
    pub pct: u8,
}

fn ranges_overlap(ranges: &[(UnixMs, UnixMs)], windows: &[(UnixMs, UnixMs)]) -> bool {
    windows.iter().any(|&(w_from, w_to)| {
        w_from < w_to
            && ranges
                .iter()
                .any(|&(r_from, r_to)| r_from < r_to && r_from < w_to && w_from < r_to)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum UnsupportedTradeFetch {
    MissingServer,
    UnsupportedExchange(Exchange),
}

pub struct FetchCoordinator {
    exchange: AdapterHandles,
    server: Option<ServerClient>,
    entries: FxHashMap<FetchKey, Vec<RangeState>>,
    warned_unsupported_trades: FxHashSet<UnsupportedTradeFetch>,
}

impl FetchCoordinator {
    const RETRY_AFTER_MS: u64 = 30_000;
    const TRADE_SETTLE_MS: u64 = 5_000;
    const KLINE_SETTLE_MS: u64 = 5_000;

    pub fn new(exchange: AdapterHandles, server: Option<ServerClient>) -> Self {
        Self {
            exchange,
            server,
            entries: FxHashMap::default(),
            warned_unsupported_trades: FxHashSet::default(),
        }
    }

    pub fn dispatch(
        &mut self,
        store: &TickerStore,
        demands: impl IntoIterator<Item = FetchDemand>,
    ) -> Task<FetchEvent> {
        let mut tasks = Vec::new();
        let now = UnixMs::now();

        for demand in demands.into_iter().flat_map(|d| d.with_live_tail(now)) {
            match demand.key {
                FetchKey::Kline { ticker, timeframe } => {
                    self.dispatch_kline(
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
                    self.dispatch_trades(store, ticker, demand.from, demand.to, now, &mut tasks);
                }
            }
        }

        Task::batch(tasks)
    }

    fn retain_trade_owners(&mut self, interests: &[TradeInterest], fetch_enabled: bool) {
        for (key, states) in &mut self.entries {
            if let FetchKey::Trades { ticker } = key {
                states.retain_mut(|state| match state {
                    RangeState::Pending {
                        ranges,
                        trade_owner,
                        ..
                    } => {
                        *trade_owner =
                            TradeInterest::owner(interests, *ticker, *trade_owner, ranges);
                        fetch_enabled && trade_owner.is_some()
                    }
                    _ => true,
                });
            }
        }
    }

    pub fn maintain_trades(
        &mut self,
        store: &TickerStore,
        interests: &[TradeInterest],
        gaps: impl IntoIterator<Item = FetchDemand>,
    ) -> Task<FetchEvent> {
        let fetch_enabled = is_trade_fetch_enabled();
        self.retain_trade_owners(interests, fetch_enabled);
        if !fetch_enabled {
            return Task::none();
        }

        let tasks = self.dispatch(store, gaps);
        self.retain_trade_owners(interests, true);
        tasks
    }

    fn record_empty(states: &mut Vec<RangeState>, mut from: UnixMs, mut to: UnixMs) {
        // Give newly closed intervals another chance if publication is delayed.
        let now = UnixMs::now();
        if to > now.saturating_sub(Self::RETRY_AFTER_MS) {
            states.push(RangeState::Failed {
                from,
                to,
                failed_at: now,
            });
            return;
        }
        states.retain(|state| {
            if let RangeState::NoData {
                from: start,
                to: end,
            } = *state
                && start <= to
                && from <= end
            {
                from = from.min(start);
                to = to.max(end);
                return false;
            }
            true
        });
        states.push(RangeState::NoData { from, to });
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
                if let RangeState::Pending {
                    ranges,
                    visible_ranges,
                    ..
                } = &mut states[pos]
                {
                    ranges.retain(|&range| range != (*from, *to));
                    if let Some(visible) = visible_ranges {
                        visible.retain(|&(r_from, r_to)| r_to <= *from || r_from >= *to);
                    }
                }
                if *empty {
                    Self::record_empty(states, *from, *to);
                }
                return false;
            }
            FetchEvent::KlinesFinished { .. }
            | FetchEvent::OpenInterestFinished { .. }
            | FetchEvent::TradesFinished { .. } => {
                states.remove(pos);
            }
            FetchEvent::OpenInterest {
                from, to, series, ..
            } => {
                if let RangeState::Pending { ranges, .. } = &mut states[pos] {
                    ranges.retain(|&range| range != (*from, *to));
                }
                if series.is_empty() {
                    Self::record_empty(states, *from, *to);
                    return false;
                }
            }
            FetchEvent::TradeBatch { pages, .. } => {
                if let RangeState::Pending {
                    ranges,
                    received_trades,
                    ..
                } = &mut states[pos]
                {
                    for page in pages {
                        *received_trades = received_trades.saturating_add(page.trades.len());
                        for (start, _) in &mut *ranges {
                            *start = page.next_from;
                        }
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

    pub fn reconcile(&mut self, active: &FxHashSet<FetchKey>) {
        for (key, states) in &mut self.entries {
            if !active.contains(key) {
                states.retain(|s| matches!(s, RangeState::Failed { .. }));
            }
        }
        self.entries.retain(|_, states| !states.is_empty());
    }

    pub fn pending_activity(
        &self,
        key: FetchKey,
        windows: Option<&[(UnixMs, UnixMs)]>,
    ) -> Option<usize> {
        let states = self.entries.get(&key)?;
        states.iter().find_map(|s| match s {
            RangeState::Pending {
                ranges,
                visible_ranges,
                received_trades,
                ..
            } => {
                let visible = visible_ranges.as_deref().unwrap_or(ranges);
                let active = match windows {
                    Some(windows) => ranges_overlap(visible, windows),
                    None => visible.iter().any(|&(from, to)| from < to),
                };
                active.then_some(*received_trades)
            }
            _ => None,
        })
    }

    pub fn is_pending(&self, key: FetchKey) -> bool {
        self.pending_activity(key, None).is_some()
    }

    pub fn owns_trade_fetch(&self, ticker: TickerInfo, pane: Uuid) -> bool {
        self.entries
            .get(&FetchKey::Trades { ticker })
            .is_some_and(|states| {
                states.iter().any(
                    |s| matches!(s,RangeState::Pending{trade_owner:Some(owner),..} if *owner==pane),
                )
            })
    }

    pub fn trade_fetch_progress(
        &self,
        ticker: TickerInfo,
        windows: Option<&[(UnixMs, UnixMs)]>,
    ) -> Option<TradeFetchProgress> {
        let states = self.entries.get(&FetchKey::Trades { ticker })?;
        states.iter().find_map(|s| match s {
            RangeState::Pending {
                ranges,
                started_from,
                ..
            } => {
                let &(cursor, end) = ranges.first()?;
                let active = match windows {
                    Some(windows) => ranges_overlap(ranges, windows),
                    None => cursor < end,
                };
                if !active {
                    return None;
                }

                let started = (*started_from)?;
                let total = end.saturating_diff(started);
                (total > 0).then(|| {
                    let done = cursor.saturating_diff(started);
                    let pct = ((u128::from(done) * 100) / u128::from(total)).min(99) as u8;
                    TradeFetchProgress {
                        from: started,
                        to: end,
                        pct,
                    }
                })
            }
            _ => None,
        })
    }

    pub fn is_kline_settled(timeframe: Timeframe, target: UnixMs, now: UnixMs) -> bool {
        target.offset_by_timeframe(timeframe, 1) <= now.saturating_sub(Self::KLINE_SETTLE_MS)
    }

    pub fn kline_range_status(
        &self,
        ticker: TickerInfo,
        timeframe: Timeframe,
        target: UnixMs,
    ) -> KlineRangeStatus {
        let end = target.offset_by_timeframe(timeframe, 1);
        let now = UnixMs::now();
        let mut status = KlineRangeStatus::Idle;
        let tail = timeframe != Timeframe::M1 && end > now.saturating_sub(Self::KLINE_SETTLE_MS);

        for timeframe in [timeframe].into_iter().chain(tail.then_some(Timeframe::M1)) {
            let key = FetchKey::Kline { ticker, timeframe };
            for state in self.entries.get(&key).into_iter().flatten() {
                match state {
                    RangeState::Pending { ranges, .. }
                        if ranges_overlap(ranges, &[(target, end)]) =>
                    {
                        return KlineRangeStatus::Pending;
                    }
                    RangeState::Failed { from, to, .. }
                        if *from < end && *to > target && !Self::is_expired_failed(state, now) =>
                    {
                        status = KlineRangeStatus::Failed
                    }
                    _ => {}
                }
            }
        }
        status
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
        visible_ranges: Option<Vec<(UnixMs, UnixMs)>>,
        handle: Handle,
    ) {
        let started_from = ranges.first().map(|&(from, _)| from);
        self.entries
            .entry(key)
            .or_default()
            .push(RangeState::Pending {
                id,
                ranges,
                started_from,
                visible_ranges,
                _handle: handle.abort_on_drop(),
                trade_owner: None,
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

    fn subtract_interval(
        remaining: Vec<(UnixMs, UnixMs)>,
        b_from: UnixMs,
        b_to: UnixMs,
    ) -> Vec<(UnixMs, UnixMs)> {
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
        next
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
                RangeState::NoData { from, to } | RangeState::Failed { from, to, .. } => {
                    single = [(*from, *to)];
                    &single
                }
            };
            for &(b_from, b_to) in tracked {
                remaining = Self::subtract_interval(remaining, b_from, b_to);
            }
        }
        remaining
    }

    fn unsupported_trade_fetch(&self, ticker: TickerInfo) -> Option<UnsupportedTradeFetch> {
        if self.server.is_some() {
            return None;
        }

        let is_binance = matches!(
            ticker.exchange(),
            Exchange::BinanceSpot | Exchange::BinanceLinear | Exchange::BinanceInverse
        );
        if trade_fetch_mode() == TradeFetchMode::Server {
            Some(UnsupportedTradeFetch::MissingServer)
        } else if !is_binance {
            Some(UnsupportedTradeFetch::UnsupportedExchange(
                ticker.exchange(),
            ))
        } else {
            None
        }
    }

    fn supports_trade_fetch(&self, ticker: TickerInfo) -> bool {
        self.unsupported_trade_fetch(ticker).is_none()
    }

    pub fn unfulfilled_trade_gap(
        &self,
        store: &TickerStore,
        ticker: TickerInfo,
        windows: &[(UnixMs, UnixMs)],
    ) -> Option<(UnixMs, UnixMs)> {
        if !self.supports_trade_fetch(ticker) {
            return None;
        }

        let now = UnixMs::now();
        let ceiling = Self::trade_ceiling(store, ticker, now);
        let states = self.entries.get(&FetchKey::Trades { ticker });

        for &(from, to) in windows {
            let to = to.min(ceiling);
            if from >= to {
                continue;
            }

            let mut remaining = vec![(from, to)];
            if let Some(states) = states {
                for state in states {
                    match *state {
                        RangeState::NoData {
                            from: b_from,
                            to: b_to,
                        } => {
                            remaining = Self::subtract_interval(remaining, b_from, b_to);
                        }
                        RangeState::Failed {
                            from: b_from,
                            to: b_to,
                            ..
                        } if !Self::is_expired_failed(state, now) => {
                            remaining = Self::subtract_interval(remaining, b_from, b_to);
                        }
                        RangeState::Pending { .. } | RangeState::Failed { .. } => {}
                    }
                }
            }

            for (r_from, r_to) in remaining {
                if let Some((g_from, g_to)) = store.first_fetchable_trade_gap(ticker, r_from, r_to)
                    && g_from < g_to
                {
                    return Some((g_from, g_to));
                }
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_kline(
        &mut self,
        store: &TickerStore,
        ticker: TickerInfo,
        timeframe: Timeframe,
        raw_from: UnixMs,
        raw_to: UnixMs,
        now: UnixMs,
        tasks: &mut Vec<Task<FetchEvent>>,
    ) {
        let from = raw_from.floor_to(timeframe);
        let settled = now.saturating_sub(Self::KLINE_SETTLE_MS);
        let to = raw_to.floor_to(timeframe).min(settled.floor_to(timeframe));
        if from < to {
            let missing = store.missing_kline_ranges(ticker, timeframe, from, to);

            let key = FetchKey::Kline { ticker, timeframe };
            let to_fetch = self.subtract_tracked(key, missing, now);
            if !to_fetch.is_empty() {
                self.spawn_kline_ranges(store, ticker, timeframe, to_fetch, tasks);
            }
        }
    }

    fn spawn_kline_ranges(
        &mut self,
        store: &TickerStore,
        ticker: TickerInfo,
        timeframe: Timeframe,
        ranges: Vec<(UnixMs, UnixMs)>,
        tasks: &mut Vec<Task<FetchEvent>>,
    ) {
        let key = FetchKey::Kline { ticker, timeframe };
        let id = Uuid::new_v4();
        let tracked_ranges = ranges.clone();
        let visible_ranges = ranges
            .iter()
            .flat_map(|&(from, to)| store.uncovered_kline_ranges(ticker, timeframe, from, to))
            .collect();
        let handles = self.exchange.clone();

        let (task, handle) = Task::sip(
            fetch_klines_ranges(handles, ticker, timeframe, ranges),
            move |progress| match progress {
                KlineRangeProgress::Page(page, bars) => FetchEvent::KlineBatch {
                    page,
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

        self.push_pending(key, id, tracked_ranges, Some(visible_ranges), handle);
        tasks.push(task);
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_oi(
        &mut self,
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

        let from = from.max(
            ticker
                .exchange()
                .earliest_open_interest_time(now, timeframe),
        );
        let missing = store.missing_oi_ranges(ticker, timeframe, from, to);

        let key = FetchKey::OpenInterest { ticker, timeframe };
        let to_fetch = self.subtract_tracked(key, missing, now);
        if to_fetch.is_empty() {
            return;
        }

        let id = Uuid::new_v4();
        let tracked_ranges = to_fetch.clone();
        let handles = self.exchange.clone();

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

        self.push_pending(key, id, tracked_ranges, None, handle);
        tasks.push(task);
    }

    fn trade_ceiling(store: &TickerStore, ticker: TickerInfo, now: UnixMs) -> UnixMs {
        if store.has_live_trade_coverage(ticker) {
            now
        } else {
            now.saturating_sub(Self::TRADE_SETTLE_MS)
                .floor_to(Timeframe::M1)
        }
    }

    pub fn manual_trade_gaps(
        &mut self,
        store: &TickerStore,
        ticker: TickerInfo,
        windows: &[(UnixMs, UnixMs)],
        requested_at: UnixMs,
    ) -> Result<Vec<FetchDemand>, &'static str> {
        let key = FetchKey::Trades { ticker };
        let ceiling = Self::trade_ceiling(store, ticker, requested_at);
        let gaps: Vec<_> = windows
            .iter()
            .filter_map(|&(from, to)| {
                let (from, to) = store.first_fetchable_trade_gap(ticker, from, to.min(ceiling))?;
                Some(FetchDemand { key, from, to })
            })
            .collect();
        if gaps.is_empty() {
            return Ok(gaps);
        }

        if !self.check_trade_fetch_support(ticker) {
            return Err("Trade history unavailable. Check Network settings.");
        }

        if let Some(states) = self.entries.get_mut(&key) {
            for state in states.iter() {
                if let RangeState::Failed {
                    from,
                    to,
                    failed_at,
                } = state
                    && ranges_overlap(&[(*from, *to)], windows)
                    && *failed_at >= requested_at
                {
                    return Err("Trade fetch failed. Load again to retry.");
                }
            }
            // A new manual request can retry before the automatic backoff expires.
            states.retain(|state| match state {
                RangeState::Failed { from, to, .. } => !ranges_overlap(&[(*from, *to)], windows),
                _ => true,
            });
        }
        Ok(gaps)
    }

    fn dispatch_trades(
        &mut self,
        store: &TickerStore,
        ticker: TickerInfo,
        from: UnixMs,
        to: UnixMs,
        now: UnixMs,
        tasks: &mut Vec<Task<FetchEvent>>,
    ) {
        let to = to.min(Self::trade_ceiling(store, ticker, now));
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

        if !self.check_trade_fetch_support(ticker) {
            return;
        }

        let server = self.server.clone();
        let data_path = data::data_path(Some("market_data/binance/"));
        let id = Uuid::new_v4();
        let dispatched = store.live_trade_cursor();
        let (task, handle) = Task::sip(
            fetch_trades_paged(
                server,
                self.exchange.clone(),
                ticker,
                span_from,
                span_to,
                data_path,
            ),
            move |(from, pages)| FetchEvent::TradeBatch {
                dispatched,
                id,
                ticker,
                from,
                pages,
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

        self.push_pending(key, id, vec![(span_from, span_to)], None, handle);
        tasks.push(task);
    }

    fn check_trade_fetch_support(&mut self, ticker: TickerInfo) -> bool {
        let Some(reason) = self.unsupported_trade_fetch(ticker) else {
            if self.server.is_some() {
                self.warned_unsupported_trades
                    .remove(&UnsupportedTradeFetch::MissingServer);
            }
            return true;
        };

        if self.warned_unsupported_trades.insert(reason) {
            match reason {
                UnsupportedTradeFetch::MissingServer => log::error!(
                    "Server mode selected but server URL is invalid, check Network Manager settings"
                ),
                UnsupportedTradeFetch::UnsupportedExchange(exchange) => log::warn!(
                    "Trade fetch via exchange API is only supported for Binance, got {exchange}"
                ),
            }
        }
        false
    }
}

enum KlineRangeProgress {
    Page((UnixMs, UnixMs), Vec<Kline>),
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
        let page_span = timeframe.to_milliseconds() * ticker_info.exchange().max_kline_fetch_bars();
        for (from_time, to_time) in ranges {
            // Extend recent history backwards so each page prepends instead of opening a gap.
            let mut end = to_time;
            let mut range_has_data = false;

            while from_time < end {
                let start = end.saturating_sub(page_span).max(from_time);
                let page = handles
                    .fetch_klines_page(ticker_info, timeframe, start, end)
                    .await?;
                if page.next_from != end {
                    return Err(AdapterError::ParseError(
                        "Kline page did not cover the requested interval".to_string(),
                    ));
                }
                range_has_data |= !page.data.is_empty();
                progress
                    .send(KlineRangeProgress::Page((start, end), page.data))
                    .await;
                end = start;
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

/// Publish bursts together, retaining each page boundary for live-trade race checks.
fn fetch_trades_paged(
    server: Option<ServerClient>,
    handles: AdapterHandles,
    ticker_info: TickerInfo,
    from: UnixMs,
    to: UnixMs,
    data_path: PathBuf,
) -> impl Straw<(), (UnixMs, Vec<TradePage>), AdapterError> {
    use tokio::time::{Duration, Instant, timeout_at};

    const BATCH_WINDOW: Duration = Duration::from_millis(100);
    const MAX_BATCH_TRADES: usize = 32_000;

    sipper(async move |mut progress| {
        let fetch_page = async |cursor| {
            let page = if let Some(client) = &server {
                client
                    .fetch_trades_arrow(ticker_info, cursor, to, ARROW_LIMIT)
                    .await?
            } else {
                handles
                    .fetch_trades(ticker_info, cursor, to, Some(data_path.clone()))
                    .await?
            };
            if page.next_from <= cursor || page.next_from > to {
                return Err(AdapterError::ParseError(
                    "Trade page could not confirm coverage past its starting timestamp".into(),
                ));
            }
            Ok(page)
        };

        let mut cursor = from;
        let mut start = from;
        let mut pages = Vec::new();
        let mut count = 0;
        let mut deadline = Instant::now();
        while cursor < to {
            let mut request = std::pin::pin!(fetch_page(cursor));
            let page = if pages.is_empty() {
                request.await?
            } else {
                match timeout_at(deadline, &mut request).await {
                    Ok(Ok(page)) => page,
                    Ok(Err(error)) => {
                        progress.send((start, pages)).await;
                        return Err(error);
                    }
                    Err(_) => {
                        progress.send((start, std::mem::take(&mut pages))).await;
                        start = cursor;
                        count = 0;
                        request.await?
                    }
                }
            };
            if pages.is_empty() {
                deadline = Instant::now() + BATCH_WINDOW;
            }
            count += page.trades.len();
            cursor = page.next_from;
            pages.push(page);
            if cursor == to
                || count >= MAX_BATCH_TRADES
                || pages.len() >= 64
                || Instant::now() >= deadline
            {
                progress.send((start, std::mem::take(&mut pages))).await;
                start = cursor;
                count = 0;
            }
        }
        Ok(())
    })
}
