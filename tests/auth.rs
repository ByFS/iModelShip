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
    db.lock()
        .unwrap()
        .seed_admin_with_password("admin")
        .unwrap();
    let runner = Runner::new(db.clone(), Config::default());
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

#[tokio::test]
async fn login_with_default_admin_succeeds() {
    let app = app::router(test_state());
    let resp = app
        .oneshot(json_request(
            "POST",
            "/api/login",
            r#"{"name":"admin","pass":"admin"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["name"], "admin");
    assert_eq!(v["role"], "admin");
}

#[tokio::test]
async fn login_cookie_is_httponly_and_samesite_lax() {
    let app = app::router(test_state());
    let resp = app
        .oneshot(json_request(
            "POST",
            "/api/login",
            r#"{"name":"admin","pass":"admin"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .expect("session cookie");
    assert!(
        cookie.contains("HttpOnly"),
        "session cookie must be HttpOnly: {cookie}"
    );
    assert!(
        cookie.contains("SameSite=Lax"),
        "session cookie must be SameSite=Lax: {cookie}"
    );
    assert!(
        cookie.contains("Path=/"),
        "session cookie scoped to the site: {cookie}"
    );
}

#[tokio::test]
async fn login_with_wrong_password_fails() {
    let app = app::router(test_state());
    let resp = app
        .oneshot(json_request(
            "POST",
            "/api/login",
            r#"{"name":"admin","pass":"nope"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn me_returns_401_without_session() {
    let app = app::router(test_state());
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
