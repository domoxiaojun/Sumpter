//! 入站 HTTP 服务:axum 全路径接入引擎(路径分发在引擎内,对齐 Swift 版
//! 「server 不认路径」)。keep-alive 保留(hyper 天然),客户端断开经响应体
//! drop 传播取消(见 engine.rs)。

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{ConnectInfo, State, WebSocketUpgrade};
use axum::http::{HeaderMap, Method, Request, Uri};
use axum::response::Response;
use sumpter_engine::engine::inbound::is_realtime_websocket_path;

pub use sumpter_admin::server::{
    ServerHandle, bind_address, bind_listener, serve_bound_proxy, serve_bound_router, serve_router,
};

use crate::engine::Engine;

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
        // 升级回调在 HTTP 服务任务之外运行，必须在返回 101 之前登记；升级失败
        // 或回调完成时 guard 都会释放，shutdown 才能可靠等待归零。
        let (websocket_guard, graceful_shutdown, websocket_shutdown) =
            sumpter_admin::server::track_websocket_shutdown_pair(&request);
        let path_and_query = uri
            .path_and_query()
            .map(|value| value.as_str().to_string())
            .unwrap_or_else(|| "/".into());
        let authorized = engine.authorize_realtime_websocket(remote_ip, &pairs);
        if !authorized {
            return sumpter_admin::server::reject_websocket_auth(
                engine.shared(),
                remote_ip,
                &path_and_query,
                &pairs,
            );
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
        let upgrade = sumpter_admin::server::select_websocket_protocol(upgrade, &pairs)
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

/// 启动监听(返回实际绑定地址与服务控制句柄)。
pub async fn serve(
    engine: Engine,
    address: SocketAddr,
) -> std::io::Result<(SocketAddr, ServerHandle)> {
    let https = sumpter_engine::inbound_tls::prepare_https(address, &engine.config().listener)?;
    let listeners = sumpter_engine::inbound_tls::bind_proxy_listeners(address, https).await?;
    let (local, _) = listeners.addresses()?;
    Ok((local, serve_bound_proxy(router(engine), listeners)))
}
