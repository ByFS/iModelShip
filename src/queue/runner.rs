//! Dispatcher-side runner: a thin queue front-end over the SQLite store.
//!
//! The runner owns submit/cancel and the in-memory credential registry
//! (target passwords are never persisted), and hands claimed tasks to the
//! pull-based agents through `claim`. All execution lives in the agent
//! binary; report application is `queue::dispatch::apply_report`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::broadcast;

use crate::store::db::{Outcome, Sqlite, State, TaskModel};

/// A broadcast event consumed by the SSE endpoint and the polling fallback.
#[derive(Debug, Clone)]
pub enum Event {
    Progress {
        id: i64,
        state: State,
        progress: f32,
        speed: u64,
    },
    Log {
        id: i64,
        line: String,
    },
    Finished {
        id: i64,
        result: Outcome,
    },
    /// Current running/pending queue counts, emitted when the queue changes.
    Status {
        running: usize,
        pending: usize,
    },
}

/// Everything one submitted task needs, as one value instead of a
/// growing positional argument list.
pub struct TaskSpec<'a> {
    pub ip: &'a str,
    pub user: &'a str,
    /// Target password; lives in memory only, never persisted
    pub pass: Option<String>,
    pub keyless: bool,
    pub models: Vec<TaskModel>,
    /// Route to one agent id; None lets any agent claim it
    pub requested_agent: Option<&'a str>,
    /// Task-level landing root; None falls back to the claiming
    /// agent's own `IMS_TARGET_ROOT`
    pub target_root: Option<&'a str>,
}

/// Shared task runner (dispatcher side).
pub struct Runner {
    db: Arc<Mutex<Sqlite>>,
    tx: broadcast::Sender<Event>,
    cfg: crate::config::Config,
    /// In-memory credential registry: task_id -> (target password, keyless).
    /// Written on submit, dropped when the task finishes or is cancelled.
    /// Restarting the dispatcher loses these — orphan tasks refuse to be
    /// claimed until resubmitted (C14).
    creds: Mutex<HashMap<i64, (Option<String>, bool)>>,
}

impl Runner {
    /// Create a runner using the shared store and config.
    pub fn new(db: Arc<Mutex<Sqlite>>, cfg: crate::config::Config) -> Arc<Self> {
        let (tx, _rx) = broadcast::channel(256);
        Arc::new(Runner {
            db,
            tx,
            cfg,
            creds: Mutex::new(HashMap::new()),
        })
    }

    /// Subscribe to the event stream (SSE consumers and tests).
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    /// The broadcast sender, for code that applies reports outside the
    /// runner (the agent report endpoint drives dispatch::apply_report).
    pub fn event_sender(&self) -> broadcast::Sender<Event> {
        self.tx.clone()
    }

    /// Insert the task and its models, register its in-memory credential,
    /// and return its id.
    pub fn submit(&self, spec: TaskSpec<'_>) -> i64 {
        let mut db = self.db.lock().unwrap();
        let id = db
            .insert_task(spec.ip, spec.user, spec.requested_agent, spec.target_root)
            .expect("insert task");
        db.insert_models(id, &spec.models).expect("insert models");
        drop(db);
        self.creds
            .lock()
            .unwrap()
            .insert(id, (spec.pass, spec.keyless));
        self.broadcast_status();
        id
    }

    /// Cancel a task: mark it `Done(Cancelled)` and broadcast a `Finished` event.
    /// Returns true if the task existed and was not already finished.
    /// Any in-flight agent attempt learns about it on its next report (409)
    /// and cleans up its ephemeral key.
    pub fn cancel(&self, id: i64) -> bool {
        let mut db = self.db.lock().unwrap();
        let Some(task) = db.get_task(id) else {
            return false;
        };
        if task.state == State::Done {
            return false;
        }
        let _ = db.set_state(id, State::Done, Some(Outcome::Cancelled), 1.0, 0, 0);
        drop(db);

        // Release the credential: the task will never run again
        self.creds.lock().unwrap().remove(&id);

        let _ = self.tx.send(Event::Finished {
            id,
            result: Outcome::Cancelled,
        });
        self.broadcast_status();
        true
    }

    /// Hand the oldest claimable task to an agent.
    ///
    /// Returns the task row plus its model list. If the claimed task has no
    /// in-memory credential (dispatcher restarted after the task was queued),
    /// the task is pinned beyond the retry limit with a log line and nothing
    /// is returned (C14: no credential persistence).
    pub fn claim(&self, agent_id: &str) -> Option<(crate::store::db::Task, Vec<TaskModel>)> {
        let lease_secs = self.cfg.lease_secs;
        let retry_limit = self.cfg.retry_limit;
        let (task, models) = {
            let mut db = self.db.lock().unwrap();
            let (task_id, _generation) = db.claim_task(agent_id, lease_secs, retry_limit)?;
            let task = db.get_task(task_id)?;
            let models = db.task_models(task_id);
            (task, models)
        };

        let has_creds = {
            let creds = self.creds.lock().unwrap();
            creds
                .get(&task.id)
                .map(|(pass, keyless)| pass.is_some() || *keyless)
                .unwrap_or(false)
        };
        if !has_creds {
            let note = format!(
                "task {} has no target credential in dispatcher memory (restart); \
                 please resubmit the task",
                task.id
            );
            if let Ok(mut db) = self.db.lock() {
                let _ = db.append_log(task.id, &note);
                // Pin attempts above the limit so no agent ever claims it
                while let Some(task) = db.get_task(task.id) {
                    if task.attempts >= retry_limit {
                        break;
                    }
                    if db.requeue_task(task.id).is_err() {
                        break;
                    }
                }
            }
            let _ = self.tx.send(Event::Log {
                id: task.id,
                line: note,
            });
            return None;
        }
        tracing::info!(
            "dispatch: task {} -> agent {} (attempt {}, generation {})",
            task.id,
            agent_id,
            task.attempts,
            task.generation
        );
        Some((task, models))
    }

    /// Requeue or fail every running task whose lease has expired and whose
    /// agent has gone silent (spec D3/C10: without this, a crashed agent
    /// pins a task in Connect/Transfer/Verify forever).
    ///
    /// An expired task below the retry limit goes back to `queued` (its
    /// next attempt starts with report_seq=1, so a straggler report from
    /// the dead attempt is rejected as stale); at or beyond the limit it
    /// finishes `Done(Fail)`. Lock order matches `cancel`: db first, then
    /// the event channel.
    pub fn sweep_expired(&self) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let lease_secs = self.cfg.lease_secs;
        let retry_limit = self.cfg.retry_limit;
        let expired: Vec<(i64, bool)> = {
            let db = self.db.lock().unwrap();
            db.list_tasks()
                .into_iter()
                .filter(|t| {
                    matches!(t.state, State::Connect | State::Transfer | State::Verify)
                        && t.lease_expires_at.map(|e| e < now).unwrap_or(false)
                })
                .map(|t| (t.id, t.attempts + 1 >= retry_limit))
                .collect()
        };
        if expired.is_empty() {
            return;
        }
        let mut finished = Vec::new();
        {
            let mut db = self.db.lock().unwrap();
            for (id, at_limit) in expired {
                if at_limit {
                    if db
                        .set_state(id, State::Done, Some(Outcome::Failed), 1.0, 0, 0)
                        .is_ok()
                    {
                        finished.push(id);
                    }
                } else {
                    if db.requeue_task(id).is_ok() {
                        let line =
                            format!("lease expired after {lease_secs}s without a report; requeued");
                        let _ = db.append_log(id, &line);
                        let _ = self.tx.send(Event::Log { id, line });
                    }
                }
            }
        }
        for id in finished {
            self.creds.lock().unwrap().remove(&id);
            let _ = self.tx.send(Event::Finished {
                id,
                result: Outcome::Failed,
            });
        }
        self.broadcast_status();
    }

    /// Remove a finished task's credential from the registry (called by the
    /// agent API layer when a terminal report is accepted).
    pub fn drop_creds(&self, id: i64) {
        self.creds.lock().unwrap().remove(&id);
    }

    /// Snapshot of the stored credential for a task, if present.
    pub fn creds_for(&self, id: i64) -> Option<(Option<String>, bool)> {
        self.creds.lock().unwrap().get(&id).cloned()
    }

    /// The runner's config (agent payload needs identity/model roots).
    pub fn cfg(&self) -> &crate::config::Config {
        &self.cfg
    }

    /// Broadcast the current running/pending counts so clients can render the
    /// queue status in real time.
    pub fn broadcast_status(&self) {
        let (running, pending) = match self.db.lock() {
            Ok(db) => db.task_counts(),
            Err(_) => (0, 0),
        };
        let _ = self.tx.send(Event::Status { running, pending });
    }
}
