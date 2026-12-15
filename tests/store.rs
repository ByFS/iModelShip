use ims::store::db::{Outcome, Sqlite, State, TaskModel};

#[test]
fn store_roundtrip_task_models_logs() {
    let mut db = Sqlite::open(":memory:").expect("open in-memory db");

    let id = db
        .insert_task("10.0.0.5", "root", None, None)
        .expect("insert task");

    let models = vec![
        TaskModel {
            author: "Qwen".into(),
            name: "Qwen3-VL-2B-Instruct".into(),
            size_bytes: 4_000_000_000,
            files: 12,
            anchored: true,
            verify: true,
            platform: String::new(),
        },
        TaskModel {
            author: "OpenBMB".into(),
            name: "MiniCPM5-1B".into(),
            size_bytes: 1_000_000_000,
            files: 8,
            anchored: false,
            verify: false,
            platform: String::new(),
        },
    ];
    db.insert_models(id, &models).expect("insert models");

    db.append_log(id, "connect ok").expect("append log");
    db.append_log(id, "rsync start").expect("append log");

    db.set_state(
        id,
        State::Done,
        Some(Outcome::Verified),
        1.0,
        88_000_000,
        4_000_000_000,
    )
    .expect("set state");

    let tasks = db.list_tasks();
    assert_eq!(tasks.len(), 1);

    let task = db.get_task(id).expect("get task");
    assert_eq!(task.state, State::Done);
    assert_eq!(task.result, Some(Outcome::Verified));

    let models = db.task_models(id);
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].author, "Qwen");

    let logs = db.task_logs(id);
    assert_eq!(logs.len(), 2);
    assert_eq!(logs[0].seq, 1);
    assert_eq!(logs[1].seq, 2);
    assert_eq!(logs[0].line, "connect ok");
    assert_eq!(logs[1].line, "rsync start");
}

/// Claim returns the oldest claimable task, stamps agent/lease, bumps generation
#[test]
fn claim_task_claims_oldest_and_stamps_lease() {
    let mut db = Sqlite::open(":memory:").expect("open in-memory db");

    let first = db
        .insert_task("10.0.0.5", "root", None, None)
        .expect("insert task");
    let second = db
        .insert_task("10.0.0.6", "root", None, None)
        .expect("insert task");

    let (got1, gen1) = db
        .claim_task("agent-a", 60, 3)
        .expect("first claim should find a task");
    assert_eq!(got1, first, "oldest task claimed first");
    assert_eq!(gen1, 1, "first claim bumps generation to 1");

    let (got2, gen2) = db
        .claim_task("agent-a", 60, 3)
        .expect("second claim should find a task");
    assert_eq!(got2, second);
    assert_eq!(gen2, 1, "distinct tasks have independent generations");

    let t1 = db.get_task(first).expect("get claimed task");
    assert_eq!(t1.agent_id.as_deref(), Some("agent-a"));
    assert!(t1.lease_expires_at.is_some(), "lease stamped on claim");
    assert!(t1.assigned_at.is_some(), "assigned_at stamped on claim");

    let t2 = db.get_task(second).expect("get second claimed task");
    assert_eq!(t2.generation, 1);

    // A live lease on every task means nothing left to claim
    assert!(db.claim_task("agent-b", 60, 3).is_none());
}

/// Requeue makes the task claimable again with attempts bumped; at the
/// attempts limit the task is no longer claimable
#[test]
fn claim_task_skips_expired_lease_tasks_after_requeue() {
    let mut db = Sqlite::open(":memory:").expect("open in-memory db");

    let id = db
        .insert_task("10.0.0.5", "root", None, None)
        .expect("insert task");
    let (claimed, _) = db.claim_task("agent-a", 60, 3).expect("first claim");
    assert_eq!(claimed, id);

    // Move the lease into the past so the task looks reclaimable
    {
        let t = db.get_task(id).expect("get task");
        let expired = t.lease_expires_at.unwrap() - 120;
        db.set_lease_expiry(id, expired).expect("set expiry");
    }

    // An expired lease row still belongs to a (dead) attempt; claim must not
    // hand the task out while dispatch has not requeued it
    assert!(
        db.claim_task("agent-b", 60, 3).is_none(),
        "expired-lease task must not be handed out before explicit requeue"
    );

    // Explicit requeue (dispatch layer decides) bumps attempts and frees the row
    db.requeue_task(id).expect("requeue task");
    let t = db.get_task(id).expect("get requeued task");
    assert_eq!(t.state, State::Queued);
    assert_eq!(t.lease_expires_at, None);
    assert_eq!(t.agent_id, None);
    assert_eq!(t.attempts, 1);

    let (claimed2, gen2) = db
        .claim_task("agent-b", 60, 3)
        .expect("claim after requeue");
    assert_eq!(claimed2, id);
    assert_eq!(gen2, 2, "generation increments per new attempt");

    // Attempts at the limit: two more requeues reach attempts=3, not claimable
    db.requeue_task(id).expect("requeue 2");
    db.requeue_task(id).expect("requeue 3");
    let t = db.get_task(id).expect("get exhausted task");
    assert_eq!(t.attempts, 3);
    assert!(
        db.claim_task("agent-c", 60, 3).is_none(),
        "attempts at limit must not be claimable"
    );
}

/// Migration adds the new columns without touching pre-existing rows
#[test]
fn migrate_preserves_existing_rows() {
    // A real on-disk legacy file keeps its rows readable after migration
    let path = std::env::temp_dir().join(format!("ims-migrate-test-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let conn = rusqlite::Connection::open(&path).expect("open legacy file");
        conn.execute_batch(
            "CREATE TABLE tasks (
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
                finished_at INTEGER
            );
            INSERT INTO tasks (created_at, ip, user)
            VALUES (1700000000, '10.0.0.9', 'root');",
        )
        .expect("create legacy file schema");
    }
    let db = Sqlite::open(path.to_str().unwrap()).expect("migrate legacy file");
    let tasks = db.list_tasks();
    assert_eq!(tasks.len(), 1, "legacy row survives migration");
    assert_eq!(tasks[0].ip, "10.0.0.9");
    assert_eq!(tasks[0].attempts, 0, "new column defaults applied");
    assert_eq!(tasks[0].generation, 0);
    assert_eq!(tasks[0].report_seq, 0);
    assert_eq!(tasks[0].agent_id, None);
    let _ = std::fs::remove_file(&path);
}

/// Agents auto-register on first contact; repeat contacts refresh
/// last_seen but never rewrite registered_at
#[test]
fn agent_registration_upserts_last_seen() {
    let mut db = Sqlite::open(":memory:").expect("open in-memory db");

    db.touch_agent("net-a", 1700000000, Some("10.0.0.1"))
        .expect("first touch");
    let agents = db.list_agents();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].agent_id, "net-a");
    assert_eq!(agents[0].registered_at, 1700000000);
    assert_eq!(agents[0].last_seen, 1700000000);

    db.touch_agent("net-a", 1700000042, None)
        .expect("second touch");
    db.touch_agent("net-b", 1700000042, None)
        .expect("other agent");
    let agents = db.list_agents();
    assert_eq!(agents.len(), 2, "second agent registers separately");
    let a = agents
        .iter()
        .find(|r| r.agent_id == "net-a")
        .expect("net-a row");
    assert_eq!(a.last_seen, 1700000042, "last_seen refreshes");
    assert_eq!(
        a.registered_at, 1700000000,
        "registration time is immutable"
    );
}

/// A task with a requested_agent is only claimable by that agent; a NULL
/// requested_agent stays claimable by anyone (single-agent compat)
#[test]
fn claim_routes_task_to_requested_agent() {
    let mut db = Sqlite::open(":memory:").expect("open in-memory db");

    let t1 = db
        .insert_task("10.0.0.5", "root", Some("net-a"), None)
        .expect("insert routed task");
    let t2 = db
        .insert_task("10.0.0.6", "root", None, None)
        .expect("insert open task");

    // net-b skips the routed task and picks the open one (older id first
    // would be t1, routing makes it invisible to net-b)
    let (got, _) = db
        .claim_task("net-b", 60, 3)
        .expect("net-b claims open task");
    assert_eq!(got, t2, "routed task must be invisible to other agents");

    // net-a claims its routed task
    let (got, _) = db
        .claim_task("net-a", 60, 3)
        .expect("net-a claims routed task");
    assert_eq!(got, t1);

    // Queue is now exhausted for everyone
    assert!(db.claim_task("net-a", 60, 3).is_none());
    assert!(db.claim_task("net-b", 60, 3).is_none());
}

/// Agent tokens: insert, find active, revoke, list — hashes only, the
/// plaintext never touches the store
#[test]
fn agent_token_lifecycle() {
    let mut db = Sqlite::open(":memory:").expect("open in-memory db");

    let row1 = db
        .insert_agent_token("net-a", "hash-aaa", 1700000000)
        .expect("insert token 1");
    let row2 = db
        .insert_agent_token("net-b", "hash-bbb", 1700000042)
        .expect("insert token 2");

    // Active lookup hits and carries the bound agent id
    let found = db
        .find_active_token("hash-aaa")
        .expect("active token found");
    assert_eq!(found.row_id, row1);
    assert_eq!(found.agent_id, "net-a");
    assert_eq!(found.revoked_at, None);
    assert_eq!(db.count_active_agent_tokens(), 2);

    // Unknown hash finds nothing
    assert!(db.find_active_token("hash-zzz").is_none());

    // Revoke kills exactly the one row, immediately visible to lookups
    assert!(db.revoke_agent_token(row1).expect("revoke"));
    assert!(db.find_active_token("hash-aaa").is_none());
    assert_eq!(db.count_active_agent_tokens(), 1);
    assert!(db.find_active_token("hash-bbb").is_some());

    // List returns everything newest-first, revoked rows marked
    let all = db.list_agent_tokens();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].row_id, row2, "newest first");
    assert_eq!(all[0].revoked_at, None);
    assert!(
        all[1].revoked_at.is_some(),
        "revoked row carries its timestamp"
    );

    // Revoking an unknown id reports no-op instead of an error
    assert!(!db.revoke_agent_token(9999).expect("revoke unknown"));

    // A duplicate hash is rejected by the unique constraint
    assert!(db
        .insert_agent_token("net-c", "hash-bbb", 1700000050)
        .is_err());
}

/// The no-trace startup purge: revoked credential rows and orphan agent
/// registry rows are traces and never survive a restart; business data
/// (tasks, models, logs, users) is never touched.
#[test]
fn purge_traces_keeps_credentialed_agents_and_business_data() {
    let mut db = Sqlite::open(":memory:").expect("open in-memory db");

    // Business data that must survive the purge
    let task = db
        .insert_task("10.0.0.5", "root", None, None)
        .expect("insert task");
    db.insert_models(
        task,
        &[TaskModel {
            author: "Qwen".into(),
            name: "Qwen3-VL-2B-Instruct".into(),
            size_bytes: 4,
            files: 2,
            anchored: true,
            verify: false,
            platform: String::new(),
        }],
    )
    .expect("insert models");
    db.append_log(task, "business log line")
        .expect("append log");

    // net-a: one active credential — its registry row must survive
    db.insert_agent_token("net-a", "hash-aaa", 1700000000)
        .expect("insert");
    db.touch_agent("net-a", 1700000000, Some("10.0.0.1"))
        .expect("touch");

    // net-b: only a REVOKED credential — its registry row is a trace
    let revoked_row = db
        .insert_agent_token("net-b", "hash-bbb", 1700000042)
        .expect("insert");
    db.touch_agent("net-b", 1700000042, None).expect("touch");
    assert!(db.revoke_agent_token(revoked_row).expect("revoke"));

    // net-c: no credential at all — a legacy-mode registry row, also a trace
    db.touch_agent("net-c", 1700000042, None).expect("touch");

    db.purge_traces().expect("purge");

    // Active-credential agent kept; credential-less agents purged
    let agents = db.list_agents();
    assert_eq!(agents.len(), 1, "only net-a survives: {agents:?}");
    assert_eq!(agents[0].agent_id, "net-a");

    // The revoked credential row itself is gone (physically deleted)
    let tokens = db.list_agent_tokens();
    assert_eq!(tokens.len(), 1, "revoked row purged: {tokens:?}");
    assert_eq!(tokens[0].agent_id, "net-a");
    assert_eq!(tokens[0].revoked_at, None);

    // Business data untouched
    assert_eq!(db.list_tasks().len(), 1);
    assert_eq!(db.task_models(task).len(), 1);
    assert_eq!(db.task_logs(task).len(), 1);
}

/// Purge in pure legacy mode (no credential ever minted): every agent
/// registry row is a transient trace and the wipe is total.
#[test]
fn purge_traces_legacy_mode_wipes_all_agents() {
    let mut db = Sqlite::open(":memory:").expect("open in-memory db");

    db.touch_agent("net-a", 1700000000, None).expect("touch a");
    db.touch_agent("net-b", 1700000042, None).expect("touch b");

    db.purge_traces().expect("purge");

    assert!(db.list_agents().is_empty(), "legacy rows are all traces");
    // An agent re-registering after the purge works
    db.touch_agent("net-a", 1700000100, None).expect("re-touch");
    let agents = db.list_agents();
    assert_eq!(agents.len(), 1);
    assert_eq!(
        agents[0].registered_at, 1700000100,
        "fresh registration after wipe"
    );
}

/// The order inside purge matters: revoked rows are deleted BEFORE the
/// legacy check. Revoking the last remaining credential must NOT
/// resurrect legacy mode and keep the agent row — after the purge the
/// store is in pure-legacy shape and every registry row is a trace.
#[test]
fn purge_traces_after_revoking_last_credential_is_total() {
    let mut db = Sqlite::open(":memory:").expect("open in-memory db");

    let row = db
        .insert_agent_token("net-a", "hash-aaa", 1700000000)
        .expect("insert");
    db.touch_agent("net-a", 1700000000, None).expect("touch");
    // Revoke the only credential; the registry row is now orphaned
    assert!(db.revoke_agent_token(row).expect("revoke"));

    db.purge_traces().expect("purge");

    assert!(
        db.list_agents().is_empty(),
        "no active credential = pure legacy: the orphan row must not survive"
    );
    assert!(db.list_agent_tokens().is_empty(), "revoked row deleted");
    assert_eq!(db.count_active_agent_tokens(), 0);
}

/// delete_agent removes exactly one registry row and nothing else.
#[test]
fn delete_agent_removes_only_the_named_row() {
    let mut db = Sqlite::open(":memory:").expect("open in-memory db");

    db.touch_agent("net-a", 1700000000, None).expect("touch a");
    db.touch_agent("net-b", 1700000042, None).expect("touch b");

    assert!(db.delete_agent("net-a").expect("delete"));
    let agents = db.list_agents();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].agent_id, "net-b");

    // Unknown agent: no-op false, not an error
    assert!(!db.delete_agent("net-zzz").expect("delete unknown"));
}

/// Dispatch stats are fully derived (attempt-based): the identity
/// Σ dispatch_count == total task_models rows holds, a cancelled task
/// counts, and last_dispatch_at is the max creation time.
#[test]
fn dispatch_stats_identity_and_attempt_semantics() {
    let mut db = Sqlite::open(":memory:").expect("open db");

    // Task 1 (older): two models; Task 2 (newer): one overlapping model;
    // Task 3: cancelled but still counts (attempt semantics)
    let t1 = db.insert_task("10.0.0.1", "root", None, None).unwrap();
    db.insert_models(t1, &[model("Qwen", "A"), model("Qwen", "B")])
        .unwrap();
    db.set_state(t1, State::Done, Some(Outcome::Verified), 1.0, 1, 1)
        .unwrap();
    let t2 = db.insert_task("10.0.0.2", "root", None, None).unwrap();
    db.insert_models(t2, &[model("Qwen", "A")]).unwrap();
    db.set_state(t2, State::Done, Some(Outcome::Failed), 1.0, 1, 1)
        .unwrap();
    let t3 = db.insert_task("10.0.0.3", "root", None, None).unwrap();
    db.insert_models(t3, &[model("OpenBMB", "C")]).unwrap();
    db.set_state(t3, State::Done, Some(Outcome::Success), 1.0, 1, 1)
        .unwrap(); // cancelled-style terminal

    // Task 4: same author+name from a different platform is a distinct
    // model row - the stats key must include the platform.
    let t4 = db.insert_task("10.0.0.4", "root", None, None).unwrap();
    db.insert_models(t4, &[model_p("HuggingFace", "Qwen", "A")])
        .unwrap();
    db.set_state(t4, State::Done, Some(Outcome::Verified), 1.0, 1, 1)
        .unwrap();

    let stats = db.dispatch_stats();
    // Σ dispatch_count == total task_models rows
    let total_rows: i64 = [t1, t2, t3, t4]
        .iter()
        .map(|&t| db.task_models(t).len() as i64)
        .sum();
    let sum: i64 = stats.values().map(|(c, _)| c).sum();
    assert_eq!(sum, total_rows, "identity: sum of counts == ledger rows");

    // Per-model numbers (empty platform = the two-level layout)
    let (qa, qa_last) = *stats
        .get(&(String::new(), "Qwen".into(), "A".into()))
        .expect("Qwen/A");
    assert_eq!(qa, 2, "Qwen/A dispatched twice");
    let qb = stats
        .get(&(String::new(), "Qwen".into(), "B".into()))
        .unwrap()
        .0;
    assert_eq!(qb, 1);
    // Same author+name on another platform stays its own row
    let hf = stats
        .get(&("HuggingFace".into(), "Qwen".into(), "A".into()))
        .expect("HuggingFace/Qwen/A");
    assert_eq!(
        hf.0, 1,
        "dual-source twin not merged into the two-level row"
    );
    let (oc, oc_last) = *stats
        .get(&(String::new(), "OpenBMB".into(), "C".into()))
        .expect("OpenBMB/C");
    assert_eq!(
        oc, 1,
        "cancelled/terminal task still counts (attempt semantics)"
    );
    // last_dispatch_at: the newest task that included the model
    let t1_created = db.get_task(t1).unwrap().created_at;
    let t2_created = db.get_task(t2).unwrap().created_at;
    let t3_created = db.get_task(t3).unwrap().created_at;
    assert_eq!(qa_last, Some(t2_created.max(t1_created)));
    assert_eq!(oc_last, Some(t3_created));
    // A model never dispatched is simply absent
    assert!(!stats.contains_key(&(String::new(), "Nobody".into(), "Never".into())));
}

fn model(author: &str, name: &str) -> TaskModel {
    TaskModel {
        author: author.into(),
        name: name.into(),
        size_bytes: 1,
        files: 1,
        anchored: true,
        verify: false,
        platform: String::new(),
    }
}

fn model_p(platform: &str, author: &str, name: &str) -> TaskModel {
    let mut m = model(author, name);
    m.platform = platform.into();
    m
}
