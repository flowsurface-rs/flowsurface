use exchange::adapter::{AdapterError, FetchError, MarketKind, TradePage};
use exchange::unit::price::Price;
use exchange::unit::qty::{QtyNormalization, RawQtyUnit, SizeUnit, volume_size_unit};
use exchange::{TickerInfo, Trade, UnixMs};

use arrow_array::{Array, BooleanArray, Float64Array, Int64Array, RecordBatch};
use arrow_ipc::reader::StreamReader;

use exchange::adapter::{AdapterHandles, Venue};
use exchange::proxy::Proxy;

#[derive(Clone)]
pub struct DataSources {
    pub api_http: reqwest::Client,
    pub exchange: AdapterHandles,
    pub server: Option<ServerClient>,
}

impl DataSources {
    /// Build HTTP clients, spawn exchange adapter handles, and optionally
    /// create a market-data server client from the persisted configuration.
    pub fn new(network: &data::Network) -> Self {
        let proxy = network.proxy.as_ref();

        let exchange_http = http_client("exchange", proxy, |builder| builder);
        let server_http = http_client("server", proxy, |builder| {
            builder.danger_accept_invalid_certs(true)
        });
        let api_http = http_client("flowsurface api", proxy, |builder| {
            builder
                .user_agent(concat!(
                    env!("CARGO_PKG_NAME"),
                    "/",
                    env!("CARGO_PKG_VERSION")
                ))
                .redirect(reqwest::redirect::Policy::none())
        });

        let server = ServerClient::from_mode(&server_http, network);
        let exchange = AdapterHandles::spawn_venues(&exchange_http, Venue::ALL, proxy);

        Self {
            exchange,
            server,
            api_http,
        }
    }
}

/// Build a proxy-aware HTTP client with the timeouts shared by every transport.
///
/// `name` labels the failure logs and the panic message.
///
/// # Panics
///
/// Panics if `reqwest::Client::builder().build()` fails.
fn http_client(
    name: &str,
    proxy_cfg: Option<&Proxy>,
    configure: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> reqwest::Client {
    let builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(10));

    exchange::adapter::proxy::try_apply_proxy(configure(builder), proxy_cfg)
        .build()
        .unwrap_or_else(|e| {
            log::error!(
                "Fatal: failed to build {name} HTTP client - TLS backend missing, \
                 resource exhaustion, or invalid proxy config?\n  {e}"
            );
            panic!("Failed to build {name} HTTP client: {e}");
        })
}

impl std::fmt::Debug for DataSources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataSources")
            .field("exchange", &"…")
            .field("server", &self.server.as_ref().map(|_| "…"))
            .finish()
    }
}

/// A handle to a remote market-data HTTP server.
///
/// The server is expected to expose a `GET /trades.arrow` endpoint that
/// returns Arrow IPC streams of trade data.  Query parameters:
/// `venue`, `market`, `symbol`, `from`, `limit`.
#[derive(Debug, Clone)]
pub struct ServerClient {
    base_url: String,
    client: reqwest::Client,
    auth_token: Option<String>,
}

impl ServerClient {
    /// Create a new client targeting the given base URL
    /// (e.g. `http://127.0.0.1:8080`).
    ///
    /// The `client` is a shared `reqwest::Client` that carries the
    /// application-wide proxy and TLS configuration — it is **not** owned
    /// by this struct.
    ///
    /// An optional bearer token is sent as
    /// `Authorization: Bearer <token>` on every request.
    /// Trailing slashes are stripped. Returns `None` if the URL is empty
    /// or invalid.
    fn new(base_url: &str, auth_token: Option<String>, client: reqwest::Client) -> Option<Self> {
        let trimmed = base_url.trim().trim_end_matches('/');

        if trimmed.is_empty() {
            return None;
        }

        let _ = trimmed
            .parse::<url::Url>()
            .map_err(|e| log::warn!("Invalid server base URL '{trimmed}': {e}"))
            .ok()?;

        Some(Self {
            base_url: trimmed.to_string(),
            client,
            auth_token,
        })
    }

    /// Base URL of the market-data server.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The shared `reqwest::Client` carrying proxy & TLS settings.
    fn http_client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Optional bearer token sent as `Authorization: Bearer <token>`.
    fn auth_token(&self) -> Option<&str> {
        self.auth_token.as_deref()
    }

    /// Build a [`ServerClient`] from the shared HTTP client and the current
    /// network configuration.
    ///
    /// Returns `None` when the mode is not [`TradeFetchMode::Server`] or the
    /// URL is empty/invalid.
    fn from_mode(http_client: &reqwest::Client, network: &data::Network) -> Option<Self> {
        match &network.trade_fetch_mode {
            data::TradeFetchMode::Server => {
                let url = network.server_url.as_deref()?;
                Self::new(url, network.server_auth_token.clone(), http_client.clone())
            }
            _ => None,
        }
    }

    /// Fetch trades from the server's **Arrow IPC** endpoint (`/trades.arrow`).
    pub async fn fetch_trades_arrow(
        &self,
        ticker_info: TickerInfo,
        from: UnixMs,
        to: UnixMs,
        limit: usize,
    ) -> Result<TradePage, AdapterError> {
        let (venue, market) = {
            let exchange = ticker_info.exchange();

            let venue = exchange.venue().to_string().to_lowercase();
            let market = exchange.market_type().to_string().to_lowercase();

            (venue, market)
        };
        let symbol = if let Some(display_symbol) = ticker_info.ticker.display_symbol() {
            display_symbol.to_lowercase()
        } else {
            ticker_info.ticker.to_string().to_lowercase()
        };

        let url = format!("{}/trades.arrow", self.base_url());

        log::debug!(
            "Querying server (arrow): {url} | venue={venue} market={market} symbol={symbol} from={from} to={to} limit={limit}",
        );

        let mut request = self
            .http_client()
            .get(&url)
            .query(&[
                ("venue", venue.as_str()),
                ("market", market.as_str()),
                ("symbol", symbol.as_str()),
            ])
            .query(&[("from", from.as_u64().to_string())])
            .query(&[("to", to.saturating_sub(1).as_u64().to_string())])
            .query(&[("limit", limit.to_string())]);

        if let Some(token) = self.auth_token() {
            request = request.header("Authorization", &format!("Bearer {token}"));
        }

        let response = request.send().await.map_err(|e| {
            log::warn!("Server arrow request failed: {e}");
            AdapterError::FetchError(FetchError::new(
                "server arrow request failed".to_string(),
                "Market data source error. Check logs for details.",
            ))
        })?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            log::warn!("Server returned {status}: {body}");
            return Err(AdapterError::http_status_failed(
                status,
                format!("server (arrow): {body}"),
            ));
        }

        if let Some(content_type) = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            && content_type != "application/vnd.apache.arrow.stream"
        {
            log::warn!(
                "Server returned unexpected Content-Type '{content_type}', \
                     expected 'application/vnd.apache.arrow.stream'"
            );
        }

        let bytes = response.bytes().await.map_err(|e| {
            log::warn!("Failed to read arrow response body: {e}");
            AdapterError::ParseError(format!("server (arrow): {e}"))
        })?;

        let mut trades = parse_arrow_trades(bytes, &ticker_info)?;
        if !trades.is_sorted_by_key(|trade| trade.time)
            || trades
                .iter()
                .any(|trade| trade.time < from || trade.time >= to)
        {
            return Err(AdapterError::ParseError(
                "Arrow trades must be ordered and within the requested interval".into(),
            ));
        }

        // The reference server can silently cap exports as low as 50,000 rows.
        let mut next_from = to;
        if trades.len() >= limit.min(50_000)
            && let Some(last) = trades.last()
        {
            next_from = last.time;
            trades.truncate(trades.partition_point(|trade| trade.time < next_from));
        }

        Ok(TradePage { trades, next_from })
    }
}

/// Expected Arrow column names in the IPC stream.
const ARROW_TS_COL: &str = "ts";
const ARROW_PRICE_COL: &str = "price";
const ARROW_QTY_COL: &str = "qty";
const ARROW_IS_SELL_COL: &str = "is_sell";

/// Resolved column indices for the four required Arrow fields.
struct TradeColumns {
    ts: usize,
    price: usize,
    qty: usize,
    is_sell: usize,
}

/// Validate the Arrow stream schema up-front: resolve column indices by
/// name, verify the expected Arrow data types, and fail fast on any
/// mismatch before a single row is parsed.
fn validate_arrow_schema(schema: &arrow_schema::Schema) -> Result<TradeColumns, AdapterError> {
    use arrow_schema::DataType;

    let index_of = |name: &str| {
        schema.index_of(name).map_err(|_| {
            AdapterError::ParseError(format!(
                "Arrow stream schema missing required column '{name}'"
            ))
        })
    };

    let cols = TradeColumns {
        ts: index_of(ARROW_TS_COL)?,
        price: index_of(ARROW_PRICE_COL)?,
        qty: index_of(ARROW_QTY_COL)?,
        is_sell: index_of(ARROW_IS_SELL_COL)?,
    };

    let check_type = |idx: usize, name: &str, expected: &DataType| -> Result<(), AdapterError> {
        let field = schema.field(idx);
        if field.data_type() != expected {
            return Err(AdapterError::ParseError(format!(
                "Arrow stream schema column '{name}': expected {expected:?}, got {:?}",
                field.data_type()
            )));
        }
        Ok(())
    };

    check_type(cols.ts, ARROW_TS_COL, &DataType::Int64)?;
    check_type(cols.price, ARROW_PRICE_COL, &DataType::Float64)?;
    check_type(cols.qty, ARROW_QTY_COL, &DataType::Float64)?;
    check_type(cols.is_sell, ARROW_IS_SELL_COL, &DataType::Boolean)?;

    Ok(cols)
}

/// Parse raw Arrow IPC trades.
///
/// Expects the Arrow IPC streaming format. The four required columns
/// (`ts`, `price`, `qty`, `is_sell`) are looked up by name. Column order
/// is not significant and extra columns are silently ignored.
fn parse_arrow_trades(
    data: bytes::Bytes,
    ticker_info: &TickerInfo,
) -> Result<Vec<Trade>, AdapterError> {
    let reader = StreamReader::try_new(std::io::Cursor::new(data), None)
        .map_err(|e| AdapterError::ParseError(format!("arrow stream open: {e}")))?;

    // Resolve column positions by name and validate types once up-front.
    let cols = validate_arrow_schema(&reader.schema())?;

    let market_kind = ticker_info.exchange().market_type();
    let raw_qty_unit = match market_kind {
        MarketKind::InversePerps => RawQtyUnit::Quote,
        MarketKind::Spot | MarketKind::LinearPerps => RawQtyUnit::Base,
    };

    let size_in_quote_ccy = volume_size_unit() == SizeUnit::Quote;
    let qty_norm =
        QtyNormalization::with_raw_qty_unit(size_in_quote_ccy, *ticker_info, raw_qty_unit);

    let mut trades = Vec::new();

    for result in reader {
        let batch: RecordBatch =
            result.map_err(|e| AdapterError::ParseError(format!("arrow batch: {e}")))?;

        let ts_col = batch
            .column(cols.ts)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or_else(|| {
                AdapterError::ParseError(format!("column '{ARROW_TS_COL}' is not Int64"))
            })?;
        let price_col = batch
            .column(cols.price)
            .as_any()
            .downcast_ref::<Float64Array>()
            .ok_or_else(|| {
                AdapterError::ParseError(format!("column '{ARROW_PRICE_COL}' is not Float64"))
            })?;
        let qty_col = batch
            .column(cols.qty)
            .as_any()
            .downcast_ref::<Float64Array>()
            .ok_or_else(|| {
                AdapterError::ParseError(format!("column '{ARROW_QTY_COL}' is not Float64"))
            })?;
        let is_sell_col = batch
            .column(cols.is_sell)
            .as_any()
            .downcast_ref::<BooleanArray>()
            .ok_or_else(|| {
                AdapterError::ParseError(format!("column '{ARROW_IS_SELL_COL}' is not Boolean"))
            })?;

        if ts_col.null_count() > 0
            || price_col.null_count() > 0
            || qty_col.null_count() > 0
            || is_sell_col.null_count() > 0
        {
            return Err(AdapterError::ParseError(
                "Arrow trade row has null fields".into(),
            ));
        }

        for i in 0..batch.num_rows() {
            let ts = u64::try_from(ts_col.value(i))
                .map_err(|_| AdapterError::ParseError("Negative Arrow trade timestamp".into()))?;
            let price = price_col.value(i);
            let qty = qty_col.value(i);
            if !price.is_finite() || !qty.is_finite() {
                return Err(AdapterError::ParseError(
                    "Invalid Arrow trade price or quantity".into(),
                ));
            }
            trades.push(Trade {
                time: UnixMs::new(ts),
                is_sell: is_sell_col.value(i),
                price: Price::from_f64(price),
                qty: qty_norm.normalize_qty(qty, price),
            });
        }
    }

    Ok(trades)
}
