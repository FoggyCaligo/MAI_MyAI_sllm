//! Shared inference gate: model mutation and every client stream share one lease.
use super::*;
use axum::{
    body::{to_bytes, Body},
    extract::{DefaultBodyLimit, OriginalUri, Request},
    http::Method,
    response::Response,
};
#[derive(Clone)]
struct Gateway {
    supervisor: Arc<ModelSupervisor>,
    upstream: String,
    client: reqwest::Client,
    lease: Arc<Mutex<()>>,
    lock_wait_timeout: Duration,
}
struct GatewayLease {
    _guard: tokio::sync::OwnedMutexGuard<()>,
    supervisor: Arc<ModelSupervisor>,
    route: String,
    acquired: Instant,
}
impl Drop for GatewayLease {
    fn drop(&mut self) {
        self.supervisor.record_safety(
            "gateway_lock_released",
            json!({
            "route":self.route,"held_seconds":self.acquired.elapsed().as_secs_f64()}),
        );
    }
}
pub async fn serve(
    listener: tokio::net::TcpListener,
    supervisor: Arc<ModelSupervisor>,
    upstream: String,
) {
    serve_with_timeout(listener, supervisor, upstream, Duration::from_secs(30)).await;
}
async fn serve_with_timeout(
    listener: tokio::net::TcpListener,
    supervisor: Arc<ModelSupervisor>,
    upstream: String,
    lock_wait_timeout: Duration,
) {
    let client = match reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(600))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("native gateway client failed: {e}");
            return;
        }
    };
    let state = Gateway {
        supervisor,
        upstream,
        client,
        lease: Arc::new(Mutex::new(())),
        lock_wait_timeout,
    };
    if let Err(e) = axum::serve(
        listener,
        Router::new()
            .fallback(proxy)
            .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
            .with_state(state),
    )
    .await
    {
        eprintln!("native gateway failed: {e}");
    }
}
async fn proxy(
    State(g): State<Gateway>,
    OriginalUri(uri): OriginalUri,
    request: Request,
) -> Response {
    let path = uri.path();
    let method = request.method().clone();
    if !((method == Method::GET && matches!(path, "/health" | "/models" | "/v1/models"))
        || (method == Method::POST
            && matches!(
                path,
                "/models/load" | "/models/unload" | "/v1/chat/completions"
            )))
    {
        return failure(StatusCode::NOT_FOUND, "unsupported inference gateway route")
            .into_response();
    }
    let lease = if method == Method::POST {
        let started = Instant::now();
        let guard =
            match tokio::time::timeout(g.lock_wait_timeout, g.lease.clone().lock_owned()).await {
                Ok(guard) => guard,
                Err(_) => {
                    let waited = started.elapsed().as_secs_f64();
                    g.supervisor.record_safety(
                        "gateway_lock_timeout",
                        json!({"route":path,"waited_seconds":waited}),
                    );
                    eprintln!(
                    "gateway model request lock timed out: route={path} waited_seconds={waited:.3}"
                );
                    return failure(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Gateway model request lock wait timed out",
                    )
                    .into_response();
                }
            };
        g.supervisor.record_safety(
            "gateway_lock_acquired",
            json!({"route":path,
            "wait_seconds":started.elapsed().as_secs_f64()}),
        );
        Some(GatewayLease {
            _guard: guard,
            supervisor: g.supervisor.clone(),
            route: path.into(),
            acquired: Instant::now(),
        })
    } else {
        None
    };
    let bytes = match to_bytes(request.into_body(), 16 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return failure(
                StatusCode::PAYLOAD_TOO_LARGE,
                "inference request exceeds 16 MiB",
            )
            .into_response()
        }
    };
    let mut model_lease = None;
    if method == Method::POST && path != "/models/unload" {
        let body: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => {
                return failure(StatusCode::BAD_REQUEST, "invalid inference JSON").into_response()
            }
        };
        let Some(model) = body["model"].as_str() else {
            return failure(StatusCode::BAD_REQUEST, "model is required").into_response();
        };
        let cancel = CancellationToken::new();
        match g.supervisor.acquire(model, &cancel).await {
            Ok(guard) => model_lease = Some(guard),
            Err(e) => return failure(StatusCode::SERVICE_UNAVAILABLE, &e).into_response(),
        }
        if path == "/models/load" {
            return success(json!({"success":true})).into_response();
        }
    }
    let response = match g
        .client
        .request(method, format!("{}{}", g.upstream, uri))
        .header("content-type", "application/json")
        .body(bytes)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return failure(StatusCode::BAD_GATEWAY, &e.to_string()).into_response(),
    };
    let status = response.status();
    let content = response.headers().get("content-type").cloned();
    // The owned lease lives until EOF or consumer cancellation, not just headers.
    let stream = futures_util::stream::unfold(
        (response, lease, model_lease),
        |(mut response, lease, model_lease)| async move {
            match response.chunk().await {
                Ok(Some(bytes)) => Some((
                    Ok::<_, std::io::Error>(bytes),
                    (response, lease, model_lease),
                )),
                Ok(None) => None,
                Err(e) => Some((
                    Err(std::io::Error::other(e)),
                    (response, lease, model_lease),
                )),
            }
        },
    );
    let mut result = Response::new(Body::from_stream(stream));
    *result.status_mut() = status;
    if let Some(content) = content {
        result.headers_mut().insert("content-type", content);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use mai_runtime::supervisor::RamProbe;
    use std::future::IntoFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::{Notify, Semaphore};
    struct Ram;
    impl RamProbe for Ram {
        fn available_bytes(&self) -> Option<u64> {
            Some(16 * 1024 * 1024 * 1024)
        }
    }
    struct Upstream {
        release: Semaphore,
        entered: Notify,
        unloaded: AtomicUsize,
    }
    async fn catalog() -> Json<Value> {
        Json(json!({"data":[{"id":"test","status":{"value":"loaded"}}]}))
    }
    async fn chat(State(up): State<Arc<Upstream>>) -> Response {
        up.entered.notify_one();
        let stream = futures_util::stream::unfold((0, up), |(n, up)| async move {
            match n {
                0 => Some((Ok::<_, std::io::Error>("data: first\n\n"), (1, up))),
                1 => {
                    up.release.acquire().await.unwrap().forget();
                    Some((Ok("data: [DONE]\n\n"), (2, up)))
                }
                _ => None,
            }
        });
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            Body::from_stream(stream),
        )
            .into_response()
    }
    async fn unload(State(up): State<Arc<Upstream>>) -> Json<Value> {
        up.unloaded.fetch_add(1, Ordering::SeqCst);
        Json(json!({"success":true}))
    }
    #[tokio::test]
    async fn lock_timeout_never_unloads_active_stream_and_disconnect_stops_monitoring() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("gpu_ram_safety.jsonl");
        let up = Arc::new(Upstream {
            release: Semaphore::new(0),
            entered: Notify::new(),
            unloaded: AtomicUsize::new(0),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(
            axum::serve(
                listener,
                Router::new()
                    .route("/models", get(catalog))
                    .route("/v1/chat/completions", post(chat))
                    .route("/models/unload", post(unload))
                    .with_state(up.clone()),
            )
            .into_future(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mut policy = Policy::new(host.clone());
        policy.telemetry_path = Some(log.clone());
        policy.sample_interval = Duration::from_millis(10);
        let supervisor = Arc::new(ModelSupervisor::new(policy, Arc::new(Ram)).unwrap());
        let gateway = tokio::spawn(serve_with_timeout(
            listener,
            supervisor,
            host,
            Duration::from_millis(100),
        ));
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let mut response = client
            .post(format!("{url}/v1/chat/completions"))
            .json(&json!({"model":"test","stream":true}))
            .send()
            .await
            .unwrap();
        response.chunk().await.unwrap().unwrap();
        let denied = client
            .post(format!("{url}/models/unload"))
            .json(&json!({"model":"test"}))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(up.unloaded.load(Ordering::SeqCst), 0);
        drop(response);
        let released = client
            .post(format!("{url}/models/unload"))
            .json(&json!({"model":"test"}))
            .send()
            .await
            .unwrap();
        assert!(released.status().is_success());
        released.bytes().await.unwrap();
        let events = || {
            std::fs::read_to_string(&log)
                .unwrap()
                .lines()
                .map(|s| serde_json::from_str::<Value>(s).unwrap())
                .collect::<Vec<_>>()
        };
        let before = events();
        assert!(before.iter().any(|v| v["event"] == "gateway_lock_timeout"));
        assert!(before.iter().any(|v| v["event"] == "inference_ram_sample"));
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            events()
                .iter()
                .filter(|v| v["event"] == "inference_ram_sample")
                .count(),
            before
                .iter()
                .filter(|v| v["event"] == "inference_ram_sample")
                .count()
        );
        gateway.abort();
        upstream.abort();
    }

    #[tokio::test]
    async fn failed_upstream_releases_lock_and_monitor_before_headers() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("gpu_ram_safety.jsonl");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(
            axum::serve(listener, Router::new().route("/models", get(catalog))).into_future(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_host = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mut policy = Policy::new(host);
        policy.telemetry_path = Some(log.clone());
        policy.sample_interval = Duration::from_millis(10);
        let supervisor = Arc::new(ModelSupervisor::new(policy, Arc::new(Ram)).unwrap());
        let gateway = tokio::spawn(serve_with_timeout(
            listener,
            supervisor,
            dead_host,
            Duration::from_millis(100),
        ));
        let client = reqwest::Client::new();
        for _ in 0..2 {
            let r = client
                .post(format!("{url}/v1/chat/completions"))
                .json(&json!({"model":"test"}))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
        }
        let before = std::fs::read_to_string(&log).unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(std::fs::read_to_string(&log).unwrap(), before);
        assert_eq!(
            before
                .lines()
                .filter(|s| serde_json::from_str::<Value>(s).unwrap()["event"]
                    == "gateway_lock_released")
                .count(),
            2
        );
        gateway.abort();
        upstream.abort();
    }
    #[tokio::test]
    async fn shared_model_mutation_waits_until_the_stream_finishes() {
        let up = Arc::new(Upstream {
            release: Semaphore::new(0),
            entered: Notify::new(),
            unloaded: AtomicUsize::new(0),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(
            axum::serve(
                listener,
                Router::new()
                    .route("/models", get(catalog))
                    .route("/v1/chat/completions", post(chat))
                    .route("/models/unload", post(unload))
                    .with_state(up.clone()),
            )
            .into_future(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_host = format!("http://{}", listener.local_addr().unwrap());
        let supervisor =
            Arc::new(ModelSupervisor::new(Policy::new(host.clone()), Arc::new(Ram)).unwrap());
        let gateway = tokio::spawn(serve(listener, supervisor, host));
        let client = reqwest::Client::new();
        let mut response = client
            .post(format!("{gateway_host}/v1/chat/completions"))
            .json(&json!({"model":"test","stream":true}))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        let prefix = response.chunk().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&prefix).contains("first"));
        let client2 = client.clone();
        let host2 = gateway_host.clone();
        let mutation = tokio::spawn(async move {
            client2
                .post(format!("{host2}/models/unload"))
                .json(&json!({"model":"test"}))
                .send()
                .await
                .unwrap()
        });
        tokio::task::yield_now().await;
        assert_eq!(up.unloaded.load(Ordering::SeqCst), 0);
        up.release.add_permits(1);
        let rest = response.text().await.unwrap();
        assert!(rest.contains("[DONE]"));
        assert!(tokio::time::timeout(Duration::from_secs(2), mutation)
            .await
            .unwrap()
            .unwrap()
            .status()
            .is_success());
        assert_eq!(up.unloaded.load(Ordering::SeqCst), 1);
        let denied = client
            .post(format!("{gateway_host}/arbitrary"))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::NOT_FOUND);
        gateway.abort();
        upstream.abort();
    }
}
