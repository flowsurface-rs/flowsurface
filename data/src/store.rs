mod depth;
mod klines;
mod tick_cursor;
mod trades;

pub use depth::{
    DepthChanges, DepthCursor, DepthHistorySnapshot, DepthHistoryView, DepthProjection,
    DepthRetention, DepthSubscription, DepthUpdate,
};
pub use klines::{CandleChange, Candles};
pub(crate) use tick_cursor::TickSessionCursor;
pub(crate) use trades::TradeChange;
pub use trades::{LiveTradeCursor, TradeAnchor, TradeRevision};

use depth::StoredDepths;
use exchange::{TickerInfo, UnixMs, adapter::StreamKind};
pub(crate) use klines::DirectOiSeries;
use klines::{StoredKlines, StoredOi};
use rustc_hash::{FxHashMap, FxHashSet};
use trades::StoredTrades;

const MAX_STORE_BYTES: usize = 256 << 20;

#[derive(Debug, Default)]
pub struct TickerStore {
    entries: FxHashMap<TickerInfo, TickerEntry>,
    pinned: FxHashSet<TickerInfo>,
    seq: u64,
}

impl TickerStore {
    fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1).max(1);
        self.seq
    }

    fn entry_mut(&mut self, ticker: TickerInfo) -> (&mut TickerEntry, u64) {
        let seq = self.next_seq();
        let entry = self.entries.entry(ticker).or_default();
        entry.last_accessed = seq;
        (entry, seq)
    }

    pub fn stream_connected(&mut self, stream: &StreamKind, now: UnixMs) {
        if let StreamKind::Trades { ticker_info } = *stream {
            self.begin_live_trade_session(ticker_info, now);
        }
    }

    pub fn stream_disconnected(&mut self, stream: &StreamKind) {
        if let StreamKind::Trades { ticker_info } = *stream {
            self.break_live_trade_coverage(ticker_info);
        } else if let Some(subscription) = DepthSubscription::from_stream(stream) {
            self.break_depth_coverage(subscription);
        }
    }

    pub fn set_pinned(&mut self, tickers: impl IntoIterator<Item = TickerInfo>) {
        self.pinned.clear();
        self.pinned.extend(tickers);
    }

    pub fn enforce_budget(&mut self, keep: Option<TickerInfo>) {
        self.enforce_limit(keep, MAX_STORE_BYTES);
    }

    fn enforce_limit(&mut self, keep: Option<TickerInfo>, limit: usize) {
        let mut total: usize = self.entries.values().map(TickerEntry::approx_bytes).sum();
        if total <= limit {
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
            if total <= limit {
                break;
            }
            if let Some(entry) = self.entries.remove(&ticker) {
                total -= entry.approx_bytes();
            }
        }
        for entry in self.entries.values_mut() {
            if total <= limit {
                return;
            }
            entry.depths.evict_inactive(&mut total, limit);
        }

        // The budget is soft when active heatmaps need more history.
        let mut live: usize = self.entries.values().map(TickerEntry::live_bytes).sum();
        self.trim_depth_history(&mut live, limit);
        for entry in self.entries.values_mut() {
            if live <= limit {
                break;
            }
            entry.trades.trim_live_history(&mut live, limit);
        }
    }
}

#[derive(Debug, Default)]
struct TickerEntry {
    klines: StoredKlines,
    oi: StoredOi,
    depths: StoredDepths,
    trades: StoredTrades,
    last_accessed: u64,
}

impl TickerEntry {
    fn live_bytes(&self) -> usize {
        self.depths.approx_bytes() + self.trades.live_bytes()
    }

    fn approx_bytes(&self) -> usize {
        self.klines.approx_bytes()
            + self.oi.approx_bytes()
            + self.depths.approx_bytes()
            + self.trades.approx_bytes()
    }
}
