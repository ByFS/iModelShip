//! The agent worker loop: claim tasks from the dispatcher and drive each
//! through the five lifecycle phases, reporting progress with a
//! monotonically increasing seq. A `Conflict` (stale/cancelled, C7)
//! aborts the task after key cleanup; a phase failure sends a Done(Fail)
//! report and lets the dispatcher decide about requeueing (C10).
//!
//! Claim-path `Unauthorized` errors fold into `UnauthorizedExit`: three
//! consecutive 401s mean the credential was revoked, so the process exits
//! and systemd shows a failed unit instead of an invisible warn loop.
//! Transport errors never count and never exit — the dispatcher may
//! just be down.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use tokio::sync::Semaphore;

use crate::agent::client::{Claimed, Client, ClientError};
use crate::agent::config::AgentConfig;
use crate::agent::exec::{path_for_model, ExecContext, ProgressSink, TaskExecutor};
use crate::icheck::verify::VerifyResult;
use crate::queue::dispatch::Report;
use crate::state::ModelInfo;
use crate::store::db::{Outcome, State};

/// The optional payload of one report, as one value: `state`/`result`
/// drive the task lifecycle, the counters drive progress display,
/// `phase` labels a Fail with the stage it died in, and `logs` carry the
/// human-readable detail. `Default` means "none of that in this report".
#[derive(Default)]
struct SendForm<'a> {
    state: Option<State>,
    result: Option<Outcome>,
    progress: Option<f32>,
    speed: Option<u64>,
    transferred: Option<u64>,
    phase: Option<&'a str>,
    logs: Vec<String>,
}

/// One in-flight task's report bookkeeping: the seq cursor (per attempt,
/// starting at 1) and the shared generation token from the claim.
struct Reporter {
    client: Arc<Client>,
    id: i64,
    generation: i64,
    seq: AtomicI64,
}

impl Reporter {
    fn new(client: Arc<Client>, id: i64, generation: i64) -> Reporter {
        Reporter {
            client,
            id,
            generation,
            seq: AtomicI64::new(0),
        }
    }

    /// Send one report built from `form` with the next seq. `Err` carries
    /// the dispatcher's verdict: `Conflict` means the task is stale or
    /// cancelled and the caller must stop and clean up; other errors
    /// surface as-is so the claim loop can count unauthorized ones.
    /// `form.phase` rides only on reports that carry a Fail result: it
    /// tells the board which phase the task died in.
    async fn send(&self, form: SendForm<'_>) -> Result<(), ClientError> {
        let rep = Report {
            generation: self.generation,
            seq: self.seq.fetch_add(1, Ordering::SeqCst) + 1,
            state: form.state,
            result: form.result,
            progress: form.progress,
            speed: form.speed,
            transferred: form.transferred,
            phase: form.phase.map(|p| p.to_string()),
            logs: cap_logs(form.logs, MAX_REPORT_LOGS),
        };
        self.client.report(self.id, &rep).await
    }

    /// A lease-renewal heartbeat: no state change, no result. Debug
    /// level — the cadence is seconds-to-tens-of-seconds, INFO would
    /// flood the journal on long transfers.
    #[tracing::instrument(level = "debug", skip(self), fields(task = self.id, seq = self.seq.load(Ordering::SeqCst)))]
    async fn heartbeat(&self) -> Result<(), ClientError> {
        self.send(SendForm::default()).await
    }
}

/// Total byte cap for the logs one report carries. The dispatcher
/// rejects oversized bodies (2MB): the production verify failure
/// inlined a 4.6MB command string into the logs and every report
/// 413'd, killing the attempt in a loop. This cap is a quarter of the
/// dispatcher limit, so even several markers of overshoot stay far
/// below it.
const MAX_REPORT_LOGS: usize = 512 * 1024;

/// Cap the total byte size of report logs: lines are kept in order
/// until `cap_bytes` is reached; the first line that overflows is cut
/// char-safely (three bytes reserved for the ellipsis so the cap still
/// holds), everything after it is dropped, and an explicit marker
/// records the drop — truncation must be visible, never silent.
fn cap_logs(logs: Vec<String>, cap_bytes: usize) -> Vec<String> {
    let mut total = 0usize;
    let mut kept = Vec::new();
    let mut dropped = 0usize;
    for line in logs {
        if total + line.len() <= cap_bytes {
            total += line.len();
            kept.push(line);
            continue;
        }
        let room = cap_bytes - total;
        if room >= 4 {
            let mut end = room - 3;
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            let mut head = line[..end].to_string();
            head.push('…');
            total += head.len();
            kept.push(head);
        }
        dropped += line.len();
    }
    if dropped > 0 {
        kept.push(format!(
            "… logs truncated: {dropped} bytes dropped (report log cap {cap_bytes} bytes)"
        ));
    }
    kept
}

/// How many consecutive claim rejections (401) to tolerate before
/// deciding the credential is revoked and exiting. Three rides out a
/// dispatcher restart or key rotation without losing the signal.
const UNAUTHORIZED_EXIT_LIMIT: u32 = 3;

/// Message printed before the unauthorized exit, so an operator reading
/// `journalctl` knows exactly where to fix it. stderr, not tracing: the
/// systemd unit has no TTY and this must survive the process.
pub const UNAUTHORIZED_EXIT_MSG: &str =
    "ims-agent: 凭据被调度器拒绝, 请在 Web 节点管理页重新生成并更新本机 /etc/ims/ims-agent.env";

/// Decision state for the claim loop: counts consecutive `Unauthorized`
/// responses. Reaching the limit means the credential is revoked.
///
/// Kept pure (no I/O, no clock) so tests can drive every error sequence
/// without a live dispatcher.
#[derive(Debug, Default)]
pub struct UnauthorizedExit {
    consecutive: u32,
}

impl UnauthorizedExit {
    /// Fold one claim outcome into the decision. `err` is `None` on any
    /// successful claim (work or 204). Returns `true` when the agent
    /// should exit: `UNAUTHORIZED_EXIT_LIMIT` rejections in a row.
    ///
    /// A `Transport` error between two 401s keeps the count: a network
    /// blip is not evidence the credential works again.
    pub fn record(&mut self, err: Option<&ClientError>) -> bool {
        match err {
            Some(ClientError::Unauthorized) => {
                self.consecutive += 1;
                self.consecutive >= UNAUTHORIZED_EXIT_LIMIT
            }
            Some(ClientError::Transport(_)) | Some(ClientError::Conflict(_)) => false,
            None => {
                self.consecutive = 0;
                false
            }
        }
    }

    /// Current consecutive-rejection count (for logs and tests)
    pub fn consecutive(&self) -> u32 {
        self.consecutive
    }
}

/// Claim tasks forever, running at most `max_running` transfers
/// concurrently. Exits the process after `UNAUTHORIZED_EXIT_LIMIT`
/// consecutive unauthorized claims (revoked credential); every other
/// error is logged and retried on the next poll.
pub async fn run_agent(
    cfg: Arc<AgentConfig>,
    exec: Arc<dyn TaskExecutor>,
    client: Arc<Client>,
) -> ! {
    let gate = Arc::new(Semaphore::new(cfg.max_running));
    let mut unauthorized = UnauthorizedExit::default();
    loop {
        // Acquire before claiming so concurrency is capped at claim time
        let permit = gate
            .clone()
            .acquire_owned()
            .await
            .expect("semaphore closed");
        let claimed = match client.claim().await {
            Ok(Some(c)) => {
                unauthorized.record(None);
                tracing::info!(
                    "claim received: task {} (generation {}, {} model(s), target {}@{})",
                    c.id,
                    c.generation,
                    c.models.len(),
                    c.user,
                    c.ip
                );
                c
            }
            Ok(None) => {
                unauthorized.record(None);
                drop(permit);
                tokio::time::sleep(cfg.poll_interval).await;
                continue;
            }
            Err(e) => {
                let stop = unauthorized.record(Some(&e));
                tracing::warn!("claim failed: {e}");
                drop(permit);
                if stop {
                    eprintln!("{UNAUTHORIZED_EXIT_MSG}");
                    std::process::exit(1);
                }
                tokio::time::sleep(cfg.poll_interval).await;
                continue;
            }
        };
        let cfg = cfg.clone();
        let exec = exec.clone();
        let client = client.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = execute_task(cfg, exec, client, claimed).await {
                tracing::warn!("task attempt ended: {e}");
            }
        });
    }
}

/// Drive one claimed task through connect -> install_key -> transfer ->
/// verify -> remove_key, reporting every phase transition, transferring
/// progress, and heartbeats while long phases run.
///
/// Returns `Ok(())` when the terminal report was accepted, `Err` when the
/// dispatcher conflicted (task cancelled/stale — cleanup already ran) or
/// the terminal report failed to send.
pub async fn execute_task(
    cfg: Arc<AgentConfig>,
    exec: Arc<dyn TaskExecutor>,
    client: Arc<Client>,
    claimed: Claimed,
) -> Result<(), ClientError> {
    let ctx = ExecContext::from_claim(&claimed, &cfg);
    let rep = Arc::new(Reporter::new(
        client.clone(),
        claimed.id,
        claimed.generation,
    ));

    // ModelInfo for the transfer/verify phases (files/size from the claim)
    let models: Vec<ModelInfo> = claimed
        .models
        .iter()
        .map(|m| ModelInfo {
            author: m.author.clone(),
            name: m.name.clone(),
            size_bytes: m.size_bytes,
            files: m.files,
            anchored: m.anchored,
            platform: m.platform.clone(),
        })
        .collect();
    let verify_flags: Vec<bool> = claimed.models.iter().map(|m| m.verify).collect();
    // Whole-task byte total: the terminal report stamps it as the final
    // transferred counter (every model has landed by then)
    let task_bytes: u64 = models.iter().map(|m| m.size_bytes).sum();
    // Heartbeat spans every phase: connect, install_key, transfer, verify
    // and remove_key can each stall past the lease window (C12: an SSH
    // connect alone can exceed lease_secs on slow networks)
    let (hb_res_tx, mut hb_res_rx) = tokio::sync::mpsc::channel::<ClientError>(1);
    let heartbeat = {
        let rep = rep.clone();
        let hb_res_tx = hb_res_tx.clone();
        let interval = cfg.heartbeat_secs;
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.reset(); // don't fire immediately: a phase report just went out
            loop {
                tick.tick().await;
                if let Err(e) = rep.heartbeat().await {
                    let _ = hb_res_tx.send(e).await;
                    break;
                }
            }
        })
    };

    // Phase 1: connect (proves the target leg opens). The lifecycle log
    // lines ride these phase-boundary reports into task_logs — the
    // detail panel shows them live. Progress reports stay log-free to
    // keep the log stream readable. Every line is standardized as
    // `LEVEL message key=value ...` (no timestamps: the controller
    // stamps each row when it lands).
    let t_task = std::time::Instant::now();
    let target = format!("{}@{}", ctx.target_user, ctx.target_ip);
    let form = SendForm {
        state: Some(State::Connect),
        logs: vec![format!("INFO connect target={target}")],
        ..SendForm::default()
    };
    if let Err(e) = rep.send(form).await {
        heartbeat.abort();
        return cleanup_on_conflict(&exec, &ctx, e).await;
    }
    if let Err(e) = exec.connect(&ctx).await {
        heartbeat.abort();
        return fail(
            &rep,
            &exec,
            &ctx,
            "connect",
            e,
            t_task.elapsed().as_secs_f64(),
        )
        .await;
    }
    tracing::info!(
        "task {}: target leg open ({}@{})",
        ctx.task_id,
        ctx.target_user,
        ctx.target_ip
    );

    // Phase 2: install the ephemeral key
    let form = SendForm {
        state: Some(State::Connect),
        logs: vec![format!("INFO connected target={target}")],
        ..SendForm::default()
    };
    if let Err(e) = rep.send(form).await {
        heartbeat.abort();
        return cleanup_on_conflict(&exec, &ctx, e).await;
    }
    if let Err(e) = exec.install_key(&ctx).await {
        heartbeat.abort();
        // Key injection happens over the target leg: a failure here is
        // still the connect leg in spirit; the board shows it as connect
        return fail(
            &rep,
            &exec,
            &ctx,
            "connect",
            e,
            t_task.elapsed().as_secs_f64(),
        )
        .await;
    }
    tracing::info!(
        "task {}: ephemeral key installed (marker ims-task-{})",
        ctx.task_id,
        ctx.task_id
    );

    // Phases 3-4: transfer, then verify
    let form = SendForm {
        state: Some(State::Transfer),
        progress: Some(0.0),
        logs: vec![format!("INFO key installed target={target}")],
        ..SendForm::default()
    };
    if let Err(e) = rep.send(form).await {
        heartbeat.abort();
        return cleanup_on_conflict(&exec, &ctx, e).await;
    }
    // The phase the transfer/verify machinery died in, if it did
    let mut failed_in: Option<&str> = None;
    let outcome = match transfer_and_verify(&exec, &ctx, &rep, &models, &verify_flags).await {
        // Phase error: fail the task with the phase the machinery
        // reports — see transfer_and_verify for the phase split
        Err((phase, e)) => {
            heartbeat.abort();
            return fail(&rep, &exec, &ctx, phase, e, t_task.elapsed().as_secs_f64()).await;
        }
        // Terminal outcome: a failed verify is Failed; a task that ran
        // verification is Verified; everything else is Success. The old
        // noanchor/skip split only explained why verification did not
        // run, which the "verification not requested" log line covers
        Ok(failed) => {
            if failed {
                failed_in = Some("verify");
                Outcome::Failed
            } else if verify_flags.iter().any(|f| *f) {
                Outcome::Verified
            } else {
                Outcome::Success
            }
        }
    };

    // Stop the heartbeat before cleanup: remove_key is short, and the
    // terminal report right after carries the final state
    heartbeat.abort();
    drop(hb_res_tx);
    // A heartbeat conflict means the dispatcher cancelled the task
    if let Ok(e) = hb_res_rx.try_recv() {
        return cleanup_on_conflict(&exec, &ctx, e).await;
    }

    // Phase 5: remove the ephemeral key, then report the terminal state
    let mut final_logs = Vec::new();
    match exec.remove_key(&ctx).await {
        Ok(()) => final_logs.push(format!("INFO key removed target={target}")),
        // Cleanup failure must not lose the task: log it and continue
        Err(e) => final_logs.push(format!(
            "ERROR key remove failed target={} detail={}",
            target,
            kv_value(&e)
        )),
    }
    final_logs.push(format!(
        "INFO finished result={} transferred={} elapsed={:.1}s",
        outcome.as_str(),
        human_bytes(task_bytes),
        t_task.elapsed().as_secs_f64()
    ));
    let form = SendForm {
        state: Some(State::Done),
        result: Some(outcome),
        progress: Some(1.0),
        transferred: Some(task_bytes),
        phase: failed_in,
        logs: final_logs,
        ..SendForm::default()
    };
    let res = rep.send(form).await;
    if let Err(e) = res {
        // The dispatcher rejected the terminal report: make sure the key
        // material is gone either way
        let _ = exec.remove_key(&ctx).await;
        return Err(e);
    }
    tracing::info!(
        "task {}: terminal {} ({} model(s), phase={})",
        ctx.task_id,
        outcome.as_str(),
        models.len(),
        failed_in.unwrap_or("-")
    );
    Ok(())
}

/// Transfer every model, then verify the ones that asked for it. Returns
/// the combined verify verdict (true = some model failed verification);
/// an execution error short-circuits as Err((phase, error)) — the phase
/// is where the machinery died ("transfer" / "verify") and feeds the
/// board badge; the error text feeds `fail()`, which logs it into the
/// Done(Fail) report.
async fn transfer_and_verify(
    exec: &Arc<dyn TaskExecutor>,
    ctx: &ExecContext,
    rep: &Arc<Reporter>,
    models: &[ModelInfo],
    verify_flags: &[bool],
) -> Result<bool, (&'static str, String)> {
    let total = models.len().max(1) as f32;
    // Byte totals for the live transferred metric: prefix[i] = bytes of
    // the models before i, task_bytes = the whole task
    let mut prefix: Vec<u64> = Vec::with_capacity(models.len());
    let mut acc: u64 = 0;
    for m in models {
        prefix.push(acc);
        acc = acc.saturating_add(m.size_bytes);
    }
    for (idx, m) in models.iter().enumerate() {
        tracing::info!(
            "task {}: transfer start {}/{}: {}{}",
            ctx.task_id,
            idx + 1,
            models.len(),
            if m.platform.is_empty() {
                String::new()
            } else {
                format!("{}/", m.platform)
            },
            m.name
        );
        // Per-model phase boundary: the start line carries what, how
        // big, and where — an idle-looking "0%" is understandable when
        // the size is visible; the follow-up line explains that rsync
        // reports progress only once data starts moving
        let dst = path_for_model(&ctx.target_root, m)
            .unwrap_or_else(|e| format!("<invalid target path: {e}>"));
        let form = SendForm {
            state: Some(State::Transfer),
            progress: Some(idx as f32 / total),
            transferred: Some(prefix[idx]),
            logs: vec![
                format!(
                    "INFO transfer start model={} size={} files={} dst={}",
                    model_label(m),
                    human_bytes(m.size_bytes),
                    m.files,
                    kv_value(&dst)
                ),
                "INFO rsync running, progress updates once data starts".to_string(),
            ],
            ..SendForm::default()
        };
        rep.send(form)
            .await
            .map_err(|e| ("transfer", e.to_string()))?;
        let t_model = std::time::Instant::now();
        let sink_rep = rep.clone();
        let idx_f = idx as f32;
        let prefix_before = prefix[idx];
        let model_bytes = m.size_bytes;
        // Throttled report sink: rsync emits progress lines far faster
        // than any display needs (and 525GB transfers would otherwise
        // spawn tens of thousands of report tasks). A line becomes a
        // report when >=500ms passed OR the overall task progress moved
        // a full percent — the tail end of a transfer (slow single-digit
        // progress crawl) stays live via the time arm, fast bursts stay
        // cheap via the percent arm.
        let last: std::cell::RefCell<(Option<std::time::Instant>, f32)> =
            std::cell::RefCell::new((None, f32::NEG_INFINITY));
        let sink: ProgressSink = Box::new(move |percent, speed| {
            // Blend per-model progress into overall task progress. The
            // sink is sync, so the report future detaches; a conflict
            // surfaces on the next awaited report (heartbeat or phase)
            let overall = (idx_f + percent.clamp(0.0, 1.0)) / total;
            let fire = {
                let mut last = last.borrow_mut();
                let now = std::time::Instant::now();
                let time_ok = last
                    .0
                    .is_none_or(|t| now.duration_since(t).as_millis() >= 500);
                let step_ok = overall - last.1 >= 0.01;
                if time_ok || step_ok {
                    *last = (Some(now), overall);
                    true
                } else {
                    false
                }
            };
            if !fire {
                return;
            }
            let rep = sink_rep.clone();
            tokio::spawn(async move {
                let form = SendForm {
                    state: Some(State::Transfer),
                    progress: Some(overall),
                    speed: Some(speed),
                    transferred: Some(transferred_bytes(prefix_before, model_bytes, percent)),
                    ..SendForm::default()
                };
                let _ = rep.send(form).await;
            });
        });
        exec.transfer(ctx, m, sink)
            .await
            .map_err(|e| ("transfer", e))?;
        tracing::info!(
            "task {}: transfer done: {}{} ({} bytes, {:.1}s, {:.0} MB/s avg)",
            ctx.task_id,
            if m.platform.is_empty() {
                String::new()
            } else {
                format!("{}/", m.platform)
            },
            m.name,
            m.size_bytes,
            t_model.elapsed().as_secs_f64(),
            m.size_bytes as f64 / 1_048_576.0 / t_model.elapsed().as_secs_f64().max(0.001)
        );
        let elapsed = t_model.elapsed().as_secs_f64();
        let avg = if elapsed > 0.0 {
            (m.size_bytes as f64 / elapsed) as u64
        } else {
            0
        };
        let form = SendForm {
            state: Some(State::Transfer),
            progress: Some((idx + 1) as f32 / total),
            transferred: Some(prefix[idx].saturating_add(m.size_bytes)),
            logs: vec![format!(
                "INFO transfer done model={} size={} elapsed={:.1}s avg={}/s",
                model_label(m),
                human_bytes(m.size_bytes),
                elapsed,
                human_bytes(avg)
            )],
            ..SendForm::default()
        };
        rep.send(form)
            .await
            .map_err(|e| ("transfer", e.to_string()))?;
    }

    // Verify phase — only when at least one model actually asked for a
    // check: a no-verify task must never flash "校验中" on the board
    let any_verify = verify_flags.iter().any(|f| *f);
    if any_verify {
        let form = SendForm {
            state: Some(State::Verify),
            progress: Some(1.0),
            ..SendForm::default()
        };
        rep.send(form)
            .await
            .map_err(|e| ("verify", e.to_string()))?;
    } else {
        // Log-only report (no state change): the detail panel explains
        // why there are no verify lines instead of showing a blank gap
        let form = SendForm {
            logs: vec!["INFO verify skipped reason=not-requested".to_string()],
            ..SendForm::default()
        };
        rep.send(form)
            .await
            .map_err(|e| ("verify", e.to_string()))?;
    }
    let mut any_failed = false;
    for (m, want) in models.iter().zip(verify_flags.iter()) {
        if !*want {
            continue;
        }
        let form = SendForm {
            state: Some(State::Verify),
            progress: Some(1.0),
            logs: vec![format!("INFO verify start model={}", model_label(m))],
            ..SendForm::default()
        };
        rep.send(form)
            .await
            .map_err(|e| ("verify", e.to_string()))?;
        let report = exec.verify(ctx, m).await.map_err(|e| ("verify", e))?;
        // One standardized line for the verdict, then the third-party
        // iCheck output, one detail line each
        let mut logs = vec![if report.result == VerifyResult::Fail {
            format!(
                "ERROR verify failed model={} passed={} failed={}",
                model_label(m),
                report.passed,
                report.failed
            )
        } else {
            format!(
                "INFO verify pass model={} files={}",
                model_label(m),
                report.files
            )
        }];
        for line in &report.lines {
            logs.push(format!("INFO verify detail={}", kv_value(line)));
        }
        let form = SendForm {
            state: Some(State::Verify),
            progress: Some(1.0),
            logs,
            ..SendForm::default()
        };
        rep.send(form)
            .await
            .map_err(|e| ("verify", e.to_string()))?;
        if report.result == VerifyResult::Fail {
            any_failed = true;
            tracing::warn!(
                "task {}: verify FAILED: {}{} ({} passed, {} failed)",
                ctx.task_id,
                if m.platform.is_empty() {
                    String::new()
                } else {
                    format!("{}/", m.platform)
                },
                m.name,
                report.passed,
                report.failed
            );
        } else {
            tracing::info!(
                "task {}: verify pass: {}{} ({} files, {} passed)",
                ctx.task_id,
                if m.platform.is_empty() {
                    String::new()
                } else {
                    format!("{}/", m.platform)
                },
                m.name,
                report.files,
                report.passed
            );
        }
    }
    Ok(any_failed)
}

/// The dispatcher answered `Conflict` on a report: the task is stale or
/// cancelled. Run key cleanup and surface the conflict.
async fn cleanup_on_conflict(
    exec: &Arc<dyn TaskExecutor>,
    ctx: &ExecContext,
    conflict: ClientError,
) -> Result<(), ClientError> {
    let _ = exec.remove_key(ctx).await;
    Err(conflict)
}

/// A phase failed: clean the key up, then report Done(Fail) with the
/// error in the logs and the phase it died in, so the dispatcher can
/// requeue (C10) and the board can label the failure by phase. The
/// phase error itself is a `String` (executor-level); only the report
/// of the failure can fail with a dispatcher verdict.
async fn fail(
    rep: &Arc<Reporter>,
    exec: &Arc<dyn TaskExecutor>,
    ctx: &ExecContext,
    phase: &str,
    error: String,
    elapsed_secs: f64,
) -> Result<(), ClientError> {
    let _ = exec.remove_key(ctx).await;
    let form = SendForm {
        state: Some(State::Done),
        result: Some(Outcome::Failed),
        phase: Some(phase),
        // The raw error keeps its full text (quoted when it has
        // spaces); the finished line closes the standard stream
        logs: vec![
            format!("ERROR phase={phase} detail={}", kv_value(&error)),
            format!("INFO finished result=failed elapsed={elapsed_secs:.1}s"),
        ],
        ..SendForm::default()
    };
    rep.send(form).await
}

/// The display label of a model: platform/author/name when a platform
/// layer exists, author/name on the flat two-level layout. Mirrors the
/// controller's TaskModel label so board and logs read the same.
fn model_label(m: &ModelInfo) -> String {
    if m.platform.is_empty() {
        format!("{}/{}", m.author, m.name)
    } else {
        format!("{}/{}/{}", m.platform, m.author, m.name)
    }
}

/// Absolute transferred bytes at `percent` through one model: the bytes
/// of every model already completed (`prefix_bytes`) plus this model's
/// own progress. `percent` is clamped to 0..=1 so a noisy progress line
/// can never push the task past its total.
fn transferred_bytes(prefix_bytes: u64, model_bytes: u64, percent: f32) -> u64 {
    prefix_bytes + (model_bytes as f64 * percent.clamp(0.0, 1.0) as f64) as u64
}

/// Human-readable byte size for log lines: KB/MB/GB/TB (1024-based),
/// one decimal, no space before the unit ("17.6GB"); plain bytes below
/// 1KB keep the exact count ("1000B")
fn human_bytes(n: u64) -> String {
    const KB: u64 = 1 << 10;
    for (unit, scale) in [
        ("TB", 1u64 << 40),
        ("GB", 1u64 << 30),
        ("MB", 1u64 << 20),
        ("KB", KB),
    ] {
        if n >= scale {
            return format!("{:.1}{}", n as f64 / scale as f64, unit);
        }
    }
    format!("{n}B")
}

/// Format one log value: bare when it has no whitespace, double-quoted
/// (embedded quotes escaped) otherwise — `detail="rsync exit 11: ..."`
fn kv_value(v: &str) -> String {
    if v.is_empty() || v.chars().any(char::is_whitespace) {
        format!("\"{}\"", v.replace('"', "\\\""))
    } else {
        v.to_string()
    }
}

#[cfg(test)]
mod cap_tests {
    use super::*;

    /// Logs under the cap pass through untouched — the common case.
    #[test]
    fn cap_logs_keeps_under_limit_unchanged() {
        let logs = vec!["a".repeat(100), "b".repeat(100)];
        assert_eq!(
            cap_logs(logs, 512 * 1024),
            vec!["a".repeat(100), "b".repeat(100)]
        );
    }

    /// Exactly at the cap: no truncation, no marker.
    #[test]
    fn cap_logs_exact_cap_is_kept() {
        let logs = vec!["a".repeat(1000)];
        assert_eq!(cap_logs(logs.clone(), 1000), logs);
    }

    /// A giant middle line (the production 4.6MB error shape) is cut
    /// char-safely, the lines after it are dropped, and an explicit
    /// marker records the drop.
    #[test]
    fn cap_logs_truncates_and_marks() {
        let giant = "x".repeat(600 * 1024);
        let out = cap_logs(vec!["head".into(), giant, "tail".into()], 512 * 1024);
        assert_eq!(out[0], "head", "first line survives intact");
        assert!(
            out.last().unwrap().contains("logs truncated"),
            "marker present: {out:?}"
        );
        let total: usize = out.iter().map(|l| l.len()).sum();
        assert!(
            total < 512 * 1024 + 128,
            "only the marker overshoots the cap: {total} bytes"
        );
        assert!(
            !out.iter().any(|l| l.len() == 600 * 1024),
            "the giant line never survives in full"
        );
    }

    /// Size formatting: exact bytes below 1KB, one-decimal 1024-based
    /// units above, no space before the unit (log values like
    /// "size=17.6GB")
    #[test]
    fn human_bytes_formats_units() {
        assert_eq!(human_bytes(0), "0B");
        assert_eq!(human_bytes(1000), "1000B");
        assert_eq!(human_bytes(1024), "1.0KB");
        assert_eq!(human_bytes(1536), "1.5KB");
        assert_eq!(human_bytes(80 << 30), "80.0GB");
    }

    /// The live transferred metric: bytes of the models before the
    /// current one plus the current model's own progress — clamped, so
    /// a noisy progress line cannot exceed the task total.
    #[test]
    fn transferred_bytes_single_and_multi_model() {
        // Single model: percent x size
        assert_eq!(transferred_bytes(0, 1000, 0.0), 0);
        assert_eq!(transferred_bytes(0, 1000, 0.5), 500);
        assert_eq!(transferred_bytes(0, 1000, 1.0), 1000);
        assert_eq!(transferred_bytes(0, 1000, 1.7), 1000, "clamped above 1");
        assert_eq!(transferred_bytes(0, 1000, -0.2), 0, "clamped below 0");
        // Multi model: the completed models count in full
        assert_eq!(transferred_bytes(1000, 2000, 0.25), 1500);
        assert_eq!(transferred_bytes(1000, 2000, 1.0), 3000);
        // Monotonic in percent (the board never sees the counter drop)
        let mut prev = 0;
        for p in 0..=100 {
            let v = transferred_bytes(1000, 2000, p as f32 / 100.0);
            assert!(v >= prev, "monotonic at {p}%: {v} after {prev}");
            prev = v;
        }
    }
}
