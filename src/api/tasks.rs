//! Task CRUD handlers backed by the SQLite store and the task runner.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::state::AppState;
use crate::store::db::TaskModel;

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
}

#[derive(Debug, Deserialize)]
pub struct ModelRef {
    pub author: String,
    pub name: String,
}

fn model_label(m: &TaskModel) -> String {
    format!("{}/{}", m.author, m.name)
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
        "started_at": t.started_at,
        "finished_at": t.finished_at,
        "models": models.iter().map(model_label).collect::<Vec<_>>(),
        "agent": t.requested_agent,
    })
}

pub async fn list_tasks(State(st): State<AppState>) -> Json<Vec<Value>> {
    let db = st.db.lock().unwrap();
    let tasks = db.list_tasks();
    let out = tasks
        .iter()
        .map(|t| task_json(t, &db.task_models(t.id)))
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

pub async fn create_task(
    State(st): State<AppState>,
    Json(body): Json<CreateTask>,
) -> Json<Value> {
    // Resolve each selected model's size/files/anchored from the agent-
    // reported catalog, so the dashboard can show real sizes and the verify
    // flag can be honoured. A not-yet-reported catalog degrades to a size-0
    // placeholder that still transfers; verify is then only enabled for
    // models explicitly listed in verify_map.
    let catalog: std::collections::HashMap<String, crate::state::ModelInfo> = {
        let cache = st.catalog.lock().unwrap();
        cache
            .models
            .clone()
            .into_iter()
            .map(|m| (format!("{}/{}", m.author, m.name), m))
            .collect()
    };

    let models: Vec<TaskModel> = body
        .models
        .into_iter()
        .map(|m| {
            let key = format!("{}/{}", m.author, m.name);
            let info = catalog.get(&key);
            let verify = body.verify_map.get(&key).copied().unwrap_or(false);
            TaskModel {
                author: m.author,
                name: m.name,
                size_bytes: info.map(|i| i.size_bytes).unwrap_or(0),
                files: info.map(|i| i.files).unwrap_or(0),
                anchored: info.map(|i| i.anchored).unwrap_or(false),
                verify,
            }
        })
        .collect();

    let requested = body.agent.as_deref().filter(|a| !a.is_empty());
    let id = st
        .runner
        .submit(&body.ip, &body.user, body.pass, body.keyless, models, requested);
    Json(json!({"id": id}))
}

pub async fn cancel_task(
    State(st): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    // Runner::cancel marks the task Done(Skip), drops it from the pending
    // queue, and broadcasts Finished. A task that does not exist or is
    // already finished is reported as not found.
    if st.runner.cancel(id) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}
