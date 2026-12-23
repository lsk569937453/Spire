use crate::constants::common_constants::GRPC_STATUS_HEADER;
use crate::constants::common_constants::GRPC_STATUS_OK;
use crate::monitor::prometheus_exporter::metrics;
use crate::proxy::proxy_trait::ChainTrait;
use crate::proxy::proxy_trait::CommonCheckRequest;
use crate::proxy::proxy_trait::SpireContext;
use crate::tls::cert_loader::load_tls_config_multi;
use crate::tls::cert_loader::watch_for_certificate_changes;
use crate::vojo::app_error::AppError;
use h2::RecvStream;
use h2::SendStream;
use h2::client;
use h2::client::SendRequest;
use h2::server;
use h2::server::SendResponse;
use http::Response;
use http::StatusCode;
use http::version::Version;
use http::{Method, Request};
use hyper::body::Bytes;

use crate::vojo::cli::SharedConfig;
use rustls::ServerConfig;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;
use tokio_rustls::server::TlsStream;
use tokio_rustls::{TlsAcceptor, rustls};
use url::Url;

/// Pool of upstream HTTP/2 connections, keyed by `scheme://host:port`.
///
/// The previous implementation performed a fresh TCP (or TLS) handshake, a fresh
/// DNS lookup and rebuilt the whole `rustls::ClientConfig` for *every* gRPC
/// request, which removes most of the benefit of multiplexed HTTP/2. Connections
/// are now opened once and reused; `SendRequest::ready` detects closed
/// connections (GOAWAY, reset) and triggers a reconnect.
pub struct GrpcUpstreamPool {
    senders: tokio::sync::Mutex<HashMap<String, SendRequest<Bytes>>>,
    tls_config: Arc<rustls::ClientConfig>,
}

impl GrpcUpstreamPool {
    pub fn new() -> Self {
        let mut root_cert_store = rustls::RootCertStore::empty();
        root_cert_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let mut tls_config = crate::tls::provider::client_config_builder()
            .with_root_certificates(root_cert_store)
            .with_no_client_auth();
        tls_config.alpn_protocols = vec![b"h2".to_vec()];

        Self {
            senders: tokio::sync::Mutex::new(HashMap::new()),
            tls_config: Arc::new(tls_config),
        }
    }

    async fn send_request_for(&self, url: &Url) -> Result<SendRequest<Bytes>, AppError> {
        let host = url
            .host_str()
            .ok_or(AppError::from("Parse host error!"))?
            .to_string();
        // `port()` is None for `https://host/path`; fall back to the scheme's
        // default port instead of failing.
        let port = url
            .port_or_known_default()
            .ok_or(AppError::from("Parse port error!"))?;
        let is_https = url.scheme() == "https";
        let key = format!(
            "{}://{host}:{port}",
            if is_https { "https" } else { "http" }
        );

        {
            let senders = self.senders.lock().await;
            if let Some(sender) = senders.get(&key) {
                match sender.clone().ready().await {
                    Ok(ready) => return Ok(ready),
                    // Connection is gone (GOAWAY/reset); drop it and reconnect.
                    Err(_) => debug!("Upstream gRPC connection {key} is closed, reconnecting"),
                }
            }
        }
        self.senders.lock().await.remove(&key);

        // Async DNS: `to_socket_addrs()` used to block a tokio worker thread.
        let addr = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|e| AppError(format!("Failed to resolve {host}:{port}: {e}")))?
            .next()
            .ok_or(AppError(format!("Failed to resolve {host}:{port}")))?;

        let tcp_stream = TcpStream::connect(addr)
            .await
            .map_err(|e| AppError(format!("Failed to connect to {addr}: {e}")))?;

        // The two handshakes yield different connection types, so the driver
        // future has to be spawned inside the branches (only `SendRequest` is
        // common to both).
        let send_request = if is_https {
            let tls_connector = TlsConnector::from(self.tls_config.clone());
            let domain = rustls_pki_types::ServerName::try_from(host.as_str())?.to_owned();
            let tls_stream = tls_connector
                .connect(domain, tcp_stream)
                .await
                .map_err(|e| AppError(format!("TLS handshake with {host} failed: {e}")))?;
            let (send_request, connection) = client::handshake(tls_stream).await?;
            tokio::spawn(async move {
                if let Err(err) = connection.await {
                    error!("gRPC upstream connection closed with error: {err}");
                }
            });
            send_request
        } else {
            let (send_request, connection) = client::handshake(tcp_stream).await?;
            tokio::spawn(async move {
                if let Err(err) = connection.await {
                    error!("gRPC upstream connection closed with error: {err}");
                }
            });
            send_request
        };

        self.senders.lock().await.insert(key, send_request.clone());
        Ok(send_request)
    }
}

impl Default for GrpcUpstreamPool {
    fn default() -> Self {
        Self::new()
    }
}

pub struct GrpcProxy {
    pub port: i32,
    pub channel: mpsc::Receiver<()>,
    pub mapping_key: String,
    pub shared_config: SharedConfig,
}
pub async fn start_task(
    port: i32,
    shared_config: SharedConfig,
    tcp_stream: TcpStream,
    mapping_key: String,
    peer_addr: SocketAddr,
    pool: Arc<GrpcUpstreamPool>,
) -> Result<(), AppError> {
    let mut connection = server::handshake(tcp_stream).await?;
    while let Some(request_result) = connection.accept().await {
        if let Ok((request, respond)) = request_result {
            let mapping_key_cloned = mapping_key.clone();
            let cloned_config = shared_config.clone();
            let pool = pool.clone();
            tokio::spawn(async move {
                let result = request_outbound_adapter(
                    port,
                    cloned_config,
                    request,
                    respond,
                    mapping_key_cloned,
                    peer_addr,
                    pool,
                )
                .await;
                if let Err(err) = result {
                    error!("Grpc request outbound error,the error is {err}");
                }
            });
        }
    }
    Ok(())
}
pub async fn start_tls_task(
    port: i32,
    shared_config: SharedConfig,
    tcp_stream: TlsStream<TcpStream>,
    mapping_key: String,
    peer_addr: SocketAddr,
    pool: Arc<GrpcUpstreamPool>,
) -> Result<(), AppError> {
    let mut connection = server::handshake(tcp_stream).await?;
    while let Some(request_result) = connection.accept().await {
        if let Ok((request, respond)) = request_result {
            let mapping_key_cloned = mapping_key.clone();
            let cloned_config = shared_config.clone();
            let pool = pool.clone();

            tokio::spawn(async move {
                let result = request_outbound_adapter(
                    port,
                    cloned_config,
                    request,
                    respond,
                    mapping_key_cloned,
                    peer_addr,
                    pool,
                )
                .await;
                if let Err(err) = result {
                    error!("Grpc request outbound error,the error is {err}");
                }
            });
        }
    }
    Ok(())
}
async fn request_outbound_adapter(
    port: i32,
    shared_config: SharedConfig,
    inbount_request: Request<RecvStream>,
    inbound_respond: SendResponse<Bytes>,
    mapping_key: String,
    peer_addr: SocketAddr,
    pool: Arc<GrpcUpstreamPool>,
) -> Result<(), AppError> {
    request_outbound(
        port,
        shared_config,
        inbount_request,
        inbound_respond,
        mapping_key,
        peer_addr,
        CommonCheckRequest {},
        pool,
    )
    .await
}
impl GrpcProxy {
    pub async fn start_proxy(&mut self) -> Result<(), AppError> {
        let port_clone = self.port;
        let addr = SocketAddr::from(([0, 0, 0, 0], port_clone as u16));
        info!("Listening on grpc://{addr}");
        let listener = TcpListener::bind(addr).await?;
        let mapping_key = self.mapping_key.clone();
        let reveiver = &mut self.channel;
        let pool = Arc::new(GrpcUpstreamPool::new());

        loop {
            let accept_future = listener.accept();
            tokio::select! {
               accept_result=accept_future=>{
                let cloned_port=self.port;
                let cloned_config=self.shared_config.clone();
                let pool = pool.clone();
                if let Ok((socket, peer_addr))=accept_result{
                    tokio::spawn(start_task(cloned_port,cloned_config,socket, mapping_key.clone(), peer_addr, pool));
                }
               },
               _=reveiver.recv()=>{
                info!("close the socket of grpc!");
                return Ok(());
               }
            };
        }
    }
    pub async fn start_tls_proxy(&mut self, domains: Vec<String>) -> Result<(), AppError> {
        let port_clone = self.port;
        let addr = SocketAddr::from(([0, 0, 0, 0], port_clone as u16));
        let tls_cfg = load_tls_config_multi(&domains)?;

        let shared_tls_config: Arc<RwLock<ServerConfig>> = Arc::new(RwLock::new(tls_cfg));
        let watcher_config_clone = shared_tls_config.clone();
        let domains_to_watch = domains.clone();
        tokio::spawn(async move {
            info!(
                "Starting certificate watcher for domains: {:?}",
                domains_to_watch
            );
            if let Err(e) =
                watch_for_certificate_changes(domains_to_watch, watcher_config_clone).await
            {
                error!("Certificate watcher task has failed: {e}");
            }
        });

        info!("Listening on grpc with tls://{addr}");
        let listener = TcpListener::bind(addr).await?;
        let mapping_key = self.mapping_key.clone();
        let reveiver = &mut self.channel;
        let pool = Arc::new(GrpcUpstreamPool::new());

        loop {
            let accept_future = listener.accept();
            tokio::select! {
               accept_result=accept_future=>{
                let tls_acceptor = {
                    let config_guard = shared_tls_config.read().map_err(|e| AppError(format!("Failed to get read lock on TLS config: {e}")))?;
                    TlsAcceptor::from(Arc::new(config_guard.clone()))
                };
                let cloned_port=self.port;
                let cloned_config=self.shared_config.clone();
                let pool = pool.clone();
                if let Ok((tcp_stream, peer_addr))=accept_result
                    && let Ok(tls_streams) = tls_acceptor.accept(tcp_stream).await {
                        tokio::spawn(start_tls_task(cloned_port,cloned_config,tls_streams, mapping_key.clone(), peer_addr, pool));
                    }
               },
               _=reveiver.recv()=>{
                info!("close the socket!");
                return Ok(());
               }
            };
        }
    }
}

async fn copy_io(
    mut send_stream: SendStream<Bytes>,
    mut recv_stream: RecvStream,
) -> Result<(), AppError> {
    let mut flow_control = recv_stream.flow_control().clone();
    while let Some(chunk_result) = recv_stream.data().await {
        let chunk_bytes = chunk_result?;
        debug!("Data from outbound: {:?}", chunk_bytes.clone());
        send_stream.send_data(chunk_bytes.clone(), false)?;
        flow_control.release_capacity(chunk_bytes.len())?;
    }
    if let Ok(Some(header)) = recv_stream.trailers().await {
        send_stream.send_trailers(header)?;
    }
    Ok(())
}
#[allow(clippy::too_many_arguments)] // one entry point per request; a context struct would only move the same fields
async fn request_outbound(
    port: i32,
    shared_config: SharedConfig,
    inbount_request: Request<RecvStream>,
    mut inbound_respond: SendResponse<Bytes>,
    mapping_key: String,
    peer_addr: SocketAddr,
    check_trait: impl ChainTrait,
    pool: Arc<GrpcUpstreamPool>,
) -> Result<(), AppError> {
    debug!("{inbount_request:?}");
    let (inbound_parts, inbound_body) = inbount_request.into_parts();

    let inbound_headers = inbound_parts.headers;
    let method = inbound_parts.method;
    let uri = inbound_parts.uri.clone();
    let mut spire_context = SpireContext::new(port, None);
    let check_result = check_trait
        .get_destination(
            shared_config,
            port,
            &method,
            Arc::from(mapping_key.as_str()),
            &inbound_headers,
            uri,
            peer_addr,
            &mut spire_context,
        )
        .await?;
    if !check_result.is_matched() {
        return Err(AppError::from("The request has been denied by the proxy!"));
    }
    let handling_result = check_result
        .as_handling_result()
        .ok_or("check_result is none")?;
    let request_path = handling_result.request_path.clone();
    let route_timeout_ms = handling_result.timeout;
    let url = Url::parse(&request_path)?;
    debug!("The target is {url}");

    // One pooled connection per upstream authority instead of a fresh TCP/TLS
    // handshake, DNS lookup and rustls config per request.
    let mut send_request = pool.send_request_for(&url).await?;

    let request = Request::builder()
        .method(Method::POST)
        .version(Version::HTTP_2)
        .uri(url.to_string())
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(())?;
    debug!("Our bound request is {request:?}");
    let (response, outbound_send_stream) = send_request.send_request(request, false)?;
    tokio::spawn(async {
        if let Err(err) = copy_io(outbound_send_stream, inbound_body).await {
            error!("Copy from inbound to outboud error,the error is {err}");
        }
    });

    // The route timeout bounds waiting for the upstream response head; the
    // bidirectional copy below is a tunnel and stays unbounded on purpose.
    let (head, outboud_response_body) =
        match tokio::time::timeout(Duration::from_millis(route_timeout_ms), response).await {
            Ok(result) => result?.into_parts(),
            Err(_elapsed) => {
                error!("gRPC upstream timed out after {route_timeout_ms} ms: {url}");
                metrics::record_upstream_timeout(&mapping_key, spire_context.route_label());
                let timeout_response = Response::builder()
                    .status(StatusCode::GATEWAY_TIMEOUT)
                    .body(())?;
                inbound_respond.send_response(timeout_response, true)?;
                return Ok(());
            }
        };

    debug!("Received response: {head:?}");

    let header_map = head.headers.clone();
    let is_grpc_status_ok = header_map
        .get(GRPC_STATUS_HEADER)
        .map(|item| item.to_str().unwrap_or_default() != GRPC_STATUS_OK)
        .unwrap_or(false);
    let inbound_response = Response::from_parts(head, ());

    let send_stream = inbound_respond.send_response(inbound_response, is_grpc_status_ok)?;

    tokio::spawn(async {
        if let Err(err) = copy_io(send_stream, outboud_response_body).await {
            error!("Copy from outbound to inbound error,the error is {err}");
        }
    });
    Ok(())
}
