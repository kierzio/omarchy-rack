//! OpenAI-compatible HTTP proxy in front of the local or clustered `llama-server`.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use serde::Serialize;
use serde_json::json;

use crate::discovery::Peer;
use crate::planner::ModelPlan;
use crate::worker::Capacity;

const MAX_BODY: usize = 64 << 20;

#[derive(Debug, Clone, Serialize)]
pub struct ClusterState {
    pub local: Capacity,
    pub peers: Vec<Peer>,
    pub plan: Option<ModelPlan>,
    /// `external`, `planning`, `starting`, `ready` or `failed`.
    pub backend: String,
    /// `None` while there is no backend to forward to.
    pub upstream: Option<String>,
}

#[derive(Clone)]
pub struct AppState {
    cluster: Arc<RwLock<ClusterState>>,
    client: reqwest::Client,
}

impl AppState {
    pub fn new(cluster: ClusterState) -> Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            // The backend is always local; never route prompts through a proxy.
            .no_proxy()
            .build()?;
        Ok(Self {
            cluster: Arc::new(RwLock::new(cluster)),
            client,
        })
    }

    pub fn snapshot(&self) -> ClusterState {
        self.cluster
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn update(&self, f: impl FnOnce(&mut ClusterState)) {
        f(&mut self.cluster.write().unwrap_or_else(|e| e.into_inner()));
    }

    fn upstream(&self) -> Option<String> {
        self.cluster
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .upstream
            .clone()
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/hivemind/status", get(status))
        .route("/hivemind/nodes", get(nodes))
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(axum::middleware::from_fn(require_local_host))
        .with_state(state)
}

/// Rejects DNS-rebinding requests: the `Host` must name the loopback interface.
async fn require_local_host(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let ok = match request.headers().get(header::HOST) {
        None => true,
        Some(value) => value.to_str().is_ok_and(|host| {
            let name = match host.rsplit_once(':') {
                Some((name, port)) if port.parse::<u16>().is_ok() => name,
                _ => host,
            };
            matches!(name, "localhost" | "127.0.0.1" | "[::1]")
        }),
    };
    if ok {
        next.run(request).await
    } else {
        error(
            StatusCode::FORBIDDEN,
            "forbidden_host",
            "Host must be a loopback address",
        )
    }
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({"error": {"message": message, "type": code, "code": status.as_u16()}})),
    )
        .into_response()
}

fn no_backend() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "no_backend",
        "no llama-server backend is running; start one or run `hivemind serve --model <path>`",
    )
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({"status": "ok", "backend": state.snapshot().backend}))
}

async fn status(State(state): State<AppState>) -> Json<ClusterState> {
    Json(state.snapshot())
}

async fn nodes(State(state): State<AppState>) -> Json<serde_json::Value> {
    let s = state.snapshot();
    let active = s.plan.as_ref().map(ModelPlan::peer_ids).unwrap_or_default();
    let peers: Vec<_> = s
        .peers
        .iter()
        .map(|p| {
            let mut v = json!(p);
            v["in_plan"] = json!(active.contains(&p.beacon.node_id));
            v
        })
        .collect();
    Json(json!({"local": s.local, "peers": peers}))
}

/// Forwards to the backend, streaming the response body through unchanged.
async fn forward(state: &AppState, path: &str, body: Option<Bytes>) -> Option<Response> {
    let url = format!("{}{path}", state.upstream()?.trim_end_matches('/'));
    let request = match body {
        Some(b) => state
            .client
            .post(url)
            .header(header::CONTENT_TYPE, "application/json")
            .body(b),
        None => state.client.get(url).timeout(Duration::from_secs(5)),
    };
    let upstream = request.send().await.ok()?;
    let mut response = Response::builder().status(upstream.status());
    for name in [
        header::CONTENT_TYPE,
        header::CACHE_CONTROL,
        header::RETRY_AFTER,
    ] {
        if let Some(v) = upstream.headers().get(&name) {
            response = response.header(name, v);
        }
    }
    response
        .body(Body::from_stream(upstream.bytes_stream()))
        .ok()
}

async fn models(State(state): State<AppState>) -> Response {
    if let Some(r) = forward(&state, "/v1/models", None).await
        && r.status().is_success()
    {
        return r;
    }
    // Without a backend, list the model that is planned (if any).
    let data: Vec<_> = state
        .snapshot()
        .plan
        .iter()
        .filter_map(|p| p.model.path.file_name()?.to_str())
        .map(|id| json!({"id": id, "object": "model", "owned_by": "hivemind"}))
        .collect();
    Json(json!({"object": "list", "data": data})).into_response()
}

async fn chat(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"))
        });
    if !is_json {
        // Also stops cross-site "simple requests" from web pages.
        return error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "invalid_request_error",
            "Content-Type must be application/json",
        );
    }
    forward(&state, "/v1/chat/completions", Some(body))
        .await
        .unwrap_or_else(no_backend)
}
