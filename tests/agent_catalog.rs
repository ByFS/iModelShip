//! Agent catalog tests: parsing the source node's tab-separated
//! enumeration output, and marking the source unreachable when the SSH
//! enumeration fails.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::Router;

use ims::agent::catalog::{catalog_script, parse_catalog_output, CatalogLoop};
use ims::agent::client::Client;
use ims::agent::config::AgentConfig;
use ims::state::ModelInfo;

fn agent_config(base: &str) -> AgentConfig {
    AgentConfig {
        agent_id: "net-a".to_string(),
        dispatcher_url: base.to_string(),
        token: "t0".into(),
        poll_interval: Duration::from_secs(2),
        lease_secs: 60,
        heartbeat_secs: Duration::from_secs(20),
        max_running: 2,
        retry_limit: 3,
        source_host: Some("192.0.2.10".into()),
        source_user: "svc".into(),
        source_pass: Some("pw".into()),
        identity: None,
        model_root: "/nfs/models".into(),
        target_root: "/data/models".into(),
    }
}

#[test]
fn catalog_parses_tab_separated_output() {
    // Six columns: platform, author, name, size, files, anchor
    let out = "HuggingFace\tQwen\tQwen3-VL-2B-Instruct\t1000000\t42\t1\n\
               ModelScope\tOpenBMB\tMiniCPM5-1B\t2000000\t7\t0\n";
    let models = parse_catalog_output(out);
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].platform, "HuggingFace");
    assert_eq!(models[0].author, "Qwen");
    assert_eq!(models[0].name, "Qwen3-VL-2B-Instruct");
    assert_eq!(models[0].size_bytes, 1_000_000);
    assert_eq!(models[0].files, 42);
    assert!(models[0].anchored);
    assert_eq!(models[1].platform, "ModelScope");
    assert_eq!(models[1].author, "OpenBMB");
    assert!(!models[1].anchored);
}

#[test]
fn catalog_parses_legacy_five_column_output() {
    // An older agent's script emits five columns without the platform:
    // parse must not break, platform degrades to empty
    let out = "Qwen\tQwen3-VL-2B-Instruct\t1000000\t42\t1\n";
    let models = parse_catalog_output(out);
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].author, "Qwen");
    assert_eq!(models[0].name, "Qwen3-VL-2B-Instruct");
    assert_eq!(models[0].size_bytes, 1_000_000);
    assert_eq!(
        models[0].platform, "",
        "legacy payload keeps an empty platform"
    );
}

#[test]
fn catalog_skips_malformed_lines() {
    let out = "Qwen\tQwen3-VL\t100\t3\t1\nno-tabs-here\n\nA\tB\tbad\t2\t0\n";
    let models = parse_catalog_output(out);
    // The malformed lines are skipped, the good one survives
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].name, "Qwen3-VL");
    assert_eq!(models[1].size_bytes, 0, "unparseable size becomes 0");
}

#[test]
fn catalog_script_targets_configured_root() {
    let script = catalog_script("/nfs/models");
    assert!(
        script.contains("walk \"/nfs/models\" \"\""),
        "walks from the configured root"
    );
    assert!(
        script.contains("anchor/anchor_hash.json"),
        "probes the anchor marker"
    );
    // The new script reports a platform column first
    assert!(
        script.contains("printf '%s\\t%s\\t%s\\t%s\\t%s\\t%s\\n'"),
        "six columns out"
    );
}

/// A fake dispatcher recording catalog pushes.
#[derive(Default)]
struct Seen {
    pushes: Mutex<Vec<(Vec<ModelInfo>, bool)>>,
}

async fn fake_dispatcher(seen: Arc<Seen>) -> String {
    let app = Router::new().route(
        "/api/agent/catalog",
        post(move |req: Request<Body>| {
            let seen = seen.clone();
            async move {
                let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                    .await
                    .unwrap_or_default();
                let v: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                let models: Vec<ModelInfo> = v["models"]
                    .as_array()
                    .map(|a| a.len() as u64)
                    .map_or(vec![], |_| vec![]);
                let _ = models;
                let source_ok = v["source_ok"].as_bool().unwrap_or(false);
                seen.pushes.lock().unwrap().push((vec![], source_ok));
                axum::http::StatusCode::OK.into_response()
            }
        }),
    );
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

#[tokio::test]
async fn catalog_error_marks_source_unreachable() {
    // The source host is unreachable (TEST-NET address, nothing listens);
    // enumerate fails and the loop pushes source_ok=false with no models
    let seen = Arc::new(Seen::default());
    let base = fake_dispatcher(seen.clone()).await;
    let cfg = Arc::new(agent_config(&base));
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());

    // One catalog cycle against the dead source
    CatalogLoop::cycle(&cfg, &client)
        .await
        .expect_err("source is unreachable");

    let pushes = seen.pushes.lock().unwrap().clone();
    assert_eq!(pushes.len(), 1, "one push per cycle");
    assert!(!pushes[0].1, "unreachable source reports source_ok=false");
}

// ---- Local enumeration (no IMS_SOURCE_HOST: walk the disk) ----

use std::fs;

fn write(path: &std::path::Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

#[tokio::test]
async fn local_scan_finds_three_level_models_and_skips_platform_dirs() {
    let tmp = tempfile_dir();
    // The user's real layout: root/platform/author/model with HuggingFace
    // and ModelScope as platform layers
    write(&tmp.join("HuggingFace/Qwen/Qwen3-VL-2B/config.json"), b"{}");
    write(
        &tmp.join("HuggingFace/Qwen/Qwen3-VL-2B/model.safetensors"),
        &[1u8; 100],
    );
    write(&tmp.join("HuggingFace/DeepSeek-R1/config.json"), b"{}");
    write(
        &tmp.join("ModelScope/OpenBMB/MiniCPM5-1B/config.json"),
        b"{}",
    );

    let models = ims::agent::catalog::enumerate(&local_cfg(&tmp))
        .await
        .unwrap();
    assert_eq!(models.len(), 3, "platform dirs are not models: {models:?}");
    let by_name: std::collections::BTreeMap<&str, &ModelInfo> =
        models.iter().map(|m| (m.name.as_str(), m)).collect();
    let qwen = by_name["Qwen3-VL-2B"];
    assert_eq!(
        qwen.author, "Qwen",
        "author = the directory right above the model"
    );
    assert_eq!(qwen.files, 2);
    assert_eq!(
        qwen.size_bytes, 102,
        "recursive byte size, config.json is 2 bytes"
    );
    assert!(
        by_name.contains_key("DeepSeek-R1"),
        "three-deep model enumerated"
    );
    assert!(
        by_name.contains_key("MiniCPM5-1B"),
        "second platform enumerated"
    );
    // HuggingFace/DeepSeek-R1: files sit directly in DeepSeek-R1, so it is
    // the model and its platform dir is the author
    assert_eq!(by_name["DeepSeek-R1"].author, "HuggingFace");
    assert_eq!(by_name["MiniCPM5-1B"].author, "OpenBMB");
    // platform = the first-level directory under the root
    assert_eq!(by_name["Qwen3-VL-2B"].platform, "HuggingFace");
    assert_eq!(by_name["DeepSeek-R1"].platform, "HuggingFace");
    assert_eq!(by_name["MiniCPM5-1B"].platform, "ModelScope");
}

#[tokio::test]
async fn local_scan_reports_anchor_and_flat_layout() {
    let tmp = tempfile_dir();
    // Flat author/model layout, matching the SSH script's assumption
    write(&tmp.join("Qwen/Qwen3-VL-2B/config.json"), b"{}");
    // Anchored model: the icheck anchor marker exists
    write(
        &tmp.join("Qwen/Anchored-1/.iCheck/anchor/anchor_hash.json"),
        b"{}",
    );
    write(&tmp.join("Qwen/Anchored-1/model.bin"), b"x");

    let models = ims::agent::catalog::enumerate(&local_cfg(&tmp))
        .await
        .unwrap();
    assert_eq!(models.len(), 2);
    let anchored: Vec<_> = models.iter().filter(|m| m.name == "Anchored-1").collect();
    assert_eq!(anchored.len(), 1);
    assert!(
        anchored[0].anchored,
        ".iCheck/anchor/anchor_hash.json marks anchored"
    );
    assert_eq!(
        anchored[0].files, 1,
        ".iCheck bookkeeping is excluded from the file count"
    );
    let plain: Vec<_> = models.iter().filter(|m| m.name == "Qwen3-VL-2B").collect();
    assert!(!plain[0].anchored);
    // Flat layout: the platform equals the author-level directory name
    assert_eq!(
        plain[0].platform, "Qwen",
        "two-level layout: platform = author"
    );
}

#[tokio::test]
async fn local_scan_missing_root_reports_error_and_unreachable() {
    let tmp = tempfile_dir();
    let gone = tmp.join("does-not-exist");
    // The loop folds the enumeration error into source_ok=false + empty push
    let seen = Arc::new(Seen::default());
    let base = fake_dispatcher(seen.clone()).await;
    let mut cfg = local_cfg(&gone);
    cfg.dispatcher_url = base.clone();
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());
    CatalogLoop::cycle(&Arc::new(cfg), &client)
        .await
        .expect_err("cycle returns the error");
    let pushes = seen.pushes.lock().unwrap().clone();
    assert_eq!(pushes.len(), 1);
    assert!(
        !pushes[0].1,
        "unreadable local root reports source_ok=false"
    );
    assert!(pushes[0].0.is_empty(), "no models when the root is missing");
}

/// An AgentConfig with no IMS_SOURCE_HOST: local scan mode
fn local_cfg(root: &std::path::Path) -> AgentConfig {
    AgentConfig {
        agent_id: "net-a".to_string(),
        dispatcher_url: "http://127.0.0.1:1".to_string(),
        token: "t0".into(),
        poll_interval: Duration::from_secs(2),
        lease_secs: 60,
        heartbeat_secs: Duration::from_secs(20),
        max_running: 2,
        retry_limit: 3,
        source_host: None,
        source_user: "root".into(),
        source_pass: None,
        identity: None,
        model_root: root.to_string_lossy().into_owned(),
        target_root: "/data/models".into(),
    }
}

/// A fresh temp directory for one test
fn tempfile_dir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "ims-catalog-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&d).unwrap();
    d
}

// ---- Fast retry until the first successful push ----

/// Until the first push SUCCEEDS, push failures retry on the fast
/// cadence (~2s): a dispatcher that starts after the agent gets the
/// catalog within one fast period, not up to 30s later.
#[tokio::test]
async fn push_failures_retry_fast_before_first_success() {
    let seen = Arc::new(Seen::default());
    // A dispatcher answering 503 to every push: attempts are recorded,
    // never a success — the fast cadence must show up in the count.
    // Local scan mode with a real (empty) root so enumeration succeeds
    // and the failure is genuinely on the push side.
    let base = failing_dispatcher(seen.clone()).await;
    let mut cfg = local_cfg(&tempfile_dir());
    cfg.dispatcher_url = base.clone();
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());

    let loop_cfg = Arc::new(cfg);
    let loop_client = client.clone();
    tokio::spawn(async move {
        CatalogLoop::run(loop_cfg, loop_client).await;
    });

    // Real time: within ~7s the fast cadence (2s) must have fired the
    // immediate attempt plus at least two fast retries; the 30s period
    // would have made exactly one attempt
    tokio::time::sleep(std::time::Duration::from_secs(7)).await;
    let attempts = seen.pushes.lock().unwrap().len();
    assert!(
        attempts >= 3,
        "fast retries fired {attempts}x in 7s, expected >= 3"
    );
}

/// After the first successful push the loop is back on the 30s period —
/// a dispatcher that goes down later never gets hammered at 2s.
#[tokio::test]
async fn push_failures_slow_down_after_first_success() {
    let seen = Arc::new(Seen::default());
    let base = fake_dispatcher(seen.clone()).await;
    // Local scan mode with a real empty root: the immediate push lands
    // instantly. agent_config's SSH leg would stall ~5s against its
    // TEST-NET source and race the assertion window.
    let mut cfg = local_cfg(&tempfile_dir());
    cfg.dispatcher_url = base.clone();
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());

    let loop_cfg = Arc::new(cfg);
    let loop_client = client.clone();
    tokio::spawn(async move {
        CatalogLoop::run(loop_cfg, loop_client).await;
    });

    // ~5s: the immediate success plus zero retries (next attempt at 30s)
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    let pushes = seen.pushes.lock().unwrap().len();
    assert_eq!(
        pushes, 1,
        "no fast retries after a successful push, got {pushes}"
    );
}

/// Enumerate failures keep the slow cadence even before the first
/// success: a bad local model root must not turn into a 2s disk hammer.
#[tokio::test]
async fn enumerate_failures_never_retry_fast() {
    let seen = Arc::new(Seen::default());
    let base = fake_dispatcher(seen.clone()).await;
    // Local mode with a missing root: enumerate fails, the best-effort
    // empty push succeeds, so the cycle error is Enumerate
    let mut cfg = local_cfg(&std::env::temp_dir().join("ims-no-such-root"));
    cfg.dispatcher_url = base.clone();
    let client = Arc::new(Client::new(&base, "t0", "net-a").unwrap());

    let cfg = Arc::new(cfg);
    let loop_client = client.clone();
    tokio::spawn(async move {
        CatalogLoop::run(cfg, loop_client).await;
    });

    // ~7s: the immediate cycle, then nothing until 30s
    tokio::time::sleep(std::time::Duration::from_secs(7)).await;
    let pushes = seen.pushes.lock().unwrap().len();
    assert_eq!(
        pushes, 1,
        "enumerate failure keeps the 30s cadence, got {pushes} pushes in 7s"
    );
}

/// A dispatcher answering 503 to every catalog push, recording each try
async fn failing_dispatcher(seen: Arc<Seen>) -> String {
    let app = Router::new().route(
        "/api/agent/catalog",
        post(move |_req: Request<Body>| {
            let seen = seen.clone();
            async move {
                seen.pushes.lock().unwrap().push((vec![], false));
                axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
            }
        }),
    );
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
