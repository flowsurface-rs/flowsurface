use super::TickerStore;
use exchange::{
    PushFrequency, TickerInfo, Timeframe, UnixMs,
    adapter::{StreamKind, StreamTicksize},
    depth::Depth,
    unit::{Price, PriceStep, Qty},
};
use rustc_hash::FxHashMap;
use std::{
    collections::{BTreeMap, VecDeque},
    ops::ControlFlow,
    sync::Arc,
};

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

const HORIZON_MS: u64 = 8_192_000;
const MAX_BYTES: usize = 32 << 20;
const MAX_HEATMAP_BYTES: usize = 1 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DepthRetention {
    Live,
    Heatmap,
}

#[derive(Debug, Default)]
struct DepthStream {
    retention: Option<DepthRetention>,
    history: Option<StoredDepth>,
}

impl DepthStream {
    fn set_retention(&mut self, retention: Option<DepthRetention>) {
        if self.retention == retention {
            return;
        }

        self.retention = retention;
        if let Some(history) = &mut self.history {
            history.broken |= retention.is_none();
            history.trim(retention);
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct StoredDepths(FxHashMap<(StreamTicksize, PushFrequency), DepthStream>);

#[derive(Debug, Default, Clone, Copy)]
pub struct DepthCursor {
    generation: u64,
    seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepthChanges {
    Unchanged,
    Reset,
    Incremental { after: u64 },
}

#[derive(Debug, Clone, Copy)]
pub struct DepthUpdate {
    pub seq: u64,
    pub time: UnixMs,
    pub best_bid: Option<Price>,
    pub best_ask: Option<Price>,
    pub discontinuity: bool,
    end: ChangeOffsets,
}

#[derive(Debug, Default, Clone, Copy)]
struct ChangeOffsets {
    bids: u32,
    asks: u32,
}

// A signed change opens a new quantity run and ends the previous one at this update.
// Every chunk starts from zero, so pruning needs no repair of surviving runs.
#[derive(Debug, Clone, Copy)]
struct RunChange {
    price: Price,
    delta: Qty,
}

#[derive(Debug, Default, Clone)]
struct Chunk {
    updates: Vec<DepthUpdate>,
    bids: Vec<RunChange>,
    asks: Vec<RunChange>,
}

impl Chunk {
    fn stored_bytes(&self) -> usize {
        self.bytes() + size_of::<Self>() + 16
    }

    fn bytes(&self) -> usize {
        self.updates.capacity() * size_of::<DepthUpdate>()
            + (self.bids.capacity() + self.asks.capacity()) * size_of::<RunChange>()
    }

    fn apply(
        &self,
        depth: &mut Depth,
        start: ChangeOffsets,
        end: ChangeOffsets,
        step: PriceStep,
        bounds: Option<(Price, Price)>,
    ) {
        apply_side(
            &mut depth.bids,
            &self.bids[start.bids as usize..end.bids as usize],
            true,
            step,
            bounds,
        );
        apply_side(
            &mut depth.asks,
            &self.asks[start.asks as usize..end.asks as usize],
            false,
            step,
            bounds,
        );
    }
}

fn append_changes(
    changes: &mut Vec<RunChange>,
    old: Option<&BTreeMap<Price, Qty>>,
    new: &BTreeMap<Price, Qty>,
) {
    if old.is_none() {
        changes.reserve(new.len());
    }
    let mut previous = old.into_iter().flatten().peekable();
    for (&price, &qty) in new {
        while let Some((&p, &q)) = previous.next_if(|(p, _)| **p < price) {
            changes.push(RunChange {
                price: p,
                delta: Qty::ZERO - q,
            });
        }
        let prior = previous
            .next_if(|(p, _)| **p == price)
            .map_or(Qty::ZERO, |(_, q)| *q);
        if prior != qty {
            changes.push(RunChange {
                price,
                delta: qty - prior,
            });
        }
    }
    for (&price, &qty) in previous {
        changes.push(RunChange {
            price,
            delta: Qty::ZERO - qty,
        });
    }
}

#[derive(Debug)]
struct StoredDepth {
    latest: Arc<Depth>,
    generation: u64,
    evicted: u64,
    broken: bool,
    chunks: VecDeque<Arc<Chunk>>,
    sealed_bytes: usize,
    tail: Chunk,
}

impl StoredDepth {
    fn last(&self) -> &DepthUpdate {
        self.tail.updates.last().unwrap()
    }

    fn bytes(&self) -> usize {
        self.sealed_bytes
            + self.tail.bytes()
            + self.chunks.capacity() * size_of::<Arc<Chunk>>()
            + (self.latest.bids.len() + self.latest.asks.len()) * (size_of::<(Price, Qty)>() + 16)
            + size_of::<Depth>()
            + 16
    }

    fn prune(&mut self) -> usize {
        let chunk = self.chunks.pop_front().unwrap();
        self.evicted = chunk.updates.last().unwrap().seq;
        let bytes = chunk.stored_bytes();
        self.sealed_bytes -= bytes;
        bytes
    }

    fn push(
        &mut self,
        depth: Arc<Depth>,
        time: UnixMs,
        seq: u64,
        retention: Option<DepthRetention>,
    ) {
        if !self.tail.updates.is_empty()
            && (self.tail.updates.len() >= 128
                || self.tail.bytes() >= 512 << 10
                || self.broken
                || time.saturating_diff(self.tail.updates[0].time) > HORIZON_MS)
        {
            self.tail.bids.shrink_to_fit();
            self.tail.asks.shrink_to_fit();
            self.tail.updates.shrink_to_fit();
            self.sealed_bytes += self.tail.stored_bytes();
            self.chunks
                .push_back(Arc::new(std::mem::take(&mut self.tail)));
        }

        let prev = (!self.tail.updates.is_empty()).then_some(&self.latest);
        append_changes(&mut self.tail.bids, prev.map(|d| &d.bids), &depth.bids);
        append_changes(&mut self.tail.asks, prev.map(|d| &d.asks), &depth.asks);

        self.tail.updates.push(DepthUpdate {
            seq,
            time,
            best_bid: depth.bids.keys().next_back().copied(),
            best_ask: depth.asks.keys().next().copied(),
            discontinuity: std::mem::take(&mut self.broken),
            end: ChangeOffsets {
                bids: u32::try_from(self.tail.bids.len()).expect("too many bid changes in chunk"),
                asks: u32::try_from(self.tail.asks.len()).expect("too many ask changes in chunk"),
            },
        });
        self.latest = depth;

        self.trim(retention);
    }

    fn trim(&mut self, retention: Option<DepthRetention>) {
        let time = self.last().time;
        let (horizon, limit) = match retention {
            Some(DepthRetention::Heatmap) => (super::HEATMAP_HISTORY_MS, MAX_HEATMAP_BYTES),
            _ => (HORIZON_MS, MAX_BYTES),
        };
        let cutoff = time.saturating_sub(horizon);
        while self
            .chunks
            .front()
            .is_some_and(|c| c.updates.last().unwrap().time < cutoff || self.bytes() > limit)
        {
            self.prune();
        }
    }
}

impl StoredDepths {
    pub(super) fn approx_bytes(&self) -> usize {
        self.0.capacity() * size_of::<((StreamTicksize, PushFrequency), DepthStream)>()
            + self
                .0
                .values()
                .filter_map(|stream| stream.history.as_ref())
                .map(StoredDepth::bytes)
                .sum::<usize>()
    }

    pub(super) fn evict_inactive(&mut self, total: &mut usize, limit: usize) {
        let before = self.approx_bytes();
        let mut remaining = *total;
        self.0.retain(|_, stream| {
            if remaining <= limit || stream.retention.is_some() {
                return true;
            }
            remaining =
                remaining.saturating_sub(stream.history.as_ref().map_or(0, StoredDepth::bytes));
            false
        });
        *total -= before - self.approx_bytes();
    }
}

#[derive(Clone, Copy)]
pub struct DepthProjection {
    pub step: PriceStep,
    pub interval: Timeframe,
    pub start: UnixMs,
    pub end: UnixMs,
}

#[derive(Clone, Copy)]
pub struct DepthHistoryView<'a>(&'a StoredDepth);

pub struct DepthHistorySnapshot {
    chunks: Vec<Arc<Chunk>>,
    pub projection: DepthProjection,
    pub generation: u64,
    pub watermark: u64,
}

impl<'a> DepthHistoryView<'a> {
    pub fn approx_bytes(self) -> usize {
        self.0.bytes()
    }

    pub fn latest(self) -> (&'a Depth, DepthUpdate) {
        (&self.0.latest, *self.0.last())
    }
    /// Advances the cursor through the latest accepted update. Reset readers rebuild from retained history.
    pub fn changes(self, cursor: &mut DepthCursor) -> DepthChanges {
        let d = self.0;
        let old = *cursor;
        *cursor = DepthCursor {
            generation: d.generation,
            seq: d.last().seq,
        };
        if old.generation != d.generation || old.seq < d.evicted {
            DepthChanges::Reset
        } else if old.seq == cursor.seq {
            DepthChanges::Unchanged
        } else {
            DepthChanges::Incremental { after: old.seq }
        }
    }

    fn chunks(self) -> impl DoubleEndedIterator<Item = &'a Chunk> {
        self.0
            .chunks
            .iter()
            .map(Arc::as_ref)
            .chain(std::iter::once(&self.0.tail))
    }

    pub fn updates_after(self, after: u64) -> impl Iterator<Item = &'a DepthUpdate> {
        let first = self
            .0
            .chunks
            .partition_point(|c| c.updates.last().unwrap().seq <= after);
        self.0
            .chunks
            .range(first..)
            .map(Arc::as_ref)
            .chain(std::iter::once(&self.0.tail))
            .flat_map(move |c| &c.updates[c.updates.partition_point(|u| u.seq <= after)..])
    }

    pub fn snapshot(self, projection: DepthProjection) -> DepthHistorySnapshot {
        self.snapshot_window(projection, projection.start, projection.end)
    }

    pub fn snapshot_pair(
        self,
        grid: DepthProjection,
        norm: DepthProjection,
    ) -> DepthHistorySnapshot {
        self.snapshot_window(grid, grid.start.min(norm.start), grid.end.max(norm.end))
    }

    fn snapshot_window(
        self,
        projection: DepthProjection,
        start: UnixMs,
        end: UnixMs,
    ) -> DepthHistorySnapshot {
        let mut chunks: Vec<_> = self
            .0
            .chunks
            .iter()
            .filter(|c| c.updates.last().unwrap().time >= start && c.updates[0].time <= end)
            .cloned()
            .collect();
        if self.0.tail.updates[0].time <= end {
            chunks.push(Arc::new(self.0.tail.clone()));
        }
        DepthHistorySnapshot {
            chunks,
            projection,
            generation: self.0.generation,
            watermark: self.0.last().seq,
        }
    }

    /// Visits the final observation in each occupied bucket in the inclusive time range.
    pub fn project(self, p: DepthProjection, mut visit: impl FnMut(DepthUpdate, &Depth)) {
        let _ = p.run(self.chunks(), |u, d| {
            visit(u, d);
            ControlFlow::Continue(())
        });
    }

    pub fn oldest_time(self) -> UnixMs {
        self.chunks().next().unwrap().updates[0].time
    }

    pub fn project_prices(
        self,
        p: DepthProjection,
        low: Price,
        high: Price,
        mut visit: impl FnMut(DepthUpdate, &Depth),
    ) {
        let _ = p.run_windows(
            self.chunks(),
            None,
            Some((low, high)),
            &mut ReplayState::default(),
            |u, d, _, _| {
                visit(u, d);
                ControlFlow::Continue(())
            },
        );
    }

    pub fn at(self, time: UnixMs, step: PriceStep) -> Option<Depth> {
        at(self.chunks(), time, step)
    }
}

fn at<'a>(
    chunks: impl DoubleEndedIterator<Item = &'a Chunk>,
    time: UnixMs,
    step: PriceStep,
) -> Option<Depth> {
    let mut next = None;
    for chunk in chunks.rev() {
        if chunk.updates[0].time > time {
            next = Some(chunk.updates[0]);
            continue;
        }
        if chunk.updates.last()?.time < time && next.is_some_and(|u| u.discontinuity) {
            return None;
        }
        let end = chunk.updates[chunk.updates.partition_point(|u| u.time <= time) - 1].end;
        let mut depth = Depth::default();
        chunk.apply(&mut depth, ChangeOffsets::default(), end, step, None);
        return Some(depth);
    }
    None
}

impl DepthCursor {
    pub fn includes(self, generation: u64, watermark: u64) -> bool {
        self.generation == generation && self.seq >= watermark
    }
}

#[derive(Default)]
struct ReplayState {
    chunk: usize,
    update: usize,
    offset: ChangeOffsets,
    depth: Depth,
}

pub struct DepthReplay {
    snapshot: DepthHistorySnapshot,
    bounds: Option<(Price, Price)>,
    state: ReplayState,
}

impl DepthReplay {
    pub fn projection(&self) -> DepthProjection {
        self.snapshot.projection
    }

    pub fn watermark(&self) -> u64 {
        self.snapshot.watermark
    }

    /// A slice can yield only after a complete bucket, even across checkpoints.
    pub fn advance(
        &mut self,
        mut visit: impl FnMut(DepthUpdate, &Depth) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.snapshot.projection.run_windows(
            self.snapshot.chunks.iter().map(Arc::as_ref),
            None,
            self.bounds,
            &mut self.state,
            |u, book, _, _| visit(u, book),
        )?;
        self.state.chunk = self.snapshot.chunks.len();
        ControlFlow::Continue(())
    }
}

impl DepthHistorySnapshot {
    pub fn into_replay(self, bounds: Option<(Price, Price)>) -> DepthReplay {
        DepthReplay {
            snapshot: self,
            bounds,
            state: ReplayState::default(),
        }
    }

    /// Visit two inclusive windows with a common step and interval in one replay.
    pub fn project_pair(
        &self,
        cancelled: impl Fn() -> ControlFlow<()>,
        norm: DepthProjection,
        bounds: Option<(Price, Price)>,
        mut render: impl FnMut(DepthUpdate, &Depth),
        mut measure: impl FnMut(DepthUpdate, &Depth),
    ) -> ControlFlow<()> {
        self.projection.run_windows(
            self.chunks.iter().map(Arc::as_ref),
            Some(norm),
            bounds,
            &mut ReplayState::default(),
            |u, book, a, b| {
                cancelled()?;
                if a {
                    render(u, book);
                }
                if b {
                    measure(u, book);
                }
                ControlFlow::Continue(())
            },
        )
    }

    pub fn at(&self, time: UnixMs) -> Option<Depth> {
        if time < self.projection.start || time > self.projection.end {
            return None;
        }
        at(
            self.chunks.iter().map(Arc::as_ref),
            time,
            self.projection.step,
        )
    }

    pub fn project(
        &self,
        visit: impl FnMut(DepthUpdate, &Depth) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.projection
            .run(self.chunks.iter().map(Arc::as_ref), visit)
    }
}

fn apply_side(
    side: &mut BTreeMap<Price, Qty>,
    changes: &[RunChange],
    bid: bool,
    step: PriceStep,
    bounds: Option<(Price, Price)>,
) {
    for c in changes {
        let price = c.price.round_to_side_step(bid, step);
        if bounds.is_some_and(|(lo, hi)| price < lo || price > hi) {
            continue;
        }
        let qty = side.entry(price).or_insert(Qty::ZERO);
        *qty += c.delta;
        if *qty == Qty::ZERO {
            side.remove(&price);
        }
    }
}

impl DepthProjection {
    fn run<'a>(
        self,
        chunks: impl Iterator<Item = &'a Chunk>,
        mut visit: impl FnMut(DepthUpdate, &Depth) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.run_windows(
            chunks,
            None,
            None,
            &mut ReplayState::default(),
            |u, d, _, _| visit(u, d),
        )
    }

    fn run_windows<'a>(
        self,
        chunks: impl Iterator<Item = &'a Chunk>,
        other: Option<Self>,
        bounds: Option<(Price, Price)>,
        state: &mut ReplayState,
        mut visit: impl FnMut(DepthUpdate, &Depth, bool, bool) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let start = other.map_or(self.start, |p| p.start.min(self.start));
        let end = other.map_or(self.end, |p| p.end.max(self.end));

        let (first, resume_at) = (state.chunk, state.update);
        let mut frames = chunks
            .enumerate()
            .skip(first)
            .filter(|(_, c)| c.updates.last().unwrap().time >= start)
            .flat_map(|(index, c)| {
                let from = if index == first { resume_at } else { 0 };
                c.updates
                    .iter()
                    .enumerate()
                    .skip(from)
                    .map(move |(i, u)| (index, c, i, *u))
            })
            .take_while(|(_, _, _, u)| u.time <= end)
            .peekable();

        let mut broken = false;
        while let Some((index, c, i, mut u)) = frames.next() {
            if i == 0 {
                state.depth = Depth::default();
                state.offset = ChangeOffsets::default();
            }
            if u.time < start {
                continue;
            }

            let next = frames.peek().map(|(_, _, _, n)| n.time);
            let final_in = |p: Self| {
                u.time >= p.start
                    && u.time <= p.end
                    && !next.is_some_and(|t| {
                        t <= p.end && t.floor_to(p.interval) == u.time.floor_to(p.interval)
                    })
            };

            if u.time >= self.start && u.time <= self.end {
                broken |= u.discontinuity;
            }

            let primary = final_in(self);
            let secondary = other.is_some_and(final_in);
            if !primary && !secondary {
                continue;
            }

            let offset = state.offset;
            c.apply(&mut state.depth, offset, u.end, self.step, bounds);
            state.offset = u.end;
            if primary {
                u.discontinuity = std::mem::take(&mut broken);
            }
            if visit(u, &state.depth, primary, secondary).is_break() {
                state.chunk = index;
                state.update = i + 1;
                return ControlFlow::Break(());
            }
        }

        ControlFlow::Continue(())
    }
}

impl TickerStore {
    pub(super) fn trim_depth_history(&mut self, total: &mut usize, limit: usize) {
        while *total > limit {
            let oldest = self
                .entries
                .values_mut()
                .flat_map(|entry| entry.depths.0.values_mut())
                .filter_map(|stream| stream.history.as_mut())
                .filter_map(|depth| Some((depth.chunks.front()?.updates[0].seq, depth)))
                .min_by_key(|(seq, _)| *seq);
            let Some((_, depth)) = oldest else {
                break;
            };
            *total -= depth.prune();
        }
    }

    pub fn insert_depth(
        &mut self,
        subscription: DepthSubscription,
        depth: Arc<Depth>,
        time: UnixMs,
    ) -> Option<u64> {
        let (entry, seq) = self.entry_mut(subscription.ticker_info);
        let stream = entry
            .depths
            .0
            .entry((subscription.depth_aggr, subscription.push_freq))
            .or_default();
        let stored = stream.history.get_or_insert_with(|| StoredDepth {
            latest: depth.clone(),
            generation: seq,
            evicted: 0,
            broken: false,
            chunks: Default::default(),
            sealed_bytes: 0,
            tail: Default::default(),
        });
        if stored.tail.updates.last().is_some_and(|u| time < u.time) {
            return None;
        }
        stored.push(depth, time, seq, stream.retention);
        Some(seq)
    }

    pub fn depth_history(&self, subscription: DepthSubscription) -> Option<DepthHistoryView<'_>> {
        self.entries
            .get(&subscription.ticker_info)?
            .depths
            .0
            .get(&(subscription.depth_aggr, subscription.push_freq))?
            .history
            .as_ref()
            .map(DepthHistoryView)
    }

    pub fn depth(&self, subscription: DepthSubscription) -> Option<(Arc<Depth>, u64, UnixMs)> {
        let stored = self.depth_history(subscription)?.0;
        Some((stored.latest.clone(), stored.last().seq, stored.last().time))
    }

    pub(super) fn break_depth_coverage(&mut self, subscription: DepthSubscription) {
        if let Some(stored) = self
            .entries
            .get_mut(&subscription.ticker_info)
            .and_then(|e| {
                e.depths
                    .0
                    .get_mut(&(subscription.depth_aggr, subscription.push_freq))?
                    .history
                    .as_mut()
            })
        {
            stored.broken = true;
        }
    }

    pub fn set_depth_subscriptions(
        &mut self,
        mut active: FxHashMap<DepthSubscription, DepthRetention>,
    ) {
        for (&ticker_info, entry) in &mut self.entries {
            entry.depths.0.retain(|&(depth_aggr, push_freq), stream| {
                stream.set_retention(active.remove(&DepthSubscription {
                    ticker_info,
                    depth_aggr,
                    push_freq,
                }));
                stream.retention.is_some() || stream.history.is_some()
            });
        }

        for (subscription, retention) in active {
            let entry = self.entries.entry(subscription.ticker_info).or_default();
            entry
                .depths
                .0
                .entry((subscription.depth_aggr, subscription.push_freq))
                .or_default()
                .set_retention(Some(retention));
        }
    }
}
