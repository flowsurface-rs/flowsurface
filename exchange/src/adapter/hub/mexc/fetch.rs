use crate::{
    Kline, Price, Qty, Ticker, TickerInfo, TickerStats, Timeframe, UnixMs, Volume,
    adapter::MarketKind,
    depth::{DeOrder, DepthPayload},
    serde_util::{self, de_string_to_number},
    unit::qty::{QtyNormalization, SizeUnit, volume_size_unit},
};

use super::{
    FETCH_DOMAIN, HttpHub, MexcLimiter, convert_to_mexc_timeframe, exchange_from_market_type,
    mexc_perps_market_from_symbol, raw_qty_unit_from_market_type,
};
use crate::adapter::Venue;
use crate::adapter::http::{gather_items, ok_scopes};
use crate::adapter::hub::AdapterError;
use crate::adapter::{KlinePage, kline_page_end};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

// Spot responses are capped at 500 even with a larger requested limit.
const MAX_SPOT_KLINE_BARS: u64 = 500;
const MAX_PERP_KLINE_BARS: u64 = 2_000;

#[derive(Deserialize)]
struct SymbolsEnvelope {
    symbols: Vec<Value>,
}

#[derive(Deserialize)]
struct DataEnvelope<T> {
    data: Vec<T>,
}

#[allow(dead_code)]
#[derive(Deserialize, Debug)]
struct FuturesApiResponse {
    success: bool,
    code: u8,
    data: Value,
}

#[allow(dead_code)]
#[derive(Deserialize, Debug)]
struct KlineSpot {
    #[serde()]
    open_ts: u64,
    #[serde(deserialize_with = "de_string_to_number")]
    open: f64,
    #[serde(deserialize_with = "de_string_to_number")]
    high: f64,
    #[serde(deserialize_with = "de_string_to_number")]
    low: f64,
    #[serde(deserialize_with = "de_string_to_number")]
    close: f64,
    #[serde(deserialize_with = "de_string_to_number")]
    vol: f64,
    #[serde()]
    close_ts: u64,
    #[serde(deserialize_with = "de_string_to_number")]
    asset_vol: f64,
}

#[derive(Deserialize)]
struct DepthSnapshotResponse {
    #[serde(rename = "data")]
    data: DepthData,
}

#[derive(Deserialize)]
struct DepthData {
    #[serde(rename = "asks")]
    asks: Vec<DeOrder>,
    #[serde(rename = "bids")]
    bids: Vec<DeOrder>,
    #[serde(rename = "version")]
    version: u64,
    #[serde(rename = "timestamp")]
    timestamp: u64,
}

pub(super) async fn fetch_depth_snapshot(
    hub: &mut HttpHub<MexcLimiter>,
    ticker: Ticker,
) -> Result<DepthPayload, AdapterError> {
    let (symbol_str, market_type) = ticker.to_full_symbol_and_type();
    if market_type == MarketKind::Spot {
        return Err(AdapterError::InvalidRequest(
            "MEXC spot depth snapshot is not supported in this stream".to_string(),
        ));
    }

    let url = format!("{FETCH_DOMAIN}/v1/contract/depth/{symbol_str}?limit=1000");
    let snapshot: DepthSnapshotResponse = hub.get_json(&url, 1).await?;

    Ok(DepthPayload {
        last_update_id: snapshot.data.version,
        time: UnixMs(snapshot.data.timestamp),
        bids: snapshot.data.bids,
        asks: snapshot.data.asks,
    })
}

pub(super) async fn fetch_ticker_metadata(
    hub: &mut HttpHub<MexcLimiter>,
    markets: &[MarketKind],
) -> Result<super::super::TickerMetadataMap, AdapterError> {
    let include_spot = markets.contains(&MarketKind::Spot);
    let include_perps = markets
        .iter()
        .any(|m| matches!(m, MarketKind::LinearPerps | MarketKind::InversePerps));

    let mut results = Vec::new();
    if include_spot {
        results.push(("spot", fetch_spot_metadata(hub).await));
    }
    if include_perps {
        results.push(("perps", fetch_perps_metadata(hub, markets).await));
    }

    Ok(ok_scopes(Venue::Mexc, "ticker_metadata", results)?
        .into_iter()
        .flatten()
        .collect())
}

async fn fetch_spot_metadata(
    hub: &mut HttpHub<MexcLimiter>,
) -> Result<super::super::TickerMetadataMap, AdapterError> {
    let url = format!("{FETCH_DOMAIN}/v3/exchangeInfo");
    let symbols = hub.get_json::<SymbolsEnvelope>(&url, 1).await?.symbols;
    let exchange = exchange_from_market_type(MarketKind::Spot);

    gather_items(
        Venue::Mexc,
        "ticker_metadata (spot)",
        symbols,
        |item| -> Result<_, String> {
            if let Some(status) = item["status"].as_str()
                && status != "1"
                && status != "2"
            {
                return Ok(None);
            }

            let symbol_str = item["symbol"].as_str().ok_or("Missing symbol")?;

            if !exchange.is_symbol_supported(symbol_str, true) {
                return Ok(None);
            }
            if let Some(quote_asset) = item["quoteAsset"].as_str()
                && quote_asset != "USDT"
                && quote_asset != "USDC"
                && quote_asset != "USD"
            {
                return Ok(None);
            }

            let min_qty = serde_util::value_as_f32(&item["baseSizePrecision"])
                .ok_or_else(|| format!("Missing baseSizePrecision for {symbol_str}"))?;
            let quote_asset_precision = item["quoteAssetPrecision"]
                .as_i64()
                .ok_or_else(|| format!("Missing quoteAssetPrecision for {symbol_str}"))?;

            let min_ticksize = 10f32.powi(-quote_asset_precision as i32);
            let ticker = Ticker::new(symbol_str, exchange);
            Ok(Some((
                ticker,
                Some(TickerInfo::new(ticker, min_ticksize, min_qty, None)),
            )))
        },
    )
}

async fn fetch_perps_metadata(
    hub: &mut HttpHub<MexcLimiter>,
    markets: &[MarketKind],
) -> Result<super::super::TickerMetadataMap, AdapterError> {
    let url = format!("{FETCH_DOMAIN}/v1/contract/detail");
    let result_list = hub.get_json::<DataEnvelope<Value>>(&url, 1).await?.data;

    gather_items(
        Venue::Mexc,
        "ticker_metadata (perps)",
        result_list,
        |item| -> Result<_, String> {
            if let Some(state) = item["state"].as_i64()
                && state != 0
            {
                return Ok(None);
            }

            let symbol = item["symbol"].as_str().ok_or("Missing symbol")?;
            let quote_asset = item["quoteCoin"]
                .as_str()
                .ok_or_else(|| format!("Missing quoteCoin for {symbol}"))?;

            if quote_asset != "USDT" && quote_asset != "USD" && quote_asset != "USDC" {
                return Ok(None);
            }

            let settle_asset = item["settleCoin"]
                .as_str()
                .ok_or_else(|| format!("Missing settleCoin for {symbol}"))?;
            let base_asset = item["baseCoin"]
                .as_str()
                .ok_or_else(|| format!("Missing baseCoin for {symbol}"))?;

            let perps_market = if settle_asset == base_asset {
                MarketKind::InversePerps
            } else if settle_asset == quote_asset {
                MarketKind::LinearPerps
            } else {
                return Err(format!("Unknown contract type for {symbol}"));
            };

            if !markets.contains(&perps_market) {
                return Ok(None);
            }

            let exchange = exchange_from_market_type(perps_market);
            if !exchange.is_symbol_supported(symbol, true) {
                return Ok(None);
            }

            let min_qty_contracts = serde_util::value_as_f32(&item["minVol"])
                .ok_or_else(|| format!("Missing minVol (min_qty) for {symbol}"))?;
            let min_ticksize = serde_util::value_as_f32(&item["priceUnit"])
                .ok_or_else(|| format!("Missing priceUnit (ticksize) for {symbol}"))?;
            let contract_size = serde_util::value_as_f32(&item["contractSize"])
                .ok_or_else(|| format!("Missing contractSize for {symbol}"))?;

            let min_qty = min_qty_contracts * contract_size;
            let ticker = Ticker::new(symbol, exchange);
            Ok(Some((
                ticker,
                Some(TickerInfo::new(
                    ticker,
                    min_ticksize,
                    min_qty,
                    Some(contract_size),
                )),
            )))
        },
    )
}

pub(super) async fn fetch_ticker_stats(
    hub: &mut HttpHub<MexcLimiter>,
    markets: &[MarketKind],
    contract_sizes: Option<&HashMap<Ticker, crate::unit::ContractSize>>,
) -> Result<super::super::TickerStatsMap, AdapterError> {
    let include_spot = markets.contains(&MarketKind::Spot);
    let include_perps = markets
        .iter()
        .any(|m| matches!(m, MarketKind::LinearPerps | MarketKind::InversePerps));

    let mut results = Vec::new();
    if include_spot {
        results.push(("spot", fetch_spot_stats(hub).await));
    }
    if include_perps {
        results.push((
            "perps",
            fetch_perps_stats(hub, markets, contract_sizes).await,
        ));
    }

    Ok(ok_scopes(Venue::Mexc, "ticker_stats", results)?
        .into_iter()
        .flatten()
        .collect())
}

async fn fetch_spot_stats(
    hub: &mut HttpHub<MexcLimiter>,
) -> Result<super::super::TickerStatsMap, AdapterError> {
    let exchange = exchange_from_market_type(MarketKind::Spot);
    let url = format!("{FETCH_DOMAIN}/v3/ticker/24hr");
    let result_list = hub.get_json::<Vec<Value>>(&url, 1).await?;

    gather_items(
        Venue::Mexc,
        "ticker_stats (spot)",
        result_list,
        |item| -> Result<_, String> {
            let symbol = item["symbol"].as_str().ok_or("Symbol not found")?;

            if !exchange.is_symbol_supported(symbol, false) {
                return Ok(None);
            }
            if !symbol.ends_with("USDT") && !symbol.ends_with("USD") && !symbol.ends_with("USDC") {
                return Ok(None);
            }

            let last_price = serde_util::value_as_f64(&item["lastPrice"])
                .ok_or_else(|| format!("Last price not found for {symbol}"))?;
            let price_change_percent = serde_util::value_as_f32(&item["priceChangePercent"])
                .ok_or_else(|| format!("Price change percent not found for {symbol}"))?;
            let volume = serde_util::value_as_f64(&item["volume"])
                .ok_or_else(|| format!("Volume not found for {symbol}"))?;

            let volume_in_usd =
                serde_util::value_as_f64(&item["quoteVolume"]).unwrap_or(volume * last_price);

            Ok(Some((
                Ticker::new(symbol, exchange),
                TickerStats {
                    mark_price: Price::from_f64(last_price),
                    daily_price_chg: price_change_percent * 100.0,
                    daily_volume: Qty::from_f64(volume_in_usd),
                },
            )))
        },
    )
}

async fn fetch_perps_stats(
    hub: &mut HttpHub<MexcLimiter>,
    markets: &[MarketKind],
    contract_sizes: Option<&HashMap<Ticker, crate::unit::ContractSize>>,
) -> Result<super::super::TickerStatsMap, AdapterError> {
    let url = format!("{FETCH_DOMAIN}/v1/contract/ticker");
    let result_list = hub.get_json::<DataEnvelope<Value>>(&url, 1).await?.data;

    gather_items(
        Venue::Mexc,
        "ticker_stats (perps)",
        result_list,
        |item| -> Result<_, String> {
            let symbol = item["symbol"].as_str().ok_or("Symbol not found")?;

            let Some(perps_market) = mexc_perps_market_from_symbol(symbol, contract_sizes) else {
                return Ok(None);
            };
            if !markets.contains(&perps_market) {
                return Ok(None);
            }

            let exchange = exchange_from_market_type(perps_market);
            if !exchange.is_symbol_supported(symbol, false) {
                return Ok(None);
            }

            let ticker = Ticker::new(symbol, exchange);
            let Some(cs) = contract_sizes.and_then(|sizes| sizes.get(&ticker)).copied() else {
                return Ok(None);
            };

            let last_price = serde_util::value_as_f64(&item["lastPrice"])
                .ok_or_else(|| format!("Last price not found for {symbol}"))?;
            // riseFallRatesOfTimezone[0] is rolling 24h; riseFallRate is UTC+8 daily.
            let rise_fall_rate = serde_util::value_as_f32(&item["riseFallRatesOfTimezone"][0])
                .or_else(|| serde_util::value_as_f32(&item["riseFallRate"]))
                .ok_or_else(|| format!("Missing riseFallRate for {symbol}"))?;
            let volume_24 = serde_util::value_as_f64(&item["volume24"])
                .ok_or_else(|| format!("Missing volume24 for {symbol}"))?;

            let volume_in_usd = if perps_market == MarketKind::InversePerps {
                volume_24 * cs.as_f64()
            } else {
                volume_24 * cs.as_f64() * last_price
            };

            Ok(Some((
                ticker,
                TickerStats {
                    mark_price: Price::from_f64(last_price),
                    daily_price_chg: rise_fall_rate * 100.0,
                    daily_volume: Qty::from_f64(volume_in_usd),
                },
            )))
        },
    )
}

pub(super) async fn fetch_klines(
    hub: &mut HttpHub<MexcLimiter>,
    ticker_info: TickerInfo,
    timeframe: Timeframe,
    from: UnixMs,
    to: UnixMs,
) -> Result<KlinePage, AdapterError> {
    let max_bars = match ticker_info.market_type() {
        MarketKind::Spot => MAX_SPOT_KLINE_BARS,
        MarketKind::LinearPerps | MarketKind::InversePerps => MAX_PERP_KLINE_BARS,
    };
    let page_to = kline_page_end(from, to, timeframe, max_bars)?;
    let ticker = ticker_info.ticker;

    let (symbol_str, market_type) = ticker.to_full_symbol_and_type();
    let timeframe_str = convert_to_mexc_timeframe(timeframe, market_type).ok_or_else(|| {
        AdapterError::InvalidRequest(format!(
            "Unsupported MEXC kline timeframe {timeframe} for {market_type}"
        ))
    })?;

    let size_in_quote_ccy = volume_size_unit() == SizeUnit::Quote;
    let qty_norm = QtyNormalization::with_raw_qty_unit(
        size_in_quote_ccy,
        ticker_info,
        raw_qty_unit_from_market_type(market_type),
    );

    let mut url = match market_type {
        MarketKind::Spot => format!(
            "{FETCH_DOMAIN}/v3/klines?symbol={}&interval={}&limit={max_bars}",
            symbol_str.to_uppercase(),
            timeframe_str
        ),
        MarketKind::LinearPerps | MarketKind::InversePerps => format!(
            "{FETCH_DOMAIN}/v1/contract/kline/{}?interval={}",
            symbol_str.to_uppercase(),
            timeframe_str
        ),
    };

    let start_ms = from.as_u64();
    let end_ms = page_to.saturating_sub(1).as_u64();
    match market_type {
        MarketKind::Spot => {
            url.push_str(&format!("&startTime={}&endTime={}", start_ms, end_ms));
        }
        MarketKind::LinearPerps | MarketKind::InversePerps => {
            let start_sec = start_ms / 1000;
            let end_sec = end_ms / 1000;
            url.push_str(&format!("&start={}&end={}", start_sec, end_sec));
        }
    }

    let klines_result: Result<Vec<Kline>, AdapterError> = match market_type {
        MarketKind::Spot => {
            let parsed_response: Vec<KlineSpot> = hub.get_json(&url, 1).await?;
            parsed_response
                .iter()
                .map(|kline| {
                    let volume = qty_norm.normalize_qty(kline.vol, kline.close);
                    Ok(Kline::new(
                        kline.open_ts,
                        kline.open,
                        kline.high,
                        kline.low,
                        kline.close,
                        Volume::TotalOnly(volume),
                        ticker_info.min_ticksize,
                    ))
                })
                .collect()
        }
        MarketKind::LinearPerps | MarketKind::InversePerps => {
            let parsed_response: FuturesApiResponse = hub.get_json(&url, 1).await?;

            if !parsed_response.success || parsed_response.code != 0 {
                return Err(AdapterError::ParseError(format!(
                    "MEXC kline request failed: code {}",
                    parsed_response.code
                )));
            }

            let data = &parsed_response.data;
            let times = data["time"]
                .as_array()
                .ok_or_else(|| AdapterError::ParseError("Time array not found".to_string()))?;
            let opens = data["open"]
                .as_array()
                .ok_or_else(|| AdapterError::ParseError("Open array not found".to_string()))?;
            let highs = data["high"]
                .as_array()
                .ok_or_else(|| AdapterError::ParseError("High array not found".to_string()))?;
            let lows = data["low"]
                .as_array()
                .ok_or_else(|| AdapterError::ParseError("Low array not found".to_string()))?;
            let closes = data["close"]
                .as_array()
                .ok_or_else(|| AdapterError::ParseError("Close array not found".to_string()))?;
            let amounts = data["amount"]
                .as_array()
                .ok_or_else(|| AdapterError::ParseError("Amount array not found".to_string()))?;
            let volumes = data["vol"]
                .as_array()
                .ok_or_else(|| AdapterError::ParseError("Vol array not found".to_string()))?;

            if [opens, highs, lows, closes, amounts, volumes]
                .iter()
                .any(|values| values.len() != times.len())
            {
                return Err(AdapterError::ParseError(
                    "MEXC kline arrays have mismatched lengths".to_string(),
                ));
            }

            (0..times.len())
                .map(|i| {
                    let timestamp = times[i].as_u64().ok_or_else(|| {
                        AdapterError::ParseError("Time value not found".to_string())
                    })? * 1000;

                    let open = opens[i].as_f64().ok_or_else(|| {
                        AdapterError::ParseError("Open value not found".to_string())
                    })?;
                    let high = highs[i].as_f64().ok_or_else(|| {
                        AdapterError::ParseError("High value not found".to_string())
                    })?;
                    let low = lows[i].as_f64().ok_or_else(|| {
                        AdapterError::ParseError("Low value not found".to_string())
                    })?;
                    let close = closes[i].as_f64().ok_or_else(|| {
                        AdapterError::ParseError("Close value not found".to_string())
                    })?;
                    let _amount = amounts[i].as_f64().ok_or_else(|| {
                        AdapterError::ParseError("Amount value not found".to_string())
                    })?;
                    let volume = volumes[i].as_f64().ok_or_else(|| {
                        AdapterError::ParseError("Vol value not found".to_string())
                    })?;

                    let normalized_vol = qty_norm.normalize_qty(volume, close);

                    Ok(Kline::new(
                        timestamp,
                        open,
                        high,
                        low,
                        close,
                        Volume::TotalOnly(normalized_vol),
                        ticker_info.min_ticksize,
                    ))
                })
                .collect()
        }
    };

    Ok(KlinePage::new(klines_result?, from, page_to))
}
