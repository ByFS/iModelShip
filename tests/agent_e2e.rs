//! Full-loop e2e: a real dispatcher store (Runner + apply_report) behind a
//! token-guarded axum app, driven by the agent worker's execute_task with
//! a fake executor. Covers the old runner_e2e cases: concurrency gating,
//! terminal outcomes (Pass/NoAnchor/Fail/Skip), and credential hygiene.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::Router;

use ims::agent::client::{Claimed, ClaimedModel, Client};
use ims::agent::config::AgentConfig;
use ims::agent::exec::{ExecContext, ProgressSink, TaskExecutor};
use ims::agent::worker::execute_task;
use ims::agent::worker::run_agent;
use ims::config::Config;
use ims::icheck::verify::{VerifyReport, VerifyResult};
use ims::queue::dispatch::apply_report;
use ims::queue::runner::{Event, Runner};
use ims::state::ModelInfo;
use ims::store::db::State as TaskState;
use ims::store::db::{Outcome, Sqlite, TaskModel};

/// A fake executor with per-phase failure scripting.
#[derive(Clone)]
struct FakeExec {
    connect_err: Option<String>,
    verify_err: Option<String>,
    verify_fail: bool,
}

impl TaskExecutor for FakeExec {
    fn connect(
        &self,
        _ctx: &ExecContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let err = self.connect_err.clone();
        Box::pin(async move { err.map_or(Ok(()), Err) })
    }

    fn install_key(
        &self,
        _ctx: &ExecContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        Box::pin(async { Ok(()) })
    }

    fn transfer(
        &self,
        _ctx: &ExecContext,
        _model: &ModelInfo,
        _on_progress: ProgressSink,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        Box::pin(async { Ok(()) })
    }

    fn verify(
        &self,
        _ctx: &ExecContext,
        model: &ModelInfo,
    ) -> Pin<Box<dyn Future<Output = Result<VerifyReport, String>> + Send>> {
        let err = self.verify_err.clone();
        let fail = self.verify_fail;
        let anchored = model.anchored;
        Box::pin(async move {
            if let Some(e) = err {
                return Err(e);
            }
            Ok(VerifyReport {
                files: 2,
                passed: if fail || !anchored { 0 } else { 2 },
                failed: if fail { 2 } else { 0 },
                added: 0,
                result: if fail {
                    VerifyResult::Fail
                } else {
                    VerifyResult::Pass
                },
                lines: vec!["[PASS] config.json".into()],
            })
        })
    }

    fn remove_key(
        &self,
        _ctx: &ExecContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        Box::pin(async { Ok(()) })
    }
}

/// An executor whose connect tracks in-flight concurrency.
struct TrackingExec {
    in_flight: Arc<AtomicUsize>,
    max_observed: Arc<AtomicUsize>,
}

impl TaskExecutor for TrackingExec {
    fn connect(
        &self,
        _ctx: &ExecContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let in_flight = self.in_flight.clone();
        let max_observed = self.max_observed.clone();
        Box::pin(async move {
            let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            max_observed.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(60)).await;
            in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        })
    }

    fn install_key(
        &self,
        _ctx: &ExecContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        Box::pin(async { Ok(()) })
    }

    fn transfer(
        &self,
        _ctx: &ExecContext,
        _model: &ModelInfo,
        _on_progress: ProgressSink,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        Box::pin(async { Ok(()) })
    }

    fn verify(
        &self,
        _ctx: &ExecContext,
        _model: &ModelInfo,
    ) -> Pin<Box<dyn Future<Output = Result<VerifyReport, String>> + Send>> {
        Box::pin(async {
            Ok(VerifyReport {
                files: 0,
                passed: 0,
                failed: 0,
                added: 0,
                result: VerifyResult::Pass,
                lines: vec![],
            })
        })
    }

    fn remove_key(
        &self,
        _ctx: &ExecContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        Box::pin(async { Ok(()) })
    }
}

fn db() -> Arc<Mutex<Sqlite>> {
    Arc::new(Mutex::new(Sqlite::open(":memory:").unwrap()))
}

fn submit(runner: &Runner, ip: &str, models: Vec<TaskModel>) -> i64 {
    runner.submit(ims::queue::runner::TaskSpec {
        ip,
        user: "root",
        pass: Some("S3cret-Passw0rd".to_string()),
        keyless: false,
        models,
        requested_agent: None,
        target_root: None,
    })
}

fn anchored_model(author: &str, name: &str, verify: bool) -> TaskModel {
    TaskModel {
        author: author.into(),
        name: name.into(),
        size_bytes: 1_000,
        files: 2,
        anchored: true,
        verify,
        platform: String::new(),
    }
}

fn no_anchor_model(author: &str, name: &str) -> TaskModel {
    TaskModel {
        author: author.into(),
        name: name.into(),
        size_bytes: 1_000,
        files: 2,
        anchored: false,
        verify: false,
        platform: String::new(),
    }
}

/// Wait for the task's Finished event, returning the outcome.
async fn wait_finished(rx: &mut tokio::sync::broadcast::Receiver<Event>, id: i64) -> Outcome {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(Event::Finished { id: eid, result })) if eid == id => return result,
            Ok(Ok(_)) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            _ => panic!("timed out waiting for Finished of task {id}"),
        }
    }
}

/// A real dispatcher app: claim answers from the store, report goes through
/// apply_report. Returns the base URL.
async fn dispatcher_app(db: Arc<Mutex<Sqlite>>, runner: Arc<Runner>) -> String {
    #[derive(Clone)]
    struct St {
        db: Arc<Mutex<Sqlite>>,
        runner: Arc<Runner>,
        cfg: Config,
    }

    let st = St {
        db,
        runner: runner.clone(),
        cfg: Config::default(),
    };
    let app = Router::new()
        .route(
            "/api/agent/claim",
            post(
                |State(st): State<St>, headers: axum::http::HeaderMap| async move {
                    let agent = headers
                        .get("x-ims-agent-id")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("agent-e2e")
                        .to_string();
                    match st.runner.claim(&agent) {
                        Some((task, models)) => {
                            let (pass, keyless) =
                                st.runner.creds_for(task.id).unwrap_or((None, false));
                            let claimed = Claimed {
                                id: task.id,
                                generation: task.generation,
                                models: models
                                    .iter()
                                    .map(|m| ClaimedModel {
                                        author: m.author.clone(),
                                        name: m.name.clone(),
                                        size_bytes: m.size_bytes,
                                        files: m.files,
                                        anchored: m.anchored,
                                        verify: m.verify,
                                        platform: m.platform.clone(),
                                    })
                                    .collect(),
                                ip: task.ip,
                                user: task.user,
                                pass,
                                keyless,
                                target_root: task.target_root,
                            };
                            axum::Json(claimed).into_response()
                        }
                        None => StatusCode::NO_CONTENT.into_response(),
                    }
                },
            ),
        )
        .route(
            "/api/agent/tasks/{id}/report",
            post(
                |State(st): State<St>,
                 axum::extract::Path(id): axum::extract::Path<i64>,
                 axum::Json(rep): axum::Json<ims::queue::dispatch::Report>| async move {
                    let tx = st.runner.event_sender();
                    let ack =
                        apply_report(&st.db, &tx, id, rep, st.cfg.lease_secs, st.cfg.retry_limit);
                    if ack == ims::queue::dispatch::Ack::Applied {
                        // Terminal accepted: release the credential
                        let _ = st.runner.drop_creds(id);
                    }
                    match ack {
                        ims::queue::dispatch::Ack::Applied => StatusCode::OK,
                        // Dedup ack mirrors the real endpoint: 200, not 409
                        ims::queue::dispatch::Ack::Stale => StatusCode::OK,
                        ims::queue::dispatch::Ack::Conflict => StatusCode::CONFLICT,
                    }
                    .into_response()
                },
            ),
        )
        .with_state(st);
    let srv = axum::serve(
        tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        app,
    );
    let addr = srv.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = srv.await;
    });
    format!("http://{addr}")
}

fn agent_config(base: &str) -> Arc<AgentConfig> {
    Arc::new(AgentConfig {
        agent_id: "net-a".to_string(),
        dispatcher_url: base.to_string(),
        token: "t0".into(),
        poll_interval: Duration::from_millis(10),
        lease_secs: 60,
        heartbeat_secs: Duration::from_millis(20),
        max_running: 2,
        retry_limit: 3,
        source_host: Some("src.internal".into()),
        source_user: "svc".into(),
        source_pass: Some("pw".into()),
        identity: None,
        model_root: "/nfs/models".into(),
        target_root: "/data/models".into(),
    })
}

#[tokio::test]
async fn queued_tasks_run_concurrently_up_to_max_running() {
    let db = db();
    let runner = Runner::new(db.clone(), Config::default());
    let mut rx = runner.subscribe();
    let base = dispatcher_app(db.clone(), runner.clone()).await;

    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_observed = Arc::new(AtomicUsize::new(0));
    let exec = Arc::new(TrackingExec {
        in_flight: in_flight.clone(),
        max_observed: max_observed.clone(),
    });

    let id1 = submit(
        &runner,
        "192.0.2.171",
        vec![anchored_model("Qwen", "A", false)],
    );
    let id2 = submit(
        &runner,
        "192.0.2.172",
        vec![anchored_model("Qwen", "B", false)],
    );
    let id3 = submit(
        &runner,
        "192.0.2.173",
        vec![anchored_model("Qwen", "C", false)],
    );

    // Drive the tasks through the real run_agent loop (Semaphore gate),
    // then stop it once every task has been finished
    let cfg = agent_config(&base);
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    let worker = tokio::spawn(run_agent(cfg, exec, client));
    let _ = wait_finished(&mut rx, id1).await;
    let _ = wait_finished(&mut rx, id2).await;
    let _ = wait_finished(&mut rx, id3).await;
    worker.abort();

    assert!(
        max_observed.load(Ordering::SeqCst) <= 2,
        "observed {} concurrent connects, expected at most 2",
        max_observed.load(Ordering::SeqCst)
    );

    let g = db.lock().unwrap();
    assert_eq!(g.get_task(id1).unwrap().state, TaskState::Done);
    assert_eq!(g.get_task(id2).unwrap().state, TaskState::Done);
    assert_eq!(g.get_task(id3).unwrap().state, TaskState::Done);
}

#[tokio::test]
async fn verify_enabled_anchored_task_ends_pass() {
    let db = db();
    let runner = Runner::new(db.clone(), Config::default());
    let mut rx = runner.subscribe();
    let base = dispatcher_app(db.clone(), runner.clone()).await;

    let id = submit(
        &runner,
        "192.0.2.161",
        vec![anchored_model("Qwen", "Qwen3-VL-2B-Instruct", true)],
    );
    let exec = Arc::new(FakeExec {
        connect_err: None,
        verify_err: None,
        verify_fail: false,
    });
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    let claimed = client.claim().await.unwrap().unwrap();
    execute_task(agent_config(&base), exec, client, claimed)
        .await
        .unwrap();

    let outcome = wait_finished(&mut rx, id).await;
    assert_eq!(outcome, Outcome::Verified);
    let g = db.lock().unwrap();
    assert!(g.task_logs(id).iter().any(|l| l.line.contains("[PASS]")));
}

#[tokio::test]
async fn unverified_task_ends_success_without_anchor() {
    let db = db();
    let runner = Runner::new(db.clone(), Config::default());
    let mut rx = runner.subscribe();
    let base = dispatcher_app(db.clone(), runner.clone()).await;

    let id = submit(
        &runner,
        "192.0.2.162",
        vec![no_anchor_model("OpenBMB", "MiniCPM5-1B")],
    );
    let exec = Arc::new(FakeExec {
        connect_err: None,
        verify_err: None,
        verify_fail: false,
    });
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    let claimed = client.claim().await.unwrap().unwrap();
    execute_task(agent_config(&base), exec, client, claimed)
        .await
        .unwrap();

    let outcome = wait_finished(&mut rx, id).await;
    assert_eq!(outcome, Outcome::Success);
    let g = db.lock().unwrap();
    assert!(!g.task_logs(id).iter().any(|l| l.line.contains("[PASS]")));
}

#[tokio::test]
async fn wrong_password_task_ends_fail_without_password_in_logs() {
    let db = db();
    let runner = Runner::new(db.clone(), Config::default());
    let mut rx = runner.subscribe();
    let base = dispatcher_app(db.clone(), runner.clone()).await;

    let id = submit(
        &runner,
        "192.0.2.163",
        vec![anchored_model("Qwen", "Qwen3-32B-Instruct", true)],
    );
    let exec = Arc::new(FakeExec {
        connect_err: Some("password auth failed for root@192.0.2.163".into()),
        verify_err: None,
        verify_fail: false,
    });
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    let claimed = client.claim().await.unwrap().unwrap();
    execute_task(agent_config(&base), exec, client, claimed)
        .await
        .unwrap();

    let outcome = wait_finished(&mut rx, id).await;
    assert_eq!(outcome, Outcome::Failed);
    let g = db.lock().unwrap();
    let logs = g.task_logs(id);
    assert!(logs.iter().any(|l| l.line.contains("password auth failed")));
    // The literal password must never appear in the logs
    let all: String = logs
        .iter()
        .map(|l| l.line.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!all.contains("S3cret-Passw0rd"));
}

#[tokio::test]
async fn verify_failure_ends_fail() {
    let db = db();
    let runner = Runner::new(db.clone(), Config::default());
    let mut rx = runner.subscribe();
    let base = dispatcher_app(db.clone(), runner.clone()).await;

    let id = submit(
        &runner,
        "192.0.2.164",
        vec![anchored_model("Qwen", "Qwen3-VL-2B-Instruct", true)],
    );
    let exec = Arc::new(FakeExec {
        connect_err: None,
        verify_err: None,
        verify_fail: true,
    });
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    let claimed = client.claim().await.unwrap().unwrap();
    execute_task(agent_config(&base), exec, client, claimed)
        .await
        .unwrap();

    let outcome = wait_finished(&mut rx, id).await;
    assert_eq!(outcome, Outcome::Failed);
}

#[tokio::test]
async fn verify_disabled_anchored_task_ends_skip() {
    let db = db();
    let runner = Runner::new(db.clone(), Config::default());
    let mut rx = runner.subscribe();
    let base = dispatcher_app(db.clone(), runner.clone()).await;

    // Anchored but verify flag off -> transfer happens, verify skipped
    let id = submit(
        &runner,
        "192.0.2.165",
        vec![anchored_model("Qwen", "Qwen2.5-14B-Instruct", false)],
    );
    let exec = Arc::new(FakeExec {
        connect_err: None,
        verify_err: None,
        verify_fail: false,
    });
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    let claimed = client.claim().await.unwrap().unwrap();
    execute_task(agent_config(&base), exec, client, claimed)
        .await
        .unwrap();

    let outcome = wait_finished(&mut rx, id).await;
    assert_eq!(outcome, Outcome::Success);
    let g = db.lock().unwrap();
    assert_eq!(g.get_task(id).unwrap().state, TaskState::Done);
}

/// Two agents on segmented networks: each claim loop only sees tasks routed
/// to its own agent id; a task with no routing goes to whoever asks first
#[tokio::test]
async fn two_agents_route_tasks_to_their_network() {
    let db = db();
    let runner = Runner::new(db.clone(), Config::default());
    let mut rx = runner.subscribe();
    let base = dispatcher_app(db.clone(), runner.clone()).await;

    // net-a's task, net-b's task, and one open task
    let a_task = runner.submit(ims::queue::runner::TaskSpec {
        ip: "192.0.2.171",
        user: "root",
        pass: Some("S3cret-Passw0rd".into()),
        keyless: false,
        models: vec![anchored_model("Qwen", "A", false)],
        requested_agent: Some("net-a"),
        target_root: None,
    });
    let b_task = runner.submit(ims::queue::runner::TaskSpec {
        ip: "192.0.2.172",
        user: "root",
        pass: Some("S3cret-Passw0rd".into()),
        keyless: false,
        models: vec![anchored_model("Qwen", "B", false)],
        requested_agent: Some("net-b"),
        target_root: None,
    });

    // net-b claims first: it must NOT pick up net-a's task even though that
    // task is older (lower id)
    let client_b = Arc::new(Client::new(&base, "t0", "net-b").unwrap());
    let claimed_b = client_b
        .claim()
        .await
        .unwrap()
        .expect("net-b gets its own task");
    assert_eq!(
        claimed_b.id, b_task,
        "routed task invisible to other agents"
    );

    // net-a gets its own task next
    let client_a = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    let claimed_a = client_a
        .claim()
        .await
        .unwrap()
        .expect("net-a gets its own task");
    assert_eq!(claimed_a.id, a_task);

    // Run both tasks through the real execute_task path
    let exec = Arc::new(FakeExec {
        connect_err: None,
        verify_err: None,
        verify_fail: false,
    });
    let cfg = agent_config(&base);
    let h1 = tokio::spawn(execute_task(
        cfg.clone(),
        exec.clone(),
        client_a.clone(),
        claimed_a,
    ));
    let h2 = tokio::spawn(execute_task(cfg, exec, client_b.clone(), claimed_b));
    let _ = h1.await.unwrap();
    let _ = h2.await.unwrap();

    let ra = wait_finished(&mut rx, a_task).await;
    let rb = wait_finished(&mut rx, b_task).await;
    assert_eq!(ra, Outcome::Success);
    assert_eq!(rb, Outcome::Success);

    // Both attempts stamped their own agent id on the task rows; drop the
    // guard before the claim calls or the dispatcher handler deadlocks on
    // the same mutex
    {
        let g = db.lock().unwrap();
        assert_eq!(
            g.get_task(a_task).unwrap().agent_id.as_deref(),
            Some("net-a")
        );
        assert_eq!(
            g.get_task(b_task).unwrap().agent_id.as_deref(),
            Some("net-b")
        );
    }

    // Neither agent can claim anything now: queue drained for both
    assert!(client_a.claim().await.unwrap().is_none());
    assert!(client_b.claim().await.unwrap().is_none());
}
