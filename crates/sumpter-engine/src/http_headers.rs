//! HTTP connection-scoped fields must never cross a proxy hop.
use std::collections::HashSet;

/// Cookie scope does not include the TCP port. Never send the Admin session
/// to a Provider when the browser also uses the data listener on that host.
pub fn without_admin_cookie(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers.iter().filter_map(|(name, value)| {
        if !name.eq_ignore_ascii_case("cookie") {
            return Some((name.clone(), value.clone()));
        }
        let mut kept = Vec::new();
        for pair in value.split(';') {
            let pair = pair.trim();
            if pair.is_empty() { continue; }
            let (key, val) = pair.split_once('=')?;
            let cookie_value = if val.starts_with('"') && val.ends_with('"') && val.len() >= 2 { &val[1..val.len()-1] } else { val };
            if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
                || !cookie_value.bytes().all(|b| matches!(b, 0x21 | 0x23..=0x2b | 0x2d..=0x3a | 0x3c..=0x5b | 0x5d..=0x7e)) {
                return None;
            }
            if key != "sumpter_admin_session" { kept.push(pair); }
        }
        (!kept.is_empty()).then(|| (name.clone(), kept.join("; ")))
    }).collect()
}

pub fn is_admin_path(path: &str) -> bool {
    let path = path.split('?').next().unwrap_or(path);
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let Some(a) = bytes.next().and_then(|b| (b as char).to_digit(16)) else {
                return false;
            };
            let Some(b) = bytes.next().and_then(|b| (b as char).to_digit(16)) else {
                return false;
            };
            decoded.push((a * 16 + b) as u8);
        } else {
            decoded.push(byte);
        }
    }
    decoded == b"/admin" || decoded.starts_with(b"/admin/")
}

pub fn connection_fields(headers: &[(String, String)]) -> HashSet<String> {
    headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("connection"))
        .flat_map(|(_, value)| value.split(','))
        .filter_map(|token| {
            let token = token.trim();
            // Reject invalid tokens individually, preserving valid siblings.
            http::HeaderName::from_bytes(token.as_bytes())
                .ok()
                .map(|name| name.as_str().to_owned())
        })
        .collect()
}

pub fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// 代理链路拓扑、CDN/隧道身份与浏览器隐私头，不应透传给上游供应商。
pub fn is_proxy_or_browser_privacy_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("x-forwarded-")
        || lower.starts_with("cf-")
        || lower.starts_with("tailscale-")
        || lower.starts_with("sec-fetch-")
        || lower.starts_with("sec-ch-")
        || matches!(
            lower.as_str(),
            "x-real-ip"
                | "true-client-ip"
                | "x-client-ip"
                | "x-original-forwarded-for"
                | "forwarded"
                | "via"
                | "origin"
                | "referer"
                | "expect"
        )
}

/// 上游响应中的会话/安全策略头，防止同主机跨端口污染本地 Admin UI。
pub fn is_forbidden_response_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "set-cookie"
            | "set-cookie2"
            | "alt-svc"
            | "strict-transport-security"
            | "clear-site-data"
            | "proxy-connection"
    )
}

/// 跨协议桥接成功响应中允许按白名单透传的上游排障追踪头。
pub fn is_bridged_passthrough_response_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "request-id" | "x-request-id" | "x-oneapi-request-id"
    )
}

/// 判断入站头是否属于与目标协议无关的异构协议专属头（跨协议桥接时隔离）。
pub fn is_foreign_protocol_header(
    name: &str,
    target: sumpter_core::config::ProviderProtocol,
    is_bridged: bool,
) -> bool {
    use sumpter_core::config::ProviderProtocol;
    let lower = name.to_ascii_lowercase();
    let is_anthropic_only =
        lower.starts_with("anthropic-") || lower.starts_with("x-claude-code-") || lower == "x-app";
    let is_openai_only = lower.starts_with("openai-")
        || lower.starts_with("x-codex-")
        || lower.starts_with("x-openai-")
        || lower == "originator";
    let is_gemini_only = lower.starts_with("x-goog-");
    let is_bridged_client_noise =
        is_bridged && (lower.starts_with("x-stainless-") || lower == "cookie");
    match target {
        ProviderProtocol::Anthropic => is_openai_only || is_gemini_only || is_bridged_client_noise,
        ProviderProtocol::OpenAI | ProviderProtocol::OpenAIResponses => {
            is_anthropic_only || is_gemini_only || is_bridged_client_noise
        }
        ProviderProtocol::Gemini => is_anthropic_only || is_openai_only || is_bridged_client_noise,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn removes_admin_cookie_from_every_header_and_drops_ambiguous_values() {
        let headers = without_admin_cookie(&[
            (
                "Cookie".into(),
                "a=1; sumpter_admin_session=secret; b=two".into(),
            ),
            ("cookie".into(), "sumpter_admin_session=again".into()),
            ("COOKIE".into(), "c=\"three\"".into()),
            (
                "Cookie".into(),
                "broken; sumpter_admin_session=secret".into(),
            ),
            ("Cookie".into(), "x=\"unterminated".into()),
        ]);
        assert_eq!(
            headers,
            vec![
                ("Cookie".into(), "a=1; b=two".into()),
                ("COOKIE".into(), "c=\"three\"".into())
            ]
        );
        for path in [
            "/admin",
            "/admin/api/config",
            "/%61dmin",
            "/admin%2Fapi?a=1",
        ] {
            assert!(is_admin_path(path));
        }
        for path in ["/administrator", "/v1/messages", "/v1/admin"] {
            assert!(!is_admin_path(path));
        }
    }
    #[test]
    fn parses_all_connection_lines_and_valid_tokens_only() {
        let fields = connection_fields(&[
            (
                "Connection".into(),
                " X-Private, ,bad token, x-another".into(),
            ),
            ("cONNection".into(), "x-private, Upgrade, :invalid".into()),
        ]);
        assert_eq!(
            fields,
            HashSet::from(["x-private".into(), "x-another".into(), "upgrade".into()])
        );
        assert!(is_hop_by_hop("Transfer-Encoding"));
        assert!(is_hop_by_hop("Proxy-Connection"));
        assert!(is_proxy_or_browser_privacy_header("X-Forwarded-For"));
        assert!(is_proxy_or_browser_privacy_header("CF-Connecting-IP"));
        assert!(is_proxy_or_browser_privacy_header("Origin"));
        assert!(is_forbidden_response_header("Set-Cookie"));
        assert!(is_forbidden_response_header("Strict-Transport-Security"));
        assert!(is_bridged_passthrough_response_header("X-Request-Id"));
        assert!(is_bridged_passthrough_response_header("request-id"));
        assert!(!is_bridged_passthrough_response_header("Set-Cookie"));
    }
}
