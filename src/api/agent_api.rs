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
pub async fn claim(
    State(st): State<AppState>,
    axum::Extension(identity): axum::Extension<crate::state::AgentIdentity>,
    axum::extract::ConnectInfo(remote): axum::extract::ConnectInfo<std::net::SocketAddr>,
) -> Response {
    let agent_id = identity.0;
    touch_agent(&st.db, &agent_id, Some(remote));
    let Some((task, models)) = st.runner.claim(&agent_id) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let (pass, keyless) = st.runner.creds_for(task.id).unwrap_or((None, false));

    // The claim carries only what the dispatcher alone knows: the task,
    // its target credentials, its routing and — when the submitter asked
    // for a task-level landing root — that override. The model repo root
    // and keyless identity stay in the agent's own environment.
    Json(json!({
        "id": task.id,
        "generation": task.generation,
        "models": models.iter().map(|m| json!({
            "author": m.author,
            "name": m.name,
            "platform": m.platform,
            "size_bytes": m.size_bytes,
            "files": m.files,
            "anchored": m.anchored,
            "verify": m.verify,
        })).collect::<Vec<_>>(),
        "ip": task.ip,
        "user": task.user,
        "pass": pass,
        "keyless": keyless,
        "agent": task.requested_agent,
        "target_root": task.target_root,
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
    axum::Extension(identity): axum::Extension<crate::state::AgentIdentity>,
    axum::extract::ConnectInfo(remote): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(rep): Json<Report>,
) -> StatusCode {
    let agent_id = identity.0;
    touch_agent(&st.db, &agent_id, Some(remote));
    let tx = st.runner.event_sender();
    let ack = apply_report(&st.db, &tx, id, rep, st.cfg.lease_secs, st.cfg.retry_limit);
    match ack {
        Ack::Applied => {
            // Terminal reports release the in-memory credential
            let done = {
                let db = st.db.lock().unwrap();
                db.get_task(id)
                    .map(|t| t.state == crate::store::db::State::Done)
                    .unwrap_or(false)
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
    axum::Extension(identity): axum::Extension<crate::state::AgentIdentity>,
    axum::extract::ConnectInfo(remote): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(body): Json<CatalogIn>,
) -> StatusCode {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let agent_id = identity.0;
    touch_agent(&st.db, &agent_id, Some(remote));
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
fn touch_agent(
    db: &std::sync::Arc<std::sync::Mutex<crate::store::db::Sqlite>>,
    agent_id: &str,
    remote: Option<std::net::SocketAddr>,
) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if let Ok(mut db) = db.lock() {
        let _ = db.touch_agent(agent_id, ts, remote.map(|a| a.ip().to_string()).as_deref());
    }
}

/// Bearer-token middleware for every `/api/agent/*` route.
///
/// Two auth paths, in order:
/// 1. Credential registry: SHA-256 the presented token, check the
///    in-memory cache, fall back to the store; a hit injects the
///    agent id the token row is bound to. The self-reported
///    `x-ims-agent-id` header is display-only and never trusted.
/// 2. Legacy fallback, only while the registry holds NO active
///    credentials: compare against the global `IMS_AGENT_TOKEN`
///    constant-time. The moment real credentials exist, the shared
///    secret stops working.
///
/// No match on either path -> 401.
pub async fn require_agent_token(
    State(st): State<AppState>,
    headers: HeaderMap,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(presented) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string())
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };

    // Path 1: registry (hash lookup, never the plaintext)
    let hash = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(presented.as_bytes());
        h.finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let cached = st.token_cache.lock().unwrap().get(&hash).cloned();
    if let Some((_, agent_id)) = cached {
        let mut req = req;
        req.extensions_mut()
            .insert(crate::state::AgentIdentity(agent_id));
        return next.run(req).await;
    }
    let registry_row = {
        let db = st.db.lock().unwrap();
        db.find_active_token(&hash)
    };
    if let Some(row) = registry_row {
        st.token_cache
            .lock()
            .unwrap()
            .insert(hash, (row.row_id, row.agent_id.clone()));
        let mut req = req;
        req.extensions_mut()
            .insert(crate::state::AgentIdentity(row.agent_id));
        return next.run(req).await;
    }

    // Path 2: legacy global token, only when no registry credential is live
    let registry_empty = { st.db.lock().unwrap().count_active_agent_tokens() } == 0;
    if registry_empty {
        if let Some(want) = &st.cfg.agent_token {
            if constant_time_eq(want.as_bytes(), presented.as_bytes()) {
                let self_reported = req
                    .headers()
                    .get("x-ims-agent-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("default")
                    .to_string();
                let mut req = req;
                req.extensions_mut()
                    .insert(crate::state::AgentIdentity(self_reported));
                return next.run(req).await;
            }
        }
    }

    StatusCode::UNAUTHORIZED.into_response()
}

/// Length-independent comparison to avoid a trivial timing oracle
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
