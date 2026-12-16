//! 入站 HTTP/WebSocket 服务门面：复用 `sumpter_admin::server` 共享数据面实现。

use std::net::SocketAddr;

use axum::Router;

pub use sumpter_admin::server::{
    ServerHandle, bind_address, bind_listener, serve_bound_proxy, serve_bound_router, serve_router,
};

use crate::engine::Engine;

pub fn router(engine: Engine) -> Router {
    sumpter_admin::server::proxy_router(engine.shared().clone())
}

pub async fn serve(
    engine: Engine,
    address: SocketAddr,
) -> std::io::Result<(SocketAddr, ServerHandle)> {
    sumpter_admin::server::serve_proxy_engine(engine.shared().clone(), address).await
}
