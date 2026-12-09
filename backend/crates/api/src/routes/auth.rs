//! Login endpoints (optional login, `AUTH_ENABLED`).
//!
//! - `GET  /api/auth/status`   — is login on, is setup needed, who am I.
//! - `POST /api/auth/setup`    — create the first account (first run only).
//! - `POST /api/auth/login`    — username + password → session cookie.
//! - `POST /api/auth/logout`   — end the session.
//! - `POST /api/auth/password` — change the password (logged in).

use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, HeaderMap};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;

use crate::accounts;
use crate::auth::{resolve_principal, session_token, Principal};
use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

/// `GET /api/auth/status`
pub async fn status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !state.config.auth_enabled {
        return Ok(Json(serde_json::json!({
            "auth_enabled": false,
            "setup_required": false,
            "authenticated": true,
            "username": null,
        })));
    }
    let setup_required = !accounts::has_users(&state.pool)
        .await
        .map_err(ApiError::db)?;
    let principal = resolve_principal(&state, &headers).await?;
    let username = match &principal {
        Some(Principal::Session { user, .. }) => Some(user.username.clone()),
        _ => None,
    };
    Ok(Json(serde_json::json!({
        "auth_enabled": true,
        "setup_required": setup_required,
        "authenticated": principal.is_some(),
        "username": username,
    })))
}

fn with_cookie(cookie: String, body: serde_json::Value) -> Response {
    ([(header::SET_COOKIE, cookie)], Json(body)).into_response()
}

/// `POST /api/auth/setup` — only while no account exists.
pub async fn setup(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Credentials>,
) -> Result<Response, ApiError> {
    if !state.config.auth_enabled {
        return Err(ApiError::bad_request(
            "login is disabled (AUTH_ENABLED=false)",
        ));
    }
    let username = accounts::validate_username(&body.username).map_err(ApiError::bad_request)?;
    accounts::validate_password(&body.password).map_err(ApiError::bad_request)?;
    let user = accounts::create_first_user(&state.pool, &username, &body.password)
        .await
        .map_err(ApiError::db)?
        .ok_or_else(|| ApiError::conflict("setup is already complete — log in instead"))?;
    let token = accounts::create_session(&state.pool, user.id)
        .await
        .map_err(ApiError::db)?;
    tracing::info!(username = %user.username, "first account created");
    Ok(with_cookie(
        accounts::session_cookie(&token, state.config.cookie_secure),
        serde_json::json!({ "ok": true, "username": user.username }),
    ))
}

/// `POST /api/auth/login`
pub async fn login(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Credentials>,
) -> Result<Response, ApiError> {
    if !state.config.auth_enabled {
        return Err(ApiError::bad_request(
            "login is disabled (AUTH_ENABLED=false)",
        ));
    }
    let current_hash = accounts::password_hash_by_name(&state.pool, &body.username)
        .await
        .map_err(ApiError::db)?;
    if state
        .login_limiter
        .is_locked(&body.username, current_hash.as_deref())
    {
        tracing::warn!(username = %body.username.trim(), "login locked after repeated failures");
        return Err(ApiError::too_many_requests(
            "too many failed attempts — try again in 15 minutes, or reset the password inside the container: transflator reset-password <username>",
        ));
    }
    let user = accounts::authenticate(&state.pool, &body.username, &body.password)
        .await
        .map_err(ApiError::db)?;
    let Some(user) = user else {
        state
            .login_limiter
            .record_failure(&body.username, current_hash.as_deref());
        tracing::warn!(username = %body.username.trim(), "failed login");
        return Err(ApiError::unauthorized("wrong username or password"));
    };
    state.login_limiter.reset(&body.username);
    let token = accounts::create_session(&state.pool, user.id)
        .await
        .map_err(ApiError::db)?;
    tracing::info!(username = %user.username, "login");
    Ok(with_cookie(
        accounts::session_cookie(&token, state.config.cookie_secure),
        serde_json::json!({ "ok": true, "username": user.username }),
    ))
}

/// `POST /api/auth/logout` — always succeeds and clears the cookie.
pub async fn logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if let Some(token) = session_token(&headers) {
        accounts::delete_session(&state.pool, &token)
            .await
            .map_err(ApiError::db)?;
    }
    Ok(with_cookie(
        accounts::clear_cookie(state.config.cookie_secure),
        serde_json::json!({ "ok": true }),
    ))
}

#[derive(Debug, Deserialize)]
pub struct ChangePassword {
    pub current_password: String,
    pub new_password: String,
}

/// `POST /api/auth/password` — needs a browser session (not the API token).
pub async fn change_password(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<Principal>>,
    Json(body): Json<ChangePassword>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Some(Extension(Principal::Session { user, token })) = principal else {
        return Err(ApiError::bad_request(
            "password can only be changed from a logged-in browser session",
        ));
    };
    let hash = accounts::password_hash_of(&state.pool, user.id)
        .await
        .map_err(ApiError::db)?
        .ok_or_else(|| ApiError::unauthorized("account no longer exists"))?;
    if !accounts::verify_password_blocking(&body.current_password, &hash).await {
        return Err(ApiError::bad_request("current password is wrong"));
    }
    accounts::validate_password(&body.new_password).map_err(ApiError::bad_request)?;
    accounts::change_password(&state.pool, user.id, &body.new_password, Some(&token))
        .await
        .map_err(ApiError::db)?;
    tracing::info!(username = %user.username, "password changed");
    Ok(Json(serde_json::json!({ "ok": true })))
}
