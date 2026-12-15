//! Dispatcher-side report application: the pure state machine between an
//! agent's HTTP report and the SQLite store + SSE broadcast.
//!
//! Ordering guarantees:
//! - A task already `Done` rejects every report (409 Conflict) — cancel wins.
//! - A report from an older attempt (mismatched generation) is stale.
//! - A report whose seq is not newer than the applied cursor is stale —
//!   network retries never duplicate logs or regress progress.
//! - A passing report applies atomically: fields + lease renewal + logs +
//!   cursor + broadcast, then the dedup cursor advances.
//! - A Fail report is the agent saying "this attempt errored": the task is
//!   requeued (attempts + 1) until the retry limit marks it Done(Fail).

use std::sync::{Arc, Mutex};

use tokio::sync::broadcast;

use crate::store::db::{Outcome, Sqlite, State};

/// One agent progress report (heartbeat, phase change, progress or terminal)
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Report {
    pub generation: i64,
    pub seq: i64,
    pub state: Option<State>,
    pub result: Option<Outcome>,
    pub progress: Option<f32>,
    pub speed: Option<u64>,
    pub transferred: Option<u64>,
    /// Which phase the task died in, on a terminal Fail report only:
    /// "connect" / "transfer" / "verify" / "remove_key". Absent on
    /// progress reports and on success — the board badge shows it next
    /// to the Fail result so "校验失败" is no longer the blanket label.
    #[serde(default)]
    pub phase: Option<String>,
    #[serde(default)]
    pub logs: Vec<String>,
}

/// Result of applying a report; the HTTP layer maps it to 200 or 409
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ack {
    Applied,
    Stale,
    Conflict,
}

/// Apply one agent report to the store and broadcast the resulting events.
///
/// `db` is the shared store; the caller holds no lock (this function takes
/// it). `lease_secs` renews the lease on every accepted report and
/// `retry_limit` caps how often a failed task is requeued before it is
/// marked Done(Fail).
pub fn apply_report(
    db: &Arc<Mutex<Sqlite>>,
    tx: &broadcast::Sender<crate::queue::runner::Event>,
    id: i64,
    rep: Report,
    lease_secs: i64,
    retry_limit: i64,
) -> Ack {
    use crate::queue::runner::Event;

    let db_arc = db.clone();
    let mut db = match db.lock() {
        Ok(d) => d,
        Err(_) => return Ack::Stale,
    };

    let Some(task) = db.get_task(id) else {
        return Ack::Conflict;
    };

    // Terminal tasks accept nothing: a cancel or a finished run is final
    if task.state == State::Done {
        return Ack::Conflict;
    }

    // A report from a superseded attempt (or a duplicate of one already
    // applied) must not touch state, logs or the dedup cursor
    if rep.generation != task.generation || rep.seq <= task.report_seq {
        return Ack::Stale;
    }

    // Determine what this report means for the task lifecycle
    let agent_failed = rep.result == Some(Outcome::Failed);
    let terminal = rep.state == Some(State::Done);

    if agent_failed && !terminal {
        // The agent could not finish this attempt: requeue with attempts+1,
        // or exhaust the retries and mark Done(Fail). The phase travels
        // either way — exhausted retries keep the last phase on the row,
        // a requeue clears it for the next attempt's own verdict.
        if task.attempts + 1 >= retry_limit {
            let _ = db.set_state(id, State::Done, Some(Outcome::Failed), 1.0, 0, 0);
            if let Some(phase) = rep.phase.as_deref() {
                let _ = db.set_fail_phase(id, phase);
            }
            drop(db);
            let _ = tx.send(Event::Finished {
                id,
                result: Outcome::Failed,
            });
            return Ack::Applied;
        }
        for line in &rep.logs {
            let _ = db.append_log(id, line);
        }
        let _ = db.requeue_task(id);
        let _ = db.clear_fail_phase(id);
        drop(db);
        for line in &rep.logs {
            let _ = tx.send(Event::Log {
                id,
                line: line.clone(),
            });
        }
        let (running, pending) = db_arc_counts(&db_arc);
        let _ = tx.send(Event::Status { running, pending });
        return Ack::Applied;
    }

    // Normal (or terminal success) report: apply fields atomically
    let state = rep.state.unwrap_or(task.state);
    let result = rep.result;
    let progress = rep.progress.unwrap_or(task.progress);
    let speed = rep.speed.unwrap_or(task.speed);
    let transferred = rep.transferred.unwrap_or(task.transferred);

    let _ = db.set_state(id, state, result, progress, speed, transferred);
    // A terminal Fail carries the phase it died in (progress Fail reports
    // persisted theirs in the requeue branch above)
    if state == State::Done && result == Some(Outcome::Failed) {
        if let Some(phase) = rep.phase.as_deref() {
            let _ = db.set_fail_phase(id, phase);
        }
    }
    for line in &rep.logs {
        let _ = db.append_log(id, line);
    }
    let _ = db.bump_report_seq(id, rep.seq);
    // A terminal report clears the lease in set_state; never re-arm it or
    // the finished task carries a live lease
    if state != State::Done {
        let _ = db.set_lease(id, lease_secs);
    }
    drop(db);

    for line in &rep.logs {
        let _ = tx.send(Event::Log {
            id,
            line: line.clone(),
        });
    }
    if state == State::Done {
        let outcome = result.unwrap_or(Outcome::Failed);
        tracing::info!(
            "report applied: task {} terminal {} (progress {:.0}%, phase={})",
            id,
            outcome.as_str(),
            progress * 100.0,
            rep.phase.as_deref().unwrap_or("-")
        );
        let _ = tx.send(Event::Finished {
            id,
            result: outcome,
        });
        // Terminal tasks release their credential from the runner registry;
        // the runner drops creds on Finished via its own sweep when claimed
    } else {
        let _ = tx.send(Event::Progress {
            id,
            state,
            progress,
            speed,
        });
    }
    let (running, pending) = db_arc_counts(&db_arc);
    let _ = tx.send(Event::Status { running, pending });
    Ack::Applied
}

/// Query the shared store for current queue counts
fn db_arc_counts(db: &Arc<Mutex<Sqlite>>) -> (usize, usize) {
    match db.lock() {
        Ok(d) => d.task_counts(),
        Err(_) => (0, 0),
    }
}
