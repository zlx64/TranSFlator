//! HTTP-level tests: the real router, an in-memory-ish SQLite DB in a temp dir,
//! and a fake job runner (no ffmpeg / python needed).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;
use transflator_config::settings::{keys, SettingsStore};
use transflator_config::{AppConfig, Secrets};
use transflator_jobs::{FakeRunner, JobManager};
use transflator_media::PathGuard;

use crate::state::AppState;

struct Env {
    state: Arc<AppState>,
    _dir: tempfile::TempDir,
}

async fn env(auth_enabled: bool) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("media");
    std::fs::create_dir_all(media.join("Show")).unwrap();
    std::fs::write(media.join("Show/E01.mkv"), b"video").unwrap();
    let config = AppConfig {
        media_roots: vec![media.clone()],
        db_path: dir.path().join("t.db"),
        data_dir: dir.path().join("data"),
        app_secret: "test-secret".into(),
        auth_token: String::new(),
        host: "127.0.0.1".into(),
        port: 0,
        llm_subtrans_home: dir.path().to_path_buf(),
        python_bin: "python".into(),
        ffmpeg_bin: "ffmpeg".into(),
        ffprobe_bin: "ffprobe".into(),
        concurrency: 1,
        output_pattern: "{name}.{lang}.srt".into(),
        overwrite_behavior: Default::default(),
        default_target_language: "English".into(),
        ffprobe_timeout_secs: 10,
        ffmpeg_timeout_secs: 30,
        web_root: dir.path().join("no-web"),
        log_level: "info".into(),
        auth_enabled,
        cookie_secure: false,
        allowed_origins: Vec::new(),
    };
    let pool = transflator_config::db::init_pool(&config.db_path)
        .await
        .unwrap();
    let secrets = Arc::new(Secrets::from_app_secret(&config.app_secret));
    let guard = Arc::new(PathGuard::new(&config.media_roots).unwrap());
    let manager = JobManager::new(
        config.clone(),
        pool.clone(),
        secrets.as_ref().clone(),
        guard.as_ref().clone(),
        Arc::new(FakeRunner::new()),
    );
    let state = Arc::new(AppState {
        config: Arc::new(config),
        logs_dir: dir.path().to_path_buf(),
        pool,
        secrets,
        guard,
        manager,
        http: reqwest::Client::new(),
        login_limiter: Arc::new(crate::accounts::LoginLimiter::default()),
        thumb_sem: Arc::new(tokio::sync::Semaphore::new(1)),
    });
    Env { state, _dir: dir }
}

struct Resp {
    status: StatusCode,
    set_cookie: Option<String>,
    json: serde_json::Value,
}

async fn call(env: &Env, req: Request<Body>) -> Resp {
    let res = crate::build_router(env.state.clone())
        .oneshot(req)
        .await
        .unwrap();
    let status = res.status();
    let set_cookie = res
        .headers()
        .get(header::SET_COOKIE)
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    Resp {
        status,
        set_cookie,
        json,
    }
}

fn get(uri: &str) -> axum::http::request::Builder {
    Request::get(uri).header(header::HOST, "nas:8080")
}

fn post_json(uri: &str, body: serde_json::Value) -> Request<Body> {
    Request::post(uri)
        .header(header::HOST, "nas:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn cookie_of(set_cookie: &str) -> String {
    set_cookie.split(';').next().unwrap().to_string()
}

#[tokio::test]
async fn first_run_setup_then_login_flow() {
    let env = env(true).await;

    // Before setup: status says so, and protected routes answer setup_required.
    let r = call(&env, get("/api/auth/status").body(Body::empty()).unwrap()).await;
    assert_eq!(r.json["setup_required"], true);
    assert_eq!(r.json["authenticated"], false);
    let r = call(&env, get("/api/jobs").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.json["code"], "setup_required");

    // Weak password refused.
    let r = call(
        &env,
        post_json(
            "/api/auth/setup",
            serde_json::json!({"username":"admin","password":"short"}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // Setup creates the account and logs in.
    let r = call(
        &env,
        post_json(
            "/api/auth/setup",
            serde_json::json!({"username":"admin","password":"password123"}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    let cookie = cookie_of(r.set_cookie.as_deref().unwrap());
    assert!(r.set_cookie.unwrap().contains("HttpOnly"));

    // Second setup is refused.
    let r = call(
        &env,
        post_json(
            "/api/auth/setup",
            serde_json::json!({"username":"evil","password":"password123"}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT);

    // The cookie opens protected routes.
    let r = call(
        &env,
        get("/api/jobs")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);

    // Without it: plain unauthorized now.
    let r = call(&env, get("/api/jobs").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.json["code"], "unauthorized");

    // Wrong password, then right one.
    let r = call(
        &env,
        post_json(
            "/api/auth/login",
            serde_json::json!({"username":"admin","password":"nope-nope"}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = call(
        &env,
        post_json(
            "/api/auth/login",
            serde_json::json!({"username":"Admin","password":"password123"}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let cookie2 = cookie_of(r.set_cookie.as_deref().unwrap());

    // Logout ends that session.
    let r = call(
        &env,
        Request::post("/api/auth/logout")
            .header(header::HOST, "nas:8080")
            .header(header::COOKIE, &cookie2)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = call(
        &env,
        get("/api/jobs")
            .header(header::COOKIE, &cookie2)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn login_locks_after_repeated_failures() {
    let env = env(true).await;
    call(
        &env,
        post_json(
            "/api/auth/setup",
            serde_json::json!({"username":"admin","password":"password123"}),
        ),
    )
    .await;
    for _ in 0..crate::accounts::LoginLimiter::MAX_FAILURES {
        let r = call(
            &env,
            post_json(
                "/api/auth/login",
                serde_json::json!({"username":"admin","password":"bad-pass1"}),
            ),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
    let r = call(
        &env,
        post_json(
            "/api/auth/login",
            serde_json::json!({"username":"admin","password":"password123"}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn api_token_works_as_bearer() {
    let env = env(true).await;
    SettingsStore::new(&env.state.pool, &env.state.secrets)
        .set_secret(keys::AUTH_TOKEN, "script-token")
        .await
        .unwrap();
    let r = call(
        &env,
        get("/api/jobs")
            .header(header::AUTHORIZATION, "Bearer script-token")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = call(
        &env,
        get("/api/jobs")
            .header(header::AUTHORIZATION, "Bearer wrong")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // The old ?token= query form is no longer accepted (it leaked into logs).
    let r = call(
        &env,
        get("/api/jobs?token=script-token")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_disabled_leaves_api_open_but_still_blocks_cross_origin() {
    let env = env(false).await;
    let r = call(&env, get("/api/jobs").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);
    let r = call(&env, get("/api/auth/status").body(Body::empty()).unwrap()).await;
    assert_eq!(r.json["auth_enabled"], false);

    // A page on another site posting to us is refused.
    let r = call(
        &env,
        Request::post("/api/jobs/x/cancel")
            .header(header::HOST, "nas:8080")
            .header(header::ORIGIN, "https://evil.example")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // And no CORS headers are offered.
    let res = crate::build_router(env.state.clone())
        .oneshot(
            Request::options("/api/settings")
                .header(header::HOST, "nas:8080")
                .header(header::ORIGIN, "https://evil.example")
                .header("access-control-request-method", "PUT")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(res.headers().get("access-control-allow-origin").is_none());
}

#[tokio::test]
async fn settings_reject_unsafe_output_pattern_without_partial_writes() {
    let env = env(false).await;
    let req = Request::put("/api/settings")
        .header(header::HOST, "nas:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({
                "default_model": "should-not-be-saved",
                "output_pattern": "../../{name}.srt"
            })
            .to_string(),
        ))
        .unwrap();
    let r = call(&env, req).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let stored = SettingsStore::new(&env.state.pool, &env.state.secrets)
        .get(keys::DEFAULT_MODEL)
        .await
        .unwrap();
    assert_eq!(stored, None, "no field may be written when one is invalid");

    let req = Request::put("/api/settings")
        .header(header::HOST, "nas:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({ "concurrency": 999 }).to_string(),
        ))
        .unwrap();
    assert_eq!(call(&env, req).await.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn job_with_path_like_language_is_rejected() {
    let env = env(false).await;
    SettingsStore::new(&env.state.pool, &env.state.secrets)
        .set(keys::CUSTOM_SERVER_URL, "http://localhost:1")
        .await
        .unwrap();
    let r = call(
        &env,
        post_json(
            "/api/jobs",
            serde_json::json!({
                "path": "Show/E01.mkv",
                "provider": "custom",
                "target_language": "..\\..\\evil"
            }),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{:?}", r.json);

    let r = call(
        &env,
        post_json(
            "/api/jobs",
            serde_json::json!({
                "path": "Show/E01.mkv",
                "provider": "custom",
                "target_language": "German"
            }),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.json);
}

#[tokio::test]
async fn unknown_api_route_is_json_404() {
    let env = env(false).await;
    let r = call(&env, get("/api/nope").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.json["code"], "not_found");
}

#[tokio::test]
async fn upload_accepts_files_over_two_megabytes() {
    let env = env(false).await;
    SettingsStore::new(&env.state.pool, &env.state.secrets)
        .set(keys::CUSTOM_SERVER_URL, "http://localhost:1")
        .await
        .unwrap();
    // ~3 MB subtitle: above axum's 2 MB default, below our 10 MB cap.
    let mut srt = String::new();
    let mut i = 0;
    while srt.len() < 3 * 1024 * 1024 {
        i += 1;
        srt.push_str(&format!(
            "{i}\n00:00:01,000 --> 00:00:02,000\nLine number {i} with some padding text.\n\n"
        ));
    }
    let boundary = "XBOUNDARYX";
    let mut body = Vec::new();
    for (name, value) in [("path", "Show/E01.mkv"), ("provider", "custom")] {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"E01.srt\"\r\nContent-Type: text/plain\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(srt.as_bytes());
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let req = Request::post("/api/jobs/upload")
        .header(header::HOST, "nas:8080")
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    let r = call(&env, req).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.json);
}

#[tokio::test]
async fn healthz_is_open_and_reports_database_state() {
    // Open even with login on, so the Docker health check needs no session.
    let env = env(true).await;
    let r = call(&env, get("/api/healthz").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json["status"], "ok");
    assert_eq!(r.json["database"], "ok");

    env.state.pool.close().await;
    let r = call(&env, get("/api/healthz").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.json["database"], "unavailable");
}
