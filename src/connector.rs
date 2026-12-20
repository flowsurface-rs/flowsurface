pub mod api;
pub mod fetcher;
pub mod market;
mod server;

use exchange::adapter::{AdapterHandles, Venue};
use exchange::proxy::Proxy;

/// Spawn exchange adapter handles with a proxy-aware HTTP client.
fn spawn_exchange(network: &data::Network) -> AdapterHandles {
    let proxy = network.proxy.as_ref();
    let exchange_http = http_client("exchange", proxy, |builder| builder);
    AdapterHandles::spawn_venues(&exchange_http, Venue::ALL, proxy)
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

/// Build the proxy-aware HTTP client used for Flowsurface API requests
/// (market metadata, shared chart resources, etc.).
pub fn api_http_client(network: &data::Network) -> reqwest::Client {
    http_client("flowsurface api", network.proxy.as_ref(), |builder| {
        builder
            .user_agent(concat!(
                env!("CARGO_PKG_NAME"),
                "/",
                env!("CARGO_PKG_VERSION")
            ))
            .redirect(reqwest::redirect::Policy::none())
    })
}
