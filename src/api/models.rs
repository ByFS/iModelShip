//! Source-model listing for `GET /api/models`, served from the
//! agent-reported catalog cache (C13: the dispatcher never SSHes to the
//! source itself; an empty cache is an empty list, not an error).

use axum::extract::State;
use axum::Json;
use serde_json::Value;

use crate::state::AppState;

/// List the models reported by the transfer agents, merged across all
/// registered agents (same author/name deduped to the newest report).
pub async fn list_models(State(st): State<AppState>) -> Json<Vec<Value>> {
    let cache = st.catalog.lock().unwrap();
    Json(cache.merged().iter().map(|m| m.to_json()).collect())
}
