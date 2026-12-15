//! SQLite schema and CRUD for tasks, task models, logs and source credentials.
//!
//! The connection is not `Sync`, so callers share the store through
//! `Arc<Mutex<Sqlite>>` (see `state::AppState`). Reads take `&self`, writes
//! take `&mut self`; both are only ever reached while the mutex is held.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, Row};

/// Lifecycle phase of a dispatch task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Queued,
    Connect,
    Transfer,
    Verify,
    Done,
}

impl State {
    pub fn as_str(&self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Connect => "connect",
            State::Transfer => "transfer",
            State::Verify => "verify",
            State::Done => "done",
        }
    }

    pub fn parse(s: &str) -> Option<State> {
        match s {
            "queued" => Some(State::Queued),
            "connect" => Some(State::Connect),
            "transfer" => Some(State::Transfer),
            "verify" => Some(State::Verify),
            "done" => Some(State::Done),
            _ => None,
        }
    }
}

/// Final outcome of a dispatch task.
///
/// Named `Outcome` (not `Result`) to avoid shadowing `std::result::Result`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// `success`: the transfer completed and no verification was requested
    Success,
    /// `verified`: the transfer completed and icheck verification passed
    Verified,
    /// `failed`: something failed; `fail_phase` says where
    Failed,
    /// `cancelled`: the operator cancelled the task before it finished
    Cancelled,
}

impl Outcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Success => "success",
            Outcome::Verified => "verified",
            Outcome::Failed => "failed",
            Outcome::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Outcome> {
        match s {
            "success" => Some(Outcome::Success),
            "verified" => Some(Outcome::Verified),
            "failed" => Some(Outcome::Failed),
            "cancelled" => Some(Outcome::Cancelled),
            // Legacy codes written before the outcome normalization.
            // The startup UPDATE rewrites stored rows, but parsing them
            // keeps old dumps and tests from losing their result.
            "skip" | "noanchor" => Some(Outcome::Success),
            "pass" => Some(Outcome::Verified),
            "fail" => Some(Outcome::Failed),
            _ => None,
        }
    }
}

/// A single dispatch task row.
#[derive(Debug, Clone)]
pub struct Task {
    pub id: i64,
    pub created_at: i64,
    pub ip: String,
    pub user: String,
    pub state: State,
    pub result: Option<Outcome>,
    pub progress: f32,
    pub speed: u64,
    pub transferred: u64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    /// Agent hostname that claimed the task (audit only)
    pub agent_id: Option<String>,
    /// When the current attempt was handed out
    pub assigned_at: Option<i64>,
    /// Unix seconds after which the lease is considered dead
    pub lease_expires_at: Option<i64>,
    /// Requeue count; claim refuses tasks at the retry limit
    pub attempts: i64,
    /// Bumped on every (re)claim; reports carry it to reject stale attempts
    pub generation: i64,
    /// Highest applied report sequence (dedup cursor)
    pub report_seq: i64,
    /// Agent id this task is routed to; None = any agent
    pub requested_agent: Option<String>,
    /// Task-level landing root on the target machine. None = the claiming
    /// agent's own `IMS_TARGET_ROOT` default applies
    pub target_root: Option<String>,
    /// Which phase a terminal Fail died in ("connect"/"transfer"/
    /// "verify"/"remove_key"); None = the task did not fail (or predates
    /// the field)
    pub fail_phase: Option<String>,
}

/// One model within a dispatch task.
#[derive(Debug, Clone)]
pub struct TaskModel {
    pub author: String,
    pub name: String,
    pub size_bytes: u64,
    pub files: u64,
    pub anchored: bool,
    pub verify: bool,
    /// Repository platform this model was selected from (the catalog's
    /// first-level directory). Empty = two-level layout. Part of the
    /// model identity: same author+name from different platforms is two
    /// distinct rows everywhere — task_models, claim payloads and paths.
    pub platform: String,
}

/// One log line for a task.
#[derive(Debug, Clone)]
pub struct TaskLog {
    pub seq: i64,
    pub ts: i64,
    pub line: String,
}

/// SQLite-backed store.
pub struct Sqlite {
    conn: Connection,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// One registered transfer agent as stored in the agents table
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRow {
    pub agent_id: String,
    pub registered_at: i64,
    pub last_seen: i64,
    /// Socket address the agent last connected from, when known
    pub last_ip: Option<String>,
}

/// One agent credential row. Only the SHA-256 hex of the token is
/// stored; the plaintext exists solely in the create response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTokenRow {
    pub row_id: i64,
    pub agent_id: String,
    pub token_hash: String,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    /// Last socket address the bound agent connected from (registry join)
    pub last_ip: Option<String>,
}

/// One model-history entry: the task identity plus its two dates.
/// Size is not exposed (the detail view shows tasks, not file stats).
#[derive(Debug, Clone)]
pub struct ModelHistoryEntry {
    pub id: i64,
    pub ip: String,
    pub state: State,
    pub result: Option<Outcome>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

impl Sqlite {
    /// Open (creating if needed) the database and ensure the schema exists.
    pub fn open(path: &str) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        let store = Sqlite { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> rusqlite::Result<()> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS tasks (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                created_at INTEGER NOT NULL,
                ip TEXT NOT NULL,
                user TEXT NOT NULL,
                state TEXT NOT NULL DEFAULT 'queued',
                result TEXT,
                progress REAL NOT NULL DEFAULT 0,
                speed INTEGER NOT NULL DEFAULT 0,
                transferred INTEGER NOT NULL DEFAULT 0,
                started_at INTEGER,
                finished_at INTEGER,
                target_root TEXT
            );
            CREATE TABLE IF NOT EXISTS task_models (
                task_id INTEGER NOT NULL,
                author TEXT NOT NULL,
                name TEXT NOT NULL,
                platform TEXT NOT NULL DEFAULT '',
                size_bytes INTEGER NOT NULL,
                files INTEGER NOT NULL,
                anchored INTEGER NOT NULL,
                verify INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS task_logs (
                task_id INTEGER NOT NULL,
                seq INTEGER NOT NULL,
                ts INTEGER NOT NULL,
                line TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS source_credentials (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                host TEXT NOT NULL UNIQUE,
                user TEXT NOT NULL,
                enc_pass BLOB NOT NULL
            );
            CREATE TABLE IF NOT EXISTS users (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL UNIQUE,
                role TEXT NOT NULL DEFAULT 'user',
                pass_hash TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS agents (
                agent_id TEXT PRIMARY KEY,
                registered_at INTEGER NOT NULL,
                last_seen INTEGER NOT NULL,
                last_ip TEXT
            );
            CREATE TABLE IF NOT EXISTS agent_tokens (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                agent_id TEXT NOT NULL,
                token_hash TEXT NOT NULL UNIQUE,
                created_at INTEGER NOT NULL,
                revoked_at INTEGER
            );",
        )?;

        // Lease/claim columns for the pull-based agent dispatch model.
        // Each ALTER runs separately so a legacy database that already has
        // some (or all) of them upgrades painlessly.
        let lease_columns = [
            "ALTER TABLE tasks ADD COLUMN agent_id TEXT",
            "ALTER TABLE tasks ADD COLUMN assigned_at INTEGER",
            "ALTER TABLE tasks ADD COLUMN lease_expires_at INTEGER",
            "ALTER TABLE tasks ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE tasks ADD COLUMN generation INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE tasks ADD COLUMN report_seq INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE tasks ADD COLUMN requested_agent TEXT",
            "ALTER TABLE tasks ADD COLUMN target_root TEXT",
            "ALTER TABLE tasks ADD COLUMN fail_phase TEXT",
        ];
        let model_columns =
            ["ALTER TABLE task_models ADD COLUMN platform TEXT NOT NULL DEFAULT ''"];
        let agent_columns = ["ALTER TABLE agents ADD COLUMN last_ip TEXT"];
        for stmt in lease_columns
            .iter()
            .chain(model_columns.iter())
            .chain(agent_columns.iter())
        {
            // A duplicate column means the migration already ran; safe to skip.
            // SQLite reports it as SQLITE_ERROR (extended code 1).
            if let Err(rusqlite::Error::SqliteFailure(e, _)) = self.conn.execute(stmt, []) {
                if e.extended_code != 1 {
                    return Err(rusqlite::Error::SqliteFailure(e, None));
                }
            }
        }

        // Normalize the pre-alpha.9 outcome codes in place. Idempotent:
        // the WHERE clauses make every startup a no-op once converted.
        // pass -> verified, skip/noanchor -> success, fail -> failed.
        self.conn.execute_batch(
            "UPDATE tasks SET result='verified' WHERE result='pass';
             UPDATE tasks SET result='success' WHERE result IN ('skip','noanchor');
             UPDATE tasks SET result='failed' WHERE result='fail';",
        )?;

        // Covering index for the per-task log lookups (task_logs has no
        // primary key): seq-ordered reads and the max-seq batch query both
        // scan this instead of the whole table.
        self.conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_task_logs_task_seq ON task_logs (task_id, seq)",
            [],
        )?;
        Ok(())
    }

    /// Seed the initial `admin` user when the users table is empty.
    ///
    /// Password resolution:
    /// 1. `IMS_ADMIN_PASSWORD` when set and non-empty
    /// 2. otherwise a random 24-character base64url password, returned
    ///    to the caller so startup can print it exactly once
    ///
    /// Returns `Some(password)` only when a password was generated. The
    /// plaintext is never stored: the database holds the Argon2 hash.
    pub fn seed_admin(&mut self) -> rusqlite::Result<Option<String>> {
        if self.user_count()? > 0 {
            return Ok(None);
        }
        let configured = std::env::var("IMS_ADMIN_PASSWORD")
            .ok()
            .filter(|p| !p.trim().is_empty());
        match configured {
            Some(password) => {
                self.seed_admin_with_password(&password)?;
                Ok(None)
            }
            None => {
                let password = random_admin_password();
                self.seed_admin_with_password(&password)?;
                Ok(Some(password))
            }
        }
    }

    /// Deterministic seeding variant: create `admin` with `password`
    /// only while the users table is empty. Used by tests and by
    /// deployments that provision the first account themselves.
    pub fn seed_admin_with_password(&mut self, password: &str) -> rusqlite::Result<()> {
        if self.user_count()? > 0 {
            return Ok(());
        }
        let hash = crate::auth::hash_password(password);
        self.conn.execute(
            "INSERT INTO users (name, role, pass_hash) VALUES ('admin', 'admin', ?1)",
            params![hash],
        )?;
        Ok(())
    }

    fn user_count(&self) -> rusqlite::Result<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
    }

    /// List all users as (id, name, role).
    pub fn list_users(&self) -> Vec<(i64, String, String)> {
        let mut stmt = match self
            .conn
            .prepare("SELECT id, name, role FROM users ORDER BY id")
        {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map(|rows| rows.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    /// Fetch a user's (id, role, pass_hash) by name.
    pub fn get_user(&self, name: &str) -> Option<(i64, String, String)> {
        self.conn
            .query_row(
                "SELECT id, role, pass_hash FROM users WHERE name = ?1",
                [name],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .ok()
    }

    /// Fetch a user's (id, role, pass_hash) by id.
    pub fn get_user_by_id(&self, id: i64) -> Option<(i64, String, String)> {
        self.conn
            .query_row(
                "SELECT id, role, pass_hash FROM users WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .ok()
    }

    /// Insert a new user; returns false if the name is taken.
    pub fn insert_user(&mut self, name: &str, role: &str, pass_hash: &str) -> bool {
        self.conn
            .execute(
                "INSERT INTO users (name, role, pass_hash) VALUES (?1, ?2, ?3)",
                params![name, role, pass_hash],
            )
            .is_ok()
    }

    /// Delete a user by id. The last remaining admin cannot be deleted; the
    /// caller is responsible for guarding that invariant.
    pub fn delete_user(&mut self, id: i64) -> rusqlite::Result<()> {
        self.conn
            .execute("DELETE FROM users WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Update a user's password hash.
    pub fn set_user_password(&mut self, id: i64, pass_hash: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE users SET pass_hash = ?1 WHERE id = ?2",
            params![pass_hash, id],
        )?;
        Ok(())
    }

    /// Update a user's role.
    pub fn set_user_role(&mut self, id: i64, role: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE users SET role = ?1 WHERE id = ?2",
            params![role, id],
        )?;
        Ok(())
    }

    /// Insert a task and return its id. `requested_agent` routes the
    /// task to one agent id; None means any agent may claim it.
    /// `target_root` overrides the landing root for this one task;
    /// None = the claiming agent's own `IMS_TARGET_ROOT` default.
    pub fn insert_task(
        &mut self,
        ip: &str,
        user: &str,
        requested_agent: Option<&str>,
        target_root: Option<&str>,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO tasks (created_at, ip, user, state, requested_agent, target_root)
             VALUES (?1, ?2, ?3, 'queued', ?4, ?5)",
            params![now(), ip, user, requested_agent, target_root],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Insert the model list for a task, atomically.
    pub fn insert_models(&mut self, task_id: i64, models: &[TaskModel]) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO task_models (task_id, author, name, platform, size_bytes, files, anchored, verify)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for m in models {
                stmt.execute(params![
                    task_id,
                    m.author,
                    m.name,
                    m.platform,
                    m.size_bytes as i64,
                    m.files as i64,
                    m.anchored as i64,
                    m.verify as i64
                ])?;
            }
        }
        tx.commit()
    }

    /// Append a log line, assigning the next `seq` for the task.
    pub fn append_log(&mut self, task_id: i64, line: &str) -> rusqlite::Result<()> {
        let seq: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM task_logs WHERE task_id = ?1",
            [task_id],
            |row| row.get(0),
        )?;
        self.conn.execute(
            "INSERT INTO task_logs (task_id, seq, ts, line) VALUES (?1, ?2, ?3, ?4)",
            params![task_id, seq, now(), line],
        )?;
        Ok(())
    }

    /// Advance a task's state, outcome and transfer counters.
    pub fn set_state(
        &mut self,
        task_id: i64,
        state: State,
        result: Option<Outcome>,
        progress: f32,
        speed: u64,
        transferred: u64,
    ) -> rusqlite::Result<()> {
        let ts = now();
        let result = result.map(|r| r.as_str().to_string());
        self.conn.execute(
            "UPDATE tasks
             SET state = ?1, result = ?2, progress = ?3, speed = ?4, transferred = ?5,
                 lease_expires_at = CASE WHEN ?1 = 'done' THEN NULL ELSE lease_expires_at END,
                 finished_at = CASE WHEN ?1 = 'done' THEN ?6 ELSE finished_at END
             WHERE id = ?7",
            params![
                state.as_str(),
                result,
                progress,
                speed as i64,
                transferred as i64,
                ts,
                task_id
            ],
        )?;
        if state != State::Queued {
            self.conn.execute(
                "UPDATE tasks SET started_at = COALESCE(started_at, ?1) WHERE id = ?2",
                params![ts, task_id],
            )?;
        }
        Ok(())
    }

    /// Physically delete one task with its model and log rows. Returns
    /// `false` when the task does not exist. One transaction: a partial
    /// delete can never leave orphan model/log rows behind.
    pub fn delete_task(&mut self, id: i64) -> rusqlite::Result<bool> {
        let tx = self.conn.transaction()?;
        let removed = tx.execute("DELETE FROM tasks WHERE id = ?1", [id])?;
        if removed == 0 {
            // Dropping the transaction rolls back nothing-changed
            return Ok(false);
        }
        tx.execute("DELETE FROM task_models WHERE task_id = ?1", [id])?;
        tx.execute("DELETE FROM task_logs WHERE task_id = ?1", [id])?;
        tx.commit()?;
        Ok(true)
    }

    /// Physically delete every finished (`done`) task with its model and
    /// log rows; returns how many tasks were removed. Children first,
    /// scoped to exactly the rows about to disappear.
    pub fn delete_done_tasks(&mut self) -> rusqlite::Result<usize> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM task_models WHERE task_id IN (SELECT id FROM tasks WHERE state = 'done')",
            [],
        )?;
        tx.execute(
            "DELETE FROM task_logs WHERE task_id IN (SELECT id FROM tasks WHERE state = 'done')",
            [],
        )?;
        let deleted = tx.execute("DELETE FROM tasks WHERE state = 'done'", [])?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Record which phase a terminal Fail died in. Called by the report
    /// applier when a Fail report carries a phase; requeueing clears it
    /// implicitly (the next attempt writes its own verdict) and the
    /// terminal report rewrites it for good.
    pub fn set_fail_phase(&mut self, task_id: i64, phase: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE tasks SET fail_phase = ?1 WHERE id = ?2",
            params![phase, task_id],
        )?;
        Ok(())
    }

    /// Clear the recorded failure phase (a requeued attempt starts clean)
    pub fn clear_fail_phase(&mut self, task_id: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE tasks SET fail_phase = NULL WHERE id = ?1",
            params![task_id],
        )?;
        Ok(())
    }

    pub fn get_task(&self, id: i64) -> Option<Task> {
        self.conn
            .query_row(
                &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?1"),
                [id],
                task_from_row,
            )
            .ok()
    }

    /// List tasks, newest first.
    pub fn list_tasks(&self) -> Vec<Task> {
        let mut stmt = match self.conn.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM tasks ORDER BY id DESC"
        )) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = match stmt.query_map([], task_from_row) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        rows.filter_map(|r| r.ok()).collect()
    }

    /// Return (running, pending) task counts. `running` = connect/transfer/
    /// verify, `pending` = queued.
    pub fn task_counts(&self) -> (usize, usize) {
        let mut stmt = match self.conn.prepare("SELECT state FROM tasks") {
            Ok(s) => s,
            Err(_) => return (0, 0),
        };
        let mut running = 0;
        let mut pending = 0;
        if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) {
            for r in rows.flatten() {
                match State::parse(&r) {
                    Some(State::Queued) => pending += 1,
                    Some(State::Connect) | Some(State::Transfer) | Some(State::Verify) => {
                        running += 1
                    }
                    _ => {}
                }
            }
        }
        (running, pending)
    }

    /// Per-model dispatch statistics, fully derived (no table, no
    /// counter, no trigger — the red line of this feature): one GROUP BY
    /// over task_models JOIN tasks. "Dispatch" is attempt-based: every
    /// task row counts, the moment it is created — all terminal states,
    /// in-flight and cancelled included. Returns (author, name) ->
    /// (dispatch_count, last_dispatch_at = MAX(tasks.created_at)), keyed by
    /// the (platform, author, name) identity - same-name dual-source models
    /// are distinct rows.
    /// Models never dispatched simply do not appear; the caller merges
    /// them as 0/null from the catalog side.
    pub fn dispatch_stats(&self) -> HashMap<(String, String, String), (i64, Option<i64>)> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT m.platform, m.author, m.name, COUNT(*) AS dispatch_count, MAX(t.created_at) AS last_dispatch_at
             FROM task_models m
             JOIN tasks t ON t.id = m.task_id
             GROUP BY m.platform, m.author, m.name",
        ) else {
            return HashMap::new();
        };
        let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                (
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ),
                (row.get::<_, i64>(3)?, row.get::<_, Option<i64>>(4)?),
            ))
        }) else {
            return HashMap::new();
        };
        rows.filter_map(|r| r.ok()).collect()
    }

    pub fn task_models(&self, id: i64) -> Vec<TaskModel> {
        let mut stmt = match self.conn.prepare(
            "SELECT author, name, platform, size_bytes, files, anchored, verify
             FROM task_models WHERE task_id = ?1 ORDER BY rowid",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = match stmt.query_map([id], |row| {
            Ok(TaskModel {
                author: row.get("author")?,
                name: row.get("name")?,
                platform: row.get("platform")?,
                size_bytes: row.get::<_, i64>("size_bytes")? as u64,
                files: row.get::<_, i64>("files")? as u64,
                anchored: row.get::<_, i64>("anchored")? != 0,
                verify: row.get::<_, i64>("verify")? != 0,
            })
        }) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        rows.filter_map(|r| r.ok()).collect()
    }

    /// Every task that ever included this exact model — identity is the
    /// (platform, author, name) triple (same author+name from different
    /// platforms are distinct models), newest first. The join is on the
    /// business record only — trace tables are never consulted.
    pub fn model_history(
        &self,
        platform: &str,
        author: &str,
        name: &str,
    ) -> Vec<ModelHistoryEntry> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT t.id, t.ip, t.state, t.result, t.created_at, t.finished_at
             FROM tasks t
             JOIN task_models m ON m.task_id = t.id
             WHERE m.platform = ?1 AND m.author = ?2 AND m.name = ?3
             ORDER BY t.created_at DESC, t.id DESC",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![platform, author, name], |row| {
            let state: String = row.get(2)?;
            let result: Option<String> = row.get(3)?;
            Ok(ModelHistoryEntry {
                id: row.get(0)?,
                ip: row.get(1)?,
                state: State::parse(&state).unwrap_or(State::Queued),
                result: result.and_then(|r| Outcome::parse(&r)),
                created_at: row.get(4)?,
                finished_at: row.get(5)?,
            })
        }) else {
            return Vec::new();
        };
        rows.filter_map(|r| r.ok()).collect()
    }

    pub fn task_logs(&self, id: i64) -> Vec<TaskLog> {
        let mut stmt = match self
            .conn
            .prepare("SELECT seq, ts, line FROM task_logs WHERE task_id = ?1 ORDER BY seq ASC")
        {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = match stmt.query_map([id], |row| {
            Ok(TaskLog {
                seq: row.get("seq")?,
                ts: row.get("ts")?,
                line: row.get("line")?,
            })
        }) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        rows.filter_map(|r| r.ok()).collect()
    }

    /// The last log line of every given task, in one query — the board
    /// shows it as the failure badge's reason. Error-preferring: the
    /// newest line that looks like an error wins over the plain newest
    /// line, so a task that failed and then logged something trivial
    /// still explains itself. Detection is a substring test on the
    /// lowercased line — agent log lines are free-form ("connect
    /// failed: ...", "remove_key failed").
    pub fn last_log_lines(&self, task_ids: &[i64]) -> HashMap<i64, String> {
        if task_ids.is_empty() {
            return HashMap::new();
        }
        let placeholders = task_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT task_id, line FROM task_logs
             WHERE task_id IN ({placeholders})
             ORDER BY seq ASC"
        );
        let Ok(mut stmt) = self.conn.prepare(&sql) else {
            return HashMap::new();
        };
        let params: Vec<&i64> = task_ids.iter().collect();
        let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(params), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        }) else {
            return HashMap::new();
        };
        // Rows arrive oldest-first; keep per-task newest line and newest
        // error-looking line as we go
        let mut last: HashMap<i64, String> = HashMap::new();
        let mut last_err: HashMap<i64, String> = HashMap::new();
        for row in rows.flatten() {
            let (id, line) = row;
            let lower = line.to_lowercase();
            if lower.contains("fail") || lower.contains("error") {
                last_err.insert(id, line.clone());
            }
            last.insert(id, line);
        }
        // An error-looking line is the better explanation when one exists
        for (id, err) in last_err {
            last.insert(id, err);
        }
        last
    }

    // The source_credentials table is kept (rows survive; migration does not
    // drop data) but its API is gone: the dispatcher no longer reaches the
    // source node itself — the transfer agent enumerates the catalog locally
    // and reports it, so the stored credential fed nothing.

    /// Atomically claim the oldest claimable task for an agent.
    ///
    /// Claimable = still open (queued or mid-flight) with no outstanding
    /// lease row and attempts below the retry limit, and either unassigned
    /// (requested_agent IS NULL) or routed to this caller. The winner gets
    /// its generation bumped (used by reports to reject stale attempts),
    /// plus agent/assignment/lease stamps. Returns (task_id, new_generation).
    pub fn claim_task(
        &mut self,
        agent_id: &str,
        lease_secs: i64,
        max_attempts: i64,
    ) -> Option<(i64, i64)> {
        let ts = now();
        let tx = self.conn.unchecked_transaction().ok()?;
        let row: (i64, i64) = tx
            .query_row(
                "SELECT id, generation FROM tasks
                 WHERE state != 'done'
                   AND lease_expires_at IS NULL
                   AND attempts < ?1
                   AND (requested_agent IS NULL OR requested_agent = ?2)
                 ORDER BY id LIMIT 1",
                params![max_attempts, agent_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()?;
        let (task_id, old_gen) = row;
        tx.execute(
            "UPDATE tasks
             SET agent_id = ?1, assigned_at = ?2, lease_expires_at = ?3, generation = ?4
             WHERE id = ?5",
            params![agent_id, ts, ts + lease_secs, old_gen + 1, task_id],
        )
        .ok()?;
        tx.commit().ok()?;
        Some((task_id, old_gen + 1))
    }

    /// Send a task back to the queue after a failed or expired attempt:
    /// clear the lease, bump attempts, drop any result, and reset the
    /// report dedup cursor so the fresh attempt's seq=1 report is not
    /// swallowed as a duplicate (straggler reports from the old attempt
    /// are still rejected by the generation check).
    pub fn requeue_task(&mut self, task_id: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE tasks
             SET state = 'queued', lease_expires_at = NULL, agent_id = NULL,
                 attempts = attempts + 1, result = NULL, report_seq = 0
             WHERE id = ?1",
            [task_id],
        )?;
        Ok(())
    }

    /// Extend the lease of a running task (heartbeat/progress renewals)
    pub fn set_lease(&mut self, task_id: i64, lease_secs: i64) -> rusqlite::Result<()> {
        let ts = now();
        self.conn.execute(
            "UPDATE tasks SET lease_expires_at = ?1 WHERE id = ?2",
            params![ts + lease_secs, task_id],
        )?;
        Ok(())
    }

    /// Advance the report dedup cursor to seq (monotonic, caller-checked)
    pub fn bump_report_seq(&mut self, task_id: i64, seq: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE tasks SET report_seq = ?1 WHERE id = ?2",
            params![seq, task_id],
        )?;
        Ok(())
    }

    /// Test/ops helper: set the lease expiry to an absolute unix timestamp
    /// (no cfg(test) guard: integration tests reach the lib as an external crate)
    pub fn set_lease_expiry(&mut self, task_id: i64, expiry: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE tasks SET lease_expires_at = ?1 WHERE id = ?2",
            params![expiry, task_id],
        )?;
        Ok(())
    }

    /// Auto-register an agent on first contact and refresh its last_seen
    /// on every later touch. registered_at is set only on INSERT.
    pub fn touch_agent(
        &mut self,
        agent_id: &str,
        ts: i64,
        last_ip: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO agents (agent_id, registered_at, last_seen, last_ip)
             VALUES (?1, ?2, ?2, ?3)
             ON CONFLICT(agent_id) DO UPDATE SET last_seen = ?2, last_ip = ?3",
            params![agent_id, ts, last_ip],
        )?;
        Ok(())
    }

    /// All registered agents ordered by agent_id, filtered to the agents
    /// that can actually authenticate: an agent with at least one active
    /// credential row, or — in legacy mode where no credential exists at
    /// all — every agent. Revoking a machine's last credential drops it
    /// from the registry instead of leaving a zombie online row.
    pub fn list_agents(&self) -> Vec<AgentRow> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT a.agent_id, a.registered_at, a.last_seen, a.last_ip
             FROM agents a
             WHERE EXISTS (
                 SELECT 1 FROM agent_tokens t
                 WHERE t.agent_id = a.agent_id AND t.revoked_at IS NULL
             )
             OR NOT EXISTS (SELECT 1 FROM agent_tokens WHERE revoked_at IS NULL)
             ORDER BY a.agent_id",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |r| {
            Ok(AgentRow {
                agent_id: r.get(0)?,
                registered_at: r.get(1)?,
                last_seen: r.get(2)?,
                last_ip: r.get(3)?,
            })
        }) else {
            return Vec::new();
        };
        rows.filter_map(|r| r.ok()).collect()
    }

    /// Store a new agent credential by its SHA-256 hex. The unique
    /// constraint on token_hash rejects duplicates.
    pub fn insert_agent_token(
        &mut self,
        agent_id: &str,
        token_hash: &str,
        ts: i64,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO agent_tokens (agent_id, token_hash, created_at)
             VALUES (?1, ?2, ?3)",
            params![agent_id, token_hash, ts],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// The active (not revoked) credential row for a token hash, if any
    pub fn find_active_token(&self, token_hash: &str) -> Option<AgentTokenRow> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT id, agent_id, token_hash, created_at, revoked_at
             FROM agent_tokens WHERE token_hash = ?1 AND revoked_at IS NULL",
        ) else {
            return None;
        };
        let Ok(mut rows) = stmt.query(params![token_hash]) else {
            return None;
        };
        rows.next().ok().flatten().map(|r| AgentTokenRow {
            row_id: r.get(0).expect("id"),
            agent_id: r.get(1).expect("agent_id"),
            token_hash: r.get(2).expect("token_hash"),
            created_at: r.get(3).expect("created_at"),
            revoked_at: r.get(4).expect("revoked_at"),
            // Not selected in the auth path; the registry join is only
            // for the token LIST, so leave it absent here
            last_ip: None,
        })
    }

    /// Mark a credential revoked; false when the id does not exist
    pub fn revoke_agent_token(&mut self, row_id: i64) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE agent_tokens SET revoked_at = ?1
             WHERE id = ?2 AND revoked_at IS NULL",
            params![now(), row_id],
        )?;
        Ok(n > 0)
    }

    /// Every credential row, newest first, revoked rows included. The
    /// bound agent's last known socket address rides along for the
    /// registry list UI (NULL when that agent never connected).
    pub fn list_agent_tokens(&self) -> Vec<AgentTokenRow> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT t.id, t.agent_id, t.token_hash, t.created_at, t.revoked_at, a.last_ip
             FROM agent_tokens t
             LEFT JOIN agents a ON a.agent_id = t.agent_id
             ORDER BY t.created_at DESC, t.id DESC",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |r| {
            Ok(AgentTokenRow {
                row_id: r.get(0)?,
                agent_id: r.get(1)?,
                token_hash: r.get(2)?,
                created_at: r.get(3)?,
                revoked_at: r.get(4)?,
                last_ip: r.get(5)?,
            })
        }) else {
            return Vec::new();
        };
        rows.filter_map(|r| r.ok()).collect()
    }

    /// Physically delete a credential row. Callers enforce that only
    /// already-revoked rows may be deleted (an active credential must be
    /// revoked first), so this just removes the audit record.
    pub fn delete_agent_token(&mut self, row_id: i64) -> rusqlite::Result<bool> {
        let n = self
            .conn
            .execute("DELETE FROM agent_tokens WHERE id = ?1", params![row_id])?;
        Ok(n > 0)
    }

    /// How many active credentials exist — zero gates the legacy
    /// global-token fallback in the auth middleware
    pub fn count_active_agent_tokens(&self) -> i64 {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM agent_tokens WHERE revoked_at IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0)
    }

    /// Physically delete one agent's registry row. Business data (tasks,
    /// logs, models) is never touched; the caller only uses this for
    /// agents that can no longer authenticate.
    pub fn delete_agent(&mut self, agent_id: &str) -> rusqlite::Result<bool> {
        let n = self
            .conn
            .execute("DELETE FROM agents WHERE agent_id = ?1", params![agent_id])?;
        Ok(n > 0)
    }

    /// Row count of the raw agents table — tests assert physical
    /// deletion, not the credential-filtered `list_agents` view
    pub fn count_agent_rows(&self) -> i64 {
        self.conn
            .query_row("SELECT COUNT(*) FROM agents", [], |r| r.get(0))
            .unwrap_or(0)
    }

    /// Enforce the no-trace principle at startup, before `seed_admin`.
    ///
    /// Trace data (agent registry rows, revoked credential rows) is
    /// ephemeral state a fresh deployment should not inherit; business
    /// data (tasks, task models, task logs, users) is never touched.
    ///
    /// Order matters, and is one transaction:
    /// 1. Delete every revoked credential row. Doing this FIRST means a
    ///    revoked credential can never resurrect legacy mode below.
    /// 2. Now count the surviving (active) credential rows:
    ///    - some exist: keep exactly the agents bound to an active
    ///      credential; registry rows for credential-less agents are
    ///      stale traces (e.g. an agent whose credentials were all
    ///      revoked in a previous run) and go.
    ///    - none exist: pure legacy mode (no credential has ever been
    ///      minted, or all were revoked). Registered agents were
    ///      transient legacy rows; wipe them all — a live agent
    ///      re-registers on its next claim (within one poll cycle).
    pub fn purge_traces(&mut self) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM agent_tokens WHERE revoked_at IS NOT NULL", [])?;
        let active: i64 = tx.query_row(
            "SELECT COUNT(*) FROM agent_tokens WHERE revoked_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        if active > 0 {
            // Keep only agents an active credential still vouches for
            tx.execute(
                "DELETE FROM agents WHERE agent_id NOT IN
                 (SELECT agent_id FROM agent_tokens WHERE revoked_at IS NULL)",
                [],
            )?;
        } else {
            // Pure legacy: every registry row is a transient trace
            tx.execute("DELETE FROM agents", [])?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// Random bootstrap password: 18 random bytes rendered as 24 base64url
/// characters, no padding. Used only when `IMS_ADMIN_PASSWORD` is unset
/// and the users table is empty.
fn random_admin_password() -> String {
    use base64::Engine;
    use rand::RngCore;
    let mut bytes = [0u8; 18];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn task_from_row(row: &Row) -> rusqlite::Result<Task> {
    let state: String = row.get("state")?;
    let result: Option<String> = row.get("result")?;
    Ok(Task {
        id: row.get("id")?,
        created_at: row.get("created_at")?,
        ip: row.get("ip")?,
        user: row.get("user")?,
        state: State::parse(&state).unwrap_or(State::Queued),
        result: result.and_then(|r| Outcome::parse(&r)),
        progress: row.get("progress")?,
        speed: row.get::<_, i64>("speed")? as u64,
        transferred: row.get::<_, i64>("transferred")? as u64,
        started_at: row.get("started_at")?,
        finished_at: row.get("finished_at")?,
        agent_id: row.get("agent_id")?,
        assigned_at: row.get("assigned_at")?,
        lease_expires_at: row.get("lease_expires_at")?,
        attempts: row.get("attempts")?,
        generation: row.get("generation")?,
        report_seq: row.get("report_seq")?,
        requested_agent: row.get("requested_agent")?,
        target_root: row.get("target_root")?,
        fail_phase: row.get("fail_phase")?,
    })
}

/// Columns every task query selects (lease fields included)
const TASK_COLUMNS: &str = "id, created_at, ip, user, state, result, progress, speed, \
transferred, started_at, finished_at, agent_id, assigned_at, lease_expires_at, \
attempts, generation, report_seq, requested_agent, target_root, fail_phase";

#[cfg(test)]
mod seed_tests {
    use super::*;

    /// Deterministic seeding creates the admin exactly once and stores
    /// only a verifiable hash.
    #[test]
    fn seed_admin_with_password_creates_admin_once() {
        let mut db = Sqlite::open(":memory:").unwrap();
        db.seed_admin_with_password("s3cret-bootstrap").unwrap();
        let (_, role, hash) = db.get_user("admin").expect("admin row");
        assert_eq!(role, "admin");
        assert!(crate::auth::verify_password("s3cret-bootstrap", &hash));
        assert!(!crate::auth::verify_password("admin", &hash));

        // A second seed must not overwrite the existing account
        db.seed_admin_with_password("different").unwrap();
        let (_, _, hash) = db.get_user("admin").unwrap();
        assert!(crate::auth::verify_password("s3cret-bootstrap", &hash));
    }

    /// The random path returns a fresh, non-empty password that actually
    /// unlocks the seeded admin; the plaintext is not reused.
    #[test]
    fn random_admin_password_is_strong_and_verifiable() {
        let pw = random_admin_password();
        assert_eq!(pw.len(), 24, "18 raw bytes -> 24 base64url chars");
        assert!(!pw.contains('='), "url-safe no-pad alphabet");
        let mut db = Sqlite::open(":memory:").unwrap();
        db.seed_admin_with_password(&pw).unwrap();
        let (_, _, hash) = db.get_user("admin").unwrap();
        assert!(crate::auth::verify_password(&pw, &hash));
    }
}
