//! Agent-facing endpoints: claim, report, catalog. Token-gated by the
//! `require_agent_token` middleware (Bearer == `IMS_AGENT_TOKEN`).

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::queue::dispatch::{apply_report, Ack, Report};
use crate::state::AppState;

/// `POST /api/agent/claim`
///
/// Hand the oldest claimable task to the calling agent: task id, generation
/// token, model list, target address and the in-memory password, plus the
/// dispatcher config the agent needs to drive source->target transfer.
/// No task -> 204.
pub async fn claim(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let agent_id = agent_id(&headers);
    touch_agent(&st.db, &agent_id);
    let Some((task, models)) = st.runner.claim(&agent_id) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let (pass, keyless) = st.runner.creds_for(task.id).unwrap_or((None, false));

    let cfg = &st.cfg;
    Json(json!({
        "id": task.id,
        "generation": task.generation,
        "models": models.iter().map(|m| json!({
            "author": m.author,
            "name": m.name,
            "size_bytes": m.size_bytes,
            "files": m.files,
            "anchored": m.anchored,
            "verify": m.verify,
        })).collect::<Vec<_>>(),
        "ip": task.ip,
        "user": task.user,
        "pass": pass,
        "keyless": keyless,
        "identity": cfg.identity,
        "source_host": cfg.source_host,
        "source_user": cfg.source_user,
        "source_pass": cfg.source_pass,
        "model_root": cfg.model_root,
        "target_root": cfg.target_root,
        "agent": task.requested_agent,
    }))
    .into_response()
}

/// `POST /api/agent/tasks/{id}/report`
///
/// Apply one agent report atomically. Applied -> 200; stale (superseded
/// generation or duplicate seq) -> 200 too — an idempotent dedup ack the
/// agent can treat as success, distinct from a cancel; a done task -> 409
/// (agent stops and cleans up, C7).
pub async fn report(
    State(st): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(rep): Json<Report>,
) -> StatusCode {
    touch_agent(&st.db, &agent_id(&headers));
    let tx = st.runner.event_sender();
    let ack = apply_report(&st.db, &tx, id, rep, st.cfg.lease_secs, st.cfg.retry_limit);
    match ack {
        Ack::Applied => {
            // Terminal reports release the in-memory credential
            let done = {
                let db = st.db.lock().unwrap();
                db.get_task(id).map(|t| t.state == crate::store::db::State::Done).unwrap_or(false)
            };
            if done {
                st.runner.drop_creds(id);
            }
            StatusCode::OK
        }
        // Stale is dedup ack, not cancel: a retried heartbeat/progress
        // report must not read as "task cancelled" (the client maps every
        // 409 to cleanup). Conflicts (task done) stay 409.
        Ack::Stale => StatusCode::OK,
        Ack::Conflict => StatusCode::CONFLICT,
    }
}

/// Input for `POST /api/agent/catalog`
#[derive(Debug, serde::Deserialize)]
pub struct CatalogIn {
    #[serde(default)]
    pub models: Vec<crate::state::ModelInfo>,
    #[serde(default)]
    pub source_ok: bool,
}

pub async fn catalog(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CatalogIn>,
) -> StatusCode {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let agent_id = agent_id(&headers);
    touch_agent(&st.db, &agent_id);
    let mut cache = st.catalog.lock().unwrap();
    let insert_seq = cache.next_insert_seq();
    cache.entries.insert(
        agent_id,
        crate::state::CatalogEntry {
            models: body.models,
            source_ok: body.source_ok,
            updated_at: now,
            insert_seq,
        },
    );
    StatusCode::OK
}
/// Register/refresh the calling agent's row. First contact inserts
/// (registered_at = now); later contacts only bump last_seen.
fn touch_agent(db: &std::sync::Arc<std::sync::Mutex<crate::store::db::Sqlite>>, agent_id: &str) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if let Ok(mut db) = db.lock() {
        let _ = db.touch_agent(agent_id, ts);
    }
}



/// Agent identity for claim bookkeeping: the token's trailing segment, or
/// "agent". Agents claim with the same token; distinct ids are not required
/// by the state machine, only for log forensics.
fn agent_id(headers: &HeaderMap) -> String {
    headers
        .get("x-ims-agent-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "agent".to_string())
}

/// Bearer-token middleware for every `/api/agent/*` route: compares
/// `Authorization: Bearer <t>` against `IMS_AGENT_TOKEN`. No configured
/// token -> 401 for all agents (endpoints disabled).
pub async fn require_agent_token(
    State(st): State<AppState>,
    headers: HeaderMap,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let presented = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string());
    let ok = match (&st.cfg.agent_token, &presented) {
        (Some(want), Some(got)) => constant_time_eq(want.as_bytes(), got.as_bytes()),
        _ => false,
    };
    if !ok {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(req).await
}

/// Length-independent comparison to avoid a trivial timing oracle
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
