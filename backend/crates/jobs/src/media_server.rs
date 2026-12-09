//! Best-effort Plex/Jellyfin notifications after a translation job completes.
//!
//! The media server is asked to refresh the movie or episode that matches the
//! job's source file. Failures are logged but never fail the translation job.

use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;
use sqlx::SqlitePool;
use transflator_config::secrets::Secrets;
use transflator_config::settings::{keys, SettingsStore};

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent("TranSFlator/0.1")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

fn normalize_base(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

fn normalize_path(path: &str) -> String {
    let mut out = path.trim().replace('\\', "/");
    while out.contains("//") {
        out = out.replace("//", "/");
    }
    out
}

async fn configured_pair(
    settings: &SettingsStore<'_>,
    url_key: &str,
    token_key: &str,
) -> anyhow::Result<Option<(String, String)>> {
    let url = settings
        .get(url_key)
        .await?
        .filter(|s| !s.trim().is_empty());
    let token = settings
        .get_secret(token_key)
        .await?
        .filter(|s| !s.trim().is_empty());
    Ok(match (url, token) {
        (Some(url), Some(token)) => Some((normalize_base(&url), token.trim().to_string())),
        _ => None,
    })
}

async fn resolve_url(
    settings: &SettingsStore<'_>,
    key: &str,
    provided: Option<&str>,
) -> anyhow::Result<String> {
    let provided = provided.map(str::trim).filter(|s| !s.is_empty());
    let raw = if let Some(value) = provided {
        value.to_string()
    } else {
        settings
            .get(key)
            .await?
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("no server URL configured"))?
    };
    if !(raw.starts_with("http://") || raw.starts_with("https://")) {
        anyhow::bail!("server URL must start with http:// or https://");
    }
    Ok(normalize_base(&raw))
}

/// True when `base` is not the saved server URL for `key`. A stored token is
/// only ever sent to the saved server, so testing a different URL needs the
/// token in the request (otherwise anyone able to call the test endpoint could
/// point it at their own host and collect the stored token).
async fn is_unsaved_url(
    settings: &SettingsStore<'_>,
    key: &str,
    base: &str,
) -> anyhow::Result<bool> {
    let saved = settings
        .get(key)
        .await?
        .filter(|s| !s.trim().is_empty())
        .map(|s| normalize_base(&s));
    Ok(saved.as_deref() != Some(base))
}

async fn resolve_token(
    settings: &SettingsStore<'_>,
    key: &str,
    provided: Option<&str>,
    label: &str,
    unsaved_url: bool,
) -> anyhow::Result<String> {
    let provided = provided.map(str::trim).filter(|s| !s.is_empty());
    let token = if let Some(value) = provided {
        value.to_string()
    } else if unsaved_url {
        anyhow::bail!("enter the {label} to test a server URL that is not saved yet");
    } else {
        settings
            .get_secret(key)
            .await?
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("no {label} configured"))?
    };
    Ok(token.trim().to_string())
}

/// Test a Plex Media Server URL and token.
pub async fn test_plex(
    http: &reqwest::Client,
    settings: &SettingsStore<'_>,
    server_url: Option<&str>,
    token_override: Option<&str>,
) -> anyhow::Result<String> {
    test_plex_with(
        http,
        settings,
        server_url,
        token_override,
        crate::plex_auth::PLEX_TV_BASE,
    )
    .await
}

async fn test_plex_with(
    http: &reqwest::Client,
    settings: &SettingsStore<'_>,
    server_url: Option<&str>,
    token_override: Option<&str>,
    plex_tv_base: &str,
) -> anyhow::Result<String> {
    let base = resolve_url(settings, keys::PLEX_SERVER_URL, server_url).await?;
    let mut unsaved = is_unsaved_url(settings, keys::PLEX_SERVER_URL, &base).await?;
    let typed_token = token_override.is_some_and(|t| !t.trim().is_empty());
    if unsaved && !typed_token {
        // A server that plex.tv lists for this very token (the "pick a
        // discovered server" flow) is a legitimate target for it.
        if let Ok(servers) = crate::plex_auth::list_servers_base(http, settings, plex_tv_base).await
        {
            if servers.iter().any(|s| normalize_base(&s.url) == base) {
                unsaved = false;
            }
        }
    }
    let token = resolve_token(
        settings,
        keys::PLEX_TOKEN,
        token_override,
        "Plex token",
        unsaved,
    )
    .await?;
    test_plex_base(http, &base, &token).await
}

async fn test_plex_base(http: &reqwest::Client, base: &str, token: &str) -> anyhow::Result<String> {
    let identity = http
        .get(format!("{base}/identity"))
        .header("Accept", "application/json")
        .send()
        .await?;
    let status = identity.status();
    if !status.is_success() {
        anyhow::bail!("Plex server returned {status}");
    }
    let value: Value = identity.json().await?;
    let version = value
        .get("MediaContainer")
        .and_then(|v| v.get("version"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    let sections = http
        .get(format!("{base}/library/sections"))
        .header("X-Plex-Token", token)
        .header("Accept", "application/json")
        .send()
        .await?;
    let status = sections.status();
    if !status.is_success() {
        anyhow::bail!("Plex token was rejected by the server (status {status})");
    }

    if version.is_empty() {
        Ok("Connected to Plex".to_string())
    } else {
        Ok(format!("Connected to Plex {version}"))
    }
}

/// Test a Jellyfin server URL and API key.
pub async fn test_jellyfin(
    http: &reqwest::Client,
    settings: &SettingsStore<'_>,
    server_url: Option<&str>,
    token_override: Option<&str>,
) -> anyhow::Result<String> {
    let base = resolve_url(settings, keys::JELLYFIN_SERVER_URL, server_url).await?;
    let unsaved = is_unsaved_url(settings, keys::JELLYFIN_SERVER_URL, &base).await?;
    let token = resolve_token(
        settings,
        keys::JELLYFIN_TOKEN,
        token_override,
        "Jellyfin API key",
        unsaved,
    )
    .await?;
    test_jellyfin_base(http, &base, &token).await
}

async fn test_jellyfin_base(
    http: &reqwest::Client,
    base: &str,
    token: &str,
) -> anyhow::Result<String> {
    let resp = http
        .get(format!("{base}/system/info"))
        .header("X-Emby-Token", token)
        .header("Accept", "application/json")
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        if status.as_u16() == 401 || status.as_u16() == 403 {
            anyhow::bail!("Jellyfin API key was rejected by the server");
        }
        anyhow::bail!("Jellyfin server returned {status}");
    }
    let value: Value = resp.json().await?;
    let name = value
        .get("ServerName")
        .and_then(Value::as_str)
        .unwrap_or("Jellyfin");
    let version = value
        .get("Version")
        .and_then(Value::as_str)
        .unwrap_or_default();

    if version.is_empty() {
        Ok(format!("Connected to {name}"))
    } else {
        Ok(format!("Connected to {name} {version}"))
    }
}

/// Notify configured media servers that the source file's subtitle set changed.
///
/// Only the video's folder is rescanned: Plex gets a partial scan of that
/// folder in the library that contains it, Jellyfin is told the folder
/// changed. Paths are translated with the server's path mapping first, since
/// the server usually sees the files under a different path than this app.
pub async fn notify_job_done(pool: &SqlitePool, secrets: &Secrets, source_path: &Path) {
    let settings = SettingsStore::new(pool, secrets);
    let http = client();

    if let Err(e) = crate::plex_auth::ping_token_if_due(http, &settings).await {
        tracing::debug!(error = %e, "plex keep-alive ping setup failed");
    }
    let Some(folder) = source_path.parent() else {
        return;
    };
    let folder = folder.to_string_lossy().to_string();

    match configured_pair(&settings, keys::PLEX_SERVER_URL, keys::PLEX_TOKEN).await {
        Ok(Some((base, token))) => {
            let mapped = map_for(&settings, keys::PLEX_PATH_MAP, &folder).await;
            if let Err(e) = refresh_plex(http, &base, &token, &mapped).await {
                tracing::warn!(error = %e, folder = %mapped, "plex refresh failed");
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!(error = %e, "failed to read plex settings"),
    }

    match configured_pair(&settings, keys::JELLYFIN_SERVER_URL, keys::JELLYFIN_TOKEN).await {
        Ok(Some((base, token))) => {
            let mapped = map_for(&settings, keys::JELLYFIN_PATH_MAP, &folder).await;
            if let Err(e) = refresh_jellyfin(http, &base, &token, &mapped).await {
                tracing::warn!(error = %e, folder = %mapped, "jellyfin refresh failed");
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!(error = %e, "failed to read jellyfin settings"),
    }
}

/// `path` as the media server sees it, per the saved path map (if any).
async fn map_for(settings: &SettingsStore<'_>, key: &str, path: &str) -> String {
    let raw = settings.get(key).await.ok().flatten().unwrap_or_default();
    match transflator_config::settings::parse_path_map(&raw) {
        Ok(rules) => transflator_config::settings::map_path(&rules, path),
        Err(e) => {
            tracing::warn!(error = %e, key, "ignoring invalid path mapping");
            path.to_string()
        }
    }
}

/// True when `folder` is `root` or inside it (separator-insensitive; Windows
/// drive paths compare case-insensitively).
fn path_within(folder: &str, root: &str) -> bool {
    let f = normalize_path(folder);
    let r = normalize_path(root);
    let r = r.trim_end_matches('/');
    if r.is_empty() {
        return false;
    }
    let windows = r.len() >= 2 && r.as_bytes()[1] == b':';
    let (f, r) = if windows {
        (f.to_lowercase(), r.to_lowercase())
    } else {
        (f, r.to_string())
    };
    f == r || f.starts_with(&format!("{r}/"))
}

/// Ask Plex to scan just `folder` in the library section that contains it.
async fn refresh_plex(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    folder: &str,
) -> anyhow::Result<()> {
    let resp = client
        .get(format!("{base}/library/sections"))
        .header("X-Plex-Token", token)
        .header("Accept", "application/json")
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("plex /library/sections returned {status}");
    }
    let value: Value = resp.json().await?;
    let sections = value
        .get("MediaContainer")
        .and_then(|v| v.get("Directory"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    // The section whose folder holds the video (deepest match wins).
    let mut best: Option<(String, usize)> = None;
    let mut known: Vec<String> = Vec::new();
    for section in &sections {
        let Some(key) = section.get("key").and_then(|v| match v {
            Value::String(s) => Some(s.rsplit('/').next().unwrap_or(s).to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }) else {
            continue;
        };
        let locations = section
            .get("Location")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        for loc in locations {
            let Some(root) = loc.get("path").and_then(|v| v.as_str()) else {
                continue;
            };
            known.push(root.to_string());
            if path_within(folder, root) && best.as_ref().is_none_or(|(_, len)| root.len() > *len) {
                best = Some((key.clone(), root.len()));
            }
        }
    }
    let Some((section, _)) = best else {
        tracing::warn!(
            folder,
            plex_folders = ?known,
            "folder is not inside any Plex library; set the Plex path mapping in Settings"
        );
        return Ok(());
    };

    let resp = client
        .get(format!("{base}/library/sections/{section}/refresh"))
        .query(&[("path", folder)])
        .header("X-Plex-Token", token)
        .header("Accept", "application/json")
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("plex partial scan returned {status}");
    }
    tracing::info!(section = %section, folder, "plex folder scan requested");
    Ok(())
}

/// Tell Jellyfin that `folder` changed, so it rescans just that folder.
async fn refresh_jellyfin(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    folder: &str,
) -> anyhow::Result<()> {
    let resp = client
        .post(format!("{base}/Library/Media/Updated"))
        .header("X-Emby-Token", token)
        .json(&serde_json::json!({
            "Updates": [{ "Path": folder, "UpdateType": "Modified" }]
        }))
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("jellyfin /Library/Media/Updated returned {status}");
    }
    tracing::info!(folder, "jellyfin folder update reported");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::Router;
    use std::sync::Arc;
    use tokio::sync::Mutex;
    use transflator_config::db;

    #[test]
    fn normalizes_windows_and_duplicate_slashes() {
        assert_eq!(
            normalize_path(r"\\server\media\show\episode.mkv"),
            "/server/media/show/episode.mkv"
        );
        assert_eq!(
            normalize_path("/media//show///ep.mkv"),
            "/media/show/ep.mkv"
        );
    }

    #[derive(Clone)]
    struct Calls {
        list: Arc<Mutex<Vec<String>>>,
    }

    impl Calls {
        fn new() -> Self {
            Self {
                list: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    async fn start_server(app: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), handle)
    }

    async fn plex_sections(State(calls): State<Calls>) -> axum::Json<Value> {
        calls
            .list
            .lock()
            .await
            .push("/library/sections".to_string());
        axum::Json(serde_json::json!({
            "MediaContainer": {
                "Directory": [
                    { "key": "1", "title": "TV", "Location": [ { "path": "/data/tv" } ] },
                    { "key": "2", "title": "Anime", "Location": [ { "path": "/data/tv/anime" } ] },
                    { "key": "3", "title": "Movies", "Location": [ { "path": "/data/movies" } ] }
                ]
            }
        }))
    }

    async fn plex_section_refresh(
        State(calls): State<Calls>,
        axum::extract::Path(id): axum::extract::Path<String>,
        axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
    ) -> StatusCode {
        calls.list.lock().await.push(format!(
            "/library/sections/{id}/refresh?path={}",
            q.get("path").cloned().unwrap_or_default()
        ));
        StatusCode::OK
    }

    fn plex_router(calls: Calls) -> Router {
        Router::new()
            .route("/library/sections", get(plex_sections))
            .route("/library/sections/{id}/refresh", get(plex_section_refresh))
            .with_state(calls)
    }

    async fn jellyfin_updated(
        State(calls): State<Calls>,
        axum::Json(body): axum::Json<Value>,
    ) -> StatusCode {
        calls
            .list
            .lock()
            .await
            .push(format!("/Library/Media/Updated {body}"));
        StatusCode::NO_CONTENT
    }

    fn jellyfin_router(calls: Calls) -> Router {
        Router::new()
            .route("/Library/Media/Updated", post(jellyfin_updated))
            .with_state(calls)
    }

    #[test]
    fn folder_matching_respects_boundaries() {
        assert!(path_within("/data/tv/Show", "/data/tv"));
        assert!(path_within("/data/tv", "/data/tv/"));
        assert!(!path_within("/data/tvshows/Show", "/data/tv"));
        assert!(path_within(r"D:\TV\Show", "d:/tv"));
        assert!(!path_within("/x", ""));
    }

    #[tokio::test]
    async fn plex_scans_only_the_folder_in_the_deepest_library() {
        let calls = Calls::new();
        let (base, server) = start_server(plex_router(calls.clone())).await;
        refresh_plex(client(), &base, "token", "/data/tv/anime/Show")
            .await
            .unwrap();
        refresh_plex(client(), &base, "token", "/elsewhere/Show")
            .await
            .unwrap();
        let recorded = calls.list.lock().await.clone();
        server.abort();
        assert_eq!(
            recorded,
            vec![
                "/library/sections",
                "/library/sections/2/refresh?path=/data/tv/anime/Show",
                // Not inside any library: no scan is sent.
                "/library/sections",
            ]
        );
    }

    #[tokio::test]
    async fn jellyfin_is_told_the_folder_changed() {
        let calls = Calls::new();
        let (base, server) = start_server(jellyfin_router(calls.clone())).await;
        refresh_jellyfin(client(), &base, "token", "/data/tv/Show")
            .await
            .unwrap();
        let recorded = calls.list.lock().await.clone();
        server.abort();
        assert_eq!(recorded.len(), 1);
        assert!(
            recorded[0].contains(r#""Path":"/data/tv/Show""#),
            "{recorded:?}"
        );
        assert!(recorded[0].contains(r#""UpdateType":"Modified""#));
    }

    #[tokio::test]
    async fn notify_job_done_maps_paths_and_calls_configured_servers() {
        let dir = tempfile::tempdir().unwrap();
        let pool = db::init_pool(&dir.path().join("t.db")).await.unwrap();
        let secrets = Secrets::from_app_secret("test-secret");
        let settings = SettingsStore::new(&pool, &secrets);

        let plex_calls = Calls::new();
        let (plex_base, plex_server) = start_server(plex_router(plex_calls.clone())).await;
        let jellyfin_calls = Calls::new();
        let (jellyfin_base, jellyfin_server) =
            start_server(jellyfin_router(jellyfin_calls.clone())).await;

        settings
            .set(keys::PLEX_SERVER_URL, &plex_base)
            .await
            .unwrap();
        settings
            .set_secret(keys::PLEX_TOKEN, "plex-token")
            .await
            .unwrap();
        settings
            .set(keys::PLEX_PATH_MAP, "/media=/data/tv")
            .await
            .unwrap();
        settings
            .set(keys::JELLYFIN_SERVER_URL, &jellyfin_base)
            .await
            .unwrap();
        settings
            .set_secret(keys::JELLYFIN_TOKEN, "jellyfin-token")
            .await
            .unwrap();
        settings
            .set(keys::JELLYFIN_PATH_MAP, r"/media=D:\TV")
            .await
            .unwrap();

        notify_job_done(&pool, &secrets, Path::new("/media/Show/Episode.mkv")).await;

        let plex_recorded = plex_calls.list.lock().await.clone();
        let jellyfin_recorded = jellyfin_calls.list.lock().await.clone();
        plex_server.abort();
        jellyfin_server.abort();

        assert!(
            plex_recorded
                .iter()
                .any(|c| c == "/library/sections/1/refresh?path=/data/tv/Show"),
            "{plex_recorded:?}"
        );
        assert!(
            jellyfin_recorded[0].contains(r#""Path":"D:\\TV\\Show""#),
            "{jellyfin_recorded:?}"
        );
    }

    async fn plex_identity(State(calls): State<Calls>) -> axum::Json<Value> {
        calls.list.lock().await.push("/identity".to_string());
        axum::Json(serde_json::json!({
            "MediaContainer": { "version": "1.40.2" }
        }))
    }

    async fn plex_test_sections(State(calls): State<Calls>) -> axum::Json<Value> {
        calls
            .list
            .lock()
            .await
            .push("/library/sections".to_string());
        axum::Json(serde_json::json!({
            "MediaContainer": { "Directory": [] }
        }))
    }

    fn plex_test_router(calls: Calls) -> Router {
        Router::new()
            .route("/identity", get(plex_identity))
            .route("/library/sections", get(plex_test_sections))
            .with_state(calls)
    }

    async fn jellyfin_system_info(State(calls): State<Calls>) -> axum::Json<Value> {
        calls.list.lock().await.push("/system/info".to_string());
        axum::Json(serde_json::json!({
            "ServerName": "Jellyfin",
            "Version": "10.9.0"
        }))
    }

    fn jellyfin_test_router(calls: Calls) -> Router {
        Router::new()
            .route("/system/info", get(jellyfin_system_info))
            .with_state(calls)
    }

    #[tokio::test]
    async fn plex_test_verifies_identity_and_token() {
        let calls = Calls::new();
        let (base, server) = start_server(plex_test_router(calls.clone())).await;

        let message = test_plex_base(client(), &base, "token").await.unwrap();

        server.abort();
        assert_eq!(message, "Connected to Plex 1.40.2");
        assert_eq!(
            calls.list.lock().await.as_slice(),
            &["/identity", "/library/sections"]
        );
    }

    #[tokio::test]
    async fn jellyfin_test_verifies_system_info() {
        let calls = Calls::new();
        let (base, server) = start_server(jellyfin_test_router(calls.clone())).await;

        let message = test_jellyfin_base(client(), &base, "key").await.unwrap();

        server.abort();
        assert_eq!(message, "Connected to Jellyfin 10.9.0");
        assert_eq!(calls.list.lock().await.as_slice(), &["/system/info"]);
    }

    #[tokio::test]
    async fn stored_token_is_never_sent_to_an_unsaved_url() {
        let dir = tempfile::tempdir().unwrap();
        let pool = db::init_pool(&dir.path().join("t.db")).await.unwrap();
        let secrets = Secrets::from_app_secret("test-secret");
        let settings = SettingsStore::new(&pool, &secrets);

        let calls = Calls::new();
        let (base, server) = start_server(plex_test_router(calls.clone())).await;
        settings
            .set(keys::PLEX_SERVER_URL, "http://saved-plex:32400")
            .await
            .unwrap();
        settings
            .set_secret(keys::PLEX_TOKEN, "stored-plex-token")
            .await
            .unwrap();
        settings
            .set(keys::JELLYFIN_SERVER_URL, "http://saved-jf:8096")
            .await
            .unwrap();
        settings
            .set_secret(keys::JELLYFIN_TOKEN, "stored-jf-key")
            .await
            .unwrap();

        // A different URL without a token is refused before any request to
        // it (plex.tv, here unreachable, does not list it either).
        let err = test_plex_with(client(), &settings, Some(&base), None, "http://127.0.0.1:9")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not saved yet"), "{err}");
        let err = test_jellyfin(client(), &settings, Some(&base), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not saved yet"), "{err}");
        assert!(calls.list.lock().await.is_empty());

        // With an explicit token the unsaved URL may be tested.
        test_plex(client(), &settings, Some(&base), Some("typed-token"))
            .await
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn plex_test_requires_configured_values() {
        let dir = tempfile::tempdir().unwrap();
        let pool = db::init_pool(&dir.path().join("t.db")).await.unwrap();
        let secrets = Secrets::from_app_secret("test-secret");
        let settings = SettingsStore::new(&pool, &secrets);

        let err = test_plex(client(), &settings, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no server URL configured"));
    }

    #[tokio::test]
    async fn jellyfin_test_requires_configured_values() {
        let dir = tempfile::tempdir().unwrap();
        let pool = db::init_pool(&dir.path().join("t.db")).await.unwrap();
        let secrets = Secrets::from_app_secret("test-secret");
        let settings = SettingsStore::new(&pool, &secrets);

        let err = test_jellyfin(client(), &settings, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no server URL configured"));
    }
}
