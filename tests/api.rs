use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use ims::app;
use ims::config::Config;
use ims::queue::runner::Runner;
use ims::state::AppState;
use ims::store::db::Sqlite;

fn test_state() -> AppState {
    let db = Arc::new(Mutex::new(Sqlite::open(":memory:").unwrap()));
    let runner = Runner::new(db.clone(), Config::default());
    AppState::new(db, runner, Config::default())
}

#[tokio::test]
async fn status_returns_401_without_session() {
    let app = test_app_raw(test_state());

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn management_endpoints_require_session() {
    let app = test_app_raw(test_state());
    let payload = r#"{"models":[{"author":"Qwen","name":"AuthProbe"}],"ip":"192.0.2.1","user":"root","pass":"x"}"#;
    let cases: &[(&str, &str, Option<&str>)] = &[
        ("GET", "/api/tasks", None),
        ("POST", "/api/tasks", Some(payload)),
        ("GET", "/api/tasks/1", None),
        ("POST", "/api/tasks/1/cancel", None),
        ("DELETE", "/api/tasks/1", None),
        ("POST", "/api/tasks/prune", Some(r#"{"scope":"done"}"#)),
        ("GET", "/api/models", None),
        ("GET", "/api/models/Qwen/AuthProbe/history", None),
        ("GET", "/api/agents", None),
        ("GET", "/api/agent-tokens", None),
        ("GET", "/api/status", None),
        ("GET", "/api/events", None),
    ];
    for (method, uri, body) in cases {
        let mut b = Request::builder().method(*method).uri(*uri);
        if body.is_some() {
            b = b.header("content-type", "application/json");
        }
        let req = b
            .body(body.map(Body::from).unwrap_or_else(Body::empty))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {uri} must reject an unauthenticated caller"
        );
    }
}

/// Logout clears the session cookie with the same attributes login
/// wrote. The Path is the part that matters: a removal cookie without
/// Path=/ does not match the cookie the browser stored, so the session
/// survived a reload and the user appeared still signed in.
#[tokio::test]
async fn logout_clears_session_cookie_with_matching_path() {
    let app = test_app_raw(agent_state());

    // Login -> session cookie with Path=/ etc.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/login")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"admin","pass":"admin"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let login_header = resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .expect("login sets the session cookie")
        .to_string();
    assert!(
        login_header.to_ascii_lowercase().contains("path=/"),
        "login cookie carries Path=/: {login_header}"
    );
    let cookie = login_header.split(';').next().unwrap().to_string();

    // The session works while the cookie is presented
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/me")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Logout: 204 and a removal cookie matching login's attributes
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/logout")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let logout_header = resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .expect("logout sends a removal cookie")
        .to_string();
    let logout_lower = logout_header.to_ascii_lowercase();
    assert!(
        logout_lower.starts_with("session=;"),
        "cookie value cleared: {logout_header}"
    );
    assert!(
        logout_lower.contains("path=/"),
        "removal cookie matches login's Path=/ (the bug was a missing Path): {logout_header}"
    );
    assert!(
        logout_lower.contains("max-age=0") || logout_lower.contains("expires="),
        "removal cookie expires immediately: {logout_header}"
    );
    assert!(
        logout_lower.contains("httponly"),
        "HttpOnly kept on the removal cookie: {logout_header}"
    );
    assert!(
        logout_lower.contains("samesite=lax"),
        "SameSite kept on the removal cookie: {logout_header}"
    );

    // With the cookie gone (what the browser does once the removal
    // matches), the next request is unauthenticated
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/me")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn management_endpoints_work_after_login() {
    let st = agent_state();
    let app = test_app_raw(st);

    // Real login against the seeded admin, not an injected cookie
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/login")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"admin","pass":"admin"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|c| c.split(';').next())
        .map(|c| c.to_string())
        .expect("session cookie");

    for uri in ["/api/tasks", "/api/models", "/api/agents", "/api/status"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "GET {uri} after login");
    }

    // The stream itself is session-gated like the rest of the plane
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/events")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream"),
        "authenticated SSE stream"
    );
}

#[tokio::test]
async fn list_tasks_empty_returns_200_and_empty_array() {
    let app = test_app(test_state());

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/tasks")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&body[..], b"[]");
}

#[tokio::test]
async fn create_and_get_task_roundtrip() {
    let app = test_app(test_state());

    let payload = serde_json::json!({
        "models": [{"author": "Qwen", "name": "Qwen3-VL-2B-Instruct"}],
        "ip": "192.0.2.161",
        "user": "root",
        "pass": "secret",
        "verify_map": {}
    });

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["id"], 1);

    // list shows the created task
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/tasks")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let arr: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(arr.as_array().unwrap().len(), 1);
    assert_eq!(arr[0]["id"], 1);
    assert_eq!(arr[0]["ip"], "192.0.2.161");
    assert_eq!(arr[0]["models"][0], "Qwen/Qwen3-VL-2B-Instruct");

    // detail includes models and (empty) logs
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/tasks/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let d: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(d["id"], 1);
    assert_eq!(d["models"].as_array().unwrap().len(), 1);
    assert_eq!(d["logs"].as_array().unwrap().len(), 0);
}

/// Task JSON exposes the dispatcher that actually claimed the task:
/// null until a claim lands, set on claim, and cleared again when the
/// attempt is requeued. The `agent` field stays the submitter's routing
/// preference — the two are independent.
#[tokio::test]
async fn task_json_exposes_claimed_agent_id() {
    let st = agent_state();
    let app = test_app(st.clone());
    let id = create_probe_task(&app).await;

    // One detail round-trip helper
    async fn detail(app: axum::Router, id: i64) -> serde_json::Value {
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/tasks/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    // Unclaimed: no claimed dispatcher yet, no routing preference either
    let before = detail(app.clone(), id).await;
    assert!(
        before["agent_id"].is_null(),
        "unclaimed task has null agent_id: {before}"
    );
    assert!(before["agent"].is_null(), "no routing preference was set");

    // Claim as net-a
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/claim")
                .header("authorization", "Bearer t0")
                .header("x-ims-agent-id", "net-a")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Claimed: agent_id names the dispatcher; every other field is
    // unchanged, and `agent` still holds only the routing preference
    let claimed = detail(app.clone(), id).await;
    assert_eq!(
        claimed["agent_id"], "net-a",
        "claimed dispatcher exposed: {claimed}"
    );
    for (key, value) in before.as_object().unwrap() {
        if key == "agent_id" {
            continue;
        }
        assert_eq!(&claimed[key], value, "field {key} unchanged by the claim");
    }

    // The list row carries the same claimed agent_id
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/tasks")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let arr: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        arr[0]["agent_id"], "net-a",
        "list row exposes the claimed dispatcher"
    );

    // A failed attempt requeues the task and clears the claimed id
    let rep = serde_json::json!({"generation": 1, "seq": 1, "result": "failed"});
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/agent/tasks/{id}/report"))
                .header("authorization", "Bearer t0")
                .header("x-ims-agent-id", "net-a")
                .header("content-type", "application/json")
                .body(Body::from(rep.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let requeued = detail(app, id).await;
    assert!(
        requeued["agent_id"].is_null(),
        "requeued task clears agent_id: {requeued}"
    );
    assert_eq!(requeued["state"], "queued", "the task is back in the queue");
}
/// The task detail carries total_bytes: the sum of the task's model
/// sizes (resolved from the agent catalog at creation). The detail page
/// pairs it with the live transferred counter for remaining time.
#[tokio::test]
async fn task_detail_reports_total_bytes() {
    let app = test_app(agent_state());

    // Catalog first: sizes resolve at task creation from it
    let cat = serde_json::json!({
        "models": [
            {"author": "Qwen", "name": "M1", "size_bytes": 1000, "files": 2, "anchored": true},
            {"author": "Qwen", "name": "M2", "size_bytes": 2500, "files": 3, "anchored": false}
        ],
        "source_ok": true
    });
    let resp = app
        .clone()
        .oneshot(agent_req(
            "POST",
            "/api/agent/catalog",
            Some("t0"),
            Some(cat.to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let payload = serde_json::json!({
        "models": [{"author": "Qwen", "name": "M1"}, {"author": "Qwen", "name": "M2"}],
        "ip": "192.0.2.161",
        "user": "root",
        "pass": "secret",
        "verify_map": {}
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/tasks/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let d: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(d["total_bytes"], 3500, "sum of the task's model sizes: {d}");
}

/// Create a probe task through the API and return its id
async fn create_probe_task(app: &axum::Router) -> i64 {
    let payload = serde_json::json!({
        "models": [{"author": "Qwen", "name": "Probe"}],
        "ip": "192.0.2.161",
        "user": "root",
        "pass": "secret",
        "verify_map": {}
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    v["id"].as_i64().unwrap()
}

/// Delete removes the task row AND its child rows in one go; the detail
/// endpoint 404s afterwards.
#[tokio::test]
async fn delete_done_task_removes_children() {
    use ims::store::db::{Outcome, State};
    let st = test_state();
    let app = test_app(st.clone());
    let id = create_probe_task(&app).await;
    {
        let mut db = st.db.lock().unwrap();
        db.set_state(id, State::Done, Some(Outcome::Success), 1.0, 0, 0)
            .unwrap();
        db.append_log(id, "INFO test line").unwrap();
    }

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/tasks/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let db = st.db.lock().unwrap();
    assert!(db.get_task(id).is_none(), "task row gone");
    assert!(db.task_logs(id).is_empty(), "log rows gone");
    assert!(db.task_models(id).is_empty(), "model rows gone");
    drop(db);

    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/tasks/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::NOT_FOUND,
        "detail 404s after delete"
    );
}

/// A non-terminal task is not deletable: cancel it first.
#[tokio::test]
async fn delete_non_terminal_task_conflicts() {
    let st = test_state();
    let app = test_app(st.clone());
    let id = create_probe_task(&app).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/tasks/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert!(
        st.db.lock().unwrap().get_task(id).is_some(),
        "queued task survives"
    );
}

/// Unknown id: 404, and the message matches the read path.
#[tokio::test]
async fn delete_missing_task_not_found() {
    let app = test_app(test_state());
    let resp = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/tasks/999")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// Prune sweeps exactly the done tasks, reports the count, and leaves
/// queued work untouched; the pruned tasks' child rows go with them.
#[tokio::test]
async fn prune_removes_only_done_tasks() {
    use ims::store::db::{Outcome, State};
    let st = test_state();
    let app = test_app(st.clone());
    let a = create_probe_task(&app).await;
    let b = create_probe_task(&app).await;
    let c = create_probe_task(&app).await;
    {
        let mut db = st.db.lock().unwrap();
        db.set_state(a, State::Done, Some(Outcome::Success), 1.0, 0, 0)
            .unwrap();
        db.set_state(b, State::Done, Some(Outcome::Failed), 1.0, 0, 0)
            .unwrap();
        db.append_log(a, "INFO a").unwrap();
        db.append_log(b, "ERROR b").unwrap();
        // c stays queued
    }

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks/prune")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"scope":"done"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["deleted"], 2, "two done tasks removed: {v}");

    let db = st.db.lock().unwrap();
    assert!(
        db.get_task(a).is_none() && db.get_task(b).is_none(),
        "done tasks gone"
    );
    assert!(db.get_task(c).is_some(), "queued task survives");
    assert!(db.task_logs(a).is_empty(), "pruned log rows gone");
    assert!(db.task_models(a).is_empty(), "pruned model rows gone");
}

/// An unknown or empty scope is rejected: a typo must never sweep.
#[tokio::test]
async fn prune_rejects_unknown_scope() {
    let app = test_app(test_state());
    for body in [r#"{"scope":"all"}"#, r#"{"scope":""}"#] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/prune")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "body {body}"
        );
    }
}

// ---- Agent endpoints (token-authed claim/report/catalog) ----

/// Path traversal never enters the queue: unsafe author/name/platform
/// segments and a target_root with a `..` component are 422.
#[tokio::test]
async fn create_task_rejects_path_traversal() {
    let app = test_app(agent_state());

    let submit = |body: serde_json::Value| {
        let app = app.clone();
        async move {
            app.oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    };

    let base = |author: &str, name: &str, platform: &str, root: &str| {
        serde_json::json!({
            "models": [{"author": author, "name": name, "platform": platform}],
            "ip": "192.0.2.161",
            "user": "root",
            "pass": "secret",
            "target_root": root,
        })
    };

    for body in [
        base("..", "M", "", "/data/models"),
        base("Qwen", "../M", "", "/data/models"),
        base("Qwen", "M", "..", "/data/models"),
        base("Qwen", "M", "HuggingFace/../..", "/data/models"),
        base("", "M", "", "/data/models"),
        base("Qwen", "M", "", "/data/../etc"),
        base("Qwen", "M", "", "relative/root"),
    ] {
        let resp = submit(body.clone()).await;
        assert_eq!(
            resp.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsafe task must be rejected: {body}"
        );
    }

    // The same shape with safe values still enters the queue
    let resp = submit(base("Qwen", "M", "HuggingFace", "/data/models")).await;
    assert_eq!(resp.status(), StatusCode::CREATED);
}

/// Router with a mock ConnectInfo layer so handlers taking
/// ConnectInfo<SocketAddr> work under oneshot (no real socket).
fn base_app(st: AppState) -> axum::Router {
    use axum::extract::Request;
    use axum::middleware::Next;
    let addr: std::net::SocketAddr = "127.0.0.1:9000".parse().unwrap();
    app::router(st).layer(axum::middleware::from_fn(
        move |mut req: Request, next: Next| async move {
            req.extensions_mut()
                .insert(axum::extract::ConnectInfo(addr));
            next.run(req).await
        },
    ))
}

/// A signed session cookie for `role`, built with the app's private key.
/// Tests that are not about authentication use this instead of logging in.
fn session_cookie(st: &AppState, role: &str) -> String {
    use axum::response::IntoResponse;
    use axum_extra::extract::cookie::{Cookie, PrivateCookieJar};
    let payload = serde_json::json!({
        "id": 1,
        "name": format!("test-{role}"),
        "role": role,
    })
    .to_string();
    let jar = PrivateCookieJar::new(st.cookie_key.clone()).add(Cookie::new("session", payload));
    let resp = jar.into_response();
    resp.headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|c| c.split(';').next())
        .map(|c| c.to_string())
        .expect("session cookie")
}

/// Router that injects an admin session into every request, so tests
/// about tasks/models/agents do not repeat the login dance.
fn test_app(st: AppState) -> axum::Router {
    use axum::extract::Request;
    use axum::middleware::Next;
    let cookie = session_cookie(&st, "admin");
    base_app(st).layer(axum::middleware::from_fn(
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

/// Router without the session injection: authentication/authorization
/// tests drive it with an explicit cookie (or none).
fn test_app_raw(st: AppState) -> axum::Router {
    base_app(st)
}

fn agent_state() -> AppState {
    let db = Arc::new(Mutex::new(Sqlite::open(":memory:").unwrap()));
    db.lock()
        .unwrap()
        .seed_admin_with_password("admin")
        .expect("seed admin");
    let runner = Runner::new(db.clone(), Config::default());
    let cfg = Config {
        agent_token: Some("t0".into()),
        ..Config::default()
    };
    AppState::new(db, runner, cfg)
}

fn agent_req(method: &str, uri: &str, token: Option<&str>, body: Option<String>) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    if body.is_some() {
        b = b.header("content-type", "application/json");
    }
    b.body(body.map(Body::from).unwrap_or(Body::empty()))
        .unwrap()
}

#[tokio::test]
async fn agent_endpoints_reject_wrong_token() {
    let app = test_app(agent_state());

    // no token -> 401
    let resp = app
        .clone()
        .oneshot(agent_req("POST", "/api/agent/claim", None, None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // wrong token -> 401
    let resp = app
        .clone()
        .oneshot(agent_req("POST", "/api/agent/claim", Some("nope"), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // report and catalog are equally gated
    let resp = app
        .clone()
        .oneshot(agent_req(
            "POST",
            "/api/agent/tasks/1/report",
            Some("nope"),
            Some(r#"{"generation":1,"seq":1}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = app
        .oneshot(agent_req(
            "POST",
            "/api/agent/catalog",
            Some("nope"),
            Some(r#"{"models":[],"source_ok":true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn claim_returns_204_without_tasks() {
    let app = test_app(agent_state());

    let resp = app
        .oneshot(agent_req("POST", "/api/agent/claim", Some("t0"), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn claim_returns_payload_with_generation() {
    let st = agent_state();
    let app = test_app(st.clone());

    // Seed a task through the public API surface
    let payload = serde_json::json!({
        "models": [{"author": "Qwen", "name": "Qwen3-VL-2B-Instruct"}],
        "ip": "192.0.2.161",
        "user": "root",
        "pass": "secret",
        "verify_map": {}
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED, "create now answers 201");

    // Agent claims it
    let resp = app
        .clone()
        .oneshot(agent_req("POST", "/api/agent/claim", Some("t0"), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["id"], 1);
    assert_eq!(v["generation"], 1, "first claim hands out generation 1");
    assert_eq!(v["ip"], "192.0.2.161");
    assert_eq!(v["user"], "root");
    assert_eq!(
        v["pass"], "secret",
        "target password travels in the claim payload"
    );
    assert_eq!(v["keyless"], false);
    assert_eq!(v["models"].as_array().unwrap().len(), 1);
    assert_eq!(v["models"][0]["author"], "Qwen");
    assert_eq!(v["models"][0]["verify"], false);
    // The claim carries no repository or identity configuration: the
    // model repo root and keyless identity are the agent's own
    // environment. target_root is the ONE task-level field the claim
    // may carry: null here because this submitter did not pin one.
    for key in [
        "identity",
        "source_host",
        "source_user",
        "source_pass",
        "model_root",
    ] {
        assert!(v.get(key).is_none(), "claim must not carry {key}");
    }
    assert!(
        v["target_root"].is_null(),
        "unpinned task -> null target_root"
    );

    // Nothing left for a second agent
    let resp = app
        .clone()
        .oneshot(agent_req("POST", "/api/agent/claim", Some("t0"), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn report_conflicts_after_cancel() {
    let st = agent_state();
    let app = test_app(st.clone());

    // Seed + claim a task
    let payload = serde_json::json!({
        "models": [{"author": "Qwen", "name": "Qwen3-VL-2B-Instruct"}],
        "ip": "192.0.2.161",
        "user": "root",
        "pass": "secret",
        "verify_map": {}
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let resp = app
        .clone()
        .oneshot(agent_req("POST", "/api/agent/claim", Some("t0"), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();

    // Cancel it server-side (the user hits cancel in the UI)
    assert!(st.runner.cancel(v["id"].as_i64().unwrap()));

    // The agent's next report is a 409 conflict (C7)
    let rep = serde_json::json!({
        "generation": v["generation"],
        "seq": 1,
        "state": "transfer",
        "progress": 0.5,
    });
    let resp = app
        .oneshot(agent_req(
            "POST",
            &format!("/api/agent/tasks/{}/report", v["id"].as_i64().unwrap()),
            Some("t0"),
            Some(rep.to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn models_empty_before_agent_report() {
    let st = agent_state();
    let app = test_app(st.clone());

    // Before any agent reports a catalog, /api/models is an empty list (C13)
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
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&body[..], b"[]");

    // After a catalog report, the models appear — platform included,
    // exactly as the agent reported it
    let cat = serde_json::json!({
        "models": [{"author": "Qwen", "name": "Qwen3-VL-2B-Instruct",
                    "size_bytes": 4, "files": 2, "anchored": true,
                    "platform": "HuggingFace"}],
        "source_ok": true
    });
    let resp = app
        .clone()
        .oneshot(agent_req(
            "POST",
            "/api/agent/catalog",
            Some("t0"),
            Some(cat.to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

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
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert_eq!(v[0]["author"], "Qwen");
    assert_eq!(v[0]["anchored"], true);
    assert_eq!(
        v[0]["platform"], "HuggingFace",
        "platform reaches /api/models verbatim"
    );

    // A catalog WITHOUT the platform (older agent) still parses and
    // reports an empty platform — the field never breaks the payload
    let cat = serde_json::json!({
        "models": [{"author": "OpenBMB", "name": "MiniCPM5-1B",
                    "size_bytes": 2, "files": 1, "anchored": false}],
        "source_ok": true
    });
    let resp = app
        .clone()
        .oneshot(agent_req(
            "POST",
            "/api/agent/catalog",
            Some("t0"),
            Some(cat.to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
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
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let legacy = v
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "MiniCPM5-1B")
        .expect("legacy-payload model listed");
    assert_eq!(legacy["platform"], "", "missing platform degrades to empty");
}

#[tokio::test]
async fn stale_duplicate_report_is_200_not_cancel() {
    let st = agent_state();
    let app = test_app(st.clone());

    // Submit one task first so the claim has something to hand out
    let payload = serde_json::json!({
        "ip": "10.0.0.5",
        "user": "root",
        "pass": "secret",
        "models": [{"author": "Qwen", "name": "Qwen3-VL-2B-Instruct", "verify": true}],
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Claim it and apply one report so the task is running
    let resp = app
        .clone()
        .oneshot(agent_req("POST", "/api/agent/claim", Some("t0"), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let id = v["id"].as_i64().unwrap();

    let rep = serde_json::json!({
        "generation": v["generation"],
        "seq": 1,
        "state": "transfer",
        "progress": 0.5,
    });
    let resp = app
        .clone()
        .oneshot(agent_req(
            "POST",
            &format!("/api/agent/tasks/{id}/report"),
            Some("t0"),
            Some(rep.to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // The retried same-seq report is a dedup: 200, not a cancel 409
    let resp = app
        .oneshot(agent_req(
            "POST",
            &format!("/api/agent/tasks/{id}/report"),
            Some("t0"),
            Some(rep.to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "a duplicate report must ack 200, not read as cancelled"
    );
}

#[tokio::test]
async fn task_rows_expose_routed_agent() {
    let st = agent_state();
    let app = test_app(st.clone());

    let payload = serde_json::json!({
        "ip": "10.0.0.5",
        "user": "root",
        "pass": "secret",
        "agent": "net-a",
        "models": [{"author": "Qwen", "name": "Qwen3-VL-2B-Instruct"}],
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/tasks")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v[0]["agent"], "net-a", "routed task exposes its agent");
}

#[tokio::test]
async fn agents_endpoint_reports_registration_and_online() {
    let st = agent_state();
    let app = test_app(st.clone());

    // Two claims under one agent id register it (and bump last_seen)
    for _ in 0..2 {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/agent/claim")
                    .header("authorization", "Bearer t0")
                    .header("x-ims-agent-id", "net-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    // Log in to reach the session-guarded endpoint
    let login = serde_json::json!({"name": "admin", "pass": "admin"});
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/login")
                .header("content-type", "application/json")
                .body(Body::from(login.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|c| c.split(';').next())
        .map(|c| c.to_string())
        .expect("session cookie");

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/agents")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = v.as_array().expect("agents list");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["agent"], "net-a");
    assert_eq!(arr[0]["online"], true, "just-touched agent is online");
    assert_eq!(arr[0]["models"], 0, "no catalog reported yet");
    assert!(arr[0]["registered_at"].is_i64());
    assert!(arr[0]["last_seen"].is_i64());
}

#[tokio::test]
async fn agent_admin_endpoints_require_admin() {
    let st = agent_state();
    let app = test_app_raw(st.clone());
    let cookie = session_cookie(&st, "user");

    let cases: &[(&str, &str, Option<&str>)] = &[
        ("GET", "/api/agents", None),
        ("GET", "/api/agent-tokens", None),
        ("POST", "/api/agent-tokens", Some(r#"{"agent_id":"net-x"}"#)),
        ("POST", "/api/agent-tokens/1/revoke", None),
        ("DELETE", "/api/agent-tokens/1", None),
    ];
    for (method, uri, body) in cases {
        let mut b = Request::builder()
            .method(*method)
            .uri(*uri)
            .header("cookie", &cookie);
        if body.is_some() {
            b = b.header("content-type", "application/json");
        }
        let req = b
            .body(body.map(Body::from).unwrap_or_else(Body::empty))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {uri} must be admin-only"
        );
    }

    // The admin still reaches the same routes
    let admin = session_cookie(&st, "admin");
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/agents")
                .header("cookie", admin)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

// ---- Agent token registry auth (Task: per-agent credentials) ----

fn sha256_hex(s: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn token_from_registry_authenticates_and_binds_identity() {
    let st = agent_state();
    // Register a credential for net-a directly in the store
    {
        let mut db = st.db.lock().unwrap();
        db.insert_agent_token("net-a", &sha256_hex("ims_registrytoken"), 1700000000)
            .expect("insert token");
    }
    let app = test_app(st.clone());

    // A claim with the registry token passes the gate (204: no tasks)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/claim")
                .header("authorization", "Bearer ims_registrytoken")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::NO_CONTENT,
        "registry token authenticates"
    );

    // The agent registered under the TOKEN's identity, not a forged header:
    // the same Bearer now claims with x-ims-agent-id: net-b, the registered
    // row must still be net-a
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/claim")
                .header("authorization", "Bearer ims_registrytoken")
                .header("x-ims-agent-id", "net-b")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let rows = st.db.lock().unwrap().list_agents();
    assert!(
        rows.iter().all(|r| r.agent_id == "net-a"),
        "identity comes from the token row, not the header: {rows:?}"
    );
}

#[tokio::test]
async fn revoked_token_rejected_after_cache_hit() {
    let st = agent_state();
    {
        let mut db = st.db.lock().unwrap();
        db.insert_agent_token("net-a", &sha256_hex("ims_cachetest"), 1700000000)
            .expect("insert token");
    }
    let app = test_app(st.clone());

    let claim = |app: &axum::Router| {
        let mut b = Request::builder()
            .method("POST")
            .uri("/api/agent/claim")
            .header("authorization", "Bearer ims_cachetest");
        b = b.header("content-type", "application/json");
        let req = b.body(Body::from("{}")).unwrap();
        let app = app.clone();
        async move { app.oneshot(req).await.unwrap().status() }
    };

    // First request populates the middleware's token cache
    assert_eq!(claim(&app).await, StatusCode::NO_CONTENT);
    // Revoke straight in the store (as the revoke endpoint will) and
    // evict via the same AppState cache
    let hash = sha256_hex("ims_cachetest");
    {
        let mut db = st.db.lock().unwrap();
        let row = db.find_active_token(&hash).expect("row");
        db.revoke_agent_token(row.row_id).expect("revoke");
    }
    st.token_cache.lock().unwrap().remove(&hash);
    // The next request must be rejected even though it hit the cache before
    assert_eq!(
        claim(&app).await,
        StatusCode::UNAUTHORIZED,
        "revocation is immediate"
    );
}

#[tokio::test]
async fn global_token_ignored_when_registry_nonempty() {
    let st = agent_state();
    // agent_state() sets agent_token: Some("t0")
    {
        let mut db = st.db.lock().unwrap();
        db.insert_agent_token("net-a", &sha256_hex("ims_only"), 1700000000)
            .expect("insert token");
    }
    let app = test_app(st.clone());

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/claim")
                .header("authorization", "Bearer t0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "legacy global token stops working once real credentials exist"
    );
}

/// Full credential lifecycle over HTTP: create (plaintext shown once),
/// authenticate with it, list without secrets, revoke, then 401
#[tokio::test]
async fn token_create_list_revoke_flow() {
    let st = agent_state();
    let app = test_app(st.clone());

    // Log in as admin
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/login")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"admin","pass":"admin"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|c| c.split(';').next())
        .map(|c| c.to_string())
        .expect("session cookie");

    // Create a credential for net-a
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent-tokens")
                .header("cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"agent_id":"net-a"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED, "create returns 201");
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let created: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let token = created["token"]
        .as_str()
        .expect("plaintext token in response")
        .to_string();
    assert!(token.starts_with("ims_"), "token format: {token}");
    assert_eq!(created["agent_id"], "net-a");
    let row_id = created["row_id"].as_i64().expect("row id");

    // The fresh token authenticates an agent request immediately
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/claim")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // The list exposes no secrets: no token, no hash
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/agent-tokens")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = list.as_array().expect("array");
    assert_eq!(arr.len(), 1);
    assert!(arr[0].get("token").is_none(), "no plaintext in list");
    assert!(arr[0].get("token_hash").is_none(), "no hash in list");
    assert_eq!(arr[0]["row_id"], row_id);
    assert_eq!(arr[0]["agent_id"], "net-a");
    assert!(arr[0]["revoked_at"].is_null());

    // Revoke it
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/agent-tokens/{row_id}/revoke"))
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // The token is dead now
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/claim")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "revoked token rejected"
    );

    // Revoking again is 404 (already revoked -> no row updated)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/agent-tokens/{row_id}/revoke"))
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Unauthenticated access to the token admin endpoints is 401
    let raw = test_app_raw(st.clone());
    let resp = raw
        .oneshot(
            Request::builder()
                .uri("/api/agent-tokens")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

// ---- Revoked credential drops the agent from the registry (zombie rows) ----

/// Revoking a credential removes the agent from /api/agents and its
/// catalog from /api/models — immediately, even after a cache hit
#[tokio::test]
async fn revoked_credential_drops_agent_from_registry_and_catalog() {
    let st = agent_state();
    let app = test_app(st.clone());

    // Mint credentials: net-a (the one to revoke) plus net-b so the
    // registry stays non-empty afterwards — an empty registry would flip
    // the dispatcher back to legacy global-token mode and list everyone
    let token = "ims_zombie";
    let hash = sha256_hex(token);
    let row_id = {
        let mut db = st.db.lock().unwrap();
        db.insert_agent_token("net-a", &hash, 1700000000)
            .expect("insert net-a");
        db.insert_agent_token("net-b", &sha256_hex("ims_other"), 1700000000)
            .expect("insert net-b");
        // net-a's row id: first insert before net-b's; recover by hash lookup
        let row = db.find_active_token(&hash).expect("row for net-a");
        row.row_id
    };

    // The agent claims once (auth cache fills) and reports a catalog
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/claim")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let cat = serde_json::json!({
        "models": [{"author": "Qwen", "name": "ZombieModel", "size_bytes": 1, "files": 1, "anchored": true}],
        "source_ok": true
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/catalog")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(cat.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Sanity: registry lists net-a before the revoke
    let v = agents_json(&st).await;
    assert!(
        v.iter().any(|a| a["agent"] == "net-a"),
        "listed before revoke"
    );

    // Revoke via the admin endpoint (also evicts the auth cache entry)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/agent-tokens/{row_id}/revoke"))
                .header("cookie", admin_cookie(&st).await)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // The agent is gone from the registry even though it claimed seconds
    // ago — and, no-trace principle, its registry row is PHYSICALLY gone:
    // re-minting the same agent_id starts from a clean registration
    {
        let db = st.db.lock().unwrap();
        let rows: Vec<String> = db.list_agents().into_iter().map(|a| a.agent_id).collect();
        assert!(
            !rows.iter().any(|a| a == "net-a"),
            "row deleted, not filtered: {rows:?}"
        );
        assert_eq!(
            db.count_agent_rows(),
            0,
            "physical row gone: net-b has a credential but never registered, so no row remains"
        );
    }
    let v = agents_json(&st).await;
    assert!(
        v.iter().all(|a| a["agent"] != "net-a"),
        "revoked agent must leave the registry: {v:?}"
    );

    // And its catalog left the merged models view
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
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let models: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        models
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["name"] != "ZombieModel"),
        "revoked agent's catalog must leave /api/models: {models}"
    );
}

/// Compat mode: with an empty credential registry (global token auth),
/// agents stay listed — the filter must not blank legacy deployments
#[tokio::test]
async fn legacy_agents_stay_listed_with_empty_token_registry() {
    let st = agent_state();
    let app = test_app(st.clone());

    // No agent_tokens rows; the legacy global token (t0 from agent_state) auths
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/claim")
                .header("authorization", "Bearer t0")
                .header("x-ims-agent-id", "legacy-a")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let v = agents_json(&st).await;
    assert!(
        v.iter().any(|a| a["agent"] == "legacy-a"),
        "empty registry = legacy mode, agents must stay listed: {v:?}"
    );
}

/// Helpers for the registry tests
async fn agents_json(st: &AppState) -> Vec<serde_json::Value> {
    let app = test_app(st.clone());
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/agents")
                .header("cookie", admin_cookie(st).await)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

async fn admin_cookie(st: &AppState) -> String {
    let app = test_app(st.clone());
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/login")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"admin","pass":"admin"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    resp.headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|c| c.split(';').next())
        .map(|c| c.to_string())
        .expect("session cookie")
}
/// DELETE a credential row: revoked rows vanish, live rows refuse (409)
#[tokio::test]
async fn token_delete_only_after_revoke() {
    let st = agent_state();
    let app = test_app(st.clone());
    let cookie = admin_cookie(&st).await;

    // Mint a credential via the admin endpoint
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent-tokens")
                .header("cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"agent_id":"net-del"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let created: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let row_id = created["row_id"].as_i64().unwrap();
    let token = created["token"].as_str().unwrap().to_string();

    // Live credential: DELETE refuses with 409 (revoke first)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/agent-tokens/{row_id}"))
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CONFLICT,
        "live credential must be revoked first"
    );

    // Revoke, then DELETE succeeds and the row leaves the list
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/agent-tokens/{row_id}/revoke"))
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/agent-tokens/{row_id}"))
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Gone from the list; the token never authenticates again
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/agent-tokens")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(list
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["row_id"].as_i64() != Some(row_id)));
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/claim")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Deleting an unknown id: 404
    let resp = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/agent-tokens/9999")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// The token list rows carry the bound agent's last known IP (registry join)
#[tokio::test]
async fn token_list_rows_carry_last_ip() {
    let st = agent_state();
    let app = test_app(st.clone());
    let cookie = admin_cookie(&st).await;

    // Mint a credential for net-a and let "it" claim once from the mock
    // socket so the registry records a last_ip
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent-tokens")
                .header("cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"agent_id":"net-a"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let created: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let token = created["token"].as_str().unwrap().to_string();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/claim")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/agent-tokens")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["agent_id"] == "net-a")
        .expect("net-a credential row");
    // The mock ConnectInfo layer stamps 127.0.0.1
    assert_eq!(
        row["last_ip"], "127.0.0.1",
        "token row carries the agent's source IP"
    );
    // No secret ever rides along
    assert!(row.get("token").is_none() && row.get("token_hash").is_none());
}

/// GET /api/models/{author}/{name}/history: every task that ever
/// included this exact model, newest first; other models' tasks and
/// other models in the same task do not leak in. Session-guarded.
#[tokio::test]
async fn model_history_lists_matching_tasks_newest_first() {
    let st = agent_state();
    let app = test_app(st.clone());
    let cookie = admin_cookie(&st).await;

    use ims::store::db::{Outcome, State, TaskModel};

    fn model(author: &str, name: &str) -> TaskModel {
        TaskModel {
            author: author.into(),
            name: name.into(),
            size_bytes: 1,
            files: 1,
            anchored: true,
            verify: false,
            platform: String::new(),
        }
    }

    // task-1 (older): Qwen3-VL + an unrelated model
    // task-2 (newer): Qwen3-VL again; task-3: another model only
    let (t1, t2, t3) = {
        let mut db = st.db.lock().unwrap();
        let t1 = db.insert_task("10.0.0.1", "root", None, None).expect("t1");
        db.insert_models(
            t1,
            &[
                model("Qwen", "Qwen3-VL-2B-Instruct"),
                model("OpenBMB", "MiniCPM5-1B"),
            ],
        )
        .expect("models t1");
        db.set_state(t1, State::Done, Some(Outcome::Verified), 1.0, 1, 1)
            .expect("state t1");
        let t2 = db.insert_task("10.0.0.2", "root", None, None).expect("t2");
        db.insert_models(t2, &[model("Qwen", "Qwen3-VL-2B-Instruct")])
            .expect("models t2");
        db.set_state(t2, State::Done, Some(Outcome::Failed), 1.0, 1, 1)
            .expect("state t2");
        let t3 = db.insert_task("10.0.0.3", "root", None, None).expect("t3");
        db.insert_models(t3, &[model("Qwen", "Other-Model")])
            .expect("models t3");
        (t1, t2, t3)
    };

    // No session -> 401
    let raw = test_app_raw(st.clone());
    let resp = raw
        .oneshot(
            Request::builder()
                .uri("/api/models/Qwen/Qwen3-VL-2B-Instruct/history")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "history is session-guarded"
    );

    // With a session: exactly the two Qwen3-VL tasks, newest first
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/models/Qwen/Qwen3-VL-2B-Instruct/history")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let hist: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = hist.as_array().expect("array");
    assert_eq!(arr.len(), 2, "only the two Qwen3-VL tasks: {hist}");
    assert_eq!(arr[0]["id"], t2 as i64, "newest first");
    assert_eq!(arr[0]["ip"], "10.0.0.2");
    assert_eq!(arr[0]["state"], "done");
    assert_eq!(arr[0]["result"], "failed");
    assert!(
        arr[0]["finished_at"].is_number(),
        "done task has a finish date"
    );
    assert_eq!(arr[1]["id"], t1 as i64, "older second");
    assert_eq!(arr[1]["result"], "verified");
    assert_ne!(
        arr[0]["id"].as_i64().unwrap(),
        t3 as i64,
        "other model's task must not leak"
    );

    // Unknown model: empty array, not an error and not 404
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/models/Nobody/Never-Shipped/history")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let hist: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        hist.as_array().unwrap().len(),
        0,
        "never shipped -> empty array"
    );
}

/// Task-level target_root: submit with a pinned absolute root -> stored,
/// carried in the claim; relative path -> 422; unset -> null in claim.
#[tokio::test]
async fn task_target_root_pinned_carried_rejected_when_relative() {
    let st = agent_state();
    let app = test_app(st.clone());

    // Relative path rejected with 422 and a Chinese hint
    let bad = serde_json::json!({
        "models": [{"author": "Qwen", "name": "Rel"}],
        "ip": "192.0.2.161",
        "user": "root",
        "pass": "secret",
        "target_root": "relative/path"
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks")
                .header("content-type", "application/json")
                .body(Body::from(bad.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let e: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        e["error"].as_str().unwrap().contains("绝对路径"),
        "hint names the rule: {e}"
    );

    // Pinned absolute root accepted and persisted
    let good = serde_json::json!({
        "models": [{"author": "Qwen", "name": "Pinned"}],
        "ip": "192.0.2.161",
        "user": "root",
        "pass": "secret",
        "target_root": "/data/weights"
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks")
                .header("content-type", "application/json")
                .body(Body::from(good.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // The claim carries the pinned root verbatim
    let resp = app
        .clone()
        .oneshot(agent_req("POST", "/api/agent/claim", Some("t0"), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        v["target_root"], "/data/weights",
        "pinned root travels to the claiming agent"
    );

    // And it is the row's own value in the store
    let row_root = st.db.lock().unwrap().get_task(1).unwrap().target_root;
    assert_eq!(row_root.as_deref(), Some("/data/weights"));
}

/// The board's last_error: the failure badge explains itself. The list
/// carries the newest error-looking log line per task (batched, not
/// N+1); a task without any error line falls back to its newest line,
/// a task without logs reports null.
#[tokio::test]
async fn list_tasks_carries_last_error_reason() {
    let st = agent_state();
    let app = test_app(st.clone());

    // Task 1: fails, then logs a trivial line — the ERROR line must win
    // over the newer plain line
    // Task 2: only plain lines — newest line as-is
    // Task 3: no logs at all — null
    {
        let mut db = st.db.lock().unwrap();
        let t1 = db.insert_task("10.0.0.1", "root", None, None).unwrap();
        db.append_log(t1, "connect ok").unwrap();
        db.append_log(t1, "connect failed: password auth failed for root@10.0.0.9")
            .unwrap();
        db.append_log(t1, "attempt ended").unwrap();
        let t2 = db.insert_task("10.0.0.2", "root", None, None).unwrap();
        db.append_log(t2, "phase transfer").unwrap();
        db.append_log(t2, "rsync done").unwrap();
        let _t3 = db.insert_task("10.0.0.3", "root", None, None).unwrap();
    }

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/tasks")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let arr: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = arr.as_array().unwrap();
    assert_eq!(arr.len(), 3);

    let by_id = |id: i64| arr.iter().find(|v| v["id"] == id).unwrap().clone();
    let t1 = by_id(1);
    assert_eq!(
        t1["last_error"].as_str().unwrap(),
        "connect failed: password auth failed for root@10.0.0.9",
        "newest error-looking line beats the newer plain line"
    );
    let t2 = by_id(2);
    assert_eq!(
        t2["last_error"].as_str().unwrap(),
        "rsync done",
        "no error line -> newest plain line"
    );
    let t3 = by_id(3);
    assert!(t3["last_error"].is_null(), "no logs -> null");
}

/// Platform is part of the model identity: same author+name from two
/// platforms merge into TWO catalog rows, a task selecting both keeps
/// two task_models rows (never overwriting), the claim carries both,
/// and history separates by platform.
#[tokio::test]
async fn same_name_two_platforms_are_two_models_end_to_end() {
    let st = agent_state();
    let app = test_app(st.clone());
    let cookie = admin_cookie(&st).await;

    // Catalog with the same author+name on two platforms
    let cat = serde_json::json!({
        "models": [
            {"author": "Qwen", "name": "Twin", "size_bytes": 1, "files": 1, "anchored": false, "platform": "HuggingFace"},
            {"author": "Qwen", "name": "Twin", "size_bytes": 2, "files": 2, "anchored": false, "platform": "ModelScope"}
        ],
        "source_ok": true
    });
    let resp = app
        .clone()
        .oneshot(agent_req(
            "POST",
            "/api/agent/catalog",
            Some("t0"),
            Some(cat.to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // /api/models keeps both rows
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
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let twins: Vec<_> = v
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["name"] == "Twin")
        .collect();
    assert_eq!(twins.len(), 2, "same name on two platforms = two rows: {v}");
    let platforms: Vec<&str> = twins
        .iter()
        .map(|m| m["platform"].as_str().unwrap())
        .collect();
    assert!(platforms.contains(&"HuggingFace") && platforms.contains(&"ModelScope"));

    // A task selecting BOTH twins: two rows in task_models
    let payload = serde_json::json!({
        "ip": "10.0.0.5", "user": "root", "pass": "x",
        "models": [
            {"author": "Qwen", "name": "Twin", "platform": "HuggingFace"},
            {"author": "Qwen", "name": "Twin", "platform": "ModelScope"}
        ],
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let id: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let id = id["id"].as_i64().unwrap();
    {
        let db = st.db.lock().unwrap();
        let rows = db.task_models(id);
        assert_eq!(rows.len(), 2, "both twins stored, no overwrite");
        let platforms: Vec<&str> = rows.iter().map(|m| m.platform.as_str()).collect();
        assert!(platforms.contains(&"HuggingFace") && platforms.contains(&"ModelScope"));
    }

    // The claim carries both models with their platforms (the agent
    // addresses root/platform/author/name per twin)
    let resp = app
        .clone()
        .oneshot(agent_req("POST", "/api/agent/claim", Some("t0"), None))
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let claimed: Vec<_> = v["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["name"] == "Twin")
        .collect();
    assert_eq!(claimed.len(), 2, "claim carries both twins");
    assert!(claimed.iter().any(|m| m["platform"] == "HuggingFace"));
    assert!(claimed.iter().any(|m| m["platform"] == "ModelScope"));

    // History separates by platform (query parameter)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/models/Qwen/Twin/history?platform=HuggingFace")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1, "HuggingFace twin's history");
    // The other platform: the same task row is NOT its history
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/models/Qwen/Twin/history?platform=ModelScope")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        v.as_array().unwrap().len(),
        1,
        "ModelScope twin's history has its own task row"
    );
    // Legacy URL (no platform) = the two-level twin: none here
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/models/Qwen/Twin/history")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        v.as_array().unwrap().len(),
        0,
        "no two-level twin was dispatched"
    );
}

/// /api/models rows carry derived dispatch statistics: dispatched
/// models show count + last date; catalog models the ledger never saw
/// report 0/null. Attempt-based counting includes terminal tasks.
#[tokio::test]
async fn models_list_carries_dispatch_stats() {
    let st = agent_state();
    let app = test_app(st.clone());

    // Two catalog models; only Qwen/A was ever dispatched
    let cat = serde_json::json!({
        "models": [
            {"author": "Qwen", "name": "A", "size_bytes": 1, "files": 1, "anchored": false},
            {"author": "OpenBMB", "name": "Never", "size_bytes": 1, "files": 1, "anchored": false}
        ],
        "source_ok": true
    });
    let resp = app
        .clone()
        .oneshot(agent_req(
            "POST",
            "/api/agent/catalog",
            Some("t0"),
            Some(cat.to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // One task containing Qwen/A, driven to a terminal state
    let payload = serde_json::json!({
        "ip": "10.0.0.5", "user": "root", "pass": "x",
        "models": [{"author": "Qwen", "name": "A"}],
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let id: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let id = id["id"].as_i64().unwrap();
    {
        let mut db = st.db.lock().unwrap();
        db.set_state(
            id,
            ims::store::db::State::Done,
            Some(ims::store::db::Outcome::Success),
            1.0,
            1,
            1,
        )
        .unwrap();
    }

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = v.as_array().unwrap();
    let qa = arr
        .iter()
        .find(|m| m["name"] == "A")
        .expect("Qwen/A listed");
    let never = arr
        .iter()
        .find(|m| m["name"] == "Never")
        .expect("Never listed");
    assert_eq!(qa["dispatch_count"], 1, "dispatched once");
    assert!(
        qa["last_dispatch_at"].is_number(),
        "last date is the task's creation time"
    );
    assert_eq!(never["dispatch_count"], 0, "never dispatched -> 0");
    assert!(
        never["last_dispatch_at"].is_null(),
        "never dispatched -> null"
    );
}
