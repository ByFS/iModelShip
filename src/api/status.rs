//! Status endpoint: dispatcher health, queue counts, and source-node reachability.

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use axum_extra::extract::cookie::PrivateCookieJar;
use serde_json::{json, Value};

use crate::api::auth::session_from;
use crate::state::AppState;
use crate::store::db::State as TaskState;

/// `GET /api/status` (any authenticated user).
///
/// Returns the dispatcher version, active/pending task counts, and whether
/// the source node is reachable. The source check is a short-lived SSH probe.
pub async fn status(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
) -> Result<Json<Value>, StatusCode> {
    let _s = session_from(&jar)?;
    let source = {
        let cache = st.catalog.lock().unwrap();
        // Any agent reporting a reachable source counts; newest wins
        let newest = cache
            .entries
            .values()
            .max_by_key(|e| e.updated_at);
        match newest {
            Some(e) if e.source_ok => {
                json!({"reachable": true, "host": st.cfg.source_host, "error": null, "updated_at": e.updated_at})
            }
            Some(e) => {
                json!({"reachable": false, "host": null, "error": "source unreachable per latest agent report", "updated_at": e.updated_at})
            }
            None => {
                json!({"reachable": false, "host": null, "error": "no agent report yet", "updated_at": 0})
            }
        }
    };

    let (running, pending, total) = {
        let db = st.db.lock().unwrap();
        let tasks = db.list_tasks();
        let total = tasks.len();
        let running = tasks
            .iter()
            .filter(|t| {
                matches!(
                    t.state,
                    TaskState::Connect | TaskState::Transfer | TaskState::Verify
                )
            })
            .count();
        let pending = tasks.iter().filter(|t| t.state == TaskState::Queued).count();
        (running, pending, total)
    };

    Ok(Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "source": source,
        "tasks": { "running": running, "pending": pending, "total": total },
    })))
}
