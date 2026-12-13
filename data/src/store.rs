mod depth;
mod klines;
mod tick_cursor;
mod trades;

pub use depth::{DepthSubscription, DepthView};
pub use klines::{CandleChange, Candles};
pub use tick_cursor::{TickSessionChange, TickSessionCursor, TradeAnchor};
pub use trades::{LiveTradeCursor, TradeChange, TradeRevision};

use depth::StoredDepths;
use exchange::TickerInfo;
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

    pub fn set_pinned(&mut self, tickers: impl IntoIterator<Item = TickerInfo>) {
        self.pinned.clear();
        self.pinned.extend(tickers);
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
    klines: StoredKlines,
    oi: StoredOi,
    depths: StoredDepths,
    trades: StoredTrades,
    last_accessed: u64,
}

impl TickerEntry {
    fn approx_bytes(&self) -> usize {
        self.klines.approx_bytes()
            + self.oi.approx_bytes()
            + self.depths.approx_bytes()
            + self.trades.approx_bytes()
    }
}
