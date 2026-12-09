use super::*;
use futures_util::stream;
use mai_runtime::supervisor::RamProbe;
use rusqlite::Connection;
use std::convert::Infallible;
use tokio::sync::{Notify, Semaphore};

struct FixedRam;
impl RamProbe for FixedRam {
    fn available_bytes(&self) -> Option<u64> {
        Some(16 * 1024 * 1024 * 1024)
    }
}
struct FakeModel {
    entered: Notify,
    release: Semaphore,
    calls: Mutex<Vec<Value>>,
    fact_response: String,
    script: Mutex<std::collections::VecDeque<Value>>,
    stream: Mutex<Option<ControlledStream>>,
}
struct ControlledStream {
    prefix: String,
    tail: String,
    release: Arc<Semaphore>,
}
async fn models() -> Json<Value> {
    Json(json!({"data":[{"id":"test","status":{"value":"loaded"}}]}))
}
async fn chat(
    State(state): State<Arc<FakeModel>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    state.calls.lock().await.push(body.clone());
    if body.get("response_format").is_none() {
        let control = state.stream.lock().await.take();
        if let Some(control) = control {
            let pieces = stream::unfold((0, control), |(stage, control)| async move {
                let text = match stage {
                    0 => control.prefix.clone(),
                    1 => {
                        control.release.acquire().await.unwrap().forget();
                        control.tail.clone()
                    }
                    _ => return None,
                };
                Some((Ok::<_, Infallible>(text), (stage + 1, control)))
            });
            return (
                [("content-type", "text/event-stream")],
                axum::body::Body::from_stream(pieces),
            )
                .into_response();
        }
    }
    let content = if body.get("response_format").is_some() {
        state.entered.notify_one();
        state.release.acquire().await.unwrap().forget();
        state.fact_response.clone()
    } else {
        if let Some(response) = state.script.lock().await.pop_front() {
            return Json(response).into_response();
        }
        "answer ready".into()
    };
    Json(
        json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":content}}]}),
    ).into_response()
}
fn config() -> Config {
    Config {
        manager: None,
        model: "test".into(),
        model_labels: HashMap::new(),
        llama_url: "http://127.0.0.1:0".into(),
        llama_mode: BackendMode::Router,
        max_output_tokens: 32768,
        ui_dir: PathBuf::from("."),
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
    }
}
fn owner() -> User {
    User {
        user_id: "login-owner".into(),
        user_pw: "secret".into(),
        db_id: "stable-owner".into(),
        trial: false,
    }
}

async fn fixture(
    write: bool,
    fact_response: &str,
) -> (
    tempfile::TempDir,
    App,
    Arc<FakeModel>,
    tokio::task::JoinHandle<()>,
) {
    fixture_with_recall(write, false, fact_response).await
}
async fn fixture_with_recall(
    write: bool,
    automatic: bool,
    fact_response: &str,
) -> (
    tempfile::TempDir,
    App,
    Arc<FakeModel>,
    tokio::task::JoinHandle<()>,
) {
    let dir = tempfile::tempdir().unwrap();
    let memory = dir.path().join("memory.sqlite3");
    let db = Connection::open(&memory).unwrap();
    let source = include_str!("../../../../python/mai/memory/graph/schema.py");
    db.execute_batch(
        source
            .split_once("SCHEMA_SQL = \"\"\"")
            .unwrap()
            .1
            .split_once("\"\"\"")
            .unwrap()
            .0,
    )
    .unwrap();
    db.execute_batch("CREATE TABLE memory_concept_exact(node_id INTEGER PRIMARY KEY,canonical_text TEXT NOT NULL UNIQUE);
        CREATE VIRTUAL TABLE memory_concept_fts USING fts5(canonical_text,tokenize='unicode61');
        INSERT INTO nodes VALUES(1,'anchor:user:stable-owner','anchor','user_anchor::stable-owner','{\"user_id\":\"stable-owner\"}',1,'t','t');
        INSERT INTO user_anchors VALUES ('stable-owner',1);").unwrap();
    let segments = dir.path().join("segments.sqlite3");
    Connection::open(&segments)
        .unwrap()
        .execute_batch(include_str!(
            "../../mai-runtime/tests/fixtures/sentence-breaker-schema.sql"
        ))
        .unwrap();
    let fake = Arc::new(FakeModel {
        entered: Notify::new(),
        release: Semaphore::new(0),
        calls: Mutex::new(vec![]),
        fact_response: fact_response.into(),
        script: Mutex::new(std::collections::VecDeque::new()),
        stream: Mutex::new(None),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new()
        .route("/models", get(models))
        .route("/v1/chat/completions", post(chat))
        .with_state(fake.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let mut cfg = config();
    cfg.llama_url = host.clone();
    cfg.memory_db = Some(memory);
    cfg.segment_db = Some(segments);
    cfg.memory_write = write;
    cfg.memory_auto_recall = automatic;
    let mut app = App::new(cfg, vec![owner()]).unwrap();
    app.supervisor = Arc::new(ModelSupervisor::new(Policy::new(host), Arc::new(FixedRam)).unwrap());
    app.data
        .lock()
        .await
        .sessions
        .insert("auth".into(), "login-owner".into());
    (dir, app, fake, server)
}
async fn submit(app: &App) -> String {
    submit_text(app, "새 계획").await
}
async fn submit_text(app: &App, message: &str) -> String {
    let mut headers = HeaderMap::new();
    headers.insert("authorization", "Bearer auth".parse().unwrap());
    let (status, Json(reply)) = submit_job(
        State(app.clone()),
        headers,
        Json(serde_json::from_value(json!({"message":message,"session_id":"test"})).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    reply["job_id"].as_str().unwrap().into()
}
async fn wait_for(app: &App, id: &str, postprocess: bool) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let data = app.data.lock().await;
            let job = &data.jobs[id];
            let done = if postprocess {
                job.memory_update
                    .as_ref()
                    .is_some_and(|x| x["status"] != "pending")
            } else {
                job.status == "completed"
            };
            if done {
                return job.snapshot(id);
            }
            drop(data);
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("job should finish")
}
#[tokio::test]
async fn answer_is_visible_before_memory_and_next_owner_turn_waits_for_storage() {
    let (_dir, app, fake, server) = fixture(true, r#"{"facts":["사과"]}"#).await;
    let first = submit(&app).await;
    tokio::time::timeout(Duration::from_secs(5), fake.entered.notified())
        .await
        .unwrap();
    let visible = wait_for(&app, &first, false).await;
    assert_eq!(visible["response"]["answer"], "answer ready");
    assert_eq!(visible["memory_update"]["status"], "pending");
    let second = submit(&app).await;
    tokio::task::yield_now().await;
    assert_eq!(app.data.lock().await.jobs[&second].status, "pending");
    assert_eq!(fake.calls.lock().await.len(), 2); // first answer + blocked extraction
    fake.release.add_permits(2);
    let stored = wait_for(&app, &first, true).await;
    assert_eq!(stored["memory_update"]["status"], "stored");
    let stored_second = wait_for(&app, &second, true).await;
    assert_eq!(stored_second["memory_update"]["status"], "stored");
    let calls = fake.calls.lock().await;
    let extractions: Vec<_> = calls
        .iter()
        .filter(|call| call.get("response_format").is_some())
        .collect();
    let payload: Value =
        serde_json::from_str(extractions[1]["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(payload["previous_assistant_message"], "answer ready");
    drop(calls);
    let reader = NativeMemory::new(app.config.memory_db.as_ref().unwrap(), "stable-owner").unwrap();
    assert_eq!(
        reader.search(&json!({"limit":50})).unwrap()["memories"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        NativeMemory::new(app.config.memory_db.as_ref().unwrap(), "login-owner")
            .unwrap()
            .search(&json!({"limit":50}))
            .unwrap()["memories"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(app.data.lock().await.jobs[&first].status, "completed");
    server.abort();
}
#[tokio::test]
async fn invalid_extraction_preserves_answer_and_raw_evidence_with_diagnostic() {
    let (_dir, app, fake, server) = fixture(true, "invalid JSON").await;
    fake.release.add_permits(1);
    let id = submit(&app).await;
    let result = wait_for(&app, &id, true).await;
    assert_eq!(result["status"], "completed");
    assert_eq!(result["response"]["answer"], "answer ready");
    assert_eq!(result["memory_update"]["status"], "stored");
    assert!(result["memory_update"]["extraction_error"].is_string());
    let count: i64 = Connection::open(app.config.memory_db.as_ref().unwrap())
        .unwrap()
        .query_row("SELECT count(*) FROM evidence", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);
    server.abort();
}
#[tokio::test]
async fn read_only_default_never_requests_extraction_or_writes_evidence() {
    let (_dir, app, fake, server) = fixture(false, r#"{"facts":["사과"]}"#).await;
    let id = submit(&app).await;
    let result = wait_for(&app, &id, false).await;
    assert!(result["memory_update"].is_null());
    assert_eq!(fake.calls.lock().await.len(), 1);
    let count: i64 = Connection::open(app.config.memory_db.as_ref().unwrap())
        .unwrap()
        .query_row("SELECT count(*) FROM evidence", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
    server.abort();
}
#[test]
fn stable_owner_mapping_and_write_opt_in_fail_closed() {
    assert!(!memory_auto_recall_enabled(None).unwrap());
    assert!(memory_auto_recall_enabled(Some("TRUE")).unwrap());
    assert!(!memory_auto_recall_enabled(Some("OFF")).unwrap());
    assert!(memory_auto_recall_enabled(Some("typo")).is_err());
    assert!(!memory_write_enabled(None).unwrap());
    assert!(memory_write_enabled(Some("1")).unwrap());
    assert!(memory_write_enabled(Some("typo")).is_err());
    let mut invalid = config();
    invalid.max_output_tokens = 0;
    assert!(App::new(invalid, vec![owner()]).is_err());
    let app = App::new(config(), vec![owner()]).unwrap();
    assert_eq!(app.memory_user("login-owner").unwrap(), "stable-owner");
    assert!(app.memory_user("stable-owner").is_err());
    let mut cfg = config();
    cfg.memory_auto_recall = true;
    assert!(App::new(cfg, vec![owner()]).is_err());
    let mut cfg = config();
    cfg.memory_write = true;
    assert!(App::new(cfg, vec![owner()]).is_err());
    assert!(App::new(config(), vec![owner(), owner()]).is_err());
    let mut colliding = owner();
    colliding.user_id = "stable-owner".into();
    colliding.db_id = "another".into();
    assert!(App::new(config(), vec![owner(), colliding]).is_err());
}

#[tokio::test]
async fn persistence_failure_is_visible_without_losing_the_answer_or_partially_learning() {
    let (_dir, app, fake, server) = fixture(true, r#"{"facts":["사과"]}"#).await;
    Connection::open(app.config.memory_db.as_ref().unwrap())
        .unwrap()
        .execute("INSERT INTO memory_concept_exact VALUES (999,'사')", [])
        .unwrap();
    fake.release.add_permits(1);
    let id = submit(&app).await;
    let result = wait_for(&app, &id, true).await;
    assert_eq!(result["status"], "completed");
    assert_eq!(result["response"]["answer"], "answer ready");
    assert_eq!(result["memory_update"]["status"], "failed");
    assert!(result["memory_update"]["error"].is_string());
    for (path, table) in [
        (app.config.memory_db.as_ref().unwrap(), "evidence"),
        (app.config.segment_db.as_ref().unwrap(), "sentence_layers"),
    ] {
        let count: i64 = Connection::open(path)
            .unwrap()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }
    server.abort();
}

fn seed_recall(app: &App) {
    Connection::open(app.config.memory_db.as_ref().unwrap()).unwrap().execute_batch(
        "INSERT INTO nodes VALUES
          (2,'anchor:user:bob','anchor','bob','{\"user_id\":\"bob\"}',1,'t','t'),
          (3,'concept:계획','concept','계획','{}',1,'t','t'),
          (4,'fact:old-plan','fact','과거 계획','{\"user_id\":\"stable-owner\"}',1,'2026-11-01','2026-11-01'),
          (5,'fact:bob-plan','fact','bob secret plan','{\"user_id\":\"bob\"}',1,'t','t');
         INSERT INTO user_anchors VALUES('bob',2);
         INSERT INTO memory_concept_exact VALUES(3,'계획');
         INSERT INTO memory_concept_fts(rowid,canonical_text) VALUES(3,'계획');
         INSERT INTO edges VALUES(1,1,4,'asserted_fact','user_assertion','2026-11-01'),
             (2,2,5,'asserted_fact','user_assertion','t'),
             (3,4,3,'mentions','fact_index','t'),(4,5,3,'mentions','fact_index','t');"
    ).unwrap();
}
fn recalled_nodes(request: &Value) -> Vec<Value> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| {
            (m["role"] == "system")
                .then(|| m["content"].as_str())
                .flatten()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
        })
        .filter(|v| v["kind"] == "historical_memory_data")
        .flat_map(|v| v["working_memory"]["nodes"].as_array().unwrap().clone())
        .collect()
}
fn tool_response(name: &str, args: Value) -> Value {
    json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,
        "tool_calls":[{"id":format!("call-{name}"),"type":"function",
            "function":{"name":name,"arguments":args.to_string()}}]}}]})
}
fn function_schema<'a>(request: &'a Value, name: &str) -> Option<&'a Value> {
    request["tools"].as_array()?.iter().find_map(|tool| {
        let function = &tool["function"];
        (function["name"] == name).then_some(function)
    })
}
#[tokio::test]
async fn explicit_recall_updates_next_model_request_and_new_turn_starts_empty() {
    let (_dir, app, fake, server) = fixture(false, r#"{"facts":[]}"#).await;
    seed_recall(&app);
    fake.script.lock().await.extend([
        tool_response("tool_manual", json!({"tools":["memory_search"]})),
        tool_response("memory_search", json!({"query":"계획"})),
    ]);
    let id = submit(&app).await;
    let result = wait_for(&app, &id, false).await;
    assert_eq!(result["response"]["tools"].as_array().unwrap().len(), 2);
    {
        let calls = fake.calls.lock().await;
        assert_eq!(calls.len(), 3);
        assert!(recalled_nodes(&calls[0]).is_empty());
        assert!(recalled_nodes(&calls[1]).is_empty());
        assert_eq!(
            recalled_nodes(&calls[2]),
            json!([{
                "node_id":4,"node_type":"fact","data":"과거 계획","created_at":"2026-11-01",
                "provenance":["user_assertion"],"evidence_id":null
            }])
            .as_array()
            .unwrap()
            .clone()
        );
        assert!(!calls[2]["messages"].to_string().contains("bob secret"));
        let messages = calls[2]["messages"].as_array().unwrap();
        let tools: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
        assert_eq!(tools[0]["tool_call_id"], "call-tool_manual");
        assert_eq!(tools[1]["tool_call_id"], "call-memory_search");
        assert!(messages.iter().any(|m| m["role"] == "system"
            && m["content"]
                .as_str()
                .is_some_and(|v| v.contains("current message and current tool results"))));
    }
    let id = submit_text(&app, "another turn").await;
    wait_for(&app, &id, false).await;
    assert!(recalled_nodes(fake.calls.lock().await.last().unwrap()).is_empty());
    server.abort();
}
#[tokio::test]
async fn automatic_recall_is_opt_in_and_stays_out_of_extraction_evidence() {
    let (_dir, app, fake, server) = fixture_with_recall(true, true, r#"{"facts":[]}"#).await;
    seed_recall(&app);
    fake.release.add_permits(2);
    let id = submit(&app).await;
    let result = wait_for(&app, &id, true).await;
    assert_eq!(result["memory_update"]["status"], "skipped_recall");
    {
        let calls = fake.calls.lock().await;
        assert_eq!(recalled_nodes(&calls[0])[0]["node_id"], 4);
        let payload: Value =
            serde_json::from_str(calls[1]["messages"][1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(payload["successful_tool_results"], json!([]));
        assert!(recalled_nodes(&calls[1]).is_empty());
        assert!(!calls[1].to_string().contains("과거 계획"));
    }
    // A new message with no matching Concept cannot inherit the old graph.
    let id = submit_text(&app, "unrelated").await;
    let result = wait_for(&app, &id, true).await;
    assert_eq!(result["memory_update"]["status"], "stored");
    assert!(recalled_nodes(&fake.calls.lock().await[2]).is_empty());
    server.abort();
}
#[tokio::test]
async fn automatic_recall_failure_is_visible_and_does_not_call_model_or_write() {
    let (_dir, app, fake, server) = fixture_with_recall(true, true, r#"{"facts":[]}"#).await;
    Connection::open(app.config.memory_db.as_ref().unwrap())
        .unwrap()
        .execute("DELETE FROM user_anchors", [])
        .unwrap();
    let id = submit(&app).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if app.data.lock().await.jobs[&id].status == "failed" {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let data = app.data.lock().await;
    let job = &data.jobs[&id];
    assert!(job
        .error
        .as_ref()
        .unwrap()
        .contains("anchor does not exist"));
    assert!(job.memory_update.is_none());
    assert!(fake.calls.lock().await.is_empty());
    let count: i64 = Connection::open(app.config.memory_db.as_ref().unwrap())
        .unwrap()
        .query_row("SELECT count(*) FROM evidence", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
    server.abort();
}

fn stream_frame(delta: Value, finish: Value) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    )
}
fn authenticated_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("authorization", "Bearer auth".parse().unwrap());
    headers
}
async fn live_snapshot(app: &App, id: &str) -> Value {
    let (status, Json(body)) =
        get_job(State(app.clone()), Path(id.into()), authenticated_headers()).await;
    assert_eq!(status, StatusCode::OK);
    body
}
async fn wait_for_live_thinking(app: &App, id: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = live_snapshot(app, id).await;
            if snapshot["thinking"].is_string() {
                return snapshot;
            }
            assert_ne!(snapshot["status"], "failed", "{snapshot}");
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}
#[tokio::test]
async fn job_api_exposes_live_thinking_without_publishing_a_provisional_answer() {
    let (_dir, app, fake, server) = fixture(false, r#"{"facts":[]}"#).await;
    let release = Arc::new(Semaphore::new(0));
    *fake.stream.lock().await = Some(ControlledStream {
        prefix: stream_frame(
            json!({"reasoning_content":"생성 중","content":"아직 임시 답변"}),
            Value::Null,
        ),
        tail: stream_frame(json!({"content":". 완성"}), json!("stop")) + "data: [DONE]\n\n",
        release: release.clone(),
    });
    let id = submit(&app).await;
    let snapshot = wait_for_live_thinking(&app, &id).await;
    assert_eq!(snapshot["status"], "running");
    assert_eq!(snapshot["thinking"], "생성 중");
    assert!(snapshot["response"].is_null());
    assert_eq!(snapshot["stream_progress"]["complete"], false);
    assert_eq!(snapshot["stream_progress"]["round"], 1);
    assert!(app
        .data
        .lock()
        .await
        .history
        .values()
        .flatten()
        .all(|m| m["role"] != "assistant"));
    let (status, _) = get_job(State(app.clone()), Path(id.clone()), HeaderMap::new()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    release.add_permits(1);
    let completed = wait_for(&app, &id, false).await;
    assert_eq!(completed["response"]["answer"], "아직 임시 답변. 완성");
    assert_eq!(completed["stream_progress"]["complete"], true);
    assert_eq!(fake.calls.lock().await[0]["stream"], true);
    server.abort();
}
#[tokio::test]
async fn incomplete_stream_does_not_write_memory_or_complete_an_answer() {
    let (dir, mut app, fake, server) = fixture(true, r#"{"facts":["must not store"]}"#).await;
    let chat = dir.path().join("chat.sqlite3");
    app.store = Some(Arc::new(store::Store::open(&chat).unwrap()));
    let release = Arc::new(Semaphore::new(1));
    *fake.stream.lock().await = Some(ControlledStream {
        prefix: stream_frame(
            json!({"reasoning_content":"partial thought","content":"partial answer"}),
            Value::Null,
        ),
        tail: stream_frame(json!({}), json!("stop")), // Missing [DONE].
        release,
    });
    let id = submit(&app).await;
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = live_snapshot(&app, &id).await;
            if snapshot["status"] == "failed" {
                return snapshot;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(result["response"].is_null());
    assert!(result["memory_update"].is_null());
    assert_eq!(result["thinking"], "partial thought");
    assert_eq!(result["stream_progress"]["complete"], false);
    assert!(result["error"].as_str().unwrap().contains("missing [DONE]"));
    let visible_history = app
        .store
        .as_ref()
        .unwrap()
        .messages("stable-owner", "test", None, false)
        .unwrap();
    let persisted_error = visible_history.last().unwrap();
    assert_eq!(persisted_error["role"], "assistant");
    assert_eq!(persisted_error["metadata"]["kind"], "error");
    assert!(persisted_error["content"]
        .as_str()
        .unwrap()
        .contains("missing [DONE]"));
    let model_history = app
        .store
        .as_ref()
        .unwrap()
        .messages("stable-owner", "test", None, true)
        .unwrap();
    assert!(model_history
        .iter()
        .all(|message| message["role"] != "assistant"));
    assert_eq!(fake.calls.lock().await.len(), 1); // No extraction request.
    let count: i64 = Connection::open(app.config.memory_db.as_ref().unwrap())
        .unwrap()
        .query_row("SELECT count(*) FROM evidence", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
    server.abort();
}
#[tokio::test]
async fn job_cancellation_stops_an_open_stream_without_memory_postprocessing() {
    let (_dir, app, fake, server) = fixture(true, r#"{"facts":[]}"#).await;
    *fake.stream.lock().await = Some(ControlledStream {
        prefix: stream_frame(json!({"reasoning_content":"working"}), Value::Null),
        tail: stream_frame(json!({"content":"late answer"}), json!("stop")) + "data: [DONE]\n\n",
        release: Arc::new(Semaphore::new(0)),
    });
    let id = submit(&app).await;
    wait_for_live_thinking(&app, &id).await;
    let (status, _) = cancel_job(
        State(app.clone()),
        Path(id.clone()),
        authenticated_headers(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let value = live_snapshot(&app, &id).await;
            if value["status"] == "cancelled" {
                return value;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(result["response"].is_null());
    assert!(result["memory_update"].is_null());
    assert_eq!(result["stream_progress"]["complete"], false);
    assert_eq!(fake.calls.lock().await.len(), 1);
    server.abort();
}

#[tokio::test]
async fn completed_web_answer_survives_restart_and_is_used_as_model_history() {
    let (dir, mut app, fake, server) = fixture(false, r#"{"facts":[]}"#).await;
    let path = dir.path().join("durable-chat.sqlite3");
    app.store = Some(Arc::new(store::Store::open(&path).unwrap()));
    Arc::make_mut(&mut app.config).chat_db = Some(path);
    let id = submit_text(&app, "첫 질문").await;
    let answer = wait_for(&app, &id, false).await;
    assert_eq!(answer["status"], "completed");
    let cfg = (*app.config).clone();
    let supervisor = app.supervisor.clone();
    drop(app);
    let mut restored = App::new(cfg, vec![owner()]).unwrap();
    restored.supervisor = supervisor;
    restored
        .data
        .lock()
        .await
        .sessions
        .insert("auth".into(), owner().user_id);
    let old = restored
        .data
        .lock()
        .await
        .jobs
        .get(&id)
        .unwrap()
        .snapshot(&id);
    assert_eq!(old["response"]["answer"], "answer ready");
    let second = submit_text(&restored, "다음 질문").await;
    assert_eq!(
        wait_for(&restored, &second, false).await["status"],
        "completed"
    );
    let calls = fake.calls.lock().await;
    let messages = calls.last().unwrap()["messages"].as_array().unwrap();
    assert!(messages
        .iter()
        .any(|m| m["role"] == "user" && m["content"] == "첫 질문"));
    assert!(messages
        .iter()
        .any(|m| m["role"] == "assistant" && m["content"] == "answer ready"));
    assert!(messages
        .iter()
        .any(|m| m["role"] == "user" && m["content"] == "다음 질문"));
    server.abort();
}

#[tokio::test]
async fn failed_chat_or_completion_storage_never_starts_memory_postprocessing() {
    for fail_answer in [true, false] {
        let (dir, mut app, fake, server) = fixture(true, r#"{"facts":["must not learn"]}"#).await;
        let path = dir.path().join("chat.db");
        app.store = Some(Arc::new(store::Store::open(&path).unwrap()));
        let db = Connection::open(&path).unwrap();
        if fail_answer {
            db.execute_batch("CREATE TRIGGER reject_answer BEFORE INSERT ON web_chat_messages WHEN NEW.role='assistant' BEGIN SELECT RAISE(ABORT,'test answer storage failure'); END;").unwrap();
        } else {
            db.execute_batch("CREATE TRIGGER reject_completion BEFORE UPDATE ON rust_chat_jobs WHEN json_extract(NEW.snapshot,'$.status')='completed' BEGIN SELECT RAISE(ABORT,'test completion storage failure'); END;").unwrap();
        }
        let id = submit(&app).await;
        let result = wait_for(&app, &id, true).await;
        assert_eq!(result["status"], "failed");
        assert_eq!(result["memory_update"]["status"], "failed");
        assert_eq!(fake.calls.lock().await.len(), 1);
        let count: i64 = Connection::open(app.config.memory_db.as_ref().unwrap())
            .unwrap()
            .query_row("SELECT count(*) FROM evidence", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
        server.abort();
    }
}

#[derive(Clone)]
struct RestartPeer {
    id: String,
    events: Arc<Mutex<Vec<(String, Value)>>>,
    chat: PathBuf,
    workspace: PathBuf,
}
async fn restart_peer(
    State(peer): State<RestartPeer>,
    axum::extract::Path(action): axum::extract::Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    if action == "handoff" && body["completed"] == true {
        let db = Connection::open(&peer.chat).unwrap();
        let snapshot: String = db
            .query_row(
                "SELECT snapshot FROM rust_chat_jobs WHERE id=?1",
                [body["run_id"].as_str().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&snapshot).unwrap()["status"],
            "completed"
        );
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM web_chat_messages WHERE role='assistant'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            std::fs::read_dir(peer.workspace.join("tmp"))
                .unwrap()
                .count(),
            0
        );
    }
    let reply = match action.as_str() {
        "status" => json!({"manager_id":peer.id}),
        "restart" => {
            json!({"status":"accepted","request_id":uuid::Uuid::new_v4().to_string(),"update":body["update"],"result_confirmed":false})
        }
        _ => json!({"status":"ok"}),
    };
    peer.events.lock().await.push((action, body));
    Json(reply)
}
#[tokio::test]
async fn restart_handoff_requires_stored_answer_completed_job_and_scratch_cleanup() {
    for mode in ["success", "answer-failure", "completion-failure", "trial"] {
        let (dir, mut app, fake, model_server) = fixture(false, r#"{"facts":[]}"#).await;
        let chat = dir.path().join("chat.db");
        app.store = Some(Arc::new(store::Store::open(&chat).unwrap()));
        app.assets = Arc::new(
            assets::Assets::new(
                Some(dir.path().join("uploads")),
                assets::VoiceConfig::default(),
            )
            .unwrap(),
        );
        let workspace = dir.path().join("work");
        std::fs::create_dir(&workspace).unwrap();
        app.workspace = Some(Workspace::new(&workspace).unwrap());
        let events = Arc::new(Mutex::new(vec![]));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let connection = mai_web::lifecycle::protocol::Connection {
            version: 1,
            url: format!("http://{}/native/{id}/", listener.local_addr().unwrap()),
            secret: "a".repeat(64),
            instance: uuid::Uuid::new_v4().to_string(),
            manager_id: id.clone(),
        };
        Arc::get_mut(&mut app.config).unwrap().manager =
            Some(mai_web::lifecycle::client::Client::new(connection).unwrap());
        let peer = RestartPeer {
            id: id.clone(),
            events: events.clone(),
            chat: chat.clone(),
            workspace,
        };
        let router = Router::new()
            .nest(
                &format!("/native/{id}"),
                Router::new().route("/{action}", post(restart_peer)),
            )
            .with_state(peer);
        let peer_server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let db = Connection::open(&chat).unwrap();
        match mode {
            "answer-failure" => db.execute_batch("CREATE TRIGGER reject_answer BEFORE INSERT ON web_chat_messages WHEN NEW.role='assistant' BEGIN SELECT RAISE(ABORT,'test failure'); END;").unwrap(),
            "completion-failure" => db.execute_batch("CREATE TRIGGER reject_completion BEFORE UPDATE ON rust_chat_jobs WHEN json_extract(NEW.snapshot,'$.status')='completed' BEGIN SELECT RAISE(ABORT,'test failure'); END;").unwrap(),
            "trial" => Arc::get_mut(&mut app.users).unwrap()[0].trial=true,
            _ => {}
        }
        if mode != "trial" {
            fake.script.lock().await.extend([
                tool_response("tool_manual", json!({"tools":["restart"]})),
                tool_response("restart", json!({"update":false})),
            ]);
        }
        let job = submit_text(&app, "작업을 저장하고 재시작해줘").await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let done = {
                    let data = app.data.lock().await;
                    matches!(data.jobs[&job].status.as_str(), "completed" | "failed")
                };
                if done
                    && app.active_runs.load(std::sync::atomic::Ordering::SeqCst) == 0
                    && (mode == "trial"
                        || !events
                            .lock()
                            .await
                            .iter()
                            .all(|(name, _)| name != "handoff" && name != "cancel-run"))
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        {
            let calls = fake.calls.lock().await;
            let manual = function_schema(&calls[0], "tool_manual").unwrap();
            let catalog = manual["parameters"]["properties"]["tools"]["items"]["enum"]
                .as_array()
                .unwrap();
            if mode == "trial" {
                assert!(!catalog.iter().any(|name| name == "restart"));
            } else {
                assert!(catalog.iter().any(|name| name == "restart"));
                let restart = function_schema(&calls[1], "restart").unwrap();
                let description = restart["description"].as_str().unwrap();
                assert!(description.contains("NOT a permanent shutdown"));
                assert!(description.contains("update=false"));
                assert!(description.contains("do not request a second UI confirmation"));
                assert!(description.contains("model runtime"));
                assert_eq!(
                    restart["parameters"]["properties"]["update"]["type"],
                    "boolean"
                );
                assert_eq!(restart["parameters"]["required"], json!(["update"]));
                assert_eq!(restart["parameters"]["additionalProperties"], false);
            }
        }
        let events = events.lock().await;
        match mode {
            "success" => assert!(events
                .iter()
                .any(|(name, body)| name == "handoff" && body["completed"] == true)),
            "trial" => {
                assert!(events.is_empty());
                assert!(!fake.calls.lock().await[0]["messages"]
                    .to_string()
                    .contains("Restart this MAI host"));
            }
            _ => {
                assert!(!events
                    .iter()
                    .any(|(name, body)| name == "handoff" && body["completed"] == true));
                assert!(events
                    .iter()
                    .any(|(name, _)| name == "cancel-run" || name == "handoff"));
                assert_eq!(app.data.lock().await.jobs[&job].status, "failed");
            }
        }
        peer_server.abort();
        model_server.abort();
    }
}
