use crate::{
    Kline, OpenInterest, Price, Qty, Ticker, TickerInfo, TickerStats, Timeframe, UnixMs,
    adapter::hub::TickerMetadataMap,
    serde_util,
    unit::qty::{QtyNormalization, SizeUnit, volume_size_unit},
};

use super::{
    BybitLimiter, FETCH_DOMAIN, HttpHub, MarketKind, exchange_from_market_type,
    raw_qty_unit_from_market_type,
};
use crate::adapter::Venue;
use crate::adapter::http::gather_items;
use crate::adapter::hub::AdapterError;
use crate::adapter::{KlinePage, kline_page_end};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct ListEnvelope<T> {
    result: ListResult<T>,
}

#[derive(Deserialize, Debug)]
struct ListResult<T> {
    list: Vec<T>,
    #[serde(rename = "nextPageCursor", default)]
    next_page_cursor: Option<String>,
}

const MAX_INSTRUMENT_PAGES: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeOpenInterest {
    #[serde(
        rename = "openInterest",
        deserialize_with = "serde_util::de_string_to_number"
    )]
    pub value: f64,
    #[serde(deserialize_with = "serde_util::de_string_to_number")]
    pub timestamp: u64,
}

#[derive(Deserialize, Debug)]
struct ApiResponse {
    #[serde(rename = "retCode")]
    ret_code: u32,
    #[serde(rename = "retMsg")]
    ret_msg: String,
    result: ListResult<Vec<Value>>,
}

fn parse_kline_field<T: std::str::FromStr>(field: Option<&str>) -> Result<T, AdapterError> {
    field
        .ok_or_else(|| AdapterError::ParseError("Failed to parse kline".to_string()))
        .and_then(|s| {
            s.parse::<T>()
                .map_err(|_| AdapterError::ParseError("Failed to parse kline".to_string()))
        })
}

pub(super) async fn fetch_ticker_metadata(
    hub: &mut HttpHub<BybitLimiter>,
    market_type: MarketKind,
) -> Result<TickerMetadataMap, AdapterError> {
    let exchange = exchange_from_market_type(market_type);

    let market = match market_type {
        MarketKind::Spot => "spot",
        MarketKind::LinearPerps => "linear",
        MarketKind::InversePerps => "inverse",
    };

    let mut items = Vec::new();
    let mut cursor = String::new();
    for _ in 0..MAX_INSTRUMENT_PAGES {
        let url = if cursor.is_empty() {
            format!("{FETCH_DOMAIN}/v5/market/instruments-info?category={market}&limit=1000")
        } else {
            format!(
                "{FETCH_DOMAIN}/v5/market/instruments-info?category={market}&limit=1000&cursor={cursor}"
            )
        };
        let page: ListEnvelope<Value> = hub.get_json(&url, 1).await?;
        items.extend(page.result.list);

        let Some(next) = page.result.next_page_cursor.filter(|s| !s.is_empty()) else {
            break;
        };
        if next == cursor {
            break;
        }
        cursor = next;
    }

    gather_items(
        Venue::Bybit,
        "ticker_metadata",
        &items,
        |item| -> Result<_, String> {
            let symbol = item["symbol"].as_str().ok_or("Symbol not found")?;

            if !exchange.is_symbol_supported(symbol, true) {
                return Ok(None);
            }
            if let Some(status) = item["status"].as_str()
                && status != "Trading"
            {
                return Ok(None);
            }
            if let Some(contract_type) = item["contractType"].as_str()
                && contract_type != "LinearPerpetual"
                && contract_type != "InversePerpetual"
            {
                return Ok(None);
            }
            if let Some(quote_asset) = item["quoteCoin"].as_str()
                && quote_asset != "USDT"
                && quote_asset != "USDC"
                && quote_asset != "USD"
            {
                return Ok(None);
            }

            let lot_size_filter = item["lotSizeFilter"]
                .as_object()
                .ok_or_else(|| format!("Lot size filter not found for {symbol}"))?;
            let min_qty = serde_util::value_as_f32(&lot_size_filter["minOrderQty"])
                .ok_or_else(|| format!("Min order qty not found for {symbol}"))?;

            let price_filter = item["priceFilter"]
                .as_object()
                .ok_or_else(|| format!("Price filter not found for {symbol}"))?;
            let min_ticksize = serde_util::value_as_f32(&price_filter["tickSize"])
                .ok_or_else(|| format!("Tick size not found for {symbol}"))?;

            let ticker = Ticker::new(symbol, exchange);
            Ok(Some((
                ticker,
                Some(TickerInfo::new(ticker, min_ticksize, min_qty, None)),
            )))
        },
    )
}

pub(super) async fn fetch_ticker_stats(
    hub: &mut HttpHub<BybitLimiter>,
    market_type: MarketKind,
) -> Result<super::super::TickerStatsMap, AdapterError> {
    let exchange = exchange_from_market_type(market_type);

    let market = match market_type {
        MarketKind::Spot => "spot",
        MarketKind::LinearPerps => "linear",
        MarketKind::InversePerps => "inverse",
    };

    let url = format!("{FETCH_DOMAIN}/v5/market/tickers?category={market}");
    let parsed_response: ListEnvelope<Value> = hub.get_json(&url, 1).await?;

    gather_items(
        Venue::Bybit,
        "ticker_stats",
        &parsed_response.result.list,
        |item| -> Result<_, String> {
            let symbol = item["symbol"].as_str().ok_or("Symbol not found")?;

            if !exchange.is_symbol_supported(symbol, false) {
                return Ok(None);
            }

            let mark_price = serde_util::value_as_f64(&item["lastPrice"])
                .ok_or_else(|| format!("Mark price not found for {symbol}"))?;
            let daily_price_chg = serde_util::value_as_f32(&item["price24hPcnt"])
                .ok_or_else(|| format!("Daily price change not found for {symbol}"))?;
            let daily_volume = serde_util::value_as_f64(&item["volume24h"])
                .ok_or_else(|| format!("Daily volume not found for {symbol}"))?;

            let volume_in_usd = if market_type == MarketKind::InversePerps {
                daily_volume
            } else {
                daily_volume * mark_price
            };

            Ok(Some((
                Ticker::new(symbol, exchange),
                TickerStats {
                    mark_price: Price::from_f64(mark_price),
                    daily_price_chg: daily_price_chg * 100.0,
                    daily_volume: Qty::from_f64(volume_in_usd),
                },
            )))
        },
    )
}

pub(super) async fn fetch_klines(
    hub: &mut HttpHub<BybitLimiter>,
    ticker_info: TickerInfo,
    timeframe: Timeframe,
    from: UnixMs,
    to: UnixMs,
) -> Result<KlinePage, AdapterError> {
    let max_bars = ticker_info.exchange().max_kline_fetch_bars();
    let page_to = kline_page_end(from, to, timeframe, max_bars)?;
    let ticker = ticker_info.ticker;

    let (symbol_str, market_type) = &ticker.to_full_symbol_and_type();
    let timeframe_str = {
        if Timeframe::D1 == timeframe {
            "D".to_string()
        } else {
            timeframe.to_minutes().to_string()
        }
    };

    let market = match market_type {
        MarketKind::Spot => "spot",
        MarketKind::LinearPerps => "linear",
        MarketKind::InversePerps => "inverse",
    };

    let mut url = format!(
        "{FETCH_DOMAIN}/v5/market/kline?category={}&symbol={}&interval={}",
        market,
        symbol_str.to_uppercase(),
        timeframe_str
    );

    let start = from.as_u64();
    let end = page_to.saturating_sub(1).as_u64();
    let interval_ms = timeframe.to_milliseconds();
    let num_intervals = ((end - start) / interval_ms + 1).min(max_bars);

    url.push_str(&format!("&start={start}&end={end}&limit={num_intervals}"));

    let response: ApiResponse = hub.get_json(&url, 1).await?;

    if response.ret_code != 0 {
        return Err(AdapterError::ParseError(format!(
            "Bybit kline request failed: {} ({})",
            response.ret_msg, response.ret_code
        )));
    }

    let size_in_quote_ccy = volume_size_unit() == SizeUnit::Quote;
    let qty_norm = QtyNormalization::with_raw_qty_unit(
        size_in_quote_ccy,
        ticker_info,
        raw_qty_unit_from_market_type(*market_type),
    );

    let klines: Vec<Kline> = response
        .result
        .list
        .iter()
        .map(|kline| {
            if kline.len() < 6 {
                return Err(AdapterError::ParseError(
                    "Bybit kline row has fewer than six fields".to_string(),
                ));
            }

            let time = parse_kline_field::<u64>(kline[0].as_str())?;

            let open = parse_kline_field::<f64>(kline[1].as_str())?;
            let high = parse_kline_field::<f64>(kline[2].as_str())?;
            let low = parse_kline_field::<f64>(kline[3].as_str())?;
            let close = parse_kline_field::<f64>(kline[4].as_str())?;

            let volume = parse_kline_field::<f64>(kline[5].as_str())?;
            let volume = qty_norm.normalize_qty(volume, close);

            let kline = Kline::new(
                time,
                open,
                high,
                low,
                close,
                crate::Volume::TotalOnly(volume),
                ticker_info.min_ticksize,
            );

            Ok(kline)
        })
        .collect::<Result<Vec<Kline>, AdapterError>>()?;

    Ok(KlinePage::new(klines, from, page_to))
}

pub(super) async fn fetch_historical_oi(
    hub: &mut HttpHub<BybitLimiter>,
    ticker_info: TickerInfo,
    range: Option<(UnixMs, UnixMs)>,
    period: Timeframe,
) -> Result<Vec<OpenInterest>, AdapterError> {
    let (symbol_str, market_type) = ticker_info.ticker.to_full_symbol_and_type();
    let ticker_str = symbol_str.to_uppercase();
    let category = match market_type {
        MarketKind::LinearPerps => "linear",
        MarketKind::InversePerps => "inverse",
        MarketKind::Spot => {
            return Err(AdapterError::InvalidRequest(format!(
                "Unsupported market type for open interest: {market_type:?}"
            )));
        }
    };

    let period_str = match period {
        Timeframe::M5 => "5min",
        Timeframe::M15 => "15min",
        Timeframe::M30 => "30min",
        Timeframe::H1 => "1h",
        Timeframe::H4 => "4h",
        Timeframe::D1 => "1d",
        _ => {
            return Err(AdapterError::InvalidRequest(format!(
                "Unsupported timeframe for open interest: {period}"
            )));
        }
    };

    let mut url = format!(
        "{FETCH_DOMAIN}/v5/market/open-interest?category={category}&symbol={ticker_str}&intervalTime={period_str}",
    );

    if let Some((start, end)) = range {
        let start = start.as_u64();
        let end = end.as_u64();
        let interval_ms = period.to_milliseconds();
        let num_intervals = ((end - start) / interval_ms).min(200);

        url.push_str(&format!(
            "&startTime={start}&endTime={end}&limit={num_intervals}"
        ));
    } else {
        url.push_str("&limit=200");
    }

    let response: ListEnvelope<DeOpenInterest> = hub.get_json(&url, 1).await?;

    let open_interest: Vec<OpenInterest> = response
        .result
        .list
        .into_iter()
        .map(|x| OpenInterest {
            time: x.timestamp.into(),
            value: x.value,
        })
        .collect();

    if open_interest.is_empty() {
        log::warn!(
            "No open interest data found for {}, from url: {}",
            ticker_str,
            url
        );
    }

    Ok(open_interest)
}
