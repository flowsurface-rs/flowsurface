use super::{LiveTradeCursor, TickerStore};
use crate::store::HEATMAP_HISTORY_MS;
use exchange::{TickerInfo, Trade, UnixMs};
use rustc_hash::{FxHashMap, FxHashSet};
use std::{collections::VecDeque, sync::Arc};

const ACTIVE_LIMIT: usize = 2_000_000;
const INACTIVE_LIMIT: usize = 50_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TradeRetention {
    #[default]
    Live,
    Ticks,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Position {
    sequence: u64,
    offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickSessionCursor {
    start: Position,
    sequence: u64,
    pub(crate) range: Option<(UnixMs, UnixMs)>,
}

impl TickSessionCursor {
    pub fn same_session(self, other: Self) -> bool {
        self.start == other.start
    }
}

#[derive(Debug)]
struct LiveBatch {
    seq: u64,
    rows: Arc<[Trade]>,
}

impl LiveBatch {
    fn bytes(&self) -> usize {
        size_of::<Self>() + size_of_val(&*self.rows) + 2 * size_of::<usize>()
    }
}

#[derive(Debug, Default)]
struct Replay {
    start: Position,
    count: usize,
    range: Option<(UnixMs, UnixMs)>,
}

impl Replay {
    fn starting_at(sequence: u64) -> Self {
        Self {
            start: Position {
                sequence,
                offset: 0,
            },
            ..Self::default()
        }
    }

    fn extend(&mut self, rows: &[Trade]) {
        self.count += rows.len();
        for row in rows {
            let (min, max) = self.range.get_or_insert((row.time, row.time));
            *min = (*min).min(row.time);
            *max = (*max).max(row.time);
        }
    }
}

// Short readers share a suffix even when older batches remain available for ticks.
#[derive(Debug, Default)]
struct ShortWindow {
    bytes: usize,
    evicted_through: u64,
    heatmap: bool,
}

#[derive(Debug, Default)]
pub(in crate::store) struct LiveTradeBuffer {
    batches: VecDeque<LiveBatch>,
    bytes: usize,
    short: ShortWindow,
    replay: Replay,
    subscription: Option<TradeRetention>,
}

impl LiveTradeBuffer {
    pub(in crate::store) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(in crate::store) fn has_tick_reader(&self) -> bool {
        self.subscription == Some(TradeRetention::Ticks)
    }

    pub(super) fn tail(&self) -> u64 {
        self.batches.back().map_or(0, |b| b.seq)
    }

    pub(super) fn push(&mut self, seq: u64, rows: Arc<[Trade]>, pinned: bool) {
        let batch = LiveBatch { seq, rows };
        self.bytes += batch.bytes();
        self.short.bytes += batch.bytes();
        self.replay.extend(&batch.rows);
        self.batches.push_back(batch);
        self.prune_short();
        self.limit_replay(if pinned { ACTIVE_LIMIT } else { INACTIVE_LIMIT });
    }

    pub(in crate::store) fn unpin(&mut self) {
        self.limit_replay(INACTIVE_LIMIT);
        self.batches.shrink_to_fit();
    }

    fn limit_replay(&mut self, limit: usize) {
        if self.replay.count <= limit {
            return;
        }
        let mut remaining = limit / 2;
        let mut replay = Replay::default();
        for batch in self.batches.iter().rev() {
            let offset = batch.rows.len().saturating_sub(remaining);
            replay.extend(&batch.rows[offset..]);
            remaining -= batch.rows.len() - offset;
            if remaining == 0 {
                replay.start = Position {
                    sequence: batch.seq,
                    offset,
                };
                break;
            }
        }
        self.replay = replay;
        self.prune_unused();
    }

    fn prune_short(&mut self) {
        if self.short.heatmap {
            let cutoff = self
                .batches
                .back()
                .and_then(|b| b.rows.last())
                .map(|t| t.time.saturating_sub(HEATMAP_HISTORY_MS));
            self.trim_short(32 << 20, cutoff);
        } else if self.short.bytes > 1 << 20 {
            self.trim_short(1 << 20, None);
        }
    }

    fn trim_short(&mut self, limit: usize, cutoff: Option<UnixMs>) {
        let tail = self.tail();
        for batch in self.batches.range(self.after(self.short.evicted_through)..) {
            if batch.seq == tail
                || (self.short.bytes <= limit && batch.rows.last().map(|r| r.time) >= cutoff)
            {
                break;
            }
            self.short.bytes -= batch.bytes();
            self.short.evicted_through = batch.seq;
        }
        self.prune_unused();
    }

    fn prune_unused(&mut self) {
        while let Some(batch) = self.batches.front()
            && batch.seq < self.replay.start.sequence
            && batch.seq <= self.short.evicted_through
        {
            self.bytes -= batch.bytes();
            self.batches.pop_front();
        }
    }

    pub(in crate::store) fn release_excess(&mut self, excess: usize) -> usize {
        let before = self.bytes;
        let target = before.saturating_sub(excess).max(1 << 20);
        self.trim_short(target, None);
        if self.bytes > target && self.batches.len() > 1 {
            // Leave headroom so the next batch doesn't trigger another chart rebuild.
            let target = target.min((self.bytes / 2).max(self.short.bytes));
            while self.bytes > target && self.batches.len() > 1 {
                self.bytes -= self.batches.pop_front().unwrap().bytes();
            }
            self.replay = Replay::starting_at(self.batches[0].seq);
            for batch in &self.batches {
                self.replay.extend(&batch.rows);
            }
        }
        if self.bytes < before {
            self.batches.shrink_to_fit();
        }
        before - self.bytes
    }

    fn after(&self, sequence: u64) -> usize {
        self.batches.partition_point(|b| b.seq <= sequence)
    }

    pub(super) fn evicted(&self, sequence: u64) -> bool {
        self.short.evicted_through > sequence
    }

    fn short_batches(&self, after: u64) -> impl Iterator<Item = &LiveBatch> {
        self.batches
            .range(self.after(after.max(self.short.evicted_through))..)
    }

    pub(super) fn batches_after(&self, seq: u64) -> impl Iterator<Item = (u64, &[Trade])> {
        self.short_batches(seq).map(|b| (b.seq, b.rows.as_ref()))
    }

    pub(super) fn snapshot(&self, cutoff: UnixMs) -> (LiveTradeCursor, Vec<Arc<[Trade]>>) {
        let rows = self
            .short_batches(0)
            .filter(|b| b.rows.last().is_some_and(|r| r.time >= cutoff))
            .map(|b| Arc::clone(&b.rows))
            .collect();
        (LiveTradeCursor(self.tail()), rows)
    }

    fn cursor(&self) -> Option<TickSessionCursor> {
        self.subscription?;
        Some(TickSessionCursor {
            start: self.replay.start,
            sequence: self.tail(),
            range: self.replay.range,
        })
    }

    pub(super) fn replay_batches(&self) -> impl Iterator<Item = (u64, &[Trade])> {
        self.cursor()
            .into_iter()
            .flat_map(|cursor| self.replay_range(None, cursor))
    }

    fn replay_range(
        &self,
        after: Option<TickSessionCursor>,
        through: TickSessionCursor,
    ) -> impl Iterator<Item = (u64, &[Trade])> {
        let start = through.start;
        let seq = after
            .filter(|a| a.same_session(through))
            .map_or(0, |a| a.sequence);
        let first = self.after(seq.max(start.sequence.saturating_sub(1)));
        self.batches
            .range(first..)
            .take_while(move |b| b.seq <= through.sequence)
            .map(move |b| {
                let rows = if b.seq == start.sequence {
                    &b.rows[start.offset..]
                } else {
                    &b.rows[..]
                };
                (b.seq, rows)
            })
    }
}

impl TickerStore {
    pub fn set_trade_streams(&mut self, mut active: FxHashMap<TickerInfo, TradeRetention>) {
        for (ticker, entry) in &mut self.entries {
            let live = &mut entry.trades.live;
            if live.subscription.is_some() {
                live.subscription = active.remove(ticker);
            }
        }
        for (ticker, retention) in active {
            let (entry, seq) = self.entry_mut(ticker);
            let live = &mut entry.trades.live;
            live.subscription = Some(retention);
            live.replay = Replay::starting_at(seq);
            live.prune_unused();
        }
    }

    pub fn set_heatmap_trades(&mut self, mut tickers: FxHashSet<TickerInfo>) {
        for (ticker, entry) in &mut self.entries {
            let live = &mut entry.trades.live;
            let heatmap = tickers.remove(ticker);
            if live.short.heatmap != heatmap {
                live.short.heatmap = heatmap;
                live.prune_short();
            }
        }
        for ticker in tickers {
            self.entries
                .entry(ticker)
                .or_default()
                .trades
                .live
                .short
                .heatmap = true;
        }
    }

    pub fn tick_cursor(&self, ticker: TickerInfo) -> Option<TickSessionCursor> {
        self.entries.get(&ticker)?.trades.live.cursor()
    }

    pub fn tick_slices(
        &self,
        ticker: TickerInfo,
        after: Option<TickSessionCursor>,
        through: TickSessionCursor,
    ) -> impl Iterator<Item = &[Trade]> {
        self.entries
            .get(&ticker)
            .map(|e| &e.trades.live)
            .filter(|live| live.cursor().is_some_and(|c| c.same_session(through)))
            .into_iter()
            .flat_map(move |live| live.replay_range(after, through))
            .map(|(_, rows)| rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::{
        Ticker,
        adapter::Exchange,
        unit::{Qty, price::Price},
    };

    fn ticker() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn trade(time: UnixMs, price: i64) -> Trade {
        Trade {
            time,
            price: Price::from_units(price),
            qty: Qty::from_units(1),
            is_sell: false,
        }
    }

    fn prices(
        store: &TickerStore,
        from: Option<TickSessionCursor>,
        to: TickSessionCursor,
    ) -> Vec<i64> {
        store
            .tick_slices(ticker(), from, to)
            .flatten()
            .map(|t| t.price.units)
            .collect()
    }

    #[test]
    fn ticks_replay_only_live_batches_from_current_subscription() {
        let mut store = TickerStore::default();
        let t = ticker();
        let now = UnixMs::now();
        let old = now.saturating_sub(31_536_000_000);
        store.set_historical_trade_tickers([t].into_iter().collect());
        store.insert_trade_history(
            t,
            old,
            old.saturating_add(1),
            vec![trade(old, 1)],
            store.live_trade_cursor(),
        );
        store.push_trades(t, Box::new([trade(now, 2)]));
        store.set_pinned([t]);
        let active = || [(t, TradeRetention::Ticks)].into_iter().collect();
        store.set_trade_streams([(t, TradeRetention::Live)].into_iter().collect());
        store.set_heatmap_trades([t].into_iter().collect());
        let empty = store.tick_cursor(t).unwrap();
        assert!(prices(&store, None, empty).is_empty());
        store.push_trades(t, Box::new([trade(now, 3)]));
        let first = store.tick_cursor(t).unwrap();
        store.set_trade_streams(active());
        assert_eq!(prices(&store, None, store.tick_cursor(t).unwrap()), [3]);
        store.break_live_trade_coverage(t);
        store.insert_trade_history(
            t,
            now,
            now.saturating_add(1),
            vec![trade(now, 4)],
            store.live_trade_cursor(),
        );
        store.begin_live_trade_session(t, now);
        assert_eq!(store.tick_cursor(t), Some(first));
        store.push_trades(
            t,
            Box::new([trade(now, 5), trade(now.saturating_sub(1), 6)]),
        );
        let last = store.tick_cursor(t).unwrap();
        assert!(empty.same_session(last));
        assert_eq!(prices(&store, None, first), [3]);
        assert_eq!(prices(&store, Some(first), last), [5, 6]);
        assert_eq!(prices(&store, None, last), [3, 5, 6]);
        store.set_trade_streams(Default::default());
        assert_eq!(store.tick_cursor(t), None);
        store.set_trade_streams(active());
        assert!(!last.same_session(store.tick_cursor(t).unwrap()));
        assert!(prices(&store, None, last).is_empty());
        assert!(prices(&store, None, store.tick_cursor(t).unwrap()).is_empty());
    }

    #[test]
    fn rollover_keeps_exact_suffix_and_invalidates_lagging_readers() {
        let mut store = TickerStore::default();
        let t = ticker();
        store.set_pinned([t]);
        store.set_trade_streams([(t, TradeRetention::Live)].into_iter().collect());
        let now = UnixMs::now();
        let mut push = |prices: &[i64]| {
            let (entry, seq) = store.entry_mut(t);
            let live = &mut entry.trades.live;
            let rows = prices.iter().map(|&p| trade(now, p)).collect();
            live.push(seq, rows, true);
            live.limit_replay(6);
            live.cursor().unwrap()
        };
        let first = push(&[1, 2]);
        let full = push(&[3, 4, 5, 6]);
        assert!(first.same_session(full));
        let rolled = push(&[7]);
        assert!(!full.same_session(rolled));
        assert_eq!(prices(&store, Some(first), rolled), [5, 6, 7]);
        assert!(prices(&store, None, full).is_empty());
        assert_eq!(
            store
                .live_trade_snapshot(t, UnixMs::ZERO)
                .1
                .iter()
                .map(|b| b.len())
                .sum::<usize>(),
            7
        );
    }

    #[test]
    fn short_live_buffer_eviction_does_not_truncate_ticks() {
        let mut store = TickerStore::default();
        let t = ticker();
        store.set_pinned([t]);
        store.set_trade_streams([(t, TradeRetention::Live)].into_iter().collect());
        let now = UnixMs::now();
        store.push_trades(t, Box::new([trade(now, 1)]));
        store.push_trades(t, vec![trade(now, 2); 40000].into_boxed_slice());
        assert!(store.live_trades_evicted(t, Default::default()));
        let (_, snapshot) = store.live_trade_snapshot(t, UnixMs::ZERO);
        assert_eq!(snapshot.len(), 1);
        assert_eq!(
            store
                .live_trades(t, &mut LiveTradeCursor::default())
                .map(|(_, rows)| rows.len())
                .sum::<usize>(),
            40000
        );
        let cursor = store.tick_cursor(t).unwrap();
        assert_eq!(store.tick_slices(t, None, cursor).flatten().count(), 40001);

        store.enforce_limit(None, 1 << 20);
        let trimmed = store.tick_cursor(t).unwrap();
        assert!(!trimmed.same_session(cursor));
        assert_eq!(store.tick_slices(t, None, trimmed).flatten().count(), 40000);

        store.push_trades(t, vec![trade(now, 3); 25_000].into_boxed_slice());
        store.set_trade_streams(Default::default());
        store.set_pinned([]);
        let live = &store.entries[&t].trades.live;
        assert_eq!(live.replay.count, INACTIVE_LIMIT / 2);
        assert_eq!(live.batches.len(), 1);
        assert_eq!(live.bytes(), live.batches[0].bytes());
    }
}
