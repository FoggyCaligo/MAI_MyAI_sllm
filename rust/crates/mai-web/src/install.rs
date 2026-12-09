//! Native SHA-pinned assets. Downloads are verified before atomic installation;
//! runtime updates preserve a complete backup and never touch GGUFs or user DBs.
use crate::configuration::RawSettings;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tokio::io::AsyncWriteExt;
#[derive(Clone, Serialize, Deserialize)]
pub struct Asset {
    pub url: String,
    pub sha256: String,
}
impl Asset {
    pub fn validate(&self) -> Result<reqwest::Url, String> {
        let u = reqwest::Url::parse(&self.url).map_err(|_| "invalid asset URL")?;
        if u.scheme() != "https"
            || u.host_str().is_none()
            || !u.username().is_empty()
            || u.password().is_some()
            || u.fragment().is_some()
            || self.sha256.len() != 64
            || !self.sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("asset requires HTTPS and an independently pinned SHA-256".into());
        }
        Ok(u)
    }
}
#[derive(Serialize, Deserialize)]
struct Manifest {
    schema_version: u32,
    llamacpp: Asset,
}
fn http() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::limited(5))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(3600))
        .user_agent("MAI-native-installer/1")
        .build()
        .map_err(|e| e.to_string())
}
fn sha(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    Ok(format!("{:x}", digest.finalize()))
}
fn atomic_json(path: &Path, value: &impl Serialize, overwrite: bool) -> Result<(), String> {
    let parent = path.parent().ok_or("manifest parent missing")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    file.write_all(&serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    file.as_file().sync_all().map_err(|e| e.to_string())?;
    if overwrite {
        file.persist(path).map_err(|e| e.to_string())?;
    } else {
        file.persist_noclobber(path).map_err(|e| e.to_string())?;
    }
    Ok(())
}
pub fn selected_release(releases: &Value, windows: bool) -> Result<Option<Asset>, String> {
    let rows = releases
        .as_array()
        .ok_or("release listing must be an array")?;
    let pattern = regex::Regex::new(if windows {
        r"^llama-.*-bin-win-vulkan-x64\.zip$"
    } else {
        r"^llama-.*-bin-ubuntu-vulkan-x64\.tar\.gz$"
    })
    .unwrap();
    for release in rows {
        if release["draft"] == true {
            continue;
        }
        let assets = release["assets"]
            .as_array()
            .ok_or("release assets missing")?;
        let matches = assets
            .iter()
            .filter(|a| a["name"].as_str().is_some_and(|n| pattern.is_match(n)))
            .collect::<Vec<_>>();
        if matches.len() > 1 {
            return Err("ambiguous official Vulkan runtime assets".into());
        }
        let Some(asset) = matches.first() else {
            continue;
        };
        let Some(hash) = asset["digest"]
            .as_str()
            .and_then(|s| s.strip_prefix("sha256:"))
        else {
            continue;
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let asset = Asset {
            url: asset["browser_download_url"]
                .as_str()
                .ok_or("release download URL missing")?
                .into(),
            sha256: hash.into(),
        };
        let url = asset.validate()?;
        if url.host_str() != Some("github.com")
            || !url
                .path()
                .starts_with("/ggml-org/llama.cpp/releases/download/")
        {
            return Err("unexpected official runtime download URL".into());
        }
        return Ok(Some(asset));
    }
    Ok(None)
}
async fn resolve(settings: &RawSettings) -> Result<Asset, String> {
    if !cfg!(any(target_os = "windows", target_os = "linux")) || std::env::consts::ARCH != "x86_64"
    {
        return Err("official native Vulkan installer supports Windows/Linux x86_64".into());
    }
    let client = http()?;
    for page in 1..=3 {
        let mut request = client
            .get(format!(
                "https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=100&page={page}"
            ))
            .header("accept", "application/vnd.github+json");
        if let Some(token) = settings.values.get("GITHUB_TOKEN") {
            request = request.bearer_auth(token);
        }
        let mut response = request
            .send()
            .await
            .map_err(|_| "official release metadata request failed")?;
        if !response.status().is_success() {
            return Err(format!(
                "official release metadata HTTP {}",
                response.status()
            ));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "release metadata interrupted")?
        {
            if bytes.len() + chunk.len() > 16 * 1024 * 1024 {
                return Err("release metadata exceeds limit".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| "invalid official release metadata")?;
        if let Some(asset) = selected_release(&value, cfg!(windows))? {
            return Ok(asset);
        }
        if value.as_array().ok_or("invalid release listing")?.len() < 100 {
            break;
        }
    }
    Err("no official Vulkan asset with a publisher SHA-256 was found".into())
}
async fn download(
    asset: &Asset,
    destination: &Path,
    max: u64,
    hf_token: Option<&str>,
) -> Result<(), String> {
    let url = asset.validate()?;
    if destination.exists() {
        if destination.is_file() && sha(destination)?.eq_ignore_ascii_case(&asset.sha256) {
            return Ok(());
        }
        return Err("existing asset failed its pinned hash and was preserved".into());
    }
    let parent = destination.parent().ok_or("asset directory missing")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let temporary = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    let mut output =
        tokio::fs::File::from_std(temporary.as_file().try_clone().map_err(|e| e.to_string())?);
    let mut request = http()?.get(url.clone());
    if url.host_str() == Some("huggingface.co") {
        if let Some(token) = hf_token {
            request = request.bearer_auth(token);
        }
    }
    let mut response = request
        .send()
        .await
        .map_err(|_| "asset download request failed")?;
    if !response.status().is_success() {
        return Err(format!("asset download HTTP {}", response.status()));
    }
    let mut digest = Sha256::new();
    let mut length = 0u64;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "asset download interrupted")?
    {
        length = length
            .checked_add(chunk.len() as u64)
            .ok_or("asset length overflow")?;
        if length > max {
            return Err("asset exceeds installation size limit".into());
        }
        digest.update(&chunk);
        output.write_all(&chunk).await.map_err(|e| e.to_string())?;
    }
    output.sync_all().await.map_err(|e| e.to_string())?;
    drop(output);
    if !format!("{:x}", digest.finalize()).eq_ignore_ascii_case(&asset.sha256) {
        return Err("downloaded asset SHA-256 does not match the pinned publisher digest".into());
    }
    temporary
        .persist_noclobber(destination)
        .map_err(|e| e.to_string())?;
    Ok(())
}
fn relative(path: &Path) -> Result<PathBuf, String> {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(p) => {
                let text = p.to_str().ok_or("archive path must be Unicode")?;
                if text.contains(['\\', ':', '\0']) {
                    return Err("unsupported archive path".into());
                }
                result.push(p);
            }
            _ => return Err("archive path escapes installation directory".into()),
        }
    }
    Ok(result)
}
fn link_target(path: &Path, target: &Path, hard: bool) -> Result<PathBuf, String> {
    let mut result = if hard {
        PathBuf::new()
    } else {
        path.parent().unwrap_or(Path::new("")).to_path_buf()
    };
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !result.pop() {
                    return Err("archive link escapes installation directory".into());
                }
            }
            Component::Normal(p) => {
                let s = p.to_str().ok_or("invalid archive link")?;
                if s.contains(['\\', ':']) {
                    return Err("invalid archive link".into());
                }
                result.push(p)
            }
            _ => return Err("absolute archive link is forbidden".into()),
        }
    }
    Ok(result)
}
fn write_entry(
    mut input: impl Read,
    root: &Path,
    path: &Path,
    size: u64,
    mode: u32,
    budget: &mut u64,
) -> Result<(), String> {
    let path = relative(path)?;
    if path.as_os_str().is_empty() {
        return Err("archive file path is empty".into());
    }
    *budget = budget
        .checked_add(size)
        .filter(|n| *n <= 4 * 1024 * 1024 * 1024)
        .ok_or("runtime archive exceeds 4 GiB unpacked")?;
    let destination = root.join(path);
    std::fs::create_dir_all(destination.parent().unwrap()).map_err(|e| e.to_string())?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&destination)
        .map_err(|e| e.to_string())?;
    let n =
        std::io::copy(&mut input.by_ref().take(size + 1), &mut file).map_err(|e| e.to_string())?;
    if n != size {
        return Err("archive member length mismatch".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(())
}
fn unpack(archive: &Path, destination: &Path) -> Result<(), String> {
    let mut budget = 0;
    let mut links = BTreeMap::new();
    let mut names = BTreeSet::new();
    if archive.extension().is_some_and(|s| s == "zip") {
        let mut zip = zip::ZipArchive::new(File::open(archive).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        if zip.len() > 20000 {
            return Err("runtime archive contains too many entries".into());
        }
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i).map_err(|e| e.to_string())?;
            let path = relative(Path::new(entry.name()))?;
            if entry.is_dir() {
                std::fs::create_dir_all(destination.join(&path)).map_err(|e| e.to_string())?;
                continue;
            }
            if !names.insert(path.clone()) {
                return Err("duplicate runtime archive member".into());
            }
            let mode = entry.unix_mode().unwrap_or(0o755);
            if mode & 0o170000 == 0o120000 {
                if entry.size() > 4096 {
                    return Err("runtime archive link target exceeds limit".into());
                }
                let mut target = String::new();
                entry
                    .take(4096)
                    .read_to_string(&mut target)
                    .map_err(|e| e.to_string())?;
                links.insert(path.clone(), link_target(&path, Path::new(&target), false)?);
            } else {
                if !matches!(mode & 0o170000, 0 | 0o100000) {
                    return Err("unsupported special runtime archive member".into());
                }
                let size = entry.size();
                write_entry(&mut entry, destination, &path, size, mode, &mut budget)?;
            }
        }
    } else {
        let file = flate2::read::GzDecoder::new(File::open(archive).map_err(|e| e.to_string())?);
        let mut tar = tar::Archive::new(file);
        for (count, entry) in tar.entries().map_err(|e| e.to_string())?.enumerate() {
            if count >= 20000 {
                return Err("runtime archive contains too many entries".into());
            }
            let mut entry = entry.map_err(|e| e.to_string())?;
            let path = relative(&entry.path().map_err(|e| e.to_string())?)?;
            let kind = entry.header().entry_type();
            if kind.is_dir() {
                std::fs::create_dir_all(destination.join(&path)).map_err(|e| e.to_string())?;
                continue;
            }
            if !names.insert(path.clone()) {
                return Err("duplicate runtime archive member".into());
            }
            if kind.is_file() {
                let size = entry.size();
                let mode = entry.header().mode().map_err(|e| e.to_string())?;
                write_entry(&mut entry, destination, &path, size, mode, &mut budget)?;
            } else if kind.is_symlink() || kind.is_hard_link() {
                let target = entry
                    .link_name()
                    .map_err(|e| e.to_string())?
                    .ok_or("archive link target missing")?;
                links.insert(
                    path.clone(),
                    link_target(&path, &target, kind.is_hard_link())?,
                );
            } else {
                return Err("unsupported special runtime archive member".into());
            }
        }
    }
    // Materialize only links that resolve to extracted regular files. This also
    // works on Windows without symlink privileges and rejects cycles/escapes.
    while !links.is_empty() {
        let mut progress = false;
        for (path, target) in links.clone() {
            let source = destination.join(&target);
            if source.is_file() {
                let output = destination.join(&path);
                std::fs::create_dir_all(output.parent().unwrap()).map_err(|e| e.to_string())?;
                let mut input = File::open(source).map_err(|e| e.to_string())?;
                budget = budget
                    .checked_add(input.metadata().map_err(|e| e.to_string())?.len())
                    .filter(|n| *n <= 4 * 1024 * 1024 * 1024)
                    .ok_or("materialized runtime links exceed 4 GiB unpacked")?;
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(output)
                    .map_err(|e| e.to_string())?;
                std::io::copy(&mut input, &mut file).map_err(|e| e.to_string())?;
                file.set_permissions(input.metadata().map_err(|e| e.to_string())?.permissions())
                    .map_err(|e| e.to_string())?;
                links.remove(&path);
                progress = true;
            }
        }
        if !progress {
            return Err(
                "runtime archive links are cyclic or point to missing/non-file members".into(),
            );
        }
    }
    Ok(())
}
fn copy_tree(source: &Path, target: &Path) -> Result<(), String> {
    std::fs::create_dir_all(target).map_err(|e| e.to_string())?;
    for entry in std::fs::read_dir(source).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        let destination = target.join(path.file_name().unwrap());
        let kind = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if kind.file_type().is_symlink() {
            return Err("unexpected extracted runtime symlink".into());
        }
        if kind.is_dir() {
            copy_tree(&path, &destination)?;
        } else if kind.is_file() {
            std::fs::copy(&path, destination).map_err(|e| e.to_string())?;
        } else {
            return Err("unsupported extracted runtime file".into());
        }
    }
    Ok(())
}
fn binaries(
    root: &Path,
    filename: &str,
    out: &mut Vec<PathBuf>,
    depth: usize,
) -> Result<(), String> {
    if depth > 16 {
        return Err("runtime archive directory depth exceeds limit".into());
    }
    for entry in std::fs::read_dir(root).map_err(|e| e.to_string())? {
        let p = entry.map_err(|e| e.to_string())?.path();
        if p.is_dir() {
            binaries(&p, filename, out, depth + 1)?;
        } else if p.file_name().is_some_and(|n| n == filename) {
            out.push(p);
        }
    }
    Ok(())
}
pub fn install_archive(
    archive: &Path,
    asset: &Asset,
    runtime: &Path,
    windows: bool,
    replace: bool,
) -> Result<Option<PathBuf>, String> {
    asset.validate()?;
    if !sha(archive)?.eq_ignore_ascii_case(&asset.sha256) {
        return Err("cached runtime failed its pinned SHA-256".into());
    }
    if runtime.is_symlink() {
        return Err("managed runtime directory cannot be a symlink".into());
    }
    if runtime.exists() && !replace {
        return Err("existing runtime was preserved; use update-runtime explicitly".into());
    }
    let parent = runtime.parent().ok_or("runtime directory parent missing")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let temporary = tempfile::tempdir_in(parent).map_err(|e| e.to_string())?;
    let extracted = temporary.path().join("extract");
    std::fs::create_dir(&extracted).map_err(|e| e.to_string())?;
    unpack(archive, &extracted)?;
    let filename = if windows {
        "llama-server.exe"
    } else {
        "llama-server"
    };
    let mut found = Vec::new();
    binaries(&extracted, filename, &mut found, 0)?;
    if found.len() != 1 {
        return Err("runtime archive must contain exactly one llama-server executable".into());
    }
    let prepared = temporary.path().join("ready");
    let bin = found[0].parent().unwrap();
    if windows {
        copy_tree(bin, &prepared)?;
    } else if bin.file_name().is_some_and(|n| n == "bin") {
        copy_tree(
            bin.parent().ok_or("runtime package parent missing")?,
            &prepared,
        )?;
    } else {
        copy_tree(bin, &prepared.join("bin"))?;
    }
    atomic_json(
        &prepared.join(".mai-portable-source.json"),
        &json!({"url":asset.url,"sha256":asset.sha256,"executable":if windows{"llama-server.exe"}else{"bin/llama-server"}}),
        false,
    )?;
    let backup = parent.join(format!("llamacpp-backup-{}", uuid::Uuid::new_v4()));
    if runtime.exists() {
        std::fs::rename(runtime, &backup).map_err(|e| e.to_string())?;
    }
    if let Err(error) = std::fs::rename(&prepared, runtime) {
        if backup.exists() {
            std::fs::rename(&backup, runtime).map_err(|rollback| {
                format!(
                    "runtime install failed: {error}; rollback failed: {rollback}; backup {}",
                    backup.display()
                )
            })?;
        }
        return Err(error.to_string());
    }
    Ok(backup.exists().then_some(backup))
}
fn manifest_path(settings: &RawSettings) -> PathBuf {
    settings.base.join(if cfg!(windows) {
        "portable/portable-sources.json"
    } else {
        "portable/portable-sources-linux.json"
    })
}
pub async fn resolve_manifest(settings: &RawSettings) -> Result<(), String> {
    let asset = resolve(settings).await?;
    atomic_json(
        &manifest_path(settings),
        &Manifest {
            schema_version: 1,
            llamacpp: asset,
        },
        false,
    )
}
fn offline(settings: &RawSettings) -> Result<Vec<File>, String> {
    let mut guards = Vec::new();
    for path in [
        settings.root.join("MAI_MEMORY/rust-manager.lock"),
        settings.data_dir()?.join("rust-web.lock"),
        settings.data_dir()?.join("rust-llama.lock"),
    ] {
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        file.try_lock_exclusive()
            .map_err(|_| "stop MAI before installing or updating its runtime")?;
        guards.push(file);
    }
    let host = reqwest::Url::parse(&settings.get("LLAMACPP_HOST", "http://127.0.0.1:8080"))
        .map_err(|_| "invalid llama.cpp URL")?;
    if host.host_str() != Some("127.0.0.1") || host.scheme() != "http" {
        return Err("native runtime installation requires the managed loopback layout".into());
    }
    let port = host.port().ok_or("managed runtime port missing")?;
    for port in [port, port.checked_add(1).ok_or("invalid runtime port")?] {
        let listener = std::net::TcpListener::bind(("127.0.0.1", port))
            .map_err(|_| "llama.cpp port is occupied; stop its owner before installation")?;
        drop(listener);
    }
    Ok(guards)
}
pub async fn install_runtime(settings: &RawSettings, update: bool) -> Result<(), String> {
    let _offline = offline(settings)?;
    if settings.values.contains_key("MAI_RUST_LLAMA_SERVER") {
        let path = settings.path("MAI_RUST_LLAMA_SERVER", "");
        if !update && path.is_file() {
            println!(
                "설정된 llama-server를 그대로 사용합니다: {}",
                path.display()
            );
            return Ok(());
        }
        return Err(
            "custom MAI_RUST_LLAMA_SERVER is not replaced by the portable installer".into(),
        );
    }
    let runtime = settings.base.join("portable/portable-runtimes/llamacpp");
    let executable = runtime.join(if cfg!(windows) {
        "llama-server.exe"
    } else {
        "bin/llama-server"
    });
    if !update && executable.is_file() {
        println!("기존 llama-server를 유지합니다: {}", executable.display());
        return Ok(());
    }
    let path = manifest_path(settings);
    let asset = if update || !path.exists() {
        resolve(settings).await?
    } else {
        let value: Manifest =
            serde_json::from_slice(&std::fs::read(&path).map_err(|e| e.to_string())?)
                .map_err(|_| "invalid pinned runtime manifest")?;
        if value.schema_version != 1 {
            return Err("unsupported runtime manifest".into());
        }
        value.llamacpp
    };
    let url = asset.validate()?;
    let suffix = if url.path().ends_with(".zip") {
        "zip"
    } else if url.path().ends_with(".tar.gz") {
        "tar.gz"
    } else {
        return Err("unsupported runtime archive format".into());
    };
    let cache = settings
        .base
        .join("portable/portable-downloads")
        .join(format!("{}.{}", asset.sha256.to_ascii_lowercase(), suffix));
    println!("llama.cpp 자산을 내려받고 SHA-256을 확인합니다.");
    download(&asset, &cache, 2 * 1024 * 1024 * 1024, None).await?;
    let mut manifest = if path.exists() {
        serde_json::from_slice::<Value>(&std::fs::read(&path).map_err(|e| e.to_string())?)
            .map_err(|_| "invalid existing runtime manifest")?
    } else {
        json!({"schema_version":1})
    };
    if !manifest.is_object() || manifest["schema_version"] != 1 {
        return Err("unsupported runtime manifest; existing files preserved".into());
    }
    manifest["llamacpp"] = serde_json::to_value(&asset).map_err(|e| e.to_string())?;
    if update && executable.is_file() {
        prevent_downgrade(&executable, &asset).await?;
    }
    let backup = install_archive(&cache, &asset, &runtime, cfg!(windows), update)?;
    if let Err(error) = atomic_json(&path, &manifest, true) {
        let failed = runtime
            .parent()
            .unwrap()
            .join(format!("llamacpp-unpublished-{}", uuid::Uuid::new_v4()));
        std::fs::rename(&runtime, &failed).map_err(|e| {
            format!("manifest update failed: {error}; cannot preserve new runtime separately: {e}")
        })?;
        if let Some(backup) = backup {
            std::fs::rename(&backup, &runtime).map_err(|e| {
                format!("manifest update failed: {error}; runtime rollback failed: {e}")
            })?;
        }
        return Err(error);
    }
    println!("llama.cpp 설치 완료: {}", executable.display());
    if let Some(backup) = backup {
        println!("이전 런타임 백업: {}", backup.display());
    }
    Ok(())
}
#[derive(Deserialize)]
struct Model {
    directory: String,
    artifacts: Vec<ModelFile>,
}
#[derive(Deserialize)]
struct ModelFile {
    filename: String,
    url: String,
    sha256: String,
}
pub async fn install_model(settings: &RawSettings, name: &str) -> Result<(), String> {
    let _offline = offline(settings)?;
    let models: BTreeMap<String, Model> =
        serde_json::from_str(include_str!("../assets/models.json"))
            .map_err(|_| "invalid bundled model manifest")?;
    let model = models
        .get(name)
        .ok_or("supported model installers: ornith, gemma")?;
    let root = settings
        .path("LLAMACPP_GGUF_DIRECTORY", "portable/portable-models/gguf")
        .join(&model.directory);
    for file in &model.artifacts {
        let path = root.join(relative(Path::new(&file.filename))?);
        println!("모델 자산 확인/설치: {}", file.filename);
        download(
            &Asset {
                url: file.url.clone(),
                sha256: file.sha256.clone(),
            },
            &path,
            32 * 1024 * 1024 * 1024,
            settings.values.get("HF_TOKEN").map(String::as_str),
        )
        .await?;
    }
    Ok(())
}

fn build_number(output: &str) -> Result<u64, String> {
    let mut values = BTreeSet::new();
    for pattern in [
        r"(?im)\bbuild(?: number)?\s*[:=]?\s*b?(\d+)\b",
        r"(?im)^\s*version:\s*b(\d+)\s*$",
        r"(?im)\bllama\.cpp\s+(?:version\s+)?b(\d+)\b",
    ] {
        let r = regex::Regex::new(pattern).unwrap();
        for captures in r.captures_iter(output) {
            values.insert(
                captures[1]
                    .parse::<u64>()
                    .map_err(|_| "invalid installed build number")?,
            );
        }
    }
    if values.len() != 1 || values.contains(&0) {
        return Err("installed runtime did not report one unambiguous build number".into());
    }
    Ok(*values.first().unwrap())
}
async fn prevent_downgrade(executable: &Path, asset: &Asset) -> Result<(), String> {
    let url = asset.validate()?;
    let target = url
        .path_segments()
        .and_then(|mut s| s.nth(4))
        .and_then(|t| t.strip_prefix('b'))
        .and_then(|t| t.parse::<u64>().ok())
        .ok_or("release URL has no verifiable build number")?;
    let mut c = tokio::process::Command::new(executable);
    c.arg("--version")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), c.output())
        .await
        .map_err(|_| "installed runtime version timed out")?
        .map_err(|_| "installed runtime could not report its version; it was preserved")?;
    if !output.status.success() || output.stdout.len() + output.stderr.len() > 65536 {
        return Err("installed runtime version check failed; it was preserved".into());
    }
    let text = String::from_utf8([output.stdout, output.stderr].concat())
        .map_err(|_| "runtime version output is not UTF-8")?;
    if build_number(&text)? > target {
        return Err("refusing to downgrade the installed llama.cpp build".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn archive(root: &Path, name: &str, entries: &[(&str, &[u8])]) -> (PathBuf, Asset) {
        let path = root.join(name);
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        for (name, bytes) in entries {
            zip.start_file(
                *name,
                zip::write::SimpleFileOptions::default().unix_permissions(0o755),
            )
            .unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
        let asset = Asset {
            url: "https://github.com/ggml-org/llama.cpp/releases/download/b100/test.zip".into(),
            sha256: sha(&path).unwrap(),
        };
        (path, asset)
    }
    #[test]
    fn pinned_install_preserves_existing_runtime_and_update_keeps_backup() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let (first, pin) = archive(
            dir.path(),
            "first.zip",
            &[
                ("package/llama-server.exe", b"old"),
                ("package/vulkan.dll", b"dependency"),
            ],
        );
        assert!(install_archive(&first, &pin, &runtime, true, false)
            .unwrap()
            .is_none());
        let (next, pin) = archive(
            dir.path(),
            "next.zip",
            &[("package/llama-server.exe", b"new")],
        );
        assert!(install_archive(&next, &pin, &runtime, true, false).is_err());
        assert_eq!(
            std::fs::read(runtime.join("llama-server.exe")).unwrap(),
            b"old"
        );
        let backup = install_archive(&next, &pin, &runtime, true, true)
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::read(backup.join("llama-server.exe")).unwrap(),
            b"old"
        );
        assert_eq!(
            std::fs::read(backup.join("vulkan.dll")).unwrap(),
            b"dependency"
        );
        assert_eq!(
            std::fs::read(runtime.join("llama-server.exe")).unwrap(),
            b"new"
        );
        assert!(runtime.join(".mai-portable-source.json").is_file());
    }
    #[test]
    fn rejected_archives_never_replace_existing_runtime_or_escape_staging() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::write(runtime.join("keep"), b"user runtime").unwrap();
        for (i, entries) in [
            vec![
                ("../outside", b"bad".as_slice()),
                ("llama-server.exe", b"bad".as_slice()),
            ],
            vec![
                ("a/llama-server.exe", b"one".as_slice()),
                ("b/llama-server.exe", b"two".as_slice()),
            ],
            vec![("only-library.dll", b"no server".as_slice())],
        ]
        .iter()
        .enumerate()
        {
            let (path, pin) = archive(dir.path(), &format!("bad{i}.zip"), entries);
            assert!(install_archive(&path, &pin, &runtime, true, true).is_err());
            assert_eq!(
                std::fs::read(runtime.join("keep")).unwrap(),
                b"user runtime"
            );
            assert!(!dir.path().join("outside").exists());
        }
        let (path, mut pin) = archive(dir.path(), "hash.zip", &[("llama-server.exe", b"new")]);
        pin.sha256 = "0".repeat(64);
        assert!(install_archive(&path, &pin, &runtime, true, true).is_err());
        assert_eq!(
            std::fs::read(runtime.join("keep")).unwrap(),
            b"user runtime"
        );
    }
    #[test]
    fn linux_archive_keeps_lib_layout_and_materializes_internal_links() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.tar.gz");
        let compressed = flate2::write::GzEncoder::new(
            File::create(&path).unwrap(),
            flate2::Compression::default(),
        );
        let mut tar = tar::Builder::new(compressed);
        for (name, bytes) in [
            ("package/bin/llama-server", b"server".as_slice()),
            ("package/lib/libggml.so.1", b"lib".as_slice()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, name, bytes).unwrap();
        }
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        link.set_mode(0o777);
        tar.append_link(&mut link, "package/lib/libggml.so", "libggml.so.1")
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap();
        let asset = Asset {
            url: "https://example.org/runtime.tar.gz".into(),
            sha256: sha(&path).unwrap(),
        };
        let runtime = dir.path().join("runtime");
        install_archive(&path, &asset, &runtime, false, false).unwrap();
        assert_eq!(
            std::fs::read(runtime.join("bin/llama-server")).unwrap(),
            b"server"
        );
        assert_eq!(
            std::fs::read(runtime.join("lib/libggml.so")).unwrap(),
            b"lib"
        );
        assert!(!runtime.join("lib/libggml.so").is_symlink());
        assert!(link_target(Path::new("package/link"), Path::new("../../outside"), false).is_err());
        assert!(link_target(Path::new("link"), Path::new("/outside"), false).is_err());
    }
    #[test]
    fn release_selection_requires_a_unique_official_publisher_digest() {
        let good = json!({"name":"llama-b100-bin-win-vulkan-x64.zip","digest":format!("sha256:{}", "a".repeat(64)),"browser_download_url":"https://github.com/ggml-org/llama.cpp/releases/download/b100/llama-b100-bin-win-vulkan-x64.zip"});
        let mut missing = good.clone();
        missing["digest"] = Value::Null;
        let mut malformed = good.clone();
        malformed["digest"] = json!("sha256:not-a-hash");
        let rows = json!([{"assets":[missing]},{"assets":[malformed]},{"assets":[good.clone()]}]);
        assert_eq!(
            selected_release(&rows, true).unwrap().unwrap().sha256,
            "a".repeat(64)
        );
        assert!(selected_release(&json!([{"assets":[good.clone(),good.clone()]}]), true).is_err());
        let mut impostor = good;
        impostor["browser_download_url"] = json!("https://example.org/llama.zip");
        assert!(selected_release(&json!([{"assets":[impostor]}]), true).is_err());
    }
    #[test]
    fn build_numbers_and_model_pins_are_explicit() {
        assert_eq!(
            build_number("build: 100 (abc)\nversion: b100\n").unwrap(),
            100
        );
        assert!(build_number("build: 100\nbuild: 101").is_err());
        assert!(build_number("unknown version").is_err());
        let models: BTreeMap<String, Model> =
            serde_json::from_str(include_str!("../assets/models.json")).unwrap();
        assert_eq!(models.len(), 2);
        for model in models.values() {
            for file in &model.artifacts {
                relative(Path::new(&file.filename)).unwrap();
                Asset {
                    url: file.url.clone(),
                    sha256: file.sha256.clone(),
                }
                .validate()
                .unwrap();
            }
        }
    }
}
