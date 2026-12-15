//! Catalog cache keyed by agent: each agent's reported model list is
//! stored separately and `/api/models` serves the merged view.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use ims::config::Config;
use ims::queue::runner::Runner;
use ims::state::AppState;
use ims::store::db::Sqlite;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

/// A signed admin session cookie for tests that are not about auth.
fn session_cookie(st: &AppState) -> String {
    use axum::response::IntoResponse;
    use axum_extra::extract::cookie::{Cookie, PrivateCookieJar};
    let payload = serde_json::json!({"id": 1, "name": "test-admin", "role": "admin"}).to_string();
    let jar = PrivateCookieJar::new(st.cookie_key.clone()).add(Cookie::new("session", payload));
    let resp = jar.into_response();
    resp.headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|c| c.split(';').next())
        .map(|c| c.to_string())
        .expect("session cookie")
}

/// Router with a mock ConnectInfo layer (tests drive oneshot, no socket)
/// and an injected admin session for the session-gated model view.
fn app(st: AppState) -> axum::Router {
    use axum::extract::Request;
    use axum::middleware::Next;
    let addr: std::net::SocketAddr = "127.0.0.1:9000".parse().unwrap();
    let cookie = session_cookie(&st);
    ims::app::router(st)
        .layer(axum::middleware::from_fn(
            move |mut req: Request, next: Next| async move {
                req.extensions_mut()
                    .insert(axum::extract::ConnectInfo(addr));
                next.run(req).await
            },
        ))
        .layer(axum::middleware::from_fn(
            move |mut req: Request, next: Next| {
                let cookie = cookie.clone();
                async move {
                    req.headers_mut().insert(
                        "cookie",
                        axum::http::HeaderValue::from_str(&cookie).unwrap(),
                    );
                    next.run(req).await
                }
            },
        ))
}

fn state() -> AppState {
    let db = Arc::new(Mutex::new(Sqlite::open(":memory:").unwrap()));
    let runner = Runner::new(db.clone(), Config::default());
    let cfg = Config {
        agent_token: Some("t0".into()),
        ..Config::default()
    };
    AppState::new(db, runner, cfg)
}

async fn push_catalog(app: &Router, agent: &str, body: serde_json::Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/catalog")
                .header("authorization", "Bearer t0")
                .header("x-ims-agent-id", agent)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "catalog push accepted");
}

async fn list_models(app: &Router) -> serde_json::Value {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

fn model(author: &str, name: &str, size: u64) -> serde_json::Value {
    serde_json::json!({
        "author": author, "name": name,
        "size_bytes": size, "files": 2, "anchored": true
    })
}

#[tokio::test]
async fn two_agents_catalogs_merge_in_models_view() {
    let st = state();
    let app = app(st.clone());

    // net-a: its own model + a shared model (older size)
    push_catalog(
        &app,
        "net-a",
        serde_json::json!({
            "models": [model("Qwen", "Qwen3-VL-2B-Instruct", 100),
                       model("OpenBMB", "MiniCPM5-1B", 10)],
            "source_ok": true
        }),
    )
    .await;

    // net-b: its own model + the same shared model with a newer size
    push_catalog(
        &app,
        "net-b",
        serde_json::json!({
            "models": [model("Qwen", "Qwen3-VL-2B-Instruct", 200),
                       model("Meta", "Llama-3-8B", 300)],
            "source_ok": true
        }),
    )
    .await;

    let list = list_models(&app).await;
    let arr = list.as_array().unwrap();
    assert_eq!(
        arr.len(),
        3,
        "shared model dedupes, unique models keep: {list}"
    );

    let qwen: Vec<&serde_json::Value> = arr
        .iter()
        .filter(|m| m["name"] == "Qwen3-VL-2B-Instruct")
        .collect();
    assert_eq!(qwen.len(), 1, "same author/name appears once");
    assert_eq!(
        qwen[0]["size_bytes"], 200,
        "conflict resolves to the newer report"
    );

    assert!(
        arr.iter().any(|m| m["name"] == "MiniCPM5-1B"),
        "net-a unique model present"
    );
    assert!(
        arr.iter().any(|m| m["name"] == "Llama-3-8B"),
        "net-b unique model present"
    );
}

#[tokio::test]
async fn single_agent_catalog_keeps_previous_behavior() {
    let st = state();
    let app = app(st.clone());

    push_catalog(
        &app,
        "net-a",
        serde_json::json!({
            "models": [model("Qwen", "Qwen3-VL-2B-Instruct", 100)],
            "source_ok": true
        }),
    )
    .await;

    let list = list_models(&app).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["author"], "Qwen");
}

#[tokio::test]
async fn agents_without_catalog_are_silent_in_models_view() {
    let st = state();
    let app = app(st.clone());

    // net-a reports; net-b only ever claimed (registered, no catalog yet)
    push_catalog(
        &app,
        "net-a",
        serde_json::json!({"models": [model("Qwen", "Qwen3-VL-2B-Instruct", 100)], "source_ok": true}),
    )
    .await;

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/claim")
                .header("authorization", "Bearer t0")
                .header("x-ims-agent-id", "net-b")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let list = list_models(&app).await;
    assert_eq!(
        list.as_array().unwrap().len(),
        1,
        "a registered agent with no catalog contributes no stale rows"
    );
}
