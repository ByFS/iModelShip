//! Task CRUD handlers backed by the SQLite store and the task runner.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::state::AppState;
use crate::store::db::{State as TaskState, TaskModel};

/// Request body for `POST /api/tasks`.
#[derive(Debug, Deserialize)]
pub struct CreateTask {
    pub models: Vec<ModelRef>,
    pub ip: String,
    pub user: String,
    pub pass: Option<String>,
    #[serde(default)]
    pub keyless: bool,
    #[serde(default)]
    pub verify_map: std::collections::HashMap<String, bool>,
    /// Route the task to this agent id (`x-ims-agent-id` of the target
    /// network's agent); None/empty -> any agent may claim it
    #[serde(default)]
    pub agent: Option<String>,
    /// Task-level landing root on the target machine. None/empty = the
    /// claiming agent's own `IMS_TARGET_ROOT` default
    #[serde(default)]
    pub target_root: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ModelRef {
    pub author: String,
    pub name: String,
    /// Repository platform of the selected row; empty/missing = the
    /// two-level-layout model. Together with author+name it identifies
    /// the exact catalog row (same name on two platforms = two models).
    #[serde(default)]
    pub platform: String,
}

fn model_label(m: &TaskModel) -> String {
    if m.platform.is_empty() {
        format!("{}/{}", m.author, m.name)
    } else {
        format!("{}/{}/{}", m.platform, m.author, m.name)
    }
}

fn task_json(t: &crate::store::db::Task, models: &[TaskModel]) -> Value {
    json!({
        "id": t.id,
        "created_at": t.created_at,
        "ip": t.ip,
        "user": t.user,
        "state": t.state.as_str(),
        "result": t.result.map(|r| r.as_str()),
        "progress": t.progress,
        "speed": t.speed,
        "transferred": t.transferred,
        // Whole-task byte total: the detail page pairs it with the
        // live transferred counter for the remaining-time estimate
        "total_bytes": models.iter().map(|m| m.size_bytes).sum::<u64>(),
        "started_at": t.started_at,
        "finished_at": t.finished_at,
        "models": models.iter().map(model_label).collect::<Vec<_>>(),
        "agent": t.requested_agent,
        // The dispatcher that actually claimed the task: null until a
        // claim lands, cleared again when the task is requeued. `agent`
        // above stays the submitter's routing preference.
        "agent_id": t.agent_id,
        "fail_phase": t.fail_phase,
    })
}

pub async fn list_tasks(State(st): State<AppState>) -> Json<Vec<Value>> {
    let db = st.db.lock().unwrap();
    let tasks = db.list_tasks();
    // One batched query for every task's last log line: the board shows
    // it on the failure badge so the list explains itself without a
    // detail round-trip per row
    let ids: Vec<i64> = tasks.iter().map(|t| t.id).collect();
    let last_lines = db.last_log_lines(&ids);
    let out = tasks
        .iter()
        .map(|t| {
            let mut v = task_json(t, &db.task_models(t.id));
            v["last_error"] = json!(last_lines.get(&t.id));
            v
        })
        .collect();
    Json(out)
}

pub async fn get_task(
    State(st): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, StatusCode> {
    let db = st.db.lock().unwrap();
    let task = db.get_task(id).ok_or(StatusCode::NOT_FOUND)?;
    let models = db.task_models(id);
    let logs = db.task_logs(id);
    let mut v = task_json(&task, &models);
    v["logs"] = json!(logs
        .iter()
        .map(|l| json!({"seq": l.seq, "ts": l.ts, "line": l.line}))
        .collect::<Vec<_>>());
    Ok(Json(v))
}

pub async fn create_task(State(st): State<AppState>, Json(body): Json<CreateTask>) -> Response {
    // Every model field becomes a path segment on both machines. Reject
    // traversal and separator tricks before the task enters the queue;
    // author/name must be one safe segment, platform may be empty
    // (two-level layout) but otherwise follows the same rule.
    for m in &body.models {
        if !crate::agent::exec::is_safe_relative(&m.author)
            || !crate::agent::exec::is_safe_relative(&m.name)
        {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": "模型 author/name 必须是安全的单路径段 (非空, 不含 / \\ .. 或控制字符)"})),
            )
                .into_response();
        }
        if !m.platform.is_empty() && !crate::agent::exec::is_safe_relative(&m.platform) {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": "模型 platform 必须是安全的单路径段 (不含 / \\ .. 或控制字符)"})),
            )
                .into_response();
        }
    }

    // Resolve each selected model's size/files/anchored/platform from
    // the agent-reported catalog, so the dashboard can show real sizes
    // and the verify flag can be honoured. Resolution key is the
    // identity triple (platform, author, name); a not-yet-reported
    // catalog degrades to a size-0 placeholder that keeps the submitted
    // platform, so the identity survives anyway.
    let catalog: std::collections::HashMap<(String, String, String), crate::state::ModelInfo> = {
        let cache = st.catalog.lock().unwrap();
        cache
            .merged()
            .into_iter()
            .map(|m| ((m.platform.clone(), m.author.clone(), m.name.clone()), m))
            .collect()
    };

    let models: Vec<TaskModel> = body
        .models
        .into_iter()
        .map(|m| {
            let info = catalog.get(&(m.platform.clone(), m.author.clone(), m.name.clone()));
            let (size_bytes, files, anchored, platform) = match info {
                Some(i) => (i.size_bytes, i.files, i.anchored, i.platform.clone()),
                None => (0, 0, false, m.platform.clone()),
            };
            // verify_map keys mirror the label: platform/author/name
            // when a platform is set, author/name when it is empty
            let verify_key = if m.platform.is_empty() {
                format!("{}/{}", m.author, m.name)
            } else {
                format!("{}/{}/{}", m.platform, m.author, m.name)
            };
            let verify = body.verify_map.get(&verify_key).copied().unwrap_or(false);
            TaskModel {
                author: m.author,
                name: m.name,
                size_bytes,
                files,
                anchored,
                verify,
                platform,
            }
        })
        .collect();

    let requested = body.agent.as_deref().filter(|a| !a.is_empty());
    // Task-level landing root: optional override, empty == unset. Must be
    // absolute with no `..` segment — a relative path would resolve
    // differently per agent user and a parent segment would let the
    // computed model path climb out of the root the submitter pinned
    let target_root = body.target_root.as_deref().filter(|r| !r.is_empty());
    if let Some(root) = target_root {
        if let Err(reason) = crate::agent::exec::validate_target_root(root) {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": format!("target_root 必须是绝对路径且不能含 .. 路径段: {reason}")})),
            )
                .into_response();
        }
    }
    let id = st.runner.submit(crate::queue::runner::TaskSpec {
        ip: &body.ip,
        user: &body.user,
        pass: body.pass,
        keyless: body.keyless,
        models,
        requested_agent: requested,
        target_root,
    });
    (StatusCode::CREATED, Json(json!({"id": id}))).into_response()
}

pub async fn cancel_task(
    State(st): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    // Runner::cancel marks the task Done(Cancelled), drops it from the pending
    // queue, and broadcasts Finished. A task that does not exist or is
    // already finished is reported as not found.
    if st.runner.cancel(id) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

/// Delete one terminal task and every row attached to it (models, logs).
/// Only `done` tasks may be deleted: an in-flight task still has a live
/// agent reporting to it — cancel it first, wait for Done, then delete.
pub async fn delete_task(
    State(st): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    {
        let mut db = st.db.lock().unwrap();
        match db.get_task(id) {
            None => return Err(StatusCode::NOT_FOUND),
            Some(t) if t.state != TaskState::Done => return Err(StatusCode::CONFLICT),
            Some(_) => {
                db.delete_task(id)
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            }
        }
    }
    // Other open panels refresh on the status event
    st.runner.broadcast_status();
    Ok(StatusCode::NO_CONTENT)
}

/// Request body for `POST /api/tasks/prune`.
#[derive(Debug, Deserialize)]
pub struct PruneBody {
    /// Only "done" is a supported scope — an empty or unknown scope must
    /// never sweep live tasks by accident
    pub scope: String,
}

/// Batch-delete finished tasks; returns how many were removed. The
/// status broadcast makes every other open panel refresh without a
/// manual reload.
pub async fn prune_tasks(
    State(st): State<AppState>,
    Json(body): Json<PruneBody>,
) -> Result<Json<Value>, StatusCode> {
    if body.scope != "done" {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let deleted = {
        let mut db = st.db.lock().unwrap();
        db.delete_done_tasks()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    };
    st.runner.broadcast_status();
    Ok(Json(json!({"deleted": deleted})))
}
