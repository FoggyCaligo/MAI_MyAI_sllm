use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use tower::ServiceExt;
fn config(dir: &std::path::Path) -> Config {
    Config {
        manager: None,
        model: "test".into(),
        model_labels: HashMap::new(),
        llama_url: "http://127.0.0.1:0".into(),
        llama_mode: BackendMode::Router,
        max_output_tokens: 1024,
        ui_dir: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../python/mai/app/static"),
        workspace_root: None,
        enable_terminal: false,
        reasoning_monitor: true,
        memory_db: None,
        segment_db: None,
        memory_write: false,
        memory_auto_recall: false,
        aside: None,
        chat_db: Some(dir.join("chat.sqlite3")),
        login_db: Some(dir.join("log.sqlite3")),
        upload_root: Some(dir.join("uploads")),
        voice: assets::VoiceConfig::default(),
        remote_binaries: HashMap::new(),
        history_limit: 16,
        model_timeout: Duration::from_secs(500),
        inline_tool_chars: 8000,
        guard_limits: (5, 5),
        resource_minimums: (6144, 1024),
    }
}
fn users() -> Vec<User> {
    vec![
        User {
            user_id: "owner".into(),
            user_pw: "password".into(),
            db_id: "stable-owner".into(),
            trial: false,
        },
        User {
            user_id: "trial-a".into(),
            user_pw: "p".into(),
            db_id: "trial-stable-a".into(),
            trial: true,
        },
        User {
            user_id: "trial-b".into(),
            user_pw: "p".into(),
            db_id: "trial-stable-b".into(),
            trial: true,
        },
    ]
}
async fn request(
    app: &App,
    method: &str,
    url: &str,
    token: Option<&str>,
    content: Option<(&str, Vec<u8>)>,
) -> (StatusCode, Vec<u8>) {
    let mut req = Request::builder().method(method).uri(url);
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let body = if let Some((kind, bytes)) = content {
        req = req.header("content-type", kind);
        Body::from(bytes)
    } else {
        Body::empty()
    };
    let r = router(app.clone())
        .oneshot(req.body(body).unwrap())
        .await
        .unwrap();
    let status = r.status();
    (
        status,
        to_bytes(r.into_body(), 40 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
}
async fn auth(app: &App, user: &str) -> String {
    let token = new_token();
    app.data
        .lock()
        .await
        .sessions
        .insert(token.clone(), user.into());
    token
}
fn multipart(filename: &str, bytes: &[u8]) -> (&'static str, Vec<u8>) {
    let mut body=format!("--test-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
    body.extend_from_slice(bytes);
    body.extend_from_slice(b"\r\n--test-boundary--\r\n");
    ("multipart/form-data; boundary=test-boundary", body)
}
#[tokio::test]
async fn original_browser_nonce_and_login_ban_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::new(config(dir.path()), users()).unwrap();
    let (_, pre) = login_session(State(app.clone())).await;
    let nonce = pre.0["session_token"].as_str().unwrap().to_string();
    let mut headers = HeaderMap::new();
    headers.insert("x-mai-preauth-session", nonce.parse().unwrap());
    for n in 0..10 {
        let (code, _) = login_inner(
            State(app.clone()),
            headers.clone(),
            Json(Credentials {
                user_id: "owner".into(),
                user_pw: "wrong".into(),
            }),
        )
        .await;
        assert_eq!(
            code,
            if n == 9 {
                StatusCode::TOO_MANY_REQUESTS
            } else {
                StatusCode::FORBIDDEN
            }
        );
    }
    drop(app);
    let app = App::new(config(dir.path()), users()).unwrap();
    let response = login(
        State(app.clone()),
        headers.clone(),
        Json(Credentials {
            user_id: "owner".into(),
            user_pw: "password".into(),
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(response.headers().get("retry-after").is_some());
    // Expire the persisted ban to verify the unchanged UI nonce remains usable.
    app.login_limiter
        .as_ref()
        .unwrap()
        .remaining(&nonce, now() + 3601.0)
        .unwrap();
    let (status, _) = login_inner(
        State(app),
        headers,
        Json(Credentials {
            user_id: "owner".into(),
            user_pw: "password".into(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}
#[tokio::test]
async fn restart_restores_python_chat_and_job_but_never_authentication() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::new(config(dir.path()), users()).unwrap();
    let s = app.store.as_ref().unwrap();
    s.append(
        "stable-owner",
        "s",
        "user",
        "저장된 질문",
        Some(&json!({"attachments":["a.png"]})),
        1.0,
    )
    .unwrap();
    s.save_job(
        "stable-owner",
        "s",
        "old",
        &json!({"status":"running","created_at":1.0,"updated_at":1.0,"tools":[]}),
    )
    .unwrap();
    let token = auth(&app, "owner").await;
    drop(app);
    let app = App::new(config(dir.path()), users()).unwrap();
    assert_eq!(
        request(&app, "GET", "/session/s", Some(&token), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let token = auth(&app, "owner").await;
    let (code, data) = request(&app, "GET", "/session/s", Some(&token), None).await;
    assert_eq!(code, StatusCode::OK);
    let data: Value = serde_json::from_slice(&data).unwrap();
    assert_eq!(data["messages"][0]["content"], "저장된 질문");
    assert_eq!(data["messages"][0]["metadata"]["attachments"][0], "a.png");
    let (_, data) = request(&app, "GET", "/chat/jobs/old", Some(&token), None).await;
    let data: Value = serde_json::from_slice(&data).unwrap();
    assert_eq!(data["status"], "failed");
    assert!(data["response"].is_null());
    let other = auth(&app, "trial-a").await;
    assert_eq!(
        request(&app, "GET", "/chat/jobs/old", Some(&other), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let (_, data) = request(&app, "GET", "/session/s", Some(&other), None).await;
    assert!(serde_json::from_slice::<Value>(&data).unwrap()["messages"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        request(&app, "DELETE", "/session/s", Some(&token), None)
            .await
            .0,
        StatusCode::OK
    );
    assert!(app
        .store
        .as_ref()
        .unwrap()
        .messages("stable-owner", "s", None, false)
        .unwrap()
        .is_empty());
}
#[tokio::test]
async fn unchanged_ui_can_logout_and_login_again_with_the_same_browser_nonce() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::new(config(dir.path()), users()).unwrap();
    let (_, pre) = login_session(State(app.clone())).await;
    let nonce = pre.0["session_token"].as_str().unwrap();
    let mut h = HeaderMap::new();
    h.insert("x-mai-preauth-session", nonce.parse().unwrap());
    let (status, data) = login_inner(
        State(app.clone()),
        h.clone(),
        Json(Credentials {
            user_id: "owner".into(),
            user_pw: "password".into(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let old = data.0["token"].as_str().unwrap();
    let (status, data) = login_inner(
        State(app.clone()),
        h,
        Json(Credentials {
            user_id: "owner".into(),
            user_pw: "password".into(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(old, data.0["token"].as_str().unwrap());
    assert_eq!(
        request(&app, "GET", "/me", Some(old), None).await.0,
        StatusCode::UNAUTHORIZED
    );
}
#[tokio::test]
async fn upload_preview_and_model_images_are_private_and_persistent() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::new(config(dir.path()), users()).unwrap();
    let a = auth(&app, "trial-a").await;
    let b = auth(&app, "trial-b").await;
    let png = b"\x89PNG\r\n\x1a\nsynthetic-test";
    let (status, bytes) = request(
        &app,
        "POST",
        "/upload",
        Some(&a),
        Some(multipart("image.png", png)),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let path: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(PathBuf::from(path["path"].as_str().unwrap()).is_file());
    assert_eq!(
        request(&app, "GET", "/uploads/image/image.png", Some(&b), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let (status, bytes) = request(&app, "GET", "/uploads/image/image.png", Some(&a), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, png);
    let images = app
        .assets
        .images("trial-stable-a", false, &["image.png".into()])
        .await
        .unwrap();
    assert!(images[0]["image_url"]["url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));
    assert_eq!(
        request(
            &app,
            "POST",
            "/upload",
            Some(&a),
            Some(multipart("../escape", b"bad"))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert!(!dir.path().join("escape").exists());
    assert_eq!(
        request(
            &app,
            "POST",
            "/upload",
            None,
            Some(multipart("secret.txt", b"x"))
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
}
#[tokio::test]
async fn trial_cannot_control_models_remote_workers_or_voice() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::new(config(dir.path()), users()).unwrap();
    let token = auth(&app, "trial-a").await;
    for (method, path, body) in [
        (
            "POST",
            "/models/select",
            Some(("application/json", br#"{"model":"test"}"#.to_vec())),
        ),
        ("POST", "/remote/sessions", None),
        ("GET", "/remote/sessions/current", None),
        ("GET", "/voice/config", None),
    ] {
        assert_eq!(
            request(&app, method, path, Some(&token), body).await.0,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
}
#[tokio::test]
async fn voice_config_works_without_python_or_whisper_and_default_ui_is_served() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::new(config(dir.path()), users()).unwrap();
    let token = auth(&app, "owner").await;
    let (status, data) = request(&app, "GET", "/voice/config", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&data).unwrap()["stt_provider"],
        "web_speech"
    );
    let (status, data) = request(&app, "GET", "/", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8(data)
        .unwrap()
        .contains("/static/resumable-chat.js"));
    let (status, data) = request(&app, "GET", "/static/remote-agent-linux.sh", None, None).await;
    assert_eq!(status, StatusCode::OK);
    let script = String::from_utf8(data).unwrap();
    assert!(script.contains("/binary/linux"));
    assert!(!script.contains("pip "));
    assert_eq!(
        request(
            &app,
            "POST",
            "/voice/transcribe",
            Some(&token),
            Some(multipart("v.wav", b"RIFF0000WAVE"))
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
}
#[tokio::test]
async fn native_remote_ui_aliases_preserve_scope_and_require_agent_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::new(config(dir.path()), users()).unwrap();
    let token = auth(&app, "owner").await;
    let (status, data) = request(&app, "POST", "/remote/sessions", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    let data: Value = serde_json::from_slice(&data).unwrap();
    let id = data["session_id"].as_str().unwrap();
    assert!(data["agent_secret"].as_str().is_some());
    let (_, current) = request(&app, "GET", "/remote/sessions/current", Some(&token), None).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&current).unwrap()["session_id"],
        id
    );
    assert_eq!(
        request(
            &app,
            "GET",
            &format!("/remote/agent/{id}/binary/linux"),
            None,
            None
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request(
            &app,
            "DELETE",
            &format!("/remote/sessions/{id}"),
            Some(&token),
            None
        )
        .await
        .0,
        StatusCode::OK
    );
}
#[test]
fn explicit_memory_setup_preserves_existing_facts_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let loaded = settings::Loaded::load(
        dir.path(),
        [
            (
                "OWNER_USERS".into(),
                r#"[{"user_id":"o","user_pw":"p","db_id":"stable"}]"#.into(),
            ),
            ("MAI_RUST_MODEL".into(), "test".into()),
        ],
    )
    .unwrap();
    settings::initialize_memory(&loaded).unwrap();
    let p = dir.path().join("MAI_MEMORY/memory.sqlite3");
    let db = rusqlite::Connection::open(&p).unwrap();
    db.execute(
        "INSERT INTO evidence(kind,content,created_at) VALUES ('user_utterance','keep','t')",
        [],
    )
    .unwrap();
    settings::initialize_memory(&loaded).unwrap();
    assert_eq!(
        db.query_row("SELECT content FROM evidence", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "keep"
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM user_anchors", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn native_whisper_transport_requires_vad_and_reports_silence_or_invalid_results() {
    use axum::extract::State;
    use std::collections::VecDeque;
    struct Backend {
        responses: Mutex<VecDeque<Value>>,
        requests: Mutex<Vec<Vec<u8>>>,
    }
    async fn inference(State(b): State<Arc<Backend>>, body: axum::body::Bytes) -> Json<Value> {
        b.requests.lock().await.push(body.to_vec());
        Json(b.responses.lock().await.pop_front().unwrap())
    }
    let backend = Arc::new(Backend {
        responses: Mutex::new(VecDeque::from([
            json!({"text":"안녕하세요","segments":[{"start":0.1,"end":0.9}]}),
            json!({"text":"","segments":[]}),
            json!({"text":"bad"}),
        ])),
        requests: Mutex::new(vec![]),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app_backend = backend.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/inference", post(inference))
                .with_state(app_backend),
        )
        .await
        .unwrap()
    });
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    cfg.voice.provider = "local".into();
    cfg.voice.whisper_url = Some(format!("http://{address}/inference"));
    let app = App::new(cfg, users()).unwrap();
    let token = auth(&app, "owner").await;
    let (status, data) = request(
        &app,
        "POST",
        "/voice/activity",
        Some(&token),
        Some(multipart("voice.wav", b"RIFF0000WAVE")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&data).unwrap()["speech_start_seconds"],
        0.1
    );
    let (status, data) = request(
        &app,
        "POST",
        "/voice/transcribe",
        Some(&token),
        Some(multipart("voice.wav", b"RIFF0000WAVE")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        serde_json::from_slice::<Value>(&data).unwrap()["detail"],
        "insufficient_speech"
    );
    assert_eq!(
        request(
            &app,
            "POST",
            "/voice/activity",
            Some(&token),
            Some(multipart("voice.wav", b"RIFF0000WAVE"))
        )
        .await
        .0,
        StatusCode::BAD_GATEWAY
    );
    let requests = backend.requests.lock().await;
    assert_eq!(requests.len(), 3);
    for r in requests.iter() {
        let text = String::from_utf8_lossy(r);
        assert!(text.contains("name=\"vad\"\r\n\r\ntrue"));
        assert!(text.contains("verbose_json"));
    }
    server.abort();
}
