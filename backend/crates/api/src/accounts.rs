//! Local user accounts and login sessions (optional login, `AUTH_ENABLED`).
//!
//! - Passwords are hashed with Argon2id (PHC string in `users.password_hash`).
//! - A session is a random 256-bit token handed to the browser in an
//!   `HttpOnly; SameSite=Strict` cookie; only its SHA-256 is stored.
//! - The first account is created through the first-run setup screen; until
//!   then the API answers `setup_required`.

use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::Argon2;
use base64::Engine as _;
use chrono::{Duration, Utc};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};

/// Name of the session cookie.
pub const SESSION_COOKIE: &str = "tf_session";
/// Session lifetime; extended (sliding) when less than half remains.
pub const SESSION_TTL_DAYS: i64 = 30;

pub const USERNAME_MAX: usize = 64;
pub const PASSWORD_MIN: usize = 8;
pub const PASSWORD_MAX: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: i64,
    pub username: String,
}

/// Validate a username for account creation.
pub fn validate_username(username: &str) -> Result<String, String> {
    let u = username.trim();
    if u.is_empty() {
        return Err("username must not be empty".into());
    }
    if u.chars().count() > USERNAME_MAX {
        return Err(format!(
            "username is too long (max {USERNAME_MAX} characters)"
        ));
    }
    if u.chars().any(|c| c.is_control()) {
        return Err("username must not contain control characters".into());
    }
    Ok(u.to_string())
}

/// Validate a new password.
pub fn validate_password(password: &str) -> Result<(), String> {
    let n = password.chars().count();
    if n < PASSWORD_MIN {
        return Err(format!(
            "password must be at least {PASSWORD_MIN} characters"
        ));
    }
    if n > PASSWORD_MAX {
        return Err(format!(
            "password is too long (max {PASSWORD_MAX} characters)"
        ));
    }
    Ok(())
}

/// Hash a password (Argon2id, random salt).
pub fn hash_password(password: &str) -> anyhow::Result<String> {
    // Generates a random salt from the OS.
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| anyhow::anyhow!("password hashing failed: {e}"))
}

/// Verify a password against a stored PHC hash. A malformed hash never matches.
pub fn verify_password(password: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

/// [`hash_password`] off the async runtime (Argon2 is deliberately slow).
pub async fn hash_password_blocking(password: &str) -> anyhow::Result<String> {
    let pw = password.to_string();
    tokio::task::spawn_blocking(move || hash_password(&pw)).await?
}

/// [`verify_password`] off the async runtime.
pub async fn verify_password_blocking(password: &str, hash: &str) -> bool {
    let (pw, h) = (password.to_string(), hash.to_string());
    tokio::task::spawn_blocking(move || verify_password(&pw, &h))
        .await
        .unwrap_or(false)
}

/// A hash of a throwaway password, verified against when the username does not
/// exist so a failed login takes about as long either way.
fn dummy_hash() -> &'static str {
    static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DUMMY.get_or_init(|| hash_password("dummy-password-for-timing").unwrap_or_default())
}

fn token_hash(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// True when at least one account exists (setup is done).
pub async fn has_users(pool: &SqlitePool) -> anyhow::Result<bool> {
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
        .fetch_one(pool)
        .await?;
    Ok(n > 0)
}

/// Create the first account. Returns `Ok(None)` when an account already
/// exists (setup was completed, possibly by a concurrent request).
pub async fn create_first_user(
    pool: &SqlitePool,
    username: &str,
    password: &str,
) -> anyhow::Result<Option<User>> {
    let hash = hash_password_blocking(password).await?;
    let now = Utc::now().to_rfc3339();
    // Atomic "only if empty": two concurrent setups cannot both succeed.
    let res = sqlx::query(
        "INSERT INTO users (username, password_hash, created_at) \
         SELECT ?, ?, ? WHERE NOT EXISTS (SELECT 1 FROM users)",
    )
    .bind(username)
    .bind(&hash)
    .bind(&now)
    .execute(pool)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(None);
    }
    Ok(Some(User {
        id: res.last_insert_rowid(),
        username: username.to_string(),
    }))
}

/// Check a username/password pair.
pub async fn authenticate(
    pool: &SqlitePool,
    username: &str,
    password: &str,
) -> anyhow::Result<Option<User>> {
    let row = sqlx::query("SELECT id, username, password_hash FROM users WHERE username = ?")
        .bind(username.trim())
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else {
        let dummy = tokio::task::spawn_blocking(|| dummy_hash().to_string()).await?;
        let _ = verify_password_blocking(password, &dummy).await;
        return Ok(None);
    };
    let hash: String = row.try_get(2)?;
    if !verify_password_blocking(password, &hash).await {
        return Ok(None);
    }
    Ok(Some(User {
        id: row.try_get(0)?,
        username: row.try_get(1)?,
    }))
}

/// Change a user's password and end all of their other sessions.
pub async fn change_password(
    pool: &SqlitePool,
    user_id: i64,
    new_password: &str,
    keep_session_token: Option<&str>,
) -> anyhow::Result<()> {
    let hash = hash_password_blocking(new_password).await?;
    sqlx::query("UPDATE users SET password_hash = ? WHERE id = ?")
        .bind(&hash)
        .bind(user_id)
        .execute(pool)
        .await?;
    let keep = keep_session_token.map(token_hash).unwrap_or_default();
    sqlx::query("DELETE FROM sessions WHERE user_id = ? AND token_hash != ?")
        .bind(user_id)
        .bind(&keep)
        .execute(pool)
        .await?;
    Ok(())
}

/// Fetch the stored hash for a user (to verify the current password).
pub async fn password_hash_of(pool: &SqlitePool, user_id: i64) -> anyhow::Result<Option<String>> {
    let row = sqlx::query("SELECT password_hash FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    Ok(match row {
        Some(r) => Some(r.try_get(0)?),
        None => None,
    })
}

/// Fetch the stored hash for a username (case-insensitive), if the user exists.
pub async fn password_hash_by_name(
    pool: &SqlitePool,
    username: &str,
) -> anyhow::Result<Option<String>> {
    let row = sqlx::query("SELECT password_hash FROM users WHERE username = ?")
        .bind(username.trim())
        .fetch_optional(pool)
        .await?;
    Ok(match row {
        Some(r) => Some(r.try_get(0)?),
        None => None,
    })
}

/// All usernames, oldest first (for the `list-users` command).
pub async fn list_usernames(pool: &SqlitePool) -> anyhow::Result<Vec<String>> {
    let rows = sqlx::query("SELECT username FROM users ORDER BY id")
        .fetch_all(pool)
        .await?;
    rows.iter()
        .map(|r| r.try_get::<String, _>(0).map_err(Into::into))
        .collect()
}

/// Set a new password for `username` and end all of their sessions.
/// Returns false when there is no such user.
pub async fn reset_password(
    pool: &SqlitePool,
    username: &str,
    new_password: &str,
) -> anyhow::Result<bool> {
    let row = sqlx::query("SELECT id FROM users WHERE username = ?")
        .bind(username.trim())
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let id: i64 = row.try_get(0)?;
    change_password(pool, id, new_password, None).await?;
    Ok(true)
}

/// Create a session for `user_id` and return the raw token for the cookie.
pub async fn create_session(pool: &SqlitePool, user_id: i64) -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes);
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let now = Utc::now();
    let expires = now + Duration::days(SESSION_TTL_DAYS);
    // Housekeeping: drop expired sessions whenever a new one is made.
    sqlx::query("DELETE FROM sessions WHERE expires_at < ?")
        .bind(now.to_rfc3339())
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO sessions (token_hash, user_id, created_at, expires_at) VALUES (?, ?, ?, ?)",
    )
    .bind(token_hash(&token))
    .bind(user_id)
    .bind(now.to_rfc3339())
    .bind(expires.to_rfc3339())
    .execute(pool)
    .await?;
    Ok(token)
}

/// Resolve a session token to its user, sliding the expiry forward when less
/// than half of the lifetime remains. Expired or unknown tokens yield `None`.
pub async fn session_user(pool: &SqlitePool, token: &str) -> anyhow::Result<Option<User>> {
    let hash = token_hash(token);
    let row = sqlx::query(
        "SELECT u.id, u.username, s.expires_at FROM sessions s \
         JOIN users u ON u.id = s.user_id WHERE s.token_hash = ?",
    )
    .bind(&hash)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let expires_at: String = row.try_get(2)?;
    let now = Utc::now();
    let expires = chrono::DateTime::parse_from_rfc3339(&expires_at)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or(now);
    if expires <= now {
        sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
            .bind(&hash)
            .execute(pool)
            .await?;
        return Ok(None);
    }
    if expires - now < Duration::days(SESSION_TTL_DAYS / 2) {
        sqlx::query("UPDATE sessions SET expires_at = ? WHERE token_hash = ?")
            .bind((now + Duration::days(SESSION_TTL_DAYS)).to_rfc3339())
            .bind(&hash)
            .execute(pool)
            .await?;
    }
    Ok(Some(User {
        id: row.try_get(0)?,
        username: row.try_get(1)?,
    }))
}

/// End a session (logout).
pub async fn delete_session(pool: &SqlitePool, token: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
        .bind(token_hash(token))
        .execute(pool)
        .await?;
    Ok(())
}

/// `Set-Cookie` value carrying a new session token.
pub fn session_cookie(token: &str, secure: bool) -> String {
    let max_age = SESSION_TTL_DAYS * 24 * 60 * 60;
    let secure = if secure { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age}{secure}"
    )
}

/// `Set-Cookie` value that removes the session cookie.
pub fn clear_cookie(secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("{SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{secure}")
}

/// Read the session token from a `Cookie` header.
pub fn token_from_cookie_header(header: &str) -> Option<String> {
    header.split(';').find_map(|part| {
        let (name, value) = part.trim().split_once('=')?;
        (name == SESSION_COOKIE && !value.is_empty()).then(|| value.to_string())
    })
}

/// In-memory brute-force brake for the login endpoint: after
/// `MAX_FAILURES` failed attempts for a username within `WINDOW`, further
/// attempts are refused until the window passes.
#[derive(Default)]
pub struct LoginLimiter {
    failures: std::sync::Mutex<std::collections::HashMap<String, Failures>>,
}

/// Failed attempts for one username. `hash` is the password hash at the time
/// of the failures: when it changes (password reset with the `reset-password`
/// command inside the container), the lock is lifted.
struct Failures {
    count: u32,
    since: std::time::Instant,
    hash: Option<String>,
}

impl LoginLimiter {
    pub const MAX_FAILURES: u32 = 5;
    pub const WINDOW: std::time::Duration = std::time::Duration::from_secs(15 * 60);

    fn key(username: &str) -> String {
        username.trim().to_lowercase()
    }

    /// True when the username is currently locked out. `current_hash` is the
    /// user's password hash now; a changed hash lifts the lock.
    pub fn is_locked(&self, username: &str, current_hash: Option<&str>) -> bool {
        let mut map = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        let key = Self::key(username);
        match map.get(&key) {
            Some(f) if f.since.elapsed() < Self::WINDOW && f.hash.as_deref() == current_hash => {
                f.count >= Self::MAX_FAILURES
            }
            Some(_) => {
                map.remove(&key);
                false
            }
            None => false,
        }
    }

    pub fn record_failure(&self, username: &str, current_hash: Option<&str>) {
        let mut map = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = || Failures {
            count: 0,
            since: std::time::Instant::now(),
            hash: current_hash.map(str::to_string),
        };
        let entry = map.entry(Self::key(username)).or_insert_with(fresh);
        if entry.since.elapsed() >= Self::WINDOW || entry.hash.as_deref() != current_hash {
            *entry = fresh();
        }
        entry.count += 1;
    }

    pub fn reset(&self, username: &str) {
        let mut map = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&Self::key(username));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use transflator_config::db;

    async fn pool() -> (SqlitePool, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let pool = db::init_pool(&dir.path().join("a.db")).await.unwrap();
        (pool, dir)
    }

    #[test]
    fn password_hash_roundtrip() {
        let h = hash_password("correct horse").unwrap();
        assert!(h.starts_with("$argon2id$"));
        assert!(verify_password("correct horse", &h));
        assert!(!verify_password("wrong horse", &h));
        assert!(!verify_password("x", "not-a-hash"));
    }

    #[test]
    fn username_and_password_rules() {
        assert_eq!(validate_username("  admin ").unwrap(), "admin");
        assert!(validate_username("").is_err());
        assert!(validate_username(&"x".repeat(65)).is_err());
        assert!(validate_password("short").is_err());
        assert!(validate_password("long enough").is_ok());
    }

    #[test]
    fn cookie_parsing() {
        assert_eq!(
            token_from_cookie_header("a=1; tf_session=abc; b=2").as_deref(),
            Some("abc")
        );
        assert_eq!(token_from_cookie_header("tf_session="), None);
        assert_eq!(token_from_cookie_header("other=x"), None);
        assert!(session_cookie("t", true).contains("; Secure"));
        assert!(session_cookie("t", false).contains("HttpOnly; SameSite=Strict"));
    }

    #[tokio::test]
    async fn first_user_only_once_and_login_works() {
        let (pool, _dir) = pool().await;
        assert!(!has_users(&pool).await.unwrap());
        let u = create_first_user(&pool, "admin", "password1")
            .await
            .unwrap()
            .unwrap();
        assert!(has_users(&pool).await.unwrap());
        assert!(create_first_user(&pool, "other", "password2")
            .await
            .unwrap()
            .is_none());
        // Case-insensitive username.
        let got = authenticate(&pool, "ADMIN", "password1").await.unwrap();
        assert_eq!(got.map(|g| g.id), Some(u.id));
        assert!(authenticate(&pool, "admin", "nope")
            .await
            .unwrap()
            .is_none());
        assert!(authenticate(&pool, "ghost", "password1")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn sessions_resolve_expire_and_logout() {
        let (pool, _dir) = pool().await;
        let u = create_first_user(&pool, "admin", "password1")
            .await
            .unwrap()
            .unwrap();
        let tok = create_session(&pool, u.id).await.unwrap();
        assert_eq!(session_user(&pool, &tok).await.unwrap(), Some(u.clone()));
        assert_eq!(session_user(&pool, "bogus").await.unwrap(), None);

        // Force expiry.
        sqlx::query("UPDATE sessions SET expires_at = ?")
            .bind((Utc::now() - Duration::seconds(1)).to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(session_user(&pool, &tok).await.unwrap(), None);

        let tok2 = create_session(&pool, u.id).await.unwrap();
        delete_session(&pool, &tok2).await.unwrap();
        assert_eq!(session_user(&pool, &tok2).await.unwrap(), None);
    }

    #[tokio::test]
    async fn change_password_ends_other_sessions() {
        let (pool, _dir) = pool().await;
        let u = create_first_user(&pool, "admin", "password1")
            .await
            .unwrap()
            .unwrap();
        let keep = create_session(&pool, u.id).await.unwrap();
        let other = create_session(&pool, u.id).await.unwrap();
        change_password(&pool, u.id, "password2", Some(&keep))
            .await
            .unwrap();
        assert!(session_user(&pool, &keep).await.unwrap().is_some());
        assert!(session_user(&pool, &other).await.unwrap().is_none());
        assert!(authenticate(&pool, "admin", "password2")
            .await
            .unwrap()
            .is_some());
    }

    #[test]
    fn limiter_locks_after_max_failures() {
        let l = LoginLimiter::default();
        let h = Some("hash-1");
        for _ in 0..LoginLimiter::MAX_FAILURES {
            assert!(!l.is_locked("Admin", h));
            l.record_failure("admin", h);
        }
        assert!(l.is_locked("ADMIN", h));
        l.reset("admin");
        assert!(!l.is_locked("admin", h));
    }

    #[test]
    fn password_reset_lifts_the_lock() {
        let l = LoginLimiter::default();
        for _ in 0..LoginLimiter::MAX_FAILURES {
            l.record_failure("admin", Some("old"));
        }
        assert!(l.is_locked("admin", Some("old")));
        assert!(!l.is_locked("admin", Some("new")));
        assert!(!l.is_locked("admin", Some("old")), "entry is cleared");
    }

    #[tokio::test]
    async fn reset_password_changes_hash_and_ends_sessions() {
        let (pool, _d) = pool().await;
        assert!(create_first_user(&pool, "admin", "first password")
            .await
            .unwrap()
            .is_some());
        let user = authenticate(&pool, "admin", "first password")
            .await
            .unwrap()
            .unwrap();
        let token = create_session(&pool, user.id).await.unwrap();
        assert!(!reset_password(&pool, "nobody", "whatever123")
            .await
            .unwrap());
        assert!(reset_password(&pool, "ADMIN", "second password")
            .await
            .unwrap());
        assert!(session_user(&pool, &token).await.unwrap().is_none());
        assert!(authenticate(&pool, "admin", "second password")
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            list_usernames(&pool).await.unwrap(),
            vec!["admin".to_string()]
        );
    }
}
