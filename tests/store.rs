use ims::store::db::{Outcome, Sqlite, State, TaskModel};

#[test]
fn store_roundtrip_task_models_logs() {
    let mut db = Sqlite::open(":memory:").expect("open in-memory db");

    let id = db.insert_task("10.0.0.5", "root", None).expect("insert task");

    let models = vec![
        TaskModel {
            author: "Qwen".into(),
            name: "Qwen3-VL-2B-Instruct".into(),
            size_bytes: 4_000_000_000,
            files: 12,
            anchored: true,
            verify: true,
        },
        TaskModel {
            author: "OpenBMB".into(),
            name: "MiniCPM5-1B".into(),
            size_bytes: 1_000_000_000,
            files: 8,
            anchored: false,
            verify: false,
        },
    ];
    db.insert_models(id, &models).expect("insert models");

    db.append_log(id, "connect ok").expect("append log");
    db.append_log(id, "rsync start").expect("append log");

    db.set_state(id, State::Done, Some(Outcome::Pass), 1.0, 88_000_000, 4_000_000_000)
        .expect("set state");

    let tasks = db.list_tasks();
    assert_eq!(tasks.len(), 1);

    let task = db.get_task(id).expect("get task");
    assert_eq!(task.state, State::Done);
    assert_eq!(task.result, Some(Outcome::Pass));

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

#[test]
fn source_credential_roundtrip_upserts() {
    let mut db = Sqlite::open(":memory:").expect("open in-memory db");

    db.save_source_credential("10.0.0.210", "root", b"encrypted")
        .expect("save credential");

    let got = db
        .get_source_credential("10.0.0.210")
        .expect("get credential");
    assert_eq!(got.0, "root");
    assert_eq!(got.1, b"encrypted");

    db.save_source_credential("10.0.0.210", "svc", b"newpass")
        .expect("upsert credential");

    let got = db
        .get_source_credential("10.0.0.210")
        .expect("get credential after upsert");
    assert_eq!(got.0, "svc");
    assert_eq!(got.1, b"newpass");
}

/// Claim returns the oldest claimable task, stamps agent/lease, bumps generation
#[test]
fn claim_task_claims_oldest_and_stamps_lease() {
    let mut db = Sqlite::open(":memory:").expect("open in-memory db");

    let first = db.insert_task("10.0.0.5", "root", None).expect("insert task");
    let second = db.insert_task("10.0.0.6", "root", None).expect("insert task");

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

    let id = db.insert_task("10.0.0.5", "root", None).expect("insert task");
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

    let (claimed2, gen2) = db.claim_task("agent-b", 60, 3).expect("claim after requeue");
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
    let path = std::env::temp_dir().join(format!(
        "ims-migrate-test-{}.db",
        std::process::id()
    ));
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

    db.touch_agent("net-a", 1700000000).expect("first touch");
    let agents = db.list_agents();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].agent_id, "net-a");
    assert_eq!(agents[0].registered_at, 1700000000);
    assert_eq!(agents[0].last_seen, 1700000000);

    db.touch_agent("net-a", 1700000042).expect("second touch");
    db.touch_agent("net-b", 1700000042).expect("other agent");
    let agents = db.list_agents();
    assert_eq!(agents.len(), 2, "second agent registers separately");
    let a = agents.iter().find(|r| r.agent_id == "net-a").expect("net-a row");
    assert_eq!(a.last_seen, 1700000042, "last_seen refreshes");
    assert_eq!(a.registered_at, 1700000000, "registration time is immutable");
}

/// A task with a requested_agent is only claimable by that agent; a NULL
/// requested_agent stays claimable by anyone (single-agent compat)
#[test]
fn claim_routes_task_to_requested_agent() {
    let mut db = Sqlite::open(":memory:").expect("open in-memory db");

    let t1 = db
        .insert_task("10.0.0.5", "root", Some("net-a"))
        .expect("insert routed task");
    let t2 = db
        .insert_task("10.0.0.6", "root", None)
        .expect("insert open task");

    // net-b skips the routed task and picks the open one (older id first
    // would be t1, routing makes it invisible to net-b)
    let (got, _) = db.claim_task("net-b", 60, 3).expect("net-b claims open task");
    assert_eq!(got, t2, "routed task must be invisible to other agents");

    // net-a claims its routed task
    let (got, _) = db.claim_task("net-a", 60, 3).expect("net-a claims routed task");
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
    let found = db.find_active_token("hash-aaa").expect("active token found");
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
    assert!(all[1].revoked_at.is_some(), "revoked row carries its timestamp");

    // Revoking an unknown id reports no-op instead of an error
    assert!(!db.revoke_agent_token(9999).expect("revoke unknown"));

    // A duplicate hash is rejected by the unique constraint
    assert!(db.insert_agent_token("net-c", "hash-bbb", 1700000050).is_err());
}
