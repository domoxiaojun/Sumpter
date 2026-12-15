use crate::admin::{AdminState, JsonPayload, api_error, json_ok, require_json};
use crate::admin_auth::AdminAuth;
use crate::admin_auth::PasswordWorkError;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;
fn extract_host_only(authority: &str) -> &str {
    let trimmed = authority.trim();
    if let Some(after_open) = trimmed.strip_prefix('[') {
        return after_open.split_once(']').map_or(trimmed, |(ipv6, _)| ipv6);
    }
    match trimmed.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => {
            host
        }
        _ => trimmed,
    }
}

fn validate_admin_host_and_origin(
    state: &AdminState,
    headers: &HeaderMap,
) -> Result<(), (&'static str, &'static str)> {
    let loopback_bind = state.admin_listen().is_loopback_bind();
    let host_raw = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty());
    if loopback_bind && let Some(host_val) = host_raw {
        let host_only = extract_host_only(host_val);
        let allowed = host_only.eq_ignore_ascii_case("localhost")
            || host_only
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        if !allowed {
            return Err((
                "invalid_host",
                "loopback Admin 拒绝非环回 Host 头（DNS rebinding 防护）",
            ));
        }
    }
    if let Some(origin_raw) = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        let origin_authority = origin_raw
            .split_once("://")
            .map(|(_, rest)| rest.split('/').next().unwrap_or(""))
            .filter(|a| !a.is_empty());
        let Some(origin_auth) = origin_authority else {
            return Err(("invalid_origin", "Origin 请求头格式无效"));
        };
        if let Some(host_val) = host_raw {
            if !origin_auth.eq_ignore_ascii_case(host_val) {
                return Err(("invalid_origin", "拒绝跨源 Admin 请求"));
            }
        } else if loopback_bind {
            let origin_host = extract_host_only(origin_auth);
            let allowed = origin_host.eq_ignore_ascii_case("localhost")
                || origin_host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback());
            if !allowed {
                return Err(("invalid_origin", "拒绝非环回 Origin 的 Admin 请求"));
            }
        }
    }
    Ok(())
}

fn request_has_empty_body_framing(headers: &HeaderMap) -> bool {
    if headers.contains_key(header::TRANSFER_ENCODING) {
        return false;
    }
    match headers.get(header::CONTENT_LENGTH) {
        None => true,
        Some(val) => val.to_str().ok().is_some_and(|s| s.trim() == "0"),
    }
}

pub(crate) async fn admin_guard(
    State(state): State<AdminState>,
    mut request: Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    if let Err((code, message)) = validate_admin_host_and_origin(&state, request.headers()) {
        return api_error(StatusCode::FORBIDDEN, code, message);
    }
    let peer_ip = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip());
    let secure_cookie = request_uses_https_for_peer(&state, request.headers(), peer_ip);
    let Some(session) = state.inner.admin_auth.authenticate(request.headers()) else {
        return unauthorized_response(secure_cookie);
    };
    let empty_body = request_has_empty_body_framing(request.headers());
    if is_write_method(request.method()) && !empty_body && !is_json_content_type(request.headers())
    {
        return api_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "json_required",
            "带请求体的写请求必须使用 Content-Type: application/json",
        );
    }
    if is_write_method(request.method())
        && !state
            .inner
            .admin_auth
            .accepts_csrf(request.headers(), &session)
    {
        return api_error(
            StatusCode::FORBIDDEN,
            "csrf_required",
            "登录会话校验失败，请刷新页面后重试",
        );
    }
    request.extensions_mut().insert(session);
    next.run(request).await
}

pub(crate) fn unauthorized_response(secure_cookie: bool) -> Response {
    let mut response = api_error(
        StatusCode::UNAUTHORIZED,
        "admin_auth_required",
        "登录会话不存在或已过期",
    );
    response.headers_mut().insert(
        header::SET_COOKIE,
        header::HeaderValue::from_str(&AdminAuth::clear_cookie(secure_cookie))
            .expect("固定 Cookie 属性有效"),
    );
    response
}

pub(crate) async fn admin_security_headers(
    request: Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    let path = request.uri().path().to_string();
    let mut response = next.run(request).await;
    let is_api = path == "/admin/api" || path.starts_with("/admin/api/");
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("content-security-policy"),
        header::HeaderValue::from_static(
            "default-src 'self'; connect-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("x-frame-options"),
        header::HeaderValue::from_static("DENY"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("referrer-policy"),
        header::HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("permissions-policy"),
        header::HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    if is_api || path == "/admin" || path.starts_with("/admin/") {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
    }
    response
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LoginBody {
    username: String,
    password: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChangeCredentialsBody {
    current_password: String,
    username: String,
    new_password: String,
}

pub(crate) async fn auth_session(
    State(state): State<AdminState>,
    request: Request<Body>,
) -> Response {
    if let Err((code, message)) = validate_admin_host_and_origin(&state, request.headers()) {
        return api_error(StatusCode::FORBIDDEN, code, message);
    }
    let peer_ip = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip());
    let headers = request.headers();
    let secure_cookie = request_uses_https_for_peer(&state, headers, peer_ip);
    match state.inner.admin_auth.authenticate(headers) {
        Some(session) => {
            auth_session_response(&session.username, &session.csrf_token, session.expires_at)
        }
        None => {
            let mut response = json_ok(&json!({"authenticated": false}));
            set_cookie_header(&mut response, &AdminAuth::clear_cookie(secure_cookie));
            response
        }
    }
}

pub(crate) async fn auth_login(
    State(state): State<AdminState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    payload: JsonPayload<LoginBody>,
) -> Response {
    if let Err((code, message)) = validate_admin_host_and_origin(&state, &headers) {
        return api_error(StatusCode::FORBIDDEN, code, message);
    }
    let body = match require_json(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.username.chars().count() > 128 || body.password.chars().count() > 1024 {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_credentials",
            "用户名或密码格式无效",
        );
    }
    if let Err(seconds) = state.inner.admin_auth.admit_login(peer.ip()) {
        let mut response = api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "login_rate_limited",
            &format!("登录尝试过于频繁，请等待 {seconds} 秒后重试"),
        );
        response.headers_mut().insert(
            header::RETRY_AFTER,
            header::HeaderValue::from_str(&seconds.to_string()).expect("seconds"),
        );
        return response;
    }
    let secure_cookie = request_uses_https_for_peer(&state, &headers, Some(peer.ip()));
    let grant = match state
        .inner
        .admin_auth
        .run_password_work(move |auth| auth.login(&body.username, &body.password, secure_cookie))
        .await
    {
        Ok(grant) => grant,
        Err(error) => return password_work_error(error),
    };
    let Some(grant) = grant else {
        tokio::time::sleep(Duration::from_millis(250)).await;
        return api_error(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "用户名或密码不正确",
        );
    };
    let mut response = auth_session_response(
        &grant.session.username,
        &grant.session.csrf_token,
        grant.session.expires_at,
    );
    set_cookie_header(&mut response, &grant.set_cookie);
    response
}

pub(crate) async fn auth_logout(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    state.inner.admin_auth.logout(&headers);
    let mut response = json_ok(&json!({"authenticated": false}));
    // 同时清除非 Secure 与 Secure 两种会话 Cookie 属性，避免反向代理/协议切换后残留旧会话。
    if let Ok(plain) = header::HeaderValue::from_str(&AdminAuth::clear_cookie(false)) {
        response.headers_mut().insert(header::SET_COOKIE, plain);
    }
    if let Ok(secure) = header::HeaderValue::from_str(&AdminAuth::clear_cookie(true)) {
        response.headers_mut().append(header::SET_COOKIE, secure);
    }
    response
}

pub(crate) async fn change_admin_credentials(
    State(state): State<AdminState>,
    connect_info: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    headers: HeaderMap,
    payload: JsonPayload<ChangeCredentialsBody>,
) -> Response {
    let body = match require_json(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let secure_cookie =
        request_uses_https_for_peer(&state, &headers, connect_info.map(|ext| ext.0.0.ip()));
    let result = match state
        .inner
        .admin_auth
        .run_password_work(move |auth| {
            auth.change_credentials(
                &body.current_password,
                &body.username,
                &body.new_password,
                secure_cookie,
            )
        })
        .await
    {
        Ok(result) => result,
        Err(error) => return password_work_error(error),
    };
    match result {
        Ok(update) => {
            let mut response = auth_session_response(
                &update.grant.session.username,
                &update.grant.session.csrf_token,
                update.grant.session.expires_at,
            );
            if let Some(warning) = update.durability_warning {
                let mut value = json!({
                    "authenticated": true,
                    "username": update.grant.session.username,
                    "csrfToken": update.grant.session.csrf_token,
                    "expiresAt": update.grant.session.expires_at,
                    "warning": warning,
                });
                response = json_ok(&value.take());
            }
            set_cookie_header(&mut response, &update.grant.set_cookie);
            response
        }
        Err(message) if message == "当前密码不正确" => api_error(
            StatusCode::BAD_REQUEST,
            "invalid_current_password",
            &message,
        ),
        Err(message) if message.starts_with("用户名") || message.starts_with("新密码") => {
            api_error(StatusCode::BAD_REQUEST, "invalid_credentials", &message)
        }
        Err(message) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "credentials_write_failed",
            &message,
        ),
    }
}

fn password_work_error(error: PasswordWorkError) -> Response {
    match error {
        PasswordWorkError::Busy => {
            let mut response = api_error(
                StatusCode::TOO_MANY_REQUESTS,
                "auth_busy",
                "认证繁忙，请稍后重试",
            );
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
            response
        }
        PasswordWorkError::Failed => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "auth_failed",
            "认证任务失败，请重试",
        ),
    }
}

pub(crate) fn auth_session_response(username: &str, csrf_token: &str, expires_at: u64) -> Response {
    json_ok(&json!({
        "authenticated": true,
        "username": username,
        "csrfToken": csrf_token,
        "expiresAt": expires_at,
    }))
}

pub(crate) fn set_cookie_header(response: &mut Response, value: &str) {
    if let Ok(value) = header::HeaderValue::from_str(value) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
}

pub(crate) fn request_uses_https_for_peer(
    state: &AdminState,
    headers: &HeaderMap,
    peer_ip: Option<std::net::IpAddr>,
) -> bool {
    let trusted_peer = match peer_ip {
        None => true,
        Some(ip) if ip.is_loopback() => true,
        Some(ip) => {
            let cidrs = &state.inner.engine.config().listener.trusted_proxy_cidrs;
            !cidrs.is_empty() && sumpter_core::access::is_allowed(Some(&ip.to_string()), cidrs)
        }
    };
    trusted_peer && request_uses_https(headers)
}

pub(crate) fn request_uses_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("https"))
        || headers
            .get("forwarded")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(';')
                    .any(|part| part.trim().eq_ignore_ascii_case("proto=https"))
            })
}

pub(crate) fn is_write_method(method: &Method) -> bool {
    method == Method::POST
        || method == Method::PUT
        || method == Method::PATCH
        || method == Method::DELETE
}

pub(crate) fn is_json_content_type(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        })
}
