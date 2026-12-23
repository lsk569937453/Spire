use crate::proxy::http1::req_body::ProxyRequestBody;

use hyper::Request;
use hyper_util::client::legacy::ResponseFuture;
use hyper_util::client::legacy::connect::Connect;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use rustls::RootCertStore;
use std::time::Duration;
use tokio::time::Timeout;
use tokio::time::timeout;

/// How many idle upstream connections one endpoint may keep for reuse.
///
/// hyper's pool is a *reuse cache*, not a correctness requirement: a request
/// that finds no idle connection simply opens a new one. It is, however, the
/// reason RSS stays at its peak after traffic drops — every pooled connection
/// keeps its hyper read/write buffers (and, on TLS endpoints, its session
/// buffers) alive. The HTTP client used to cap this at 1024 while the HTTPS
/// client ran with hyper's default `usize::MAX`, i.e. it kept *every*
/// connection of the last burst. Both are now explicitly bounded, which keeps
/// the reuse benefit without letting a burst pin an unbounded connection set.
pub const POOL_MAX_IDLE_PER_HOST: usize = 1024;

/// How long an idle upstream connection is kept before it is dropped.
///
/// This, not the pool size, is the knob that decides how long a finished burst
/// keeps its memory: hyper's default of 90 s means a spike is still resident a
/// minute and a half after it ended. 20 s keeps normal keep-alive traffic fully
/// reused (request gaps are milliseconds) while releasing a burst's pooled
/// connections — and their buffers — promptly.
pub const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct HttpClients {
    pub http_client: Client<HttpConnector, ProxyRequestBody>,
    pub https_client: Client<hyper_rustls::HttpsConnector<HttpConnector>, ProxyRequestBody>,
}

/// One place for the pool and HTTP/2 settings, so the plain-HTTP and TLS
/// clients cannot drift apart (they used to: only the plain client got the
/// pool tuning).
fn build_client<C, B>(connector: C) -> Client<C, B>
where
    C: Connect + Clone + Send + Sync + 'static,
    B: http_body::Body + Send + 'static + Unpin,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    Client::builder(TokioExecutor::new())
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        .pool_max_idle_per_host(POOL_MAX_IDLE_PER_HOST)
        .http2_adaptive_window(true)
        .http2_keep_alive_interval(Duration::from_secs(15))
        .http2_keep_alive_timeout(Duration::from_secs(5))
        .build(connector)
}

impl HttpClients {
    pub fn new() -> HttpClients {
        // hyper-util's HttpConnector leaves TCP_NODELAY off. For a reverse proxy
        // that writes request headers and body as separate segments this costs a
        // delayed-ACK round trip per request, so enable it to match nginx.
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        // The HTTPS connector wraps this same connector, so TLS upstreams get
        // TCP_NODELAY too (a fresh `HttpsConnectorBuilder::new()` would build a
        // second, default-configured HttpConnector and silently lose it).
        // `enforce_http(false)` is what `wrap_connector` requires.
        connector.enforce_http(false);

        let http_client = build_client(connector.clone());

        let mut root_store = RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

        let tls = crate::tls::provider::client_config_builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .wrap_connector(connector);
        // Both clients come from `build_client`, so the bounded pool applies to
        // TLS endpoints too. This used to rely on hyper's defaults, which keep
        // *every* idle connection (`pool_max_idle_per_host` = `usize::MAX`) — on
        // HTTPS endpoints each one also pins its TLS session buffers, so a burst
        // left the whole connection set (and its memory) resident.
        let https_client = build_client(https);
        HttpClients {
            http_client,
            https_client,
        }
    }

    pub fn request_http(
        &self,
        req: Request<ProxyRequestBody>,
        time_out: u64,
    ) -> Timeout<ResponseFuture> {
        let request_future = self.http_client.request(req);
        timeout(Duration::from_millis(time_out), request_future)
    }
    pub fn request_https(
        &self,
        req: Request<ProxyRequestBody>,
        time_out: u64,
    ) -> Timeout<ResponseFuture> {
        let request_future = self.https_client.request(req);
        timeout(Duration::from_millis(time_out), request_future)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_idle_pool_is_bounded() {
        // Regression guard: hyper's defaults (`usize::MAX` idle connections,
        // 90 s timeout) are exactly what kept RSS at its post-burst peak.
        // Both clients must stay bounded so a finished burst releases its
        // pooled connections instead of pinning their buffers.
        const { assert!(POOL_MAX_IDLE_PER_HOST <= 1024) };
        assert!(
            POOL_IDLE_TIMEOUT.as_secs() <= 30,
            "an idle upstream connection must not outlive its usefulness"
        );
    }
}
