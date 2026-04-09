//! Registered-agent registry for the settings page: which agents have
//! contacted the dispatcher, whether they are online, and what their
//! last catalog report says. Session-guarded (admin UI only).

use axum::extract::State;
use axum_extra::extract::cookie::PrivateCookieJar;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::api::auth::{commit, session_from};
use crate::state::AppState;
/// How long without contact before an agent counts as offline. Generous
/// against the claim cadence so a busy agent never flaps: an idle agent
/// polls every few seconds, so 2x the lease window is a safe bound.
fn offline_threshold_secs(cfg: &crate::config::Config) -> i64 {
    (cfg.lease_secs * 2).max(30)
}

/// `GET /api/agents` — every registered agent with liveness and catalog
/// summary. Agents that only claimed (no catalog push) report models=0
/// and source_ok=false; no stale rows are invented for them.
pub async fn list_agents(State(st): State<AppState>, jar: PrivateCookieJar) -> Response {
    let session = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return (code, Json(json!({"error": "unauthorized"}))).into_response(),
    };
    let _ = session;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let threshold = offline_threshold_secs(&st.cfg);

    let rows = {
        let db = st.db.lock().unwrap();
        db.list_agents()
    };
    let cache = st.catalog.lock().unwrap();

    let out: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            let entry = cache.entries.get(&r.agent_id);
            json!({
                "agent": r.agent_id,
                "registered_at": r.registered_at,
                "last_seen": r.last_seen,
                "online": now - r.last_seen < threshold,
                "models": entry.map(|e| e.models.len()).unwrap_or(0),
                "source_ok": entry.map(|e| e.source_ok).unwrap_or(false),
            })
        })
        .collect();

    let jar = jar.clone();
    commit(jar, Json(out))
}
