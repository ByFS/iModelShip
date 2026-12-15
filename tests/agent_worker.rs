//! Agent worker e2e: execute_task drives the five phases in order against a
//! fake executor, reporting progress to a fake dispatcher (in-process axum)
//! that can be scripted to 409 mid-flight (cancel) so cleanup runs.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::Request;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::Router;

use ims::agent::client::Client;
use ims::agent::config::AgentConfig;
use ims::agent::exec::{ExecContext, ProgressSink, TaskExecutor};
use ims::agent::worker::execute_task;
use ims::icheck::verify::{VerifyReport, VerifyResult};
use ims::state::ModelInfo;

/// What the fake dispatcher answers per report, and what it saw.
#[derive(Default)]
struct DispatcherState {
    /// Collected reports: (task id, body as JSON)
    reports: Mutex<Vec<(i64, serde_json::Value)>>,
    /// Report counter; when Some(n), the n-th report (1-based) gets a 409
    conflict_at: AtomicUsize,
    reports_seen: AtomicUsize,
}

/// An executor that records the phase call order and can be scripted to
/// fail at a phase or stall in verify.
struct FakeExec {
    calls: Mutex<Vec<String>>,
    /// Fail this phase with the given message
    fail_at: Option<(&'static str, String)>,
    /// Sleep this long inside verify (for heartbeat testing)
    verify_stall: Option<Duration>,
}

impl FakeExec {
    fn new() -> Arc<Self> {
        Arc::new(FakeExec {
            calls: Mutex::new(Vec::new()),
            fail_at: None,
            verify_stall: None,
        })
    }

    fn record(&self, phase: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(phase.to_string());
        if let Some((at, msg)) = &self.fail_at {
            if *at == phase {
                return Err(msg.clone());
            }
        }
        Ok(())
    }
}

impl TaskExecutor for FakeExec {
    fn connect(
        &self,
        _ctx: &ExecContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let res = self.record("connect");
        Box::pin(async move { res })
    }

    fn install_key(
        &self,
        _ctx: &ExecContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let res = self.record("install_key");
        Box::pin(async move { res })
    }

    fn transfer(
        &self,
        _ctx: &ExecContext,
        _model: &ModelInfo,
        _on_progress: ProgressSink,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let res = self.record("transfer");
        Box::pin(async move { res })
    }

    fn verify(
        &self,
        _ctx: &ExecContext,
        _model: &ModelInfo,
    ) -> Pin<Box<dyn Future<Output = Result<VerifyReport, String>> + Send>> {
        let stall = self.verify_stall;
        let res = self.record("verify");
        Box::pin(async move {
            res?;
            if let Some(d) = stall {
                tokio::time::sleep(d).await;
            }
            Ok(VerifyReport {
                files: 2,
                passed: 2,
                failed: 0,
                added: 0,
                result: VerifyResult::Pass,
                lines: vec!["[PASS] config.json".into()],
            })
        })
    }

    fn remove_key(
        &self,
        _ctx: &ExecContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let res = self.record("remove_key");
        Box::pin(async move { res })
    }
}

/// Spawn a fake dispatcher answering claim/report; returns its base URL
/// and the shared state. Conflict is applied at the n-th report (1-based).
async fn fake_dispatcher(conflict_at: Option<usize>) -> (String, Arc<DispatcherState>) {
    let st = Arc::new(DispatcherState {
        conflict_at: AtomicUsize::new(conflict_at.unwrap_or(usize::MAX)),
        ..DispatcherState::default()
    });
    let report_state = st.clone();
    let app = Router::new()
        .route(
            "/api/agent/claim",
            post(|| async {
                // 204: tests drive execute_task directly with a Claimed
                (axum::http::StatusCode::NO_CONTENT, "").into_response()
            }),
        )
        .route(
            "/api/agent/tasks/{id}/report",
            post(
                move |axum::extract::Path(id): axum::extract::Path<i64>,
                      State(_): State<()>,
                      req: Request<Body>| async move {
                    let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                        .await
                        .unwrap_or_default();
                    let v: serde_json::Value =
                        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                    report_state.reports.lock().unwrap().push((id, v));
                    let n = report_state.reports_seen.fetch_add(1, Ordering::SeqCst) + 1;
                    if n >= report_state.conflict_at.load(Ordering::SeqCst) {
                        return axum::http::StatusCode::CONFLICT.into_response();
                    }
                    axum::http::StatusCode::OK.into_response()
                },
            ),
        )
        .with_state(());
    let srv = axum::serve(
        tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        app,
    );
    let addr = srv.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = srv.await;
    });
    (format!("http://{addr}"), st)
}

/// A standard claimed task for the fakes
fn claimed() -> ims::agent::client::Claimed {
    use ims::agent::client::ClaimedModel;
    ims::agent::client::Claimed {
        id: 42,
        generation: 3,
        models: vec![ClaimedModel {
            author: "Qwen".into(),
            name: "Qwen3-VL-2B-Instruct".into(),
            size_bytes: 1000,
            files: 2,
            anchored: true,
            verify: true,
            platform: String::new(),
        }],
        ip: "192.0.2.161".into(),
        user: "root".into(),
        pass: Some("secret".into()),
        keyless: false,
        target_root: None,
    }
}

fn agent_config(base: &str) -> Arc<AgentConfig> {
    Arc::new(AgentConfig {
        agent_id: "net-a".to_string(),
        dispatcher_url: base.to_string(),
        token: "t0".into(),
        poll_interval: Duration::from_secs(2),
        lease_secs: 60,
        heartbeat_secs: Duration::from_millis(10),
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
async fn executes_five_phases_in_order() {
    let (base, st) = fake_dispatcher(None).await;
    let exec = FakeExec::new();
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    execute_task(agent_config(&base), exec.clone(), client, claimed())
        .await
        .unwrap();

    // All five phases ran, in order
    let calls = exec.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec!["connect", "install_key", "transfer", "verify", "remove_key"],
        "phases run in order"
    );

    // Terminal report is a Done/Pass with the generation from the claim
    let reports = st.reports.lock().unwrap().clone();
    let (_, terminal) = reports.last().expect("terminal report sent");
    assert_eq!(terminal["generation"], 3, "claim generation travels");
    assert_eq!(terminal["state"], "done");
    assert_eq!(terminal["result"], "verified");
    // seq is monotonically increasing across the reports
    let seqs: Vec<i64> = reports
        .iter()
        .map(|(_, v)| v["seq"].as_i64().unwrap())
        .collect();
    let mut sorted = seqs.clone();
    sorted.sort();
    assert_eq!(seqs, sorted, "seq increases monotonically");
    assert!(seqs.iter().all(|s| *s >= 1), "seq starts at 1");

    // Lifecycle log lines ride the phase-boundary reports into
    // task_logs — every line follows `LEVEL message key=value ...`
    let all_logs: Vec<String> = reports
        .iter()
        .flat_map(|(_, v)| v["logs"].as_array().cloned().unwrap_or_default())
        .map(|l| l.as_str().unwrap_or_default().to_string())
        .collect();
    for want in [
        "INFO connect target=root@192.0.2.161",
        "INFO connected target=root@192.0.2.161",
        "INFO key installed target=root@192.0.2.161",
        "INFO key removed target=root@192.0.2.161",
        "INFO verify start model=Qwen/Qwen3-VL-2B-Instruct",
    ] {
        assert!(
            all_logs.iter().any(|l| l == want),
            "log line {want:?} present: {all_logs:?}"
        );
    }
    // transfer start carries model, size, file count and the exact
    // destination path on the target
    let transfer = all_logs
        .iter()
        .find(|l| l.starts_with("INFO transfer start "))
        .unwrap_or_else(|| panic!("contextual transfer line present: {all_logs:?}"));
    assert!(
        transfer.contains("model=Qwen/Qwen3-VL-2B-Instruct"),
        "model: {transfer}"
    );
    assert!(transfer.contains("size=1000B"), "size: {transfer}");
    assert!(transfer.contains("files=2"), "file count: {transfer}");
    assert!(
        transfer.contains("dst=/data/models/Qwen/Qwen3-VL-2B-Instruct"),
        "destination path on the target: {transfer}"
    );
    assert!(
        all_logs
            .iter()
            .any(|l| l == "INFO rsync running, progress updates once data starts"),
        "the 0%-idle explanation line is present: {all_logs:?}"
    );
    // transfer done carries model, size, elapsed and the average rate
    let done = all_logs
        .iter()
        .find(|l| l.starts_with("INFO transfer done "))
        .unwrap_or_else(|| panic!("contextual transferred line present: {all_logs:?}"));
    assert!(
        done.contains("model=Qwen/Qwen3-VL-2B-Instruct"),
        "model name: {done}"
    );
    assert!(done.contains("size=1000B"), "size: {done}");
    assert!(done.contains("elapsed="), "elapsed field: {done}");
    assert!(
        done.contains("avg=") && done.contains("B/s"),
        "rate field: {done}"
    );
    // Verify verdict and the third-party iCheck output, standardized
    assert!(
        all_logs
            .iter()
            .any(|l| l == "INFO verify pass model=Qwen/Qwen3-VL-2B-Instruct files=2"),
        "verify pass line: {all_logs:?}"
    );
    assert!(
        all_logs
            .iter()
            .any(|l| l == "INFO verify detail=\"[PASS] config.json\""),
        "iCheck output line, quoted value: {all_logs:?}"
    );
    // Terminal line: result token, transferred total, elapsed
    let finished = all_logs
        .iter()
        .find(|l| l.starts_with("INFO finished "))
        .unwrap_or_else(|| panic!("finished line present: {all_logs:?}"));
    assert!(finished.contains("result=verified"), "result: {finished}");
    assert!(
        finished.contains("transferred=1000B"),
        "transferred: {finished}"
    );
    assert!(finished.contains("elapsed="), "elapsed: {finished}");
}

/// A task with no model flagged for verification never runs the verify
/// phase and never sends the Verify state — the board must not flash
/// "校验中" on a plain transfer.
#[tokio::test]
async fn no_verify_flags_skip_verify_state() {
    let (base, st) = fake_dispatcher(None).await;
    let exec = FakeExec::new();
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    let mut c = claimed();
    c.models[0].verify = false;
    execute_task(agent_config(&base), exec.clone(), client, c)
        .await
        .unwrap();

    let calls = exec.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec!["connect", "install_key", "transfer", "remove_key"],
        "no verify phase without verify flags"
    );
    let reports = st.reports.lock().unwrap().clone();
    assert!(
        !reports.iter().any(|(_, v)| v["state"] == "verify"),
        "no Verify state in any report: {reports:?}"
    );
    let (_, terminal) = reports.last().expect("terminal report sent");
    assert_eq!(terminal["state"], "done");
    assert_ne!(terminal["result"], "failed");

    // The log stream explains the skip instead of leaving a blank gap,
    // and carries the terminal line
    let all_logs: Vec<String> = reports
        .iter()
        .flat_map(|(_, v)| v["logs"].as_array().cloned().unwrap_or_default())
        .map(|l| l.as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        all_logs
            .iter()
            .any(|l| l == "INFO verify skipped reason=not-requested"),
        "skip reason logged: {all_logs:?}"
    );
    assert!(
        all_logs
            .iter()
            .any(|l| l.starts_with("INFO finished ") && l.contains("result=success")),
        "terminal line logged: {all_logs:?}"
    );
}

#[tokio::test]
async fn cancel_runs_key_cleanup_on_conflict() {
    // The dispatcher 409s at the report AFTER install_key: connect(1),
    // install_key(2) ... the next report (3) conflicts
    let (base, st) = fake_dispatcher(Some(3)).await;
    let exec = FakeExec::new();
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    let res = execute_task(agent_config(&base), exec.clone(), client, claimed()).await;
    assert!(res.is_err(), "conflict aborts the task");

    let calls = exec.calls.lock().unwrap().clone();
    assert!(
        calls.contains(&"remove_key".to_string()),
        "conflict triggers key cleanup: {calls:?}"
    );
    assert!(
        !calls.contains(&"verify".to_string()),
        "no verify after a conflict: {calls:?}"
    );
    // The conflict report itself was recorded before the abort
    assert!(!st.reports.lock().unwrap().is_empty());
}

#[tokio::test]
async fn error_report_sent_on_failure() {
    let (base, st) = fake_dispatcher(None).await;
    let exec = Arc::new(FakeExec {
        calls: Mutex::new(Vec::new()),
        fail_at: Some(("transfer", "rsync died".into())),
        verify_stall: None,
    });
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    let res = execute_task(agent_config(&base), exec.clone(), client, claimed()).await;
    assert!(
        res.is_ok(),
        "failure reported and accepted ends the attempt"
    );

    let reports = st.reports.lock().unwrap().clone();
    let (_, terminal) = reports.last().expect("terminal report after failure");
    assert_eq!(
        terminal["result"], "failed",
        "failure reports result=failed"
    );
    assert_eq!(terminal["state"], "done");
    assert_eq!(
        terminal["phase"], "transfer",
        "the terminal report carries the phase the task died in"
    );
    // The error message rides the logs of the terminal report
    let logs = terminal["logs"].as_array().unwrap();
    assert!(
        logs.iter()
            .any(|l| l.as_str().unwrap().contains("rsync died")),
        "error text reaches the log: {logs:?}"
    );
    // remove_key still ran (cleanup on failure path)
    let calls = exec.calls.lock().unwrap().clone();
    assert!(calls.contains(&"remove_key".to_string()));
}

#[tokio::test]
async fn heartbeat_sent_during_long_verify() {
    let (base, st) = fake_dispatcher(None).await;
    let exec = Arc::new(FakeExec {
        calls: Mutex::new(Vec::new()),
        fail_at: None,
        // verify stalls 200ms; heartbeat fires every 10ms
        verify_stall: Some(Duration::from_millis(200)),
    });
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    execute_task(agent_config(&base), exec, client, claimed())
        .await
        .unwrap();

    let reports = st.reports.lock().unwrap().clone();
    // At least one heartbeat (state=null) arrived beyond the phase reports
    let heartbeats = reports
        .iter()
        .filter(|(_, v)| v["state"].is_null() && v["result"].is_null())
        .count();
    assert!(heartbeats >= 1, "heartbeat during long verify: {reports:?}");
    // Every report carries the generation
    assert!(
        reports.iter().all(|(_, v)| v["generation"] == 3),
        "heartbeat carries the claim generation"
    );
}

/// The target_root override chain: a task-pinned root wins; without one
/// the agent's own `IMS_TARGET_ROOT` default applies. Checked on
/// ExecContext directly — it is the artifact every phase consumes.
#[test]
fn exec_context_target_root_task_override_beats_local_default() {
    use ims::agent::client::ClaimedModel;

    let cfg = agent_config("http://unused");

    // Pinned task root: the claim's root lands in the context
    let pinned = ims::agent::client::Claimed {
        id: 1,
        generation: 1,
        models: vec![ClaimedModel {
            author: "Qwen".into(),
            name: "Pinned".into(),
            size_bytes: 1,
            files: 1,
            anchored: false,
            verify: false,
            platform: String::new(),
        }],
        ip: "192.0.2.1".into(),
        user: "root".into(),
        pass: Some("x".into()),
        keyless: false,
        target_root: Some("/data/weights".into()),
    };
    let ctx = ExecContext::from_claim(&pinned, &cfg);
    assert_eq!(
        ctx.target_root, "/data/weights",
        "task-level root overrides the local default"
    );

    // Unpinned task: falls back to the agent's own IMS_TARGET_ROOT
    let mut unpinned = pinned.clone();
    unpinned.target_root = None;
    let ctx = ExecContext::from_claim(&unpinned, &cfg);
    assert_eq!(
        ctx.target_root, "/data/models",
        "empty pin falls back to the local default"
    );
}

/// An SSH/execution error inside the verify phase reports phase="verify"
/// — the badge labels the stage, the logs carry the raw error ("no exit
/// status" in the production case that started this fix).
#[tokio::test]
async fn verify_phase_execution_error_labels_verify() {
    let (base, st) = fake_dispatcher(None).await;
    let exec = Arc::new(FakeExec {
        calls: Mutex::new(Vec::new()),
        fail_at: Some(("verify", "no exit status".into())),
        verify_stall: None,
    });
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    let res = execute_task(agent_config(&base), exec, client, claimed()).await;
    assert!(
        res.is_ok(),
        "verify execution error fails the attempt cleanly"
    );

    let reports = st.reports.lock().unwrap().clone();
    let (_, terminal) = reports.last().expect("terminal report");
    assert_eq!(terminal["result"], "failed");
    assert_eq!(
        terminal["phase"], "verify",
        "an execution error inside verify labels the phase verify"
    );
    let logs = terminal["logs"].as_array().unwrap();
    assert!(
        logs.iter()
            .any(|l| l.as_str().unwrap().contains("no exit status")),
        "the raw SSH error reaches the logs"
    );
}

/// A connect-phase failure labels phase="connect" — the badge tells
/// "连不上" from "传不动" from "校验不过".
#[tokio::test]
async fn connect_phase_error_labels_connect() {
    let (base, st) = fake_dispatcher(None).await;
    let exec = Arc::new(FakeExec {
        calls: Mutex::new(Vec::new()),
        fail_at: Some(("connect", "target refused".into())),
        verify_stall: None,
    });
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    let res = execute_task(agent_config(&base), exec, client, claimed()).await;
    assert!(res.is_ok());

    let reports = st.reports.lock().unwrap().clone();
    let (_, terminal) = reports.last().expect("terminal report");
    assert_eq!(terminal["result"], "failed");
    assert_eq!(terminal["phase"], "connect");
}

/// path_for_model is the single source of the on-disk model path: three
/// layouts route through it (platform inserted), two-level layout keeps
/// the legacy three-segment path.
#[test]
fn path_for_model_routes_both_layouts() {
    use ims::state::ModelInfo;

    let m = |platform: &str| ModelInfo {
        author: "Qwen".into(),
        name: "Qwen3-VL-2B-Instruct".into(),
        size_bytes: 1,
        files: 1,
        anchored: false,
        platform: platform.into(),
    };

    // Three-level: root/platform/author/name — what rsync reads and
    // verify walks
    assert_eq!(
        ims::agent::exec::path_for_model("/data/models", &m("HuggingFace")).unwrap(),
        "/data/models/HuggingFace/Qwen/Qwen3-VL-2B-Instruct"
    );
    // Two-level fallback: platform empty -> the legacy path exactly
    assert_eq!(
        ims::agent::exec::path_for_model("/data/models", &m("")).unwrap(),
        "/data/models/Qwen/Qwen3-VL-2B-Instruct"
    );
    // Trailing slash in root is trimmed
    assert_eq!(
        ims::agent::exec::path_for_model("/data/models/", &m("ModelScope")).unwrap(),
        "/data/models/ModelScope/Qwen/Qwen3-VL-2B-Instruct"
    );
}
