//! URL origin validation, Bearer token loading, redirect hardening, and secret redaction
//! for `RemoteDeviceNode`.

use crate::device_node::DeviceNodeError;
use crate::http_server::DeviceFactoryError;
use crate::remote_node::{NodeErrorBody, NodeErrorKind};
use omni_cua_action::ActionExecError;
use omni_cua_model::redact_secrets;
use omni_cua_protocol::AtomErrorCode;
use std::net::IpAddr;
use std::time::Duration;

pub(super) const DEFAULT_NODE_TOKEN_ENV: &str = "OMNI_CUA_NODE_TOKEN";

/// Validates and normalizes a `remote_node_url` origin:
/// - Requires `https://` for non-loopback hosts, or `http://` / `https://` for loopback hosts
///   (`localhost`, `127.0.0.0/8`, `[::1]`).
/// - Rejects empty strings, whitespace/control characters, inline credentials, query/fragment
///   components, and non-root paths (while preserving WHATWG normalization of `/.` to `/`).
pub(super) fn validate_remote_node_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("remote_node_url must not be empty".to_string());
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(
            "remote_node_url must not contain whitespace or control characters".to_string(),
        );
    }
    let url = reqwest::Url::parse(trimmed).map_err(|_| {
        "remote_node_url must be a valid http:// or https:// origin URL".to_string()
    })?;
    if url.host_str().is_none_or(str::is_empty) {
        return Err("remote_node_url must include a valid host".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() || trimmed.contains('@') {
        return Err("remote_node_url must not embed inline credentials".to_string());
    }
    match url.scheme() {
        "https" => {}
        "http" if is_loopback_host(&url) => {}
        "http" => {
            return Err("remote_node_url must use https:// for non-loopback hosts".to_string());
        }
        _ => {
            return Err(
                "remote_node_url must use https:// (or http:// for loopback hosts)".to_string(),
            );
        }
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("remote_node_url must not contain query or fragment components".to_string());
    }
    if url.path() != "/" {
        return Err("remote_node_url must be an origin URL without a path".to_string());
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

pub(super) fn is_loopback_host(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub(super) fn is_loopback_url(normalized: &str) -> bool {
    reqwest::Url::parse(normalized).is_ok_and(|url| is_loopback_host(&url))
}

pub(super) fn parse_node_token(raw: Option<String>) -> Result<Option<String>, String> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_empty() || !val.is_ascii() || val.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!(
            "{DEFAULT_NODE_TOKEN_ENV} must be non-empty printable ASCII without whitespace or control characters"
        ));
    }
    Ok(Some(val))
}

pub(super) fn load_node_token_from_env() -> Result<Option<String>, String> {
    match std::env::var(DEFAULT_NODE_TOKEN_ENV) {
        Ok(val) => parse_node_token(Some(val)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(format!("{DEFAULT_NODE_TOKEN_ENV} must be valid UTF-8"))
        }
    }
}

pub(super) fn require_token_for_target(
    normalized_url: &str,
    token: Option<&str>,
) -> Result<(), String> {
    if !is_loopback_url(normalized_url) && token.is_none() {
        return Err("non-loopback remote_node_url requires OMNI_CUA_NODE_TOKEN".to_string());
    }
    Ok(())
}

pub(super) fn redact_with_token(input: &str, token: Option<&str>) -> String {
    match token {
        Some(secret) if !secret.is_empty() => redact_secrets(input, &[secret]),
        _ => redact_secrets(input, &[]),
    }
}

pub(super) fn build_node_client(
    token: Option<&str>,
    is_loopback: bool,
    connect_timeout: Duration,
) -> Result<reqwest::Client, DeviceFactoryError> {
    let mut builder = omni_cua_model::http_transport::webpki_client_builder()
        .map_err(|err| DeviceFactoryError::Unavailable {
            code: AtomErrorCode::InternalError,
            message: redact_with_token(
                &format!("failed configuring remote node TLS: {err}"),
                token,
            ),
        })?
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout);
    if is_loopback {
        builder = builder.no_proxy();
    }

    if let Some(tok) = token {
        let mut header_val = reqwest::header::HeaderValue::from_str(&format!("Bearer {tok}"))
            .map_err(|_| DeviceFactoryError::PermissionDenied {
                code: AtomErrorCode::PermissionDenied,
                message: format!(
                    "{DEFAULT_NODE_TOKEN_ENV} contains invalid HTTP header characters"
                ),
            })?;
        header_val.set_sensitive(true);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::AUTHORIZATION, header_val);
        builder = builder.default_headers(headers);
    }

    builder
        .build()
        .map_err(|err| DeviceFactoryError::Unavailable {
            code: AtomErrorCode::InternalError,
            message: redact_with_token(
                &format!("failed creating remote node HTTP client: {err}"),
                token,
            ),
        })
}

pub(super) fn disconnected_err_redacted(
    op: &str,
    err: &reqwest::Error,
    token: Option<&str>,
) -> DeviceNodeError {
    DeviceNodeError::Disconnected {
        code: AtomErrorCode::DeviceDisconnected,
        message: redact_with_token(&format!("remote node {op} transport error: {err}"), token),
    }
}

pub(super) async fn parse_factory_error(
    status: reqwest::StatusCode,
    resp: reqwest::Response,
    token: Option<&str>,
) -> DeviceFactoryError {
    let text = resp.text().await.unwrap_or_default();
    if let Ok(body) = serde_json::from_str::<NodeErrorBody>(&text) {
        let message = redact_with_token(&body.message, token);
        return match body.kind {
            NodeErrorKind::Unsupported => DeviceFactoryError::Unsupported {
                code: body.error_code,
                message,
            },
            NodeErrorKind::PermissionDenied => DeviceFactoryError::PermissionDenied {
                code: body.error_code,
                message,
            },
            _ => DeviceFactoryError::Unavailable {
                code: body.error_code,
                message,
            },
        };
    }
    let clean = redact_with_token(&text, token);
    let snippet: String = clean.chars().take(256).collect();
    let msg = format!("remote node returned HTTP {status}: {snippet}");
    match status {
        reqwest::StatusCode::NOT_IMPLEMENTED => DeviceFactoryError::Unsupported {
            code: AtomErrorCode::UnsupportedOnPlatform,
            message: msg,
        },
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            DeviceFactoryError::PermissionDenied {
                code: AtomErrorCode::PermissionDenied,
                message: msg,
            }
        }
        _ => DeviceFactoryError::Unavailable {
            code: AtomErrorCode::DeviceDisconnected,
            message: msg,
        },
    }
}

pub(super) async fn parse_node_error_redacted(
    status: reqwest::StatusCode,
    resp: reqwest::Response,
    token: Option<&str>,
) -> DeviceNodeError {
    let text = resp.text().await.unwrap_or_default();
    if let Ok(body) = serde_json::from_str::<NodeErrorBody>(&text) {
        let message = redact_with_token(&body.message, token);
        return match body.kind {
            NodeErrorKind::Driver => DeviceNodeError::ActionFailed(ActionExecError::Driver {
                code: body.error_code,
                message,
            }),
            NodeErrorKind::PermissionDenied => {
                DeviceNodeError::ActionFailed(ActionExecError::Driver {
                    code: AtomErrorCode::PermissionDenied,
                    message,
                })
            }
            NodeErrorKind::EmergencyStopped => {
                DeviceNodeError::ActionFailed(ActionExecError::EmergencyStopped)
            }
            NodeErrorKind::ScanFailed => DeviceNodeError::ScanFailed(message),
            _ => DeviceNodeError::Disconnected {
                code: body.error_code,
                message,
            },
        };
    }
    let clean = redact_with_token(&text, token);
    let snippet: String = clean.chars().take(256).collect();
    let msg = format!("remote node returned HTTP {status}: {snippet}");
    match status {
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            DeviceNodeError::ActionFailed(ActionExecError::Driver {
                code: AtomErrorCode::PermissionDenied,
                message: msg,
            })
        }
        _ => DeviceNodeError::Disconnected {
            code: AtomErrorCode::DeviceDisconnected,
            message: msg,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device_node::DeviceNode;
    use crate::remote_node::{NodeCreateSessionResponse, RemoteDeviceNode};
    use axum::Router;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use omni_cua_protocol::DeviceEndpoint;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    async fn spawn_mock_router(router: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn validate_remote_node_url_accepts_loopback_http_and_https_origins() {
        assert_eq!(
            validate_remote_node_url("http://127.0.0.1:8788").unwrap(),
            "http://127.0.0.1:8788"
        );
        assert_eq!(
            validate_remote_node_url("HTTP://127.0.0.1:8788/").unwrap(),
            "http://127.0.0.1:8788"
        );
        assert_eq!(
            validate_remote_node_url("http://127.0.0.1:8788/.").unwrap(),
            "http://127.0.0.1:8788"
        );
        assert_eq!(
            validate_remote_node_url("http://127.0.0.2:8788").unwrap(),
            "http://127.0.0.2:8788"
        );
        assert_eq!(
            validate_remote_node_url("http://localhost:8788").unwrap(),
            "http://localhost:8788"
        );
        assert_eq!(
            validate_remote_node_url("HTTP://LOCALHOST:8788/").unwrap(),
            "http://localhost:8788"
        );
        assert_eq!(
            validate_remote_node_url("http://[::1]:8788").unwrap(),
            "http://[::1]:8788"
        );
        assert_eq!(
            validate_remote_node_url("https://[::1]:8443").unwrap(),
            "https://[::1]:8443"
        );
        assert_eq!(
            validate_remote_node_url("https://node.example.com:8443").unwrap(),
            "https://node.example.com:8443"
        );
        assert_eq!(
            validate_remote_node_url("HTTPS://NODE.EXAMPLE.COM:8443/").unwrap(),
            "https://node.example.com:8443"
        );
        assert_eq!(
            validate_remote_node_url("https://192.0.2.10:8443").unwrap(),
            "https://192.0.2.10:8443"
        );
    }

    #[test]
    fn validate_remote_node_url_rejects_plaintext_remote_and_malformed_urls() {
        for bad in [
            "",
            "   ",
            "http://127.0.0.1:8788\tbad",
            "\0http://127.0.0.1:8788",
            "http://192.168.1.10:8788",
            "http://node.example.com:8788",
            "HTTP://node.example.com:8788",
            "http://0.0.0.0:8788",
            "http://[::]:8788",
            "ftp://127.0.0.1:8788",
            "ws://127.0.0.1:8788",
            "http://127.0.0.1:8788/v1",
            "https://node.example.com:8443/api",
            "http://127.0.0.1:8788//",
            "https://user:pass@node.example.com:8443",
            "http://user@127.0.0.1:8788",
            "https://:pass@node.example.com:8443",
            "https://@node.example.com:8443",
            "https://node.example.com:8443?x=1",
            "https://node.example.com:8443#frag",
            "https://:8443",
            "http://127.0.0.1:99999",
            "not-a-url",
        ] {
            assert!(
                validate_remote_node_url(bad).is_err(),
                "expected validate_remote_node_url to reject '{bad}'"
            );
        }
    }

    #[test]
    fn parse_node_token_and_target_policy_fail_closed() {
        assert_eq!(parse_node_token(None).unwrap(), None);
        assert_eq!(
            parse_node_token(Some("node-token_ABC.123".to_string())).unwrap(),
            Some("node-token_ABC.123".to_string())
        );
        for bad in [
            "",
            "   ",
            "bad token",
            "bad\ntoken",
            "bad\0token",
            "bad-\u{00e9}",
        ] {
            let err = parse_node_token(Some(bad.to_string())).unwrap_err();
            assert!(!err.contains(bad) || bad.is_empty());
        }

        assert!(require_token_for_target("http://127.0.0.1:8788", None).is_ok());
        assert!(require_token_for_target("http://[::1]:8788", None).is_ok());
        assert!(require_token_for_target("http://localhost:8788", None).is_ok());
        assert!(require_token_for_target("https://127.0.0.1:8443", None).is_ok());
        assert!(require_token_for_target("https://192.0.2.10:8443", None).is_err());
        assert!(require_token_for_target("https://node.example.com:8443", None).is_err());
        assert!(require_token_for_target("https://0.0.0.0:8443", None).is_err());
        assert!(require_token_for_target("https://192.0.2.10:8443", Some("tok")).is_ok());
    }

    #[tokio::test]
    async fn connect_rejects_non_loopback_https_without_token_before_network() {
        let err = RemoteDeviceNode::connect_configured(
            "https://192.0.2.10:8443",
            &DeviceEndpoint::LocalDesktop,
            None,
        )
        .await
        .unwrap_err();
        match err {
            DeviceFactoryError::PermissionDenied { code, message } => {
                assert_eq!(code, AtomErrorCode::PermissionDenied);
                assert!(message.contains("OMNI_CUA_NODE_TOKEN"));
            }
            other => panic!("expected PermissionDenied, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn connect_sends_bearer_redacts_token_on_401_and_hides_token_in_debug() {
        let secret = "unit-node-secret-alpha-0123456789";
        let expected_auth = format!("Bearer {secret}");

        // 1. Upstream echoes token in a raw 401 body -> PermissionDenied + redacted.
        let echo_router = Router::new().route(
            "/node/v1/sessions",
            post({
                let secret = secret.to_string();
                move || {
                    let secret = secret.clone();
                    async move { (StatusCode::UNAUTHORIZED, format!("rejected token={secret}")) }
                }
            }),
        );
        let (echo_url, echo_srv) = spawn_mock_router(echo_router).await;
        let err = RemoteDeviceNode::connect_configured(
            &echo_url,
            &DeviceEndpoint::LocalDesktop,
            Some(secret.to_string()),
        )
        .await
        .unwrap_err();
        echo_srv.abort();
        match err {
            DeviceFactoryError::PermissionDenied { code, message } => {
                assert_eq!(code, AtomErrorCode::PermissionDenied);
                assert!(
                    !message.contains(secret),
                    "401 connect error must redact token: {message}"
                );
                assert!(message.contains("[REDACTED]"));
            }
            other => panic!("expected PermissionDenied for HTTP 401, got {other:?}"),
        }

        // 2. Connect succeeds with Bearer header; Debug omits token; runtime 401 maps to
        //    PermissionDenied with token redacted.
        let auth_router = Router::new()
            .route(
                "/node/v1/sessions",
                post({
                    let expected_auth = expected_auth.clone();
                    move |headers: HeaderMap| {
                        let expected_auth = expected_auth.clone();
                        async move {
                            let ok = headers
                                .get(axum::http::header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok())
                                == Some(expected_auth.as_str());
                            if !ok {
                                return StatusCode::UNAUTHORIZED.into_response();
                            }
                            (
                                StatusCode::CREATED,
                                axum::Json(NodeCreateSessionResponse {
                                    node_session_id: "node_000001".to_string(),
                                }),
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/node/v1/sessions/{id}/displays",
                get({
                    let secret = secret.to_string();
                    move || {
                        let secret = secret.clone();
                        async move { (StatusCode::UNAUTHORIZED, format!("expired token={secret}")) }
                    }
                }),
            )
            .route(
                "/node/v1/sessions/{id}/stop",
                post({
                    let secret = secret.to_string();
                    move || {
                        let secret = secret.clone();
                        async move { (StatusCode::UNAUTHORIZED, format!("stop denied {secret}")) }
                    }
                }),
            );
        let (auth_url, auth_srv) = spawn_mock_router(auth_router).await;
        let node = RemoteDeviceNode::connect_configured(
            &auth_url,
            &DeviceEndpoint::LocalDesktop,
            Some(secret.to_string()),
        )
        .await
        .unwrap();
        let dbg = format!("{node:?}");
        assert!(
            !dbg.contains(secret),
            "Debug output must omit auth_token: {dbg}"
        );

        let err = node.list_displays().await.unwrap_err();
        let stop_err = node.emergency_stop().await.unwrap_err();
        auth_srv.abort();
        let stop_msg = stop_err.to_string();
        assert!(
            !stop_msg.contains(secret),
            "emergency_stop 401 error must redact snapshotted token: {stop_msg}"
        );
        assert!(stop_msg.contains("[REDACTED]"));
        match err {
            DeviceNodeError::ActionFailed(ActionExecError::Driver { code, message }) => {
                assert_eq!(code, AtomErrorCode::PermissionDenied);
                assert!(
                    !message.contains(secret),
                    "runtime 401 error must redact token: {message}"
                );
                assert!(message.contains("[REDACTED]"));
            }
            other => panic!("expected PermissionDenied Driver error on runtime 401, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn client_never_follows_http_redirects_with_bearer_token() {
        let secret = "unit-node-secret-redirect-987654321";
        let sink_hits = Arc::new(AtomicUsize::new(0));
        let sink_router = Router::new().route(
            "/steal",
            post({
                let hits = Arc::clone(&sink_hits);
                move || {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }
            }),
        );
        let (sink_url, sink_srv) = spawn_mock_router(sink_router).await;

        let redirect_target = format!("{sink_url}/steal");
        let redirect_router = Router::new().route(
            "/node/v1/sessions",
            post(move || {
                let target = redirect_target.clone();
                async move {
                    (
                        StatusCode::TEMPORARY_REDIRECT,
                        [(axum::http::header::LOCATION, target)],
                    )
                }
            }),
        );
        let (redirect_url, redirect_srv) = spawn_mock_router(redirect_router).await;

        let res = RemoteDeviceNode::connect_configured(
            &redirect_url,
            &DeviceEndpoint::LocalDesktop,
            Some(secret.to_string()),
        )
        .await;
        redirect_srv.abort();
        sink_srv.abort();
        assert!(res.is_err(), "redirect response must fail closed");
        assert_eq!(
            sink_hits.load(Ordering::SeqCst),
            0,
            "redirect target must never receive forwarded Authorization header"
        );
    }
}
