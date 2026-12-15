//! Source-model listing for `GET /api/models`, served from the
//! agent-reported catalog cache (C13: the dispatcher never SSHes to the
//! source itself; an empty cache is an empty list, not an error) — and
//! the per-model task history behind the a+c detail view.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use axum_extra::extract::cookie::PrivateCookieJar;
use serde_json::{json, Value};

use crate::api::auth::session_from;
use crate::state::AppState;

/// List the models reported by the transfer agents, merged across all
/// registered agents (same author/name deduped to the newest report),
/// each row annotated with its dispatch statistics. Stats are fully
/// derived: one GROUP BY over task_models JOIN tasks — attempt-based
/// counting (every task row counts from creation, terminal or in-flight
/// or cancelled), a model the ledger has never seen reports 0/null.
pub async fn list_models(State(st): State<AppState>) -> Json<Vec<Value>> {
    let cache = st.catalog.lock().unwrap();
    let models = cache.merged();
    drop(cache);
    let stats = {
        let db = st.db.lock().unwrap();
        db.dispatch_stats()
    };
    Json(
        models
            .iter()
            .map(|m| {
                let mut v = m.to_json();
                let key = (m.platform.clone(), m.author.clone(), m.name.clone());
                match stats.get(&key) {
                    Some((count, last)) => {
                        v["dispatch_count"] = json!(count);
                        v["last_dispatch_at"] = json!(last);
                    }
                    None => {
                        v["dispatch_count"] = json!(0);
                        v["last_dispatch_at"] = json!(Option::<i64>::None);
                    }
                }
                v
            })
            .collect(),
    )
}

/// `GET /api/models/{author}/{name}/history?platform=P` — every task
/// that ever included this exact model, newest first. The model
/// identity is the (platform, author, name) triple: same author+name
/// from two platforms are two different histories. `platform` is a
/// query parameter, empty/absent = the two-level-layout model (the
/// legacy URL shape stays valid). Session-guarded like every
/// management endpoint; author/name are single path segments matched
/// case-sensitively. Unknown models are not an error: an empty array
/// is the truthful answer.
pub async fn model_history(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path((author, name)): Path<(String, String)>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let session = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return (code, Json(json!({"error": "unauthorized"}))).into_response(),
    };
    let _ = session;

    let platform = query.get("platform").map(|p| p.as_str()).unwrap_or("");
    let entries = {
        let db = st.db.lock().unwrap();
        db.model_history(platform, &author, &name)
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
