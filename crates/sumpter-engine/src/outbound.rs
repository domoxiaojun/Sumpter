//! 出站传输层：按 Base URL 连接的 reqwest + rustls HTTP(S) 客户端。
//!
//! - 地址正常解析，Host、TLS SNI 和证书校验名均由 Base URL 决定。
//! - HTTP / HTTPS 由 Base URL 的 scheme 决定。
//! - 按入口 keepAlive 配置复用连接、**http1 only**(Swift 是手写 h1 栈,
//!   锁 h1 保行为一致)、**不跟随重定向**(3xx 原样透传)、**不走系统代理**、**不自动解压**。
//! - 超时归属:响应头截止由调用方传入(此处 timeout 包 connect+写+读头);
//!   流式块间空闲超时在引擎层逐 chunk 包。
//! - 取消:future drop 即撕连接(tokio 语义),对应 Swift 的 cancel → connectionFailed。

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt};

/// 传输错误分类 —— failover 判定依据,语义对齐 Swift `TransportError`。
#[derive(Debug, Clone, thiserror::Error)]
pub enum TransportError {
    /// 响应头截止超时(连接/写/读头整段)。
    #[error("timeout")]
    Timeout,
    /// 请求体分块上传停顿超时。
    #[error("upload stalled")]
    UploadStall,
    /// 连接建立/传输失败(含对端重置、取消)。
    #[error("connection failed: {0}")]
    ConnectionFailed(String),
    /// 无法构造请求或响应形状非法。
    #[error("invalid response: {0}")]
    InvalidResponse(String),
}

impl TransportError {
    /// 只把可能随网络/上游恢复而自愈的首响应前失败带入下一整轮。
    /// InvalidResponse 来自非法 URL/method/header 等确定性本地配置错误，重放无意义。
    pub fn is_retryable_before_response(&self) -> bool {
        matches!(
            self,
            Self::Timeout | Self::UploadStall | Self::ConnectionFailed(_)
        )
    }
}

#[derive(Debug, Clone)]
pub struct OutboundRequest {
    pub method: String,
    /// endpoint.baseURL(scheme/host/port/根路径来源)。
    pub base_url: String,
    /// 可选每入口出站代理 URL（支持 http/https/socks5/socks5h）。
    pub proxy_url: String,
    /// Optional fixed upstream address. The request URL remains on the base URL hostname.
    pub resolve_ip: String,
    /// 拼接好的路径+query(base path 与入站路径已去重斜杠)。
    pub path_and_query: String,
    /// 已构造完毕的出站 header(黑名单/强制项由引擎处理)。
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    /// 【实验】连接复用(Endpoint.keepAlive):false = 每请求新建连接。
    pub keep_alive: bool,
}

pub struct UpstreamResponse {
    pub status: u16,
    /// 响应头,key 已小写。
    pub headers: Vec<(String, String)>,
    pub stream: BoxStream<'static, Result<Bytes, TransportError>>,
}

#[async_trait::async_trait]
pub trait UpstreamTransport: Send + Sync {
    /// 发出请求并在拿到响应头后返回;body 以流暴露。
    /// `response_timeout` = 响应头截止(None 不限)。
    async fn send_streaming(
        &self,
        request: OutboundRequest,
        response_timeout: Option<Duration>,
    ) -> Result<UpstreamResponse, TransportError>;

    /// 附带分块上传停顿超时守卫的流式发送；外部/测试传输未覆写时退化为 `send_streaming`。
    async fn send_streaming_with_stall(
        &self,
        request: OutboundRequest,
        response_timeout: Option<Duration>,
        upload_stall_timeout: Option<Duration>,
    ) -> Result<UpstreamResponse, TransportError> {
        let _ = upload_stall_timeout;
        self.send_streaming(request, response_timeout).await
    }

    /// 配置变更（如代理凭据轮换）后清空缓存的专用出站客户端连接池。
    fn reset_cached_clients(&self) {}
}

/// 目标地址与端口来自 Base URL；缺省端口由 HTTP(S) scheme 决定。
pub struct ResolvedTarget {
    pub host: String,
    pub port: u16,
    pub url: reqwest::Url,
}

pub fn resolve_target(
    base_url: &str,
    path_and_query: &str,
) -> Result<ResolvedTarget, TransportError> {
    let parsed = reqwest::Url::parse(base_url)
        .map_err(|e| TransportError::InvalidResponse(format!("invalid base URL: {e}")))?;
    // 按 baseURL scheme 决定明文/TLS:http = 明文(本地 LLM/内网上游),https = TLS。
    // 【Rust 变更】Swift 老版恒 TLS;明文支持是用户点名的功能增强。
    let scheme = match parsed.scheme() {
        "http" => "http",
        "https" => "https",
        other => {
            return Err(TransportError::InvalidResponse(format!(
                "unsupported scheme: {other}"
            )));
        }
    };
    let host = parsed
        .host_str()
        .ok_or_else(|| TransportError::InvalidResponse("base URL has no host".into()))?
        .to_string();
    let port = parsed
        .port()
        .unwrap_or(if scheme == "http" { 80 } else { 443 });
    let url = reqwest::Url::parse(&format!("{scheme}://{host}:{port}{path_and_query}"))
        .map_err(|e| TransportError::InvalidResponse(format!("invalid outbound URL: {e}")))?;
    Ok(ResolvedTarget { host, port, url })
}

/// base path 与入站路径拼接,斜杠去重(对齐 Swift 路径拼接)。
pub fn join_paths(base_path: &str, inbound_path: &str) -> String {
    let base = base_path.trim_end_matches('/');
    if inbound_path.is_empty() {
        return if base.is_empty() {
            "/".into()
        } else {
            base.to_string()
        };
    }
    let inbound = if inbound_path.starts_with('/') {
        inbound_path.to_string()
    } else {
        format!("/{inbound_path}")
    };
    format!("{base}{inbound}")
}

const MAX_RESOLVE_IP_CLIENTS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const TCP_KEEPALIVE: Duration = Duration::from_secs(30);
const POOL_MAX_IDLE_PER_HOST: usize = 32;

type ResolveClientKey = (String, u16, bool, String, String);

#[derive(Default)]
struct ResolveClientCache {
    entries: HashMap<ResolveClientKey, reqwest::Client>,
    order: VecDeque<ResolveClientKey>,
}

impl ResolveClientCache {
    fn get_or_touch(&mut self, key: &ResolveClientKey) -> Option<reqwest::Client> {
        let client = self.entries.get(key)?.clone();
        if let Some(pos) = self.order.iter().position(|existing| existing == key) {
            self.order.remove(pos);
            self.order.push_back(key.clone());
        }
        Some(client)
    }

    fn insert(&mut self, key: ResolveClientKey, client: reqwest::Client) {
        if let Some(pos) = self.order.iter().position(|existing| existing == &key) {
            self.order.remove(pos);
        } else if self.entries.len() >= MAX_RESOLVE_IP_CLIENTS
            && let Some(evicted) = self.order.pop_front()
        {
            self.entries.remove(&evicted);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, client);
    }
}

pub struct ReqwestTransport {
    pooled_client: Mutex<Option<reqwest::Client>>,
    unpooled_client: Mutex<Option<reqwest::Client>>,
    clients: Mutex<ResolveClientCache>,
}

impl ReqwestTransport {
    pub fn new() -> Self {
        Self {
            pooled_client: Mutex::new(None),
            unpooled_client: Mutex::new(None),
            clients: Mutex::new(ResolveClientCache::default()),
        }
    }

    fn build_client(
        resolve: Option<(&str, u16, IpAddr)>,
        keep_alive: bool,
        proxy_url: Option<&str>,
    ) -> Result<reqwest::Client, TransportError> {
        let mut builder = reqwest::Client::builder()
            .use_rustls_tls()
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .tcp_keepalive(Some(TCP_KEEPALIVE))
            .tcp_nodelay(true)
            // The data plane relays response bytes and Content-Encoding as
            // received. Never let the HTTP client transparently decompress a
            // provider response after a caller explicitly requested it.
            .no_gzip()
            .no_brotli()
            .no_zstd();
        if let Some(proxy_url) = proxy_url {
            let proxy = reqwest::Proxy::all(proxy_url)
                .map_err(|_| TransportError::InvalidResponse("invalid endpoint proxyURL".into()))?;
            builder = builder.proxy(proxy);
        } else {
            builder = builder.no_proxy();
        }
        if let Some((host, port, ip)) = resolve {
            builder = builder.resolve(host, SocketAddr::new(ip, port));
        }
        builder = if keep_alive {
            builder
                .pool_max_idle_per_host(POOL_MAX_IDLE_PER_HOST)
                .pool_idle_timeout(Duration::from_secs(90))
        } else {
            builder.pool_max_idle_per_host(0)
        };
        builder
            .build()
            .map_err(|e| TransportError::ConnectionFailed(format!("client build: {e}")))
    }

    fn client_for(
        &self,
        host: &str,
        port: u16,
        keep_alive: bool,
        resolve_ip: &str,
        proxy_url: &str,
    ) -> Result<reqwest::Client, TransportError> {
        let trimmed_ip = resolve_ip.trim();
        let trimmed_proxy = proxy_url.trim();
        if trimmed_ip.is_empty() && trimmed_proxy.is_empty() {
            let slot = if keep_alive {
                &self.pooled_client
            } else {
                &self.unpooled_client
            };
            let mut guard = slot.lock().unwrap();
            if let Some(client) = guard.as_ref() {
                return Ok(client.clone());
            }
            let client = Self::build_client(None, keep_alive, None)?;
            *guard = Some(client.clone());
            return Ok(client);
        }

        let key: ResolveClientKey = (
            host.to_string(),
            port,
            keep_alive,
            trimmed_ip.to_string(),
            trimmed_proxy.to_string(),
        );
        if let Some(client) = self.clients.lock().unwrap().get_or_touch(&key) {
            return Ok(client);
        }
        let resolved = if trimmed_ip.is_empty() {
            None
        } else {
            let ip = trimmed_ip.parse::<IpAddr>().map_err(|_| {
                TransportError::InvalidResponse(format!("invalid resolve IP {resolve_ip}"))
            })?;
            Some((host, port, ip))
        };
        let proxy = (!trimmed_proxy.is_empty()).then_some(trimmed_proxy);
        let client = Self::build_client(resolved, keep_alive, proxy)?;
        self.clients.lock().unwrap().insert(key, client.clone());
        Ok(client)
    }
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        Self::new()
    }
}

const MAX_ERROR_CHAIN_CHARS: usize = 1_024;
const MAX_ERROR_CHAIN_DEPTH: usize = 8;
const UPLOAD_CHUNK_BYTES: usize = 64 * 1024;

struct ChunkedUploadStream {
    body: Bytes,
    offset: usize,
    chunk_size: usize,
    started: Arc<AtomicBool>,
    start_notify: Arc<tokio::sync::Notify>,
    progress: Arc<tokio::sync::Notify>,
    done: Arc<AtomicBool>,
}

struct UploadProgressHandles {
    started: Arc<AtomicBool>,
    start_notify: Arc<tokio::sync::Notify>,
    progress: Arc<tokio::sync::Notify>,
    done: Arc<AtomicBool>,
}

impl ChunkedUploadStream {
    fn new(body: Bytes, chunk_size: usize) -> (Self, UploadProgressHandles) {
        let started = Arc::new(AtomicBool::new(false));
        let start_notify = Arc::new(tokio::sync::Notify::new());
        let progress = Arc::new(tokio::sync::Notify::new());
        let done = Arc::new(AtomicBool::new(false));
        let stream = Self {
            body,
            offset: 0,
            chunk_size: chunk_size.max(1),
            started: started.clone(),
            start_notify: start_notify.clone(),
            progress: progress.clone(),
            done: done.clone(),
        };
        let handles = UploadProgressHandles {
            started,
            start_notify,
            progress,
            done,
        };
        (stream, handles)
    }
}

impl Stream for ChunkedUploadStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if !self.started.swap(true, Ordering::AcqRel) {
            self.start_notify.notify_waiters();
        }
        if self.offset >= self.body.len() {
            self.done.store(true, Ordering::Release);
            self.progress.notify_waiters();
            return Poll::Ready(None);
        }
        let end = self
            .offset
            .saturating_add(self.chunk_size)
            .min(self.body.len());
        let chunk = self.body.slice(self.offset..end);
        self.offset = end;
        self.progress.notify_one();
        if self.offset >= self.body.len() {
            self.done.store(true, Ordering::Release);
            self.progress.notify_waiters();
        }
        Poll::Ready(Some(Ok(chunk)))
    }
}

/// reqwest 的顶层 Display 往往只有 `error sending request for url (...)`，真正的
/// TCP/TLS/EOF 原因在 source chain 里。URL 先由 `without_url` 移除，避免 query 中的
/// 临时签名进入 stats/admin UI；错误链再做深度和长度上限。
fn bounded_error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = Vec::new();
    let mut current = Some(error);
    while let Some(item) = current.take() {
        let rendered = item
            .to_string()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !rendered.is_empty() && parts.last() != Some(&rendered) {
            parts.push(rendered);
        }
        if parts.len() >= MAX_ERROR_CHAIN_DEPTH {
            break;
        }
        current = item.source();
    }
    let joined = sumpter_core::config::redact_url_userinfo_in_text(&parts.join(": "));
    if joined.chars().count() <= MAX_ERROR_CHAIN_CHARS {
        joined
    } else {
        let mut truncated: String = joined.chars().take(MAX_ERROR_CHAIN_CHARS - 1).collect();
        truncated.push('…');
        truncated
    }
}

fn classify(e: reqwest::Error) -> TransportError {
    let is_timeout = e.is_timeout();
    let sanitized = e.without_url();
    if is_timeout {
        TransportError::Timeout
    } else {
        TransportError::ConnectionFailed(bounded_error_chain(&sanitized))
    }
}

impl ReqwestTransport {
    async fn send_streaming_inner(
        &self,
        request: OutboundRequest,
        response_timeout: Option<Duration>,
        upload_stall_timeout: Option<Duration>,
    ) -> Result<UpstreamResponse, TransportError> {
        let target = resolve_target(&request.base_url, &request.path_and_query)?;
        let client = self.client_for(
            &target.host,
            target.port,
            request.keep_alive,
            &request.resolve_ip,
            &request.proxy_url,
        )?;

        let method = reqwest::Method::from_bytes(request.method.as_bytes()).map_err(|_| {
            TransportError::InvalidResponse(format!("bad method {}", request.method))
        })?;
        let mut headers = reqwest::header::HeaderMap::new();
        for (name, value) in &request.headers {
            let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| TransportError::InvalidResponse(format!("bad header name {name}")))?;
            let value = reqwest::header::HeaderValue::from_str(value)
                .map_err(|_| TransportError::InvalidResponse("bad header value".into()))?;
            headers.append(name, value);
        }

        let response = if let Some(stall) =
            upload_stall_timeout.filter(|duration| !duration.is_zero())
            && request.body.len() > UPLOAD_CHUNK_BYTES
        {
            if !headers.contains_key(reqwest::header::CONTENT_LENGTH)
                && let Ok(len) =
                    reqwest::header::HeaderValue::from_str(&request.body.len().to_string())
            {
                headers.insert(reqwest::header::CONTENT_LENGTH, len);
            }
            let (upload_stream, handles) =
                ChunkedUploadStream::new(request.body, UPLOAD_CHUNK_BYTES);
            let send_fut = client
                .request(method, target.url)
                .headers(headers)
                .body(reqwest::Body::wrap_stream(upload_stream))
                .send();
            tokio::pin!(send_fut);
            let stall_monitor = async {
                // Only start the upload stall clock once the body stream is first polled
                // (after TCP/proxy/TLS handshake completes).
                if !handles.started.load(Ordering::Acquire) {
                    let wait_start = handles.start_notify.notified();
                    tokio::pin!(wait_start);
                    wait_start.as_mut().enable();
                    if !handles.started.load(Ordering::Acquire) {
                        wait_start.await;
                    }
                }
                loop {
                    if handles.done.load(Ordering::Acquire) {
                        std::future::pending::<()>().await;
                    }
                    let notified = handles.progress.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if handles.done.load(Ordering::Acquire) {
                        std::future::pending::<()>().await;
                    }
                    if tokio::time::timeout(stall, notified).await.is_err()
                        && !handles.done.load(Ordering::Acquire)
                    {
                        return;
                    }
                }
            };
            let guarded_send = async {
                tokio::select! {
                    res = &mut send_fut => res.map_err(classify),
                    _ = stall_monitor => Err(TransportError::UploadStall),
                }
            };
            match response_timeout {
                Some(deadline) => tokio::time::timeout(deadline, guarded_send)
                    .await
                    .map_err(|_| TransportError::Timeout)??,
                None => guarded_send.await?,
            }
        } else {
            let send = client
                .request(method, target.url)
                .headers(headers)
                .body(request.body)
                .send();
            match response_timeout {
                Some(deadline) => tokio::time::timeout(deadline, send)
                    .await
                    .map_err(|_| TransportError::Timeout)?
                    .map_err(classify)?,
                None => send.await.map_err(classify)?,
            }
        };

        let status = response.status().as_u16();
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_lowercase(),
                    String::from_utf8_lossy(v.as_bytes()).to_string(),
                )
            })
            .collect();
        let stream = response
            .bytes_stream()
            .map(|item| item.map_err(classify))
            .boxed();
        Ok(UpstreamResponse {
            status,
            headers,
            stream,
        })
    }
}

#[async_trait::async_trait]
impl UpstreamTransport for ReqwestTransport {
    async fn send_streaming(
        &self,
        request: OutboundRequest,
        response_timeout: Option<Duration>,
    ) -> Result<UpstreamResponse, TransportError> {
        self.send_streaming_inner(request, response_timeout, None)
            .await
    }

    async fn send_streaming_with_stall(
        &self,
        request: OutboundRequest,
        response_timeout: Option<Duration>,
        upload_stall_timeout: Option<Duration>,
    ) -> Result<UpstreamResponse, TransportError> {
        self.send_streaming_inner(request, response_timeout, upload_stall_timeout)
            .await
    }

    fn reset_cached_clients(&self) {
        let mut cache = self.clients.lock().unwrap();
        cache.entries.clear();
        cache.order.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_paths_deduplicates_slashes() {
        assert_eq!(join_paths("", "/v1/messages"), "/v1/messages");
        assert_eq!(join_paths("/", "/v1/messages"), "/v1/messages");
        assert_eq!(
            join_paths("/apps/anthropic", "/v1/messages"),
            "/apps/anthropic/v1/messages"
        );
        assert_eq!(
            join_paths("/apps/anthropic/", "/v1/messages"),
            "/apps/anthropic/v1/messages"
        );
        assert_eq!(join_paths("/base", ""), "/base");
        assert_eq!(join_paths("", ""), "/");
    }

    #[test]
    fn resolve_target_honours_scheme_and_default_port() {
        // https:默认 443(reqwest::Url 规范化掉默认端口,实际仍连 443)。
        let t = resolve_target("https://example.com", "/v1/messages").unwrap();
        assert_eq!(t.host, "example.com");
        assert_eq!(t.port, 443);
        assert_eq!(t.url.as_str(), "https://example.com/v1/messages");

        // http:明文 + 默认 80(本地 LLM / 内网上游)。
        let t = resolve_target("http://127.0.0.1", "/v1/messages").unwrap();
        assert_eq!(t.port, 80);
        assert_eq!(t.url.scheme(), "http");
        assert_eq!(t.url.as_str(), "http://127.0.0.1/v1/messages");

        // http + 显式端口(Ollama/vLLM 常见 11434/8000)。
        let t = resolve_target("http://localhost:11434", "/v1/messages").unwrap();
        assert_eq!(t.port, 11434);
        assert_eq!(t.url.as_str(), "http://localhost:11434/v1/messages");

        let t = resolve_target("https://[2001:db8::1]", "/v1/messages").unwrap();
        assert_eq!(t.host, "[2001:db8::1]");
        assert_eq!(t.port, 443);
        assert_eq!(t.url.as_str(), "https://[2001:db8::1]/v1/messages");

        let t = resolve_target("https://example.com:8443/base", "/base/v1/messages").unwrap();
        assert_eq!(t.port, 8443);
        assert_eq!(t.url.path(), "/base/v1/messages");

        assert!(resolve_target("not a url", "/x").is_err());
        assert!(resolve_target("ftp://example.com", "/x").is_err());
    }

    #[test]
    fn bounded_error_chain_keeps_nested_cause() {
        let nested = std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            std::io::Error::other("TLS peer closed during handshake"),
        );
        let rendered = bounded_error_chain(&nested);
        assert!(rendered.contains("TLS peer closed during handshake"));
        assert!(rendered.chars().count() <= MAX_ERROR_CHAIN_CHARS);
    }

    #[tokio::test]
    async fn fixed_ip_uses_socket_address_but_preserves_http_host() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0_u8; 4096];
            let count = socket.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..count]).to_string();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
            request
        });

        let transport = ReqwestTransport::new();
        let response = transport
            .send_streaming(
                OutboundRequest {
                    method: "GET".into(),
                    base_url: format!("http://provider.test:{port}"),
                    proxy_url: String::new(),
                    resolve_ip: "127.0.0.1".into(),
                    path_and_query: "/v1/models".into(),
                    headers: Vec::new(),
                    body: Bytes::new(),
                    keep_alive: false,
                },
                Some(Duration::from_secs(2)),
            )
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        let request = server.await.unwrap();
        assert!(
            request
                .to_ascii_lowercase()
                .contains(&format!("host: provider.test:{port}"))
        );
    }

    #[test]
    fn transport_shares_default_clients_and_caps_resolve_ip_cache_lru() {
        let transport = ReqwestTransport::new();
        let _ = transport
            .client_for("a.example", 443, true, "", "")
            .expect("pooled a");
        let _ = transport
            .client_for("b.example", 443, true, "   ", "")
            .expect("pooled b");
        let _ = transport
            .client_for("c.example", 443, false, "", "")
            .expect("unpooled c");
        assert!(transport.pooled_client.lock().unwrap().is_some());
        assert!(transport.unpooled_client.lock().unwrap().is_some());
        assert!(transport.clients.lock().unwrap().entries.is_empty());

        for idx in 0..=MAX_RESOLVE_IP_CLIENTS {
            let host = format!("ep-{idx}.example");
            let ip = format!("127.0.0.{}", (idx % 250) + 1);
            transport
                .client_for(&host, 443, true, &ip, "")
                .expect("resolve client");
            if idx == 10 {
                // 刷新 ep-0.example 的 LRU 新近度，确保满容淘汰先逐出 ep-1。
                let _ = transport
                    .client_for("ep-0.example", 443, true, "127.0.0.1", "")
                    .expect("touch ep-0");
            }
        }
        let cache = transport.clients.lock().unwrap();
        assert_eq!(cache.entries.len(), MAX_RESOLVE_IP_CLIENTS);
        assert!(cache.entries.contains_key(&(
            "ep-0.example".into(),
            443,
            true,
            "127.0.0.1".into(),
            String::new(),
        )));
        assert!(!cache.entries.contains_key(&(
            "ep-1.example".into(),
            443,
            true,
            "127.0.0.2".into(),
            String::new(),
        )));
        drop(cache);

        // SOCKS5H 与 HTTP 代理按 proxy_url 独立缓存且允许构造。
        let _ = transport
            .client_for(
                "api.example",
                443,
                true,
                "",
                "socks5h://user:pass@127.0.0.1:1080",
            )
            .expect("socks5h client");
        let _ = transport
            .client_for("api.example", 443, true, "", "http://127.0.0.1:8080")
            .expect("http proxy client");
        let cache = transport.clients.lock().unwrap();
        assert!(cache.entries.contains_key(&(
            "api.example".into(),
            443,
            true,
            String::new(),
            "socks5h://user:pass@127.0.0.1:1080".into(),
        )));
    }

    #[tokio::test]
    async fn chunked_upload_stream_yields_slices_and_signals_completion() {
        let payload = Bytes::from(vec![b'x'; 25_000]);
        let (mut stream, handles) = ChunkedUploadStream::new(payload.clone(), 10_000);
        assert!(!handles.started.load(Ordering::Acquire));
        let mut collected = Vec::new();
        let mut chunk_count = 0usize;
        while let Some(item) = stream.next().await {
            assert!(handles.started.load(Ordering::Acquire));
            let chunk = item.unwrap();
            collected.extend_from_slice(&chunk);
            chunk_count += 1;
            if chunk_count < 3 {
                handles.progress.notified().await;
            }
        }
        assert_eq!(chunk_count, 3);
        assert_eq!(collected.len(), payload.len());
        assert!(handles.done.load(Ordering::Acquire));
    }
}
