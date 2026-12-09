//! Preserve existing remote UI endpoints while delivering native workers.
use super::*;
use axum::{body::Body, response::Response};
use tower::ServiceExt;
async fn current(State(app): State<App>, headers: HeaderMap) -> Reply {
    let owner = match app.owner_auth(&headers).await {
        Ok(u) => u,
        Err(e) => return e,
    };
    match app.remote.status(&owner, None).await {
        Ok(v) => success(v),
        Err(e) => failure(StatusCode::NOT_FOUND, &e),
    }
}
async fn status(State(app): State<App>, Path(id): Path<String>, headers: HeaderMap) -> Reply {
    let owner = match app.owner_auth(&headers).await {
        Ok(u) => u,
        Err(e) => return e,
    };
    match app.remote.status(&owner, Some(&id)).await {
        Ok(v) => success(v),
        Err(e) => failure(StatusCode::NOT_FOUND, &e),
    }
}
async fn binary(
    State(app): State<App>,
    Path((id, platform)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if app
        .remote
        .authorize_download(&id, worker_secret(&headers))
        .await
        .is_err()
    {
        return failure(StatusCode::UNAUTHORIZED, "invalid remote credentials").into_response();
    }
    let Some(path) = app
        .config
        .remote_binaries
        .get(&platform)
        .filter(|p| p.is_file())
    else {
        return failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "native worker binary is not installed for this platform",
        )
        .into_response();
    };
    match tower_http::services::ServeFile::new(path)
        .oneshot(axum::http::Request::new(Body::empty()))
        .await
    {
        Ok(r) => r.into_response(),
        Err(never) => match never {},
    }
}
async fn linux() -> Response {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        include_str!("../bootstrap/remote-agent-linux.sh"),
    )
        .into_response()
}
async fn windows() -> Response {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        include_str!("../bootstrap/remote-agent.ps1"),
    )
        .into_response()
}
pub fn routes() -> Router<App> {
    Router::new()
        .route("/remote/sessions/current", get(current))
        .route("/remote/sessions", post(create_remote_session))
        .route(
            "/remote/sessions/{id}",
            get(status).delete(revoke_owner_remote),
        )
        .route("/remote/agent/{id}/binary/{platform}", get(binary))
        .route("/static/remote-agent-linux.sh", get(linux))
        .route("/static/remote-agent.ps1", get(windows))
}
