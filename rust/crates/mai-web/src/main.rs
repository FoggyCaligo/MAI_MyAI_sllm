//! Native MAI Web API. Loopback HTTP with explicitly configured HTTPS hosting.
//! Existing HTML/JS is served unchanged from the preserved python/ tree.
mod assets;
mod gateway;
mod hosting;
#[cfg(test)]
mod memory_tests;
mod remote_hub;
mod remote_ui;
#[cfg(test)]
mod replacement_tests;
mod settings;
mod store;
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse},
    routing::{get, post},
    Json, Router,
};
use mai_runtime::{
    aside_browser::{register_aside_browser, AsideBrowser, AsideConfig},
    file_mutations::{register_run_file_tools, RunFiles},
    llamacpp::{LlamaConfig, LlamaCpp},
    memory_postprocess::{
        CompletedTurn, FactExtractor, LlamaFactExtractor, MemoryPipeline, MemoryUpdate,
    },
    native_memory::{register_memory_session, MemorySession, NativeMemory},
    native_memory_write::FactWriter,
    native_tools::register_basics,
    stream_completion::StreamProgress,
    supervisor::{BackendMode, ModelSupervisor, PhysicalRam, Policy},
    terminal_sessions::{register_terminal_sessions, TerminalSessions},
    workspace_route::{register_switch, route_tool, WorkspaceRoute},
    workspace_tools::{register_workspace_reads, Workspace},
    BoxFuture, Engine, Event, Message, Registry, Role,
};
use mai_web::owned_processes;
use remote_hub::RemoteHub;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    env,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, watch, Mutex};
use tokio_util::sync::CancellationToken;
use tower_http::services::ServeDir;
use uuid::Uuid;

type Reply = (StatusCode, Json<Value>);
fn success(value: Value) -> Reply {
    (StatusCode::OK, Json(value))
}
fn failure(status: StatusCode, reason: &str) -> Reply {
    (status, Json(json!({"detail":reason})))
}
fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
fn owner_terminal_enabled(setting: Option<&str>) -> bool {
    !setting.is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "off"))
}

fn reasoning_monitor_enabled(setting: Option<&str>) -> Result<bool, String> {
    match setting.map(str::to_ascii_lowercase).as_deref() {
        None | Some("1" | "true" | "on") => Ok(true),
        Some("0" | "false" | "off") => Ok(false),
        _ => Err("AGENT_REASONING_MONITOR_ENABLED must be 1/true/on or 0/false/off".into()),
    }
}

fn memory_write_enabled(setting: Option<&str>) -> Result<bool, String> {
    match setting.map(str::to_ascii_lowercase).as_deref() {
        None | Some("0" | "false" | "off") => Ok(false),
        Some("1" | "true" | "on") => Ok(true),
        _ => Err("MAI_RUST_MEMORY_WRITE must be 1/true/on or 0/false/off".into()),
    }
}

fn memory_auto_recall_enabled(setting: Option<&str>) -> Result<bool, String> {
    match setting.map(str::to_ascii_lowercase).as_deref() {
        None | Some("0" | "false" | "off") => Ok(false),
        Some("1" | "true" | "on") => Ok(true),
        _ => Err("MAI_RUST_MEMORY_AUTO_RECALL must be 1/true/on or 0/false/off".into()),
    }
}

fn new_token() -> String {
    Uuid::new_v4().to_string()
}

#[derive(Clone, Deserialize)]
struct User {
    user_id: String,
    user_pw: String,
    db_id: String,
    #[serde(default)]
    trial: bool,
}
fn validate_users(users: &[User]) -> Result<(), String> {
    let logins: HashSet<_> = users.iter().map(|u| u.user_id.as_str()).collect();
    let ids: HashSet<_> = users.iter().map(|u| u.db_id.as_str()).collect();
    if logins.len() != users.len()
        || ids.len() != users.len()
        || users.iter().any(|u| {
            u.user_id.is_empty()
                || u.user_id != u.user_id.trim()
                || u.db_id.is_empty()
                || u.db_id != u.db_id.trim()
                || u.user_pw.is_empty()
                || (u.db_id != u.user_id && logins.contains(u.db_id.as_str()))
        })
    {
        return Err("invalid or colliding account user_id/db_id".into());
    }
    Ok(())
}
#[derive(Clone)]
struct Config {
    manager: Option<mai_web::lifecycle::client::Client>,
    model: String,
    model_labels: HashMap<String, String>,
    llama_url: String,
    llama_mode: BackendMode,
    max_output_tokens: u32,
    ui_dir: PathBuf,
    workspace_root: Option<PathBuf>,
    enable_terminal: bool,
    reasoning_monitor: bool,
    memory_db: Option<PathBuf>,
    segment_db: Option<PathBuf>,
    memory_write: bool,
    memory_auto_recall: bool,
    aside: Option<AsideConfig>,
    chat_db: Option<PathBuf>,
    login_db: Option<PathBuf>,
    upload_root: Option<PathBuf>,
    voice: assets::VoiceConfig,
    remote_binaries: HashMap<String, PathBuf>,
    history_limit: usize,
    model_timeout: Duration,
    inline_tool_chars: usize,
    guard_limits: (usize, usize),
    resource_minimums: (u64, u64),
}
struct PreAuth {
    until: Instant,
    failures: u8,
}
struct Job {
    owner: String,
    session: String,
    status: String,
    created: f64,
    updated: f64,
    response: Option<Value>,
    error: Option<String>,
    tools: Vec<Value>,
    round: Option<usize>,
    thinking: Option<String>,
    stream_progress: Option<Value>,
    memory_update: Option<Value>,
    cancel: CancellationToken,
}
impl Job {
    fn apply_event(&mut self, event: Event) {
        match event {
            Event::Round { number, callable } => {
                eprintln!(
                    "MAI agent round started round={number} callable_tools={}",
                    callable.len()
                );
                if number > self.round.unwrap_or(0) {
                    self.round = Some(number);
                    self.thinking = None;
                    self.stream_progress = Some(json!({
                        "round":number,"phase":"model_request","callable_tools":callable,
                        "reasoning_diagnostics":Value::Null
                    }));
                }
            }
            Event::Tool {
                name,
                arguments,
                ok,
                result,
            } => {
                eprintln!("MAI agent tool finished name={name} ok={ok}");
                self.tools.push(json!({
                    "name":name,"arguments":arguments,"ok":ok,
                    "error_type":if ok {Value::Null}else{json!("ToolError")},
                    "result":result.to_string(),
                }));
            }
            Event::ModelCompleted {
                number,
                elapsed_ms,
                outcome,
            } => {
                eprintln!(
                    "MAI agent model completed round={number} elapsed_ms={elapsed_ms} outcome={outcome}"
                );
                if let Some(Value::Object(progress)) = self.stream_progress.as_mut() {
                    progress.insert("model_elapsed_ms".into(), json!(elapsed_ms));
                    progress.insert("model_outcome".into(), json!(outcome));
                }
            }
            Event::Recovery {
                number,
                recovery,
                details,
            } => {
                eprintln!("MAI agent recovery round={number} kind={recovery}");
                self.thinking = None;
                self.stream_progress = Some(json!({
                    "round":number,"phase":"recovery","recovery_event":recovery,
                    "reasoning_diagnostics":details
                }));
            }
            Event::Final { answer } => {
                eprintln!(
                    "MAI agent final completed round={} answer_chars={}",
                    self.round.unwrap_or(0),
                    answer.chars().count()
                );
            }
            Event::Failed { .. } => {
                eprintln!("MAI agent failed round={}", self.round.unwrap_or(0));
            }
            Event::Cancelled => {
                eprintln!("MAI agent cancelled round={}", self.round.unwrap_or(0));
            }
            Event::Started => {}
        }
        self.updated = now();
    }
    fn apply_stream(&mut self, progress: &StreamProgress) {
        if progress.round == 0 || progress.round < self.round.unwrap_or(0) {
            return;
        }
        self.round = Some(progress.round);
        self.thinking = if progress.thinking.is_empty() {
            None
        } else {
            Some(progress.thinking.clone())
        };
        self.stream_progress = Some(progress.ui_snapshot());
        self.updated = now();
    }
    fn snapshot(&self, id: &str) -> Value {
        json!({
            "job_id":id,"status":self.status,"created_at":self.created,"updated_at":self.updated,
            "response":self.response,"error":self.error,"tools":self.tools,
            "model_round":self.round,"thinking":self.thinking,"stream_progress":self.stream_progress,
            "memory_update":self.memory_update,
            "verification_rejections":[]
        })
    }
}
struct Data {
    preauth: HashMap<String, PreAuth>,
    sessions: HashMap<String, String>, // auth bearer => user id
    session_seen: HashMap<String, Instant>,
    jobs: HashMap<String, Job>,
    history: HashMap<(String, String), Vec<Value>>,
}
#[derive(Clone)]
struct App {
    shutdown: CancellationToken,
    active_runs: Arc<std::sync::atomic::AtomicUsize>,
    store: Option<Arc<store::Store>>,
    login_limiter: Option<Arc<store::LoginLimiter>>,
    assets: Arc<assets::Assets>,
    supervisor: Arc<ModelSupervisor>,
    remote: Arc<RemoteHub>,
    workspace: Option<Workspace>,
    selected_model: Arc<Mutex<String>>,
    memory_gates: Arc<HashMap<String, Arc<Mutex<()>>>>,
    config: Arc<Config>,
    users: Arc<Vec<User>>,
    data: Arc<Mutex<Data>>,
}
impl App {
    fn new(config: Config, users: Vec<User>) -> Result<Self, String> {
        if config.model_timeout.is_zero()
            || config.guard_limits.0 == 0
            || config.guard_limits.1 == 0
        {
            return Err("model timeout and guard limits must be positive".into());
        }
        if config.max_output_tokens == 0 {
            return Err("MAI_RUST_MAX_OUTPUT_TOKENS must be positive".into());
        }
        validate_users(&users)?;
        mai_runtime::tool_results::Results::new(config.inline_tool_chars)?;
        if config.memory_auto_recall && config.memory_db.is_none() {
            return Err("MAI_RUST_MEMORY_DB_PATH required for automatic recall".into());
        }
        if config.memory_write {
            let owner = users
                .first()
                .ok_or("memory writes require configured owners")?;
            let memory = config
                .memory_db
                .as_ref()
                .ok_or("MAI_RUST_MEMORY_DB_PATH required for memory writes")?;
            let segments = config
                .segment_db
                .as_ref()
                .ok_or("MAI_RUST_SEGMENT_DB_PATH required for memory writes")?;
            // Validate existing schemas; never auto-create data or anchors.
            FactWriter::open(memory, &owner.db_id)?.with_sentence_breaker(segments)?;
        }
        let memory_gates = Arc::new(
            users
                .iter()
                .map(|u| (u.db_id.clone(), Arc::new(Mutex::new(()))))
                .collect(),
        );
        // Owner terminal defaults to enabled, with the process cwd as workspace root.
        // Trial jobs receive only their private confined upload workspace.
        // unless MAI_RUST_WORKSPACE_ROOT provides an explicit alternative.
        let root = match (config.workspace_root.clone(), config.enable_terminal) {
            (Some(path), _) => Some(path),
            (None, true) => {
                Some(std::env::current_dir().map_err(|e| format!("owner terminal cwd: {e}"))?)
            }
            (None, false) => None,
        };
        let workspace = root.as_ref().map(Workspace::owner).transpose()?;
        let mut policy = Policy::new(config.llama_url.clone());
        policy.mode = config.llama_mode;
        policy.min_ram_mib = config.resource_minimums.0;
        policy.min_vram_mib = config.resource_minimums.1;
        let supervisor = Arc::new(ModelSupervisor::new(policy, Arc::new(PhysicalRam))?);
        let store = config
            .chat_db
            .as_ref()
            .map(store::Store::open)
            .transpose()?
            .map(Arc::new);
        let mut recovered = HashMap::new();
        let selected = if let Some(store) = &store {
            for user in &users {
                store.migrate_identity(&user.user_id, &user.db_id)?;
            }
            for (id, owner, session, v) in store.recover_jobs()? {
                if let Some(user) = users.iter().find(|u| u.db_id == owner) {
                    recovered.insert(
                        id,
                        Job {
                            owner: user.user_id.clone(),
                            session,
                            status: v["status"]
                                .as_str()
                                .ok_or("corrupt persisted job status")?
                                .into(),
                            created: v["created_at"].as_f64().unwrap_or(0.0),
                            updated: v["updated_at"].as_f64().unwrap_or(0.0),
                            response: (!v["response"].is_null()).then(|| v["response"].clone()),
                            error: v["error"].as_str().map(str::to_owned),
                            tools: v["tools"].as_array().cloned().unwrap_or_default(),
                            round: v["model_round"].as_u64().map(|n| n as usize),
                            thinking: v["thinking"].as_str().map(str::to_owned),
                            stream_progress: None,
                            memory_update: (!v["memory_update"].is_null())
                                .then(|| v["memory_update"].clone()),
                            cancel: CancellationToken::new(),
                        },
                    );
                }
            }
            store
                .preference("selected_model")?
                .unwrap_or_else(|| config.model.clone())
        } else {
            config.model.clone()
        };
        let login_limiter = config
            .login_db
            .as_ref()
            .map(store::LoginLimiter::open)
            .transpose()?
            .map(Arc::new);
        let assets = Arc::new(assets::Assets::new(
            config.upload_root.clone(),
            config.voice.clone(),
        )?);
        Ok(Self {
            shutdown: CancellationToken::new(),
            active_runs: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            store,
            login_limiter,
            assets,
            supervisor,
            remote: RemoteHub::new(),
            workspace,
            selected_model: Arc::new(Mutex::new(selected)),
            memory_gates,
            config: Arc::new(config),
            users: Arc::new(users),
            data: Arc::new(Mutex::new(Data {
                preauth: HashMap::new(),
                sessions: HashMap::new(),
                session_seen: HashMap::new(),
                jobs: recovered,
                history: HashMap::new(),
            })),
        })
    }
    fn memory_user(&self, login: &str) -> Result<String, String> {
        self.users
            .iter()
            .find(|u| u.user_id == login)
            .map(|u| u.db_id.clone())
            .ok_or_else(|| "unknown authenticated memory owner".into())
    }
    fn is_owner(&self, login: &str) -> bool {
        self.users.iter().any(|u| u.user_id == login && !u.trial)
    }
    fn persist_job(&self, id: &str, job: &Job) -> Result<(), String> {
        if let Some(store) = &self.store {
            store.save_job(
                &self.memory_user(&job.owner)?,
                &job.session,
                id,
                &job.snapshot(id),
            )?;
        }
        Ok(())
    }
    async fn owner_auth(&self, headers: &HeaderMap) -> Result<String, Reply> {
        let user = self.auth(headers).await?;
        if !self.is_owner(&user) {
            return Err(failure(StatusCode::FORBIDDEN, "owner access required"));
        }
        Ok(user)
    }
    async fn auth(&self, headers: &HeaderMap) -> Result<String, Reply> {
        let header = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let token = header
            .strip_prefix("Bearer ")
            .filter(|token| !token.is_empty())
            .ok_or_else(|| failure(StatusCode::UNAUTHORIZED, "authentication required"))?;
        let mut data = self.data.lock().await;
        let user = data
            .sessions
            .get(token)
            .cloned()
            .ok_or_else(|| failure(StatusCode::UNAUTHORIZED, "invalid authorization token"))?;
        if data
            .session_seen
            .get(token)
            .is_some_and(|seen| seen.elapsed() > Duration::from_secs(10 * 3600))
        {
            data.sessions.remove(token);
            data.session_seen.remove(token);
            return Err(failure(
                StatusCode::UNAUTHORIZED,
                "authorization session expired",
            ));
        }
        data.session_seen.insert(token.to_string(), Instant::now());
        Ok(user)
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    user_id: String,
    user_pw: String,
}
#[derive(Deserialize)]
struct ChatInput {
    message: String,
    #[serde(default = "default_session")]
    session_id: String,
    model: Option<String>,
    remote_session_id: Option<String>,
    #[serde(default)]
    attachments: Vec<String>,
    #[allow(dead_code)]
    verify: Option<bool>, // legacy UI sends this; intentionally no Verifier
}
fn default_session() -> String {
    "default".into()
}

async fn home(State(app): State<App>) -> impl IntoResponse {
    let path = app.config.ui_dir.join("index.html");
    let mut html = match tokio::fs::read_to_string(path).await {
        Ok(html) => html,
        Err(_) => {
            return failure(StatusCode::SERVICE_UNAVAILABLE, "UI files unavailable").into_response()
        }
    };
    // Match legacy runtime injection without editing the UI source.
    let subtitle = "<div class=\"subtitle\">local personal agent</div>";
    let remote_marker="<button id=\"remote-btn\" type=\"button\" hidden aria-expanded=\"false\" aria-controls=\"remote-panel\" data-mai-icon=\"monitor\" data-mai-label=\"Remote connection\"></button>";
    let new_chat="<button id=\"new-chat-btn\" type=\"button\" data-mai-icon=\"message-plus\" data-mai-label=\"New chat\" title=\"New chat (keeps long-term memory)\"></button>";
    let markers = [
        subtitle,
        remote_marker,
        "<form id=\"chat-form\">",
        "<script src=\"/static/voice-input.js\"></script>",
        "</body>",
    ];
    if markers.iter().any(|marker| !html.contains(marker)) {
        return failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "UI compatibility marker missing",
        )
        .into_response();
    }
    html = html.replacen(subtitle, "<div class=\"subtitle\">My - AI</div>", 1);
    html = html.replacen(remote_marker, &format!("{new_chat}{remote_marker}"), 1);
    html = html.replacen(
        "<form id=\"chat-form\">",
        "<form id=\"chat-form\" novalidate>",
        1,
    );
    html=html.replacen("</body>",
        "<script src=\"/static/resumable-chat.js\"></script>\n<script src=\"/static/new-chat.js\"></script>\n</body>",1);
    Html(html).into_response()
}
async fn health(State(app): State<App>) -> Reply {
    success(
        json!({"status":"ok","mode":"rust","instance_id":app.config.manager.as_ref().map(|m|m.instance())}),
    )
}
async fn managed_shutdown(State(app): State<App>, headers: HeaderMap) -> Reply {
    let Some(manager) = &app.config.manager else {
        return failure(StatusCode::NOT_FOUND, "native manager is not configured");
    };
    if !manager.authorized(headers.get("authorization").and_then(|v| v.to_str().ok()))
        || headers.get("x-mai-instance").and_then(|v| v.to_str().ok()) != Some(manager.instance())
    {
        return failure(
            StatusCode::UNAUTHORIZED,
            "invalid native manager credentials",
        );
    }
    app.shutdown.cancel();
    success(json!({"accepted":true}))
}
async fn login_session(State(app): State<App>) -> Reply {
    let token = new_token();
    app.data.lock().await.preauth.insert(
        token.clone(),
        PreAuth {
            until: Instant::now() + Duration::from_secs(300),
            failures: 0,
        },
    );
    success(json!({"session_token":token}))
}
async fn login(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Credentials>,
) -> axum::response::Response {
    let (status, body) = login_inner(State(app), headers, Json(input)).await;
    let retry = body.0["retry_after_seconds"].as_u64();
    let mut response = (status, body).into_response();
    if let Some(seconds) = retry {
        response.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            seconds.to_string().parse().expect("integer header"),
        );
    }
    response
}
fn locked(seconds: u64) -> Reply {
    (
        StatusCode::TOO_MANY_REQUESTS,
        Json(
            json!({"detail":"Too many failed login attempts in this browser session","retry_after_seconds":seconds}),
        ),
    )
}
async fn login_inner(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Credentials>,
) -> Reply {
    let nonce = headers
        .get("x-mai-preauth-session")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if nonce.len() < 32 || nonce.len() > 256 || !nonce.is_ascii() {
        return failure(
            StatusCode::BAD_REQUEST,
            "pre-login browser session required",
        );
    }
    if let Some(limiter) = &app.login_limiter {
        match limiter.remaining(nonce, now()) {
            Ok(seconds) if seconds > 0 => return locked(seconds),
            Err(e) => return failure(StatusCode::INTERNAL_SERVER_ERROR, &e),
            _ => {}
        }
    } else {
        let mut data = app.data.lock().await;
        let pre = data.preauth.entry(nonce.to_string()).or_insert(PreAuth {
            until: Instant::now(),
            failures: 0,
        });
        if pre.failures >= 10 {
            if pre.until > Instant::now() {
                return locked(pre.until.duration_since(Instant::now()).as_secs() + 1);
            }
            pre.failures = 0;
        }
    }
    let principal = app.users.iter().find(|u| {
        u.user_id == input.user_id.trim() && {
            use subtle::ConstantTimeEq;
            bool::from(u.user_pw.as_bytes().ct_eq(input.user_pw.as_bytes()))
        }
    });
    let Some(principal) = principal else {
        if let Some(limiter) = &app.login_limiter {
            match limiter.failed(nonce, now()) {
                Ok(seconds) if seconds > 0 => return locked(seconds),
                Err(e) => return failure(StatusCode::INTERNAL_SERVER_ERROR, &e),
                _ => {}
            }
        } else {
            let mut data = app.data.lock().await;
            let pre = data
                .preauth
                .get_mut(nonce)
                .expect("validated browser nonce");
            pre.failures += 1;
            if pre.failures >= 10 {
                pre.until = Instant::now() + Duration::from_secs(3600);
                return locked(3600);
            }
        }
        return failure(StatusCode::FORBIDDEN, "invalid credentials");
    };
    if let Some(limiter) = &app.login_limiter {
        if let Err(e) = limiter.succeeded(nonce) {
            return failure(StatusCode::INTERNAL_SERVER_ERROR, &e);
        }
    }
    let mut data = app.data.lock().await;
    data.preauth.remove(nonce);
    data.sessions.retain(|_, id| id != &principal.user_id);
    let token = new_token();
    data.sessions
        .insert(token.clone(), principal.user_id.clone());
    success(
        json!({"token":token,"user_id":principal.user_id,"db_id":principal.db_id,"role":if principal.trial{"trial"}else{"owner"}}),
    )
}
async fn me(State(app): State<App>, headers: HeaderMap) -> Reply {
    let user = match app.auth(&headers).await {
        Ok(x) => x,
        Err(e) => return e,
    };
    let Some(p) = app.users.iter().find(|p| p.user_id == user) else {
        return failure(StatusCode::UNAUTHORIZED, "unknown user");
    };
    success(json!({"user_id":p.user_id,"db_id":p.db_id,"role":if p.trial {"trial"}else{"owner"}}))
}
async fn logout(State(app): State<App>, headers: HeaderMap) -> Reply {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    if app.auth(&headers).await.is_err() {
        return failure(StatusCode::UNAUTHORIZED, "authentication required");
    }
    app.data.lock().await.sessions.remove(token);
    success(json!({"logged_out":true}))
}

fn worker_secret(headers: &HeaderMap) -> &str {
    headers
        .get("x-mai-agent-secret")
        .and_then(|s| s.to_str().ok())
        .unwrap_or("")
}
async fn create_remote_session(State(app): State<App>, headers: HeaderMap) -> Reply {
    let owner = match app.owner_auth(&headers).await {
        Ok(o) => o,
        Err(e) => return e,
    };
    match app.remote.create(&owner).await {
        Ok(v) => success(v),
        Err(e) => failure(StatusCode::CONFLICT, &e),
    }
}
async fn revoke_owner_remote(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Reply {
    let owner = match app.owner_auth(&headers).await {
        Ok(o) => o,
        Err(e) => return e,
    };
    match app.remote.revoke_owner(&owner, &id).await {
        Ok(()) => success(json!({"ok":true})),
        Err(e) => failure(StatusCode::FORBIDDEN, &e),
    }
}
async fn remote_poll(State(app): State<App>, Path(id): Path<String>, headers: HeaderMap) -> Reply {
    match app.remote.poll(&id, worker_secret(&headers)).await {
        Ok(value) => success(value),
        Err(e) => failure(StatusCode::UNAUTHORIZED, &e),
    }
}
async fn remote_result(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Reply {
    match app
        .remote
        .resolve(&id, worker_secret(&headers), payload)
        .await
    {
        Ok(()) => success(json!({"ok":true})),
        Err(e) => failure(StatusCode::BAD_REQUEST, &e),
    }
}
async fn remote_disconnect(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Reply {
    match app.remote.revoke(&id, worker_secret(&headers)).await {
        Ok(()) => success(json!({"ok":true})),
        Err(e) => failure(StatusCode::UNAUTHORIZED, &e),
    }
}

fn model_label<'a>(
    configured: &'a HashMap<String, String>,
    entry: &'a Value,
    id: &'a str,
) -> &'a str {
    let path_name = entry
        .get("path")
        .and_then(Value::as_str)
        .and_then(|path| path.rsplit(['/', '\\']).next())
        .filter(|name| name.to_ascii_lowercase().ends_with(".gguf"));
    if let Some(name) = path_name {
        return name;
    }
    if let Some(label) = configured
        .get(id)
        .map(String::as_str)
        .filter(|label| !label.to_ascii_lowercase().starts_with("gguf-"))
    {
        return label;
    }
    entry
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| {
            !name.to_ascii_lowercase().starts_with("gguf-")
                && name.to_ascii_lowercase().ends_with(".gguf")
        })
        .unwrap_or(id)
}

async fn models(State(app): State<App>, headers: HeaderMap) -> Reply {
    let user = match app.auth(&headers).await {
        Ok(u) => u,
        Err(e) => return e,
    };
    let entries = match app.supervisor.catalog().await {
        Ok(entries) => entries,
        Err(_) => {
            return failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "llama.cpp model catalog unavailable",
            )
        }
    };
    let current = if app.is_owner(&user) {
        app.selected_model.lock().await.clone()
    } else {
        app.config.model.clone()
    };
    let mut labels = serde_json::Map::new();
    let mut models = Vec::new();
    for entry in entries {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !app.is_owner(&user) && id != app.config.model {
            continue;
        }
        models.push(id.to_owned());
        let label = model_label(&app.config.model_labels, &entry, id);
        labels.insert(id.to_owned(), json!(label));
    }
    success(json!({
        "models":models,"current":current,"locked":!app.is_owner(&user),
        "labels":labels,"backend":"llamacpp"
    }))
}
async fn model_select(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Value>,
) -> Reply {
    if let Err(e) = app.owner_auth(&headers).await {
        return e;
    }
    let Some(model) = input
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return failure(StatusCode::UNPROCESSABLE_ENTITY, "model must be non-empty");
    };
    // A single guard serializes selection, preload and all ongoing chat runs.
    let token = CancellationToken::new();
    let _guard = match app.supervisor.acquire(model, &token).await {
        Ok(guard) => guard,
        Err(err) => return failure(StatusCode::SERVICE_UNAVAILABLE, &err),
    };
    if let Some(store) = &app.store {
        if let Err(e) = store.set_preference("selected_model", model) {
            return failure(StatusCode::INTERNAL_SERVER_ERROR, &e);
        }
    }
    *app.selected_model.lock().await = model.to_string();
    success(json!({"model":model,"status":"loaded"}))
}

async fn submit_job(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<ChatInput>,
) -> Reply {
    let user = match app.auth(&headers).await {
        Ok(x) => x,
        Err(e) => return e,
    };
    if input.message.trim().is_empty() || input.session_id.trim().is_empty() {
        return failure(StatusCode::UNPROCESSABLE_ENTITY, "empty prompt/session");
    }
    let selected = if app.is_owner(&user) {
        app.selected_model.lock().await.clone()
    } else {
        app.config.model.clone()
    };
    if input.model.as_ref().is_some_and(|m| m != &selected) {
        return failure(
            StatusCode::CONFLICT,
            "requested model differs from selected model",
        );
    }
    let images = match app
        .assets
        .images(
            &app.memory_user(&user).unwrap(),
            app.is_owner(&user),
            &input.attachments,
        )
        .await
    {
        Ok(images) => images,
        Err(e) => return e,
    };
    if !app.is_owner(&user) && input.remote_session_id.is_some() {
        return failure(StatusCode::FORBIDDEN, "remote management is owner only");
    }
    if let Some(id) = input.remote_session_id.as_deref() {
        if !app.remote.belongs_to(&user, id).await {
            return failure(
                StatusCode::FORBIDDEN,
                "remote session belongs to another owner or is missing",
            );
        }
    }
    let job_id = new_token();
    let cancel = CancellationToken::new();
    let persisted_history = if let Some(store) = &app.store {
        let owner = app.memory_user(&user).unwrap();
        let history = match store.messages(
            &owner,
            &input.session_id,
            Some(app.config.history_limit),
            true,
        ) {
            Ok(v) => v,
            Err(e) => return failure(StatusCode::INTERNAL_SERVER_ERROR, &e),
        };
        let metadata = json!({"attachments":input.attachments});
        if let Err(e) = store.append(
            &owner,
            &input.session_id,
            "user",
            &input.message,
            Some(&metadata),
            now(),
        ) {
            return failure(StatusCode::INTERNAL_SERVER_ERROR, &e);
        }
        Some(history)
    } else {
        None
    };
    let previous = {
        let mut data = app.data.lock().await;
        let mut finished: Vec<_> = data
            .jobs
            .iter()
            .filter(|(_, j)| {
                !matches!(j.status.as_str(), "pending" | "running")
                    && !j
                        .memory_update
                        .as_ref()
                        .is_some_and(|v| v["status"] == "pending")
            })
            .map(|(id, j)| (id.clone(), j.created))
            .collect();
        finished.sort_by(|a, b| a.1.total_cmp(&b.1));
        let remove = finished.len().saturating_sub(64);
        for (id, _) in finished.into_iter().take(remove) {
            data.jobs.remove(&id);
        }
        for job in data
            .jobs
            .values_mut()
            .filter(|j| j.owner == user && (j.status == "pending" || j.status == "running"))
        {
            job.cancel.cancel();
        }
        let cached = data.history.get(&(user.clone(), input.session_id.clone()));
        let previous = persisted_history
            .as_ref()
            .or(cached)
            .map(|stored| {
                stored[stored.len().saturating_sub(app.config.history_limit)..]
                    .iter()
                    .filter_map(|item| {
                        let role = match item.get("role").and_then(Value::as_str) {
                            Some("user") => Role::User,
                            Some("assistant") => Role::Assistant,
                            _ => return None,
                        };
                        Some(Message {
                            role,
                            content: item.get("content")?.as_str()?.to_string(),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if app.store.is_none() {
            data.history
                .entry((user.clone(), input.session_id.clone()))
                .or_default()
                .push(json!({"role":"user","content":input.message,"created_at":now()}));
        }
        data.jobs.insert(
            job_id.clone(),
            Job {
                owner: user.clone(),
                session: input.session_id.clone(),
                status: "pending".into(),
                created: now(),
                updated: now(),
                response: None,
                error: None,
                tools: vec![],
                round: None,
                thinking: None,
                stream_progress: None,
                memory_update: None,
                cancel: cancel.clone(),
            },
        );
        if let Some(job) = data.jobs.get(&job_id) {
            if let Err(e) = app.persist_job(&job_id, job) {
                data.jobs.remove(&job_id);
                return failure(StatusCode::INTERNAL_SERVER_ERROR, &e);
            }
        }
        previous
    };
    tokio::spawn(run_job(RunJob {
        app: app.clone(),
        id: job_id.clone(),
        user,
        session: input.session_id,
        message: input.message,
        selected,
        previous,
        images,
        remote_session_id: input.remote_session_id,
        cancel,
    }));
    (
        StatusCode::OK,
        Json(json!({"job_id":job_id,"status":"pending"})),
    )
}
struct RunJob {
    app: App,
    id: String,
    user: String,
    session: String,
    message: String,
    selected: String,
    previous: Vec<Message>,
    images: Vec<Value>,
    remote_session_id: Option<String>,
    cancel: CancellationToken,
}
struct RunCount(Arc<std::sync::atomic::AtomicUsize>);
impl Drop for RunCount {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}
async fn run_job(request: RunJob) {
    request
        .app
        .active_runs
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let _active = RunCount(request.app.active_runs.clone());
    let RunJob {
        app,
        id,
        user,
        session,
        message,
        selected,
        previous,
        images,
        remote_session_id,
        cancel,
    } = request;
    let restart_ticket = Arc::new(Mutex::new(mai_web::lifecycle::client::RunRestart::default()));
    let mut restart_guard = app
        .config
        .manager
        .clone()
        .filter(|_| app.is_owner(&user))
        .map(|client| {
            mai_web::lifecycle::client::RunGuard::new(client, id.clone(), restart_ticket.clone())
        });
    let memory_user = match app.memory_user(&user) {
        Ok(owner) => owner,
        Err(error) => {
            if let Some(job) = app.data.lock().await.jobs.get_mut(&id) {
                job.status = "failed".into();
                job.error = Some(error);
                let _ = app.persist_job(&id, job);
            }
            return;
        }
    };
    // Keep this owner's next inference behind its previous memory update.
    // The answer is published before postprocessing while this guard remains.
    let _memory_gate = if app.config.memory_write {
        let gate = app
            .memory_gates
            .get(&memory_user)
            .expect("validated configured owner")
            .clone();
        Some(tokio::select! {
            biased;
            _=cancel.cancelled()=>{
                if let Some(job)=app.data.lock().await.jobs.get_mut(&id) { job.status="cancelled".into();job.updated=now();let _=app.persist_job(&id,job); }
                return;
            }
            guard=gate.lock_owned()=>guard,
        })
    } else {
        None
    };
    {
        let mut data = app.data.lock().await;
        if let Some(job) = data.jobs.get_mut(&id) {
            job.status = "running".into();
            job.updated = now();
        }
    }
    let workspace = if app.is_owner(&user) {
        Ok(app.workspace.clone())
    } else {
        app.assets
            .directory(&memory_user, false)
            .and_then(Workspace::new)
            .map(Some)
    };
    let workspace = match workspace {
        Ok(v) => v,
        Err(error) => {
            if let Some(job) = app.data.lock().await.jobs.get_mut(&id) {
                job.status = "failed".into();
                job.error = Some(error);
                let _ = app.persist_job(&id, job);
            }
            return;
        }
    };
    let run_files = match workspace
        .as_ref()
        .map(|workspace| RunFiles::new(workspace.clone()).map(Arc::new))
        .transpose()
    {
        Ok(scope) => scope,
        Err(err) => {
            let mut data = app.data.lock().await;
            if let Some(job) = data.jobs.get_mut(&id) {
                job.status = "failed".into();
                job.updated = now();
                job.error = Some(format!("workspace scratch initialization: {err}"));
                let _ = app.persist_job(&id, job);
            }
            return;
        }
    };
    let route = Arc::new(
        WorkspaceRoute::new(
            user.clone(),
            id.replace('-', ""),
            remote_session_id,
            app.remote.clone(),
        )
        .expect("nonempty authenticated run identifiers"),
    );
    let tools_scope = run_files.clone();
    let terminal_sessions = if app.config.enable_terminal && app.is_owner(&user) {
        match (&run_files, &workspace) {
            (Some(scope), Some(workspace)) => Some(Arc::new(TerminalSessions::new(
                scope.clone(),
                workspace.root().to_path_buf(),
            ))),
            _ => None,
        }
    } else {
        None
    };
    let active_sessions = terminal_sessions.clone();
    let config = LlamaConfig {
        endpoint: app.config.llama_url.clone(),
        model: selected.clone(),
        max_output_tokens: app.config.max_output_tokens,
    };
    let (tx, mut rx) = mpsc::channel(128);
    let (progress_tx, mut progress_rx) = watch::channel(StreamProgress::default());
    let memory_model = config.clone();
    let aside_browser = app
        .config
        .aside
        .clone()
        .map(|config| Arc::new(AsideBrowser::new(config)));
    let mut automatic_recall = false;
    let outcome = {
        let task = async {
            let _model_guard = app.supervisor.acquire(&selected, &cancel).await?;
            let mut model = LlamaCpp::new(config)?
                .with_streaming(progress_tx)?
                .with_reasoning_monitor(app.config.reasoning_monitor)?
                .with_images(images)?
                .with_system_prompt(mai_runtime::prompts::agent(app.is_owner(&user)))?;
            let mut tools = Registry::new();
            register_basics(&mut tools)?;
            mai_runtime::web::register_web(&mut tools)?;
            mai_runtime::market::register_market(&mut tools)?;
            if app.is_owner(&user) {
                if let Some(browser) = &aside_browser {
                    register_aside_browser(&mut tools, browser.clone(), cancel.clone())?;
                }
            }
            // The stable Python db_id is the memory owner, not the login name.
            // Search always opens a read-only connection, even when postprocessing
            // writes are explicitly enabled via a separate configuration flag.
            if let Some(path) = &app.config.memory_db {
                let memory = MemorySession::new(NativeMemory::new(path, memory_user.clone())?);
                if app.config.memory_auto_recall {
                    let reader = memory.clone();
                    let text = message.clone();
                    automatic_recall =
                        tokio::task::spawn_blocking(move || reader.auto_recall(&text))
                            .await
                            .map_err(|e| format!("automatic memory recall worker: {e}"))??;
                    if cancel.is_cancelled() {
                        return Err("cancelled".into());
                    }
                }
                register_memory_session(&mut tools, memory.clone())?;
                model = model.with_memory(memory)?;
            }
            let mut pc = Registry::new();
            if let (Some(workspace), Some(scope)) = (&workspace, &tools_scope) {
                let limited = workspace.scoped_to_run(&scope.scratch_path()?)?;
                register_workspace_reads(&mut pc, &limited)?;
                register_run_file_tools(&mut pc, scope)?;
                if let Some(manager) = &active_sessions {
                    register_terminal_sessions(&mut pc, manager.clone(), cancel.clone())?;
                }
            }
            for name in [
                "file_list",
                "file_search",
                "file_delete",
                "file_move",
                "file_copy",
                "code_read",
                "code_search",
                "calculator",
                "current_time",
                "csv_aggregate",
            ] {
                pc.take(name);
                tools.take(name);
            }
            for name in pc.names() {
                let tool = pc.take(&name).expect("registered PC tool");
                if app.is_owner(&user) {
                    tools.register(route_tool(tool, route.clone()))?;
                } else if matches!(
                    name.as_str(),
                    "document_read" | "code_symbols" | "file_write"
                ) {
                    tools.register(tool)?;
                }
            }
            if app.is_owner(&user) {
                if let Some(client) = &app.config.manager {
                    mai_web::lifecycle::client::register_restart_tool(
                        &mut tools,
                        client.clone(),
                        id.clone(),
                        restart_ticket.clone(),
                    )?;
                }
                assets::register_download(&mut tools, app.assets.clone())?;
                register_switch(&mut tools, route.clone())?;
            }
            let mut engine = Engine::new(model, tools, app.config.model_timeout)
                .and_then(|engine| {
                    engine
                        .with_guards(app.config.guard_limits.0, app.config.guard_limits.1)
                        .and_then(|e| e.with_tool_result_limit(app.config.inline_tool_chars))
                })
                .map_err(|err| err.to_string())?;
            engine
                .run_with_history(&message, &previous, &cancel, &tx)
                .await
                .map_err(|err| format!("{err:?}"))
        };
        tokio::pin!(task);
        let mut progress_open = true;
        let outcome = loop {
            tokio::select! {
                result=&mut task=>{
                    break result;
                }
                event=rx.recv()=>{
                    if let Some(event)=event {
                        let mut data=app.data.lock().await;
                        if let Some(job)=data.jobs.get_mut(&id) {
                            job.apply_event(event);
                        }
                    }
                }
                changed=progress_rx.changed(), if progress_open=>{
                    if changed.is_ok() {
                        let progress = progress_rx.borrow_and_update().clone();
                        if let Some(job)=app.data.lock().await.jobs.get_mut(&id) { job.apply_stream(&progress); }
                    } else { progress_open=false; }
                }
            }
        };
        // A ready model result can win the select before final queued events.
        // Drain reliable tool events and the latest coalesced stream snapshot.
        if let Some(job) = app.data.lock().await.jobs.get_mut(&id) {
            while let Ok(event) = rx.try_recv() {
                job.apply_event(event);
            }
            job.apply_stream(&progress_rx.borrow());
        }
        outcome
    };
    // Close this run's Aside MCP process, preserving the user's browser/tabs.
    let aside_cleanup_error = match aside_browser {
        Some(browser) => browser.close().await.err(),
        None => None,
    };
    // Wait for every in-flight blocking file operation before sealing and
    // deleting this run's scratch. Late queued operations observe the closed run.
    // Child shells must exit before their scratch directory is removed.
    if let Some(sessions) = terminal_sessions {
        sessions.close_all().await;
    }
    // Notify the worker immediately on user cancellation, even while
    // a previous native.invoke is still executing remotely.
    let remote_cancel_error = if cancel.is_cancelled() {
        route.cancel_remote().await.err()
    } else {
        None
    };
    let remote_cleanup_error = route.cleanup().await.err();
    let cleanup_error = if let Some(scope) = run_files {
        match tokio::task::spawn_blocking(move || scope.cleanup()).await {
            Ok(Ok(())) => None,
            Ok(Err(err)) => Some(err),
            Err(err) => Some(format!("scratch cleanup worker: {err}")),
        }
    } else {
        None
    };
    let errors: Vec<_> = [
        remote_cancel_error,
        remote_cleanup_error,
        aside_cleanup_error,
    ]
    .into_iter()
    .flatten()
    .collect();
    let remote_cleanup_error = if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    };
    let cleanup_error = match (cleanup_error, remote_cleanup_error) {
        (None, None) => None,
        (Some(e), None) | (None, Some(e)) => Some(e),
        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
    };
    let mut data = app.data.lock().await;
    let Some(job) = data.jobs.get_mut(&id) else {
        return;
    };
    job.updated = now();
    let mut pending_memory = None;
    let mut pending_history_message = None;
    if cancel.is_cancelled() {
        job.status = "cancelled".into();
        job.error = Some(match cleanup_error {
            Some(err) => format!("cancelled; scratch cleanup failed: {err}"),
            None => "cancelled".into(),
        });
    } else if let Some(err) = cleanup_error {
        job.status = "failed".into();
        job.error = Some(format!("scratch cleanup failed: {err}"));
    } else if let Ok(result) = outcome {
        if app.config.memory_write {
            match CompletedTurn::from_outcome(&message, &previous, &result) {
                Ok(turn) => {
                    pending_memory = Some(turn.with_automatic_recall(automatic_recall));
                    job.memory_update = Some(json!({"status":"pending"}));
                }
                Err(error) => job.memory_update = Some(json!({"status":"failed","error":error})),
            }
        }
        if let Some(store) = &app.store {
            let metadata = json!({"model":selected,"model_rounds":result.rounds,"tools":job.tools});
            if let Err(e) = store.append(
                &memory_user,
                &session,
                "assistant",
                &result.answer,
                Some(&metadata),
                now(),
            ) {
                job.status = "failed".into();
                job.error = Some(format!("chat persistence: {e}"));
                if pending_memory.is_some() {
                    job.memory_update = Some(
                        json!({"status":"failed","error":"answer persistence failed; memory was not started"}),
                    );
                }
                let _ = app.persist_job(&id, job);
                return;
            }
        }
        job.status = "completed".into();
        job.response = Some(json!({
            "answer":result.answer,"model":selected,"model_rounds":result.rounds,
            "tools":job.tools,"verification_rejections":[]
        }));
        if app.store.is_none() {
            pending_history_message =
                Some(json!({"role":"assistant","content":result.answer,"created_at":now()}));
        }
    } else {
        job.status = "failed".into();
        job.error = Some(
            outcome
                .err()
                .unwrap_or_else(|| "runtime finished without result".into()),
        );
    }
    if job.status == "failed" {
        if let Some(error) = job.error.clone() {
            let metadata = json!({
                "kind":"error","model":selected,"model_rounds":job.round.unwrap_or(0),
                "tools":job.tools
            });
            if let Some(store) = &app.store {
                if let Err(e) = store.append(
                    &memory_user,
                    &session,
                    "assistant",
                    &error,
                    Some(&metadata),
                    now(),
                ) {
                    job.error = Some(format!("{error}; chat error persistence: {e}"));
                }
            } else {
                pending_history_message = Some(json!({
                    "role":"assistant","content":error,"created_at":now(),"metadata":metadata
                }));
            }
        }
    }
    if let Some(job) = data.jobs.get_mut(&id) {
        if let Err(e) = app.persist_job(&id, job) {
            job.status = "failed".into();
            job.response = None;
            job.error = Some(format!("job persistence: {e}"));
            if pending_memory.take().is_some() {
                job.memory_update = Some(
                    json!({"status":"failed","error":"completion persistence failed; memory was not started"}),
                );
            }
        }
    }
    if let Some(message) = pending_history_message {
        data.history
            .entry((user.clone(), session.clone()))
            .or_default()
            .push(message);
    }
    drop(data);
    if let Some(turn) = pending_memory {
        let result = update_memory(&app, memory_user.clone(), turn, memory_model, &cancel).await;
        if let Some(job) = app.data.lock().await.jobs.get_mut(&id) {
            job.memory_update = Some(match result {
                Ok(update) => json!(update),
                Err(error) => json!({"status":"failed","error":error}),
            });
            job.updated = now();
            if let Err(e) = app.persist_job(&id, job) {
                job.memory_update =
                    Some(json!({"status":"failed","error":format!("job persistence: {e}")}));
            }
        }
    }
    if let Some(guard) = &mut restart_guard {
        let completed = app.data.lock().await.jobs.get(&id).is_some_and(|j| {
            j.status == "completed"
                && !cancel.is_cancelled()
                && !j
                    .memory_update
                    .as_ref()
                    .is_some_and(|m| matches!(m["status"].as_str(), Some("failed" | "pending")))
        });
        let update = match guard.finish(completed).await {
            Ok(value) => value,
            Err(error) => Some(json!({"status":"failed","error":error,"result_confirmed":false})),
        };
        if let Some(update) = update {
            if let Some(job) = app.data.lock().await.jobs.get_mut(&id) {
                if let Some(response) = job.response.as_mut() {
                    response["restart_update"] = update;
                }
                if let Err(error) = app.persist_job(&id, job) {
                    job.error = Some(format!("restart handoff persistence: {error}"));
                }
            }
        }
    }
}

struct SupervisedExtractor {
    inner: LlamaFactExtractor,
    supervisor: Arc<ModelSupervisor>,
    model: String,
    cancel: CancellationToken,
}
impl FactExtractor for SupervisedExtractor {
    fn extract<'a>(
        &'a mut self,
        turn: &'a CompletedTurn,
    ) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async move {
            let _guard = self.supervisor.acquire(&self.model, &self.cancel).await?;
            self.inner.extract(turn).await
        })
    }
}
async fn update_memory(
    app: &App,
    owner: String,
    turn: CompletedTurn,
    model: LlamaConfig,
    cancel: &CancellationToken,
) -> Result<MemoryUpdate, String> {
    let mut extractor = SupervisedExtractor {
        inner: LlamaFactExtractor::new(model.clone())?,
        supervisor: app.supervisor.clone(),
        model: model.model,
        cancel: cancel.clone(),
    };
    MemoryPipeline {
        memory_db: app
            .config
            .memory_db
            .clone()
            .ok_or("memory database is not configured")?,
        segment_db: app
            .config
            .segment_db
            .clone()
            .ok_or("Sentence_Breaker database is not configured")?,
        owner,
        extraction_timeout: Duration::from_secs(90),
    }
    .process(turn, &mut extractor, cancel)
    .await
}
async fn active_jobs(State(app): State<App>, headers: HeaderMap) -> Reply {
    let user = match app.auth(&headers).await {
        Ok(x) => x,
        Err(e) => return e,
    };
    let data = app.data.lock().await;
    success(
        json!({"jobs":data.jobs.iter().filter(|(_,j)|j.owner==user &&(j.status=="pending"||j.status=="running"))
        .map(|(id,j)|j.snapshot(id)).collect::<Vec<_>>()}),
    )
}
async fn get_job(State(app): State<App>, Path(id): Path<String>, headers: HeaderMap) -> Reply {
    let user = match app.auth(&headers).await {
        Ok(x) => x,
        Err(e) => return e,
    };
    let data = app.data.lock().await;
    if let Some(job) = data.jobs.get(&id).filter(|j| j.owner == user) {
        return success(job.snapshot(&id));
    }
    drop(data);
    if let Some(store) = &app.store {
        return match store.job(&app.memory_user(&user).unwrap(), &id) {
            Ok(Some(v)) => success(v),
            Ok(None) => failure(StatusCode::NOT_FOUND, "chat job not found"),
            Err(e) => failure(StatusCode::INTERNAL_SERVER_ERROR, &e),
        };
    }
    failure(StatusCode::NOT_FOUND, "chat job not found")
}
async fn cancel_job(State(app): State<App>, Path(id): Path<String>, headers: HeaderMap) -> Reply {
    let user = match app.auth(&headers).await {
        Ok(x) => x,
        Err(e) => return e,
    };
    let mut data = app.data.lock().await;
    match data.jobs.get_mut(&id).filter(|j| j.owner == user) {
        Some(job) => {
            let active = job.status == "pending" || job.status == "running";
            if active {
                job.cancel.cancel();
            }
            success(json!({"cancelled":active,"job":job.snapshot(&id)}))
        }
        None => failure(StatusCode::NOT_FOUND, "chat job not found"),
    }
}
async fn session_history(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Reply {
    let user = match app.auth(&headers).await {
        Ok(x) => x,
        Err(e) => return e,
    };
    if let Some(store) = &app.store {
        return match store.messages(&app.memory_user(&user).unwrap(), &id, None, false) {
            Ok(messages) => success(json!({"session_id":id,"messages":messages})),
            Err(e) => failure(StatusCode::INTERNAL_SERVER_ERROR, &e),
        };
    }
    let data = app.data.lock().await;
    success(
        json!({"session_id":id,"messages":data.history.get(&(user,id.clone())).cloned().unwrap_or_default()}),
    )
}
async fn clear_session(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Reply {
    let user = match app.auth(&headers).await {
        Ok(x) => x,
        Err(e) => return e,
    };
    let mut data = app.data.lock().await;
    for job in data
        .jobs
        .values_mut()
        .filter(|j| j.owner == user && j.session == id)
    {
        job.cancel.cancel();
    }
    if let Some(store) = &app.store {
        if let Err(e) = store.clear(&app.memory_user(&user).unwrap(), &id) {
            return failure(StatusCode::INTERNAL_SERVER_ERROR, &e);
        }
    }
    data.history.remove(&(user, id.clone()));
    success(json!({"session_id":id,"cleared":true}))
}

fn router(app: App) -> Router {
    Router::new()
        .route("/", get(home))
        .route("/health", get(health))
        .route("/internal/shutdown", post(managed_shutdown))
        .route("/login/session", get(login_session))
        .route("/login", post(login))
        .route("/me", get(me))
        .route("/logout", post(logout))
        .route("/models", get(models))
        .route("/models/select", post(model_select))
        .route("/remote/session", post(create_remote_session))
        .route(
            "/remote/session/{id}",
            axum::routing::delete(revoke_owner_remote),
        )
        .route("/remote/agent/{id}/poll", post(remote_poll))
        .route("/remote/agent/{id}/result", post(remote_result))
        .route(
            "/remote/agent/{id}",
            axum::routing::delete(remote_disconnect),
        )
        .route("/chat/jobs", post(submit_job))
        .route("/chat/jobs/active", get(active_jobs))
        .route("/chat/jobs/{id}", get(get_job).delete(cancel_job))
        .route("/session/{id}", get(session_history).delete(clear_session))
        .merge(assets::routes())
        .merge(remote_ui::routes())
        .nest_service("/static", ServeDir::new(app.config.ui_dir.clone()))
        .with_state(app)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let shutdown = owned_processes::signals()?;
    let root = settings::project_root()?;
    let mut loaded = settings::Loaded::load(&root, env::vars())?;
    if env::args().any(|a| a == "--init-memory") {
        settings::initialize_memory(&loaded)?;
        println!("기억 DB 준비 완료. 기존 데이터는 초기화하지 않았습니다.");
        return Ok(());
    }
    std::env::set_current_dir(&loaded.base)?;
    let port = loaded.port;
    if env::args().any(|a| a == "--check") {
        if !loaded.config.ui_dir.join("index.html").is_file() {
            return Err("Web UI files are missing".into());
        }
        println!(
            "설정 읽기 완료: {} (계정 {}개, 로컬 포트 {}). 모델 추론·GPU·마이크 검증은 별도입니다.",
            loaded.root.display(),
            loaded.users.len(),
            port
        );
        return Ok(());
    }
    // Bind first so a second server cannot load an additional model.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let _server_lease = settings::server_lease(&loaded)?;
    owned_processes::install()?;
    if env::args().any(|a| a == "--manage-llama")
        && (loaded.config.memory_write || !loaded.values.contains_key("MAI_RUST_MEMORY_WRITE"))
    {
        let (memory, segments) = settings::initialize_memory(&loaded)?;
        loaded.config.memory_db = Some(memory);
        loaded.config.segment_db = Some(segments);
        loaded.config.memory_write = true;
    }
    let mut managed = if env::args().any(|a| a == "--manage-llama") {
        Some(
            tokio::select! {_=shutdown.cancelled()=>return Err("startup cancelled".into()),result=settings::start_llama(&mut loaded)=>result?},
        )
    } else {
        None
    };
    let mut state = App::new(loaded.config, loaded.users).map_err(std::io::Error::other)?;
    state.shutdown = shutdown.clone();
    let mut hosting = tokio::select! {_=shutdown.cancelled()=>return Err("startup cancelled".into()),result=hosting::start(&loaded.values, port)=>result?};
    eprintln!("{}", hosting.description);
    let shutdown_state = state.clone();
    eprintln!("MAI Rust listening on http://127.0.0.1:{port}");
    if let Some(manager) = &state.config.manager {
        manager.ready(port).await?;
    }
    axum::serve(listener, router(state)).with_graceful_shutdown(async move {
        shutdown.cancelled().await;
        let data=shutdown_state.data.lock().await;
        for job in data.jobs.values(){job.cancel.cancel();}
        drop(data);
        let deadline=tokio::time::Instant::now()+Duration::from_secs(30);
        loop {
            if shutdown_state.active_runs.load(std::sync::atomic::Ordering::SeqCst)==0 && !shutdown_state.data.lock().await.jobs.values().any(|j|matches!(j.status.as_str(),"pending"|"running")||j.memory_update.as_ref().is_some_and(|v|v["status"]=="pending")){break;}
            if tokio::time::Instant::now()>=deadline{eprintln!("shutdown cleanup deadline exceeded; interrupted jobs will be recovered on restart");break;}
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }).await?;
    hosting.close().await?;
    if let Some(managed) = &mut managed {
        managed.close().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    fn test_app() -> Router {
        router(
            App::new(
                Config {
                    manager: None,
                    model: "test".into(),
                    model_labels: HashMap::new(),
                    llama_url: "http://127.0.0.1:0".into(),
                    llama_mode: BackendMode::Router,
                    max_output_tokens: 32768,
                    ui_dir: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .join("../../../python/mai/app/static"),
                    workspace_root: None,
                    enable_terminal: false,
                    reasoning_monitor: true,
                    memory_db: None,
                    segment_db: None,
                    memory_write: false,
                    memory_auto_recall: false,
                    aside: None,
                    chat_db: None,
                    login_db: None,
                    upload_root: None,
                    voice: assets::VoiceConfig::default(),
                    remote_binaries: HashMap::new(),
                    history_limit: 16,
                    model_timeout: Duration::from_secs(500),
                    inline_tool_chars: 8000,
                    guard_limits: (5, 5),
                    resource_minimums: (6144, 1024),
                },
                vec![User {
                    user_id: "owner".into(),
                    user_pw: "secret".into(),
                    db_id: "unit".into(),
                    trial: false,
                }],
            )
            .expect("valid test supervisor"),
        )
    }
    #[test]
    fn gguf_path_basename_is_used_before_router_alias() {
        let labels = HashMap::from([(
            "gguf-internal".to_string(),
            "gguf-internal".to_string(),
        )]);
        let router_entry =
            json!({"id":"gguf-internal","name":"gguf-d68576985925c13d130","path":"D:\\\\models\\\\gemma-4-12b-it-qat-q4_0.gguf"});
        assert_eq!(
            model_label(&labels, &router_entry, "gguf-internal"),
            "gemma-4-12b-it-qat-q4_0.gguf"
        );
    }

    #[test]
    fn owner_terminal_is_enabled_by_default_and_can_be_disabled() {
        assert!(owner_terminal_enabled(None));
        assert!(owner_terminal_enabled(Some("1")));
        assert!(!owner_terminal_enabled(Some("0")));
        assert!(!owner_terminal_enabled(Some("FALSE")));
        assert!(!owner_terminal_enabled(Some("off")));
    }
    #[test]
    fn reasoning_monitor_defaults_on_and_rejects_ambiguous_settings() {
        assert!(reasoning_monitor_enabled(None).unwrap());
        assert!(reasoning_monitor_enabled(Some("TRUE")).unwrap());
        assert!(!reasoning_monitor_enabled(Some("off")).unwrap());
        assert!(reasoning_monitor_enabled(Some("maybe")).is_err());
    }
    #[test]
    fn configured_gguf_filename_is_the_model_display_label() {
        let labels = HashMap::from([(
            "gguf-internal".to_string(),
            "Ornith-1.5-9B-Q8_0.gguf".to_string(),
        )]);
        let router_entry = json!({"id":"gguf-internal","name":"router-alias"});
        assert_eq!(
            model_label(&labels, &router_entry, "gguf-internal"),
            "Ornith-1.5-9B-Q8_0.gguf"
        );
    }
    #[test]
    fn owner_terminal_defaults_to_process_workspace() {
        let config = Config {
            manager: None,
            model: "test".into(),
            model_labels: HashMap::new(),
            llama_url: "http://127.0.0.1:0".into(),
            llama_mode: BackendMode::Router,
            max_output_tokens: 32768,
            ui_dir: PathBuf::from("."),
            workspace_root: None,
            enable_terminal: true,
            reasoning_monitor: true,
            memory_db: None,
            segment_db: None,
            memory_write: false,
            memory_auto_recall: false,
            aside: None,
            chat_db: None,
            login_db: None,
            upload_root: None,
            voice: assets::VoiceConfig::default(),
            remote_binaries: HashMap::new(),
            history_limit: 16,
            model_timeout: Duration::from_secs(500),
            inline_tool_chars: 8000,
            guard_limits: (5, 5),
            resource_minimums: (6144, 1024),
        };
        let app = App::new(config, vec![]).expect("owner workspace fallback");
        assert!(app.workspace.is_some());
        assert!(app.config.enable_terminal);
    }
    #[tokio::test]
    async fn private_chat_job_cannot_be_submitted_without_login() {
        let response = test_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/chat/jobs")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"message":"hello"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    #[tokio::test]
    async fn legacy_login_requires_pre_auth_token() {
        let response = test_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"user_id":"owner","user_pw":"secret"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    #[tokio::test]
    async fn login_issues_bearer_token_and_history_is_owner_scoped() {
        use axum::body::to_bytes;
        let app = test_app();
        let pre = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/login/session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let payload: Value =
            serde_json::from_slice(&to_bytes(pre.into_body(), 16_384).await.unwrap()).unwrap();
        let preauth = payload["session_token"].as_str().unwrap();
        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header("content-type", "application/json")
                    .header("x-mai-preauth-session", preauth)
                    .body(Body::from(r#"{"user_id":"owner","user_pw":"secret"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        let login_data: Value =
            serde_json::from_slice(&to_bytes(login.into_body(), 16_384).await.unwrap()).unwrap();
        let token = login_data["token"].as_str().unwrap();
        let history = app
            .oneshot(
                Request::builder()
                    .uri("/session/default")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(history.status(), StatusCode::OK);
    }
    #[tokio::test]
    async fn health_reports_native_server_liveness() {
        let response = test_app()
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}
