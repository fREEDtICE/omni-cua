//! Bearer token loading, non-loopback bind policy, and constant-time `/node/v1/*` auth middleware.

use axum::Json;
use axum::extract::{Request, State};
use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use omni_cua_protocol::AtomErrorCode;
use omni_cua_runtime::{NodeErrorBody, NodeErrorKind};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::sync::Arc;

pub(crate) const DEFAULT_NODE_TOKEN_ENV: &str = "OMNI_CUA_NODE_TOKEN";

/// Validates that an env variable name matches `[A-Z_][A-Z0-9_]*` so plaintext tokens passed by
/// mistake on CLI flags are rejected fail-closed without echoing the argument.
pub(crate) fn validate_token_env_name(name: &str) -> Result<(), String> {
    let bytes = name.as_bytes();
    let valid = !bytes.is_empty()
        && (bytes[0].is_ascii_uppercase() || bytes[0] == b'_')
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_');
    if !valid {
        return Err(
            "auth token env var name must match [A-Z_][A-Z0-9_]* (supply an env var name, never a raw token)"
                .to_string(),
        );
    }
    Ok(())
}

/// Pure fail-closed token validator taking `Option<String>` so unit tests never mutate process env.
/// When `required` is `true` (explicit `--auth-token-env`), an unset env var is rejected fail-closed.
pub(crate) fn parse_auth_token(
    raw: Option<String>,
    env_name: &str,
    required: bool,
) -> Result<Option<Arc<str>>, String> {
    let Some(val) = raw else {
        if required {
            return Err(format!(
                "explicitly configured auth token env var {env_name} is not set"
            ));
        }
        return Ok(None);
    };
    if val.is_empty() || !val.is_ascii() || val.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!(
            "{env_name} must be non-empty printable ASCII without whitespace or control characters"
        ));
    }
    Ok(Some(Arc::<str>::from(val)))
}

/// Loads and validates the Bearer token from `env_name`. When `required` is `true`, a missing
/// environment variable fails closed even for loopback binds.
pub(crate) fn load_auth_token_from_env(
    env_name: &str,
    required: bool,
) -> Result<Option<Arc<str>>, String> {
    validate_token_env_name(env_name)?;
    match std::env::var(env_name) {
        Ok(val) => parse_auth_token(Some(val), env_name, required),
        Err(std::env::VarError::NotPresent) => parse_auth_token(None, env_name, required),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{env_name} must be valid UTF-8")),
    }
}

/// Refuses to serve unauthenticated on any non-loopback interface (`0.0.0.0`, `::`, LAN/WAN IPs).
pub(crate) fn ensure_bind_auth_policy(
    local_addr: SocketAddr,
    auth_token: Option<&Arc<str>>,
    token_env: &str,
) -> Result<(), String> {
    if !local_addr.ip().is_loopback() && auth_token.is_none() {
        return Err(format!(
            "refusing to bind omni-cua-node-server to non-loopback address {local_addr} without {token_env} set"
        ));
    }
    Ok(())
}

/// Constant-time SHA-256 digest equality with full 32-byte XOR fold (zero length leak, zero
/// short-circuit).
pub(crate) fn constant_time_token_eq(presented: &str, expected: &str) -> bool {
    let presented_digest = Sha256::digest(presented.as_bytes());
    let expected_digest = Sha256::digest(expected.as_bytes());
    let mut diff = 0u8;
    for (a, b) in presented_digest.iter().zip(expected_digest.iter()) {
        diff |= a ^ b;
    }
    std::hint::black_box(diff) == 0
}

/// Validates a single `Authorization: Bearer <token>` header against `expected`.
/// Rejects missing headers, duplicate `Authorization` headers, non-UTF8 bytes, or wrong schemes.
pub(crate) fn authorize_headers(headers: &HeaderMap, expected: &str) -> bool {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let Some(header_val) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    let Ok(raw) = header_val.to_str() else {
        return false;
    };
    let Some(presented) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    if presented.is_empty() {
        return false;
    }
    constant_time_token_eq(presented, expected)
}

/// Axum middleware enforcing constant-time Bearer token auth on `/node/v1/*` routes.
pub(crate) async fn require_bearer_auth(
    State(expected): State<Arc<str>>,
    req: Request,
    next: Next,
) -> Response {
    if authorize_headers(req.headers(), &expected) {
        next.run(req).await
    } else {
        unauthorized_response()
    }
}

fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(WWW_AUTHENTICATE, "Bearer")],
        Json(NodeErrorBody {
            kind: NodeErrorKind::PermissionDenied,
            error_code: AtomErrorCode::PermissionDenied,
            message: "missing or invalid node authentication token".to_string(),
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use omni_cua_runtime::NativeDesktopDeviceFactory;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn send_raw_http(addr: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf).to_string()
    }

    #[test]
    fn validate_token_env_name_enforces_ascii_identifier() {
        for ok in ["OMNI_CUA_NODE_TOKEN", "_CUSTOM_1", "A", "NODE_TOKEN_2"] {
            assert!(validate_token_env_name(ok).is_ok(), "should accept {ok}");
        }
        for bad in [
            "",
            "1BAD",
            "lowercase",
            "raw-secret-token",
            "OMNI=VAL",
            "OMNI TOKEN",
        ] {
            let err = validate_token_env_name(bad).unwrap_err();
            assert!(!err.contains(bad) || bad.is_empty());
        }
    }

    #[test]
    fn parse_auth_token_is_fail_closed() {
        assert!(
            parse_auth_token(None, DEFAULT_NODE_TOKEN_ENV, false)
                .unwrap()
                .is_none()
        );
        let missing_required = parse_auth_token(None, "PROD_NODE_TOKEN", true).unwrap_err();
        assert!(missing_required.contains("PROD_NODE_TOKEN"));

        let parsed = parse_auth_token(
            Some("node-secret_XYZ.0123".to_string()),
            DEFAULT_NODE_TOKEN_ENV,
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(parsed.as_ref(), "node-secret_XYZ.0123");

        for bad in [
            "",
            "   ",
            "tok with space",
            "tok\nnewline",
            "tok\0nul",
            "tok-\u{00e9}",
        ] {
            let err =
                parse_auth_token(Some(bad.to_string()), DEFAULT_NODE_TOKEN_ENV, false).unwrap_err();
            assert!(!err.contains(bad) || bad.is_empty());
        }
    }

    #[test]
    fn ensure_bind_auth_policy_blocks_non_loopback_without_token() {
        let tok = Arc::<str>::from("test-secret-token-123456");
        let v4_lo = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8788);
        let v6_lo = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 8788);
        let v4_any = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8788);
        let v6_any = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 8788);
        let lan = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)), 8788);

        assert!(ensure_bind_auth_policy(v4_lo, None, DEFAULT_NODE_TOKEN_ENV).is_ok());
        assert!(ensure_bind_auth_policy(v6_lo, None, DEFAULT_NODE_TOKEN_ENV).is_ok());
        assert!(ensure_bind_auth_policy(v4_any, None, DEFAULT_NODE_TOKEN_ENV).is_err());
        assert!(ensure_bind_auth_policy(v6_any, None, DEFAULT_NODE_TOKEN_ENV).is_err());
        assert!(ensure_bind_auth_policy(lan, None, DEFAULT_NODE_TOKEN_ENV).is_err());

        assert!(ensure_bind_auth_policy(v4_any, Some(&tok), DEFAULT_NODE_TOKEN_ENV).is_ok());
        assert!(ensure_bind_auth_policy(v6_any, Some(&tok), DEFAULT_NODE_TOKEN_ENV).is_ok());
        assert!(ensure_bind_auth_policy(lan, Some(&tok), DEFAULT_NODE_TOKEN_ENV).is_ok());
    }

    #[test]
    fn constant_time_eq_and_authorize_headers_enforce_strict_bearer() {
        let expected = "exact-node-secret-9876543210";
        assert!(constant_time_token_eq(expected, expected));
        assert!(!constant_time_token_eq(
            "exact-node-secret-987654321",
            expected
        ));
        assert!(!constant_time_token_eq(
            "exact-node-secret-98765432101",
            expected
        ));
        assert!(!constant_time_token_eq("", expected));

        // Missing header.
        let headers = HeaderMap::new();
        assert!(!authorize_headers(&headers, expected));

        // Valid single Bearer header.
        let mut ok_headers = HeaderMap::new();
        ok_headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {expected}")).unwrap(),
        );
        assert!(authorize_headers(&ok_headers, expected));

        // Duplicate Authorization headers (even both valid) must fail.
        let mut dup_headers = ok_headers.clone();
        dup_headers.append(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {expected}")).unwrap(),
        );
        assert!(!authorize_headers(&dup_headers, expected));

        // Wrong scheme, lowercase scheme, empty Bearer, extra space, non-UTF8.
        for bad_val in [
            format!("bearer {expected}"),
            format!("Basic {expected}"),
            "Bearer ".to_string(),
            format!("Bearer  {expected}"),
            expected.to_string(),
        ] {
            let mut h = HeaderMap::new();
            h.insert(AUTHORIZATION, HeaderValue::from_str(&bad_val).unwrap());
            assert!(!authorize_headers(&h, expected), "must reject '{bad_val}'");
        }
        let mut non_utf8 = HeaderMap::new();
        non_utf8.insert(
            AUTHORIZATION,
            HeaderValue::from_bytes(b"Bearer \xff\xfe").unwrap(),
        );
        assert!(!authorize_headers(&non_utf8, expected));
    }

    #[tokio::test]
    async fn middleware_protects_node_v1_and_keeps_health_public() {
        let token = Arc::<str>::from("router-unit-secret-0123456789");
        let app = crate::build_test_router(
            Arc::new(NativeDesktopDeviceFactory),
            Some(Arc::clone(&token)),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let health_resp = send_raw_http(
            addr,
            &format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(health_resp.starts_with("HTTP/1.1 200 "), "{health_resp}");

        let body = r#"{"endpoint":{"kind":"android_scrcpy","video_addr":"127.0.0.1:1","control_addr":"127.0.0.1:2","adb_target":"emu"}}"#;

        // Unauthenticated -> 401 with structured NodeErrorBody.
        let unauth_resp = send_raw_http(
            addr,
            &format!(
                "POST /node/v1/sessions HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        )
        .await;
        assert!(unauth_resp.starts_with("HTTP/1.1 401 "), "{unauth_resp}");
        assert!(!unauth_resp.contains(token.as_ref()));
        let (_, json_str) = unauth_resp.split_once("\r\n\r\n").unwrap();
        let parsed: NodeErrorBody = serde_json::from_str(json_str).unwrap();
        assert_eq!(parsed.kind, NodeErrorKind::PermissionDenied);
        assert_eq!(parsed.error_code, AtomErrorCode::PermissionDenied);

        // Unauthenticated /frames and /atoms endpoints must also return 401 before session lookup.
        for path in [
            "/node/v1/sessions/node_000001/frames",
            "/node/v1/sessions/node_000001/atoms",
        ] {
            let resp = send_raw_http(
                addr,
                &format!(
                    "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                ),
            )
            .await;
            assert!(
                resp.starts_with("HTTP/1.1 401 "),
                "expected 401 for unauthenticated {path}, got: {resp}"
            );
        }

        // Duplicate Authorization -> 401.
        let dup_resp = send_raw_http(
            addr,
            &format!(
                "POST /node/v1/sessions HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAuthorization: Bearer {token}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        )
        .await;
        assert!(dup_resp.starts_with("HTTP/1.1 401 "), "{dup_resp}");

        // Valid Bearer -> passes middleware and reaches handler (501 for android_scrcpy).
        let ok_resp = send_raw_http(
            addr,
            &format!(
                "POST /node/v1/sessions HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        )
        .await;
        assert!(ok_resp.starts_with("HTTP/1.1 501 "), "{ok_resp}");

        srv.abort();
    }
}
