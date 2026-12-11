//! 入站 HTTP 服务:axum 全路径接入引擎(路径分发在引擎内,对齐 Swift 版
//! 「server 不认路径」)。keep-alive 保留(hyper 天然),客户端断开经响应体
//! drop 传播取消(见 engine.rs)。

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
use sumpter_engine::engine::inbound::is_realtime_websocket_path;
use tokio_util::sync::CancellationToken;

use crate::engine::Engine;

#[derive(Clone)]
struct WebSocketShutdown {
    cancellation: CancellationToken,
    active: Arc<AtomicUsize>,
    drained: Arc<tokio::sync::Notify>,
}

impl WebSocketShutdown {
    fn track(&self) -> WebSocketTaskGuard {
        self.active.fetch_add(1, Ordering::AcqRel);
        WebSocketTaskGuard(self.clone())
    }

    async fn wait(&self) {
        loop {
            let notified = self.drained.notified();
            if self.active.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

struct WebSocketTaskGuard(WebSocketShutdown);

impl Drop for WebSocketTaskGuard {
    fn drop(&mut self) {
        if self.0.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.drained.notify_one();
        }
    }
}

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

pub fn router(engine: Engine) -> Router {
    Router::new()
        // HTTP keeps its original path/method; only Realtime/Live may upgrade.
        .fallback(dispatch)
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(engine)
}

async fn dispatch(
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
    // HTTP method and reach the engine's CPA-compatible bootstrap path.
    if request.method() == Method::GET
        && is_realtime_websocket_path(uri.path())
        && let Ok(upgrade) = upgrade
    {
        let lifecycle = request.extensions().get::<WebSocketShutdown>().cloned();
        // 升级回调在 HTTP 服务任务之外运行，必须在返回 101 之前登记；升级失败
        // 或回调完成时 guard 都会释放，shutdown 才能可靠等待归零。
        let websocket_guard = lifecycle.as_ref().map(WebSocketShutdown::track);
        let websocket_shutdown = lifecycle
            .map(|state| state.cancellation)
            .unwrap_or_default();
        let path_and_query = uri
            .path_and_query()
            .map(|value| value.as_str().to_string())
            .unwrap_or_else(|| "/".into());
        let authorized = engine.authorize_realtime_websocket(remote_ip, &pairs);
        if !authorized {
            let cidr_allowed = access::is_allowed(
                remote_ip.map(|ip| ip.to_string()).as_deref(),
                &engine.config().listener.allowed_cidrs,
            );
            engine.record_rejected_websocket(
                remote_ip,
                &path_and_query,
                &pairs,
                if cidr_allowed { 401 } else { 403 },
                if cidr_allowed {
                    "inbound_auth_required"
                } else {
                    "client_forbidden"
                },
            );
            return Response::builder()
                .status(if cidr_allowed {
                    StatusCode::UNAUTHORIZED
                } else {
                    StatusCode::FORBIDDEN
                })
                .header("content-type", "application/json")
                .body(Body::from(if engine.config().listener.has_inbound_auth() {
                    r#"{"error":"inbound_auth_required"}"#
                } else {
                    r#"{"error":"client_forbidden"}"#
                }))
                .unwrap_or_else(|_| Response::new(Body::empty()));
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
                .handle_prepared_websocket_with_shutdown(
                    socket,
                    remote_ip,
                    prepared,
                    websocket_shutdown,
                )
                .await;
        });
    }

    handle(State(engine), ConnectInfo(remote), request).await
}

async fn handle(
    State(engine): State<Engine>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    request: Request<Body>,
) -> Response {
    let method = request.method().as_str().to_string();
    let path_and_query = request
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let headers: Vec<(String, String)> = request
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                String::from_utf8_lossy(value.as_bytes()).to_string(),
            )
        })
        .collect();
    let body = request.into_body();
    engine
        .handle_request(
            Some(remote_ip(remote)),
            &method,
            &path_and_query,
            headers,
            body,
        )
        .await
}

fn remote_ip(addr: SocketAddr) -> IpAddr {
    addr.ip()
}

fn select_websocket_protocol(
    upgrade: WebSocketUpgrade,
    headers: &[(String, String)],
) -> WebSocketUpgrade {
    let protocols = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-protocol"))
        .map(|(_, value)| {
            value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if protocols.is_empty() {
        upgrade
    } else {
        upgrade.protocols(protocols)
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

/// 启动监听（返回实际绑定地址与可等待关停的服务句柄）。
pub async fn serve(
    engine: Engine,
    address: SocketAddr,
) -> std::io::Result<(SocketAddr, ServerHandle)> {
    let https = sumpter_engine::inbound_tls::prepare_https(address, &engine.config().listener)?;
    let listeners = sumpter_engine::inbound_tls::bind_proxy_listeners(address, https).await?;
    let (local, _) = listeners.addresses()?;
    Ok((local, serve_bound_proxy(router(engine), listeners)))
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
        sumpter_engine::inbound_tls::BoundProxyListeners {
            http: listener,
            https: None,
        },
    )
}

pub fn serve_bound_proxy(
    app: Router,
    listeners: sumpter_engine::inbound_tls::BoundProxyListeners,
) -> ServerHandle {
    let accept_shutdown = CancellationToken::new();
    let force_shutdown = CancellationToken::new();
    let websockets = WebSocketShutdown {
        cancellation: force_shutdown.clone(),
        active: Arc::new(AtomicUsize::new(0)),
        drained: Arc::new(tokio::sync::Notify::new()),
    };
    let request_shutdown = websockets.clone();
    let app = app.layer(middleware::from_fn(move |request, next| {
        shutdown_aware(request_shutdown.clone(), request, next)
    }));
    let serve_shutdown = accept_shutdown.clone();
    let task = tokio::spawn(async move {
        let _ =
            sumpter_engine::inbound_tls::serve_proxy_bound(app, listeners, serve_shutdown).await;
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
    mut request: Request<Body>,
    next: Next,
) -> Response {
    let force_shutdown = lifecycle.cancellation.clone();
    request.extensions_mut().insert(lifecycle);
    let body_shutdown = force_shutdown.clone();
    let response = tokio::select! {
        _ = force_shutdown.cancelled() => {
            return Response::builder()
                .status(axum::http::StatusCode::SERVICE_UNAVAILABLE)
                .body(Body::empty())
                .unwrap_or_else(|_| Response::new(Body::empty()));
        }
        response = next.run(request) => response,
    };
    if response.body().size_hint().exact().is_some() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    // Body::from_stream 没有原 Body 的精确 size hint；删除 Content-Length，避免
    // shutdown 恰好截断响应时留下与实际帧数不一致的长度。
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
    use axum::routing::get;
    use std::time::Duration;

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
}
