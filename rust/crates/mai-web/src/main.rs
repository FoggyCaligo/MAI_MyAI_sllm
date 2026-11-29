//! MAI Web API PREVIEW. Loopback only; not a production MAI replacement.
//! Existing HTML/JS is served unchanged from the preserved python/ tree.
#[cfg(test)]
mod memory_tests;
mod remote_hub;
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
}
#[derive(Clone)]
struct Config {
    model: String,
    llama_url: String,
    llama_mode: BackendMode,
    max_output_tokens: u32,
    ui_dir: PathBuf,
    workspace_root: Option<PathBuf>,
    enable_terminal: bool,
    memory_db: Option<PathBuf>,
    segment_db: Option<PathBuf>,
    memory_write: bool,
    memory_auto_recall: bool,
    aside: Option<AsideConfig>,
}
struct PreAuth {
    until: Instant,
    failures: u8,
}
struct Job {
    owner: String,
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
            Event::Round { number, .. } => {
                if number > self.round.unwrap_or(0) {
                    self.round = Some(number);
                    self.thinking = None;
                    self.stream_progress = None;
                }
            }
            Event::Tool { name, ok, result } => self.tools.push(json!({
                "name":name,"arguments":{},"ok":ok,
                "error_type":if ok {Value::Null}else{json!("ToolError")},
                "result":result.to_string(),
            })),
            _ => {}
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
    jobs: HashMap<String, Job>,
    history: HashMap<(String, String), Vec<Value>>,
}
#[derive(Clone)]
struct App {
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
        if config.max_output_tokens == 0 {
            return Err("MAI_RUST_MAX_OUTPUT_TOKENS must be positive".into());
        }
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
            return Err("invalid or colliding OWNER_USERS user_id/db_id".into());
        }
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
        // OWNER_USERS is currently the only authenticated user class. Owner
        // terminal defaults to enabled, with the process cwd as workspace root
        // unless MAI_RUST_WORKSPACE_ROOT provides an explicit alternative.
        let root = match (config.workspace_root.clone(), config.enable_terminal) {
            (Some(path), _) => Some(path),
            (None, true) => {
                Some(std::env::current_dir().map_err(|e| format!("owner terminal cwd: {e}"))?)
            }
            (None, false) => None,
        };
        let workspace = root.as_ref().map(Workspace::new).transpose()?;
        let mut policy = Policy::new(config.llama_url.clone());
        policy.mode = config.llama_mode;
        let supervisor = Arc::new(ModelSupervisor::new(policy, Arc::new(PhysicalRam))?);
        Ok(Self {
            supervisor,
            remote: RemoteHub::new(),
            workspace,
            selected_model: Arc::new(Mutex::new(config.model.clone())),
            memory_gates,
            config: Arc::new(config),
            users: Arc::new(users),
            data: Arc::new(Mutex::new(Data {
                preauth: HashMap::new(),
                sessions: HashMap::new(),
                jobs: HashMap::new(),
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
    async fn auth(&self, headers: &HeaderMap) -> Result<String, Reply> {
        let header = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let token = header
            .strip_prefix("Bearer ")
            .filter(|token| !token.is_empty())
            .ok_or_else(|| failure(StatusCode::UNAUTHORIZED, "authentication required"))?;
        let data = self.data.lock().await;
        data.sessions
            .get(token)
            .cloned()
            .ok_or_else(|| failure(StatusCode::UNAUTHORIZED, "invalid authorization token"))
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
async fn health() -> Reply {
    success(json!({"status":"ok","mode":"rust-preview"}))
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
) -> Reply {
    let preauth = headers
        .get("x-mai-preauth-session")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let mut data = app.data.lock().await;
    let Some(pre) = data.preauth.get_mut(preauth) else {
        return failure(
            StatusCode::BAD_REQUEST,
            "pre-login browser session required",
        );
    };
    if Instant::now() >= pre.until {
        data.preauth.remove(preauth);
        return failure(StatusCode::BAD_REQUEST, "pre-login browser session expired");
    }
    if pre.failures >= 5 {
        return failure(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many failed login attempts",
        );
    }
    let principal = app
        .users
        .iter()
        .find(|u| u.user_id == input.user_id && u.user_pw == input.user_pw);
    let Some(principal) = principal else {
        pre.failures += 1;
        return failure(StatusCode::FORBIDDEN, "invalid credentials");
    };
    // Single current login per user, matching legacy re-login behavior.
    data.preauth.remove(preauth);
    data.sessions.retain(|_, id| id != &principal.user_id);
    let token = new_token();
    data.sessions
        .insert(token.clone(), principal.user_id.clone());
    success(
        json!({"token":token,"user_id":principal.user_id,"db_id":principal.db_id,"role":"owner"}),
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
    success(json!({"user_id":p.user_id,"db_id":p.db_id,"role":"owner"}))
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
    let owner = match app.auth(&headers).await {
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
    let owner = match app.auth(&headers).await {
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

async fn models(State(app): State<App>, headers: HeaderMap) -> Reply {
    if let Err(e) = app.auth(&headers).await {
        return e;
    }
    let entries = match app.supervisor.catalog().await {
        Ok(entries) => entries,
        Err(_) => {
            return failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "llama.cpp model catalog unavailable",
            )
        }
    };
    let current = app.selected_model.lock().await.clone();
    let mut labels = serde_json::Map::new();
    let mut models = Vec::new();
    for entry in entries {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        models.push(id.to_owned());
        let label = entry
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| entry.get("path").and_then(Value::as_str))
            .unwrap_or(id);
        labels.insert(id.to_owned(), json!(label));
    }
    success(json!({
        "models":models,"current":current,"locked":false,
        "labels":labels,"backend":"llamacpp"
    }))
}
async fn model_select(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Value>,
) -> Reply {
    if let Err(e) = app.auth(&headers).await {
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
    let selected = app.selected_model.lock().await.clone();
    if input.model.as_ref().is_some_and(|m| m != &selected) {
        return failure(
            StatusCode::CONFLICT,
            "requested model differs from selected model",
        );
    }
    if !input.attachments.is_empty() {
        return failure(
            StatusCode::NOT_IMPLEMENTED,
            "attachments are not migrated yet",
        );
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
    let previous = {
        let mut data = app.data.lock().await;
        for job in data
            .jobs
            .values_mut()
            .filter(|j| j.owner == user && (j.status == "pending" || j.status == "running"))
        {
            job.cancel.cancel();
        }
        let previous = data
            .history
            .get(&(user.clone(), input.session_id.clone()))
            .map(|stored| {
                stored[stored.len().saturating_sub(16)..]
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
        data.history
            .entry((user.clone(), input.session_id.clone()))
            .or_default()
            .push(json!({"role":"user","content":input.message,"created_at":now()}));
        data.jobs.insert(
            job_id.clone(),
            Job {
                owner: user.clone(),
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
    remote_session_id: Option<String>,
    cancel: CancellationToken,
}
async fn run_job(request: RunJob) {
    let RunJob {
        app,
        id,
        user,
        session,
        message,
        selected,
        previous,
        remote_session_id,
        cancel,
    } = request;
    let memory_user = match app.memory_user(&user) {
        Ok(owner) => owner,
        Err(error) => {
            if let Some(job) = app.data.lock().await.jobs.get_mut(&id) {
                job.status = "failed".into();
                job.error = Some(error);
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
                if let Some(job)=app.data.lock().await.jobs.get_mut(&id) { job.status="cancelled".into();job.updated=now(); }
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
    let run_files = match app
        .workspace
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
    let terminal_sessions = if app.config.enable_terminal {
        match (&run_files, &app.workspace) {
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
            let mut model = LlamaCpp::new(config)?.with_streaming(progress_tx)?;
            let mut tools = Registry::new();
            register_basics(&mut tools)?;
            if let Some(browser) = &aside_browser {
                register_aside_browser(&mut tools, browser.clone(), cancel.clone())?;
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
            if let (Some(workspace), Some(scope)) = (&app.workspace, &tools_scope) {
                let limited = workspace.scoped_to_run(&scope.scratch_path()?)?;
                register_workspace_reads(&mut tools, &limited)?;
            }
            if let Some(scope) = &tools_scope {
                register_run_file_tools(&mut tools, scope)?;
                if let Some(manager) = &active_sessions {
                    register_terminal_sessions(&mut tools, manager.clone(), cancel.clone())?;
                }
            }
            register_switch(&mut tools, route.clone())?;
            for name in [
                "file_list",
                "file_search",
                "document_read",
                "code_read",
                "code_search",
                "code_edit",
                "file_write",
                "file_delete",
                "file_move",
                "file_copy",
                "terminal_run",
            ] {
                if let Some(tool) = tools.take(name) {
                    tools.register(route_tool(tool, route.clone()))?;
                }
            }
            let mut engine = Engine::new(model, tools, Duration::from_secs(500))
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
        job.status = "completed".into();
        job.response = Some(json!({
            "answer":result.answer,"model":selected,"model_rounds":result.rounds,
            "tools":job.tools,"verification_rejections":[]
        }));
        data.history
            .entry((user, session))
            .or_default()
            .push(json!({"role":"assistant","content":result.answer,"created_at":now()}));
    } else {
        job.status = "failed".into();
        job.error = Some(
            outcome
                .err()
                .unwrap_or_else(|| "runtime finished without result".into()),
        );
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
    match data.jobs.get(&id).filter(|j| j.owner == user) {
        Some(job) => success(job.snapshot(&id)),
        None => failure(StatusCode::NOT_FOUND, "chat job not found"),
    }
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
    data.history.remove(&(user, id.clone()));
    success(json!({"session_id":id,"cleared":true}))
}

fn router(app: App) -> Router {
    Router::new()
        .route("/", get(home))
        .route("/health", get(health))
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
        .nest_service("/static", ServeDir::new(app.config.ui_dir.clone()))
        .with_state(app)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Explicitly limited to loopback while auth/persistence/worker parity remains incomplete.
    let users: Vec<User> = serde_json::from_str(
        &env::var("OWNER_USERS").map_err(|_| "OWNER_USERS environment variable required")?,
    )?;
    if users.is_empty()
        || users
            .iter()
            .any(|u| u.user_id.is_empty() || u.user_pw.is_empty() || u.db_id.is_empty())
    {
        return Err("OWNER_USERS must contain valid nonempty user records".into());
    }
    let model = env::var("MAI_RUST_MODEL").map_err(|_| "MAI_RUST_MODEL required")?;
    let port: u16 = env::var("MAI_RUST_PORT")
        .unwrap_or_else(|_| "8100".into())
        .parse()?;
    let ui = env::var("MAI_RUST_UI_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../python/mai/app/static")
        });
    let config = Config {
        model,
        llama_url: env::var("LLAMACPP_HOST").unwrap_or_else(|_| "http://127.0.0.1:8080".into()),
        llama_mode: BackendMode::from_setting(env::var("MAI_RUST_LLAMA_MODE").ok().as_deref())?,
        max_output_tokens: env::var("MAI_RUST_MAX_OUTPUT_TOKENS")
            .unwrap_or_else(|_| "32768".into())
            .parse()?,
        ui_dir: ui,
        workspace_root: env::var_os("MAI_RUST_WORKSPACE_ROOT").map(PathBuf::from),
        memory_db: env::var_os("MAI_RUST_MEMORY_DB_PATH").map(PathBuf::from),
        segment_db: env::var_os("MAI_RUST_SEGMENT_DB_PATH").map(PathBuf::from),
        memory_write: memory_write_enabled(env::var("MAI_RUST_MEMORY_WRITE").ok().as_deref())?,
        memory_auto_recall: memory_auto_recall_enabled(
            env::var("MAI_RUST_MEMORY_AUTO_RECALL").ok().as_deref(),
        )?,
        aside: AsideConfig::from_settings(
            env::var("MAI_RUST_ENABLE_ASIDE").ok().as_deref(),
            env::var_os("MAI_RUST_ASIDE_COMMAND").map(PathBuf::from),
        )?,
        // All accounts accepted by this preview are OWNER_USERS owners.
        // Default on; 0/false/off explicitly disables terminal execution.
        enable_terminal: owner_terminal_enabled(
            env::var("MAI_RUST_ENABLE_TERMINAL").ok().as_deref(),
        ),
    };
    let state = App::new(config, users).map_err(std::io::Error::other)?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    eprintln!("MAI Rust preview listening only on http://127.0.0.1:{port} (not production-ready)");
    axum::serve(listener, router(state)).await?;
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
                    model: "test".into(),
                    llama_url: "http://127.0.0.1:0".into(),
                    llama_mode: BackendMode::Router,
                    max_output_tokens: 32768,
                    ui_dir: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .join("../../../python/mai/app/static"),
                    workspace_root: None,
                    enable_terminal: false,
                    memory_db: None,
                    segment_db: None,
                    memory_write: false,
                    memory_auto_recall: false,
                    aside: None,
                },
                vec![User {
                    user_id: "owner".into(),
                    user_pw: "secret".into(),
                    db_id: "unit".into(),
                }],
            )
            .expect("valid test supervisor"),
        )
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
    fn owner_terminal_defaults_to_process_workspace() {
        let config = Config {
            model: "test".into(),
            llama_url: "http://127.0.0.1:0".into(),
            llama_mode: BackendMode::Router,
            max_output_tokens: 32768,
            ui_dir: PathBuf::from("."),
            workspace_root: None,
            enable_terminal: true,
            memory_db: None,
            segment_db: None,
            memory_write: false,
            memory_auto_recall: false,
            aside: None,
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
    async fn health_is_loopback_preview() {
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
