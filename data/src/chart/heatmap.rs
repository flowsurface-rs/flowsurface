pub mod indicators;

use super::Basis;
use exchange::unit::MinQtySize;
use exchange::unit::price::{Price, PriceStep};
use exchange::unit::qty::{Qty, SizeUnit, volume_size_unit};
use exchange::{Timeframe, UnixMs, adapter::MarketKind, depth::Depth};

use rustc_hash::{FxBuildHasher, FxHashMap};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ops::ControlFlow};

pub const CLEANUP_THRESHOLD: usize = 4800;

#[derive(Debug, Copy, Clone, PartialEq, Deserialize, Serialize)]
pub struct Config {
    pub trade_size_filter: f32,
    pub order_size_filter: f32,
    pub trade_size_scale: Option<i32>,
    pub coalescing: Option<CoalesceKind>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            trade_size_filter: 0.0,
            order_size_filter: 0.0,
            trade_size_scale: Some(100),
            coalescing: Some(CoalesceKind::Average(0.15)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SettingsSnapshot {
    pub config: Option<Config>,
    pub indicators: indicators::HeatmapIndicatorConfig,
}

#[derive(Default)]
pub struct HeatmapDataPoint {
    pub grouped_trades: Box<[GroupedTrade]>,
    pub buy_sell: (Qty, Qty),
}

impl HeatmapDataPoint {
    pub fn add_trade(&mut self, trade: &exchange::Trade, step: PriceStep) {
        let grouped_price: Price = trade.price.round_to_side_step(trade.is_sell, step);

        match self
            .grouped_trades
            .binary_search_by(|probe| probe.compare_with(grouped_price, trade.is_sell))
        {
            Ok(index) => self.grouped_trades[index].qty += trade.qty,
            Err(index) => {
                let mut trades = self.grouped_trades.to_vec();
                trades.insert(
                    index,
                    GroupedTrade {
                        is_sell: trade.is_sell,
                        price: grouped_price,
                        qty: trade.qty,
                    },
                );
                self.grouped_trades = trades.into_boxed_slice();
            }
        }

        if trade.is_sell {
            self.buy_sell.1 += trade.qty;
        } else {
            self.buy_sell.0 += trade.qty;
        }
    }
}

pub struct HeatmapTrades {
    pub datapoints: BTreeMap<UnixMs, HeatmapDataPoint>,
    pub interval: Timeframe,
    pub tick_size: PriceStep,
}

impl HeatmapTrades {
    pub fn new(basis: Basis, tick_size: PriceStep) -> Self {
        let timeframe = match basis {
            Basis::Time(interval) => interval,
            Basis::Tick(_) => unimplemented!(),
        };

        Self {
            datapoints: BTreeMap::new(),
            interval: timeframe,
            tick_size,
        }
    }

    pub fn ingest_trades<'a>(&mut self, trades: impl Iterator<Item = &'a exchange::Trade>) {
        for trade in trades {
            let time = trade.time.floor_to(self.interval);
            self.datapoints
                .entry(time)
                .or_default()
                .add_trade(trade, self.tick_size);
        }
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub struct OrderRun {
    pub start_time: UnixMs,
    pub until_time: UnixMs,
    pub qty: Qty,
    pub is_bid: bool,
}

impl OrderRun {
    pub fn new(start_time: UnixMs, aggr_time: Timeframe, qty: Qty, is_bid: bool) -> Self {
        OrderRun {
            start_time,
            until_time: start_time.saturating_add(aggr_time.to_milliseconds()),
            qty,
            is_bid,
        }
    }

    pub fn with_range(&self, earliest: UnixMs, latest: UnixMs) -> Option<&OrderRun> {
        if self.start_time <= latest && self.until_time >= earliest {
            Some(self)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistoricalDepth {
    price_levels: BTreeMap<Price, Vec<OrderRun>>,
    pub aggr_time: Timeframe,
    tick_size: PriceStep,
    min_order_qty: MinQtySize,
    last_snapshot_time: Option<UnixMs>,
}

pub enum DepthSnapshotUpdate {
    Stale,
    Continuous,
    Gap { start: UnixMs },
}

impl HistoricalDepth {
    pub fn new(min_order_qty: MinQtySize, tick_size: PriceStep, basis: Basis) -> Self {
        Self {
            price_levels: BTreeMap::new(),
            aggr_time: match basis {
                Basis::Time(interval) => interval,
                Basis::Tick(_) => unimplemented!(),
            },
            tick_size,
            min_order_qty,
            last_snapshot_time: None,
        }
    }

    #[inline]
    pub fn aggr_time_ms(&self) -> u64 {
        self.aggr_time.to_milliseconds()
    }

    pub fn latest_time(&self) -> Option<UnixMs> {
        self.last_snapshot_time
            .map(|time| time.floor_to(self.aggr_time))
    }

    pub fn insert_latest_depth(&mut self, depth: &Depth, time: UnixMs) -> DepthSnapshotUpdate {
        if let Some(prev_time) = self.last_snapshot_time
            && time < prev_time
        {
            return DepthSnapshotUpdate::Stale;
        }

        let bucket = time.floor_to(self.aggr_time);
        let gap_start = self
            .latest_time()
            .map(|previous| previous.saturating_add(self.aggr_time_ms()))
            .filter(|start| *start < bucket);

        self.process_side(&depth.bids, bucket, true, gap_start.is_some());
        self.process_side(&depth.asks, bucket, false, gap_start.is_some());
        self.last_snapshot_time = Some(time);

        gap_start.map_or(DepthSnapshotUpdate::Continuous, |start| {
            DepthSnapshotUpdate::Gap { start }
        })
    }

    fn process_side(
        &mut self,
        side: &BTreeMap<Price, Qty>,
        time: UnixMs,
        is_bid: bool,
        has_snapshot_gap: bool,
    ) {
        let mut current_price = None;
        let mut current_qty = Qty::ZERO;

        let step = self.tick_size;

        for (price, qty) in side {
            let rounded_price = price.round_to_side_step(is_bid, step);
            if Some(rounded_price) == current_price {
                current_qty += *qty;
            } else {
                if let Some(price) = current_price {
                    self.update_price_level(time, price, current_qty, is_bid, has_snapshot_gap);
                }
                current_price = Some(rounded_price);
                current_qty = *qty;
            }
        }

        if let Some(price) = current_price {
            self.update_price_level(time, price, current_qty, is_bid, has_snapshot_gap);
        }
    }

    fn update_price_level(
        &mut self,
        time: UnixMs,
        price: Price,
        qty: Qty,
        is_bid: bool,
        has_snapshot_gap: bool,
    ) {
        let aggr_time = self.aggr_time;
        let price_level = self.price_levels.entry(price).or_default();

        match price_level.last_mut() {
            Some(last_run) if last_run.is_bid == is_bid => {
                if time > last_run.until_time {
                    if has_snapshot_gap {
                        if qty == last_run.qty {
                            last_run.until_time = time.saturating_add(aggr_time.to_milliseconds());
                            return;
                        }

                        last_run.until_time = time;
                    }

                    price_level.push(OrderRun::new(time, aggr_time, qty, is_bid));
                    return;
                }

                if qty == last_run.qty {
                    let new_until = time.saturating_add(aggr_time.to_milliseconds());
                    if new_until > last_run.until_time {
                        last_run.until_time = new_until;
                    }
                } else {
                    if last_run.until_time > time {
                        last_run.until_time = time;
                    }
                    price_level.push(OrderRun::new(time, aggr_time, qty, is_bid));
                }
            }
            Some(last_run) => {
                if last_run.until_time > time {
                    last_run.until_time = time;
                }
                price_level.push(OrderRun::new(time, aggr_time, qty, is_bid));
            }
            None => {
                price_level.push(OrderRun::new(time, aggr_time, qty, is_bid));
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.price_levels.is_empty()
    }

    pub fn iter_time_filtered(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
        highest: Price,
        lowest: Price,
    ) -> impl Iterator<Item = (&Price, &Vec<OrderRun>)> {
        self.price_levels
            .range(lowest..=highest)
            .filter(move |(_, runs)| {
                runs.iter()
                    .any(|run| run.until_time >= earliest && run.start_time <= latest)
            })
    }

    pub fn latest_order_runs(
        &self,
        highest: Price,
        lowest: Price,
        latest_timestamp: UnixMs,
    ) -> impl Iterator<Item = (&Price, &OrderRun)> {
        self.price_levels
            .range(lowest..=highest)
            .filter_map(move |(price, runs)| {
                runs.last()
                    .filter(|run| run.until_time >= latest_timestamp)
                    .map(|run| (price, run))
            })
    }

    pub fn depth_at(&self, time: UnixMs) -> Depth {
        let mut depth = Depth::default();
        for (&price, runs) in &self.price_levels {
            let first = runs.partition_point(|run| run.until_time <= time);
            if let Some(run) = runs.get(first)
                && run.start_time <= time
                && run.qty > Qty::ZERO
            {
                let side = if run.is_bid {
                    &mut depth.bids
                } else {
                    &mut depth.asks
                };
                side.insert(price, run.qty);
            }
        }
        depth
    }

    pub fn replay_depth_interruptible(
        &self,
        start: UnixMs,
        mut on_snapshot: impl FnMut(UnixMs, &Depth),
        mut control: impl FnMut() -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        #[derive(PartialEq, Eq, PartialOrd, Ord)]
        enum Change {
            Remove,
            Insert,
        }

        let Some(latest) = self.latest_time().filter(|latest| *latest >= start) else {
            return ControlFlow::Continue(());
        };

        // One pending event per price level bounds replay memory.
        let mut cursors = Vec::new();
        for (&price, runs) in &self.price_levels {
            control()?;
            let first = runs.partition_point(|run| run.until_time <= start);
            let mut remaining = runs[first..]
                .iter()
                .take_while(|run| run.start_time <= latest)
                .filter(|run| run.qty > Qty::ZERO && run.start_time < run.until_time);
            if let Some(current) = remaining.next() {
                cursors.push((price, current, remaining));
            }
        }

        let mut changes = BTreeMap::<(UnixMs, Change), Vec<usize>>::new();
        for (index, (_, run, _)) in cursors.iter().enumerate() {
            control()?;
            changes
                .entry((run.start_time.max(start), Change::Insert))
                .or_default()
                .push(index);
        }

        let mut depth = Depth::default();
        let mut time = start;
        while let Some(((next, change), indices)) = changes.pop_first() {
            control()?;
            if next != time {
                on_snapshot(time, &depth);
                time = next;
            }

            for index in indices {
                let (price, current, remaining) = &mut cursors[index];
                let side = if current.is_bid {
                    &mut depth.bids
                } else {
                    &mut depth.asks
                };
                match change {
                    Change::Insert => {
                        side.insert(*price, current.qty);
                        if current.until_time <= latest {
                            changes
                                .entry((current.until_time, Change::Remove))
                                .or_default()
                                .push(index);
                        }
                    }
                    Change::Remove => match remaining.next() {
                        Some(next) if next.start_time == time && next.is_bid == current.is_bid => {
                            side.insert(*price, next.qty);
                            *current = next;
                            if next.until_time <= latest {
                                changes
                                    .entry((next.until_time, Change::Remove))
                                    .or_default()
                                    .push(index);
                            }
                        }
                        Some(next) => {
                            side.remove(price);
                            *current = next;
                            changes
                                .entry((next.start_time, Change::Insert))
                                .or_default()
                                .push(index);
                        }
                        None => {
                            side.remove(price);
                        }
                    },
                }
            }
        }

        control()?;
        on_snapshot(time, &depth);
        if time < latest {
            control()?;
            on_snapshot(latest, &depth);
        }

        ControlFlow::Continue(())
    }

    pub fn cleanup_old_price_levels(&mut self, oldest_time: UnixMs) {
        self.price_levels.iter_mut().for_each(|(_, runs)| {
            runs.retain(|run| run.until_time >= oldest_time);
        });

        self.price_levels.retain(|_, runs| !runs.is_empty());
    }

    pub fn coalesced_runs(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
        highest: Price,
        lowest: Price,
        market_type: MarketKind,
        order_size_filter: f32,
        coalesce_kind: CoalesceKind,
    ) -> Vec<(Price, OrderRun)> {
        let mut result_runs = Vec::new();

        let size_in_quote_ccy = volume_size_unit() == SizeUnit::Quote;

        for (price_at_level, runs_at_price_level) in
            self.iter_time_filtered(earliest, latest, highest, lowest)
        {
            let candidate_runs = runs_at_price_level
                .iter()
                .filter(|run_ref| {
                    if !(run_ref.until_time >= earliest && run_ref.start_time <= latest) {
                        return false;
                    }
                    let order_size = market_type.qty_in_quote_value(
                        run_ref.qty,
                        *price_at_level,
                        size_in_quote_ccy,
                    );
                    order_size as f32 > order_size_filter
                })
                .collect::<Vec<&OrderRun>>();

            if candidate_runs.is_empty() {
                continue;
            }

            let mut current_accumulator_opt: Option<CoalescingRun> = None;

            for run_to_process_ref in candidate_runs {
                let run_to_process = *run_to_process_ref;

                if let Some(current_accumulator) = current_accumulator_opt.as_mut() {
                    let comparison_base_qty = current_accumulator.comparison_qty(&coalesce_kind);
                    let qty_within_threshold = coalesce_kind.is_within_lot_similarity(
                        comparison_base_qty,
                        run_to_process.qty,
                        self.min_order_qty,
                    );

                    if run_to_process.start_time <= current_accumulator.until_time
                        && run_to_process.is_bid == current_accumulator.is_bid
                        && qty_within_threshold
                    {
                        current_accumulator.merge_run(&run_to_process);
                    } else {
                        result_runs.push((
                            *price_at_level,
                            current_accumulator.to_order_run(&coalesce_kind),
                        ));
                        current_accumulator_opt = Some(CoalescingRun::new(&run_to_process));
                    }
                } else {
                    current_accumulator_opt = Some(CoalescingRun::new(&run_to_process));
                }
            }

            if let Some(accumulator) = current_accumulator_opt {
                result_runs.push((*price_at_level, accumulator.to_order_run(&coalesce_kind)));
            }
        }
        result_runs
    }

    pub fn query_grid_qtys(
        &self,
        center_time: UnixMs,
        center_price: Price,
        time_interval_offsets: &[i64],
        price_tick_offsets: &[i64],
        market_type: MarketKind,
        order_size_filter: f32,
        coalesce_kind: Option<CoalesceKind>,
    ) -> FxHashMap<(UnixMs, Price), (Qty, bool)> {
        let aggr_time_ms = self.aggr_time_ms();
        let aggr_time = self.aggr_time;

        let step = self.tick_size;
        let target_prices: Vec<Price> = price_tick_offsets
            .iter()
            .copied()
            .filter_map(|offset| center_price.checked_add_steps(offset, step))
            .collect();
        let capacity = time_interval_offsets.len() * target_prices.len();
        if target_prices.is_empty() {
            return FxHashMap::with_capacity_and_hasher(capacity, FxBuildHasher);
        }

        let query_earliest_time = time_interval_offsets
            .iter()
            .map(|offset| center_time.offset_by_timeframe(aggr_time, *offset))
            .min()
            .unwrap_or(center_time);

        let query_latest_time = time_interval_offsets
            .iter()
            .map(|offset| center_time.offset_by_timeframe(aggr_time, *offset))
            .max()
            .map_or(center_time, |t| t.saturating_add(aggr_time_ms));

        let query_lowest = target_prices.iter().copied().min().unwrap_or(center_price);
        let query_highest = target_prices.iter().copied().max().unwrap_or(center_price);

        let runs_in_vicinity: Vec<(Price, OrderRun)> = if let Some(ck) = coalesce_kind {
            self.coalesced_runs(
                query_earliest_time,
                query_latest_time,
                query_highest,
                query_lowest,
                market_type,
                order_size_filter,
                ck,
            )
        } else {
            self.iter_time_filtered(
                query_earliest_time,
                query_latest_time,
                query_highest,
                query_lowest,
            )
            .flat_map(|(price_level, runs_at_price)| {
                runs_at_price.iter().map(move |run| (*price_level, *run))
            })
            .collect()
        };

        let mut grid_quantities: FxHashMap<(UnixMs, Price), (Qty, bool)> =
            FxHashMap::with_capacity_and_hasher(capacity, FxBuildHasher);
        for target_price_key in target_prices {
            for time_offset in time_interval_offsets {
                let target_time_val = center_time.offset_by_timeframe(aggr_time, *time_offset);
                let current_grid_key = (target_time_val, target_price_key);

                for (run_price_level, run_data) in &runs_in_vicinity {
                    if *run_price_level == target_price_key
                        && run_data.start_time <= target_time_val
                        && run_data.until_time > target_time_val
                    {
                        grid_quantities.insert(current_grid_key, (run_data.qty, run_data.is_bid));
                        break;
                    }
                }
            }
        }
        grid_quantities
    }

    pub fn max_qty_in_range_raw(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
        highest: Price,
        lowest: Price,
    ) -> Qty {
        let mut max_qty = Qty::ZERO;

        for (_price, runs) in self.price_levels.range(lowest..=highest) {
            for run in runs.iter() {
                if run.until_time < earliest || run.start_time > latest {
                    continue;
                }
                max_qty = max_qty.max(run.qty);
            }
        }

        max_qty
    }

    pub fn max_depth_qty_in_range(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
        highest: Price,
        lowest: Price,
        market_type: MarketKind,
        order_size_filter: f32,
    ) -> Qty {
        let mut max_depth_qty = Qty::ZERO;
        let size_in_quote_ccy = volume_size_unit() == SizeUnit::Quote;

        for (price, runs) in self.price_levels.range(lowest..=highest) {
            for run in runs.iter() {
                if run.until_time < earliest || run.start_time > latest {
                    continue;
                }

                let order_size = market_type.qty_in_quote_value(run.qty, *price, size_in_quote_ccy);

                if order_size as f32 > order_size_filter {
                    max_depth_qty = max_depth_qty.max(run.qty);
                }
            }
        }

        max_depth_qty
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
pub enum CoalesceKind {
    First(f32),
    Average(f32),
    Max(f32),
}

impl CoalesceKind {
    pub fn threshold(&self) -> f32 {
        match self {
            CoalesceKind::Average(t) | CoalesceKind::First(t) | CoalesceKind::Max(t) => *t,
        }
    }

    pub fn with_threshold(&self, threshold: f32) -> Self {
        match self {
            CoalesceKind::First(_) => CoalesceKind::First(threshold),
            CoalesceKind::Average(_) => CoalesceKind::Average(threshold),
            CoalesceKind::Max(_) => CoalesceKind::Max(threshold),
        }
    }

    fn is_within_lot_similarity(
        self,
        base_qty: Qty,
        candidate_qty: Qty,
        min_qty: MinQtySize,
    ) -> bool {
        let ratio = self.threshold().max(0.0);

        if !ratio.is_finite() {
            return false;
        }

        let base_lots = base_qty.to_lots(min_qty).max(0);
        let candidate_lots = candidate_qty.to_lots(min_qty).max(0);

        if base_lots == 0 {
            return candidate_lots == 0;
        }

        let lots_diff = base_lots.abs_diff(candidate_lots) as f64;
        let allowed_diff = (base_lots as f64) * (ratio as f64);

        lots_diff <= allowed_diff
    }
}

impl PartialEq for CoalesceKind {
    fn eq(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

impl Eq for CoalesceKind {}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
pub struct CoalescingRun {
    pub start_time: UnixMs,
    pub until_time: UnixMs,
    pub is_bid: bool,
    pub qty_sum: Qty,
    pub run_count: u32,
    first_qty: Qty,
    max_qty: Qty,
}

impl CoalescingRun {
    pub fn new(run: &OrderRun) -> Self {
        let run_qty = run.qty;
        CoalescingRun {
            start_time: run.start_time,
            until_time: run.until_time,
            is_bid: run.is_bid,
            qty_sum: run_qty,
            run_count: 1,
            first_qty: run_qty,
            max_qty: run_qty,
        }
    }

    pub fn merge_run(&mut self, run: &OrderRun) {
        self.until_time = self.until_time.max(run.until_time);
        let run_qty = run.qty;
        self.qty_sum += run_qty;
        self.run_count += 1;
        self.max_qty = self.max_qty.max(run_qty);
    }

    pub fn comparison_qty(&self, kind: &CoalesceKind) -> Qty {
        match kind {
            CoalesceKind::Average(_) => self.current_average_qty(),
            CoalesceKind::Max(_) | CoalesceKind::First(_) => self.first_qty,
        }
    }

    pub fn current_average_qty(&self) -> Qty {
        if self.run_count == 0 {
            Qty::ZERO
        } else {
            let count = i64::from(self.run_count);
            let rounded_units = (self.qty_sum.units + (count / 2)) / count;
            Qty::from_units(rounded_units)
        }
    }

    pub fn to_order_run(&self, kind: &CoalesceKind) -> OrderRun {
        let final_qty = match kind {
            CoalesceKind::Average(_) => self.current_average_qty(),
            CoalesceKind::First(_) => self.first_qty,
            CoalesceKind::Max(_) => self.max_qty,
        };
        OrderRun {
            start_time: self.start_time,
            until_time: self.until_time,
            qty: final_qty,
            is_bid: self.is_bid,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GroupedTrade {
    pub is_sell: bool,
    pub price: Price,
    pub qty: Qty,
}

impl GroupedTrade {
    pub fn compare_with(&self, price: Price, is_sell: bool) -> std::cmp::Ordering {
        if self.is_sell == is_sell {
            self.price.cmp(&price)
        } else {
            self.is_sell.cmp(&is_sell)
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum ProfileKind {
    FixedWindow(usize),
    #[default]
    VisibleRange,
}

impl std::fmt::Display for ProfileKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProfileKind::FixedWindow(_) => write!(f, "Fixed window"),
            ProfileKind::VisibleRange => write!(f, "Visible range"),
        }
    }
}
