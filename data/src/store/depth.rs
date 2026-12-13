use super::TickerStore;
use exchange::{
    PushFrequency, TickerInfo, UnixMs, adapter::StreamKind, adapter::StreamTicksize, depth::Depth,
};
use rustc_hash::FxHashMap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DepthSubscription {
    pub ticker_info: TickerInfo,
    pub depth_aggr: StreamTicksize,
    pub push_freq: PushFrequency,
}

impl DepthSubscription {
    pub fn from_stream(stream: &StreamKind) -> Option<Self> {
        stream
            .as_depth_stream()
            .map(|(ticker_info, depth_aggr, push_freq)| Self {
                ticker_info,
                depth_aggr,
                push_freq,
            })
    }
}

#[derive(Debug, Default)]
pub(super) struct StoredDepths(FxHashMap<(StreamTicksize, PushFrequency), StoredDepth>);

impl StoredDepths {
    pub(super) fn approx_bytes(&self) -> usize {
        self.0
            .values()
            .map(|stored| {
                (stored.depth.bids.len() + stored.depth.asks.len())
                    * std::mem::size_of::<(exchange::unit::Price, exchange::unit::qty::Qty)>()
            })
            .sum()
    }
}

#[derive(Debug, Clone)]
struct StoredDepth {
    depth: Arc<Depth>,
    seq: u64,
    time: UnixMs,
}

#[derive(Clone, Copy)]
pub struct DepthView<'a> {
    store: &'a TickerStore,
}

impl<'a> DepthView<'a> {
    pub fn new(store: &'a TickerStore) -> Self {
        Self { store }
    }

    pub fn depth(&self, subscription: DepthSubscription) -> Option<(Arc<Depth>, u64, UnixMs)> {
        self.store.depth(subscription)
    }
}

impl TickerStore {
    pub fn insert_depth(
        &mut self,
        subscription: DepthSubscription,
        depth: Arc<Depth>,
        update_t: UnixMs,
    ) -> Option<u64> {
        let (entry, seq) = self.entry_mut(subscription.ticker_info);
        let key = (subscription.depth_aggr, subscription.push_freq);
        if let Some(existing) = entry.depths.0.get(&key)
            && update_t < existing.time
        {
            return None;
        }
        // The store-wide sequence is the cursor: recreating an evicted
        // entry can never reuse a sequence a retained pane already applied.
        entry.depths.0.insert(
            key,
            StoredDepth {
                depth,
                seq,
                time: update_t,
            },
        );
        Some(seq)
    }

    pub fn depth(&self, subscription: DepthSubscription) -> Option<(Arc<Depth>, u64, UnixMs)> {
        let stored = self
            .entries
            .get(&subscription.ticker_info)?
            .depths
            .0
            .get(&(subscription.depth_aggr, subscription.push_freq))?;
        Some((Arc::clone(&stored.depth), stored.seq, stored.time))
    }

    pub fn depth_view(&self) -> DepthView<'_> {
        DepthView::new(self)
    }
}
