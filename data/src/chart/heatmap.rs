pub mod indicators;

use super::Basis;

use exchange::unit::price::{Price, PriceStep};
use exchange::unit::qty::Qty;
use exchange::{Timeframe, UnixMs};

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const HEATMAP_HISTORY_BUCKETS: u32 = 8192;

pub fn history_cutoff(latest: UnixMs, interval: Timeframe) -> UnixMs {
    latest
        .floor_to(interval)
        .saturating_sub(u64::from(HEATMAP_HISTORY_BUCKETS) * interval.to_milliseconds())
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub enum TradeBubbleMode {
    Fixed,
    ByVolume,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct TradeBubbleConfig {
    pub mode: TradeBubbleMode,
    #[serde(deserialize_with = "TradeBubbleConfig::load_diameter_px")]
    pub diameter_px: u8,
    #[serde(deserialize_with = "TradeBubbleConfig::load_scale_pct")]
    pub scale_pct: u16,
}

impl TradeBubbleConfig {
    pub const DIAMETER: std::ops::RangeInclusive<u8> = 3..=24;
    pub const SCALE: std::ops::RangeInclusive<u16> = 10..=200;

    fn load_diameter_px<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
        let (min, max) = Self::DIAMETER.into_inner();
        Ok(i64::deserialize(d)?.clamp(min.into(), max.into()) as u8)
    }

    fn load_scale_pct<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
        let (min, max) = Self::SCALE.into_inner();
        Ok(i64::deserialize(d)?.clamp(min.into(), max.into()) as u16)
    }
}

impl Default for TradeBubbleConfig {
    fn default() -> Self {
        Self {
            mode: TradeBubbleMode::ByVolume,
            diameter_px: 6,
            scale_pct: 100,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Deserialize, Serialize)]
pub struct Config {
    pub trade_size_filter: f32,
    pub order_size_filter: f32,
    #[serde(default)]
    pub trade_bubbles: TradeBubbleConfig,
    pub coalescing: Option<CoalesceKind>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            trade_size_filter: 0.0,
            order_size_filter: 0.0,
            trade_bubbles: TradeBubbleConfig::default(),
            coalescing: Some(CoalesceKind::Average(0.15)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SettingsSnapshot {
    pub config: Config,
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
}
impl PartialEq for CoalesceKind {
    fn eq(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

impl Eq for CoalesceKind {}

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
