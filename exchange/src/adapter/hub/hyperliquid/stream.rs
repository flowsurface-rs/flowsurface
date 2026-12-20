use crate::{
    Event, Kline, Price, PushFrequency, TickMultiplier, Ticker, TickerInfo, Timeframe, Trade,
    Volume,
    adapter::{
        MarketKind, StreamKind, StreamTicksize,
        hub::{HeartbeatPolicy, TradeBuffer, WsAdapter, WsSession, WsTransport},
    },
    depth::{DepthUpdate, LocalDepthCache},
    serde_util::de_string_to_number,
    unit::{
        MinTicksize,
        qty::{QtyNormalization, SizeUnit, volume_size_unit},
    },
};

use super::book::{HyperliquidBook, L2Update, L2WirePayload};
use super::{HyperliquidHandle, WS_DOMAIN, raw_qty_unit_from_market_type};
use crate::adapter::hub::AdapterError;
use fastwebsockets::Frame;
use futures::Stream;
use rustc_hash::FxHashMap;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

const SIG_FIG_LIMIT: i32 = 5;
const ALLOWED_MANTISSA: [i32; 3] = [1, 2, 5];
const HYPERLIQUID_PING_PAYLOAD: &[u8] = br#"{"method":"ping"}"#;
const HYPERLIQUID_HEARTBEAT: HeartbeatPolicy = HeartbeatPolicy::ping_after_idle_text(
    HYPERLIQUID_PING_PAYLOAD,
    Duration::from_secs(30),
    Duration::from_secs(30),
);

#[derive(Clone, Copy, Debug)]
struct DepthFeedConfig {
    pub n_sig_figs: Option<i32>,
    pub mantissa: Option<i32>,
}

impl DepthFeedConfig {
    fn new(n_sig_figs: Option<i32>, mantissa: Option<i32>) -> Self {
        Self {
            n_sig_figs,
            mantissa,
        }
    }

    fn full_precision() -> Self {
        Self {
            n_sig_figs: None,
            mantissa: None,
        }
    }

    fn subscribe_message(self, coin: &str) -> Value {
        let mut msg = json!({
            "method": "subscribe",
            "subscription": {
                "type": "l2",
                "c": coin,
            }
        });

        if let Some(n) = self.n_sig_figs {
            msg["subscription"]["s"] = json!(n);
        }
        if let (Some(m), Some(SIG_FIG_LIMIT)) = (self.mantissa, self.n_sig_figs)
            && m != 1
            && ALLOWED_MANTISSA.contains(&m)
        {
            msg["subscription"]["m"] = json!(m);
        }

        msg
    }
}

fn snap_multiplier_to_125(multiplier: u16) -> (i32, i32) {
    const SQRT2: f32 = std::f32::consts::SQRT_2;
    const SQRT10: f32 = 3.162_277_7;
    const SQRT50: f32 = 7.071_068;

    let m = (multiplier as f32).max(1.0);
    let mut kf = m.log10().floor();
    let rem = m / 10_f32.powf(kf);

    let (mantissa, bump) = if rem < SQRT2 {
        (1, false)
    } else if rem < SQRT10 {
        (2, false)
    } else if rem < SQRT50 {
        (5, false)
    } else {
        (1, true)
    };

    if bump {
        kf += 1.0;
    }

    (kf as i32, mantissa)
}

fn config_from_multiplier(
    price: f64,
    min_ticksize: MinTicksize,
    multiplier: u16,
) -> DepthFeedConfig {
    if price <= 0.0 {
        return DepthFeedConfig::full_precision();
    }
    if multiplier <= 1 {
        return DepthFeedConfig::full_precision();
    }

    // Significant figures the book has at full precision: `SIG_FIG_LIMIT`, or
    // the integer digit count above it, and fewer when the max-decimals rule
    // caps the tick size. The tick comes from the ticker metadata, so it can
    // be finer than the current price allows; never go above the price rule.
    let int_digits = price.log10().floor() as i32 + 1;
    let tick_sig_figs = int_digits - i32::from(min_ticksize.power);
    let full_sig_figs = tick_sig_figs.min(int_digits.max(SIG_FIG_LIMIT));

    let (k, m125) = snap_multiplier_to_125(multiplier);
    let n = (full_sig_figs - k).clamp(2, SIG_FIG_LIMIT);

    let mantissa = if n == SIG_FIG_LIMIT && (m125 == 2 || m125 == 5) {
        Some(m125)
    } else {
        None
    };

    DepthFeedConfig::new(Some(n), mantissa)
}

#[derive(Debug, Deserialize)]
struct HyperliquidTrade {
    coin: String,
    side: String,
    #[serde(deserialize_with = "de_string_to_number")]
    px: f64,
    #[serde(deserialize_with = "de_string_to_number")]
    sz: f64,
    time: u64,
}

#[derive(Debug, Deserialize)]
struct HyperliquidKline {
    #[serde(rename = "t")]
    time: u64,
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
}

enum StreamData {
    Trade(Vec<HyperliquidTrade>),
    Kline(HyperliquidKline),
}

#[derive(Debug, Deserialize)]
struct DepthWsEnvelope {
    channel: String,
    #[serde(default)]
    data: Option<Value>,
}

enum DepthWsMessage {
    Update(L2Update),
    Ignore,
}

fn parse_depth_message(payload: &[u8]) -> Result<DepthWsMessage, String> {
    let envelope: DepthWsEnvelope = serde_json::from_slice(payload)
        .map_err(|e| format!("Failed to parse Hyperliquid depth message: {e}"))?;

    match envelope.channel.as_str() {
        "subscriptionResponse" | "pong" => Ok(DepthWsMessage::Ignore),
        "error" => {
            let reason = match envelope.data {
                Some(Value::String(s)) => s,
                Some(other) => other.to_string(),
                None => "unknown error".to_string(),
            };
            Err(format!("Hyperliquid subscription error: {reason}"))
        }
        "l2" => {
            let data = envelope
                .data
                .ok_or_else(|| "Missing data field in Hyperliquid l2 message".to_string())?;
            let wire: L2WirePayload = serde_json::from_value(data)
                .map_err(|e| format!("Invalid Hyperliquid l2 payload: {e}"))?;
            let update = wire
                .into_update()
                .map_err(|e| format!("Failed to decode Hyperliquid l2 update: {e}"))?;
            Ok(DepthWsMessage::Update(update))
        }
        other => Err(format!("Unexpected Hyperliquid depth channel: {other}")),
    }
}

async fn connect_websocket(
    domain: &str,
    path: &str,
    proxy_cfg: Option<&crate::proxy::Proxy>,
) -> Result<WsTransport, AdapterError> {
    let url = format!("wss://{}{}", domain, path);
    WsTransport::establish(domain, &url, proxy_cfg).await
}

fn parse_websocket_message(payload: &[u8]) -> Result<StreamData, AdapterError> {
    let json: Value =
        serde_json::from_slice(payload).map_err(|e| AdapterError::ParseError(e.to_string()))?;

    let channel = json
        .get("channel")
        .and_then(|c| c.as_str())
        .ok_or_else(|| AdapterError::ParseError("Missing channel".to_string()))?;

    match channel {
        "trades" => {
            let trades: Vec<HyperliquidTrade> = serde_json::from_value(json["data"].clone())
                .map_err(|e| AdapterError::ParseError(e.to_string()))?;
            Ok(StreamData::Trade(trades))
        }
        "candle" => {
            let kline: HyperliquidKline = serde_json::from_value(json["data"].clone())
                .map_err(|e| AdapterError::ParseError(e.to_string()))?;
            Ok(StreamData::Kline(kline))
        }
        _ => Err(AdapterError::ParseError(format!(
            "Unknown channel: {}",
            channel
        ))),
    }
}

struct TradeAdapter {
    symbol_to_ticker: FxHashMap<String, Ticker>,
    buffer: TradeBuffer,
    subscription_coins: Vec<String>,
    proxy_cfg: Option<crate::proxy::Proxy>,
}

impl WsAdapter for TradeAdapter {
    fn heartbeat_policy(&self) -> HeartbeatPolicy {
        HYPERLIQUID_HEARTBEAT
    }

    async fn connect(&mut self) -> Result<WsTransport, String> {
        let mut websocket = connect_websocket(WS_DOMAIN, "/ws", self.proxy_cfg.as_ref())
            .await
            .map_err(|e| format!("Failed to connect to websocket: {e}"))?;

        for symbol_str in &self.subscription_coins {
            let trades_subscribe_msg = json!({
                "method": "subscribe",
                "subscription": {
                    "type": "trades",
                    "coin": symbol_str
                }
            });

            websocket
                .write_frame(Frame::text(fastwebsockets::Payload::Borrowed(
                    trades_subscribe_msg.to_string().as_bytes(),
                )))
                .await
                .map_err(|e| format!("Failed subscribing: {e}"))?;
        }

        Ok(websocket)
    }

    async fn on_connected(&mut self) -> Vec<Event> {
        self.buffer.flush()
    }

    async fn on_text(&mut self, payload: &[u8]) -> Result<Vec<Event>, String> {
        if let Ok(StreamData::Trade(trades)) = parse_websocket_message(payload) {
            for hl_trade in trades {
                if let Some(ticker) = self.symbol_to_ticker.get(&hl_trade.coin)
                    && let Some((ticker_info, qty_norm)) = self.buffer.ticker_info(ticker)
                {
                    let ticker_info = *ticker_info;
                    let qty_norm = *qty_norm;
                    let price =
                        Price::from_f64(hl_trade.px).round_to_min_tick(ticker_info.min_ticksize);
                    self.buffer.push(
                        *ticker,
                        Trade {
                            time: hl_trade.time.into(),
                            is_sell: hl_trade.side == "A",
                            price,
                            qty: qty_norm.normalize_qty(hl_trade.sz, hl_trade.px),
                        },
                    );
                } else {
                    log::error!(
                        "Ticker info not found for Hyperliquid coin: {}",
                        hl_trade.coin
                    );
                }
            }
        }

        Ok(Vec::new())
    }

    async fn on_disconnected(&mut self, _reason: &str) -> Vec<Event> {
        self.buffer.flush()
    }

    async fn on_tick(&mut self) -> Vec<Event> {
        self.buffer.flush()
    }
}

pub fn connect_trade_stream(
    tickers: Vec<TickerInfo>,
    market_type: MarketKind,
    proxy_cfg: Option<crate::proxy::Proxy>,
) -> impl Stream<Item = Event> {
    let stream_scope: Arc<[StreamKind]> = Arc::from(
        tickers
            .iter()
            .map(|ticker_info| StreamKind::Trades {
                ticker_info: *ticker_info,
            })
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );

    let ticker_info_map = tickers
        .iter()
        .map(|ticker_info| {
            (
                ticker_info.ticker,
                (
                    *ticker_info,
                    QtyNormalization::with_raw_qty_unit(
                        volume_size_unit() == SizeUnit::Quote,
                        *ticker_info,
                        raw_qty_unit_from_market_type(market_type),
                    ),
                ),
            )
        })
        .collect();

    let symbol_to_ticker = tickers
        .iter()
        .map(|ticker_info| {
            let (symbol_str, _) = ticker_info.ticker.to_full_symbol_and_type();
            (symbol_str, ticker_info.ticker)
        })
        .collect();

    let subscription_coins = tickers
        .iter()
        .map(|ticker_info| ticker_info.ticker.to_full_symbol_and_type().0)
        .collect();

    let adapter = TradeAdapter {
        symbol_to_ticker,
        buffer: TradeBuffer::new(ticker_info_map),
        subscription_coins,
        proxy_cfg,
    };

    WsSession::new(stream_scope).run(adapter)
}

struct DepthAdapter {
    handle: HyperliquidHandle,
    stream: StreamKind,
    ticker_info: TickerInfo,
    qty_norm: QtyNormalization,
    user_multiplier: u16,
    book: HyperliquidBook,
    local_depth_cache: LocalDepthCache,
    proxy_cfg: Option<crate::proxy::Proxy>,
}

impl DepthAdapter {
    fn reset_state(&mut self) {
        self.book.clear();
        self.local_depth_cache = LocalDepthCache::default();
    }
}

impl WsAdapter for DepthAdapter {
    fn heartbeat_policy(&self) -> HeartbeatPolicy {
        HYPERLIQUID_HEARTBEAT
    }

    async fn connect(&mut self) -> Result<WsTransport, String> {
        let depth_cfg = if self.user_multiplier <= 1 {
            DepthFeedConfig::full_precision()
        } else {
            let snapshot = self
                .handle
                .fetch_depth_snapshot(self.ticker_info.ticker)
                .await
                .map_err(|e| format!("Failed to fetch depth snapshot: {e}"))?;

            let Some(best_bid_price) = snapshot.bids.first().map(|o| o.price) else {
                return Err("Depth snapshot missing bids".to_string());
            };

            config_from_multiplier(
                best_bid_price,
                self.ticker_info.min_ticksize,
                self.user_multiplier,
            )
        };

        let mut websocket = connect_websocket(WS_DOMAIN, "/ws", self.proxy_cfg.as_ref())
            .await
            .map_err(|e| format!("Failed to connect to websocket: {e}"))?;

        let depth_subscription = depth_cfg.subscribe_message(self.book.coin());

        websocket
            .write_frame(Frame::text(fastwebsockets::Payload::Borrowed(
                depth_subscription.to_string().as_bytes(),
            )))
            .await
            .map_err(|e| format!("Failed subscribing: {e}"))?;

        Ok(websocket)
    }

    async fn on_connected(&mut self) -> Vec<Event> {
        self.reset_state();
        Vec::new()
    }

    async fn on_text(&mut self, payload: &[u8]) -> Result<Vec<Event>, String> {
        let update = match parse_depth_message(payload)? {
            DepthWsMessage::Update(update) => update,
            DepthWsMessage::Ignore => return Ok(Vec::new()),
        };

        let depth_payload = self
            .book
            .apply(update)
            .map_err(|e| format!("Hyperliquid l2 book error: {e}"))?;
        let time = depth_payload.time;

        self.local_depth_cache.update_with_qty_norm(
            DepthUpdate::Snapshot(depth_payload),
            self.ticker_info.min_ticksize,
            Some(self.qty_norm),
        );

        Ok(vec![Event::DepthReceived(
            self.stream,
            time,
            self.local_depth_cache.depth.clone(),
        )])
    }

    async fn on_disconnected(&mut self, _reason: &str) -> Vec<Event> {
        self.reset_state();
        Vec::new()
    }
}

pub fn connect_depth_stream(
    handle: HyperliquidHandle,
    ticker_info: TickerInfo,
    depth_aggr: StreamTicksize,
    push_freq: PushFrequency,
    proxy_cfg: Option<crate::proxy::Proxy>,
) -> impl Stream<Item = Event> {
    let tick_multiplier = match depth_aggr {
        StreamTicksize::ServerSide(multiplier) => Some(multiplier),
        StreamTicksize::Client => None,
    };
    let stream = StreamKind::Depth {
        ticker_info,
        depth_aggr,
        push_freq,
    };

    let stream_scope: Arc<[StreamKind]> = Arc::from(vec![stream].into_boxed_slice());

    let ticker = ticker_info.ticker;
    let qty_norm = QtyNormalization::with_raw_qty_unit(
        volume_size_unit() == SizeUnit::Quote,
        ticker_info,
        raw_qty_unit_from_market_type(ticker_info.market_type()),
    );
    let user_multiplier = tick_multiplier.unwrap_or(TickMultiplier(1)).0;

    let (symbol_str, _) = ticker.to_full_symbol_and_type();

    let adapter = DepthAdapter {
        handle,
        stream,
        ticker_info,
        qty_norm,
        user_multiplier,
        book: HyperliquidBook::new(symbol_str),
        local_depth_cache: LocalDepthCache::default(),
        proxy_cfg,
    };

    WsSession::new(stream_scope).run(adapter)
}

struct KlineAdapter {
    market_type: MarketKind,
    size_in_quote_ccy: bool,
    stream_lookup: FxHashMap<(String, String), (TickerInfo, Timeframe)>,
    subscriptions: Vec<(String, String)>,
    proxy_cfg: Option<crate::proxy::Proxy>,
}

impl WsAdapter for KlineAdapter {
    fn heartbeat_policy(&self) -> HeartbeatPolicy {
        HYPERLIQUID_HEARTBEAT
    }

    async fn connect(&mut self) -> Result<WsTransport, String> {
        let mut websocket = connect_websocket(WS_DOMAIN, "/ws", self.proxy_cfg.as_ref())
            .await
            .map_err(|e| format!("Failed to connect to websocket: {e}"))?;

        for (symbol_str, interval) in &self.subscriptions {
            let subscribe_msg = json!({
                "method": "subscribe",
                "subscription": {
                    "type": "candle",
                    "coin": symbol_str,
                    "interval": interval
                }
            });

            websocket
                .write_frame(Frame::text(fastwebsockets::Payload::Borrowed(
                    subscribe_msg.to_string().as_bytes(),
                )))
                .await
                .map_err(|e| format!("Failed subscribing: {e}"))?;
        }

        Ok(websocket)
    }

    async fn on_connected(&mut self) -> Vec<Event> {
        Vec::new()
    }

    async fn on_text(&mut self, payload: &[u8]) -> Result<Vec<Event>, String> {
        if let Ok(StreamData::Kline(hl_kline)) = parse_websocket_message(payload)
            && let Some((ticker_info, timeframe)) = self
                .stream_lookup
                .get(&(hl_kline.symbol.clone(), hl_kline.interval.clone()))
        {
            let qty_norm = QtyNormalization::with_raw_qty_unit(
                self.size_in_quote_ccy,
                *ticker_info,
                raw_qty_unit_from_market_type(self.market_type),
            );
            let volume = qty_norm.normalize_qty(hl_kline.volume, hl_kline.close);

            let kline = Kline::new(
                hl_kline.time,
                hl_kline.open,
                hl_kline.high,
                hl_kline.low,
                hl_kline.close,
                Volume::TotalOnly(volume),
                ticker_info.min_ticksize,
            );

            let stream_kind = StreamKind::Kline {
                ticker_info: *ticker_info,
                timeframe: *timeframe,
            };
            return Ok(vec![Event::KlineReceived(stream_kind, kline)]);
        }

        Ok(Vec::new())
    }

    async fn on_disconnected(&mut self, _reason: &str) -> Vec<Event> {
        Vec::new()
    }
}

pub fn connect_kline_stream(
    streams: Vec<(TickerInfo, Timeframe)>,
    market_type: MarketKind,
    proxy_cfg: Option<crate::proxy::Proxy>,
) -> impl Stream<Item = Event> {
    let stream_scope: Arc<[StreamKind]> = Arc::from(
        streams
            .iter()
            .map(|(ticker_info, timeframe)| StreamKind::Kline {
                ticker_info: *ticker_info,
                timeframe: *timeframe,
            })
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );

    let stream_lookup = streams
        .iter()
        .map(|(ticker_info, timeframe)| {
            (
                (
                    ticker_info.ticker.to_full_symbol_and_type().0,
                    timeframe.to_string(),
                ),
                (*ticker_info, *timeframe),
            )
        })
        .collect();

    let subscriptions = streams
        .iter()
        .map(|(ticker_info, timeframe)| {
            (
                ticker_info.ticker.to_full_symbol_and_type().0,
                timeframe.to_string(),
            )
        })
        .collect();

    let adapter = KlineAdapter {
        market_type,
        size_in_quote_ccy: volume_size_unit() == SizeUnit::Quote,
        stream_lookup,
        subscriptions,
        proxy_cfg,
    };

    WsSession::new(stream_scope).run(adapter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_config_uncapped_tick_keeps_five_sig_figs_base() {
        // BTC-like perp: 1.0 tick at 6 integer digits
        let cfg = config_from_multiplier(100_000.0, MinTicksize::new(0), 10);
        assert_eq!(cfg.n_sig_figs, Some(5));

        // ETH-like perp: 0.1 tick, 5 sig figs at full precision
        let cfg = config_from_multiplier(3_000.0, MinTicksize::new(-1), 10);
        assert_eq!(cfg.n_sig_figs, Some(4));

        let cfg = config_from_multiplier(3_000.0, MinTicksize::new(-1), 2);
        assert_eq!(cfg.n_sig_figs, Some(5));
        assert_eq!(cfg.mantissa, Some(2));

        // Price moved past 9999 since the 0.1 tick was computed: still 5 sig
        // figs at full precision, so 10x aggregates to 4.
        let cfg = config_from_multiplier(10_001.0, MinTicksize::new(-1), 10);
        assert_eq!(cfg.n_sig_figs, Some(4));
    }

    #[test]
    fn depth_config_respects_decimal_capped_tick() {
        // Perp with szDecimals = 0 trading at 0.003: the 6-decimal cap gives a
        // 1e-6 tick, i.e. only 4 significant figures at full precision.
        // A 10x multiplier must aggregate to 1e-5 (3 sig figs), not 1e-6.
        let cfg = config_from_multiplier(0.003_456, MinTicksize::new(-6), 10);
        assert_eq!(cfg.n_sig_figs, Some(3));

        let cfg = config_from_multiplier(0.003_456, MinTicksize::new(-6), 100);
        assert_eq!(cfg.n_sig_figs, Some(2));
    }
}
