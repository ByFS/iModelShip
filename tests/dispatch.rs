//! Dispatcher claim/report state machine tests.
//!
//! Covers: report application with lease renewal, seq dedup, stale
//! generation rejection, done-task conflict, retry-limit requeue policy
//! and the orphan-task guard (no credential -> not claimable).

use std::sync::{Arc, Mutex};

use tokio::sync::broadcast;

use ims::queue::dispatch::{apply_report, Ack, Report};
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

/// A claimed task plus the sender, ready for reports
fn setup() -> (Arc<Mutex<Sqlite>>, broadcast::Sender<Event>, i64, i64) {
    let db = Arc::new(Mutex::new(Sqlite::open(":memory:").unwrap()));
    let (tx, _rx) = broadcast::channel(256);
    let (id, generation) = {
        let mut g = db.lock().unwrap();
        let id = g.insert_task("10.0.0.5", "root", None, None).unwrap();
        let (_tid, generation) = g.claim_task("agent-a", 60, 3).unwrap();
        (id, generation)
    };
    (db, tx, id, generation)
}

/// A fresh progress report with the given generation/seq
fn report(generation: i64, seq: i64) -> Report {
    Report {
        generation,
        seq,
        state: Some(State::Transfer),
        result: None,
        progress: Some(0.5),
        speed: Some(1024),
        transferred: Some(4096),
        phase: None,
        logs: vec![],
    }
}

#[test]
fn applies_report_and_renews_lease() {
    let (db, tx, id, generation) = setup();

    assert_eq!(
        apply_report(&db, &tx, id, report(generation, 1), 60, 3),
        Ack::Applied
    );

    let g = db.lock().unwrap();
    let t = g.get_task(id).unwrap();
    assert_eq!(t.state, State::Transfer);
    assert_eq!(t.progress, 0.5);
    assert_eq!(t.speed, 1024);
    assert_eq!(t.report_seq, 1);
    let lease_before = t.lease_expires_at.expect("lease set by claim");
    drop(g);

    // A second accepted report must renew (extend) the lease
    let now = 1710000000;
    {
        let mut g = db.lock().unwrap();
        g.set_lease_expiry(id, now + 10).unwrap();
    }
    assert_eq!(
        apply_report(&db, &tx, id, report(generation, 2), 120, 3),
        Ack::Applied
    );
    let t = db.lock().unwrap().get_task(id).unwrap();
    assert!(
        t.lease_expires_at.unwrap() > lease_before,
        "report application renews the lease"
    );
}

#[test]
fn applies_report_once_for_retried_seq() {
    let (db, tx, id, generation) = setup();

    let mut rep = report(generation, 1);
    rep.logs = vec!["rsync Qwen/Qwen3-VL-2B-Instruct".to_string()];

    assert_eq!(apply_report(&db, &tx, id, rep.clone(), 60, 3), Ack::Applied);
    assert_eq!(
        apply_report(&db, &tx, id, rep, 60, 3),
        Ack::Stale,
        "same seq twice must be deduplicated"
    );

    let g = db.lock().unwrap();
    let logs = g.task_logs(id);
    let matching = logs
        .iter()
        .filter(|l| l.line.contains("rsync Qwen"))
        .count();
    assert_eq!(matching, 1, "retried report must not duplicate log lines");
    assert_eq!(g.get_task(id).unwrap().report_seq, 1);
}

#[test]
fn rejects_stale_generation_report() {
    let (db, tx, id, generation) = setup();

    // Requeue hands the task to a new attempt with generation+1
    {
        let mut g = db.lock().unwrap();
        g.requeue_task(id).unwrap();
        let (_tid, new_generation) = g.claim_task("agent-b", 60, 3).unwrap();
        assert_eq!(new_generation, generation + 1);
    }

    let ack = apply_report(&db, &tx, id, report(generation, 9), 60, 3);
    assert_eq!(
        ack,
        Ack::Stale,
        "old attempt's late report must be rejected"
    );

    let t = db.lock().unwrap().get_task(id).unwrap();
    assert_ne!(t.report_seq, 9, "stale report must not advance the cursor");
}

#[test]
fn conflicts_when_task_done() {
    let (db, tx, id, generation) = setup();

    {
        let mut g = db.lock().unwrap();
        g.set_state(id, State::Done, Some(Outcome::Success), 1.0, 0, 0)
            .unwrap();
    }

    let ack = apply_report(&db, &tx, id, report(generation, 2), 60, 3);
    assert_eq!(
        ack,
        Ack::Conflict,
        "reports against a done task are conflicts"
    );
}

#[test]
fn terminal_report_marks_done_and_broadcasts_finished() {
    let (db, tx, id, generation) = setup();

    let mut rx = tx.subscribe();
    let mut rep = report(generation, 5);
    rep.state = Some(State::Done);
    rep.result = Some(Outcome::Verified);
    rep.progress = Some(1.0);

    assert_eq!(apply_report(&db, &tx, id, rep, 60, 3), Ack::Applied);

    let g = db.lock().unwrap();
    let t = g.get_task(id).unwrap();
    assert_eq!(t.state, State::Done);
    assert_eq!(t.result, Some(Outcome::Verified));
    drop(g);

    // Drain the broadcast: the Finished event for this task must be there
    let mut saw_finished = false;
    while let Ok(ev) = rx.try_recv() {
        if let Event::Finished { id: fid, result } = ev {
            assert_eq!(fid, id);
            assert_eq!(result, Outcome::Verified);
            saw_finished = true;
        }
    }
    assert!(saw_finished, "terminal report broadcasts Finished");
}

#[test]
fn requeues_on_error_until_retry_limit() {
    let (db, tx, id, _generation) = setup();

    // First execution error: requeue (attempts 0 -> 1)
    let (gen, attempts) = {
        let g = db.lock().unwrap();
        let t = g.get_task(id).unwrap();
        (t.generation, t.attempts)
    };
    let mut err = report(gen, 1);
    err.result = Some(Outcome::Failed);
    err.logs = vec!["connect failed: timeout".to_string()];
    assert_eq!(apply_report(&db, &tx, id, err, 60, 3), Ack::Applied);

    {
        let g = db.lock().unwrap();
        let t = g.get_task(id).unwrap();
        assert_eq!(t.state, State::Queued);
        assert_eq!(t.attempts, attempts + 1);
    }

    // Second attempt fails too -> attempts 2
    let gen = {
        let mut g = db.lock().unwrap();
        let (_tid, gen) = g.claim_task("agent-a", 60, 3).unwrap();
        gen
    };
    let mut err2 = report(gen, 1);
    err2.result = Some(Outcome::Failed);
    assert_eq!(apply_report(&db, &tx, id, err2, 60, 3), Ack::Applied);

    // Third attempt fails -> retry limit (3) reached -> Done(Fail)
    let gen = {
        let mut g = db.lock().unwrap();
        let (_tid, gen) = g.claim_task("agent-a", 60, 3).unwrap();
        gen
    };
    let mut err3 = report(gen, 1);
    err3.result = Some(Outcome::Failed);
    assert_eq!(apply_report(&db, &tx, id, err3, 60, 3), Ack::Applied);

    let mut g = db.lock().unwrap();
    let t = g.get_task(id).unwrap();
    assert_eq!(t.state, State::Done, "retry limit reached -> done");
    assert_eq!(t.result, Some(Outcome::Failed));
    assert!(t.lease_expires_at.is_none(), "terminal task holds no lease");
    assert!(g.claim_task("agent-c", 60, 3).is_none());
}

#[test]
fn orphan_task_without_creds_is_not_claimed() {
    let db = Arc::new(Mutex::new(Sqlite::open(":memory:").unwrap()));
    let runner = Runner::new(db.clone(), ims::config::Config::default());

    // Submit with no password and no keyless flag, then lose the registry
    // entry (simulates a dispatcher restart)
    let id = runner.submit(ims::queue::runner::TaskSpec {
        ip: "10.0.0.5",
        user: "root",
        pass: None,
        keyless: false,
        models: vec![test_model()],
        requested_agent: None,
        target_root: None,
    });
    runner.drop_creds(id);

    assert!(
        runner.claim("agent-a").is_none(),
        "orphan task must not be handed out"
    );

    let mut g = db.lock().unwrap();
    assert!(
        g.task_logs(id).iter().any(|l| l.line.contains("resubmit")),
        "orphan task gets a log line telling the operator to resubmit"
    );
    assert!(
        g.claim_task("agent-z", 60, 3).is_none(),
        "orphan is pinned beyond the retry limit so it is never claimed again"
    );
}

#[test]
fn sweep_requeues_expired_lease_and_respects_retry_limit() {
    let db = Arc::new(Mutex::new(Sqlite::open(":memory:").unwrap()));
    let runner = Runner::new(db.clone(), ims::config::Config::default());

    let id1 = runner.submit(ims::queue::runner::TaskSpec {
        ip: "10.0.0.5",
        user: "root",
        pass: None,
        keyless: false,
        models: vec![test_model()],
        requested_agent: None,
        target_root: None,
    });
    let id2 = runner.submit(ims::queue::runner::TaskSpec {
        ip: "10.0.0.6",
        user: "root",
        pass: None,
        keyless: false,
        models: vec![test_model()],
        requested_agent: None,
        target_root: None,
    });
    let id3 = runner.submit(ims::queue::runner::TaskSpec {
        ip: "10.0.0.7",
        user: "root",
        pass: None,
        keyless: false,
        models: vec![test_model()],
        requested_agent: None,
        target_root: None,
    });

    // Claim each task, then report it into Connect: claim_task only arms
    // the lease, the first report moves the state out of Queued
    let (tx, _rx) = broadcast::channel::<Event>(256);
    for id in [id1, id2, id3] {
        let (tid, gen) = {
            let mut g = db.lock().unwrap();
            g.claim_task("agent-a", 60, 3).unwrap()
        };
        assert_eq!(tid, id);
        let mut rep = report(gen, 1);
        rep.state = Some(State::Connect);
        rep.progress = None;
        assert_eq!(apply_report(&db, &tx, tid, rep, 60, 3), Ack::Applied);
    }

    // Exhaust attempts on task 2 (retry_limit defaults to 3: two requeues
    // bring attempts to 2, so the expired lease must fail it, not requeue)
    let (tid, gen) = {
        let mut g = db.lock().unwrap();
        g.requeue_task(id2).unwrap();
        g.requeue_task(id2).unwrap();
        g.claim_task("agent-b", 60, 3).unwrap()
    };
    assert_eq!(tid, id2);
    {
        let mut rep = report(gen, 1);
        rep.state = Some(State::Connect);
        rep.progress = None;
        assert_eq!(apply_report(&db, &tx, tid, rep, 60, 3), Ack::Applied);
    }

    // Expire every lease into the past
    {
        let mut g = db.lock().unwrap();
        g.set_lease_expiry(id1, 1710000000).unwrap();
        g.set_lease_expiry(id2, 1710000000).unwrap();
        // Task 3 keeps a live lease: the sweeper must not touch it
    }

    runner.sweep_expired();

    let g = db.lock().unwrap();
    let t1 = g.get_task(id1).unwrap();
    assert_eq!(
        t1.state,
        State::Queued,
        "expired lease requeues below the limit"
    );
    assert!(
        t1.lease_expires_at.is_none(),
        "requeued task holds no lease"
    );
    assert_eq!(t1.attempts, 1, "requeue counts the failed attempt");
    assert!(
        g.task_logs(id1)
            .iter()
            .any(|l| l.line.contains("lease expired")),
        "the requeue is explained in the task log"
    );

    let t2 = g.get_task(id2).unwrap();
    assert_eq!(
        t2.state,
        State::Done,
        "expired lease at the retry limit fails"
    );
    assert_eq!(t2.result, Some(Outcome::Failed));
    assert!(t2.lease_expires_at.is_none(), "failed task holds no lease");

    let t3 = g.get_task(id3).unwrap();
    assert!(
        t3.lease_expires_at.is_some(),
        "a task with a live lease is never swept"
    );
    drop(g);

    // The requeued task is claimable again by a fresh attempt
    let (tid, _gen) = {
        let mut g = db.lock().unwrap();
        g.claim_task("agent-c", 60, 3).unwrap()
    };
    assert_eq!(tid, id1, "swept task returns to the claimable queue");
}

#[test]
fn runner_submit_routes_task_to_requested_agent() {
    let db = Arc::new(Mutex::new(Sqlite::open(":memory:").unwrap()));
    let runner = Runner::new(db.clone(), ims::config::Config::default());

    let id = runner.submit(ims::queue::runner::TaskSpec {
        ip: "10.0.0.5",
        user: "root",
        pass: Some("pw".into()),
        keyless: false,
        models: vec![test_model()],
        requested_agent: Some("net-a"),
        target_root: None,
    });

    // A different agent cannot see the routed task
    assert!(
        runner.claim("net-b").is_none(),
        "routed task invisible to other agents"
    );

    // The requested agent claims it
    let (task, _) = runner
        .claim("net-a")
        .expect("routed task claimable by its agent");
    assert_eq!(task.id, id);

    // Open tasks (no routing) remain claimable by anyone
    let open = runner.submit(ims::queue::runner::TaskSpec {
        ip: "10.0.0.6",
        user: "root",
        pass: Some("pw".into()),
        keyless: false,
        models: vec![test_model()],
        requested_agent: None,
        target_root: None,
    });
    let (task, _) = runner
        .claim("net-b")
        .expect("open task claimable by any agent");
    assert_eq!(task.id, open);
}

/// A terminal Fail report carrying a phase persists it to the row —
/// the board badge reads fail_phase; a requeued attempt clears it so the
/// next verdict starts clean.
#[test]
fn fail_phase_persists_on_terminal_fail_and_clears_on_requeue() {
    use ims::store::db::Outcome;

    // claim_task picks the OLDEST claimable row, so each scenario uses
    // its own database to avoid cross-claims
    fn fresh_claimed() -> (Arc<Mutex<Sqlite>>, broadcast::Sender<Event>, i64, i64) {
        let db = Arc::new(Mutex::new(Sqlite::open(":memory:").unwrap()));
        let (tx, _rx) = broadcast::channel(256);
        let (id, generation) = {
            let mut g = db.lock().unwrap();
            let id = g.insert_task("10.0.0.5", "root", None, None).unwrap();
            let (_tid, generation) = g.claim_task("agent-a", 60, 3).unwrap();
            (id, generation)
        };
        (db, tx, id, generation)
    }

    // Non-terminal Fail with a phase: requeue clears the phase
    let (db, tx, id, generation) = fresh_claimed();
    let mut rep = report(generation, 1);
    rep.result = Some(Outcome::Failed);
    rep.state = Some(State::Connect);
    rep.phase = Some("connect".into());
    assert_eq!(apply_report(&db, &tx, id, rep, 60, 3), Ack::Applied);
    {
        let g = db.lock().unwrap();
        let task = g.get_task(id).unwrap();
        assert_eq!(task.state, State::Queued, "requeued for the next attempt");
        assert_eq!(task.fail_phase, None, "requeue clears the phase");
    }

    // Terminal Fail with a phase: it stays on the row for the badge
    let (db, tx, id, generation) = fresh_claimed();
    let mut rep = report(generation, 1);
    rep.state = Some(State::Done);
    rep.result = Some(Outcome::Failed);
    rep.phase = Some("verify".into());
    assert_eq!(apply_report(&db, &tx, id, rep, 60, 3), Ack::Applied);
    {
        let g = db.lock().unwrap();
        let task = g.get_task(id).unwrap();
        assert_eq!(task.state, State::Done);
        assert_eq!(
            task.fail_phase.as_deref(),
            Some("verify"),
            "terminal Fail keeps its phase for the badge"
        );
    }

    // Exhausted retries keep the last phase: retry_limit=1 so the very
    // first non-terminal Fail pins Done(Fail)
    let db = Arc::new(Mutex::new(Sqlite::open(":memory:").unwrap()));
    let (tx, _rx) = broadcast::channel(256);
    let (id, generation) = {
        let mut g = db.lock().unwrap();
        let id = g.insert_task("10.0.0.5", "root", None, None).unwrap();
        let (_tid, generation) = g.claim_task("agent-a", 60, 1).unwrap();
        (id, generation)
    };
    let mut rep = report(generation, 1);
    rep.result = Some(Outcome::Failed);
    rep.state = Some(State::Transfer);
    rep.phase = Some("transfer".into());
    assert_eq!(apply_report(&db, &tx, id, rep, 60, 1), Ack::Applied);
    {
        let g = db.lock().unwrap();
        let task = g.get_task(id).unwrap();
        assert_eq!(
            task.state,
            State::Done,
            "attempt limit 1 -> terminal on first fail"
        );
        assert_eq!(
            task.fail_phase.as_deref(),
            Some("transfer"),
            "exhausted retries keep the phase they died in"
        );
    }
}
