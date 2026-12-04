//! Source-model listing for `GET /api/models`, served from the
//! agent-reported catalog cache (C13: the dispatcher never SSHes to the
//! source itself; an empty cache is an empty list, not an error) — and
//! the per-model task history behind the a+c detail view.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum_extra::extract::cookie::PrivateCookieJar;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::api::auth::session_from;
use crate::state::AppState;

/// List the models reported by the transfer agents, merged across all
/// registered agents (same author/name deduped to the newest report).
pub async fn list_models(State(st): State<AppState>) -> Json<Vec<Value>> {
    let cache = st.catalog.lock().unwrap();
    Json(cache.merged().iter().map(|m| m.to_json()).collect())
}

/// `GET /api/models/{author}/{name}/history` — every task that ever
/// included this exact model, newest first. Session-guarded like every
/// management endpoint; author/name are single path segments matched
/// case-sensitively. Unknown models are not an error: an empty array is
/// the truthful answer (the model exists in the catalog but was never
/// shipped).
pub async fn model_history(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path((author, name)): Path<(String, String)>,
) -> Response {
    let session = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return (code, Json(json!({"error": "unauthorized"}))).into_response(),
    };
    let _ = session;

    let entries = {
        let db = st.db.lock().unwrap();
        db.model_history(&author, &name)
    };
    let out: Vec<Value> = entries
        .iter()
        .map(|e| {
            json!({
                "id": e.id,
                "ip": e.ip,
                "state": e.state.as_str(),
                "result": e.result.map(|r| r.as_str()),
                "created_at": e.created_at,
                "finished_at": e.finished_at,
            })
        })
        .collect();
    (StatusCode::OK, Json(out)).into_response()
}
