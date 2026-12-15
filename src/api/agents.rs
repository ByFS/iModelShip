//! Registered-agent registry for the settings page: which agents have
//! contacted the dispatcher, whether they are online, and what their
//! last catalog report says. Session-guarded (admin UI only).

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use axum_extra::extract::cookie::PrivateCookieJar;
use serde_json::json;

use crate::api::auth::{commit, require_admin, session_from};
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
    if let Err(code) = require_admin(&session) {
        return commit(jar, (code, Json(json!({"error": "forbidden"}))));
    }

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
                "last_ip": r.last_ip,
                "online": now - r.last_seen < threshold,
                "models": entry.map(|e| e.models.len()).unwrap_or(0),
                "source_ok": entry.map(|e| e.source_ok).unwrap_or(false),
            })
        })
        .collect();

    let jar = jar.clone();
    commit(jar, Json(out))
}

// ---- Agent credential administration (session-guarded) ----

use axum::extract::Path as IdPath;
use serde::Deserialize;

/// Request body for `POST /api/agent-tokens`
#[derive(Debug, Deserialize)]
pub struct CreateAgentToken {
    /// The agent id this credential is bound to; identity comes from
    /// this binding at auth time, never from a self-reported header
    pub agent_id: String,
}

/// Generate one credential: `ims_` + 43 chars of base64url (32 random
/// bytes, no padding). Returns (plaintext, sha256 hex) — the plaintext
/// exists only in the caller's create response.
pub fn generate_agent_token() -> (String, String) {
    use rand::RngCore;
    use sha2::{Digest, Sha256};
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let plaintext = format!("ims_{}", base64_url_nopad(&bytes));
    let mut h = Sha256::new();
    h.update(plaintext.as_bytes());
    let hash = h
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    (plaintext, hash)
}

/// Standard base64 without padding, url-safe alphabet
fn base64_url_nopad(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `POST /api/agent-tokens` — mint a credential for one agent. The
/// plaintext appears exactly once, in this response.
pub async fn create_agent_token(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    jar: PrivateCookieJar,
    axum::Json(body): axum::Json<CreateAgentToken>,
) -> Response {
    let session = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return commit(jar, (code, Json(json!({"error": "unauthorized"})))),
    };
    if let Err(code) = require_admin(&session) {
        return commit(jar, (code, Json(json!({"error": "forbidden"}))));
    }
    let agent_id = body.agent_id.trim().to_string();
    if agent_id.is_empty() {
        return commit(
            jar,
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": "agent_id must not be empty"})),
            ),
        );
    }
    let (plaintext, hash) = generate_agent_token();
    let row_id = {
        let mut db = st.db.lock().unwrap();
        match db.insert_agent_token(&agent_id, &hash, now_ts()) {
            Ok(id) => id,
            Err(e) => {
                return commit(
                    jar,
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": format!("store failure: {e}")})),
                    ),
                )
            }
        }
    };
    commit(
        jar,
        (
            StatusCode::CREATED,
            Json(json!({
                "row_id": row_id,
                "agent_id": agent_id,
                "token": plaintext,
                // The Host the admin's browser used, so the UI can print
                // a complete copy-paste startup line for the agent box
                "dispatcher": headers
                    .get("host")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or(""),
            })),
        ),
    )
}

/// `GET /api/agent-tokens` — every credential, no secrets included
pub async fn list_agent_tokens(State(st): State<AppState>, jar: PrivateCookieJar) -> Response {
    let session = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return commit(jar, (code, Json(json!({"error": "unauthorized"})))),
    };
    if let Err(code) = require_admin(&session) {
        return commit(jar, (code, Json(json!({"error": "forbidden"}))));
    }
    let rows = { st.db.lock().unwrap().list_agent_tokens() };
    let out: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "row_id": r.row_id,
                "agent_id": r.agent_id,
                "created_at": r.created_at,
                "revoked_at": r.revoked_at,
                "last_ip": r.last_ip,
            })
        })
        .collect();
    commit(jar, Json(out))
}

/// `POST /api/agent-tokens/{id}/revoke` — kill a credential now; the
/// auth cache entry is evicted in the same call so cached tokens die
/// immediately. 404 when the id does not exist or is already revoked.
pub async fn revoke_agent_token(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    IdPath(row_id): IdPath<i64>,
) -> Response {
    let session = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return commit(jar, (code, Json(json!({"error": "unauthorized"})))),
    };
    if let Err(code) = require_admin(&session) {
        return commit(jar, (code, Json(json!({"error": "forbidden"}))));
    }
    let revoked = {
        let mut db = st.db.lock().unwrap();
        db.revoke_agent_token(row_id).unwrap_or(false)
    };
    if !revoked {
        return commit(
            jar,
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "no such active credential"})),
            ),
        );
    }
    // Evict the auth cache entries pointing at this row (the key is the
    // token hash; find it via the row we just revoked) and drop the
    // agent's catalog entry so its models leave /api/models at once —
    // an untrusted machine's catalog must not linger in the merge.
    // No-trace principle: if that was the agent's last active
    // credential, its registry row is now a trace — delete it too.
    {
        let mut db = st.db.lock().unwrap();
        let rows = db.list_agent_tokens();
        if let Some(row) = rows.iter().find(|r| r.row_id == row_id) {
            st.token_cache.lock().unwrap().remove(&row.token_hash);
            st.catalog.lock().unwrap().entries.remove(&row.agent_id);
            let still_active = rows
                .iter()
                .any(|r| r.agent_id == row.agent_id && r.revoked_at.is_none());
            if !still_active {
                let _ = db.delete_agent(&row.agent_id);
            }
        }
    }
    commit(jar, StatusCode::NO_CONTENT.into_response())
}

/// `DELETE /api/agent-tokens/{id}` — physically remove a credential row.
/// Only already-revoked rows are deletable: deleting a live credential
/// would silently orphan the agent it belongs to, so revoke first.
pub async fn delete_agent_token(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    IdPath(row_id): IdPath<i64>,
) -> Response {
    let session = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return commit(jar, (code, Json(json!({"error": "unauthorized"})))),
    };
    if let Err(code) = require_admin(&session) {
        return commit(jar, (code, Json(json!({"error": "forbidden"}))));
    }
    // The row must exist and already be revoked
    let (exists, revoked) = {
        let db = st.db.lock().unwrap();
        let row = db
            .list_agent_tokens()
            .into_iter()
            .find(|r| r.row_id == row_id);
        match row {
            Some(r) => (true, r.revoked_at.is_some()),
            None => (false, false),
        }
    };
    if !exists {
        return commit(
            jar,
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "no such credential"})),
            ),
        );
    }
    if !revoked {
        return commit(
            jar,
            (
                StatusCode::CONFLICT,
                Json(json!({"error": "revoke the credential before deleting it"})),
            ),
        );
    }
    let deleted = {
        let mut db = st.db.lock().unwrap();
        db.delete_agent_token(row_id).unwrap_or(false)
    };
    if !deleted {
        return commit(
            jar,
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "no such credential"})),
            ),
        );
    }
    commit(jar, StatusCode::NO_CONTENT.into_response())
}
