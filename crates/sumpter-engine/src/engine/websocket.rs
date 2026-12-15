//! Native WebSocket authorization, route selection and upstream handshakes.
//! Prepared connections retain the existing adapter upgrade contract; frame
//! forwarding and completion metrics live in `websocket_relay`.

use super::Engine;
use super::context::detect_client_kind;
use super::context::header_value;
use super::dispatch::MAX_RETRY_AFTER_SECS;
use super::failure::FailureInfo;
use super::protocol::RealtimeRouteIntent;
use super::protocol::classify_realtime_intent;
use super::protocol::decoded_query_value;
use super::protocol::endpoint_supports_codex_live;
use super::protocol::endpoint_supports_realtime_model;
use super::protocol::is_codex_live_family_path;
use super::protocol::is_codex_live_sideband_target;
use super::protocol::is_gemini_live_path;
use super::protocol::is_realtime_http_path;
use super::protocol::path_without_query;
use super::protocol::realtime_call_path_error;
use super::protocol::realtime_client_secret_models_match;
use super::protocol::resolve_realtime_route_model;
use super::protocol::validate_realtime_call_target;
use super::sessions::realtime_ephemeral_token;
use super::websocket_relay::WebSocketEventContext;
use super::websocket_relay::WebSocketRelayMetrics;
use super::websocket_relay::relay_native_websocket_with_graceful;
use super::websocket_relay::send_realtime_session_update;
use super::websocket_relay::websocket_client_event;
use super::websocket_relay::websocket_connect_error;
use super::websocket_relay::websocket_connect_retry_after;
use super::websocket_relay::websocket_event_context;
use super::websocket_relay::websocket_trace;
use crate::request_build;
use axum::body::Body;
use axum::extract::ws::WebSocket;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::response::Response;
use base64::Engine as _;
use serde_json::json;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::time::Duration;
use std::time::Instant;
use sumpter_core::access;
use sumpter_core::config::ProviderProtocol;
use sumpter_core::config::RetryPolicy;
use sumpter_core::events::RuntimeEventOutcome;
use sumpter_core::events::RuntimeFailureKind;
use sumpter_core::events::RuntimeFailurePhase;
use sumpter_core::routing::PlannedEndpoint;
use sumpter_core::routing::RequestPurpose;
use sumpter_core::routing::RoutePlanner;
use sumpter_core::routing::RoutingRequest;
use sumpter_core::routing::sticky;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// A WebSocket upgrade has no HTTP response-body relay where the ordinary
/// response-header timeout can be applied, so protect the upstream TCP/TLS/
/// handshake independently.
const REALTIME_WEBSOCKET_CONNECT_TIMEOUT_SECS: f64 = 15.0;
pub(super) const MAX_WEBSOCKET_METADATA_FRAME_BYTES: usize = 64 * 1024;
const MAX_PROXY_CONNECT_HEADER_BYTES: usize = 16 * 1024;

fn io_ws_error(
    kind: std::io::ErrorKind,
    msg: impl Into<String>,
) -> tokio_tungstenite::tungstenite::Error {
    tokio_tungstenite::tungstenite::Error::Io(std::io::Error::new(
        kind,
        sumpter_core::config::redact_url_userinfo_in_text(&msg.into()),
    ))
}

fn percent_decode_userinfo(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn format_authority_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

async fn connect_via_http_proxy(
    proxy: &reqwest::Url,
    target_host: &str,
    target_port: u16,
) -> Result<tokio::net::TcpStream, tokio_tungstenite::tungstenite::Error> {
    let proxy_host = proxy
        .host_str()
        .ok_or_else(|| io_ws_error(std::io::ErrorKind::InvalidInput, "proxyURL missing host"))?
        .trim_matches(['[', ']']);
    let proxy_port = proxy.port_or_known_default().unwrap_or(80);
    let mut stream = tokio::net::TcpStream::connect((proxy_host, proxy_port))
        .await
        .map_err(|e| io_ws_error(e.kind(), format!("HTTP proxy TCP connect failed: {e}")))?;
    let _ = stream.set_nodelay(true);

    let authority = format_authority_host_port(target_host, target_port);
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if !proxy.username().is_empty() || proxy.password().is_some() {
        let user = percent_decode_userinfo(proxy.username());
        let pass = proxy
            .password()
            .map(percent_decode_userinfo)
            .unwrap_or_default();
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        req.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| io_ws_error(e.kind(), format!("HTTP proxy CONNECT write failed: {e}")))?;

    // Read byte-by-byte until `\r\n\r\n` so zero bytes past the HTTP response
    // boundary are over-read before TLS / WebSocket framing begins.
    let mut header_buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        if header_buf.len() >= MAX_PROXY_CONNECT_HEADER_BYTES {
            return Err(io_ws_error(
                std::io::ErrorKind::InvalidData,
                "HTTP proxy CONNECT response headers exceeded 16 KiB",
            ));
        }
        stream
            .read_exact(&mut byte)
            .await
            .map_err(|e| io_ws_error(e.kind(), format!("HTTP proxy CONNECT read failed: {e}")))?;
        header_buf.push(byte[0]);
        if header_buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let status_line = std::str::from_utf8(&header_buf)
        .ok()
        .and_then(|s| s.lines().next())
        .unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    if !(200..=299).contains(&status_code) {
        return Err(io_ws_error(
            std::io::ErrorKind::ConnectionRefused,
            format!("HTTP proxy CONNECT rejected with status {status_code}"),
        ));
    }
    Ok(stream)
}

async fn connect_via_socks5_proxy(
    proxy: &reqwest::Url,
    remote_dns: bool,
    target_host: &str,
    target_port: u16,
    resolve_ip: Option<IpAddr>,
) -> Result<tokio::net::TcpStream, tokio_tungstenite::tungstenite::Error> {
    let proxy_host = proxy
        .host_str()
        .ok_or_else(|| io_ws_error(std::io::ErrorKind::InvalidInput, "proxyURL missing host"))?
        .trim_matches(['[', ']']);
    let proxy_port = proxy.port().unwrap_or(1080);
    let mut stream = tokio::net::TcpStream::connect((proxy_host, proxy_port))
        .await
        .map_err(|e| io_ws_error(e.kind(), format!("SOCKS5 proxy TCP connect failed: {e}")))?;
    let _ = stream.set_nodelay(true);

    let has_auth = !proxy.username().is_empty() || proxy.password().is_some();
    if has_auth {
        stream.write_all(&[0x05, 0x02, 0x00, 0x02]).await
    } else {
        stream.write_all(&[0x05, 0x01, 0x00]).await
    }
    .map_err(|e| io_ws_error(e.kind(), format!("SOCKS5 greeting write failed: {e}")))?;

    let mut method_reply = [0u8; 2];
    stream
        .read_exact(&mut method_reply)
        .await
        .map_err(|e| io_ws_error(e.kind(), format!("SOCKS5 greeting read failed: {e}")))?;
    if method_reply[0] != 0x05 {
        return Err(io_ws_error(
            std::io::ErrorKind::InvalidData,
            "SOCKS5 proxy returned invalid version",
        ));
    }
    match method_reply[1] {
        0x00 => {}
        0x02 if has_auth => {
            let user = percent_decode_userinfo(proxy.username());
            let pass = proxy
                .password()
                .map(percent_decode_userinfo)
                .unwrap_or_default();
            if user.len() > 255 || pass.len() > 255 {
                return Err(io_ws_error(
                    std::io::ErrorKind::InvalidInput,
                    "SOCKS5 username/password exceeds 255 bytes",
                ));
            }
            let mut auth_req = Vec::with_capacity(3 + user.len() + pass.len());
            auth_req.push(0x01);
            auth_req.push(user.len() as u8);
            auth_req.extend_from_slice(user.as_bytes());
            auth_req.push(pass.len() as u8);
            auth_req.extend_from_slice(pass.as_bytes());
            stream
                .write_all(&auth_req)
                .await
                .map_err(|e| io_ws_error(e.kind(), format!("SOCKS5 auth write failed: {e}")))?;
            let mut auth_reply = [0u8; 2];
            stream
                .read_exact(&mut auth_reply)
                .await
                .map_err(|e| io_ws_error(e.kind(), format!("SOCKS5 auth read failed: {e}")))?;
            if auth_reply[1] != 0x00 {
                return Err(io_ws_error(
                    std::io::ErrorKind::PermissionDenied,
                    "SOCKS5 proxy authentication failed",
                ));
            }
        }
        _ => {
            return Err(io_ws_error(
                std::io::ErrorKind::PermissionDenied,
                "SOCKS5 proxy rejected authentication method",
            ));
        }
    }

    let resolved_ip = if let Some(ip) = resolve_ip {
        Some(ip)
    } else if let Ok(ip) = target_host.trim_matches(['[', ']']).parse::<IpAddr>() {
        Some(ip)
    } else if !remote_dns {
        let mut addrs = tokio::net::lookup_host((target_host, target_port))
            .await
            .map_err(|e| io_ws_error(e.kind(), format!("SOCKS5 local DNS resolve failed: {e}")))?;
        Some(
            addrs
                .next()
                .ok_or_else(|| {
                    io_ws_error(
                        std::io::ErrorKind::NotFound,
                        "SOCKS5 local DNS resolve returned no addresses",
                    )
                })?
                .ip(),
        )
    } else {
        None
    };

    let mut req = vec![0x05, 0x01, 0x00];
    match resolved_ip {
        Some(IpAddr::V4(v4)) => {
            req.push(0x01);
            req.extend_from_slice(&v4.octets());
        }
        Some(IpAddr::V6(v6)) => {
            req.push(0x04);
            req.extend_from_slice(&v6.octets());
        }
        None => {
            let domain = target_host.as_bytes();
            if domain.len() > 255 {
                return Err(io_ws_error(
                    std::io::ErrorKind::InvalidInput,
                    "SOCKS5H target host exceeds 255 bytes",
                ));
            }
            req.push(0x03);
            req.push(domain.len() as u8);
            req.extend_from_slice(domain);
        }
    }
    req.extend_from_slice(&target_port.to_be_bytes());
    stream
        .write_all(&req)
        .await
        .map_err(|e| io_ws_error(e.kind(), format!("SOCKS5 CONNECT write failed: {e}")))?;

    let mut reply_head = [0u8; 4];
    stream
        .read_exact(&mut reply_head)
        .await
        .map_err(|e| io_ws_error(e.kind(), format!("SOCKS5 CONNECT read failed: {e}")))?;
    if reply_head[0] != 0x05 || reply_head[1] != 0x00 {
        return Err(io_ws_error(
            std::io::ErrorKind::ConnectionRefused,
            format!("SOCKS5 CONNECT failed with reply code {}", reply_head[1]),
        ));
    }
    match reply_head[3] {
        0x01 => {
            let mut skip = [0u8; 6];
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| io_ws_error(e.kind(), format!("SOCKS5 reply drain failed: {e}")))?;
        }
        0x04 => {
            let mut skip = [0u8; 18];
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| io_ws_error(e.kind(), format!("SOCKS5 reply drain failed: {e}")))?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .await
                .map_err(|e| io_ws_error(e.kind(), format!("SOCKS5 reply drain failed: {e}")))?;
            let mut skip = vec![0u8; len[0] as usize + 2];
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| io_ws_error(e.kind(), format!("SOCKS5 reply drain failed: {e}")))?;
        }
        _ => {
            return Err(io_ws_error(
                std::io::ErrorKind::InvalidData,
                "SOCKS5 proxy returned unsupported address type",
            ));
        }
    }
    Ok(stream)
}

async fn connect_upstream_websocket(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
    proxy_url: &str,
    resolve_ip: &str,
    policy: &sumpter_core::request_policy::WebSocketPolicy,
) -> Result<
    (
        NativeWebSocket,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ),
    tokio_tungstenite::tungstenite::Error,
> {
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_frame_size(Some(policy.max_frame_mib as usize * crate::ingress::MIB))
        .max_message_size(Some(policy.max_message_mib as usize * crate::ingress::MIB));
    let proxy_trimmed = proxy_url.trim();
    if !proxy_trimmed.is_empty() {
        let proxy = reqwest::Url::parse(proxy_trimmed).map_err(|_| {
            io_ws_error(
                std::io::ErrorKind::InvalidInput,
                "invalid endpoint proxyURL",
            )
        })?;
        let uri = request.uri();
        let target_host = uri
            .host()
            .ok_or_else(|| {
                io_ws_error(
                    std::io::ErrorKind::InvalidInput,
                    "upstream websocket URL has no host",
                )
            })?
            .trim_matches(['[', ']'])
            .to_string();
        let target_port = uri.port_u16().unwrap_or_else(|| {
            if uri.scheme_str() == Some("wss") {
                443
            } else {
                80
            }
        });
        let parsed_resolve_ip = if resolve_ip.trim().is_empty() {
            None
        } else {
            Some(resolve_ip.trim().parse::<IpAddr>().map_err(|error| {
                io_ws_error(std::io::ErrorKind::InvalidInput, error.to_string())
            })?)
        };
        let stream = match proxy.scheme() {
            "http" => {
                let connect_host = parsed_resolve_ip
                    .map(|ip| ip.to_string())
                    .unwrap_or_else(|| target_host.clone());
                connect_via_http_proxy(&proxy, &connect_host, target_port).await?
            }
            "socks5" => {
                connect_via_socks5_proxy(
                    &proxy,
                    false,
                    &target_host,
                    target_port,
                    parsed_resolve_ip,
                )
                .await?
            }
            "socks5h" => {
                connect_via_socks5_proxy(&proxy, true, &target_host, target_port, parsed_resolve_ip)
                    .await?
            }
            "https" => {
                return Err(io_ws_error(
                    std::io::ErrorKind::Unsupported,
                    "https:// proxyURL is not supported for WebSocket tunneling; use http://, socks5://, or socks5h://",
                ));
            }
            _ => {
                return Err(io_ws_error(
                    std::io::ErrorKind::InvalidInput,
                    "unsupported endpoint proxyURL scheme for WebSocket",
                ));
            }
        };
        return tokio_tungstenite::client_async_tls_with_config(
            request,
            stream,
            Some(config),
            None,
        )
        .await;
    }
    if resolve_ip.trim().is_empty() {
        return tokio_tungstenite::connect_async_with_config(request, Some(config), true).await;
    }
    let ip = resolve_ip.trim().parse::<IpAddr>().map_err(|error| {
        tokio_tungstenite::tungstenite::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            error,
        ))
    })?;
    let uri = request.uri();
    uri.host().ok_or_else(|| {
        tokio_tungstenite::tungstenite::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "upstream websocket URL has no host",
        ))
    })?;
    let port = uri.port_u16().unwrap_or_else(|| {
        if uri.scheme_str() == Some("wss") {
            443
        } else {
            80
        }
    });
    let socket = tokio::net::TcpStream::connect(SocketAddr::new(ip, port))
        .await
        .map_err(tokio_tungstenite::tungstenite::Error::Io)?;
    let _ = socket.set_nodelay(true);
    tokio_tungstenite::client_async_tls_with_config(request, socket, Some(config), None).await
}

pub(super) type NativeWebSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A Realtime/Live upstream connection that has completed its handshake.
/// Adapters hold the downstream upgrade until this value is ready, matching
/// CPA's behavior for upstream 401/404/429 responses.
pub struct PreparedWebSocket {
    policy: sumpter_core::request_policy::WebSocketPolicy,
    _permit: crate::ingress::Lease,
    connection: ConnectedWebSocket,
    context: WebSocketEventContext,
}

impl PreparedWebSocket {
    pub fn max_frame_bytes(&self) -> usize {
        self.policy.max_frame_mib as usize * crate::ingress::MIB
    }
    pub fn max_message_bytes(&self) -> usize {
        self.policy.max_message_mib as usize * crate::ingress::MIB
    }
}

struct ConnectedWebSocket {
    upstream: Option<NativeWebSocket>,
    endpoint: PlannedEndpoint,
    attempt_count: u64,
    failover: bool,
    handshake_ttfb_ms: i64,
}

#[derive(Debug)]
pub struct WebSocketPrepareError {
    status: u16,
    code: &'static str,
    message: String,
    attempts: u64,
    endpoint: Option<PlannedEndpoint>,
    ttfb_ms: Option<i64>,
    retry_after_seconds: Option<f64>,
}

impl WebSocketPrepareError {
    fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            attempts: 0,
            endpoint: None,
            ttfb_ms: None,
            retry_after_seconds: None,
        }
    }

    fn with_attempt(
        mut self,
        endpoint: &PlannedEndpoint,
        attempts: u64,
        ttfb_ms: Option<i64>,
        retry_after_seconds: Option<f64>,
    ) -> Self {
        self.attempts = attempts;
        self.endpoint = Some(endpoint.clone());
        self.ttfb_ms = ttfb_ms;
        self.retry_after_seconds = retry_after_seconds;
        self
    }

    pub fn status_code(&self) -> u16 {
        self.status
    }

    pub fn error_code(&self) -> &'static str {
        self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

pub fn websocket_prepare_error_response(error: &WebSocketPrepareError) -> Response {
    let status = StatusCode::from_u16(error.status_code()).unwrap_or(StatusCode::BAD_GATEWAY);
    let body = serde_json::to_vec(&json!({
        "error": error.error_code(),
        "message": error.message(),
    }))
    .unwrap_or_else(|_| b"{\"error\":\"upstream_error\"}".to_vec());
    let mut response = Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()));
    // A failed WebSocket upgrade has no `CompletionGuard`/normal HTTP retry
    // response path, so preserve the bounded provider hint here as well.  A
    // client that receives a 429/5xx during the handshake should observe the
    // same Retry-After contract as an ordinary request.
    if let Some(seconds) = error
        .retry_after_seconds
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
    {
        let delay = seconds.ceil().clamp(1.0, MAX_RETRY_AFTER_SECS) as u64;
        if let Ok(value) = HeaderValue::from_str(&delay.to_string()) {
            response.headers_mut().insert("retry-after", value);
        }
    }
    response
}

fn websocket_http_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    let connection_fields = crate::http_headers::connection_fields(headers);
    headers
        .iter()
        .filter(|(name, _)| {
            let lower = name.to_ascii_lowercase();
            !connection_fields.contains(&lower)
                && !crate::http_headers::is_hop_by_hop(&lower)
                && !crate::http_headers::is_proxy_or_browser_privacy_header(&lower)
                && !matches!(
                    lower.as_str(),
                    "host"
                        | "content-length"
                        | "accept-encoding"
                        | "sec-websocket-key"
                        | "sec-websocket-version"
                        | "sec-websocket-extensions"
                        | "sec-websocket-protocol"
                )
        })
        .cloned()
        .collect()
}

/// 过滤 `Sec-WebSocket-Protocol` 中的浏览器内嵌凭据子协议（如 `openai-insecure-api-key.<token>`），
/// 防止客户端发给 Sumpter 的本地令牌随子协议透传给上游（支持 RFC 6455 多行同名头）。
fn sanitize_websocket_subprotocols(headers: &[(String, String)]) -> Option<String> {
    let kept: Vec<&str> = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-protocol"))
        .flat_map(|(_, value)| value.split(','))
        .map(str::trim)
        .filter(|token| {
            !token.is_empty()
                && !token
                    .to_ascii_lowercase()
                    .starts_with("openai-insecure-api-key.")
        })
        .collect();
    (!kept.is_empty()).then(|| kept.join(", "))
}

/// Headers copied to a native upstream WebSocket.  Downstream listener
/// credentials must never be forwarded, and provider auth is injected from
/// the selected endpoint below; omitting them also prevents duplicate
/// `Authorization` headers when the client used the same name for both hops.
pub(super) fn websocket_upstream_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    let safe_headers = crate::http_headers::without_admin_cookie(headers);
    let headers = safe_headers.as_slice();
    let mut forwarded = websocket_http_headers(headers);
    // Subprotocol is part of the WebSocket handshake contract (Realtime
    // providers may use it for version negotiation), unlike the hop-by-hop
    // transport headers removed above.
    if let Some(protocol) = sanitize_websocket_subprotocols(headers) {
        forwarded.push(("sec-websocket-protocol".into(), protocol));
    }
    forwarded
        .into_iter()
        .filter(|(name, _)| !request_build::is_private_inbound_header(name))
        .collect()
}

pub(super) fn websocket_url(base_url: &str, path_and_query: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(base_url).ok()?;
    let scheme = match parsed.scheme() {
        "http" => "ws",
        "https" => "wss",
        "ws" | "wss" => parsed.scheme(),
        _ => return None,
    };
    let host = parsed.host_str()?;
    let port = parsed
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    let path = if is_gemini_live_path(path_without_query(path_and_query)) {
        request_build::gemini_resource_path(parsed.path(), path_and_query)
    } else {
        request_build::realtime_resource_path(parsed.path(), path_and_query)
    };
    Some(format!("{scheme}://{host}{port}{path}"))
}
impl Engine {
    /// Realtime accepts the short-lived `ek_…` key returned by
    /// `/v1/realtime/client_secrets` in addition to the listener token.
    pub fn authorize_realtime_websocket(
        &self,
        remote: Option<IpAddr>,
        headers: &[(String, String)],
    ) -> bool {
        self.authorize_websocket_with_ephemeral(remote, headers, true)
    }

    fn authorize_websocket_with_ephemeral(
        &self,
        remote: Option<IpAddr>,
        headers: &[(String, String)],
        allow_ephemeral: bool,
    ) -> bool {
        if self.runtime_database_issue().is_some() {
            return false;
        }
        let config = self.config();
        access::is_allowed(
            remote.map(|ip| ip.to_string()).as_deref(),
            &config.listener.allowed_cidrs,
        ) && (!config.listener.has_inbound_auth()
            || super::context::inbound_auth_ok_ws(headers, &config.listener)
            || (allow_ephemeral && self.realtime_client_secret_authorized(headers)))
    }

    /// WebSocket 事件的客户端 IP,与 HTTP 入口同一解析规则;握手鉴权仍用 `remote`。
    fn websocket_source_ip(
        &self,
        remote: Option<IpAddr>,
        headers: &[(String, String)],
    ) -> Option<String> {
        access::resolve_client_ip_text(remote, headers, &self.config().listener.trusted_proxy_cidrs)
    }

    fn record_websocket_prepare_failure(
        &self,
        context: &WebSocketEventContext,
        error: &WebSocketPrepareError,
    ) {
        let status = if error.status == 0 {
            502
        } else {
            i64::from(error.status)
        };
        // Local route/session rejection has no upstream HTTP response. Keep
        // it distinct from both provider rejection and transport failure.
        let attempted = error.endpoint.is_some();
        let upstream_status = if attempted {
            i64::from(error.status)
        } else {
            0
        };
        let mut failure = if !attempted {
            FailureInfo {
                kind: RuntimeFailureKind::ClientRequestRejected,
                phase: RuntimeFailurePhase::BeforeResponse,
                detail: Some(error.message.clone()),
                timeout_ms: None,
                upstream_status_code: None,
                upstream_request_id: None,
                retry_after_seconds: None,
            }
        } else if error.status > 0 {
            FailureInfo::upstream_http(error.status, None)
        } else {
            FailureInfo {
                kind: RuntimeFailureKind::ConnectionFailed,
                phase: RuntimeFailurePhase::BeforeResponse,
                detail: Some(error.message.clone()),
                timeout_ms: None,
                upstream_status_code: None,
                upstream_request_id: None,
                retry_after_seconds: error.retry_after_seconds,
            }
        };
        failure.detail = Some(error.message.clone());
        failure.retry_after_seconds = error.retry_after_seconds;
        let trace = websocket_trace(
            upstream_status,
            context.client_upgraded.then_some(101),
            if attempted {
                "upstream_handshake"
            } else {
                "local_rejection"
            },
            context.first_message_wait_ms,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
            false,
            error.attempts,
        );
        let endpoint = error.endpoint.as_ref();
        let mut client = websocket_client_event(
            context,
            endpoint,
            if context.client_upgraded { 101 } else { status },
            error.attempts > 1,
            Some(trace.clone()),
            Some(&failure),
        );
        client.message = Some(error.message.clone());
        // Keep the client-side latency distinct from an upstream attempt's
        // TTFB.  When the provider returned an HTTP response, the attempt
        // TTFB is the best bounded handshake signal available; when the
        // connection failed before response headers it must remain unknown.
        client.ttfb_ms = error.ttfb_ms;
        self.complete_client(client, Some(error.message.clone()));
        if let Some(endpoint) = endpoint {
            let upstream_duration = error.ttfb_ms.unwrap_or_else(|| {
                context.started.elapsed().as_millis().min(i64::MAX as u128) as i64
            });
            let mut upstream = self.upstream_event(
                endpoint,
                upstream_status,
                upstream_duration,
                error.attempts > 1,
                Some("websocket handshake failed".into()),
                RequestPurpose::Standard,
                context.client_kind,
                &context.request_id,
            );
            upstream.codex_metadata = context.codex_metadata.clone();
            upstream.client_declared = context.client_declared.clone();
            upstream.session_id = context.session_id.clone();
            upstream.grok_metadata = context.grok_metadata.clone();
            upstream.request_method = Some("GET".into());
            upstream.request_path = Some(context.request_path.clone());
            upstream.route_intent = Some(context.route_intent.clone());
            upstream.source_ip = context.source_ip.clone();
            upstream.inbound_token = context.inbound_token.clone();
            upstream.client_model = Some(context.model.clone());
            upstream.transport = Some(sumpter_core::events::RuntimeTransport::Websocket);
            upstream.effective_model = Some(context.model.clone());
            upstream.ttfb_ms = error.ttfb_ms;
            upstream.stream_trace = Some(trace);
            failure.apply_to(&mut upstream);
            self.complete_upstream(upstream);
        }
    }

    fn record_websocket_completion(
        &self,
        context: &WebSocketEventContext,
        connection: &ConnectedWebSocket,
        metrics: &WebSocketRelayMetrics,
    ) {
        let status = 101_i64;
        let mut trace = websocket_trace(
            101,
            Some(101),
            "relay",
            context.first_message_wait_ms,
            metrics.bytes_sent,
            metrics.bytes_received,
            metrics.client_message_count,
            metrics.upstream_message_count,
            metrics.client_close_code,
            metrics.upstream_close_code,
            metrics.closed_by.clone(),
            metrics.relay_error.clone(),
            metrics.abnormal_close,
            connection.attempt_count,
        );
        if let Some(trace) = trace.websocket_trace.as_mut() {
            trace.transport_error_kind = metrics.transport_error_kind.clone();
            trace.last_event_type = metrics.last_event_type.clone();
            trace.idle_timeout_ms = metrics.idle_timeout_ms;
        }
        let upstream_closed_with_active_request = metrics.closed_by.as_deref() == Some("upstream")
            && metrics.requests.has_unfinished_requests();
        // Realtime retains its connection-level close diagnostics.
        let cancelled = !metrics.failed && metrics.closed_by.as_deref() == Some("client");
        let transport_failure = metrics.failed;
        let failure =
            (transport_failure || cancelled || upstream_closed_with_active_request).then(|| {
                FailureInfo {
                    kind: if cancelled {
                        RuntimeFailureKind::ClientCancelled
                    } else if metrics.idle_timeout_ms.is_some() {
                        RuntimeFailureKind::StreamIdleTimeout
                    } else {
                        RuntimeFailureKind::StreamInterrupted
                    },
                    phase: RuntimeFailurePhase::ResponseStream,
                    detail: Some(
                        if cancelled {
                            "client_closed_websocket"
                        } else if upstream_closed_with_active_request {
                            "upstream_closed_before_response_terminal"
                        } else {
                            "websocket relay interrupted"
                        }
                        .into(),
                    ),
                    timeout_ms: metrics.idle_timeout_ms,
                    upstream_status_code: Some(status),
                    upstream_request_id: None,
                    retry_after_seconds: None,
                }
            });
        let mut upstream = self.upstream_event(
            &connection.endpoint,
            status,
            metrics.duration_ms,
            connection.failover,
            Some("websocket relay".into()),
            RequestPurpose::Standard,
            context.client_kind,
            &context.request_id,
        );
        upstream.codex_metadata = context.codex_metadata.clone();
        upstream.client_declared = context.client_declared.clone();
        upstream.session_id = context.session_id.clone();
        upstream.grok_metadata = context.grok_metadata.clone();
        upstream.request_method = Some("GET".into());
        upstream.request_path = Some(context.request_path.clone());
        upstream.route_intent = Some(context.route_intent.clone());
        upstream.source_ip = context.source_ip.clone();
        upstream.inbound_token = context.inbound_token.clone();
        upstream.client_model = Some(context.model.clone());
        upstream.transport = Some(sumpter_core::events::RuntimeTransport::Websocket);
        upstream.effective_model = Some(context.model.clone());
        upstream.ttfb_ms = Some(connection.handshake_ttfb_ms);
        upstream.stream_trace = Some(trace.clone());
        if let Some(failure) = &failure {
            failure.apply_to(&mut upstream);
        } else {
            upstream.outcome = Some(RuntimeEventOutcome::Succeeded);
        }
        if cancelled {
            upstream.outcome = Some(RuntimeEventOutcome::Cancelled);
        }
        self.complete_upstream(upstream);

        let mut client = websocket_client_event(
            context,
            Some(&connection.endpoint),
            status,
            connection.failover,
            Some(trace),
            failure.as_ref(),
        );
        // Client time includes upstream handshake.
        client.duration_ms = context.started.elapsed().as_millis().min(i64::MAX as u128) as i64;
        client.ttfb_ms = Some(connection.handshake_ttfb_ms);
        client.outcome = Some(if cancelled {
            RuntimeEventOutcome::Cancelled
        } else if transport_failure || upstream_closed_with_active_request {
            RuntimeEventOutcome::Failed
        } else {
            RuntimeEventOutcome::Succeeded
        });
        self.complete_client(
            client,
            failure
                .as_ref()
                .filter(|_| !cancelled)
                .and_then(|failure| failure.detail.clone()),
        );
    }

    /// Dial a standard Realtime/Live upstream before the adapter sends the
    /// downstream 101 response. Responses upgrades never enter this path.
    #[allow(clippy::result_large_err)]
    pub async fn prepare_realtime_websocket(
        &self,
        remote: Option<IpAddr>,
        path_and_query: &str,
        headers: &[(String, String)],
    ) -> Result<PreparedWebSocket, WebSocketPrepareError> {
        let started = Instant::now();
        let path = path_without_query(path_and_query);
        let gemini = is_gemini_live_path(path);
        if !is_realtime_http_path(path) && !gemini {
            let error = WebSocketPrepareError::new(
                400,
                "invalid_request",
                "websocket path is not a Realtime endpoint",
            );
            self.record_rejected_websocket(
                remote,
                path_and_query,
                headers,
                error.status,
                error.message(),
            );
            return Err(error);
        }
        if gemini
            && path_and_query
                .split_once('?')
                .is_some_and(|(_, query)| decoded_query_value(query, "key").is_some())
        {
            return Err(WebSocketPrepareError::new(
                400,
                "invalid_request",
                "use x-goog-api-key or Bearer for inbound authentication, not a query key",
            ));
        }
        if let Err(error) = validate_realtime_call_target(path_and_query) {
            let (status, code, message) = realtime_call_path_error(error);
            let prepared = WebSocketPrepareError::new(status.as_u16(), code, message);
            self.record_rejected_websocket(
                remote,
                path_and_query,
                headers,
                prepared.status,
                message,
            );
            return Err(prepared);
        }
        let sideband_model = self
            .live_session_model(path_and_query)
            .flatten()
            .filter(|model| !model.trim().is_empty());
        let query_model = path_and_query
            .split_once('?')
            .and_then(|(_, query)| decoded_query_value(query, "model"))
            .filter(|model| !model.trim().is_empty());
        let secret_model = self.realtime_client_secret_model(headers);
        let client_kind = detect_client_kind(headers, true);
        let intent = classify_realtime_intent(
            "GET",
            path_and_query,
            query_model.as_deref(),
            sideband_model.as_deref(),
            secret_model.as_deref(),
            client_kind,
            false,
        );
        let model = if gemini {
            sumpter_core::routing::RESOURCE_ROUTING_MODEL.to_string()
        } else {
            resolve_realtime_route_model(
                &self.config(),
                "GET",
                path_and_query,
                query_model,
                sideband_model,
                secret_model,
                intent,
            )
        };
        let request = match RoutingRequest::from_value(&json!({"model": model})) {
            Some(request) => request,
            None => {
                let error =
                    WebSocketPrepareError::new(400, "invalid_request", "invalid websocket model");
                self.record_rejected_websocket(
                    remote,
                    path_and_query,
                    headers,
                    error.status,
                    error.message(),
                );
                return Err(error);
            }
        };
        let mut context = websocket_event_context(
            self.websocket_source_ip(remote, headers),
            path_and_query,
            headers,
            &request.model,
            intent,
            started,
        );
        context.inbound_token =
            super::context::matched_inbound_token(headers, &self.config().listener)
                .or_else(|| self.realtime_client_secret_inbound_token(headers));
        context.attribution = sumpter_core::client_attribution::observe_configured(
            "GET",
            path,
            headers,
            None,
            &self.config().listener.client_identity,
            context.inbound_token.as_ref(),
        );
        context.session_id = super::context::observed_session_id(headers).or_else(|| {
            context
                .attribution
                .attribution
                .identity
                .as_ref()
                .and_then(|i| i.session_id.clone())
        });
        let policy = self.config().request_policy.websocket.clone();
        let permit = self.inner.ingress.websocket.acquire(1).map_err(|_| {
            let mut error = WebSocketPrepareError::new(
                429,
                "websocket_capacity_exhausted",
                "too many active WebSocket connections",
            );
            error.retry_after_seconds = Some(1.0);
            self.record_websocket_prepare_failure(&context, &error);
            error
        })?;
        match self
            .connect_native_websocket(path, path_and_query, headers, &request, &policy)
            .await
        {
            Ok(connection) => Ok(PreparedWebSocket {
                policy,
                _permit: permit,
                connection,
                context,
            }),
            Err(mut error) => {
                self.record_websocket_prepare_failure(&context, &error);
                let cfg = self.config();
                let is_local_quota = matches!(
                    error.error_code(),
                    "rate_limit_exceeded"
                        | "daily_request_quota_exceeded"
                        | "daily_token_quota_exceeded"
                        | "websocket_limit_reached"
                );
                if !is_local_quota && !cfg.retry.pass_through_retry_delay {
                    error.retry_after_seconds = None;
                } else if let Some(seconds) = error.retry_after_seconds.as_mut() {
                    let cap = cfg
                        .request_policy
                        .effective_client_retry_after_cap(MAX_RETRY_AFTER_SECS);
                    *seconds = seconds.min(cap);
                }
                Err(error)
            }
        }
    }

    /// Relay an already-handshaken upstream after the adapter completes the
    /// downstream upgrade.
    pub async fn handle_prepared_websocket(
        &self,
        socket: WebSocket,
        remote: Option<IpAddr>,
        prepared: PreparedWebSocket,
    ) {
        self.handle_prepared_websocket_with_shutdown(
            socket,
            remote,
            prepared,
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
    }

    pub async fn handle_prepared_websocket_with_shutdown(
        &self,
        socket: WebSocket,
        remote: Option<IpAddr>,
        prepared: PreparedWebSocket,
        shutdown: tokio_util::sync::CancellationToken,
    ) {
        self.handle_prepared_websocket_with_graceful_shutdown(
            socket,
            remote,
            prepared,
            tokio_util::sync::CancellationToken::new(),
            shutdown,
        )
        .await;
    }

    pub async fn handle_prepared_websocket_with_graceful_shutdown(
        &self,
        socket: WebSocket,
        remote: Option<IpAddr>,
        prepared: PreparedWebSocket,
        graceful_shutdown: tokio_util::sync::CancellationToken,
        force_shutdown: tokio_util::sync::CancellationToken,
    ) {
        let mut connection = prepared.connection;
        let upstream = connection
            .upstream
            .take()
            .expect("prepared websocket owns an upstream connection");
        let metrics = relay_native_websocket_with_graceful(
            socket,
            upstream,
            graceful_shutdown,
            force_shutdown,
            self.websocket_idle_timeout(),
            Duration::from_secs(prepared.policy.first_message_timeout_seconds.into()),
        )
        .await;
        self.record_websocket_completion(&prepared.context, &connection, &metrics);
        let _ = remote;
    }

    fn websocket_idle_timeout(&self) -> Option<Duration> {
        self.config()
            .retry
            .stream_idle_timeout_seconds
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
    }

    #[allow(clippy::result_large_err)]
    async fn connect_native_websocket(
        &self,
        path: &str,
        path_and_query: &str,
        headers: &[(String, String)],
        request: &RoutingRequest,
        policy: &sumpter_core::request_policy::WebSocketPolicy,
    ) -> Result<ConnectedWebSocket, WebSocketPrepareError> {
        if let Err(error) = validate_realtime_call_target(path_and_query) {
            let (status, code, message) = realtime_call_path_error(error);
            return Err(WebSocketPrepareError::new(status.as_u16(), code, message));
        }
        if matches!(self.live_session_endpoint(path_and_query), Some(None)) {
            return Err(WebSocketPrepareError::new(
                if is_codex_live_sideband_target(path_and_query) {
                    410
                } else {
                    404
                },
                if is_codex_live_sideband_target(path_and_query) {
                    "live_session_expired"
                } else {
                    "realtime_call_not_found"
                },
                "Realtime session is unknown or expired",
            ));
        }
        let config = self.config();
        let gemini = is_gemini_live_path(path);
        let mut plan = match if gemini {
            RoutePlanner::plan_for_gemini_resource(
                &config,
                header_value(headers, "x-sumpter-endpoint-id"),
                Some(sumpter_core::capability::ModelCapability::Live),
                None,
            )
        } else if is_realtime_http_path(path) {
            RoutePlanner::plan_for_capability(
                request,
                &config,
                ProviderProtocol::OpenAI,
                sumpter_core::capability::ModelCapability::Live,
            )
        } else {
            RoutePlanner::plan_for_passthrough(request, &config, ProviderProtocol::OpenAI)
        } {
            Ok(plan) => plan,
            Err(error) => {
                return Err(WebSocketPrepareError::new(
                    if is_codex_live_family_path(path) {
                        503
                    } else {
                        400
                    },
                    if is_codex_live_family_path(path) {
                        "no_live_provider"
                    } else {
                        "invalid_request"
                    },
                    error.to_string(),
                ));
            }
        };
        // Anthropic endpoints cannot speak the OpenAI Realtime/Quicksilver
        // wire protocol. Keep voice traffic on an explicitly capable endpoint.
        if is_realtime_http_path(path) {
            let client_kind = detect_client_kind(headers, true);
            let query_model = path_and_query
                .split_once('?')
                .and_then(|(_, query)| decoded_query_value(query, "model"));
            let sideband_model = self.live_session_model(path_and_query).flatten();
            let secret_model = self.realtime_client_secret_model(headers);
            let intent = classify_realtime_intent(
                "GET",
                path_and_query,
                query_model.as_deref(),
                sideband_model.as_deref(),
                secret_model.as_deref(),
                client_kind,
                false,
            );
            let codex_live = intent == RealtimeRouteIntent::CodexLive;
            plan.endpoints.retain(|endpoint| {
                endpoint.protocol != ProviderProtocol::Anthropic
                    && endpoint_supports_realtime_model(
                        &config,
                        &endpoint.endpoint_id,
                        &request.model,
                    )
                    && (!codex_live || endpoint_supports_codex_live(&config, &endpoint.endpoint_id))
            });
            if plan.endpoints.is_empty() {
                return Err(WebSocketPrepareError::new(
                    if codex_live { 503 } else { 400 },
                    if codex_live {
                        "no_live_provider"
                    } else {
                        "no_compatible_protocol"
                    },
                    "no Realtime-compatible Provider",
                ));
            }
        }
        if let Some(session) = self.live_session_endpoint(path_and_query) {
            match session {
                Some(endpoint_id) => {
                    plan.endpoints
                        .retain(|endpoint| endpoint.endpoint_id == endpoint_id);
                    if plan.endpoints.is_empty() {
                        return Err(WebSocketPrepareError::new(
                            if is_codex_live_sideband_target(path_and_query) {
                                410
                            } else {
                                404
                            },
                            if is_codex_live_sideband_target(path_and_query) {
                                "live_session_expired"
                            } else {
                                "realtime_call_not_found"
                            },
                            "Realtime session is no longer available on its originating endpoint",
                        ));
                    }
                }
                None => {
                    return Err(WebSocketPrepareError::new(
                        if is_codex_live_sideband_target(path_and_query) {
                            410
                        } else {
                            404
                        },
                        if is_codex_live_sideband_target(path_and_query) {
                            "live_session_expired"
                        } else {
                            "realtime_call_not_found"
                        },
                        "Realtime session is unknown or expired",
                    ));
                }
            }
        }
        if let Some(expected_model) = self.realtime_client_secret_model(headers)
            && !realtime_client_secret_models_match(&expected_model, &request.model)
        {
            return Err(WebSocketPrepareError::new(
                403,
                "realtime_client_secret_scope_mismatch",
                "Realtime client secret is not valid for the requested model",
            ));
        }
        if let Some(endpoint_id) = self.realtime_client_secret_endpoint(headers) {
            plan.endpoints
                .retain(|endpoint| endpoint.endpoint_id == endpoint_id);
            if plan.endpoints.is_empty() {
                return Err(WebSocketPrepareError::new(
                    403,
                    "realtime_client_secret_scope_mismatch",
                    "Realtime client secret is not valid for the requested endpoint",
                ));
            }
        }
        let session = self.realtime_client_secret_session(headers);
        let route_intent = classify_realtime_intent(
            "GET",
            path_and_query,
            path_and_query
                .split_once('?')
                .and_then(|(_, query)| decoded_query_value(query, "model"))
                .as_deref(),
            self.live_session_model(path_and_query).flatten().as_deref(),
            self.realtime_client_secret_model(headers).as_deref(),
            detect_client_kind(headers, true),
            false,
        );
        // 仅在 Sumpter 已登记该 client_secret 且非 CodexLive 路径时才将 ek_… 作为上游授权头透传，
        // 防止未登记的伪造 ek_ 覆盖 Provider API key 或误注入 CodexLive 连接。
        let ephemeral = (route_intent != RealtimeRouteIntent::CodexLive
            && !is_codex_live_family_path(path_without_query(path_and_query))
            && self.realtime_client_secret_authorized(headers))
        .then(|| realtime_ephemeral_token(headers))
        .flatten();
        let ordering_key = sticky::SessionKey {
            value: format!("websocket:{}", request.model),
            persistent: false,
        };
        if let Some(token) = super::context::matched_inbound_token_ws(headers, &config.listener)
            .or_else(|| self.realtime_client_secret_inbound_token(headers))
            && let Some(limits) = config.request_policy.inbound_tokens.get(&token.id)
        {
            let synthetic_resource = plan.effective_model.is_empty()
                || plan.effective_model == sumpter_core::routing::RESOURCE_ROUTING_MODEL;
            let effective_limits = if synthetic_resource && !limits.allowed_models.is_empty() {
                let mut cloned = limits.clone();
                cloned.allowed_models.clear();
                std::borrow::Cow::Owned(cloned)
            } else {
                std::borrow::Cow::Borrowed(limits)
            };
            if let Err(rejection) = self.inner.quota.check_and_record_request(
                &format!("token:{}", token.id),
                &plan.effective_model,
                effective_limits.as_ref(),
            ) {
                let mut err = WebSocketPrepareError::new(
                    rejection.status_code().as_u16(),
                    rejection.error_code(),
                    rejection.message(),
                );
                err.retry_after_seconds = rejection.retry_after_secs().map(|s| s as f64);
                return Err(err);
            }
        }
        let ordered = self.ordered_endpoint_candidates(&plan.endpoints, &ordering_key, true);
        let mut last_error = None;
        let mut attempt_count = 0_u64;
        for endpoint in &ordered {
            if let Some(quota) = config
                .request_policy
                .endpoints
                .get(&endpoint.endpoint_id)
                .map(|policy| &policy.quota)
                .filter(|quota| !quota.is_default())
                && let Err(rejection) = self.inner.quota.check_and_record_request(
                    &format!("endpoint:{}", endpoint.endpoint_id),
                    &endpoint.upstream_model,
                    quota,
                )
            {
                let mut err = WebSocketPrepareError::new(
                    rejection.status_code().as_u16(),
                    rejection.error_code(),
                    rejection.message(),
                )
                .with_attempt(
                    endpoint,
                    attempt_count,
                    None,
                    rejection.retry_after_secs().map(|s| s as f64),
                );
                err.retry_after_seconds = rejection.retry_after_secs().map(|s| s as f64);
                last_error = Some(err);
                continue;
            }
            attempt_count = attempt_count.saturating_add(1);
            let attempt_started = Instant::now();
            // avas/quicksilver query markers are WebRTC HTTP-only.  Forwarding
            // them on GET `/v1/realtime` makes OpenAI/CPA reply
            // `invalid_architecture` instead of opening a standard Realtime WS.
            let outbound_path_and_query = if gemini {
                path_and_query.to_string()
            } else {
                request_build::strip_codex_live_query(path_and_query)
            };
            let Some(url) = websocket_url(&endpoint.base_url, &outbound_path_and_query) else {
                let error = WebSocketPrepareError::new(
                    0,
                    "upstream_error",
                    "invalid realtime upstream URL",
                )
                .with_attempt(endpoint, attempt_count, None, None);
                last_error = Some(error);
                continue;
            };
            let url = if is_realtime_http_path(path)
                && route_intent == RealtimeRouteIntent::StandardRealtime
            {
                request_build::rewrite_realtime_model_query(
                    &url,
                    &request.model,
                    &endpoint.upstream_model,
                )
            } else {
                url
            };
            let endpoint_cfg = self.config().endpoint(&endpoint.endpoint_id).cloned();
            let api_key = endpoint_cfg
                .as_ref()
                .map(|ep| ep.api_key.clone())
                .unwrap_or_default();
            let proxy_url = endpoint_cfg
                .as_ref()
                .map(|ep| ep.proxy_url.clone())
                .unwrap_or_default();
            let custom_headers = endpoint_cfg
                .as_ref()
                .map(|ep| ep.custom_headers.clone())
                .unwrap_or_default();
            let mut upstream_request = match url
                .into_client_request()
                .map_err(|error| WebSocketPrepareError::new(0, "upstream_error", error.to_string()))
            {
                Ok(request) => request,
                Err(error) => {
                    last_error = Some(error.with_attempt(endpoint, attempt_count, None, None));
                    continue;
                }
            };
            let mut upstream_headers = websocket_upstream_headers(headers);
            upstream_headers.retain(|(name, _)| {
                !crate::http_headers::is_foreign_protocol_header(
                    &name.to_ascii_lowercase(),
                    endpoint.protocol,
                    false,
                )
            });
            let identity_config = self.config();
            if let Some(source) = identity_config
                .listener
                .client_identity
                .relay_endpoints
                .get(&endpoint.endpoint_id)
            {
                let token =
                    super::context::matched_inbound_token_ws(headers, &identity_config.listener)
                        .or_else(|| self.realtime_client_secret_inbound_token(headers));
                let observed = sumpter_core::client_attribution::observe_configured(
                    "GET",
                    path,
                    headers,
                    None,
                    &identity_config.listener.client_identity,
                    token.as_ref(),
                );
                super::context::append_forwarded_identity(
                    &mut upstream_headers,
                    &observed,
                    super::context::observed_session_id(headers),
                    source,
                );
            }
            request_build::apply_user_agent(
                &mut upstream_headers,
                &endpoint.user_agent,
                endpoint.protocol,
                true,
            );
            for (name, value) in upstream_headers {
                if route_intent == RealtimeRouteIntent::StandardRealtime
                    && name.eq_ignore_ascii_case("openai-alpha")
                {
                    continue;
                }
                if let Ok(name) = http::header::HeaderName::from_bytes(name.as_bytes())
                    && let Ok(value) = http::header::HeaderValue::from_str(&value)
                {
                    upstream_request.headers_mut().append(name, value);
                }
            }
            if route_intent == RealtimeRouteIntent::CodexLive {
                // Match CPA's Live protocol identity even when the client did
                // not include the optional headers.  This is scoped to the
                // classified Live connection; standard Realtime remains free
                // of the Quicksilver alpha marker.
                upstream_request.headers_mut().insert(
                    http::header::HeaderName::from_static("originator"),
                    http::header::HeaderValue::from_static("Codex Desktop"),
                );
                upstream_request.headers_mut().insert(
                    http::header::HeaderName::from_static("openai-alpha"),
                    http::header::HeaderValue::from_static("quicksilver=v2"),
                );
            }
            let provider_headers = if gemini {
                request_build::auth_headers_for_target(&api_key, ProviderProtocol::Gemini, None)
            } else {
                ephemeral
                    .as_deref()
                    .map(|token| vec![("authorization", format!("Bearer {token}"))])
                    .unwrap_or_else(|| {
                        request_build::auth_headers_for_target(
                            &api_key,
                            endpoint.protocol,
                            Some(request_build::PassthroughKind::Realtime),
                        )
                    })
            };
            for (name, value) in &custom_headers {
                let key = name.trim();
                let val = value.trim();
                if sumpter_core::config::is_forbidden_custom_header(key)
                    || !sumpter_core::config::is_valid_http_header_name(key)
                    || !sumpter_core::config::is_valid_http_header_value(val)
                {
                    continue;
                }
                if let (Ok(name), Ok(value)) = (
                    http::header::HeaderName::from_bytes(key.as_bytes()),
                    http::header::HeaderValue::from_str(val),
                ) {
                    upstream_request.headers_mut().insert(name, value);
                }
            }
            for (name, value) in provider_headers {
                if let Ok(name) = http::header::HeaderName::from_bytes(name.as_bytes())
                    && let Ok(value) = http::header::HeaderValue::from_str(&value)
                {
                    upstream_request.headers_mut().insert(name, value);
                }
            }
            let connect_result = tokio::time::timeout(
                Duration::from_secs_f64(REALTIME_WEBSOCKET_CONNECT_TIMEOUT_SECS),
                connect_upstream_websocket(
                    upstream_request,
                    &proxy_url,
                    &endpoint.resolve_ip,
                    policy,
                ),
            )
            .await;
            match connect_result {
                Ok(Ok((mut upstream, _))) => {
                    if let Some(session) = session.as_ref()
                        && let Err(error) = send_realtime_session_update(
                            &mut upstream,
                            session,
                            &endpoint.upstream_model,
                        )
                        .await
                    {
                        last_error = Some(
                            WebSocketPrepareError::new(
                                0,
                                "upstream_error",
                                format!("failed to apply Realtime session: {error}"),
                            )
                            .with_attempt(
                                endpoint,
                                attempt_count,
                                Some(attempt_started.elapsed().as_millis() as i64),
                                None,
                            ),
                        );
                        continue;
                    }
                    return Ok(ConnectedWebSocket {
                        upstream: Some(upstream),
                        endpoint: endpoint.clone(),
                        attempt_count,
                        failover: attempt_count > 1,
                        handshake_ttfb_ms: attempt_started.elapsed().as_millis() as i64,
                    });
                }
                Ok(Err(error)) => {
                    let (status, message) = websocket_connect_error(&error);
                    let retry_after = websocket_connect_retry_after(&error);
                    let prepared_error =
                        WebSocketPrepareError::new(status, "upstream_error", message).with_attempt(
                            endpoint,
                            attempt_count,
                            (status > 0).then(|| attempt_started.elapsed().as_millis() as i64),
                            retry_after,
                        );
                    if status > 0 && !RetryPolicy::is_endpoint_retryable_status(status) {
                        return Err(prepared_error);
                    }
                    last_error = Some(prepared_error);
                }
                Err(_) => {
                    last_error = Some(
                        WebSocketPrepareError::new(
                            0,
                            "upstream_error",
                            "upstream websocket connect timed out",
                        )
                        .with_attempt(endpoint, attempt_count, None, None),
                    );
                }
            }
        }
        let error = last_error.unwrap_or_else(|| {
            WebSocketPrepareError::new(0, "upstream_error", "upstream websocket unavailable")
        });
        Err(error)
    }
}
