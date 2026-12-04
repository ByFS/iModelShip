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
        source_host: "192.0.2.10".into(),
        source_user: "svc".into(),
        source_pass: Some("pw".into()),
        identity: None,
        model_root: "/nfs/models".into(),
        target_root: "/data/models".into(),
    }
}

#[test]
fn catalog_parses_tab_separated_output() {
    let out = "Qwen\tQwen3-VL-2B-Instruct\t1000000\t42\t1\n\
               OpenBMB\tMiniCPM5-1B\t2000000\t7\t0\n";
    let models = parse_catalog_output(out);
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].author, "Qwen");
    assert_eq!(models[0].name, "Qwen3-VL-2B-Instruct");
    assert_eq!(models[0].size_bytes, 1_000_000);
    assert_eq!(models[0].files, 42);
    assert!(models[0].anchored);
    assert_eq!(models[1].author, "OpenBMB");
    assert!(!models[1].anchored);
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
    assert!(script.contains("\"/nfs/models\"/*/"), "lists authors under the configured root");
    assert!(script.contains("anchor/anchor_hash.json"), "probes the anchor marker");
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
                let models: Vec<ModelInfo> =
                    v["models"].as_array().map(|a| a.len() as u64).map_or(vec![], |_| vec![]);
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
    CatalogLoop::cycle(&cfg, &client).await.expect_err("source is unreachable");

    let pushes = seen.pushes.lock().unwrap().clone();
    assert_eq!(pushes.len(), 1, "one push per cycle");
    assert!(!pushes[0].1, "unreachable source reports source_ok=false");
}
