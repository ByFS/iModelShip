//! ims-agent: the transfer-plane binary. Runs on (or beside) the model
//! source node, pushes its model catalog to the dispatcher, and pulls
//! dispatch tasks to execute over SSH/rsync.

use std::sync::Arc;

use ims::agent::catalog::CatalogLoop;
use ims::agent::client::Client;
use ims::agent::config::AgentConfig;
use ims::agent::exec::RealExecutor;
use ims::agent::worker::run_agent;

pub async fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ims=info,ims_agent=info".into()),
        )
        .init();

    let cfg = match AgentConfig::from_env() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("ims-agent: {e}");
            std::process::exit(1);
        }
    };
    let client = match Client::new(&cfg.dispatcher_url, &cfg.token, &cfg.agent_id) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("ims-agent: invalid dispatcher url: {e}");
            std::process::exit(1);
        }
    };

    // Catalog reporting runs beside the task worker
    let catalog = CatalogLoop::run(cfg.clone(), client.clone());
    tokio::spawn(catalog);

    // The task worker runs on the main task forever
    run_agent(cfg, Arc::new(RealExecutor), client).await
}

fn main() -> anyhow::Result<()> {
    // Multi-threaded runtime: transfers, heartbeats and the catalog loop
    // run concurrently
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime")
        .block_on(run())
}
