//! Request guards for `/api/*`.
//!
//! 1. **Origin check** (always on): a request carrying an `Origin` header that
//!    does not match the `Host` it was sent to is refused. The SPA is served
//!    from the same origin, so this only blocks other web sites from driving
//!    the API from a visitor's browser (CSRF / cross-site WebSocket).
//! 2. **Login** (`AUTH_ENABLED`, default on): every `/api` route except the
//!    public auth endpoints and `/api/healthz` needs either a valid session
//!    cookie (browser) or `Authorization: Bearer <API token>` (scripts; the
//!    token comes from Settings or the `AUTH_TOKEN` env var). Until the first
//!    account exists the API answers `401 setup_required`.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap};
use axum::middleware::Next;
use axum::response::Response;
use transflator_config::settings::{keys, SettingsStore};

use crate::accounts::{self, User};
use crate::error::ApiError;
use crate::state::AppState;

/// Paths reachable without logging in.
const PUBLIC_PATHS: &[&str] = &[
    "/api/healthz",
    "/api/auth/status",
    "/api/auth/setup",
    "/api/auth/login",
    "/api/auth/logout",
];

/// The authenticated principal, inserted into request extensions.
#[derive(Debug, Clone)]
pub enum Principal {
    /// Login is disabled (`AUTH_ENABLED=false`).
    Anonymous,
    /// A browser session for this user.
    Session { user: User, token: String },
    /// A script using the API token.
    ApiToken,
}

pub async fn require_auth(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let path = req.uri().path().to_string();
    if !path.starts_with("/api/") && path != "/api" {
        return Ok(next.run(req).await);
    }

    if !same_origin(req.headers(), &state.config.allowed_origins) {
        let h = req.headers();
        let show = |name: &str| {
            h.get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("-")
                .to_string()
        };
        tracing::warn!(
            path,
            origin = %show("origin"),
            host = %show("host"),
            x_forwarded_host = %show("x-forwarded-host"),
            "cross-origin API request refused — behind a reverse proxy, pass the \
             original Host or X-Forwarded-Host, or add the origin to ALLOWED_ORIGINS"
        );
        return Err(ApiError::forbidden("cross-origin request refused"));
    }

    if PUBLIC_PATHS.contains(&path.as_str()) {
        return Ok(next.run(req).await);
    }
    if !state.config.auth_enabled {
        req.extensions_mut().insert(Principal::Anonymous);
        return Ok(next.run(req).await);
    }

    match resolve_principal(&state, req.headers()).await? {
        Some(p) => {
            req.extensions_mut().insert(p);
            Ok(next.run(req).await)
        }
        None => {
            let setup = !accounts::has_users(&state.pool)
                .await
                .map_err(ApiError::db)?;
            if setup {
                Err(ApiError::setup_required())
            } else {
                Err(ApiError::unauthorized("login required"))
            }
        }
    }
}

/// Work out who is calling: a session cookie or the API token. `None` when
/// neither is present or valid.
pub async fn resolve_principal(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<Principal>, ApiError> {
    if let Some(token) = session_token(headers) {
        if let Some(user) = accounts::session_user(&state.pool, &token)
            .await
            .map_err(ApiError::db)?
        {
            return Ok(Some(Principal::Session { user, token }));
        }
    }
    if let Some(provided) = bearer_token(headers) {
        let expected = api_token(state).await?;
        if !expected.is_empty() && constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
            return Ok(Some(Principal::ApiToken));
        }
        tracing::warn!("invalid API token");
    }
    Ok(None)
}

/// The effective API token: Settings first, then `AUTH_TOKEN`. Empty = none.
async fn api_token(state: &AppState) -> Result<String, ApiError> {
    let settings = SettingsStore::new(&state.pool, &state.secrets);
    let stored = settings
        .get_secret(keys::AUTH_TOKEN)
        .await
        .map_err(ApiError::db)?;
    Ok(stored
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| state.config.auth_token.clone())
        .trim()
        .to_string())
}

/// The session token from the request's cookies, if any.
pub fn session_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(accounts::token_from_cookie_header)
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let t = v.strip_prefix("Bearer ")?.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// False only when an `Origin` header is present and names a different
/// host + port than the request was sent to. Requests without `Origin`
/// (same-origin GETs, curl, scripts) pass.
///
/// The request's host is taken from `Host`, `X-Forwarded-Host` or the
/// `host=` of a `Forwarded` header, so it works behind reverse proxies that
/// either keep `Host` (Caddy, Traefik, Nginx Proxy Manager) or report the
/// original in a forwarded header. `allowed` (ALLOWED_ORIGINS) lists extra
/// origins for proxies that do neither.
fn same_origin(headers: &HeaderMap, allowed: &[String]) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    // Opaque origins (sandboxed iframes, file://) send "null".
    let Some((scheme, origin_host, origin_port)) = parse_origin(origin) else {
        return false;
    };
    if allowed.iter().any(|a| {
        parse_origin(a).is_some_and(|(s, h, p)| s == scheme && h == origin_host && p == origin_port)
    }) {
        return true;
    }
    let default_port = default_port(&scheme);
    let first = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(|v| v.trim().to_string())
    };
    let forwarded = first("forwarded").and_then(|v| {
        v.split(';').find_map(|part| {
            let (k, val) = part.split_once('=')?;
            k.trim()
                .eq_ignore_ascii_case("host")
                .then(|| val.trim().trim_matches('"').to_string())
        })
    });
    [first("host"), first("x-forwarded-host"), forwarded]
        .into_iter()
        .flatten()
        .filter_map(|h| split_host_port(&h, default_port))
        .any(|(h, p)| h == origin_host && p == origin_port)
}

fn default_port(scheme: &str) -> u16 {
    if scheme == "https" {
        443
    } else {
        80
    }
}

/// `https://Host:8443/` → ("https", "host", 8443). None for "null" or junk.
fn parse_origin(origin: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = origin.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let (host, port) = split_host_port(rest.trim_end_matches('/'), default_port(&scheme))?;
    Some((scheme, host, port))
}

/// `host[:port]` or `[v6]:port` → (lowercase host, port or `default`).
fn split_host_port(s: &str, default: u16) -> Option<(String, u16)> {
    let s = s.trim();
    if s.is_empty() || s.contains('/') {
        return None;
    }
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (h, after) = rest.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None if after.is_empty() => default,
            None => return None,
        };
        (format!("[{h}]"), port)
    } else {
        match s.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().ok()?),
            None => (s.to_string(), default),
        }
    };
    Some((host.to_ascii_lowercase(), port))
}

/// Constant-time byte comparison to avoid a timing oracle on the token.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(k.clone(), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    fn same_origin_default(h: &HeaderMap) -> bool {
        same_origin(h, &[])
    }

    #[test]
    fn origin_check_behind_reverse_proxies() {
        let xfh = header::HeaderName::from_static("x-forwarded-host");
        let fwd = header::HeaderName::from_static("forwarded");
        // Proxy keeps Host (Caddy, Traefik, NPM); default port omitted.
        assert!(same_origin_default(&headers(&[
            (header::HOST, "subs.example.com"),
            (header::ORIGIN, "https://subs.example.com"),
        ])));
        // Proxy adds the default port to X-Forwarded-Host.
        assert!(same_origin_default(&headers(&[
            (header::HOST, "transflator:8080"),
            (xfh.clone(), "subs.example.com:443"),
            (header::ORIGIN, "https://subs.example.com"),
        ])));
        // RFC 7239 Forwarded header.
        assert!(same_origin_default(&headers(&[
            (header::HOST, "transflator:8080"),
            (fwd, "for=10.0.0.2;host=\"subs.example.com\";proto=https"),
            (header::ORIGIN, "https://subs.example.com"),
        ])));
        // Plain nginx default: Host rewritten, nothing forwarded → refused...
        let rewritten = headers(&[
            (header::HOST, "transflator:8080"),
            (header::ORIGIN, "https://subs.example.com"),
        ]);
        assert!(!same_origin_default(&rewritten));
        // ...unless the origin is listed in ALLOWED_ORIGINS.
        assert!(same_origin(
            &rewritten,
            &["https://subs.example.com".into()]
        ));
        assert!(!same_origin(
            &rewritten,
            &["http://subs.example.com".into()]
        ));
        // A forwarded header can't smuggle in a different site.
        assert!(!same_origin_default(&headers(&[
            (header::HOST, "nas:8080"),
            (xfh, "nas:8080"),
            (header::ORIGIN, "https://evil.example"),
        ])));
        // IPv6 literal.
        assert!(same_origin_default(&headers(&[
            (header::HOST, "[::1]:8080"),
            (header::ORIGIN, "http://[::1]:8080"),
        ])));
    }

    #[test]
    fn origin_check() {
        assert!(same_origin_default(&headers(&[(header::HOST, "nas:8080")])));
        assert!(same_origin_default(&headers(&[
            (header::HOST, "nas:8080"),
            (header::ORIGIN, "http://nas:8080"),
        ])));
        assert!(same_origin_default(&headers(&[
            (header::HOST, "NAS:8080"),
            (header::ORIGIN, "https://nas:8080"),
        ])));
        assert!(!same_origin_default(&headers(&[
            (header::HOST, "nas:8080"),
            (header::ORIGIN, "https://evil.example"),
        ])));
        assert!(!same_origin_default(&headers(&[
            (header::HOST, "nas:8080"),
            (header::ORIGIN, "http://nas:9090"),
        ])));
        assert!(!same_origin_default(&headers(&[
            (header::HOST, "nas:8080"),
            (header::ORIGIN, "null"),
        ])));
        // Reverse proxy rewriting Host.
        assert!(same_origin_default(&headers(&[
            (header::HOST, "127.0.0.1:8080"),
            (
                header::HeaderName::from_static("x-forwarded-host"),
                "subs.example.com"
            ),
            (header::ORIGIN, "https://subs.example.com"),
        ])));
    }

    #[test]
    fn bearer_and_cookie_extraction() {
        let h = headers(&[
            (header::AUTHORIZATION, "Bearer  abc "),
            (header::COOKIE, "x=1; tf_session=tok"),
        ]);
        assert_eq!(bearer_token(&h).as_deref(), Some("abc"));
        assert_eq!(session_token(&h).as_deref(), Some("tok"));
        assert_eq!(
            bearer_token(&headers(&[(header::AUTHORIZATION, "Basic x")])),
            None
        );
    }

    #[test]
    fn constant_time_eq_works() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secrex"));
        assert!(!constant_time_eq(b"secret", b"secret!"));
    }
}
