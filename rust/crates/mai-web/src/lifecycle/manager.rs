//! Independent native supervisor. A restart has prepare -> durable answer/cleanup
//! handoff -> owned child exit -> optional pinned update/build -> observed health.
use super::{protocol::*, update};
use crate::configuration::RawSettings;
use axum::{
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use fs2::FileExt;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    process::{Child, Command},
    sync::{mpsc, Mutex},
};
use tokio_util::sync::CancellationToken;
type Reply = (StatusCode, Json<Value>);
fn ok(value: Value) -> Reply {
    (StatusCode::OK, Json(value))
}
fn error(code: StatusCode, detail: &str) -> Reply {
    (code, Json(json!({"detail":detail})))
}
struct Pending {
    request: Prepare,
    receipt: Receipt,
    plan: Option<update::Plan>,
    created: Instant,
    armed: bool,
}
struct Data {
    instance: String,
    pid: Option<u32>,
    ready: Option<Ready>,
    pending: Option<Pending>,
    cancelled: VecDeque<String>,
    phase: String,
    last: Option<Value>,
}
enum Action {
    Restart { request_id: String },
    Stop,
}
pub struct Hub {
    root: PathBuf,
    connection: Connection,
    data: Mutex<Data>,
    operation: Mutex<()>,
    actions: mpsc::UnboundedSender<Action>,
    shutdown: CancellationToken,
}
impl Hub {
    fn authorized(&self, h: &HeaderMap) -> bool {
        self.connection
            .authorized(h.get("authorization").and_then(|v| v.to_str().ok()))
    }
    async fn snapshot(&self) -> Value {
        let d = self.data.lock().await;
        json!({"manager_id":self.connection.manager_id,"phase":d.phase,"instance":d.instance,"pid":d.pid,"last_restart":d.last,"pending":d.pending.as_ref().map(|p|json!({"request_id":p.receipt.request_id,"run_id":p.request.run_id,"update":p.request.update,"armed":p.armed}))})
    }
}
async fn prepare(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Json(request): Json<Prepare>,
) -> Reply {
    if !hub.authorized(&headers) {
        return error(
            StatusCode::UNAUTHORIZED,
            "invalid native manager credentials",
        );
    }
    if uuid::Uuid::parse_str(&request.run_id).is_err() {
        return error(StatusCode::BAD_REQUEST, "invalid lifecycle run id");
    }
    let _operation = hub.operation.lock().await;
    {
        let mut d = hub.data.lock().await;
        if d.pending
            .as_ref()
            .is_some_and(|p| !p.armed && p.created.elapsed() > Duration::from_secs(1800))
        {
            d.pending = None;
        }
        if d.cancelled.contains(&request.run_id) {
            return error(
                StatusCode::CONFLICT,
                "run already finished; restart was not scheduled",
            );
        }
        if let Some(p) = &d.pending {
            if p.request.run_id == request.run_id && p.request.update == request.update {
                return ok(json!(p.receipt));
            }
            return error(StatusCode::CONFLICT, "another restart is pending");
        }
        if d.phase != "running" {
            return error(
                StatusCode::CONFLICT,
                "native server is not ready for restart",
            );
        }
    }
    let plan = if request.update {
        match update::preflight(&hub.root).await {
            Ok(p) => Some(p),
            Err(e) => return error(StatusCode::CONFLICT, &e),
        }
    } else {
        None
    };
    let receipt = Receipt {
        status: "accepted".into(),
        request_id: uuid::Uuid::new_v4().to_string(),
        update: request.update,
        result_confirmed: false,
    };
    let mut d = hub.data.lock().await;
    if d.cancelled.contains(&request.run_id) || d.phase != "running" {
        return error(
            StatusCode::CONFLICT,
            "run or native server ended during preflight",
        );
    }
    d.pending = Some(Pending {
        request,
        receipt: receipt.clone(),
        plan,
        created: Instant::now(),
        armed: false,
    });
    ok(json!(receipt))
}
async fn handoff(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Json(request): Json<Handoff>,
) -> Reply {
    if !hub.authorized(&headers) {
        return error(
            StatusCode::UNAUTHORIZED,
            "invalid native manager credentials",
        );
    }
    let mut d = hub.data.lock().await;
    let Some(p) = d.pending.as_mut() else {
        return error(StatusCode::CONFLICT, "restart is not pending");
    };
    if p.request.run_id != request.run_id || p.receipt.request_id != request.request_id {
        return error(StatusCode::CONFLICT, "restart handoff identity mismatch");
    }
    if !request.completed {
        if p.armed {
            return error(StatusCode::CONFLICT, "restart handoff already committed");
        }
        d.pending = None;
        d.cancelled.push_back(request.run_id);
        while d.cancelled.len() > 128 {
            d.cancelled.pop_front();
        }
        return ok(json!({"cancelled":true}));
    }
    if !p.armed {
        p.armed = true;
        if hub
            .actions
            .send(Action::Restart {
                request_id: request.request_id,
            })
            .is_err()
        {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "native manager is shutting down",
            );
        }
    }
    ok(json!({"handed_off":true,"result_confirmed":false}))
}
async fn cancel_run(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Reply {
    if !hub.authorized(&headers) {
        return error(
            StatusCode::UNAUTHORIZED,
            "invalid native manager credentials",
        );
    }
    let Some(run) = request["run_id"]
        .as_str()
        .filter(|r| uuid::Uuid::parse_str(r).is_ok())
    else {
        return error(StatusCode::BAD_REQUEST, "invalid lifecycle run id");
    };
    let mut d = hub.data.lock().await;
    if d.pending
        .as_ref()
        .is_some_and(|p| p.request.run_id == run && p.armed)
    {
        return error(StatusCode::CONFLICT, "restart handoff already committed");
    }
    if d.pending.as_ref().is_some_and(|p| p.request.run_id == run) {
        d.pending = None;
    }
    if !d.cancelled.iter().any(|r| r == run) {
        d.cancelled.push_back(run.into());
        while d.cancelled.len() > 128 {
            d.cancelled.pop_front();
        }
    }
    ok(json!({"cancelled":true}))
}
async fn ready(State(hub): State<Arc<Hub>>, headers: HeaderMap, Json(ready): Json<Ready>) -> Reply {
    if !hub.authorized(&headers) {
        return error(
            StatusCode::UNAUTHORIZED,
            "invalid native manager credentials",
        );
    }
    let mut d = hub.data.lock().await;
    if ready.instance != d.instance
        || Some(ready.pid) != d.pid
        || ready.port == 0
        || d.phase != "starting"
    {
        return error(StatusCode::CONFLICT, "unexpected native server identity");
    }
    d.ready = Some(ready);
    ok(json!({"registered":true}))
}
async fn status(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Reply {
    if !hub.authorized(&headers) {
        return error(
            StatusCode::UNAUTHORIZED,
            "invalid native manager credentials",
        );
    }
    ok(hub.snapshot().await)
}
async fn stop(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Reply {
    if !hub.authorized(&headers) {
        return error(
            StatusCode::UNAUTHORIZED,
            "invalid native manager credentials",
        );
    }
    hub.shutdown.cancel();
    match hub.actions.send(Action::Stop) {
        Ok(()) => ok(json!({"accepted":true})),
        Err(_) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "native manager is unavailable",
        ),
    }
}
pub fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .route("/restart", post(prepare))
        .route("/handoff", post(handoff))
        .route("/cancel-run", post(cancel_run))
        .route("/ready", post(ready))
        .route("/status", post(status))
        .route("/stop", post(stop))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(hub)
}
fn private_json(path: &Path, value: &impl serde::Serialize) -> Result<(), String> {
    let mut f = tempfile::NamedTempFile::new_in(path.parent().ok_or("missing state directory")?)
        .map_err(|e| e.to_string())?;
    use std::io::Write;
    f.write_all(&serde_json::to_vec(value).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    f.as_file().sync_all().map_err(|e| e.to_string())?;
    f.persist(path).map_err(|e| e.to_string())?;
    Ok(())
}
fn log(path: &Path, value: Value) -> Result<(), String> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    writeln!(
        f,
        "{}",
        json!({"time":chrono::Utc::now().to_rfc3339(),"event":value})
    )
    .map_err(|e| e.to_string())?;
    f.sync_data().map_err(|e| e.to_string())
}
async fn health(http: &reqwest::Client, ready: &Ready, instance: &str) -> bool {
    match http
        .get(format!("http://127.0.0.1:{}/health", ready.port))
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => response
            .json::<Value>()
            .await
            .is_ok_and(|v| v["status"] == "ok" && v["instance_id"] == instance),
        _ => false,
    }
}
async fn start_child(
    hub: &Arc<Hub>,
    stage: &Stage,
    external: bool,
    shutdown: &CancellationToken,
    http: &reqwest::Client,
) -> Result<Child, String> {
    let instance = uuid::Uuid::new_v4().to_string();
    let mut connection = hub.connection.clone();
    connection.instance = instance.clone();
    let mut c = Command::new(
        stage
            .source_bin
            .join(format!("mai-web{}", std::env::consts::EXE_SUFFIX)),
    );
    c.arg("--root")
        .arg(&hub.root)
        .env(
            "MAI_NATIVE_MANAGER_CONNECTION",
            serde_json::to_string(&connection).map_err(|e| e.to_string())?,
        )
        .kill_on_drop(true);
    if !external {
        c.arg("--manage-llama");
    }
    crate::owned_processes::parent_death(&mut c)?;
    let mut d = hub.data.lock().await;
    d.instance = instance.clone();
    d.ready = None;
    d.phase = "starting".into();
    let mut child = c
        .spawn()
        .map_err(|e| format!("cannot start native web server: {e}"))?;
    d.pid = child.id();
    drop(d);
    let result = tokio::time::timeout(Duration::from_secs(180), async {
        loop {
            if shutdown.is_cancelled() {
                return Err("native startup cancelled".into());
            }
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                return Err(format!(
                    "native web server exited during startup ({status})"
                ));
            }
            let ready = hub.data.lock().await.ready.clone();
            if let Some(ready) = ready {
                if health(http, &ready, &instance).await {
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| Err("native web server readiness timed out".into()));
    if let Err(e) = result {
        let _ = child.kill().await;
        return Err(e);
    }
    hub.data.lock().await.phase = "running".into();
    Ok(child)
}
async fn stop_child(
    hub: &Arc<Hub>,
    child: &mut Child,
    http: &reqwest::Client,
) -> Result<(), String> {
    let ready = hub.data.lock().await.ready.clone();
    if let Some(ready) = ready {
        let instance = hub.data.lock().await.instance.clone();
        let response = http
            .post(format!("http://127.0.0.1:{}/internal/shutdown", ready.port))
            .bearer_auth(&hub.connection.secret)
            .header("x-mai-instance", instance)
            .send()
            .await;
        if !response.is_ok_and(|r| r.status().is_success()) {
            return Err("native shutdown request was not acknowledged".into());
        }
    } else {
        crate::owned_processes::terminate_child(child)?;
    }
    match tokio::time::timeout(Duration::from_secs(60), child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!("native server exited during shutdown ({status})")),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => {
            let _ = child.kill().await;
            Err("native shutdown timed out; restart aborted".into())
        }
    }
}
pub trait Rebuilder: Send + Sync {
    fn rebuild<'a>(
        &'a self,
        root: &'a Path,
        stage: &'a Stage,
    ) -> mai_runtime::BoxFuture<'a, Result<(), String>>;
}
pub struct CargoRebuilder;
impl Rebuilder for CargoRebuilder {
    fn rebuild<'a>(
        &'a self,
        root: &'a Path,
        stage: &'a Stage,
    ) -> mai_runtime::BoxFuture<'a, Result<(), String>> {
        Box::pin(update::build(root, stage))
    }
}
pub async fn supervise(
    root: &Path,
    stage: Stage,
    external: bool,
    shutdown: CancellationToken,
    resume: bool,
) -> Result<bool, String> {
    supervise_with_builder(
        root,
        stage,
        external,
        shutdown,
        resume,
        Arc::new(CargoRebuilder),
    )
    .await
}
pub async fn supervise_with_builder(
    root: &Path,
    stage: Stage,
    external: bool,
    shutdown: CancellationToken,
    resume: bool,
    builder: Arc<dyn Rebuilder>,
) -> Result<bool, String> {
    let settings = RawSettings::load(root, std::env::vars())?;
    let data_dir = settings.root.join("MAI_MEMORY");
    std::fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
    let lease = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data_dir.join("rust-manager.lock"))
        .map_err(|e| e.to_string())?;
    lease
        .try_lock_exclusive()
        .map_err(|_| "another native manager owns this data directory")?;
    crate::owned_processes::install()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let manager_id = uuid::Uuid::new_v4().to_string();
    let connection = Connection {
        version: 1,
        manager_id: manager_id.clone(),
        url: format!(
            "http://{}/native/{manager_id}/",
            listener.local_addr().map_err(|e| e.to_string())?
        ),
        secret: format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        ),
        instance: uuid::Uuid::new_v4().to_string(),
    };
    let (actions, mut rx) = mpsc::unbounded_channel();
    let hub = Arc::new(Hub {
        root: settings.root,
        connection: connection.clone(),
        data: Mutex::new(Data {
            instance: connection.instance.clone(),
            pid: None,
            ready: None,
            pending: None,
            cancelled: VecDeque::new(),
            phase: "starting".into(),
            last: None,
        }),
        operation: Mutex::new(()),
        actions,
        shutdown: shutdown.clone(),
    });
    let controller = data_dir.join("rust-manager.json");
    private_json(&controller, &connection)?;
    let command_file = data_dir.join("rust-manager.command");
    let executable = dunce::canonicalize(std::env::current_exe().map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let command = executable
        .to_str()
        .ok_or("manager executable path is not Unicode")?
        .replace('\\', "/");
    if command.contains(['\n', '\r']) {
        return Err("manager executable path cannot contain line breaks".into());
    }
    let mut file = tempfile::NamedTempFile::new_in(&data_dir).map_err(|e| e.to_string())?;
    use std::io::Write;
    file.write_all(command.as_bytes())
        .map_err(|e| e.to_string())?;
    file.persist(&command_file).map_err(|e| e.to_string())?;
    let server_stop = CancellationToken::new();
    let stop = server_stop.clone();
    let server_hub = hub.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().nest(
                &format!("/native/{}", server_hub.connection.manager_id),
                router(server_hub),
            ),
        )
        .with_graceful_shutdown(stop.cancelled_owned())
        .await
    });
    // Retain the hub outside the server task without sharing a child-process handle.
    let result = run_loop(
        &hub,
        &stage,
        external,
        &shutdown,
        &mut rx,
        resume,
        builder.as_ref(),
    )
    .await;
    if let Err(error) = &result {
        let _ = log(
            &data_dir.join("restart.log"),
            json!({"status":"failed","error":error}),
        );
    }
    server_stop.cancel();
    let _ = server.await;
    if std::fs::read(&controller)
        .ok()
        .and_then(|b| serde_json::from_slice::<Connection>(&b).ok())
        .is_some_and(|c| c.secret == connection.secret)
    {
        let _ = std::fs::remove_file(controller);
        let _ = std::fs::remove_file(command_file);
    }
    let _ = fs2::FileExt::unlock(&lease);
    result
}
fn record_path(data: &Path, id: &str) -> Result<PathBuf, String> {
    uuid::Uuid::parse_str(id).map_err(|_| "invalid restart record id")?;
    Ok(data.join("restarts").join(format!("{id}.json")))
}
fn record(data: &Path, id: &str, value: Value) -> Result<(), String> {
    let path = record_path(data, id)?;
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    private_json(&path, &value)?;
    log(&data.join("restart.log"), value)
}
pub fn read_record(root: &Path, id: &str) -> Result<Value, String> {
    let path = record_path(&root.join("MAI_MEMORY"), id)?;
    let bytes = std::fs::read(path).map_err(|_| "restart record unavailable")?;
    serde_json::from_slice(&bytes).map_err(|_| "invalid restart record".into())
}
async fn run_loop(
    hub: &Arc<Hub>,
    stage: &Stage,
    external: bool,
    shutdown: &CancellationToken,
    rx: &mut mpsc::UnboundedReceiver<Action>,
    resume: bool,
    builder: &dyn Rebuilder,
) -> Result<bool, String> {
    let storage = hub.root.join("MAI_MEMORY");
    let data_dir = storage.as_path();
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let resume_file = data_dir.join("rust-restart.pending");
    let resume_id = if resume {
        let value: Value = serde_json::from_slice(
            &std::fs::read(&resume_file).map_err(|_| "restart resume receipt missing")?,
        )
        .map_err(|_| "invalid restart resume receipt")?;
        let id = value["request_id"]
            .as_str()
            .ok_or("restart resume id missing")?
            .to_string();
        let old = read_record(&hub.root, &id)?;
        if old["status"] != "awaiting_launch" || old["root"] != hub.root.to_string_lossy().as_ref()
        {
            return Err("restart receipt is not ready for launch".into());
        }
        Some(id)
    } else {
        None
    };
    let mut child = match start_child(hub, stage, external, shutdown, &http).await {
        Ok(c) => c,
        Err(e) => {
            if let Some(id) = &resume_id {
                record(
                    data_dir,
                    id,
                    json!({"request_id":id,"status":"failed","error":e,"result_confirmed":false}),
                )?;
                let _ = std::fs::remove_file(&resume_file);
            }
            return Err(e);
        }
    };
    if let Some(id) = resume_id {
        record(
            data_dir,
            &id,
            json!({"request_id":id,"status":"completed","result_confirmed":true,"instance":hub.data.lock().await.instance}),
        )?;
        hub.data.lock().await.last = Some(read_record(&hub.root, &id)?);
        std::fs::remove_file(&resume_file).map_err(|e| e.to_string())?;
    }
    eprintln!("MAI native manager observed a healthy server");
    loop {
        let action = tokio::select! {
        _ = shutdown.cancelled()=>Action::Stop,
        action=rx.recv()=>action.unwrap_or(Action::Stop),
        status=child.wait()=>{let status=status.map_err(|e|e.to_string())?;if shutdown.is_cancelled(){return Ok(false);}return Err(format!("native server exited unexpectedly ({status}); no operations were replayed"));}
        };
        match action {
            Action::Stop => {
                hub.data.lock().await.phase = "stopping".into();
                stop_child(hub, &mut child, &http).await?;
                return Ok(false);
            }
            Action::Restart { request_id } => {
                let pending = {
                    let mut d = hub.data.lock().await;
                    let Some(p) = d.pending.take() else {
                        continue;
                    };
                    if !p.armed || p.receipt.request_id != request_id {
                        d.pending = Some(p);
                        continue;
                    }
                    d.phase = "restarting".into();
                    p
                };
                let info = |status: &str| json!({"request_id":request_id,"root":hub.root,"status":status,"update":pending.request.update,"result_confirmed":false});
                record(data_dir, &request_id, info("stopping"))?;
                let result=async{
stop_child(hub,&mut child,&http).await?;
if shutdown.is_cancelled(){return Err("restart cancelled during shutdown".into());}
if let Some(plan)=&pending.plan{record(data_dir,&request_id,info("updating"))?;update::apply(&hub.root,plan).await?;}
record(data_dir,&request_id,info("building"))?;
tokio::select!{_=shutdown.cancelled()=>return Err("restart cancelled during rebuild".into()),result=builder.rebuild(&hub.root,stage)=>result?,}
record(data_dir,&request_id,info("awaiting_launch"))?;
private_json(&resume_file,&json!({"request_id":request_id}))?;Ok::<_,String>(())
}.await;
                if let Err(e) = result {
                    record(
                        data_dir,
                        &request_id,
                        json!({"request_id":request_id,"status":"failed","error":e,"result_confirmed":false}),
                    )?;
                    return Err(e);
                }
                // Exit 75 asks the shell/PowerShell launcher to stage the newly built manager.
                // The active image is a temporary copy, so Windows can rebuild all root bins.
                return Ok(true);
            }
        }
    }
}
pub fn load_connection(root: &Path) -> Result<Connection, String> {
    let bytes = std::fs::read(root.join("MAI_MEMORY/rust-manager.json"))
        .map_err(|_| "native manager is not running; start MAI with the root launcher")?;
    let connection: Connection = serde_json::from_slice(&bytes)
        .map_err(|_| "invalid native manager state (credentials omitted)")?;
    connection.validate()?;
    Ok(connection)
}
pub async fn stage(root: &Path, directory: &Path) -> Result<(), String> {
    if std::fs::read_dir(directory)
        .map_err(|e| e.to_string())?
        .next()
        .is_some()
    {
        return Err("manager staging directory must be empty".into());
    }
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let source_bin = executable
        .parent()
        .ok_or("manager binary directory missing")?
        .to_path_buf();
    let output = Command::new("cargo")
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(root.join("rust/Cargo.toml"))
        .output()
        .await
        .map_err(|_| "cargo metadata unavailable")?;
    if !output.status.success() {
        return Err("cargo metadata failed".into());
    }
    let metadata: Value =
        serde_json::from_slice(&output.stdout).map_err(|_| "invalid cargo metadata")?;
    let target_dir = PathBuf::from(
        metadata["target_directory"]
            .as_str()
            .ok_or("cargo target directory missing")?,
    );
    let source_bin = dunce::canonicalize(source_bin).map_err(|e| e.to_string())?;
    let target_dir = dunce::canonicalize(target_dir).map_err(|e| e.to_string())?;
    let relative = source_bin
        .strip_prefix(&target_dir)
        .map_err(|_| "manager binary is outside cargo target directory")?;
    let parts = relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let (target, profile) = match parts.as_slice() {
        [profile] => (None, profile),
        [target, profile] => (Some(target.clone()), profile),
        _ => return Err("unsupported cargo binary layout".into()),
    };
    if !matches!(profile.as_str(), "release" | "debug") {
        return Err("unsupported manager build profile".into());
    }
    let stage = Stage {
        version: 1,
        source_bin,
        target_dir,
        target,
        release: profile == "release",
    };
    std::fs::copy(
        &executable,
        directory.join(
            executable
                .file_name()
                .ok_or("manager binary filename missing")?,
        ),
    )
    .map_err(|e| e.to_string())?;
    private_json(&directory.join("stage.json"), &stage)
}
pub fn load_stage() -> Result<Stage, String> {
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let bytes = std::fs::read(
        executable
            .parent()
            .ok_or("manager directory missing")?
            .join("stage.json"),
    )
    .map_err(|_| "run the root launcher to stage the native manager")?;
    let stage: Stage =
        serde_json::from_slice(&bytes).map_err(|_| "invalid staged manager layout")?;
    if stage.version != 1 || !stage.source_bin.is_absolute() || !stage.target_dir.is_absolute() {
        return Err("unsupported staged manager layout".into());
    }
    Ok(stage)
}
