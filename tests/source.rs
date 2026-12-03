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
    db.lock().unwrap().seed_admin().unwrap();
    let runner = Runner::new(db.clone(), 2, Config::default());
    AppState::new(db, runner, Config::default())
}

fn json_request(method: &str, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// Log in as the default admin and return the `session` cookie value.
async fn login_cookie(app: &axum::Router) -> String {
    let resp = app
        .clone()
        .oneshot(json_request(
            "POST",
            "/api/login",
            r#"{"name":"admin","pass":"admin"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let set_cookie = resp
        .headers()
        .get("set-cookie")
        .expect("login sets a session cookie")
        .to_str()
        .unwrap()
        .to_string();
    set_cookie
        .split(';')
        .next()
        .unwrap()
        .trim()
        .to_string()
}

#[tokio::test]
async fn admin_can_save_then_fetch_credential() {
    let app = app::router(test_state());
    let cookie = login_cookie(&app).await;

    // Save the credential.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/source-credential")
                .header("content-type", "application/json")
                .header("cookie", &cookie)
                .body(Body::from(
                    r#"{"host":"10.0.0.210","user":"root","pass":"s3cret"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Fetch it back: host/user roundtrip, password never returned.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/source-credential")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["host"], "10.0.0.210");
    assert_eq!(v["user"], "root");
    assert_eq!(body_str_contains(&body, "s3cret"), false);
    assert!(!v.as_object().unwrap().contains_key("pass"));
}

#[tokio::test]
async fn get_source_credential_returns_401_without_session() {
    let app = app::router(test_state());
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/source-credential")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn save_source_credential_returns_401_without_session() {
    let app = app::router(test_state());
    let resp = app
        .oneshot(json_request(
            "POST",
            "/api/source-credential",
            r#"{"host":"10.0.0.210","user":"root","pass":"s3cret"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_source_credential_returns_401_without_session() {
    let app = app::router(test_state());
    let resp = app
        .oneshot(json_request(
            "POST",
            "/api/source-credential/test",
            r#"{"host":"10.0.0.210","user":"root","pass":"s3cret"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn saved_credential_is_encrypted_at_rest() {
    let db = Arc::new(Mutex::new(Sqlite::open(":memory:").unwrap()));
    db.lock().unwrap().seed_admin().unwrap();
    let runner = Runner::new(db.clone(), 2, Config::default());
    let state = AppState::new(db.clone(), runner, Config::default());
    let app = app::router(state);
    let cookie = login_cookie(&app).await;

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/source-credential")
                .header("content-type", "application/json")
                .header("cookie", &cookie)
                .body(Body::from(
                    r#"{"host":"10.0.0.210","user":"root","pass":"s3cret"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // The stored blob must not contain the plaintext password ...
    let (_, _, enc) = db.lock().unwrap().get_current_source_credential_full().unwrap();
    assert!(!String::from_utf8_lossy(&enc).contains("s3cret"));

    // ... and decrypts back to the original with the runtime key.
    let pt = ims::crypto::decrypt(&enc, None).unwrap();
    assert_eq!(pt, b"s3cret");
}

fn body_str_contains(body: &[u8], needle: &str) -> bool {
    let s = String::from_utf8_lossy(body);
    s.contains(needle)
}
