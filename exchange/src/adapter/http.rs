use crate::adapter::limiter::RateLimiter;
use crate::adapter::{AdapterError, KlinePage, TradePage, Venue};
use crate::depth::DepthPayload;
use crate::{OpenInterest, Ticker, TickerInfo, TickerStats, Timeframe, UnixMs};

use futures::future::BoxFuture;
use reqwest::{Client, Method, Response, header};
use serde::de::DeserializeOwned;
use tokio::sync::{mpsc, oneshot};

use std::collections::HashMap;
use std::path::PathBuf;

type ResponseTx<T> = oneshot::Sender<Result<T, AdapterError>>;

pub(super) type TickerMetadataMap = HashMap<Ticker, Option<TickerInfo>>;
pub(super) type TickerStatsMap = HashMap<Ticker, TickerStats>;

pub(super) enum FetchCommand<M> {
    TickerMetadata {
        market_scope: M,
        reply: ResponseTx<TickerMetadataMap>,
    },
    TickerStats {
        market_scope: M,
        reply: ResponseTx<TickerStatsMap>,
    },
    Klines {
        ticker: TickerInfo,
        timeframe: Timeframe,
        from: UnixMs,
        to: UnixMs,
        reply: ResponseTx<KlinePage>,
    },
    OpenInterest {
        ticker: TickerInfo,
        timeframe: Timeframe,
        range: Option<(UnixMs, UnixMs)>,
        reply: ResponseTx<Vec<OpenInterest>>,
    },
    DepthSnapshot {
        ticker: Ticker,
        reply: ResponseTx<DepthPayload>,
    },
    Trades {
        ticker: TickerInfo,
        from_time: UnixMs,
        to: UnixMs,
        data_path: Option<PathBuf>,
        reply: ResponseTx<TradePage>,
    },
}

pub(super) struct HttpHub<L> {
    client: Client,
    limiter: L,
}

impl<L: RateLimiter> HttpHub<L> {
    pub(super) fn with_client(client: Client, limiter: L) -> Self {
        Self { client, limiter }
    }

    pub(super) fn client(&self) -> &Client {
        &self.client
    }

    pub(super) fn limiter_mut(&mut self) -> &mut L {
        &mut self.limiter
    }

    /// Lowest-level HTTP layer.
    ///
    /// Applies limiter pre-wait, performs the request, updates limiter state from
    /// the response, and returns the raw response.
    async fn http_response_with_limiter(
        &mut self,
        url: &str,
        weight: usize,
        method: Method,
        json_body: Option<&serde_json::Value>,
    ) -> Result<Response, AdapterError> {
        let request_method = method.clone();

        {
            let limiter = self.limiter_mut();
            if let Some(wait_time) = limiter.prepare_request(weight) {
                log::warn!("Rate limit hit for: {url}. Waiting for {:?}", wait_time);
                tokio::time::sleep(wait_time).await;
            }
        }

        let response = Self::send_request_client(self.client(), method, url, json_body)
            .await
            .map_err(|error| AdapterError::request_failed(&request_method, url, error))?;

        {
            let limiter = self.limiter_mut();
            if limiter.should_exit_on_response(&response) {
                let status = response.status();
                let msg = format!(
                    "HTTP error {} for: {}. Handle limiter exit status reached.",
                    status, url
                );
                return Err(AdapterError::http_status_failed(status, msg));
            }

            limiter.update_from_response(&response, weight);
        }

        Ok(response)
    }

    pub(super) async fn get_json<V>(&mut self, url: &str, weight: usize) -> Result<V, AdapterError>
    where
        V: DeserializeOwned,
    {
        self.request_json(url, weight, Method::GET, None).await
    }

    pub(super) async fn post_json<V>(
        &mut self,
        url: &str,
        weight: usize,
        json_body: &serde_json::Value,
    ) -> Result<V, AdapterError>
    where
        V: DeserializeOwned,
    {
        self.request_json(url, weight, Method::POST, Some(json_body))
            .await
    }

    async fn request_json<V>(
        &mut self,
        url: &str,
        weight: usize,
        method: Method,
        json_body: Option<&serde_json::Value>,
    ) -> Result<V, AdapterError>
    where
        V: DeserializeOwned,
    {
        let response = self
            .http_response_with_limiter(url, weight, method.clone(), json_body)
            .await?;

        let body = Self::read_response_body(&method, url, response).await?;
        Self::parse_json_body(url, &body)
    }

    async fn send_request_client(
        client: &Client,
        method: Method,
        url: &str,
        json_body: Option<&serde_json::Value>,
    ) -> Result<Response, reqwest::Error> {
        let mut request_builder = client.request(method, url);

        if let Some(body) = json_body {
            request_builder = request_builder.json(body);
        }

        request_builder.send().await
    }

    fn body_preview(body: &str, limit: usize) -> String {
        let trimmed = body.trim();
        let mut preview = trimmed.chars().take(limit).collect::<String>();

        if trimmed.chars().count() > limit {
            preview.push_str("...");
        }

        preview
    }

    fn parse_json_body<V>(url: &str, body: &str) -> Result<V, AdapterError>
    where
        V: DeserializeOwned,
    {
        let trimmed = body.trim();

        if trimmed.is_empty() {
            let msg = format!("Empty response body | url={url}");
            return Err(AdapterError::ParseError(msg));
        }

        if trimmed.starts_with('<') {
            let msg = format!(
                "Non-JSON (HTML?) response | url={} | len={} | preview={:?}",
                url,
                body.len(),
                Self::body_preview(body, 200)
            );
            return Err(AdapterError::ParseError(msg));
        }

        serde_json::from_str(body).map_err(|error| {
            let msg = format!(
                "JSON parse failed: {} | url={} | response_len={} | preview={:?}",
                error,
                url,
                body.len(),
                Self::body_preview(body, 200)
            );
            AdapterError::ParseError(msg)
        })
    }

    async fn read_response_body(
        method: &Method,
        url: &str,
        response: Response,
    ) -> Result<String, AdapterError> {
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("unknown")
            .to_string();

        let body = response.bytes().await.map_err(|error| {
            AdapterError::response_body_failed(method, url, status, &content_type, error)
        })?;

        let body_text = String::from_utf8_lossy(&body).into_owned();

        if !status.is_success() {
            let msg = format!(
                "{} {}: HTTP {} | content-type={} | response_len={} | preview={:?}",
                method,
                url,
                status,
                content_type,
                body.len(),
                Self::body_preview(&body_text, 200)
            );
            return Err(AdapterError::http_status_failed(status, msg));
        }

        Ok(body_text)
    }
}

pub(super) trait FetchCommandHandler<M> {
    fn venue(&self) -> Venue;

    fn fetch_ticker_metadata(
        &mut self,
        market_scope: M,
    ) -> BoxFuture<'_, Result<TickerMetadataMap, AdapterError>>;

    fn fetch_ticker_stats(
        &mut self,
        market_scope: M,
    ) -> BoxFuture<'_, Result<TickerStatsMap, AdapterError>>;

    fn fetch_klines(
        &mut self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        from: UnixMs,
        to: UnixMs,
    ) -> BoxFuture<'_, Result<KlinePage, AdapterError>> {
        let _ = (ticker_info, timeframe, from, to);
        Box::pin(async { Err(unsupported_fetch("Kline page fetch")) })
    }

    fn fetch_open_interest(
        &mut self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        range: Option<(UnixMs, UnixMs)>,
    ) -> BoxFuture<'_, Result<Vec<OpenInterest>, AdapterError>> {
        let _ = (ticker_info, timeframe, range);
        Box::pin(async { Err(unsupported_fetch("Open interest fetch")) })
    }

    fn fetch_depth_snapshot(
        &mut self,
        ticker: Ticker,
    ) -> BoxFuture<'_, Result<DepthPayload, AdapterError>> {
        let _ = ticker;
        Box::pin(async { Err(unsupported_fetch("Depth snapshot fetch")) })
    }

    fn fetch_trades(
        &mut self,
        ticker_info: TickerInfo,
        from_time: UnixMs,
        to: UnixMs,
        data_path: Option<PathBuf>,
    ) -> BoxFuture<'_, Result<TradePage, AdapterError>> {
        let _ = (ticker_info, from_time, to, data_path);
        Box::pin(async { Err(unsupported_fetch("Trades fetch")) })
    }
}

pub(super) fn spawn_fetch_worker<H, M>(mut worker: H) -> RequestPort<FetchCommand<M>>
where
    H: FetchCommandHandler<M> + Send + 'static,
    M: Send + 'static,
{
    const COMMAND_BUFFER_CAPACITY: usize = 128;
    let (sender, mut receiver) = tokio::sync::mpsc::channel(COMMAND_BUFFER_CAPACITY);
    tokio::spawn(async move {
        let venue = worker.venue();

        while let Some(command) = receiver.recv().await {
            match command {
                FetchCommand::TickerMetadata {
                    market_scope,
                    reply,
                } => {
                    let result = worker.fetch_ticker_metadata(market_scope).await;
                    let _ = reply.send(result);
                }
                FetchCommand::TickerStats {
                    market_scope,
                    reply,
                } => {
                    let result = worker.fetch_ticker_stats(market_scope).await;
                    let _ = reply.send(result);
                }
                FetchCommand::Klines {
                    ticker,
                    timeframe,
                    from,
                    to,
                    reply,
                } => {
                    let result = worker.fetch_klines(ticker, timeframe, from, to).await;
                    reply_logged(venue, "klines", result, reply);
                }
                FetchCommand::OpenInterest {
                    ticker,
                    timeframe,
                    range,
                    reply,
                } => {
                    let result = worker.fetch_open_interest(ticker, timeframe, range).await;
                    reply_logged(venue, "open_interest", result, reply);
                }
                FetchCommand::DepthSnapshot { ticker, reply } => {
                    let result = worker.fetch_depth_snapshot(ticker).await;
                    reply_logged(venue, "depth_snapshot", result, reply);
                }
                FetchCommand::Trades {
                    ticker,
                    from_time,
                    to,
                    data_path,
                    reply,
                } => {
                    let result = worker.fetch_trades(ticker, from_time, to, data_path).await;
                    reply_logged(venue, "trades", result, reply);
                }
            }
        }
    });
    RequestPort::new(sender)
}

fn unsupported_fetch(feature: &'static str) -> AdapterError {
    AdapterError::InvalidRequest(format!("{feature} is not supported by this worker"))
}

fn reply_logged<T>(
    venue: Venue,
    operation: &str,
    result: Result<T, AdapterError>,
    reply: ResponseTx<T>,
) {
    if let Err(error) = &result {
        log::error!("[{venue}] {operation} failed: {error}");
    }
    let _ = reply.send(result);
}

/// Parses items into a `HashMap`, skipping malformed items with a summary `log::warn!`.
///
/// Intentional filters should return `Ok(None)`. Returns `Err` if every parsed
/// item failed (`out.is_empty() && skipped > 0`).
pub(crate) fn gather_items<T, K, V, E>(
    venue: Venue,
    operation: &str,
    items: impl IntoIterator<Item = T>,
    mut parse: impl FnMut(T) -> Result<Option<(K, V)>, E>,
) -> Result<HashMap<K, V>, AdapterError>
where
    K: Eq + std::hash::Hash,
    E: std::fmt::Display,
{
    let mut out = HashMap::new();
    let mut total = 0usize;
    let mut skipped = 0usize;
    let mut first_error = None;

    for item in items {
        total += 1;
        match parse(item) {
            Ok(Some((key, value))) => {
                out.insert(key, value);
            }
            Ok(None) => {}
            Err(err) => {
                skipped += 1;
                if first_error.is_none() {
                    first_error = Some(err.to_string());
                }
            }
        }
    }

    if out.is_empty() && skipped > 0 {
        return Err(AdapterError::ParseError(format!(
            "[{venue}] {operation}: all {skipped} parsed items failed (first error: {})",
            first_error.as_deref().unwrap_or("unknown")
        )));
    }

    if skipped > 0 {
        log::warn!(
            "[{venue}] {operation}: skipped {skipped}/{total} items (first error: {})",
            first_error.as_deref().unwrap_or("unknown")
        );
    }

    Ok(out)
}

/// Collects per-scope results, warning on each failed scope.
///
/// Returns `Err` (the last error) only if every scope failed.
pub(crate) fn ok_scopes<L: std::fmt::Display, T>(
    venue: Venue,
    operation: &str,
    results: Vec<(L, Result<T, AdapterError>)>,
) -> Result<Vec<T>, AdapterError> {
    let mut oks = Vec::new();
    let mut last_error = None;

    for (scope, result) in results {
        match result {
            Ok(value) => oks.push(value),
            Err(err) => {
                log::warn!("[{venue}] {operation} ({scope}) failed: {err}");
                last_error = Some(err);
            }
        }
    }

    match last_error {
        Some(err) if oks.is_empty() => Err(err),
        _ => Ok(oks),
    }
}

pub(super) struct RequestPort<C> {
    sender: mpsc::Sender<C>,
}

impl<C> Clone for RequestPort<C> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
        }
    }
}

impl<C> RequestPort<C> {
    pub(super) fn new(sender: mpsc::Sender<C>) -> Self {
        Self { sender }
    }

    pub(super) async fn request<T>(
        &self,
        build: impl FnOnce(ResponseTx<T>) -> C,
    ) -> Result<T, AdapterError> {
        let (reply_tx, reply_rx) = oneshot::channel();

        self.sender
            .send(build(reply_tx))
            .await
            .map_err(|_| AdapterError::WebsocketError("Request port is closed".to_string()))?;

        reply_rx
            .await
            .map_err(|_| AdapterError::WebsocketError("Response channel dropped".to_string()))?
    }
}
