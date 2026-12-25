use std::time::{Duration, Instant};

use data::{
    TickerStore,
    store::{DepthRetention, DepthSubscription},
};
use exchange::adapter::{AdapterHandles, StreamKind};
use exchange::{TickerInfo, Timeframe, Trade, UnixMs};
use iced::Task;
use rustc_hash::{FxHashMap, FxHashSet};

use super::fetcher::{FetchCoordinator, FetchDemand, FetchEvent, FetchKey};
use super::server::ServerClient;

/// Minimum interval between store maintenance passes (budget enforcement,
/// trade backfill dispatch, and kline/OI refresh).
const STORE_MAINTENANCE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Default)]
pub struct MarketPolicy {
    pub pinned_tickers: FxHashSet<TickerInfo>,
    pub kline_streams: FxHashSet<(TickerInfo, Timeframe)>,
    pub trade_streams: FxHashMap<TickerInfo, data::store::TradeRetention>,
    pub historical_trade_tickers: FxHashSet<TickerInfo>,
    pub active_fetch_keys: FxHashSet<FetchKey>,
    pub depths: FxHashMap<DepthSubscription, DepthRetention>,
    pub heatmap_trades: FxHashSet<TickerInfo>,
}

impl MarketPolicy {
    pub fn retain_heatmap(&mut self, ticker: TickerInfo, depth: Option<DepthSubscription>) {
        self.heatmap_trades.insert(ticker);
        if let Some(depth) = depth {
            self.depths.insert(depth, DepthRetention::Heatmap);
        }
    }
}

#[derive(Default)]
pub struct MaintenanceDemands {
    pub jumps: Vec<Task<FetchEvent>>,
    pub trade_interests: Vec<super::fetcher::TradeInterest>,
    pub trade_gaps: Vec<FetchDemand>,
    pub kline_timeframes: FxHashMap<TickerInfo, FxHashSet<Timeframe>>,
}

pub struct MarketData {
    exchange_handles: AdapterHandles,
    fetcher: FetchCoordinator,
    store: TickerStore,
    last_maintenance: Option<Instant>,
}

impl MarketData {
    pub fn new(network: &data::Network) -> Self {
        let exchange_handles = super::spawn_exchange(network);
        let fetcher = FetchCoordinator::new(
            exchange_handles.clone(),
            ServerClient::from_network(network),
        );

        Self {
            exchange_handles,
            fetcher,
            store: TickerStore::default(),
            last_maintenance: None,
        }
    }

    pub fn store(&self) -> &TickerStore {
        &self.store
    }

    pub fn fetcher(&self) -> &FetchCoordinator {
        &self.fetcher
    }

    pub fn exchange(&self) -> &AdapterHandles {
        &self.exchange_handles
    }

    pub fn ingest(
        &mut self,
        event: exchange::Event,
        on_trades: impl FnOnce(&StreamKind, &[Trade]),
    ) {
        match event {
            exchange::Event::Connected(streams) => {
                let now = UnixMs::now();
                for stream in streams.iter() {
                    self.store.stream_connected(stream, now);
                }
            }
            exchange::Event::Disconnected(streams, reason) => {
                log::info!("a stream disconnected from WS: {reason:?}");
                for stream in streams.iter() {
                    self.store.stream_disconnected(stream);
                }
            }
            exchange::Event::DepthReceived(stream, update_t, depth) => {
                if let Some(subscription) = DepthSubscription::from_stream(&stream) {
                    self.store.insert_depth(subscription, depth, update_t);
                }
            }
            exchange::Event::TradesReceived(stream, _update_t, buffer) => {
                let ticker = stream.ticker_info();
                on_trades(&stream, &buffer);
                self.store.push_trades(ticker, buffer);
            }
            exchange::Event::KlineReceived(stream, kline) => {
                if let StreamKind::Kline {
                    ticker_info,
                    timeframe,
                } = stream
                {
                    self.store.upsert_live_kline(ticker_info, timeframe, kline);
                }
            }
        }
    }

    pub fn on_fetch_event(&mut self, event: FetchEvent) -> Option<String> {
        if !self.fetcher.on_event(&event) {
            return None;
        }

        match event {
            FetchEvent::TradeBatch {
                dispatched,
                ticker,
                pages,
                mut from,
                ..
            } => {
                for page in pages {
                    self.store.insert_trade_history(
                        ticker,
                        from,
                        page.next_from,
                        page.trades,
                        dispatched,
                    );
                    from = page.next_from;
                }
            }
            FetchEvent::OpenInterest {
                ticker,
                timeframe,
                from,
                to,
                series,
                ..
            } => {
                self.store.insert_oi_batch(ticker, timeframe, &series);
                self.fetcher.defer_ranges(
                    FetchKey::OpenInterest { ticker, timeframe },
                    self.store.missing_oi_ranges(ticker, timeframe, from, to),
                );
            }
            FetchEvent::KlineBatch {
                ticker,
                timeframe,
                bars,
                page,
                ..
            } => {
                self.store.insert_kline_page(ticker, timeframe, page, &bars);
            }
            FetchEvent::Failed { error, .. } => return Some(error),
            _ => {}
        }

        None
    }

    pub fn dispatch(&mut self, demands: Vec<FetchDemand>) -> Task<FetchEvent> {
        self.fetcher.dispatch(&self.store, demands)
    }

    pub fn apply_policy(&mut self, policy: MarketPolicy) {
        self.fetcher.reconcile(&policy.active_fetch_keys);

        self.store.retain_live_kline_streams(&policy.kline_streams);
        self.store.set_trade_streams(policy.trade_streams);
        self.store.set_pinned(policy.pinned_tickers);
        self.store.set_depth_subscriptions(policy.depths);
        self.store.set_heatmap_trades(policy.heatmap_trades);
        self.store
            .set_historical_trade_tickers(policy.historical_trade_tickers);

        self.store.enforce_budget(None);
    }

    pub fn maintain_if_due(
        &mut self,
        now: Instant,
        collect: impl FnOnce(&TickerStore, &mut FetchCoordinator) -> MaintenanceDemands,
    ) -> Task<FetchEvent> {
        if self
            .last_maintenance
            .is_some_and(|last| now.saturating_duration_since(last) < STORE_MAINTENANCE_INTERVAL)
        {
            return Task::none();
        }
        self.last_maintenance = Some(now);

        self.store.enforce_budget(None);

        let demands = collect(&self.store, &mut self.fetcher);
        let mut tasks = demands.jumps;
        tasks.push(self.fetcher.maintain_trades(
            &self.store,
            &demands.trade_interests,
            demands.trade_gaps,
        ));

        let now_ms = UnixMs::now();
        let mut kline_demands = Vec::new();
        for (ticker, tfs) in demands.kline_timeframes {
            for timeframe in tfs {
                let from = self.store.trailing_kline_start(ticker, timeframe, now_ms);
                kline_demands.push(FetchDemand {
                    key: FetchKey::Kline { ticker, timeframe },
                    from,
                    to: now_ms,
                });
            }
        }

        if !kline_demands.is_empty() {
            tasks.push(self.fetcher.dispatch(&self.store, kline_demands));
        }

        Task::batch(tasks)
    }
}
