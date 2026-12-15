//! Dispatcher-side runner behavior: submit registers the credential,
//! cancel is terminal, claim hands out tasks and guards orphans.

use std::sync::{Arc, Mutex};

use ims::config::Config;
use ims::queue::runner::{Event, Runner};
use ims::store::db::{Outcome, Sqlite, State, TaskModel};

fn test_model() -> TaskModel {
    TaskModel {
        author: "Qwen".into(),
        name: "Qwen3-VL-2B-Instruct".into(),
        size_bytes: 4_000_000_000,
        files: 12,
        anchored: true,
        verify: true,
        platform: String::new(),
    }
}

fn runner() -> (Arc<Mutex<Sqlite>>, Arc<Runner>) {
    let db = Arc::new(Mutex::new(Sqlite::open(":memory:").unwrap()));
    let r = Runner::new(db.clone(), Config::default());
    (db, r)
}

#[test]
fn submit_registers_creds_and_makes_task_claimable() {
    let (db, runner) = runner();
    let id = runner.submit(ims::queue::runner::TaskSpec {
        ip: "10.0.0.5",
        user: "root",
        pass: Some("PASSWORD".into()),
        keyless: false,
        models: vec![test_model()],
        requested_agent: None,
        target_root: None,
    });

    let t = db.lock().unwrap().get_task(id).unwrap();
    assert_eq!(t.state, State::Queued);

    // The credential lives only in memory
    assert_eq!(
        runner.creds_for(id),
        Some((Some("PASSWORD".into()), false)),
        "submit registers the in-memory credential"
    );

    let claimed = runner.claim("agent-a");
    let (task, models) = claimed.expect("queued task with creds is claimable");
    assert_eq!(task.id, id);
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].author, "Qwen");

    // Claim records the agent and a lease
    let t = db.lock().unwrap().get_task(id).unwrap();
    assert_eq!(t.agent_id.as_deref(), Some("agent-a"));
    assert!(t.lease_expires_at.is_some());

    // And a second claim finds nothing else to hand out
    assert!(runner.claim("agent-b").is_none());
}

#[test]
fn submit_keyless_task_stores_keyless_flag() {
    let (_db, runner) = runner();
    let id = runner.submit(ims::queue::runner::TaskSpec {
        ip: "10.0.0.6",
        user: "root",
        pass: None,
        keyless: true,
        models: vec![test_model()],
        requested_agent: None,
        target_root: None,
    });
    assert_eq!(runner.creds_for(id), Some((None, true)));
    assert!(
        runner.claim("agent-a").is_some(),
        "keyless tasks have creds"
    );
}

#[test]
fn cancel_is_terminal_and_releases_creds() {
    let (db, runner) = runner();
    let id = runner.submit(ims::queue::runner::TaskSpec {
        ip: "10.0.0.5",
        user: "root",
        pass: Some("PASSWORD".into()),
        keyless: false,
        models: vec![test_model()],
        requested_agent: None,
        target_root: None,
    });

    let mut rx = runner.subscribe();
    assert!(runner.cancel(id));

    let t = db.lock().unwrap().get_task(id).unwrap();
    assert_eq!(t.state, State::Done);
    assert_eq!(t.result, Some(Outcome::Cancelled));

    // The broadcast tells SSE watchers the task is finished
    let mut saw_finished = false;
    while let Ok(ev) = rx.try_recv() {
        if let Event::Finished { id: fid, result } = ev {
            assert_eq!(fid, id);
            assert_eq!(result, Outcome::Cancelled);
            saw_finished = true;
        }
    }
    assert!(saw_finished, "cancel broadcasts Finished");

    assert_eq!(runner.creds_for(id), None, "cancel drops the credential");
    assert!(
        runner.claim("agent-a").is_none(),
        "cancelled task is not claimable"
    );

    // Cancelling again is a no-op
    assert!(!runner.cancel(id));
}

#[test]
fn orphan_task_without_creds_is_pinned() {
    let (db, runner) = runner();
    let id = runner.submit(ims::queue::runner::TaskSpec {
        ip: "10.0.0.5",
        user: "root",
        pass: None,
        keyless: false,
        models: vec![test_model()],
        requested_agent: None,
        target_root: None,
    });

    // Simulate a dispatcher restart: the registry forgets the task
    runner.drop_creds(id);

    assert!(
        runner.claim("agent-a").is_none(),
        "orphan is not handed out"
    );

    let mut db = db.lock().unwrap();
    let t = db.get_task(id).unwrap();
    assert!(
        db.task_logs(id).iter().any(|l| l.line.contains("resubmit")),
        "orphan gets a resubmit hint in its log"
    );
    assert!(t.attempts >= 3, "orphan is pinned at the retry limit");
    assert!(
        db.claim_task("agent-z", 60, 3).is_none(),
        "pinned orphan can never be claimed again"
    );
}
