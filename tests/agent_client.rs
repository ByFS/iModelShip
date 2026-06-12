//! HTTP client the agent uses to reach the dispatcher: claim, report,
//! catalog push. Verified against an in-process axum app whose responses
//! mimic the real endpoints, asserting the Bearer header travels on every
//! call.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::Router;

use ims::agent::client::Client;
use ims::queue::dispatch::Report;

/// Fake dispatcher: records the Authorization header and body of each call,
/// and answers what the test wants.
fn fake_dispatcher(
    seen: Arc<Mutex<Vec<(Option<String>, Option<String>, String)>>>,
    claim_status: StatusCode,
    report_status: StatusCode,
) -> Router {
    let claim_seen = seen.clone();
    let report_seen = seen.clone();
    Router::new()
        .route(
            "/api/agent/claim",
            post(move |req: Request<Body>| async move {
                let auth = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                let agent_hdr = req
                    .headers()
                    .get("x-ims-agent-id")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                    .await
                    .unwrap_or_default();
                claim_seen.lock().unwrap().push((auth, agent_hdr, String::from_utf8_lossy(&body).into_owned()));
                if claim_status == StatusCode::NO_CONTENT {
                    (claim_status, "").into_response()
                } else {
                    let v = serde_json::json!({
                        "id": 7,
                        "generation": 1,
                        "models": [{
                            "author": "Qwen", "name": "Qwen3-VL-2B-Instruct",
                            "size_bytes": 4000000000u64, "files": 12, "anchored": true,
                            "verify": false,
                        }],
                        "ip": "192.0.2.161",
                        "user": "root",
                        "pass": "secret",
                        "keyless": false,
                        "identity": serde_json::Value::Null,
                        "source_host": "src.internal",
                        "source_user": "svc",
                        "source_pass": "pw",
                        "model_root": "/nfs/models",
                        "target_root": "/data/models",
                    });
                    (claim_status, axum::Json(v)).into_response()
                }
            }),
        )
        .route(
            "/api/agent/tasks/{id}/report",
            post(move |req: Request<Body>| async move {
                let auth = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                    .await
                    .unwrap_or_default();
                report_seen
                    .lock()
                    .unwrap()
                    .push((auth, None, String::from_utf8_lossy(&body).into_owned()));
                (
                    report_status,
                    axum::Json(serde_json::json!({})),
                )
                    .into_response()
            }),
        )
        .route(
            "/api/agent/catalog",
            post(move |req: Request<Body>| async move {
                let auth = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                    .await
                    .unwrap_or_default();
                seen.lock().unwrap().push((auth, None, String::from_utf8_lossy(&body).into_owned()));
                (StatusCode::OK, axum::Json(serde_json::json!({}))).into_response()
            }),
        )
}

#[tokio::test]
async fn client_sends_bearer_and_parses_claim() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = fake_dispatcher(seen.clone(), StatusCode::OK, StatusCode::OK);
    let srv = axum::serve(
        tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        app,
    );
    let addr = srv.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = srv.await;
    });

    let client = Client::new(&format!("http://{addr}"), "t0", "net-a").unwrap();
    let claimed = client.claim().await.unwrap().expect("200 claim -> Some");
    assert_eq!(claimed.id, 7);
    assert_eq!(claimed.generation, 1);
    assert_eq!(claimed.ip, "192.0.2.161");
    assert_eq!(claimed.pass.as_deref(), Some("secret"));
    assert_eq!(claimed.models.len(), 1);
    assert_eq!(claimed.models[0].author, "Qwen");
    assert_eq!(claimed.source_host, "src.internal");

    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].1.as_deref(),
        Some("net-a"),
        "every request carries the configured agent id header"
    );

    assert_eq!(
        calls[0].0.as_deref(),
        Some("Bearer t0"),
        "claim carries the Bearer header"
    );
}

#[tokio::test]
async fn client_maps_204_to_none() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = fake_dispatcher(seen.clone(), StatusCode::NO_CONTENT, StatusCode::OK);
    let srv = axum::serve(
        tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        app,
    );
    let addr = srv.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = srv.await;
    });

    let client = Client::new(&format!("http://{addr}"), "t0", "net-a").unwrap();
    let claimed = client.claim().await.unwrap();
    assert!(claimed.is_none(), "204 -> no work");
}

#[tokio::test]
async fn client_reports_and_pushes_catalog() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = fake_dispatcher(seen.clone(), StatusCode::OK, StatusCode::OK);
    let srv = axum::serve(
        tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        app,
    );
    let addr = srv.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = srv.await;
    });

    let client = Client::new(&format!("http://{addr}"), "t0", "net-a").unwrap();

    // report: 200 -> Ok(Ack value derived from the endpoint), 409 -> conflict
    let rep = Report {
        generation: 1,
        seq: 2,
        state: Some(ims::store::db::State::Transfer),
        result: None,
        progress: Some(0.5),
        speed: Some(10_000_000),
        transferred: Some(5_000_000),
        logs: vec![],
    };
    client.report(7, &rep).await.unwrap();

    client
        .push_catalog(&[], false)
        .await
        .unwrap();

    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 2, "one report + one catalog call");
    assert_eq!(calls[0].0.as_deref(), Some("Bearer t0"));
    assert_eq!(calls[1].0.as_deref(), Some("Bearer t0"));
    let report_body: serde_json::Value = serde_json::from_str(&calls[0].2).unwrap();
    assert_eq!(report_body["state"], "transfer", "Report serializes lowercase");
}

#[tokio::test]
async fn client_maps_409_to_conflict() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = fake_dispatcher(seen.clone(), StatusCode::OK, StatusCode::CONFLICT);
    let srv = axum::serve(
        tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        app,
    );
    let addr = srv.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = srv.await;
    });

    let client = Client::new(&format!("http://{addr}"), "t0", "net-a").unwrap();
    let rep = Report {
        generation: 1,
        seq: 1,
        state: None,
        result: None,
        progress: None,
        speed: None,
        transferred: None,
        logs: vec![],
    };
    let res = client.report(7, &rep).await;
    assert!(res.is_err(), "409 surfaces as an error for the worker loop");
}

#[tokio::test]
async fn client_maps_401_claim_to_unauthorized() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    // The fake answers every claim with the given status
    let app = fake_dispatcher(seen.clone(), StatusCode::UNAUTHORIZED, StatusCode::OK);
    let srv = axum::serve(
        tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        app,
    );
    let addr = srv.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = srv.await;
    });

    let client = Client::new(&format!("http://{addr}"), "revoked", "net-a").unwrap();
    let err = client.claim().await.unwrap_err();
    assert_eq!(err, ims::agent::client::ClientError::Unauthorized);
}

#[tokio::test]
async fn client_maps_401_report_to_unauthorized() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = fake_dispatcher(seen.clone(), StatusCode::OK, StatusCode::UNAUTHORIZED);
    let srv = axum::serve(
        tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        app,
    );
    let addr = srv.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = srv.await;
    });

    let client = Client::new(&format!("http://{addr}"), "revoked", "net-a").unwrap();
    let rep = Report {
        generation: 1,
        seq: 1,
        state: None,
        result: None,
        progress: None,
        speed: None,
        transferred: None,
        logs: vec![],
    };
    let err = client.report(7, &rep).await.unwrap_err();
    assert_eq!(err, ims::agent::client::ClientError::Unauthorized);
}

#[tokio::test]
async fn client_maps_409_report_to_conflict_variant() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = fake_dispatcher(seen.clone(), StatusCode::OK, StatusCode::CONFLICT);
    let srv = axum::serve(
        tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        app,
    );
    let addr = srv.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = srv.await;
    });

    let client = Client::new(&format!("http://{addr}"), "t0", "net-a").unwrap();
    let rep = Report {
        generation: 1,
        seq: 1,
        state: None,
        result: None,
        progress: None,
        speed: None,
        transferred: None,
        logs: vec![],
    };
    let err = client.report(7, &rep).await.unwrap_err();
    assert!(
        matches!(err, ims::agent::client::ClientError::Conflict(_)),
        "409 is a Conflict variant, got {err:?}"
    );
}
