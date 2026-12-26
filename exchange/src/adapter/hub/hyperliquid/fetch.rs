use crate::{
    Kline, Price, Qty, Ticker, TickerInfo, TickerStats, Timeframe, UnixMs, Volume,
    adapter::{Exchange, MarketKind},
    depth::{DeOrder, DepthPayload},
    serde_util::{de_opt_string_to_number, de_string_to_number},
    unit::qty::{QtyNormalization, SizeUnit, volume_size_unit},
};

use super::{
    API_DOMAIN, HttpHub, HyperliquidLimiter, MAX_DECIMALS_PERP, MAX_DECIMALS_SPOT, SIG_FIG_LIMIT,
    raw_qty_unit_from_market_type,
};
use crate::adapter::Venue;
use crate::adapter::http::{gather_items, ok_scopes};
use crate::adapter::hub::AdapterError;
use crate::adapter::{KlinePage, kline_page_end};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::HashMap;

const INFO_REQUEST_WEIGHT: usize = 20;
const L2_BOOK_WEIGHT: usize = 2;
const CANDLE_SNAPSHOT_ITEMS_PER_WEIGHT: u64 = 60;

#[derive(Debug, Deserialize)]
struct HyperliquidAssetInfo {
    name: String,
    #[serde(rename = "szDecimals")]
    sz_decimals: u32,
    #[serde(default)]
    index: u32,
    #[serde(rename = "isDelisted", default)]
    is_delisted: bool,
}

#[derive(Debug, Deserialize)]
struct HyperliquidSpotPair {
    name: String,
    tokens: [u32; 2],
    index: u32,
}

#[derive(Debug, Deserialize)]
struct HyperliquidPerpMetaRaw {
    universe: Vec<Value>,
    #[serde(rename = "collateralToken")]
    collateral_token: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct HyperliquidPerpDex {
    name: String,
}

#[derive(Debug, Deserialize)]
struct HyperliquidSpotMeta {
    tokens: Vec<HyperliquidAssetInfo>,
    universe: Vec<HyperliquidSpotPair>,
}

#[derive(Debug, Deserialize)]
struct HyperliquidAssetContext {
    #[serde(rename = "dayNtlVlm", deserialize_with = "de_string_to_number")]
    day_notional_volume: f64,
    #[serde(rename = "markPx", deserialize_with = "de_string_to_number")]
    mark_price: f64,
    #[serde(
        rename = "midPx",
        default,
        deserialize_with = "de_opt_string_to_number"
    )]
    mid_price: Option<f64>,
    #[serde(rename = "prevDayPx", deserialize_with = "de_string_to_number")]
    prev_day_price: f64,
}

impl HyperliquidAssetContext {
    fn price(&self) -> f64 {
        self.mid_price
            .filter(|&p| p > 0.0)
            .unwrap_or(self.mark_price)
    }
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct HyperliquidKline {
    #[serde(rename = "t")]
    time: u64,
    #[serde(rename = "T")]
    close_time: u64,
    #[serde(rename = "s")]
    symbol: String,
    #[serde(rename = "i")]
    interval: String,
    #[serde(rename = "o", deserialize_with = "de_string_to_number")]
    open: f64,
    #[serde(rename = "h", deserialize_with = "de_string_to_number")]
    high: f64,
    #[serde(rename = "l", deserialize_with = "de_string_to_number")]
    low: f64,
    #[serde(rename = "c", deserialize_with = "de_string_to_number")]
    close: f64,
    #[serde(rename = "v", deserialize_with = "de_string_to_number")]
    volume: f64,
    #[serde(rename = "n")]
    trade_count: u64,
}

#[derive(Debug, Deserialize)]
struct HyperliquidDepth {
    levels: [Vec<HyperliquidLevel>; 2],
    time: u64,
}

#[derive(Debug, Deserialize)]
struct HyperliquidLevel {
    #[serde(deserialize_with = "de_string_to_number")]
    px: f64,
    #[serde(deserialize_with = "de_string_to_number")]
    sz: f64,
}

type TickerMetadata = (
    HashMap<Ticker, Option<TickerInfo>>,
    HashMap<Ticker, TickerStats>,
);

async fn post_info<T: DeserializeOwned>(
    hub: &mut HttpHub<HyperliquidLimiter>,
    body: &Value,
) -> Result<T, AdapterError> {
    let url = format!("{}/info", API_DOMAIN);
    hub.post_json(&url, INFO_REQUEST_WEIGHT, body).await
}

async fn fetch_metadata(
    hub: &mut HttpHub<HyperliquidLimiter>,
    market: MarketKind,
) -> Result<TickerMetadata, AdapterError> {
    match market {
        MarketKind::LinearPerps => fetch_perps_metadata(hub).await,
        MarketKind::Spot => fetch_spot_metadata(hub).await,
        _ => Err(AdapterError::InvalidRequest(format!(
            "Hyperliquid metadata fetch not supported for {market:?}"
        ))),
    }
}

async fn fetch_meta_for_dex(
    hub: &mut HttpHub<HyperliquidLimiter>,
    dex_name: Option<&str>,
    spot_token_names_by_index: Option<&HashMap<u32, String>>,
) -> Result<TickerMetadata, AdapterError> {
    let body = match dex_name {
        Some(name) => json!({ "type": "metaAndAssetCtxs", "dex": name }),
        None => json!({ "type": "metaAndAssetCtxs" }),
    };

    let (metadata, asset_contexts): (HyperliquidPerpMetaRaw, Vec<Value>) =
        post_info(hub, &body).await?;

    process_perp_assets(
        &metadata,
        &asset_contexts,
        Exchange::HyperliquidLinear,
        spot_token_names_by_index,
    )
}

async fn fetch_perps_metadata(
    hub: &mut HttpHub<HyperliquidLimiter>,
) -> Result<TickerMetadata, AdapterError> {
    let dexes: Vec<Option<HyperliquidPerpDex>> =
        post_info(hub, &json!({ "type": "perpDexs" })).await?;

    let spot_token_names_by_index = match fetch_spot_token_names_by_index(hub).await {
        Ok(map) => Some(map),
        Err(error) => {
            log::warn!(
                "Failed to resolve Hyperliquid spot token names. Perp quote labels may be incomplete: {}",
                error
            );
            None
        }
    };

    let dex_names: Vec<Option<String>> = dexes.into_iter().map(|dex| dex.map(|d| d.name)).collect();

    let mut results = Vec::with_capacity(dex_names.len());
    for dex_name in dex_names {
        let result =
            fetch_meta_for_dex(hub, dex_name.as_deref(), spot_token_names_by_index.as_ref()).await;
        results.push((dex_name.unwrap_or_else(|| "default".to_string()), result));
    }

    let mut combined_info = HashMap::new();
    let mut combined_stats = HashMap::new();
    for (info_map, stats_map) in ok_scopes(Venue::Hyperliquid, "ticker_metadata", results)? {
        combined_info.extend(info_map);
        combined_stats.extend(stats_map);
    }

    Ok((combined_info, combined_stats))
}

async fn fetch_spot_token_names_by_index(
    hub: &mut HttpHub<HyperliquidLimiter>,
) -> Result<HashMap<u32, String>, AdapterError> {
    let body = json!({"type": "spotMetaAndAssetCtxs"});
    let (spot_meta, _): (HyperliquidSpotMeta, serde::de::IgnoredAny) =
        post_info(hub, &body).await?;

    Ok(spot_meta
        .tokens
        .into_iter()
        .map(|token| (token.index, token.name))
        .collect())
}

async fn fetch_spot_metadata(
    hub: &mut HttpHub<HyperliquidLimiter>,
) -> Result<TickerMetadata, AdapterError> {
    let body = json!({"type": "spotMetaAndAssetCtxs"});
    let (spot_meta, asset_contexts): (HyperliquidSpotMeta, Vec<Value>) =
        post_info(hub, &body).await?;

    process_spot_assets(&spot_meta, &asset_contexts, Exchange::HyperliquidSpot)
}

fn collect_ticker_metadata(
    parsed: HashMap<Ticker, (u32, HyperliquidAssetContext)>,
) -> TickerMetadata {
    let mut ticker_info_map = HashMap::new();
    let mut ticker_stats_map = HashMap::new();

    for (ticker, (sz_decimals, ctx)) in parsed {
        let price = ctx.price();
        if price <= 0.0 {
            continue;
        }

        let ticker_info = create_ticker_info(ticker, price, sz_decimals);
        ticker_info_map.insert(ticker, Some(ticker_info));

        ticker_stats_map.insert(
            ticker,
            TickerStats {
                mark_price: Price::from_f64(ctx.mark_price),
                daily_price_chg: daily_price_chg_pct(price, ctx.prev_day_price),
                daily_volume: Qty::from_f64(ctx.day_notional_volume),
            },
        );
    }

    (ticker_info_map, ticker_stats_map)
}

fn process_perp_assets(
    metadata: &HyperliquidPerpMetaRaw,
    asset_contexts: &[Value],
    exchange: Exchange,
    spot_token_names_by_index: Option<&HashMap<u32, String>>,
) -> Result<TickerMetadata, AdapterError> {
    let collateral_token_name = metadata
        .collateral_token
        .and_then(|token| spot_token_names_by_index.and_then(|token_names| token_names.get(&token)))
        .map(String::as_str);

    let parsed = gather_items(
        Venue::Hyperliquid,
        "ticker_metadata (perp)",
        metadata.universe.iter().enumerate(),
        |(index, asset_val)| -> Result<_, String> {
            let ctx_val = asset_contexts
                .get(index)
                .ok_or_else(|| format!("Missing asset context at index {index}"))?;
            let asset_info: HyperliquidAssetInfo = serde_json::from_value(asset_val.clone())
                .map_err(|e| format!("asset[{index}]: {e}"))?;
            if asset_info.is_delisted {
                return Ok(None);
            }
            let ctx: HyperliquidAssetContext = serde_json::from_value(ctx_val.clone())
                .map_err(|e| format!("{}: {e}", asset_info.name))?;
            if ctx.mid_price.is_none() {
                return Ok(None);
            }
            let Some(ticker) =
                create_perp_ticker(&asset_info.name, exchange, collateral_token_name)
            else {
                log::warn!(
                    "Skipping unsupported Hyperliquid perp symbol: {}",
                    asset_info.name
                );
                return Ok(None);
            };
            Ok(Some((ticker, (asset_info.sz_decimals, ctx))))
        },
    )?;

    Ok(collect_ticker_metadata(parsed))
}

fn create_perp_ticker(
    symbol: &str,
    exchange: Exchange,
    quote_symbol: Option<&str>,
) -> Option<Ticker> {
    if !Ticker::is_valid_symbol(symbol) {
        return None;
    }

    let Some(quote_symbol) = quote_symbol else {
        return Some(Ticker::new(symbol, exchange));
    };

    if symbol.ends_with(quote_symbol) {
        return Some(Ticker::new(symbol, exchange));
    }

    let display_symbol = format!("{}{}", symbol, quote_symbol);
    if !Ticker::is_valid_display(&display_symbol) {
        log::warn!(
            "Hyperliquid perp display symbol invalid, keeping raw symbol: {} -> {}",
            symbol,
            display_symbol
        );
        return Some(Ticker::new(symbol, exchange));
    }

    Some(Ticker::new_with_display(
        symbol,
        exchange,
        Some(&display_symbol),
    ))
}

fn process_spot_assets(
    spot_meta: &HyperliquidSpotMeta,
    asset_contexts: &[Value],
    exchange: Exchange,
) -> Result<TickerMetadata, AdapterError> {
    let parsed = gather_items(
        Venue::Hyperliquid,
        "ticker_metadata (spot)",
        &spot_meta.universe,
        |pair| -> Result<_, String> {
            let ctx_val = asset_contexts
                .get(pair.index as usize)
                .ok_or_else(|| format!("Missing asset context for {}", pair.name))?;
            let base_token = spot_meta
                .tokens
                .iter()
                .find(|t| t.index == pair.tokens[0])
                .ok_or_else(|| format!("Missing base token for {}", pair.name))?;
            let ctx: HyperliquidAssetContext = serde_json::from_value(ctx_val.clone())
                .map_err(|e| format!("{}: {e}", pair.name))?;
            if ctx.mid_price.is_none() {
                return Ok(None);
            }
            if !Ticker::is_valid_symbol(&pair.name) {
                log::warn!(
                    "Skipping unsupported Hyperliquid spot symbol: {}",
                    pair.name
                );
                return Ok(None);
            }
            let display_symbol = create_display_symbol(&pair.name, &spot_meta.tokens, &pair.tokens);
            let ticker = if Ticker::is_valid_display(&display_symbol) {
                Ticker::new_with_display(&pair.name, exchange, Some(&display_symbol))
            } else {
                log::warn!(
                    "Hyperliquid spot display symbol invalid, keeping raw symbol: {} -> {}",
                    pair.name,
                    display_symbol
                );
                Ticker::new(&pair.name, exchange)
            };
            Ok(Some((ticker, (base_token.sz_decimals, ctx))))
        },
    )?;

    Ok(collect_ticker_metadata(parsed))
}

fn create_ticker_info(ticker: Ticker, price: f64, sz_decimals: u32) -> TickerInfo {
    let market = ticker.market_type();

    let tick_size = compute_tick_size(price, sz_decimals, market);
    let min_qty = 10.0_f32.powi(-(sz_decimals as i32));

    TickerInfo::new(ticker, tick_size, min_qty, None)
}

fn create_display_symbol(
    pair_name: &str,
    tokens: &[HyperliquidAssetInfo],
    token_indices: &[u32; 2],
) -> String {
    if pair_name.starts_with('@') {
        let base_token = tokens.iter().find(|t| t.index == token_indices[0]);
        let quote_token = tokens.iter().find(|t| t.index == token_indices[1]);

        if let (Some(base), Some(quote)) = (base_token, quote_token) {
            format!("{}{}", base.name, quote.name)
        } else {
            pair_name.to_string()
        }
    } else {
        pair_name.replace('/', "")
    }
}

fn daily_price_chg_pct(price: f64, prev_day_price: f64) -> f32 {
    if prev_day_price > 0.0 {
        (((price - prev_day_price) / prev_day_price) * 100.0) as f32
    } else {
        0.0
    }
}

fn compute_tick_size(price: f64, sz_decimals: u32, market: MarketKind) -> f32 {
    if price <= 0.0 {
        return 0.001;
    }

    let max_system_decimals = match market {
        MarketKind::Spot => MAX_DECIMALS_SPOT as i32,
        MarketKind::InversePerps | MarketKind::LinearPerps => MAX_DECIMALS_PERP as i32,
    };
    let decimal_cap = (max_system_decimals - sz_decimals as i32).max(0);

    let int_digits = if price >= 1.0 {
        (price.abs().log10().floor() as i32 + 1).max(1)
    } else {
        0
    };

    if int_digits > SIG_FIG_LIMIT {
        return 1.0;
    }

    if price >= 1.0 {
        let remaining_sig = (SIG_FIG_LIMIT - int_digits).max(0);
        if remaining_sig == 0 || decimal_cap == 0 {
            1.0
        } else {
            10_f32.powi(-remaining_sig.min(decimal_cap))
        }
    } else {
        let lg = price.abs().log10().floor() as i32;
        let leading_zeros = (-lg - 1).max(0);
        let total_decimals = (leading_zeros + SIG_FIG_LIMIT).min(decimal_cap);
        if total_decimals <= 0 {
            1.0
        } else {
            10_f32.powi(-total_decimals)
        }
    }
}

pub(super) async fn fetch_depth_snapshot(
    hub: &mut HttpHub<HyperliquidLimiter>,
    ticker: Ticker,
) -> Result<DepthPayload, AdapterError> {
    let (symbol_str, market_type) = ticker.to_full_symbol_and_type();
    if market_type == MarketKind::InversePerps {
        return Err(AdapterError::InvalidRequest(
            "Hyperliquid inverse market is not supported".to_string(),
        ));
    }

    let url = format!("{}/info", API_DOMAIN);
    let body = json!({
        "type": "l2Book",
        "coin": symbol_str,
    });

    let depth: HyperliquidDepth = hub.post_json(&url, L2_BOOK_WEIGHT, &body).await?;

    let bids = depth.levels[0]
        .iter()
        .map(|level| DeOrder {
            price: level.px,
            qty: level.sz,
        })
        .collect();
    let asks = depth.levels[1]
        .iter()
        .map(|level| DeOrder {
            price: level.px,
            qty: level.sz,
        })
        .collect();

    Ok(DepthPayload {
        last_update_id: depth.time,
        time: depth.time.into(),
        bids,
        asks,
    })
}

pub(super) async fn fetch_ticker_metadata(
    hub: &mut HttpHub<HyperliquidLimiter>,
    market: MarketKind,
) -> Result<super::super::TickerMetadataMap, AdapterError> {
    let (ticker_info_map, _) = fetch_metadata(hub, market).await?;
    Ok(ticker_info_map)
}

pub(super) async fn fetch_ticker_stats(
    hub: &mut HttpHub<HyperliquidLimiter>,
    market: MarketKind,
) -> Result<super::super::TickerStatsMap, AdapterError> {
    let (_, ticker_stats_map) = fetch_metadata(hub, market).await?;
    Ok(ticker_stats_map)
}

pub(super) async fn fetch_klines(
    hub: &mut HttpHub<HyperliquidLimiter>,
    ticker_info: TickerInfo,
    timeframe: Timeframe,
    from: UnixMs,
    to: UnixMs,
) -> Result<KlinePage, AdapterError> {
    let max_bars = ticker_info.exchange().max_kline_fetch_bars();
    let page_to = kline_page_end(from, to, timeframe, max_bars)?;
    let ticker = ticker_info.ticker;
    let interval = timeframe.to_string();

    let url = format!("{}/info", API_DOMAIN);
    let (symbol_str, _) = ticker.to_full_symbol_and_type();

    let start_time = from.as_u64();
    let end_time = page_to.saturating_sub(1).as_u64();

    let body = json!({
        "type": "candleSnapshot",
        "req": {
            "coin": symbol_str,
            "interval": interval,
            "startTime": start_time,
            "endTime": end_time
        }
    });

    let expected_bars = (page_to.as_u64() - from.as_u64())
        .div_ceil(timeframe.to_milliseconds().max(1))
        .clamp(1, max_bars);
    let weight = INFO_REQUEST_WEIGHT
        + usize::try_from(expected_bars.div_ceil(CANDLE_SNAPSHOT_ITEMS_PER_WEIGHT))
            .unwrap_or(usize::MAX);

    let klines_data: Vec<HyperliquidKline> = hub.post_json(&url, weight, &body).await?;

    let size_in_quote_ccy = volume_size_unit() == SizeUnit::Quote;
    let qty_norm = QtyNormalization::with_raw_qty_unit(
        size_in_quote_ccy,
        ticker_info,
        raw_qty_unit_from_market_type(ticker_info.market_type()),
    );

    let klines = klines_data
        .into_iter()
        .map(|hl_kline| {
            let volume = qty_norm.normalize_qty(hl_kline.volume, hl_kline.close);

            Kline::new(
                hl_kline.time,
                hl_kline.open,
                hl_kline.high,
                hl_kline.low,
                hl_kline.close,
                Volume::TotalOnly(volume),
                ticker_info.min_ticksize,
            )
        })
        .collect();

    Ok(KlinePage::new(klines, from, page_to))
}
