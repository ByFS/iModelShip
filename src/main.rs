use std::sync::{Arc, Mutex};

use ims::app;
use ims::cli;
use ims::config;
use ims::queue::runner::Runner;
use ims::state::AppState;
use ims::store::db::Sqlite;

use axum::routing::get;
use axum::Router;
use clap::Parser;

pub async fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ims=info".into()),
        )
        .init();

    let args = cli::Cli::parse();
    let cli::Command::Serve(serve) = args.command;
    let cfg = config::Config::from_env_or_args(serve.port);

    let db = Arc::new(Mutex::new(Sqlite::open(&cfg.db_path).map_err(|e| {
        anyhow::anyhow!(
            "无法打开数据库 {path}: {e}\n\
                 原因通常是父目录不存在或当前用户不可写 (默认路径 /var/lib/ims 需要 root)\n\
                 解决: 先建目录 (sudo mkdir -p /var/lib/ims) 后以服务运行, \
                 或用 IMS_DB_PATH 指向当前用户可写的路径, 如 IMS_DB_PATH=./ims.db",
            path = cfg.db_path
        )
    })?));
    {
        let mut db = db.lock().unwrap();
        // No-trace principle: registry rows of agents that can no longer
        // authenticate, and revoked credential rows, are traces — wipe
        // them before anything else so a restart never inherits them.
        // Business data (tasks, logs, users) is never touched.
        db.purge_traces()
            .map_err(|e| anyhow::anyhow!("purge traces: {e}"))?;
        if let Some(password) = db
            .seed_admin()
            .map_err(|e| anyhow::anyhow!("seed admin: {e}"))?
        {
            eprintln!("ims: generated initial admin password: {password}");
            eprintln!(
                "ims: this is shown only once; set IMS_ADMIN_PASSWORD or change it after login"
            );
        }
    }
    let runner = Runner::new(db.clone(), cfg.clone());
    let runner_for_sweep = runner.clone();

    // Lease sweeper: a crashed agent leaves its claimed task in a running
    // state with an expired lease; requeue it (or fail it at the retry
    // limit) so the queue keeps moving. Half the lease window is a safe
    // upper bound on detection latency.
    {
        let sweeper = runner_for_sweep.clone();
        let period = std::time::Duration::from_secs(cfg.lease_secs.max(2) as u64 / 2);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(period);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                sweeper.sweep_expired();
            }
        });
    }

    let state = AppState::new(db, runner, cfg.clone());
    let api = app::router(state);

    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(api);

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", cfg.port)).await?;
    tracing::info!(
        "ims controller starting: port={} db={} lease={}s retry_limit={} agent_token={}",
        cfg.port,
        cfg.db_path,
        cfg.lease_secs,
        cfg.retry_limit,
        if cfg.agent_token.is_some() {
            "present"
        } else {
            "absent"
        }
    );
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("ims: fatal: {e:#}");
        std::process::exit(1);
    }
}
