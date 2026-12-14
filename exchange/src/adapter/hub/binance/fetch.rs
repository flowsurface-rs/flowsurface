use crate::{
    Kline, OpenInterest, Price, Qty, Ticker, TickerInfo, TickerStats, Timeframe, Trade, UnixMs,
    Volume,
    depth::{DeOrder, DepthPayload},
    serde_util,
    serde_util::de_string_to_number,
    unit::qty::{QtyNormalization, SizeUnit, volume_size_unit},
};

use super::{
    BinanceLimiter, HttpHub, INVERSE_PERP_DOMAIN, LINEAR_PERP_DOMAIN, MarketKind, SPOT_DOMAIN,
    THIRTY_DAYS_MS, exchange_from_market_type, raw_qty_unit_from_market_type,
};
use crate::adapter::Venue;
use crate::adapter::http::gather_items;
use crate::adapter::hub::AdapterError;
use crate::adapter::{KlinePage, TradePage, kline_page_end};
use csv::ReaderBuilder;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    io::BufReader,
    path::PathBuf,
    time::{Duration, Instant, UNIX_EPOCH},
};

#[derive(Deserialize, Debug, Clone)]
struct FetchedKline(
    u64,
    #[serde(deserialize_with = "de_string_to_number")] f64,
    #[serde(deserialize_with = "de_string_to_number")] f64,
    #[serde(deserialize_with = "de_string_to_number")] f64,
    #[serde(deserialize_with = "de_string_to_number")] f64,
    #[serde(deserialize_with = "de_string_to_number")] f64,
    u64,
    String,
    u32,
    #[serde(deserialize_with = "de_string_to_number")] f64,
    String,
    String,
);

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeOpenInterest {
    #[serde(rename = "timestamp")]
    pub time: u64,
    #[serde(rename = "sumOpenInterest", deserialize_with = "de_string_to_number")]
    pub sum: f64,
}

#[derive(Deserialize, Debug)]
struct DeTrade {
    #[serde(rename = "T")]
    time: u64,
    #[serde(rename = "p", deserialize_with = "de_string_to_number")]
    price: f64,
    #[serde(rename = "q", deserialize_with = "de_string_to_number")]
    qty: f64,
    #[serde(rename = "m")]
    is_sell: bool,
}

#[derive(Deserialize, Clone)]
struct FetchedPerpDepth {
    #[serde(rename = "lastUpdateId")]
    update_id: u64,
    #[serde(rename = "T")]
    time: u64,
    #[serde(rename = "bids")]
    bids: Vec<DeOrder>,
    #[serde(rename = "asks")]
    asks: Vec<DeOrder>,
}

#[derive(Deserialize, Clone)]
struct FetchedSpotDepth {
    #[serde(rename = "lastUpdateId")]
    update_id: u64,
    #[serde(rename = "bids")]
    bids: Vec<DeOrder>,
    #[serde(rename = "asks")]
    asks: Vec<DeOrder>,
}

pub(super) async fn fetch_depth_snapshot(
    hub: &mut HttpHub<BinanceLimiter>,
    ticker: Ticker,
) -> Result<DepthPayload, AdapterError> {
    let (symbol_str, market_type) = ticker.to_full_symbol_and_type();

    let base_url = match market_type {
        MarketKind::Spot => format!("{SPOT_DOMAIN}/api/v3/depth"),
        MarketKind::LinearPerps => format!("{LINEAR_PERP_DOMAIN}/fapi/v1/depth"),
        MarketKind::InversePerps => format!("{INVERSE_PERP_DOMAIN}/dapi/v1/depth"),
    };

    let depth_limit = match market_type {
        MarketKind::Spot => 5000,
        MarketKind::LinearPerps | MarketKind::InversePerps => 1000,
    };

    let url = format!(
        "{}?symbol={}&limit={}",
        base_url,
        symbol_str.to_uppercase(),
        depth_limit
    );

    let weight = match market_type {
        MarketKind::Spot => match depth_limit {
            ..=100_i32 => 5,
            101_i32..=500_i32 => 25,
            501_i32..=1000_i32 => 50,
            1001_i32..=5000_i32 => 250,
            _ => {
                return Err(AdapterError::InvalidRequest(format!(
                    "Unsupported depth limit for spot market: {depth_limit}"
                )));
            }
        },
        MarketKind::LinearPerps | MarketKind::InversePerps => match depth_limit {
            ..100 => 2,
            100 => 5,
            500 => 10,
            1000 => 20,
            _ => {
                return Err(AdapterError::InvalidRequest(format!(
                    "Unsupported depth limit for perps market: {depth_limit}"
                )));
            }
        },
    };

    match market_type {
        MarketKind::Spot => {
            let fetched_depth: FetchedSpotDepth = hub.get_json(&url, weight).await?;

            Ok(DepthPayload {
                last_update_id: fetched_depth.update_id,
                time: (chrono::Utc::now().timestamp_millis() as u64).into(),
                bids: fetched_depth
                    .bids
                    .iter()
                    .map(|x| DeOrder {
                        price: x.price,
                        qty: x.qty,
                    })
                    .collect(),
                asks: fetched_depth
                    .asks
                    .iter()
                    .map(|x| DeOrder {
                        price: x.price,
                        qty: x.qty,
                    })
                    .collect(),
            })
        }
        MarketKind::LinearPerps | MarketKind::InversePerps => {
            let fetched_depth: FetchedPerpDepth = hub.get_json(&url, weight).await?;

            Ok(DepthPayload {
                last_update_id: fetched_depth.update_id,
                time: fetched_depth.time.into(),
                bids: fetched_depth
                    .bids
                    .iter()
                    .map(|x| DeOrder {
                        price: x.price,
                        qty: x.qty,
                    })
                    .collect(),
                asks: fetched_depth
                    .asks
                    .iter()
                    .map(|x| DeOrder {
                        price: x.price,
                        qty: x.qty,
                    })
                    .collect(),
            })
        }
    }
}

pub(super) async fn fetch_ticker_metadata(
    hub: &mut HttpHub<BinanceLimiter>,
    market: MarketKind,
) -> Result<super::super::TickerMetadataMap, AdapterError> {
    let (url, weight) = match market {
        MarketKind::Spot => (format!("{SPOT_DOMAIN}/api/v3/exchangeInfo"), 20),
        MarketKind::LinearPerps => (format!("{LINEAR_PERP_DOMAIN}/fapi/v1/exchangeInfo"), 1),
        MarketKind::InversePerps => (format!("{INVERSE_PERP_DOMAIN}/dapi/v1/exchangeInfo"), 1),
    };

    let response: Value = hub.get_json(&url, weight).await?;
    let symbols = response["symbols"]
        .as_array()
        .ok_or_else(|| AdapterError::ParseError("Missing symbols array".to_string()))?;

    let exchange = exchange_from_market_type(market);

    gather_items(
        Venue::Binance,
        "ticker_metadata",
        symbols,
        |item| -> Result<_, String> {
            let symbol_str = item["symbol"].as_str().ok_or("Missing symbol")?;

            if !exchange.is_symbol_supported(symbol_str, true) {
                return Ok(None);
            }
            if let Some(contract_type) = item["contractType"].as_str()
                && contract_type != "PERPETUAL"
                && contract_type != "TRADIFI_PERPETUAL"
            {
                return Ok(None);
            }
            if let Some(quote_asset) = item["quoteAsset"].as_str()
                && quote_asset != "USDT"
                && quote_asset != "USDC"
                && quote_asset != "USD"
            {
                return Ok(None);
            }
            if let Some(status) = item["status"]
                .as_str()
                .or_else(|| item["contractStatus"].as_str())
                && status != "TRADING"
            {
                return Ok(None);
            }

            let filters = item["filters"]
                .as_array()
                .ok_or_else(|| format!("Missing filters array for {symbol_str}"))?;

            let min_qty = filters
                .iter()
                .find(|x| x["filterType"].as_str().unwrap_or_default() == "LOT_SIZE")
                .and_then(|x| serde_util::value_as_f32(&x["minQty"]))
                .ok_or_else(|| {
                    format!("Missing or invalid minQty in LOT_SIZE filter for {symbol_str}")
                })?;

            let contract_size = serde_util::value_as_f32(&item["contractSize"]);
            let ticker = Ticker::new(symbol_str, exchange);

            let info = filters
                .iter()
                .find(|x| x["filterType"].as_str().unwrap_or_default() == "PRICE_FILTER")
                .map(|price_filter| {
                    let min_ticksize = serde_util::value_as_f32(&price_filter["tickSize"])
                        .ok_or_else(|| format!("tickSize not found for {symbol_str}"))?;
                    Ok::<_, String>(TickerInfo::new(
                        ticker,
                        min_ticksize,
                        min_qty,
                        contract_size,
                    ))
                })
                .transpose()?;

            Ok(Some((ticker, info)))
        },
    )
}

pub(super) async fn fetch_ticker_stats(
    hub: &mut HttpHub<BinanceLimiter>,
    market: MarketKind,
    contract_sizes: Option<&HashMap<Ticker, crate::unit::ContractSize>>,
) -> Result<super::super::TickerStatsMap, AdapterError> {
    let (url, weight) = match market {
        MarketKind::Spot => (format!("{SPOT_DOMAIN}/api/v3/ticker/24hr"), 80),
        MarketKind::LinearPerps => (format!("{LINEAR_PERP_DOMAIN}/fapi/v1/ticker/24hr"), 40),
        MarketKind::InversePerps => (format!("{INVERSE_PERP_DOMAIN}/dapi/v1/ticker/24hr"), 40),
    };

    let parsed_response: Vec<Value> = hub.get_json(&url, weight).await?;
    let exchange = exchange_from_market_type(market);

    gather_items(
        Venue::Binance,
        "ticker_stats",
        parsed_response,
        |item| -> Result<_, String> {
            let symbol = item["symbol"].as_str().ok_or("Symbol not found")?;

            if !exchange.is_symbol_supported(symbol, false) {
                return Ok(None);
            }

            let ticker = Ticker::new(symbol, exchange);
            let last_price = serde_util::value_as_f64(&item["lastPrice"])
                .ok_or_else(|| format!("Last price not found for {symbol}"))?;
            let price_change_pt = serde_util::value_as_f32(&item["priceChangePercent"])
                .ok_or_else(|| format!("Price change percent not found for {symbol}"))?;
            let volume = match market {
                MarketKind::Spot | MarketKind::LinearPerps => {
                    serde_util::value_as_f64(&item["quoteVolume"])
                        .or_else(|| serde_util::value_as_f64(&item["volume"]))
                }
                _ => serde_util::value_as_f64(&item["volume"]),
            }
            .ok_or_else(|| format!("Volume not found for {symbol}"))?;

            let daily_volume = match market {
                MarketKind::Spot | MarketKind::LinearPerps => Qty::from_f64(volume),
                MarketKind::InversePerps => {
                    let Some(size) = contract_sizes.and_then(|sizes| sizes.get(&ticker)).copied()
                    else {
                        log::debug!("Missing contract size for {ticker}, skipping ticker in stats");
                        return Ok(None);
                    };
                    Qty::from_f64(volume * size.as_f64())
                }
            };

            Ok(Some((
                ticker,
                TickerStats {
                    mark_price: Price::from_f64(last_price),
                    daily_price_chg: price_change_pt,
                    daily_volume,
                },
            )))
        },
    )
}

pub(super) async fn fetch_klines(
    hub: &mut HttpHub<BinanceLimiter>,
    ticker_info: TickerInfo,
    timeframe: Timeframe,
    from: UnixMs,
    to: UnixMs,
) -> Result<KlinePage, AdapterError> {
    let max_bars = ticker_info.exchange().max_kline_fetch_bars();
    let page_to = kline_page_end(from, to, timeframe, max_bars)?;
    let ticker = ticker_info.ticker;

    let (symbol_str, market_type) = ticker.to_full_symbol_and_type();
    let timeframe_str = timeframe.to_string();

    let base_url = match market_type {
        MarketKind::Spot => format!("{SPOT_DOMAIN}/api/v3/klines"),
        MarketKind::LinearPerps => format!("{LINEAR_PERP_DOMAIN}/fapi/v1/klines"),
        MarketKind::InversePerps => format!("{INVERSE_PERP_DOMAIN}/dapi/v1/klines"),
    };

    let mut url = format!("{base_url}?symbol={symbol_str}&interval={timeframe_str}");

    let start = from.as_u64();
    let end = page_to.saturating_sub(1).as_u64();
    let interval_ms = timeframe.to_milliseconds();
    let num_intervals = ((end - start) / interval_ms + 1).min(max_bars);

    let limit_param = if num_intervals < 3 {
        let new_start = start.saturating_sub(interval_ms * 5);
        let new_end = end.saturating_add(interval_ms * 5);
        let num_intervals = ((new_end - new_start) / interval_ms + 1).min(max_bars);

        url.push_str(&format!(
            "&startTime={new_start}&endTime={new_end}&limit={num_intervals}"
        ));
        num_intervals
    } else {
        url.push_str(&format!(
            "&startTime={start}&endTime={end}&limit={num_intervals}"
        ));
        num_intervals
    };

    let weight = match market_type {
        MarketKind::Spot => 2,
        MarketKind::LinearPerps | MarketKind::InversePerps => match limit_param {
            1..=100 => 1,
            101..=500 => 2,
            501..=1000 => 5,
            1001..=1500 => 10,
            _ => {
                return Err(AdapterError::InvalidRequest(format!(
                    "Unsupported kline limit parameter for perps market: {limit_param}"
                )));
            }
        },
    };

    let fetched_klines: Vec<FetchedKline> = hub.get_json(&url, weight).await?;

    let size_in_quote_ccy = volume_size_unit() == SizeUnit::Quote;
    let qty_norm = QtyNormalization::with_raw_qty_unit(
        size_in_quote_ccy,
        ticker_info,
        raw_qty_unit_from_market_type(market_type),
    );
    let min_ticksize = ticker_info.min_ticksize;

    let klines: Vec<_> = fetched_klines
        .into_iter()
        .map(|k| {
            let FetchedKline(
                time,
                open,
                high,
                low,
                close,
                volume,
                _close_time,
                _quote_asset_volume,
                _number_of_trades,
                taker_buy_base_asset_volume,
                _taker_buy_quote_asset_volume,
                _ignore,
            ) = k;

            let buy_volume = taker_buy_base_asset_volume;
            let sell_volume = volume - buy_volume;

            let buy_volume = qty_norm.normalize_qty(buy_volume, close);
            let sell_volume = qty_norm.normalize_qty(sell_volume, close);

            Kline::new(
                time,
                open,
                high,
                low,
                close,
                Volume::BuySell(buy_volume, sell_volume),
                min_ticksize,
            )
        })
        .collect();

    Ok(KlinePage::new(klines, from, page_to))
}

pub(super) async fn fetch_historical_oi(
    hub: &mut HttpHub<BinanceLimiter>,
    ticker_info: TickerInfo,
    range: Option<(UnixMs, UnixMs)>,
    period: Timeframe,
) -> Result<Vec<OpenInterest>, AdapterError> {
    let (ticker_str, market) = ticker_info.ticker.to_full_symbol_and_type();
    let period_str = period.to_string();

    let (base_url, pair_str, weight) = match market {
        MarketKind::LinearPerps => (
            format!("{LINEAR_PERP_DOMAIN}/futures/data/openInterestHist"),
            format!("?symbol={ticker_str}"),
            12,
        ),
        MarketKind::InversePerps => {
            let Some((pair, _)) = ticker_str.split_once('_') else {
                let err_msg =
                    format!("Unsupported inverse ticker format for open interest: {ticker_str}");
                return Err(AdapterError::InvalidRequest(err_msg));
            };

            (
                format!("{INVERSE_PERP_DOMAIN}/futures/data/openInterestHist"),
                format!("?pair={pair}&contractType=PERPETUAL"),
                1,
            )
        }
        _ => {
            let err_msg = format!("Unsupported market type for open interest: {market:?}");
            return Err(AdapterError::InvalidRequest(err_msg));
        }
    };

    let mut url = format!("{base_url}{pair_str}&period={period_str}");

    if let Some((start, end)) = range {
        let start = start.as_u64();
        let end = end.as_u64();
        let now_ms = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|err| {
                AdapterError::ParseError(format!("System clock before UNIX_EPOCH: {err}"))
            })?
            .as_millis() as u64;
        let thirty_days_ago = now_ms.saturating_sub(THIRTY_DAYS_MS);

        if end < thirty_days_ago {
            let err_msg = format!(
                "Requested end time {end} is before available data (30 days is the API limit)"
            );
            return Err(AdapterError::InvalidRequest(err_msg));
        }

        let adjusted_start = if start < thirty_days_ago {
            log::warn!(
                "Adjusting start time from {} to {} (30 days limit)",
                start,
                thirty_days_ago
            );
            thirty_days_ago
        } else {
            start
        };

        let interval_ms = period.to_milliseconds();
        let num_intervals = ((end - adjusted_start) / interval_ms).min(500);

        url.push_str(&format!(
            "&startTime={adjusted_start}&endTime={end}&limit={num_intervals}"
        ));
    } else {
        url.push_str("&limit=400");
    }

    let binance_oi: Vec<DeOpenInterest> = hub.get_json(&url, weight).await?;

    let contract_size = ticker_info.contract_size;
    let open_interest = binance_oi
        .iter()
        .map(|x| OpenInterest {
            time: x.time.into(),
            value: contract_size.map_or(x.sum, |size| x.sum * size.as_f64()),
        })
        .collect::<Vec<OpenInterest>>();

    Ok(open_interest)
}

const INTRADAY_TRADE_LIMIT: usize = 1_000;
const HOUR_MS: u64 = 60 * 60 * 1_000;
const DAY_MS: u64 = 24 * HOUR_MS;

async fn fetch_intraday_trades(
    hub: &mut HttpHub<BinanceLimiter>,
    ticker_info: TickerInfo,
    from: UnixMs,
    to: UnixMs,
) -> Result<TradePage, AdapterError> {
    let ticker = ticker_info.ticker;
    let (symbol_str, market_type) = ticker.to_full_symbol_and_type();

    let (base_url, weight) = match market_type {
        MarketKind::Spot => (format!("{SPOT_DOMAIN}/api/v3/aggTrades"), 4),
        MarketKind::LinearPerps => (format!("{LINEAR_PERP_DOMAIN}/fapi/v1/aggTrades"), 20),
        MarketKind::InversePerps => (format!("{INVERSE_PERP_DOMAIN}/dapi/v1/aggTrades"), 20),
    };

    let end = to.min(from.saturating_add(HOUR_MS));
    let url = format!(
        "{base_url}?symbol={symbol_str}&limit={INTRADAY_TRADE_LIMIT}&startTime={}&endTime={}",
        from.as_u64(),
        end.saturating_sub(1).as_u64(),
    );
    let mut de_trades: Vec<DeTrade> = hub.get_json(&url, weight).await?;
    let next_from = confirm_trade_page(&mut de_trades, from, end)?;

    let qty_norm = QtyNormalization::with_raw_qty_unit(
        volume_size_unit() == SizeUnit::Quote,
        ticker_info,
        raw_qty_unit_from_market_type(market_type),
    );

    let trades = de_trades
        .into_iter()
        .map(|de_trade| Trade {
            time: de_trade.time.into(),
            is_sell: de_trade.is_sell,
            price: Price::from_f64(de_trade.price).round_to_min_tick(ticker_info.min_ticksize),
            qty: qty_norm.normalize_qty(de_trade.qty, de_trade.price),
        })
        .collect();

    Ok(TradePage { trades, next_from })
}

fn confirm_trade_page(
    rows: &mut Vec<DeTrade>,
    from: UnixMs,
    end: UnixMs,
) -> Result<UnixMs, AdapterError> {
    if !rows.is_sorted_by_key(|row| row.time)
        || rows
            .iter()
            .any(|row| row.time < from.as_u64() || row.time >= end.as_u64())
    {
        return Err(AdapterError::ParseError(
            "Binance trades must be ordered and within the requested interval".into(),
        ));
    }

    if rows.len() < INTRADAY_TRADE_LIMIT {
        return Ok(end);
    }

    // A capped page can split a millisecond. Fetch that entire group on the next page.
    let boundary = rows.last().unwrap().time;
    if boundary == from.as_u64() {
        return Err(AdapterError::ParseError(
            "Binance trade limit reached within one millisecond".into(),
        ));
    }

    rows.truncate(rows.partition_point(|row| row.time < boundary));
    Ok(boundary.into())
}

async fn get_hist_trades_with_client(
    client: &reqwest::Client,
    ticker_info: TickerInfo,
    date: chrono::NaiveDate,
    base_path: PathBuf,
) -> Result<Vec<Trade>, AdapterError> {
    let ticker = ticker_info.ticker;
    let (symbol, market_type) = ticker.to_full_symbol_and_type();

    let market_subpath = match market_type {
        MarketKind::Spot => format!("data/spot/daily/aggTrades/{symbol}"),
        MarketKind::LinearPerps => format!("data/futures/um/daily/aggTrades/{symbol}"),
        MarketKind::InversePerps => format!("data/futures/cm/daily/aggTrades/{symbol}"),
    };

    let zip_file_name = format!(
        "{}-aggTrades-{}.zip",
        symbol.to_uppercase(),
        date.format("%Y-%m-%d"),
    );

    let base_path = base_path.join(&market_subpath);

    std::fs::create_dir_all(&base_path)
        .map_err(|e| AdapterError::ParseError(format!("Failed to create directories: {e}")))?;

    let zip_path = format!("{market_subpath}/{zip_file_name}");
    let base_zip_path = base_path.join(&zip_file_name);

    if std::fs::metadata(&base_zip_path).is_ok() {
        log::info!("Using cached {}", zip_path);
    } else {
        let url = format!("https://data.binance.vision/{zip_path}");

        log::info!("Downloading from {}", url);

        let body = client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;

        std::fs::write(&base_zip_path, &body).map_err(|e| {
            AdapterError::ParseError(format!("Failed to write zip file: {e}, {base_zip_path:?}"))
        })?;
    }

    let file = std::fs::File::open(&base_zip_path)
        .map_err(|e| AdapterError::ParseError(format!("Failed to open compressed file: {e}")))?;

    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| AdapterError::ParseError(format!("Failed to unzip file: {e}")))?;

    if archive.is_empty() {
        return Err(AdapterError::ParseError(format!(
            "Empty trade archive {zip_path}"
        )));
    }

    let qty_norm = QtyNormalization::with_raw_qty_unit(
        volume_size_unit() == SizeUnit::Quote,
        ticker_info,
        raw_qty_unit_from_market_type(market_type),
    );

    let mut trades = Vec::new();
    for i in 0..archive.len() {
        let csv_file = archive
            .by_index(i)
            .map_err(|e| AdapterError::ParseError(format!("Failed to read csv: {e}")))?;

        let mut csv_reader = ReaderBuilder::new()
            .has_headers(false)
            .from_reader(BufReader::new(csv_file));

        let invalid_row = || AdapterError::ParseError(format!("Invalid trade row in {zip_path}"));
        for (index, record) in csv_reader.records().enumerate() {
            let record = record.map_err(|_| invalid_row())?;
            if index == 0 && matches!(record.get(0), Some("agg_trade_id" | "aggTradeId")) {
                continue;
            }

            let time: u64 = record
                .get(5)
                .and_then(|s| s.parse().ok())
                .ok_or_else(invalid_row)?;
            let time = if market_type == MarketKind::Spot && time >= 1_000_000_000_000_000 {
                time / 1_000
            } else {
                time
            };
            let is_sell = record
                .get(6)
                .and_then(|s| s.parse().ok())
                .ok_or_else(invalid_row)?;
            let price: f64 = record
                .get(1)
                .and_then(|s| s.parse().ok())
                .ok_or_else(invalid_row)?;
            let qty: f64 = record
                .get(2)
                .and_then(|s| s.parse().ok())
                .ok_or_else(invalid_row)?;
            if !price.is_finite() || !qty.is_finite() {
                return Err(invalid_row());
            }

            trades.push(Trade {
                time: time.into(),
                is_sell,
                price: Price::from_f64(price).round_to_min_tick(ticker_info.min_ticksize),
                qty: qty_norm.normalize_qty(qty, price),
            });
        }
    }

    Ok(trades)
}

const MISSING_ARCHIVE_TTL: Duration = Duration::from_secs(10 * 60);

pub(super) async fn fetch_trades(
    hub: &mut HttpHub<BinanceLimiter>,
    ticker_info: TickerInfo,
    from: UnixMs,
    to: UnixMs,
    data_path: Option<PathBuf>,
    missing_archives: &mut HashMap<(TickerInfo, chrono::NaiveDate), Instant>,
) -> Result<TradePage, AdapterError> {
    let today = UnixMs::now().as_u64() / DAY_MS * DAY_MS;
    if from.as_u64() >= today {
        return fetch_intraday_trades(hub, ticker_info, from, to).await;
    }

    let Some(data_path) = data_path else {
        return Err(AdapterError::InvalidRequest(
            "Binance trades fetch requires data_path".to_string(),
        ));
    };
    let day_start = from.as_u64() / DAY_MS * DAY_MS;
    let day_end = UnixMs::new(day_start + DAY_MS);
    let date = i64::try_from(day_start)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .ok_or_else(|| AdapterError::InvalidRequest("Invalid trade archive date".into()))?
        .date_naive();

    let yesterday_fallback = day_end.as_u64() == today;
    if yesterday_fallback && let Some(&cached_at) = missing_archives.get(&(ticker_info, date)) {
        if cached_at.elapsed() < MISSING_ARCHIVE_TTL {
            return fetch_intraday_trades(hub, ticker_info, from, to.min(day_end)).await;
        }
        missing_archives.remove(&(ticker_info, date));
    }

    let mut trades =
        match get_hist_trades_with_client(hub.client(), ticker_info, date, data_path).await {
            Ok(trades) => {
                missing_archives.remove(&(ticker_info, date));
                trades
            }
            // Yesterday's archive may not be published yet after UTC midnight.
            Err(AdapterError::FetchError(_)) if yesterday_fallback => {
                let now = Instant::now();
                missing_archives.retain(|_, recorded| {
                    now.saturating_duration_since(*recorded) < MISSING_ARCHIVE_TTL
                });
                missing_archives.insert((ticker_info, date), now);
                return fetch_intraday_trades(hub, ticker_info, from, to.min(day_end)).await;
            }
            Err(error) => return Err(error),
        };
    if trades
        .iter()
        .any(|trade| trade.time.as_u64() < day_start || trade.time >= day_end)
    {
        return Err(AdapterError::ParseError(
            "Binance archive contains trades outside its UTC day".into(),
        ));
    }

    let next_from = to.min(day_end);
    trades.retain(|trade| from <= trade.time && trade.time < next_from);
    Ok(TradePage { trades, next_from })
}
