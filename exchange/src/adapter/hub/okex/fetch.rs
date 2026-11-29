use crate::{
    Kline, OpenInterest, Price, Qty, Ticker, TickerInfo, TickerStats, Timeframe, UnixMs,
    serde_util,
    unit::qty::{QtyNormalization, SizeUnit, volume_size_unit},
};

use super::{
    HttpHub, MarketKind, OkexLimiter, REST_API_BASE, exchange_from_market_type,
    raw_qty_unit_from_market_type, timeframe_to_okx_bar,
};
use crate::adapter::Venue;
use crate::adapter::http::{gather_items, ok_scopes};
use crate::adapter::hub::AdapterError;
use crate::adapter::{KlinePage, kline_page_end};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct DataEnvelope<T> {
    data: Vec<T>,
}

#[derive(Deserialize)]
struct KlineResponse {
    code: String,
    #[serde(default)]
    msg: Option<String>,
    #[serde(default)]
    data: Option<Vec<Vec<Value>>>,
}

const MAX_KLINE_BARS: u64 = 300;

pub(super) async fn fetch_ticker_metadata(
    hub: &mut HttpHub<OkexLimiter>,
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
        results.push(("swap", fetch_swap_metadata(hub, markets).await));
    }

    Ok(ok_scopes(Venue::Okex, "ticker_metadata", results)?
        .into_iter()
        .flatten()
        .collect())
}

async fn fetch_spot_metadata(
    hub: &mut HttpHub<OkexLimiter>,
) -> Result<super::super::TickerMetadataMap, AdapterError> {
    let url = format!("{REST_API_BASE}/public/instruments?instType=SPOT");
    let list = hub.get_json::<DataEnvelope<Value>>(&url, 1).await?.data;
    let exchange = crate::Exchange::OkexSpot;

    gather_items(
        Venue::Okex,
        "ticker_metadata (spot)",
        list,
        |item| -> Result<_, String> {
            let symbol = item["instId"].as_str().ok_or("Missing instId")?;

            if item["state"].as_str().unwrap_or("") != "live" {
                return Ok(None);
            }
            if item["quoteCcy"].as_str() != Some("USDT")
                && item["quoteCcy"].as_str() != Some("USDC")
            {
                return Ok(None);
            }
            if !exchange.is_symbol_supported(symbol, true) {
                return Ok(None);
            }

            let min_ticksize = serde_util::value_as_f32(&item["tickSz"])
                .ok_or_else(|| format!("Tick size not found for {symbol}"))?;
            let min_qty = serde_util::value_as_f32(&item["lotSz"])
                .ok_or_else(|| format!("Lot size not found for {symbol}"))?;

            let ticker = Ticker::new(symbol, exchange);
            Ok(Some((
                ticker,
                Some(TickerInfo::new(ticker, min_ticksize, min_qty, None)),
            )))
        },
    )
}

async fn fetch_swap_metadata(
    hub: &mut HttpHub<OkexLimiter>,
    markets: &[MarketKind],
) -> Result<super::super::TickerMetadataMap, AdapterError> {
    let url = format!("{REST_API_BASE}/public/instruments?instType=SWAP");
    let list = hub.get_json::<DataEnvelope<Value>>(&url, 1).await?.data;

    gather_items(
        Venue::Okex,
        "ticker_metadata (swap)",
        list,
        |item| -> Result<_, String> {
            let symbol = item["instId"].as_str().ok_or("Missing instId")?;

            if item["state"].as_str().unwrap_or("") != "live" {
                return Ok(None);
            }

            let market_kind = match item["ctType"].as_str() {
                Some("linear") => {
                    if item["settleCcy"].as_str() != Some("USDT") {
                        return Ok(None);
                    }
                    MarketKind::LinearPerps
                }
                Some("inverse") => MarketKind::InversePerps,
                _ => return Ok(None),
            };

            if !markets.contains(&market_kind) {
                return Ok(None);
            }

            let exchange = exchange_from_market_type(market_kind);
            if !exchange.is_symbol_supported(symbol, true) {
                return Ok(None);
            }

            let min_ticksize = serde_util::value_as_f32(&item["tickSz"])
                .ok_or_else(|| format!("Tick size not found for {symbol}"))?;
            let min_qty = serde_util::value_as_f32(&item["lotSz"])
                .ok_or_else(|| format!("Lot size not found for {symbol}"))?;
            let contract_size = serde_util::value_as_f32(&item["ctVal"]);

            let ticker = Ticker::new(symbol, exchange);
            Ok(Some((
                ticker,
                Some(TickerInfo::new(
                    ticker,
                    min_ticksize,
                    min_qty,
                    contract_size,
                )),
            )))
        },
    )
}

fn parse_ticker_stats(
    symbol: &str,
    item: &Value,
    scale_volume_by_price: bool,
) -> Result<TickerStats, String> {
    let last_price = serde_util::value_as_f64(&item["last"])
        .ok_or_else(|| format!("Missing last for {symbol}"))?;
    let previous_daily_open = serde_util::value_as_f64(&item["open24h"])
        .ok_or_else(|| format!("Missing open24h for {symbol}"))?;
    let vol24h = serde_util::value_as_f64(&item["volCcy24h"])
        .ok_or_else(|| format!("Missing volCcy24h for {symbol}"))?;

    let daily_price_chg = if previous_daily_open > 0.0 {
        ((last_price - previous_daily_open) / previous_daily_open * 100.0) as f32
    } else {
        0.0
    };
    let volume_in_usd = if scale_volume_by_price {
        vol24h * last_price
    } else {
        vol24h
    };

    Ok(TickerStats {
        mark_price: Price::from_f64(last_price),
        daily_price_chg,
        daily_volume: Qty::from_f64(volume_in_usd),
    })
}

pub(super) async fn fetch_ticker_stats(
    hub: &mut HttpHub<OkexLimiter>,
    markets: &[MarketKind],
) -> Result<super::super::TickerStatsMap, AdapterError> {
    let include_spot = markets.contains(&MarketKind::Spot);
    let include_perps =
        markets.contains(&MarketKind::LinearPerps) || markets.contains(&MarketKind::InversePerps);

    let mut results = Vec::new();
    if include_spot {
        results.push(("spot", fetch_spot_stats(hub).await));
    }
    if include_perps {
        results.push(("swap", fetch_swap_stats(hub, markets).await));
    }

    Ok(ok_scopes(Venue::Okex, "ticker_stats", results)?
        .into_iter()
        .flatten()
        .collect())
}

async fn fetch_spot_stats(
    hub: &mut HttpHub<OkexLimiter>,
) -> Result<super::super::TickerStatsMap, AdapterError> {
    let url = format!("{REST_API_BASE}/market/tickers?instType=SPOT");
    let list = hub.get_json::<DataEnvelope<Value>>(&url, 1).await?.data;
    let exchange = crate::Exchange::OkexSpot;

    gather_items(
        Venue::Okex,
        "ticker_stats (spot)",
        list,
        |item| -> Result<_, String> {
            let symbol = item["instId"].as_str().ok_or("Missing instId")?;

            if !exchange.is_symbol_supported(symbol, false) {
                return Ok(None);
            }

            let stats = parse_ticker_stats(symbol, &item, false)?;
            Ok(Some((Ticker::new(symbol, exchange), stats)))
        },
    )
}

async fn fetch_swap_stats(
    hub: &mut HttpHub<OkexLimiter>,
    markets: &[MarketKind],
) -> Result<super::super::TickerStatsMap, AdapterError> {
    let url = format!("{REST_API_BASE}/market/tickers?instType=SWAP");
    let list = hub.get_json::<DataEnvelope<Value>>(&url, 1).await?.data;

    gather_items(
        Venue::Okex,
        "ticker_stats (swap)",
        list,
        |item| -> Result<_, String> {
            let symbol = item["instId"].as_str().ok_or("Missing instId")?;

            let perps_market = if symbol.ends_with("-USDT-SWAP") {
                MarketKind::LinearPerps
            } else if symbol.ends_with("-USD-SWAP") {
                MarketKind::InversePerps
            } else {
                return Ok(None);
            };

            if !markets.contains(&perps_market) {
                return Ok(None);
            }

            let exchange = exchange_from_market_type(perps_market);
            if !exchange.is_symbol_supported(symbol, false) {
                return Ok(None);
            }

            let stats = parse_ticker_stats(symbol, &item, true)?;
            Ok(Some((Ticker::new(symbol, exchange), stats)))
        },
    )
}

pub(super) async fn fetch_klines(
    hub: &mut HttpHub<OkexLimiter>,
    ticker_info: TickerInfo,
    timeframe: Timeframe,
    from: UnixMs,
    to: UnixMs,
) -> Result<KlinePage, AdapterError> {
    let page_to = kline_page_end(from, to, timeframe, MAX_KLINE_BARS)?;
    let ticker = ticker_info.ticker;

    let (symbol_str, market_type) = ticker.to_full_symbol_and_type();

    let bar = timeframe_to_okx_bar(timeframe).ok_or_else(|| {
        AdapterError::InvalidRequest(format!("Unsupported timeframe: {timeframe}"))
    })?;

    let limit = (page_to.as_u64() - from.as_u64())
        .div_ceil(timeframe.to_milliseconds())
        .clamp(1, MAX_KLINE_BARS);

    let url = format!(
        "{REST_API_BASE}/market/history-candles?instId={}&bar={}&limit={}&before={}&after={}",
        symbol_str,
        bar,
        limit,
        from.as_u64().saturating_sub(1),
        page_to.as_u64()
    );

    let doc: KlineResponse = hub.get_json(&url, 1).await?;

    if doc.code != "0" {
        return Err(AdapterError::ParseError(format!(
            "OKX kline request failed: {} ({})",
            doc.msg.as_deref().unwrap_or(""),
            doc.code
        )));
    }

    let list = doc
        .data
        .as_deref()
        .ok_or_else(|| AdapterError::ParseError("Kline result is not an array".to_string()))?;

    let size_in_quote_ccy = volume_size_unit() == SizeUnit::Quote;
    let qty_norm = QtyNormalization::with_raw_qty_unit(
        size_in_quote_ccy,
        ticker_info,
        raw_qty_unit_from_market_type(market_type),
    );

    let mut klines: Vec<Kline> = Vec::with_capacity(list.len());

    for row in list {
        let time = row.first().and_then(serde_util::value_as_u64);
        let open = row.get(1).and_then(serde_util::value_as_f64);
        let high = row.get(2).and_then(serde_util::value_as_f64);
        let low = row.get(3).and_then(serde_util::value_as_f64);
        let close = row.get(4).and_then(serde_util::value_as_f64);
        let volume = row.get(5).and_then(serde_util::value_as_f64);

        let (ts, open, high, low, close) = match (time, open, high, low, close) {
            (Some(ts), Some(o), Some(h), Some(l), Some(c)) => (ts, o, h, l, c),
            _ => {
                return Err(AdapterError::ParseError(
                    "OKX kline row missing required OHLCV fields".to_string(),
                ));
            }
        };
        let volume_in_display = if let Some(vq) = volume {
            qty_norm.normalize_qty(vq, close)
        } else {
            qty_norm.normalize_qty(0.0, close)
        };

        let kline = Kline::new(
            ts,
            open,
            high,
            low,
            close,
            crate::Volume::TotalOnly(volume_in_display),
            ticker_info.min_ticksize,
        );

        klines.push(kline);
    }

    Ok(KlinePage::new(klines, from, page_to))
}

pub(super) async fn fetch_historical_oi(
    hub: &mut HttpHub<OkexLimiter>,
    ticker_info: TickerInfo,
    range: Option<(UnixMs, UnixMs)>,
    period: Timeframe,
) -> Result<Vec<OpenInterest>, AdapterError> {
    let (ticker_str, _market) = ticker_info.ticker.to_full_symbol_and_type();

    let bar = timeframe_to_okx_bar(period)
        .ok_or_else(|| AdapterError::InvalidRequest(format!("Unsupported timeframe: {period}")))?;

    let mut url = format!(
        "{REST_API_BASE}/rubik/stat/contracts/open-interest-history?instId={ticker_str}&period={bar}"
    );

    if let Some((start, end)) = range {
        url.push_str(&format!("&begin={}&end={}", start.as_u64(), end.as_u64()));
    }

    let list = hub
        .get_json::<DataEnvelope<Vec<Value>>>(&url, 1)
        .await?
        .data;

    let open_interest: Vec<OpenInterest> = list
        .iter()
        .map(|row| {
            let ts = row
                .first()
                .and_then(serde_util::value_as_u64)
                .ok_or_else(|| {
                    AdapterError::ParseError("OKX OI row missing or invalid timestamp".to_string())
                })?;
            let oi_ccy = row
                .get(2)
                .and_then(serde_util::value_as_f64)
                .ok_or_else(|| {
                    AdapterError::ParseError(
                        "OKX OI row missing or invalid open interest".to_string(),
                    )
                })?;
            Ok(OpenInterest {
                time: ts.into(),
                value: oi_ccy,
            })
        })
        .collect::<Result<Vec<_>, AdapterError>>()?;

    Ok(open_interest)
}
