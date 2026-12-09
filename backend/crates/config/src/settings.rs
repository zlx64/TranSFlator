//! Key/value settings store backed by the `settings` table.
//!
//! Secret values (API keys) are encrypted at rest using [`Secrets`]; non-secret
//! values are stored in plaintext. Reads of secrets return the decrypted value.

use crate::app_config::{AppConfig, OverwriteBehavior};
use crate::secrets::Secrets;
use sqlx::Row;
use sqlx::SqlitePool;

/// Setting keys, shared by the API and the jobs crate.
pub mod keys {
    pub const DEFAULT_TARGET_LANGUAGE: &str = "default_target_language";
    /// Last-selected provider (UI preference; pre-fills the translate form).
    pub const DEFAULT_PROVIDER: &str = "default_provider";
    /// Last-selected model (UI preference; pre-fills the translate form).
    pub const DEFAULT_MODEL: &str = "default_model";
    pub const OUTPUT_PATTERN: &str = "output_pattern";
    pub const OVERWRITE_BEHAVIOR: &str = "overwrite_behavior";
    pub const CONCURRENCY: &str = "concurrency";
    /// Secret: the shared access token (NFR-7).
    pub const AUTH_TOKEN: &str = "auth_token";
    /// Custom OpenAI-compatible server address (`llm-subtrans -s`).
    pub const CUSTOM_SERVER_URL: &str = "custom_server_url";
    /// Custom OpenAI-compatible endpoint path (`llm-subtrans -e`).
    pub const CUSTOM_ENDPOINT: &str = "custom_endpoint";
    /// Default model for the custom provider.
    pub const CUSTOM_MODEL: &str = "custom_model";
    /// Optional explicit models URL for the custom provider.
    pub const CUSTOM_MODELS_URL: &str = "custom_models_url";
    /// Whether the custom endpoint uses chat-format requests.
    pub const CUSTOM_CHAT: &str = "custom_chat";
    /// Plex Media Server address used for post-job library refresh.
    pub const PLEX_SERVER_URL: &str = "plex_server_url";
    /// Secret: Plex Media Server token used for post-job library refresh.
    pub const PLEX_TOKEN: &str = "plex_token";
    /// Stable device identifier used for Plex PIN authentication.
    pub const PLEX_CLIENT_IDENTIFIER: &str = "plex_client_identifier";
    /// RFC 3339 timestamp of the last Plex TV keep-alive ping.
    pub const PLEX_LAST_PING: &str = "plex_last_ping";
    /// Jellyfin server address used for post-job library refresh.
    pub const JELLYFIN_SERVER_URL: &str = "jellyfin_server_url";
    /// Secret: Jellyfin API key used for post-job library refresh.
    pub const JELLYFIN_TOKEN: &str = "jellyfin_token";
    /// How this app's paths look on the Plex server (`/media=/data/tv`).
    pub const PLEX_PATH_MAP: &str = "plex_path_map";
    /// How this app's paths look on the Jellyfin server.
    pub const JELLYFIN_PATH_MAP: &str = "jellyfin_path_map";
}

/// One `from=to` rule of a media-server path map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathRule {
    pub from: String,
    pub to: String,
}

/// Parse a path map: one `from=to` rule per line (or separated by `;`),
/// e.g. `/media=/data/tv`. Blank entries are skipped. Errors name the bad
/// entry.
pub fn parse_path_map(raw: &str) -> Result<Vec<PathRule>, String> {
    if raw.len() > 4000 {
        return Err("path mapping is too long".into());
    }
    let mut rules = Vec::new();
    for entry in raw.split(['\n', ';']) {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((from, to)) = entry.split_once('=') else {
            return Err(format!(
                "path mapping {entry:?} needs the form /app/path=/server/path"
            ));
        };
        let (from, to) = (from.trim(), to.trim());
        if from.is_empty() || to.is_empty() {
            return Err(format!(
                "path mapping {entry:?} needs a path on both sides of ="
            ));
        }
        if from.chars().chain(to.chars()).any(|c| c.is_control()) {
            return Err(format!(
                "path mapping {entry:?} contains control characters"
            ));
        }
        rules.push(PathRule {
            from: from.to_string(),
            to: to.to_string(),
        });
    }
    Ok(rules)
}

/// Translate a path of this app into the media server's view using the
/// longest matching rule. Paths with no matching rule are returned as they
/// are. When the server side looks like Windows (`D:\\…` or `\\\\host`), the
/// rest of the path uses backslashes.
pub fn map_path(rules: &[PathRule], path: &str) -> String {
    let norm = |s: &str| s.replace('\\', "/").trim_end_matches('/').to_string();
    let p = norm(path);
    let best = rules
        .iter()
        .filter(|r| {
            let f = norm(&r.from);
            p == f || p.starts_with(&format!("{f}/")) || f.is_empty()
        })
        .max_by_key(|r| norm(&r.from).len());
    let Some(rule) = best else {
        return path.to_string();
    };
    let rest = &p[norm(&rule.from).len()..];
    let to = rule.to.trim_end_matches(['/', '\\']);
    let windows = to.starts_with("\\\\")
        || (to.len() >= 2 && to.as_bytes()[1] == b':' && to.as_bytes()[0].is_ascii_alphabetic());
    if windows {
        format!("{to}{}", rest.replace('/', "\\"))
    } else {
        format!("{to}{rest}")
    }
}

/// The settings key for a provider's API key, e.g. `api_key.openai`.
pub fn api_key_key(provider: &str) -> String {
    format!("api_key.{provider}")
}

/// Validate an output filename pattern (§6.8). The pattern names a file that
/// lands next to the source video, so it must be a plain file name: no path
/// separators, no `..`, no drive or absolute prefix, and it must contain
/// `{name}` so outputs for different videos cannot collide.
pub fn validate_output_pattern(pattern: &str) -> Result<(), String> {
    let p = pattern.trim();
    if p.is_empty() {
        return Err("output pattern must not be empty".into());
    }
    if p.len() > 200 {
        return Err("output pattern is too long (max 200 characters)".into());
    }
    if p.contains('/') || p.contains('\\') || p.contains(':') {
        return Err(r"output pattern must be a file name (no '/', '\' or ':')".into());
    }
    if p.contains("..") {
        return Err("output pattern must not contain '..'".into());
    }
    if p.chars().any(|c| c.is_control()) {
        return Err("output pattern must not contain control characters".into());
    }
    if !p.contains("{name}") {
        return Err("output pattern must contain {name}".into());
    }
    Ok(())
}

/// Validate a target language name (it is substituted into the output file
/// name and passed to llm-subtrans). Letters, digits, spaces and `-_()+,`
/// only, at most 64 characters.
pub fn validate_language(lang: &str) -> Result<(), String> {
    let l = lang.trim();
    if l.is_empty() {
        return Err("target language must not be empty".into());
    }
    if l.chars().count() > 64 {
        return Err("target language is too long (max 64 characters)".into());
    }
    if !l
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '(' | ')' | '+' | ','))
    {
        return Err(
            "target language may only contain letters, digits, spaces and - _ ( ) + ,".into(),
        );
    }
    Ok(())
}

/// Effective (stored-overrides-env) values for the settings that affect job
/// execution and auth. Resolved from the `settings` table with [`AppConfig`]
/// (env) as the fallback for any key not set in the UI.
#[derive(Debug, Clone)]
pub struct EffectiveSettings {
    pub default_target_language: String,
    pub output_pattern: String,
    pub overwrite_behavior: OverwriteBehavior,
    pub concurrency: usize,
    pub auth_token: String,
}

/// Reads and writes user-configurable settings.
pub struct SettingsStore<'a> {
    pool: &'a SqlitePool,
    secrets: &'a Secrets,
}

impl<'a> SettingsStore<'a> {
    pub fn new(pool: &'a SqlitePool, secrets: &'a Secrets) -> Self {
        Self { pool, secrets }
    }

    /// Get a non-secret setting value.
    pub async fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
        let row = sqlx::query("SELECT value FROM settings WHERE key = ?")
            .bind(key)
            .fetch_optional(self.pool)
            .await?;
        Ok(row.and_then(|r| r.try_get::<String, _>(0).ok()))
    }

    /// Set a non-secret setting value.
    pub async fn set(&self, key: &str, value: &str) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO settings (key, value, is_secret) VALUES (?, ?, 0) \
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, is_secret = 0",
        )
        .bind(key)
        .bind(value)
        .execute(self.pool)
        .await?;
        Ok(())
    }

    /// Get a secret setting value (decrypted).
    pub async fn get_secret(&self, key: &str) -> anyhow::Result<Option<String>> {
        let row = sqlx::query("SELECT value FROM settings WHERE key = ? AND is_secret = 1")
            .bind(key)
            .fetch_optional(self.pool)
            .await?;
        let Some(row) = row else { return Ok(None) };
        let enc: String = row.try_get(0)?;
        match self.secrets.decrypt(&enc) {
            Ok(dec) => Ok(Some(dec)),
            Err(e) => {
                // Written under a different APP_SECRET (or corrupted). Treat it
                // as unset so a changed secret never locks the instance; the
                // value must simply be entered again.
                tracing::warn!(
                    key,
                    error = %e,
                    "stored secret cannot be decrypted (APP_SECRET changed?); treating as unset"
                );
                Ok(None)
            }
        }
    }

    /// Set a secret setting value (encrypted at rest).
    pub async fn set_secret(&self, key: &str, value: &str) -> anyhow::Result<()> {
        let enc = self.secrets.encrypt(value)?;
        sqlx::query(
            "INSERT INTO settings (key, value, is_secret) VALUES (?, ?, 1) \
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, is_secret = 1",
        )
        .bind(key)
        .bind(&enc)
        .execute(self.pool)
        .await?;
        Ok(())
    }

    /// Delete a setting.
    pub async fn delete(&self, key: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM settings WHERE key = ?")
            .bind(key)
            .execute(self.pool)
            .await?;
        Ok(())
    }

    /// Resolve the effective settings: the stored value for each key if set in
    /// the UI, otherwise the env default from [`AppConfig`].
    pub async fn effective(&self, defaults: &AppConfig) -> anyhow::Result<EffectiveSettings> {
        let default_target_language = self
            .get(keys::DEFAULT_TARGET_LANGUAGE)
            .await?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| defaults.default_target_language.clone());
        let output_pattern = self
            .get(keys::OUTPUT_PATTERN)
            .await?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| defaults.output_pattern.clone());
        let overwrite_behavior = match self.get(keys::OVERWRITE_BEHAVIOR).await? {
            Some(s) => OverwriteBehavior::parse(&s).unwrap_or(defaults.overwrite_behavior),
            None => defaults.overwrite_behavior,
        };
        let concurrency = match self.get(keys::CONCURRENCY).await? {
            Some(s) => s
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|n| *n >= 1)
                .unwrap_or(defaults.concurrency),
            None => defaults.concurrency,
        };
        let auth_token = self
            .get_secret(keys::AUTH_TOKEN)
            .await?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| defaults.auth_token.clone());
        Ok(EffectiveSettings {
            default_target_language,
            output_pattern,
            overwrite_behavior,
            concurrency,
            auth_token,
        })
    }

    /// List all setting keys with a flag indicating whether each is a secret.
    /// Secret values are never returned here (only their masked form, if any).
    pub async fn list(&self) -> anyhow::Result<Vec<(String, bool, Option<String>)>> {
        let rows = sqlx::query("SELECT key, is_secret, value FROM settings ORDER BY key")
            .fetch_all(self.pool)
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let key: String = r.try_get(0)?;
            let is_secret: i64 = r.try_get(1)?;
            let value: String = r.try_get(2)?;
            let masked = if is_secret == 1 {
                self.secrets.decrypt(&value).ok().map(|v| Secrets::mask(&v))
            } else {
                Some(value)
            };
            out.push((key, is_secret == 1, masked));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn path_map_parsing_and_mapping() {
        let rules = parse_path_map("/media=/data/tv\n /media/movies = D:\\Movies ;\n").unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(
            map_path(&rules, "/media/Show/E01.mkv"),
            "/data/tv/Show/E01.mkv"
        );
        // Longest prefix wins; Windows targets get backslashes.
        assert_eq!(
            map_path(&rules, "/media/movies/Film/Film.mkv"),
            "D:\\Movies\\Film\\Film.mkv"
        );
        // Prefix must end at a path boundary.
        assert_eq!(map_path(&rules, "/mediaX/a.mkv"), "/mediaX/a.mkv");
        assert_eq!(map_path(&[], "/media/a.mkv"), "/media/a.mkv");
        assert_eq!(map_path(&rules, "/media"), "/data/tv");
        assert!(parse_path_map("/media").is_err());
        assert!(parse_path_map("=/x").is_err());
        assert!(parse_path_map("").unwrap().is_empty());
    }

    use super::*;
    use crate::db;

    #[test]
    fn output_pattern_validation() {
        assert!(validate_output_pattern("{name}.{lang}.srt").is_ok());
        assert!(validate_output_pattern("{name}.{lang}.{ext}").is_ok());
        for bad in [
            "",
            "../{name}.srt",
            "/etc/{name}.srt",
            "sub/{name}.srt",
            r"sub\{name}.srt",
            "C:{name}.srt",
            "{lang}.srt",
            "{name}..srt",
        ] {
            assert!(validate_output_pattern(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn language_validation() {
        for ok in [
            "English",
            "pt-BR",
            "Chinese (Simplified)",
            "Español",
            "日本語",
        ] {
            assert!(validate_language(ok).is_ok(), "rejected {ok:?}");
        }
        for bad in ["", "../../x", "a/b", r"a\b", "x.srt", "a\nb"] {
            assert!(validate_language(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[tokio::test]
    async fn undecryptable_secret_reads_as_unset() {
        let pool = pool().await;
        let old = Secrets::from_app_secret("old-secret");
        SettingsStore::new(&pool, &old)
            .set_secret(keys::AUTH_TOKEN, "tok")
            .await
            .unwrap();
        let new = Secrets::from_app_secret("new-secret");
        let got = SettingsStore::new(&pool, &new)
            .get_secret(keys::AUTH_TOKEN)
            .await
            .unwrap();
        assert_eq!(got, None);
    }

    async fn pool() -> SqlitePool {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.db");
        std::mem::forget(dir);
        db::init_pool(&path).await.unwrap()
    }

    fn config() -> AppConfig {
        AppConfig {
            media_roots: vec![],
            db_path: std::path::PathBuf::from("x.db"),
            data_dir: std::path::PathBuf::from("data"),
            app_secret: "test".into(),
            auth_token: "env-token".into(),
            host: "127.0.0.1".into(),
            port: 8080,
            llm_subtrans_home: std::path::PathBuf::from("/opt/llm-subtrans"),
            python_bin: "python3".into(),
            ffmpeg_bin: "ffmpeg".into(),
            ffprobe_bin: "ffprobe".into(),
            concurrency: 2,
            output_pattern: "{name}.{lang}.srt".into(),
            overwrite_behavior: OverwriteBehavior::Suffix,
            default_target_language: "English".into(),
            ffprobe_timeout_secs: 30,
            ffmpeg_timeout_secs: 300,
            web_root: std::path::PathBuf::from("frontend/dist"),
            log_level: "info".into(),
            auth_enabled: true,
            cookie_secure: false,
            allowed_origins: Vec::new(),
        }
    }

    #[tokio::test]
    async fn effective_falls_back_to_env_defaults() {
        let p = pool().await;
        let secrets = Secrets::from_app_secret("test");
        let store = SettingsStore::new(&p, &secrets);
        let cfg = config();
        let eff = store.effective(&cfg).await.unwrap();
        assert_eq!(eff.default_target_language, "English");
        assert_eq!(eff.output_pattern, "{name}.{lang}.srt");
        assert_eq!(eff.overwrite_behavior, OverwriteBehavior::Suffix);
        assert_eq!(eff.concurrency, 2);
        assert_eq!(eff.auth_token, "env-token");
    }

    #[tokio::test]
    async fn effective_prefers_stored_values() {
        let p = pool().await;
        let secrets = Secrets::from_app_secret("test");
        let store = SettingsStore::new(&p, &secrets);
        store
            .set(keys::DEFAULT_TARGET_LANGUAGE, "日本語")
            .await
            .unwrap();
        store
            .set(keys::OUTPUT_PATTERN, "{name}_sub.srt")
            .await
            .unwrap();
        store.set(keys::OVERWRITE_BEHAVIOR, "skip").await.unwrap();
        store.set(keys::CONCURRENCY, "7").await.unwrap();
        store
            .set_secret(keys::AUTH_TOKEN, "stored-token")
            .await
            .unwrap();
        let cfg = config();
        let eff = store.effective(&cfg).await.unwrap();
        assert_eq!(eff.default_target_language, "日本語");
        assert_eq!(eff.output_pattern, "{name}_sub.srt");
        assert_eq!(eff.overwrite_behavior, OverwriteBehavior::Skip);
        assert_eq!(eff.concurrency, 7);
        assert_eq!(eff.auth_token, "stored-token");
    }

    #[tokio::test]
    async fn effective_ignores_blank_and_invalid() {
        let p = pool().await;
        let secrets = Secrets::from_app_secret("test");
        let store = SettingsStore::new(&p, &secrets);
        store.set(keys::CONCURRENCY, "0").await.unwrap();
        store.set(keys::OVERWRITE_BEHAVIOR, "bogus").await.unwrap();
        let cfg = config();
        let eff = store.effective(&cfg).await.unwrap();
        assert_eq!(eff.concurrency, 2);
        assert_eq!(eff.overwrite_behavior, OverwriteBehavior::Suffix);
    }
}
