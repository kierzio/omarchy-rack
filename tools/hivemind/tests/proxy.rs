//! Proxy routes against a mock backend, over real sockets.

use axum::http::header;
use axum::routing::{get, post};
use axum::{Json, Router};
use hivemind::discovery::Backend;
use hivemind::proxy::{AppState, ClusterState, router};
use hivemind::worker::Capacity;
use serde_json::{Value, json};
use tokio::net::TcpListener;

async fn spawn(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn proxy(upstream: Option<String>) -> String {
    let state = AppState::new(ClusterState {
        local: Capacity {
            node_id: "me".into(),
            hostname: "head".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            backend: Backend::Cpu,
            gpus: vec![],
            ram_bytes: 1,
            ram_available_bytes: 1,
        },
        peers: vec![],
        plan: None,
        backend: "external".into(),
        upstream,
    })
    .unwrap();
    spawn(router(state)).await
}

fn mock() -> Router {
    Router::new()
        .route(
            "/v1/models",
            get(|| async { Json(json!({"object": "list", "data": [{"id": "mock"}]})) }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let chunk = format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    body["messages"][0]["content"]
                );
                ([(header::CONTENT_TYPE, "text/event-stream")], chunk)
            }),
        )
}

async fn chat(base: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({"messages": [{"role": "user", "content": "hi"}], "stream": true}))
        .send()
        .await
        .unwrap()
}

async fn get_json(url: String) -> Value {
    reqwest::get(url).await.unwrap().json().await.unwrap()
}

#[tokio::test]
async fn status_and_nodes_report_cluster_state() {
    let base = proxy(None).await;
    let status = get_json(format!("{base}/hivemind/status")).await;
    assert_eq!(status["local"]["hostname"], "head");
    assert!(status["plan"].is_null());
    let nodes = get_json(format!("{base}/hivemind/nodes")).await;
    assert_eq!(nodes["peers"], json!([]));
    assert_eq!(
        get_json(format!("{base}/v1/models")).await["data"],
        json!([])
    );
}

#[tokio::test]
async fn chat_streams_through_to_the_backend() {
    let base = proxy(Some(spawn(mock()).await)).await;
    let response = chat(&base).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );
    assert_eq!(
        response.text().await.unwrap(),
        "data: \"hi\"\n\ndata: [DONE]\n\n"
    );
    assert_eq!(
        get_json(format!("{base}/v1/models")).await["data"][0]["id"],
        "mock"
    );
}

#[tokio::test]
async fn missing_or_dead_backend_is_a_json_503() {
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    for upstream in [None, Some(dead)] {
        let response = chat(&proxy(upstream).await).await;
        assert_eq!(response.status(), 503);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["type"], "no_backend");
    }
}

#[tokio::test]
async fn cross_site_style_requests_are_refused() {
    let base = proxy(Some(spawn(mock()).await)).await;
    let client = reqwest::Client::new();
    let plain = client
        .post(format!("{base}/v1/chat/completions"))
        .header(header::CONTENT_TYPE, "text/plain")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(plain.status(), 415);
    let rebound = client
        .get(format!("{base}/hivemind/status"))
        .header(header::HOST, "evil.example:8090")
        .send()
        .await
        .unwrap();
    assert_eq!(rebound.status(), 403);
}
