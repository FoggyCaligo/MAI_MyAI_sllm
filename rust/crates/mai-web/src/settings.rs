//! Deterministic configuration loading; env > root .env > python .env > YAML.
//! Configuration is read as data. No shell evaluation or credential logging.
use super::*;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path};

pub struct Loaded {
    pub config: Config,
    pub users: Vec<User>,
    pub port: u16,
    pub root: PathBuf,
    pub base: PathBuf,
    pub values: BTreeMap<String, String>,
}
impl Loaded {
    pub fn load(
        root: &Path,
        environment: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self, String> {
        let mai_web::configuration::RawSettings { root, base, values } =
            mai_web::configuration::RawSettings::load(root, environment)?;
        let get =
            |key: &str, default: &str| values.get(key).cloned().unwrap_or_else(|| default.into());
        let path = |key: &str, default: &str| {
            let p = PathBuf::from(get(key, default));
            if p.is_absolute() {
                p
            } else {
                base.join(p)
            }
        };
        if get("LLM_BACKEND", "llamacpp") != "llamacpp" {
            return Err("this Rust server requires LLM_BACKEND=llamacpp; cloud provider parity is not implemented".into());
        }
        let mut users: Vec<User> = serde_json::from_str(&get("OWNER_USERS", "[]"))
            .map_err(|_| "invalid OWNER_USERS JSON (credentials omitted)")?;
        if users.is_empty() {
            return Err("OWNER_USERS must contain at least one account".into());
        }
        for user in &mut users {
            user.trial = false;
        }
        let mut trials: Vec<User> = serde_json::from_str(&get("TRIAL_USERS", "[]"))
            .map_err(|_| "invalid TRIAL_USERS JSON (credentials omitted)")?;
        for user in &mut trials {
            user.trial = true;
        }
        users.extend(trials);
        validate_users(&users)?;
        let resource_guard = match get("LLAMACPP_MEMORY_GUARD_ENABLED", "true")
            .to_ascii_lowercase()
            .as_str()
        {
            "true" => true,
            "false" => false,
            _ => return Err("LLAMACPP_MEMORY_GUARD_ENABLED must be true or false".into()),
        };
        let model = if let Some(model) = values.get("MAI_RUST_MODEL") {
            model.clone()
        } else {
            let model = path("LLAMACPP_MAIN_GGUF_PATH", "");
            let model = dunce::canonicalize(model).map_err(|_| {
                "default GGUF is missing; configure LLAMACPP_MAIN_GGUF_PATH or MAI_RUST_MODEL"
            })?;
            let name = model.to_string_lossy();
            format!(
                "gguf-{}",
                &format!("{:x}", Sha256::digest(name.as_bytes()))[..20]
            )
        };
        let memory = if values.contains_key("MAI_RUST_MEMORY_DB_PATH") {
            Some(path("MAI_RUST_MEMORY_DB_PATH", ""))
        } else {
            let p = path("MEMORY_DB_PATH", "MAI_MEMORY/memory.sqlite3");
            p.is_file().then_some(p)
        };
        let segments = if values.contains_key("MAI_RUST_SEGMENT_DB_PATH") {
            Some(path("MAI_RUST_SEGMENT_DB_PATH", ""))
        } else {
            let p = path(
                "SENTENCE_BREAKER_DB_PATH",
                "MAI_MEMORY/sentence_breaker.sqlite3",
            );
            p.is_file().then_some(p)
        };
        let mut remote_binaries: HashMap<String, PathBuf> = [
            ("linux", "MAI_RUST_REMOTE_LINUX_BINARY"),
            ("windows", "MAI_RUST_REMOTE_WINDOWS_BINARY"),
        ]
        .into_iter()
        .filter(|(_, key)| values.contains_key(*key))
        .map(|(platform, key)| (platform.to_string(), path(key, "")))
        .collect();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() {
                let worker = parent.join(format!("mai-worker{}", std::env::consts::EXE_SUFFIX));
                if worker.is_file() {
                    remote_binaries
                        .entry(std::env::consts::OS.to_string())
                        .or_insert(worker);
                }
            }
        }
        let config = Config {
            resource_guard,
            resource_telemetry: Some(path(
                "MAI_RUST_SAFETY_LOG_PATH",
                "MAI_MEMORY/gpu_ram_safety.jsonl",
            )),
            manager: mai_web::lifecycle::client::Client::from_settings(&values)?,
            inline_tool_chars: get("MAX_INLINE_TOOL_RESULT_CHARS", "8000")
                .parse()
                .map_err(|_| "invalid inline tool result limit")?,
            history_limit: get("SESSION_HISTORY_MESSAGES", "16")
                .parse()
                .map_err(|_| "invalid history limit")?,
            model_timeout: Duration::from_secs(
                get("MODEL_REQUEST_TIMEOUT_SECONDS", "500")
                    .parse()
                    .map_err(|_| "invalid model timeout")?,
            ),
            guard_limits: (
                get("AGENT_MAX_IDENTICAL_FAILURES", "5")
                    .parse()
                    .map_err(|_| "invalid failure guard")?,
                get("AGENT_MAX_NO_PROGRESS_ROUNDS", "5")
                    .parse()
                    .map_err(|_| "invalid progress guard")?,
            ),
            resource_minimums: (
                get("MAI_MIN_AVAILABLE_RAM_MIB", "6144")
                    .parse()
                    .map_err(|_| "invalid RAM floor")?,
                get("LLAMACPP_MIN_FREE_VRAM_MIB", "1024")
                    .parse()
                    .map_err(|_| "invalid VRAM floor")?,
            ),
            model,
            llama_url: get("LLAMACPP_HOST", "http://127.0.0.1:8080"),
            llama_mode: BackendMode::from_setting(
                values.get("MAI_RUST_LLAMA_MODE").map(String::as_str),
            )?,
            max_output_tokens: get(
                "MAI_RUST_MAX_OUTPUT_TOKENS",
                &get("MODEL_MAX_OUTPUT_TOKENS", "32768"),
            )
            .parse()
            .map_err(|_| "invalid output token limit")?,
            ui_dir: if values.contains_key("MAI_RUST_UI_DIR") {
                path("MAI_RUST_UI_DIR", "")
            } else {
                base.join("mai/app/static")
            },
            workspace_root: Some(if values.contains_key("MAI_RUST_WORKSPACE_ROOT") {
                path("MAI_RUST_WORKSPACE_ROOT", "")
            } else if get("MAI_CWD", "").is_empty() {
                base.clone()
            } else {
                path("MAI_CWD", "")
            }),
            enable_terminal: owner_terminal_enabled(
                values.get("MAI_RUST_ENABLE_TERMINAL").map(String::as_str),
            ),
            memory_db: memory,
            segment_db: segments,
            memory_write: memory_write_enabled(
                values.get("MAI_RUST_MEMORY_WRITE").map(String::as_str),
            )?,
            memory_auto_recall: memory_auto_recall_enabled(
                values
                    .get("MAI_RUST_MEMORY_AUTO_RECALL")
                    .map(String::as_str),
            )?,
            aside: AsideConfig::from_settings(
                values.get("MAI_RUST_ENABLE_ASIDE").map(String::as_str),
                values.get("MAI_RUST_ASIDE_COMMAND").map(PathBuf::from),
            )?,
            login_db: Some(path("LOG_DB_PATH", "MAI_MEMORY/log.sqlite3")),
            chat_db: Some(if values.contains_key("MAI_RUST_CHAT_DB_PATH") {
                path("MAI_RUST_CHAT_DB_PATH", "")
            } else {
                path("CHAT_DB_PATH", "MAI_MEMORY/chat.sqlite3")
            }),
            upload_root: Some(path("MAI_UPLOAD_ROOT", "mai/mai_uploads")),
            remote_binaries,
            voice: assets::VoiceConfig {
                provider: get("VOICE_STT_PROVIDER", "web_speech"),
                silence: get("VOICE_SILENCE_SECONDS", "5")
                    .parse()
                    .map_err(|_| "invalid voice silence interval")?,
                whisper_url: values.get("MAI_RUST_WHISPER_URL").cloned(),
            },
        };
        let port = get("MAI_RUST_PORT", &get("MAI_PORT", "8000"))
            .parse()
            .map_err(|_| "invalid MAI port")?;
        Ok(Self {
            config,
            users,
            port,
            root,
            base,
            values,
        })
    }
}
pub fn project_root() -> Result<PathBuf, String> {
    let mut args = std::env::args().skip(1);
    let mut root = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => {
                root = Some(PathBuf::from(
                    args.next().ok_or("--root requires a directory")?,
                ))
            }
            "--manage-llama" | "--check" | "--init-memory" => {}
            _ => return Err("usage: mai-web [--root DIRECTORY] [--manage-llama|--check]".into()),
        }
    }
    if let Some(root) = root {
        return Ok(root);
    }
    let here = std::env::current_dir().map_err(|e| e.to_string())?;
    for p in here.ancestors() {
        if p.join("rust/Cargo.toml").is_file() {
            return Ok(p.to_path_buf());
        }
    }
    Ok(here)
}
pub struct ManagedLlama {
    child: tokio::process::Child,
    tree: Option<u32>,
    _lock: std::fs::File,
    _preset: tempfile::TempDir,
    gateway: tokio::task::JoinHandle<()>,
}
pub fn server_lease(loaded: &Loaded) -> Result<std::fs::File, String> {
    use fs2::FileExt;
    let parent = loaded
        .config
        .chat_db
        .as_ref()
        .and_then(|p| p.parent())
        .ok_or("chat data directory required")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(parent.join("rust-web.lock"))
        .map_err(|e| e.to_string())?;
    file.try_lock_exclusive()
        .map_err(|_| "another Rust MAI process owns this data directory")?;
    Ok(file)
}
impl ManagedLlama {
    fn stop_tree(&mut self) {
        let Some(pid) = self.tree.take() else {
            return;
        };
        #[cfg(windows)]
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        #[cfg(unix)]
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("taskkill.exe")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}
impl Drop for ManagedLlama {
    fn drop(&mut self) {
        self.stop_tree();
        self.gateway.abort();
        let _ = self.child.start_kill();
    }
}
impl ManagedLlama {
    pub async fn close(&mut self) {
        self.stop_tree();
        self.gateway.abort();
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}
pub async fn start_llama(loaded: &Loaded) -> Result<ManagedLlama, String> {
    use fs2::FileExt;
    if !matches!(loaded.config.llama_mode, BackendMode::Router) {
        return Err("managed launcher requires router mode".into());
    }
    let root = loaded.base.clone();
    let resolve = |key: &str, default: &str| {
        let p = PathBuf::from(
            loaded
                .values
                .get(key)
                .map(String::as_str)
                .unwrap_or(default),
        );
        if p.is_absolute() {
            p
        } else {
            root.join(p)
        }
    };
    let binary = resolve(
        "MAI_RUST_LLAMA_SERVER",
        if cfg!(windows) {
            "portable/portable-runtimes/llamacpp/llama-server.exe"
        } else {
            "portable/portable-runtimes/llamacpp/bin/llama-server"
        },
    );
    if !binary.is_file() {
        return Err(format!(
            "llama-server is missing: {}; set MAI_RUST_LLAMA_SERVER",
            binary.display()
        ));
    }
    let host = reqwest::Url::parse(&loaded.config.llama_url).map_err(|e| e.to_string())?;
    if host.scheme() != "http" || host.host_str() != Some("127.0.0.1") || host.path() != "/" {
        return Err("managed llama requires a 127.0.0.1 HTTP base URL".into());
    }
    let port = host
        .port()
        .ok_or("managed llama requires an explicit port")?;
    let upstream = port.checked_add(1).ok_or("invalid managed llama port")?;
    // Never adopt, terminate or overwrite another running inference service.
    let gateway_listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| format!("llama gateway port is occupied: {e}"))?;
    let reservation = std::net::TcpListener::bind(("127.0.0.1", upstream))
        .map_err(|e| format!("llama router port is occupied: {e}"))?;
    let state_dir = loaded
        .config
        .chat_db
        .as_ref()
        .and_then(|p| p.parent())
        .ok_or("chat data directory required")?;
    std::fs::create_dir_all(state_dir).map_err(|e| e.to_string())?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state_dir.join("rust-llama.lock"))
        .map_err(|e| e.to_string())?;
    lock.try_lock_exclusive()
        .map_err(|_| "another managed llama instance owns this data directory")?;
    let context = loaded
        .values
        .get("LLAMACPP_CONTEXT_SIZE")
        .map(String::as_str)
        .unwrap_or("65536")
        .parse::<u32>()
        .map_err(|_| "invalid context size")?;
    if !(512..=262144).contains(&context) {
        return Err("context size outside supported range".into());
    }
    let layers = loaded
        .values
        .get("LLAMACPP_GPU_LAYERS")
        .map(String::as_str)
        .unwrap_or("99")
        .parse::<u32>()
        .map_err(|_| "invalid GPU layer count")?;
    let directory = std::fs::canonicalize(resolve(
        "LLAMACPP_GGUF_DIRECTORY",
        "portable/portable-models/gguf",
    ))
    .map_err(|e| format!("GGUF directory: {e}"))?;
    let mut folders = std::fs::read_dir(directory)
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    folders.sort_by_key(|d| d.path());
    let mut ini=format!("version = 1\n[*]\nctx-size = {context}\nn-gpu-layers = {layers}\nparallel = 1\nfit = off\ncache-ram = 0\n");
    let mut registered = Vec::new();
    for entry in folders {
        let folder = entry.path();
        if folder
            .file_name()
            .is_some_and(|v| v.to_string_lossy().starts_with('.'))
            || !folder.is_dir()
        {
            continue;
        }
        if folder.is_symlink() {
            return Err("symlinked GGUF folders are unsupported".into());
        }
        let mut models = Vec::new();
        let mut projectors = Vec::new();
        for entry in std::fs::read_dir(&folder).map_err(|e| e.to_string())? {
            let p = entry.map_err(|e| e.to_string())?.path();
            if !p
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("gguf"))
            {
                continue;
            }
            if p.is_symlink() {
                return Err("symlinked GGUF files are unsupported".into());
            }
            let mut file = std::fs::File::open(&p).map_err(|e| e.to_string())?;
            let mut magic = [0; 4];
            std::io::Read::read_exact(&mut file, &mut magic).map_err(|e| e.to_string())?;
            if magic != *b"GGUF" {
                return Err(format!("invalid GGUF header: {}", p.display()));
            }
            let name = p
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_ascii_lowercase();
            if name.starts_with("mmproj-") || name.starts_with("mmproj_") {
                projectors.push(p);
            } else {
                models.push(p);
            }
        }
        if models.len() != 1 || projectors.len() > 1 {
            return Err(format!(
                "expected one model and at most one projector in {}",
                folder.display()
            ));
        }
        let model = dunce::canonicalize(&models[0]).map_err(|e| e.to_string())?;
        let text = model.to_string_lossy();
        if text.contains(['\n', '\r', '[', ']']) {
            return Err("unsupported characters in GGUF path".into());
        }
        let id = format!(
            "gguf-{}",
            &format!("{:x}", Sha256::digest(text.as_bytes()))[..20]
        );
        registered.push(id.clone());
        ini += &format!("[{id}]\nmodel = {text}\n");
        if let Some(p) = projectors.first() {
            if p.to_string_lossy().contains(['\n', '\r']) {
                return Err("invalid projector path".into());
            }
            ini += &format!("mmproj = {}\n", p.display());
        }
    }
    if !registered.contains(&loaded.config.model) {
        return Err("selected model is not present in the discovered GGUF catalog".into());
    }
    let preset = tempfile::tempdir().map_err(|e| e.to_string())?;
    let ini_path = preset.path().join("models.ini");
    std::fs::write(&ini_path, ini).map_err(|e| e.to_string())?;
    let mut policy = Policy::new(format!("http://127.0.0.1:{upstream}"));
    policy.min_ram_mib = loaded
        .values
        .get("MAI_MIN_AVAILABLE_RAM_MIB")
        .map(String::as_str)
        .unwrap_or("6144")
        .parse()
        .map_err(|_| "invalid RAM safety threshold")?;
    policy.min_vram_mib = loaded
        .values
        .get("LLAMACPP_MIN_FREE_VRAM_MIB")
        .map(String::as_str)
        .unwrap_or("1024")
        .parse()
        .map_err(|_| "invalid VRAM safety threshold")?;
    policy.memory_guard_enabled = loaded.config.resource_guard;
    policy.telemetry_path = loaded.config.resource_telemetry.clone();
    let supervisor = Arc::new(ModelSupervisor::new(policy, Arc::new(PhysicalRam))?);
    supervisor.check_ram()?;
    let logs = state_dir
        .join("console-logs")
        .join(format!("rust-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&logs).map_err(|e| e.to_string())?;
    let mut command = tokio::process::Command::new(binary);
    command.args(["--models-preset"]).arg(ini_path).args([
        "--models-max",
        "1",
        "--host",
        "127.0.0.1",
        "--port",
        &upstream.to_string(),
        "--jinja",
        "--no-reasoning-preserve",
    ]);
    command
        .stdout(std::fs::File::create(logs.join("router.stdout.log")).map_err(|e| e.to_string())?)
        .stderr(std::fs::File::create(logs.join("router.stderr.log")).map_err(|e| e.to_string())?)
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    mai_web::owned_processes::parent_death(&mut command)?;
    drop(reservation);
    let child = command
        .spawn()
        .map_err(|e| format!("cannot start llama-server: {e}"))?;
    let tree = child.id();
    let gateway = tokio::spawn(crate::gateway::serve(
        gateway_listener,
        supervisor.clone(),
        format!("http://127.0.0.1:{upstream}"),
    ));
    let mut managed = ManagedLlama {
        child,
        tree,
        _lock: lock,
        _preset: preset,
        gateway,
    };
    let ready = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            if let Some(code) = managed.child.try_wait().map_err(|e| e.to_string())? {
                return Err(format!(
                    "llama-server exited {code}; logs: {}",
                    logs.display()
                ));
            }
            if let Ok(models) = supervisor.catalog().await {
                if registered
                    .iter()
                    .all(|id| models.iter().any(|v| v["id"] == *id))
                {
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .map_err(|_| format!("llama-server readiness timed out; logs: {}", logs.display()))?;
    ready?;
    Ok(managed)
}

/// Explicit first-install operation. Existing databases are validated, never reset.
pub fn initialize_memory(loaded: &Loaded) -> Result<(PathBuf, PathBuf), String> {
    use rusqlite::{params, Connection};
    let base = loaded.base.clone();
    let resolve = |key: &str, default: &str| {
        let p = PathBuf::from(
            loaded
                .values
                .get(key)
                .map(String::as_str)
                .unwrap_or(default),
        );
        if p.is_absolute() {
            p
        } else {
            base.join(p)
        }
    };
    let memory = loaded
        .config
        .memory_db
        .clone()
        .unwrap_or_else(|| resolve("MEMORY_DB_PATH", "MAI_MEMORY/memory.sqlite3"));
    let segments = loaded.config.segment_db.clone().unwrap_or_else(|| {
        resolve(
            "SENTENCE_BREAKER_DB_PATH",
            "MAI_MEMORY/sentence_breaker.sqlite3",
        )
    });
    if memory == segments {
        return Err("memory and Sentence_Breaker must be different files".into());
    }
    for (path, schema) in [
        (&memory, include_str!("../schema/memory.sql")),
        (&segments, include_str!("../schema/segments.sql")),
    ] {
        if !path.exists() {
            let parent = path.parent().ok_or("database parent missing")?;
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            let tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
            {
                let db = Connection::open(tmp.path()).map_err(|e| e.to_string())?;
                db.execute_batch(schema).map_err(|e| e.to_string())?;
            }
            tmp.persist_noclobber(path).map_err(|e| e.to_string())?;
        }
    }
    // Validate both schemas before registering any account in an existing DB.
    FactWriter::open(&memory, &loaded.users[0].db_id)?.with_sentence_breaker(&segments)?;
    let mut db = Connection::open(&memory).map_err(|e| e.to_string())?;
    let tx = db.transaction().map_err(|e| e.to_string())?;
    let timestamp = chrono::Utc::now().to_rfc3339();
    for user in &loaded.users {
        let identity = format!("anchor:user:{}", user.db_id);
        let canonical = format!("user_anchor::{}", user.db_id);
        let payload = json!({"user_id":user.db_id}).to_string();
        tx.execute("INSERT OR IGNORE INTO nodes(identity_key,node_type,canonical_text,payload_json,created_at,last_seen_at) VALUES (?1,'anchor',?2,?3,?4,?4)",params![identity,canonical,payload,timestamp]).map_err(|e|e.to_string())?;
        let id:i64=tx.query_row("SELECT id FROM nodes WHERE identity_key=?1 AND node_type='anchor' AND json_extract(payload_json,'$.user_id')=?2",params![identity,user.db_id],|r|r.get(0)).map_err(|e|e.to_string())?;
        tx.execute(
            "INSERT OR IGNORE INTO user_anchors(user_id,node_id) VALUES (?1,?2)",
            params![user.db_id, id],
        )
        .map_err(|e| e.to_string())?;
    }
    for user in &loaded.users {
        let ok:i64=tx.query_row("SELECT count(*) FROM user_anchors a JOIN nodes n ON n.id=a.node_id WHERE a.user_id=?1 AND n.identity_key=?2 AND json_extract(n.payload_json,'$.user_id')=?1",params![user.db_id,format!("anchor:user:{}",user.db_id)],|r|r.get(0)).map_err(|e|e.to_string())?;
        if ok != 1 {
            return Err("existing user anchor has incompatible ownership".into());
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok((memory, segments))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn memory_guard_setting_and_safety_log_use_existing_configuration_precedence() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings.yaml"),
            "LLAMACPP_MEMORY_GUARD_ENABLED: false\n",
        )
        .unwrap();
        let env = vec![
            (
                "OWNER_USERS".into(),
                r#"[{"user_id":"owner","user_pw":"test","db_id":"stable"}]"#.into(),
            ),
            ("MAI_RUST_MODEL".into(), "configured-model".into()),
        ];
        let loaded = Loaded::load(dir.path(), env.clone()).unwrap();
        assert!(!loaded.config.resource_guard);
        assert_eq!(
            loaded.config.resource_telemetry.as_deref(),
            Some(
                loaded
                    .base
                    .join("MAI_MEMORY/gpu_ram_safety.jsonl")
                    .as_path()
            )
        );
        let mut enabled = env.clone();
        enabled.push(("LLAMACPP_MEMORY_GUARD_ENABLED".into(), "true".into()));
        enabled.push((
            "MAI_RUST_SAFETY_LOG_PATH".into(),
            "diagnostics/safety.jsonl".into(),
        ));
        let loaded = Loaded::load(dir.path(), enabled).unwrap();
        assert!(loaded.config.resource_guard);
        assert_eq!(
            loaded.config.resource_telemetry.unwrap(),
            loaded.base.join("diagnostics/safety.jsonl")
        );
        let mut invalid = env;
        invalid.push(("LLAMACPP_MEMORY_GUARD_ENABLED".into(), "maybe".into()));
        assert!(Loaded::load(dir.path(), invalid).is_err());
    }
    #[test]
    fn precedence_and_literal_credentials_without_shell_evaluation() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("python")).unwrap();
        std::fs::write(
            d.path().join("python/settings.yaml"),
            "MAI_PORT: 8000\nVOICE_STT_PROVIDER: web_speech\n",
        )
        .unwrap();
        std::fs::write(d.path().join("python/.env"),"MAI_RUST_MODEL=old\nOWNER_USERS='[{\"user_id\":\"u\",\"user_pw\":\"$(touch bad)\",\"db_id\":\"stable\"}]'\n").unwrap();
        std::fs::write(d.path().join(".env"), "MAI_RUST_MODEL=root\n").unwrap();
        let s = Loaded::load(d.path(), [("MAI_RUST_MODEL".into(), "environment".into())]).unwrap();
        assert_eq!(s.config.model, "environment");
        assert_eq!(s.port, 8000);
        assert_eq!(s.users[0].user_pw, "$(touch bad)");
        assert!(!d.path().join("bad").exists());
        assert_eq!(
            s.config.chat_db.unwrap(),
            std::fs::canonicalize(d.path().join("python"))
                .unwrap()
                .join("MAI_MEMORY/chat.sqlite3")
        );
    }
    #[test]
    fn invalid_credentials_do_not_appear_in_errors() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(".env"), "OWNER_USERS=top-secret-invalid\n").unwrap();
        let error = Loaded::load(d.path(), []).err().unwrap();
        assert!(!error.contains("top-secret"));
    }
    #[test]
    fn shipped_env_example_can_be_loaded_without_altering_json_credentials() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join(".env"),
            include_str!("../../../../.env.example"),
        )
        .unwrap();
        let loaded = Loaded::load(
            d.path(),
            [("MAI_RUST_MODEL".into(), "fixture-model".into())],
        )
        .unwrap();
        assert_eq!(loaded.users[0].user_id, "owner");
        assert_eq!(loaded.users[0].user_pw, "change-me");
        assert_eq!(loaded.port, 8000);
        std::fs::remove_file(d.path().join(".env")).unwrap();
        let defaults = Loaded::load(
            d.path(),
            [
                ("MAI_RUST_MODEL".into(), "fixture-model".into()),
                (
                    "OWNER_USERS".into(),
                    r#"[{"user_id":"o","user_pw":"test-only","db_id":"stable"}]"#.into(),
                ),
            ],
        )
        .unwrap();
        assert_eq!(defaults.port, 8000);
    }
    #[tokio::test]
    async fn managed_native_router_uses_real_config_and_closes_owned_process() {
        let dir = tempfile::tempdir().unwrap();
        let source =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/router_probe.rs");
        let binary = dir
            .path()
            .join(format!("router-probe{}", std::env::consts::EXE_SUFFIX));
        let status = std::process::Command::new("rustc")
            .arg(source)
            .arg("-o")
            .arg(&binary)
            .status()
            .unwrap();
        assert!(status.success());
        let models = dir.path().join("models/tiny");
        std::fs::create_dir_all(&models).unwrap();
        let gguf = models.join("synthetic.gguf");
        std::fs::write(&gguf, b"GGUF-test-header-only").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let root = dir.path().to_str().unwrap();
        let loaded = Loaded::load(
            dir.path(),
            [
                (
                    "OWNER_USERS".into(),
                    r#"[{"user_id":"o","user_pw":"test-only","db_id":"stable"}]"#.into(),
                ),
                ("LLAMACPP_GGUF_DIRECTORY".into(), format!("{root}/models")),
                (
                    "LLAMACPP_MAIN_GGUF_PATH".into(),
                    gguf.to_string_lossy().into(),
                ),
                (
                    "MAI_RUST_LLAMA_SERVER".into(),
                    binary.to_string_lossy().into(),
                ),
                ("LLAMACPP_HOST".into(), format!("http://127.0.0.1:{port}")),
                ("MAI_MIN_AVAILABLE_RAM_MIB".into(), "1".into()),
            ],
        )
        .unwrap();
        let mut managed = start_llama(&loaded).await.unwrap();
        let url = format!("http://127.0.0.1:{port}/v1/models");
        let response: Value = reqwest::get(&url).await.unwrap().json().await.unwrap();
        assert_eq!(response["data"][0]["id"], loaded.config.model);
        managed.close().await;
        assert!(managed.child.try_wait().unwrap().is_some());
        assert!(
            std::fs::read_dir(dir.path().join("MAI_MEMORY/console-logs"))
                .unwrap()
                .next()
                .is_some()
        );
    }
}
