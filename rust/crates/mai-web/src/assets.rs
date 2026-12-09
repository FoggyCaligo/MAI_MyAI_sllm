//! Account-bound uploads, bearer downloads and native Whisper HTTP transport.
use super::*;
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Multipart},
    http::header,
    response::Response,
};
use base64::Engine as _;
use mai_runtime::{Tool, ToolSchema};
use sha2::{Digest, Sha256};
use std::{
    path::{Component, Path as FsPath},
    sync::Mutex as StdMutex,
};

const MAX_UPLOAD: usize = 32 * 1024 * 1024;
#[derive(Clone)]
pub struct VoiceConfig {
    pub provider: String,
    pub silence: f64,
    pub whisper_url: Option<String>,
}
impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            provider: "web_speech".into(),
            silence: 5.0,
            whisper_url: None,
        }
    }
}
struct Download {
    path: PathBuf,
    until: Instant,
}
pub struct Assets {
    root: Option<PathBuf>,
    voice: VoiceConfig,
    downloads: StdMutex<HashMap<String, Download>>,
    speech_gate: Mutex<()>,
}
impl Assets {
    pub fn new(root: Option<PathBuf>, voice: VoiceConfig) -> Result<Self, String> {
        if !matches!(voice.provider.as_str(), "web_speech" | "local")
            || !voice.silence.is_finite()
            || voice.silence <= 0.0
        {
            return Err("invalid voice configuration".into());
        }
        if voice.provider == "local" && voice.whisper_url.is_none() {
            return Err(
                "local STT requires MAI_RUST_WHISPER_URL (native whisper.cpp server)".into(),
            );
        }
        if let Some(url) = &voice.whisper_url {
            let u = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
            if u.scheme() != "http"
                || !matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
                || !u.username().is_empty()
                || u.password().is_some()
                || u.query().is_some()
                || u.fragment().is_some()
            {
                return Err("Whisper must be a loopback HTTP URL".into());
            }
        }
        if let Some(root) = &root {
            std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
        }
        Ok(Self {
            root,
            voice,
            downloads: StdMutex::new(HashMap::new()),
            speech_gate: Mutex::new(()),
        })
    }
    pub(super) fn directory(&self, owner: &str, is_owner: bool) -> Result<PathBuf, String> {
        let root = self
            .root
            .as_ref()
            .ok_or("upload storage is not configured")?;
        let dir = if is_owner {
            root.clone()
        } else {
            root.join("trials")
                .join(&format!("{:x}", Sha256::digest(owner.as_bytes()))[..24])
        };
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        std::fs::canonicalize(dir).map_err(|e| e.to_string())
    }
    pub async fn images(
        &self,
        owner: &str,
        is_owner: bool,
        names: &[String],
    ) -> Result<Vec<Value>, Reply> {
        if names.is_empty() {
            return Ok(vec![]);
        }
        if names.len() > 8 {
            return Err(failure(
                StatusCode::PAYLOAD_TOO_LARGE,
                "at most 8 images per request",
            ));
        }
        let directory = self
            .directory(owner, is_owner)
            .map_err(|e| failure(StatusCode::SERVICE_UNAVAILABLE, &e))?;
        let mut result = Vec::new();
        let mut total = 0;
        for name in names {
            valid_name(name).map_err(|e| failure(StatusCode::BAD_REQUEST, e))?;
            let path =
                checked_file(&directory, name).map_err(|e| failure(StatusCode::NOT_FOUND, &e))?;
            let bytes = tokio::fs::read(path)
                .await
                .map_err(|e| failure(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
            total += bytes.len();
            if total > 8 * 1024 * 1024 {
                return Err(failure(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "image input exceeds 8 MiB",
                ));
            }
            let mime = image_mime(&bytes)
                .ok_or_else(|| failure(StatusCode::BAD_REQUEST, "unsupported or invalid image"))?;
            result.push(json!({"type":"image_url","image_url":{"url":format!("data:{mime};base64,{}",base64::engine::general_purpose::STANDARD.encode(bytes))}}));
        }
        Ok(result)
    }
    fn link(&self, path: &str) -> Result<Value, String> {
        let path = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
        if !path.is_file() {
            return Err("download path is not a file".into());
        }
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let url = format!("/download/{token}");
        let filename = path
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or("invalid download filename")?
            .to_string();
        let mut all = self.downloads.lock().map_err(|e| e.to_string())?;
        all.retain(|_, v| v.until > Instant::now());
        all.insert(
            token,
            Download {
                path,
                until: Instant::now() + Duration::from_secs(3600),
            },
        );
        Ok(
            json!({"url":url,"filename":filename,"expires_in_seconds":3600,"markdown_link":format!("[{}]({url})",filename.replace('[',"\\[").replace(']',"\\]"))}),
        )
    }
}
fn valid_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty()
        || name.len() > 240
        || name.contains(['\\', '/', ':', '\0', '\r', '\n'])
        || name == "."
        || name == ".."
        || !FsPath::new(name)
            .components()
            .all(|p| matches!(p, Component::Normal(_)))
    {
        return Err("invalid uploaded filename");
    }
    Ok(())
}
fn checked_file(dir: &FsPath, name: &str) -> Result<PathBuf, String> {
    let path = dir.join(name);
    if std::fs::symlink_metadata(&path)
        .map_err(|e| e.to_string())?
        .file_type()
        .is_symlink()
    {
        return Err("upload symlinks are forbidden".into());
    }
    let path = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
    if path.parent() != Some(dir) || !path.is_file() {
        return Err("upload is outside private directory".into());
    }
    Ok(path)
}
fn image_mime(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}
async fn upload(State(app): State<App>, headers: HeaderMap, mut multipart: Multipart) -> Response {
    let user = match app.auth(&headers).await {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let owner = app.memory_user(&user).unwrap();
    let dir = match app.assets.directory(&owner, app.is_owner(&user)) {
        Ok(d) => d,
        Err(e) => return failure(StatusCode::SERVICE_UNAVAILABLE, &e).into_response(),
    };
    let field = match multipart.next_field().await {
        Ok(Some(f)) => f,
        _ => return failure(StatusCode::BAD_REQUEST, "file field required").into_response(),
    };
    if field.name() != Some("file") {
        return failure(StatusCode::BAD_REQUEST, "expected file field").into_response();
    }
    let name = field.file_name().unwrap_or("").to_owned();
    if let Err(e) = valid_name(&name) {
        return failure(StatusCode::BAD_REQUEST, e).into_response();
    }
    let bytes = match field.bytes().await {
        Ok(b) if b.len() <= MAX_UPLOAD => b,
        _ => {
            return failure(StatusCode::PAYLOAD_TOO_LARGE, "upload exceeds 32 MiB").into_response()
        }
    };
    if !matches!(multipart.next_field().await, Ok(None)) {
        return failure(StatusCode::BAD_REQUEST, "only one file is accepted").into_response();
    }
    let path = dir.join(&name);
    let temp = match tempfile::NamedTempFile::new_in(&dir) {
        Ok(t) => t,
        Err(e) => {
            return failure(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()).into_response()
        }
    };
    if let Err(e) = tokio::fs::write(temp.path(), &bytes).await {
        return failure(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()).into_response();
    }
    if let Err(e) = temp.persist(&path) {
        return failure(StatusCode::CONFLICT, &e.error.to_string()).into_response();
    }
    success(json!({"filename":name,"path":path,"bytes":bytes.len(),"uploaded_by":user}))
        .into_response()
}
async fn preview(State(app): State<App>, Path(name): Path<String>, headers: HeaderMap) -> Response {
    let user = match app.auth(&headers).await {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = valid_name(&name) {
        return failure(StatusCode::BAD_REQUEST, e).into_response();
    }
    let dir = match app
        .assets
        .directory(&app.memory_user(&user).unwrap(), app.is_owner(&user))
    {
        Ok(d) => d,
        Err(e) => return failure(StatusCode::SERVICE_UNAVAILABLE, &e).into_response(),
    };
    let path = match checked_file(&dir, &name) {
        Ok(p) => p,
        Err(_) => return failure(StatusCode::NOT_FOUND, "image not found").into_response(),
    };
    let bytes = match tokio::fs::read(path).await {
        Ok(v) if v.len() <= MAX_UPLOAD => v,
        _ => return failure(StatusCode::NOT_FOUND, "image unavailable").into_response(),
    };
    let Some(mime) = image_mime(&bytes) else {
        return failure(StatusCode::BAD_REQUEST, "unsupported preview image").into_response();
    };
    (
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "private, no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response()
}
async fn download(State(app): State<App>, Path(token): Path<String>) -> Response {
    let path = {
        let all = match app.assets.downloads.lock() {
            Ok(a) => a,
            Err(_) => {
                return failure(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "download ledger unavailable",
                )
                .into_response()
            }
        };
        all.get(&token)
            .filter(|v| v.until > Instant::now())
            .map(|v| v.path.clone())
    };
    let Some(path) = path else {
        return failure(StatusCode::NOT_FOUND, "download expired or missing").into_response();
    };
    // Stream files through tower rather than allocating an arbitrary local file.
    use tower::ServiceExt;
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let encoded: String = filename
        .as_bytes()
        .iter()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_') {
                (*b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    match tower_http::services::ServeFile::new(path)
        .oneshot(axum::http::Request::new(Body::empty()))
        .await
    {
        Ok(response) => {
            let mut r = response.into_response();
            r.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                format!("attachment; filename*=UTF-8''{encoded}")
                    .parse()
                    .expect("ASCII encoded filename"),
            );
            r.headers_mut()
                .insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
            r.headers_mut()
                .insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
            r
        }
        Err(never) => match never {},
    }
}
async fn voice_config(State(app): State<App>, headers: HeaderMap) -> Reply {
    if let Err(e) = app.owner_auth(&headers).await {
        return e;
    }
    success(
        json!({"stt_provider":app.assets.voice.provider,"silence_seconds":app.assets.voice.silence,"max_recording_seconds":300,"max_recording_bytes":20*1024*1024}),
    )
}
async fn speech(app: App, headers: HeaderMap, mut multipart: Multipart, activity: bool) -> Reply {
    if let Err(e) = app.owner_auth(&headers).await {
        return e;
    }
    let Some(url) = &app.assets.voice.whisper_url else {
        return failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "native Whisper endpoint is not configured",
        );
    };
    let limit = if activity {
        2 * 1024 * 1024
    } else {
        20 * 1024 * 1024
    };
    let field = match multipart.next_field().await {
        Ok(Some(f)) if f.name() == Some("file") => f,
        _ => return failure(StatusCode::BAD_REQUEST, "WAV file required"),
    };
    let bytes = match field.bytes().await {
        Ok(b) if b.len() <= limit => b,
        _ => return failure(StatusCode::PAYLOAD_TOO_LARGE, "recording too large"),
    };
    if !bytes.starts_with(b"RIFF") || bytes.get(8..12) != Some(b"WAVE") {
        return failure(StatusCode::UNPROCESSABLE_ENTITY, "WAV recording required");
    }
    let _guard = app.assets.speech_gate.lock().await;
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
    {
        Ok(c) => c,
        Err(e) => return failure(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
    };
    let form = reqwest::multipart::Form::new()
        .part(
            "file",
            reqwest::multipart::Part::bytes(bytes.to_vec()).file_name("voice.wav"),
        )
        .text("response_format", "verbose_json")
        .text("vad", "true")
        .text("no_language_probabilities", "true")
        .text("language", "auto");
    let response = match client.post(url).multipart(form).send().await {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            return failure(
                StatusCode::BAD_GATEWAY,
                &format!("native Whisper HTTP {}", r.status()),
            )
        }
        Err(e) => return failure(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    let mut response = response;
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if bytes.len() + chunk.len() > 1024 * 1024 {
                    return failure(StatusCode::BAD_GATEWAY, "Whisper response exceeds 1 MiB");
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => {
                return failure(
                    StatusCode::BAD_GATEWAY,
                    &format!("Whisper response read: {e}"),
                )
            }
        }
    }
    let v: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            return failure(
                StatusCode::BAD_GATEWAY,
                &format!("invalid Whisper JSON: {e}"),
            )
        }
    };
    if activity {
        let Some(segments) = v["segments"].as_array() else {
            return failure(StatusCode::BAD_GATEWAY, "Whisper verbose segments missing");
        };
        if segments.is_empty() {
            return success(json!({"speech_start_seconds":null,"speech_end_seconds":null}));
        }
        let mut first = f64::MAX;
        let mut last: f64 = 0.0;
        for s in segments {
            let (Some(start), Some(end)) = (s["start"].as_f64(), s["end"].as_f64()) else {
                return failure(StatusCode::BAD_GATEWAY, "Whisper segment bounds missing");
            };
            if start < 0.0 || end <= start {
                return failure(StatusCode::BAD_GATEWAY, "invalid Whisper segment bounds");
            }
            first = first.min(start);
            last = last.max(end);
        }
        success(json!({"speech_start_seconds":first,"speech_end_seconds":last}))
    } else {
        match v["text"].as_str().filter(|s| !s.trim().is_empty()) {
            Some(text) => success(json!({"text":text.trim()})),
            None => failure(StatusCode::UNPROCESSABLE_ENTITY, "insufficient_speech"),
        }
    }
}
async fn transcribe(State(app): State<App>, headers: HeaderMap, m: Multipart) -> Reply {
    speech(app, headers, m, false).await
}
async fn activity(State(app): State<App>, headers: HeaderMap, m: Multipart) -> Reply {
    speech(app, headers, m, true).await
}
pub fn routes() -> Router<App> {
    Router::new()
        .route("/upload", post(upload))
        .route("/uploads/image/{name}", get(preview))
        .route("/download/{token}", get(download))
        .route("/voice/config", get(voice_config))
        .route("/voice/transcribe", post(transcribe))
        .route("/voice/activity", post(activity))
        .layer(DefaultBodyLimit::max(MAX_UPLOAD + 65536))
}
pub fn register_download(registry: &mut Registry, assets: Arc<Assets>) -> Result<(), String> {
    registry.register(Tool{schema:ToolSchema{name:"file_download_link".into(),description:"Create a one-hour secret host file download link. Present markdown_link in the final answer.".into(),parameters:json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false})},timeout:Duration::from_secs(15),invoke:Arc::new(move|args|{let assets=assets.clone();Box::pin(async move{assets.link(args["path"].as_str().ok_or("path required")?)})})})
}
