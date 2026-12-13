mod depth;
mod klines;
mod tick_cursor;
mod trades;

pub use depth::{DepthSubscription, DepthView};
pub use klines::{CandleChange, Candles};
pub use tick_cursor::{TickSessionChange, TickSessionCursor, TradeAnchor};
pub use trades::{LiveTradeCursor, TradeChange, TradeRevision};

use depth::StoredDepth;
use exchange::{PushFrequency, TickerInfo, Timeframe, adapter::StreamTicksize};
pub(crate) use klines::DirectOiSeries;
use klines::{DirectKlineSeries, StoredKline};
use rustc_hash::{FxHashMap, FxHashSet};
use trades::StoredTrades;

const MAX_STORE_BYTES: usize = 256 << 20;

#[derive(Debug, Default)]
pub struct TickerStore {
    entries: FxHashMap<TickerInfo, TickerEntry>,
    pinned: FxHashSet<TickerInfo>,
    historical_trade_tickers: FxHashSet<TickerInfo>,
    access_seq: u64,
    depth_seq: u64,
    oi_seq: u64,
    kline_rev: u64,
    next_series_generation: u64,
}

impl TickerStore {
    fn next_access(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1);
        self.access_seq
    }

    fn next_depth_seq(&mut self) -> u64 {
        self.depth_seq = self.depth_seq.wrapping_add(1);
        self.depth_seq
    }

    fn next_generation(&mut self) -> u64 {
        self.next_series_generation = self.next_series_generation.wrapping_add(1);
        self.next_series_generation
    }

    fn next_kline_rev(&mut self) -> u64 {
        self.kline_rev = self.kline_rev.wrapping_add(1).max(1);
        self.kline_rev
    }

    pub fn set_pinned(&mut self, tickers: impl IntoIterator<Item = TickerInfo>) {
        self.pinned.clear();
        self.pinned.extend(tickers);
    }

    pub fn set_historical_trade_tickers(&mut self, tickers: FxHashSet<TickerInfo>) {
        let previous = std::mem::replace(&mut self.historical_trade_tickers, tickers);
        for ticker in previous {
            if !self.historical_trade_tickers.contains(&ticker) {
                self.break_live_trade_coverage(ticker);
            }
        }
    }

    pub fn enforce_budget(&mut self, keep: Option<TickerInfo>) {
        let mut total: usize = self.entries.values().map(TickerEntry::approx_bytes).sum();
        if total <= MAX_STORE_BYTES {
            return;
        }

        let mut candidates: Vec<_> = self
            .entries
            .iter()
            .filter(|(ticker, _)| Some(**ticker) != keep && !self.pinned.contains(*ticker))
            .map(|(&ticker, entry)| (entry.last_accessed, ticker))
            .collect();
        candidates.sort_unstable();
        for (_, ticker) in candidates {
            if total <= MAX_STORE_BYTES {
                break;
            }
            if let Some(entry) = self.entries.remove(&ticker) {
                total -= entry.approx_bytes();
            }
        }
    }
}

#[derive(Debug, Default)]
struct TickerEntry {
    klines: FxHashMap<Timeframe, DirectKlineSeries>,
    oi: FxHashMap<Timeframe, DirectOiSeries>,
    depths: FxHashMap<(StreamTicksize, PushFrequency), StoredDepth>,
    trades: StoredTrades,
    last_accessed: u64,
}

impl TickerEntry {
    fn approx_bytes(&self) -> usize {
        let kline_bytes: usize = self
            .klines
            .values()
            .map(|s| {
                s.bars.len() * std::mem::size_of::<StoredKline>()
                    + s.history
                        .get()
                        .map_or(0, |h| std::mem::size_of_val(h.as_ref()))
                    + s.all_bars
                        .get()
                        .map_or(0, |h| std::mem::size_of_val(h.as_ref()))
            })
            .sum();
        let oi_bytes: usize = self
            .oi
            .values()
            .map(|s| {
                s.values.len()
                    * (std::mem::size_of::<exchange::UnixMs>() + std::mem::size_of::<f64>())
            })
            .sum();
        let depth_bytes: usize = self
            .depths
            .values()
            .map(|stored| {
                (stored.depth.bids.len() + stored.depth.asks.len())
                    * std::mem::size_of::<(exchange::unit::Price, exchange::unit::qty::Qty)>()
            })
            .sum();

        kline_bytes + oi_bytes + depth_bytes + self.trades.approx_bytes()
    }
}
