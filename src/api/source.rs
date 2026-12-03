//! Source-node credential API: save/fetch the SSH credential used to reach
//! the source node that serves the model catalog, plus a connectivity test.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use axum_extra::extract::cookie::PrivateCookieJar;
use serde::Deserialize;
use serde_json::json;

use crate::api::auth::{require_admin, session_from};
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct SaveSourceCredential {
    pub host: String,
    pub user: String,
    pub pass: String,
}

#[derive(Debug, Deserialize)]
pub struct TestSourceCredential {
    pub host: String,
    pub user: String,
    pub pass: String,
}

/// `POST /api/source-credential` (admin only)
///
/// Upsert the source-node credential. The password is encrypted at rest with
/// AES-256-GCM using a key derived from `IMS_SECRET`.
pub async fn save_source_credential(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Json(body): Json<SaveSourceCredential>,
) -> Response {
    let s = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return commit(jar, (code, Json(json!({"error": "unauthorized"})))),
    };
    if let Err(code) = require_admin(&s) {
        return commit(jar, (code, Json(json!({"error": "forbidden"}))));
    }
    let enc = crate::crypto::encrypt(body.pass.as_bytes(), st.cfg.secret.as_deref());
    let mut db = st.db.lock().unwrap();
    if db
        .save_source_credential(&body.host, &body.user, &enc)
        .is_ok()
    {
        commit(jar, StatusCode::NO_CONTENT)
    } else {
        commit(
            jar,
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "save failed"})),
            ),
        )
    }
}

/// `POST /api/source-credential/test` (admin only)
///
/// Attempt an SSH connection with the supplied credentials and report the
/// outcome. Never returns the password or sensitive diagnostics.
pub async fn test_source_credential(
    State(_): State<AppState>,
    jar: PrivateCookieJar,
    Json(body): Json<TestSourceCredential>,
) -> Response {
    let s = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return commit(jar, (code, Json(json!({"error": "unauthorized"})))),
    };
    if let Err(code) = require_admin(&s) {
        return commit(jar, (code, Json(json!({"error": "forbidden"}))));
    }
    match crate::exec::ssh::Ssh::connect(&body.host, &body.user, Some(&body.pass)).await {
        Ok(_) => commit(jar, Json(json!({"ok": true}))),
        Err(e) => commit(jar, Json(json!({"ok": false, "error": e.to_string()}))),
    }
}

/// `GET /api/source-credential` (admin only)
///
/// Return `{"host","user"}` of the currently saved credential. The password
/// is never returned.
pub async fn get_source_credential(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
) -> Response {
    let s = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return commit(jar, (code, Json(json!({"error": "unauthorized"})))),
    };
    if let Err(code) = require_admin(&s) {
        return commit(jar, (code, Json(json!({"error": "forbidden"}))));
    }
    let db = st.db.lock().unwrap();
    let Some((host, user)) = db.get_current_source_credential() else {
        return commit(jar, (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))));
    };
    commit(jar, Json(json!({"host": host, "user": user})))
}

/// Wrap a handler response so the (possibly mutated) cookie jar is committed
/// to the response.
fn commit(jar: PrivateCookieJar, resp: impl IntoResponse) -> Response {
    (jar, resp).into_response()
}
