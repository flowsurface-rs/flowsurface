mod depth;
mod klines;
mod tick_cursor;
mod trades;

pub use depth::{DepthSubscription, DepthView};
pub use klines::{CandleChange, CandleSource, Candles, StoredKline};
pub use tick_cursor::{TickSessionChange, TickSessionCursor, TradeAnchor};
pub use trades::{TradeChange, TradeInterest, TradeRevision};

use depth::StoredDepth;
use exchange::{PushFrequency, TickerInfo, Timeframe, adapter::StreamTicksize};
use klines::DirectKlineSeries;
pub(crate) use klines::DirectOiSeries;
use rustc_hash::{FxHashMap, FxHashSet};
use trades::{MAX_UNUSED_TRADE_BYTES, StoredTrades};

const MAX_STORE_BYTES: usize = 256 << 20;
const EMERGENCY_UNUSED_HEADROOM: usize = 16 << 20;

#[derive(Debug, Default)]
pub struct TickerStore {
    entries: FxHashMap<TickerInfo, TickerEntry>,
    pinned: FxHashSet<TickerInfo>,
    active_higher_tfs: FxHashMap<TickerInfo, FxHashSet<Timeframe>>,
    active_trade_streams: FxHashSet<TickerInfo>,
    access_seq: u64,
    depth_seq: u64,
    oi_seq: u64,
    next_series_generation: u64,
    trades: StoredTrades,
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

    pub fn set_pinned(&mut self, tickers: impl IntoIterator<Item = TickerInfo>) {
        self.pinned.clear();
        self.pinned.extend(tickers);
    }

    pub fn set_active_higher_timeframes(
        &mut self,
        higher_tfs: FxHashMap<TickerInfo, FxHashSet<Timeframe>>,
    ) -> Vec<TickerInfo> {
        let mut newly_activated = Vec::new();
        for (&ticker, tfs) in &higher_tfs {
            let prev = self.active_higher_tfs.get(&ticker);
            if tfs
                .iter()
                .any(|tf| prev.is_none_or(|existing| !existing.contains(tf)))
            {
                newly_activated.push(ticker);
            }
        }
        self.active_higher_tfs = higher_tfs;
        newly_activated
    }

    pub fn active_higher_timeframes(
        &self,
        ticker_info: TickerInfo,
    ) -> Option<&FxHashSet<Timeframe>> {
        self.active_higher_tfs.get(&ticker_info)
    }

    pub fn set_active_trade_streams(&mut self, tickers: FxHashSet<TickerInfo>) {
        for &prev in &self.active_trade_streams {
            if !tickers.contains(&prev) {
                self.trades.break_live_coverage(prev);
            }
        }
        self.active_trade_streams = tickers;
    }

    fn total_bytes(&self) -> usize {
        self.entries
            .values()
            .map(TickerEntry::approx_bytes)
            .sum::<usize>()
            + self.trades.bytes()
    }

    /// Apply memory limits after the caller updates active chart protection.
    pub fn enforce_budget(&mut self, keep: Option<TickerInfo>) {
        self.enforce_budget_with_limits(keep, MAX_STORE_BYTES, MAX_UNUSED_TRADE_BYTES);
    }

    pub fn enforce_high_water(&mut self, keep: Option<TickerInfo>) {
        if self.trades.unused_bytes > MAX_UNUSED_TRADE_BYTES + EMERGENCY_UNUSED_HEADROOM {
            self.enforce_budget(keep);
        }
    }

    fn enforce_budget_with_limits(
        &mut self,
        keep: Option<TickerInfo>,
        total_limit: usize,
        unused_limit: usize,
    ) {
        let before = self.trades.bytes();
        let mut total = self.total_bytes();
        self.trades.drop_unused(
            self.trades
                .unused_bytes
                .saturating_sub(unused_limit)
                .max(total.saturating_sub(total_limit)),
        );
        total -= before - self.trades.bytes();
        if total <= total_limit {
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
            if total <= total_limit {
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

        kline_bytes + oi_bytes + depth_bytes
    }
}
