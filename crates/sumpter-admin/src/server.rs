//! Shared HTTP/WebSocket server lifecycle, graceful shutdown middleware,
//! and WebSocket upgrade helpers shared between adapters.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::{Body, HttpBody};
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{ConnectInfo, State, WebSocketUpgrade};
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::Response;
use futures_util::StreamExt;
use sumpter_core::access;
use sumpter_engine::Engine;
use sumpter_engine::engine::inbound::is_realtime_websocket_path;
use sumpter_engine::inbound_tls;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct WebSocketShutdown {
    graceful: CancellationToken,
    cancellation: CancellationToken,
    active: Arc<AtomicUsize>,
    drained: Arc<tokio::sync::Notify>,
}

impl WebSocketShutdown {
    pub fn track(&self) -> WebSocketTaskGuard {
        self.active.fetch_add(1, Ordering::AcqRel);
        WebSocketTaskGuard(self.clone())
    }

    pub async fn wait(&self) {
        loop {
            let notified = self.drained.notified();
            if self.active.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

pub struct WebSocketTaskGuard(WebSocketShutdown);

impl Drop for WebSocketTaskGuard {
    fn drop(&mut self) {
        if self.0.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.drained.notify_one();
        }
    }
}

pub fn track_websocket_shutdown(
    request: &Request<Body>,
) -> (Option<WebSocketTaskGuard>, CancellationToken) {
    let (guard, _graceful, force) = track_websocket_shutdown_pair(request);
    (guard, force)
}

pub fn track_websocket_shutdown_pair(
    request: &Request<Body>,
) -> (
    Option<WebSocketTaskGuard>,
    CancellationToken,
    CancellationToken,
) {
    let lifecycle = request.extensions().get::<WebSocketShutdown>().cloned();
    let guard = lifecycle.as_ref().map(WebSocketShutdown::track);
    let (graceful, force) = lifecycle
        .map(|state| (state.graceful, state.cancellation))
        .unwrap_or_default();
    (guard, graceful, force)
}

/// 插入到请求 extensions 中的优雅停机令牌；SSE 等长连接在 `shutdown_graceful`
/// 触发 `accept_shutdown` 时应立即收敛退出，避免每次停机硬等满排空超时。
#[derive(Clone)]
pub struct GracefulShutdown(pub CancellationToken);

/// 同时控制 accept loop 与已接入请求/响应体的服务句柄。
pub struct ServerHandle {
    accept_shutdown: CancellationToken,
    force_shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    websockets: WebSocketShutdown,
}

impl ServerHandle {
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    /// 立即停止接入并中止已接入流/WebSocket；适用于热切端口或确定性测试收尾，
    /// 流式响应的 Body 会先被 drop，Engine 会在本 future 返回前完成 499 记账。
    pub async fn shutdown(mut self) {
        self.accept_shutdown.cancel();
        self.force_shutdown.cancel();
        let _ = (&mut self.task).await;
        self.websockets.wait().await;
    }

    /// 优雅排空停机：先仅停止接入新连接并在 `drain_timeout` 内等待在途请求和
    /// WebSocket 自然完成；超时后再强制取消剩余在途连接并收尾。
    pub async fn shutdown_graceful(mut self, drain_timeout: std::time::Duration) {
        self.accept_shutdown.cancel();
        let mut task_done = false;
        let drained = tokio::time::timeout(drain_timeout, async {
            let _ = (&mut self.task).await;
            task_done = true;
            self.websockets.wait().await;
        })
        .await;
        if drained.is_err() {
            self.force_shutdown.cancel();
            if !task_done {
                let _ = (&mut self.task).await;
            }
            self.websockets.wait().await;
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.accept_shutdown.cancel();
        self.force_shutdown.cancel();
        self.task.abort();
    }
}

/// Reject an unauthorized realtime WebSocket upgrade consistently across both
/// adapters: status code, JSON error body, and recorded client failure event all
/// follow `cidr_allowed` (403 `client_forbidden` vs 401 `inbound_auth_required`).
pub fn reject_websocket_auth(
    engine: &Engine,
    remote_ip: Option<IpAddr>,
    path_and_query: &str,
    headers: &[(String, String)],
) -> Response {
    let cidr_allowed = access::is_allowed(
        remote_ip.map(|ip| ip.to_string()).as_deref(),
        &engine.config().listener.allowed_cidrs,
    );
    let (status, code, body) = if cidr_allowed {
        (
            StatusCode::UNAUTHORIZED,
            "inbound_auth_required",
            r#"{"error":"inbound_auth_required"}"#,
        )
    } else {
        (
            StatusCode::FORBIDDEN,
            "client_forbidden",
            r#"{"error":"client_forbidden"}"#,
        )
    };
    engine.record_rejected_websocket(remote_ip, path_and_query, headers, status.as_u16(), code);
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

pub fn select_websocket_protocol(
    upgrade: WebSocketUpgrade,
    headers: &[(String, String)],
) -> WebSocketUpgrade {
    let all_protocols: Vec<String> = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-protocol"))
        .flat_map(|(_, value)| value.split(','))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect();
    if all_protocols.is_empty() {
        return upgrade;
    }
    // 优先选择非凭据类子协议，避免 101 响应头把浏览器传来的 openai-insecure-api-key.<token> 回显回去；
    // 仅当客户端除凭据子协议外未提供任何其他子协议时才回退保留以兼容握手。
    let safe_protocols: Vec<String> = all_protocols
        .iter()
        .filter(|token| {
            !token
                .to_ascii_lowercase()
                .starts_with("openai-insecure-api-key.")
        })
        .cloned()
        .collect();
    if safe_protocols.is_empty() {
        upgrade.protocols(all_protocols)
    } else {
        upgrade.protocols(safe_protocols)
    }
}

/// 绑定 proxy listener。host 语义对齐 Swift:空/`0.0.0.0`/`::` = 全接口。
pub fn bind_address(host: &str, port: u16) -> SocketAddr {
    let trimmed = host.trim();
    let ip: IpAddr = if trimmed.is_empty() || trimmed == "0.0.0.0" {
        IpAddr::from([0, 0, 0, 0])
    } else if trimmed == "::" {
        IpAddr::from([0u16, 0, 0, 0, 0, 0, 0, 0])
    } else {
        trimmed.parse().unwrap_or(IpAddr::from([127, 0, 0, 1]))
    };
    SocketAddr::new(ip, port)
}

/// 共享入站数据面 Router：全路径委托引擎处理，仅 GET Realtime/Live 升级走原生 WebSocket。
pub fn proxy_router(engine: Engine) -> Router {
    Router::new()
        .fallback(dispatch_proxy_request)
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(engine)
}

/// 绑定并启动共享代理数据面（自动协商可选入站 HTTPS listener）。
pub async fn serve_proxy_engine(
    engine: Engine,
    address: SocketAddr,
) -> std::io::Result<(SocketAddr, ServerHandle)> {
    let https = inbound_tls::prepare_https(address, &engine.config().listener)?;
    let listeners = inbound_tls::bind_proxy_listeners(address, https).await?;
    let (local, _) = listeners.addresses()?;
    Ok((local, serve_bound_proxy(proxy_router(engine), listeners)))
}

async fn dispatch_proxy_request(
    State(engine): State<Engine>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
    request: Request<Body>,
) -> Response {
    let pairs = sumpter_engine::engine::inbound::header_pairs(&headers);
    let remote_ip = Some(remote.ip());
    // RFC 6455 upgrades are GET requests. A POST Live/Realtime bootstrap may
    // carry upgrade-like headers from an intermediary, but it must retain its
    // HTTP method and reach the engine's bootstrap path.
    if request.method() == Method::GET
        && is_realtime_websocket_path(uri.path())
        && let Ok(upgrade) = upgrade
    {
        let (websocket_guard, graceful_shutdown, force_shutdown) =
            track_websocket_shutdown_pair(&request);
        let path_and_query = sumpter_engine::engine::inbound::path_and_query(&uri);
        if !engine.authorize_realtime_websocket(remote_ip, &pairs) {
            return reject_websocket_auth(&engine, remote_ip, &path_and_query, &pairs);
        }
        let prepared = match engine
            .prepare_realtime_websocket(remote_ip, &path_and_query, &pairs)
            .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                return sumpter_engine::engine::websocket_prepare_error_response(&error);
            }
        };
        let upgrade = select_websocket_protocol(upgrade, &pairs)
            .max_frame_size(prepared.max_frame_bytes())
            .max_message_size(prepared.max_message_bytes());
        let ws_engine = engine.clone();
        return upgrade.on_upgrade(move |socket| async move {
            let _guard = websocket_guard;
            ws_engine
                .handle_prepared_websocket_with_graceful_shutdown(
                    socket,
                    remote_ip,
                    prepared,
                    graceful_shutdown,
                    force_shutdown,
                )
                .await;
        });
    }

    let method = request.method().as_str().to_string();
    let path_and_query = sumpter_engine::engine::inbound::path_and_query(&uri);
    let body = request.into_body();
    engine
        .handle_request(remote_ip, &method, &path_and_query, pairs, body)
        .await
}

/// 通用 Router 监听(admin listener 复用)。
pub async fn serve_router(
    app: Router,
    address: SocketAddr,
) -> std::io::Result<(SocketAddr, ServerHandle)> {
    let (local, listener) = bind_listener(address).await?;
    let handle = serve_bound_router(app, listener);
    Ok((local, handle))
}

/// 先绑定但暂不接入请求。配置事务用它在替换 Engine 前证明新地址可用。
pub async fn bind_listener(
    address: SocketAddr,
) -> std::io::Result<(SocketAddr, tokio::net::TcpListener)> {
    let listener = tokio::net::TcpListener::bind(address).await?;
    let local = listener.local_addr()?;
    Ok((local, listener))
}

pub fn serve_bound_router(app: Router, listener: tokio::net::TcpListener) -> ServerHandle {
    serve_bound_proxy(
        app,
        inbound_tls::BoundProxyListeners {
            http: listener,
            https: None,
        },
    )
}

pub fn serve_bound_proxy(app: Router, listeners: inbound_tls::BoundProxyListeners) -> ServerHandle {
    let accept_shutdown = CancellationToken::new();
    let force_shutdown = CancellationToken::new();
    let websockets = WebSocketShutdown {
        graceful: accept_shutdown.clone(),
        cancellation: force_shutdown.clone(),
        active: Arc::new(AtomicUsize::new(0)),
        drained: Arc::new(tokio::sync::Notify::new()),
    };
    let request_shutdown = websockets.clone();
    let request_accept_shutdown = GracefulShutdown(accept_shutdown.clone());
    let app = app.layer(middleware::from_fn(move |request, next| {
        shutdown_aware(
            request_shutdown.clone(),
            request_accept_shutdown.clone(),
            request,
            next,
        )
    }));
    let serve_shutdown = accept_shutdown.clone();
    let task = tokio::spawn(async move {
        let _ = inbound_tls::serve_proxy_bound(app, listeners, serve_shutdown).await;
    });
    ServerHandle {
        accept_shutdown,
        force_shutdown,
        task,
        websockets,
    }
}

async fn shutdown_aware(
    lifecycle: WebSocketShutdown,
    graceful_shutdown: GracefulShutdown,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    let force_shutdown = lifecycle.cancellation.clone();
    request.extensions_mut().insert(lifecycle);
    request.extensions_mut().insert(graceful_shutdown);
    let body_shutdown = force_shutdown.clone();
    let response = tokio::select! {
        _ = force_shutdown.cancelled() => {
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .body(Body::empty())
                .unwrap_or_else(|_| Response::new(Body::empty()));
        }
        response = next.run(request) => response,
    };
    if response.body().size_hint().exact().is_some() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    let body = Body::from_stream(
        body.into_data_stream()
            .take_until(body_shutdown.cancelled_owned()),
    );
    Response::from_parts(parts, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::routing::get;
    use serde_json::json;
    use std::time::Duration;
    use sumpter_core::config::AppConfig;
    use sumpter_engine::outbound::ReqwestTransport;

    #[tokio::test]
    async fn shutdown_aware_preserves_content_length_and_graceful_drains_inflight_requests() {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let entered_tx = Arc::new(tokio::sync::Mutex::new(Some(entered_tx)));
        let app = Router::new()
            .route(
                "/fixed",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"ok":true}"#))
                        .unwrap()
                }),
            )
            .route(
                "/slow",
                get({
                    let entered_tx = entered_tx.clone();
                    move || async move {
                        if let Some(tx) = entered_tx.lock().await.take() {
                            let _ = tx.send(());
                        }
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/plain")
                            .body(Body::from("drained-ok"))
                            .unwrap()
                    }
                }),
            );
        let (address, handle) = serve_router(app, SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let fixed = client
            .get(format!("http://{address}/fixed"))
            .send()
            .await
            .unwrap();
        assert_eq!(fixed.status(), StatusCode::OK);
        assert_eq!(
            fixed
                .headers()
                .get(axum::http::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some("11")
        );
        assert_eq!(fixed.text().await.unwrap(), r#"{"ok":true}"#);

        let inflight = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .get(format!("http://{address}/slow"))
                    .send()
                    .await
                    .unwrap()
            }
        });
        entered_rx.await.unwrap();
        handle.shutdown_graceful(Duration::from_secs(2)).await;

        let resp = inflight.await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), "drained-ok");
    }

    #[tokio::test]
    async fn websocket_auth_rejection_aligns_status_body_and_event_for_cidr_vs_token() {
        let mut config = AppConfig::bootstrap();
        config.listener.allowed_cidrs = vec!["127.0.0.1/32".into()];
        config.listener.auth_token = "inbound-secret".into();
        let engine = Engine::new(config.normalized(), None, Arc::new(ReqwestTransport::new()));

        let forbidden = reject_websocket_auth(
            &engine,
            Some("203.0.113.10".parse().unwrap()),
            "/v1/responses",
            &[],
        );
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
        let body = to_bytes(forbidden.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            json!({"error": "client_forbidden"})
        );

        let unauthorized = reject_websocket_auth(
            &engine,
            Some("127.0.0.1".parse().unwrap()),
            "/v1/responses",
            &[],
        );
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        let body = to_bytes(unauthorized.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            json!({"error": "inbound_auth_required"})
        );
    }
}
