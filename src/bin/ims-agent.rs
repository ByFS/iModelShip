//! ims-agent: the transfer-plane binary. Runs on (or beside) the model
//! source node, pushes its model catalog to the dispatcher, and pulls
//! dispatch tasks to execute over SSH/rsync.

use std::sync::Arc;

use ims::agent::catalog::CatalogLoop;
use ims::agent::client::Client;
use ims::agent::config::AgentConfig;
use ims::agent::exec::RealExecutor;
use ims::agent::probe;
use ims::agent::worker::run_agent;

pub async fn run() -> anyhow::Result<()> {
    // Help wins over config validation: `--help`/`-h` must print usage
    // even when the environment is unconfigured
    if std::env::args().any(|a| a == "--help" || a == "-h") {
        print!("{}", HELP);
        return Ok(());
    }
    // SSH diagnostic probe: exercise the exact production russh path
    // (connect -> authenticate -> exec 'uname -m') against one target,
    // printing every step. Run it on the agent machine when a transfer
    // dies on "no exit status" — the step-by-step output shows where the
    // channel breaks where OpenSSH's own client cannot reproduce it.
    // Passes the plain command line through to the probe module.
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = probe::maybe_run(&args).await? {
        std::process::exit(code);
    }
    // Config preflight for systemd ExecStartPre: validate the same
    // from_env + client checks the real startup path uses, then exit 0.
    // A broken environment file makes `systemctl start` fail before the
    // service ever loops, instead of a restart-on-failure treadmill.
    if std::env::args().any(|a| a == "--validate-config") {
        match AgentConfig::from_env() {
            Ok(cfg) => match Client::new(&cfg.dispatcher_url, &cfg.token, &cfg.agent_id) {
                Ok(_) => {
                    println!("ims-agent: config ok");
                    return Ok(());
                }
                Err(e) => {
                    eprintln!("ims-agent: {e}");
                    std::process::exit(1);
                }
            },
            Err(e) => {
                eprintln!("ims-agent: {e}");
                std::process::exit(1);
            }
        }
    }
    // Default filter is plain "info": the crate target is `ims` for the
    // whole binary (there is no ims_agent target), and INFO events from
    // everything this process links stay visible out of the box.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cfg = match AgentConfig::from_env() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("ims-agent: {e}");
            eprintln!("ims-agent: run with --help for the variable list");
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
    // Startup summary: what this agent is, never the credential values.
    // (token presence, not its content — the secret red line)
    tracing::info!(
        "ims-agent starting: agent_id={} dispatcher={} model_root={} target_root={} max_running={} poll_interval={}s lease={}s token=present({} chars)",
        cfg.agent_id,
        cfg.dispatcher_url,
        cfg.model_root,
        cfg.target_root,
        cfg.max_running,
        cfg.poll_interval.as_secs(),
        cfg.lease_secs,
        cfg.token.len()
    );

    // Catalog reporting runs beside the task worker
    let catalog = CatalogLoop::run(cfg.clone(), client.clone());
    tokio::spawn(catalog);

    // The task worker runs on the main task forever
    run_agent(cfg, Arc::new(RealExecutor), client).await
}

/// Usage text for `--help`. ims-agent has no subcommands: everything is
/// environment-driven, so help lists the variables and their defaults.
const HELP: &str = "\
ims-agent — iModelShip transfer agent

Runs on (or beside) the model source node. Pulls tasks from the dispatcher
and drives source->target SSH/rsync transfers. No subcommands; configure
by environment.

Usage:
  ims-agent                    run the transfer agent
  ims-agent --validate-config  check the environment then exit
    (systemd ExecStartPre uses this; a missing required variable
     exits 1 with the offending name on stderr)
  ims-agent --probe-ssh HOST USER [--pass ENV_VAR] [--key KEY_PATH] [--cmd COMMAND] [--full]
    (diagnostic only: run the production SSH path against one target
     and print every step — use it when a transfer dies on
     \"no exit status\" that manual ssh does not reproduce; --full also
     exercises the production key injection (install_key + remove_key
     under the ims-task-0 marker, target left clean))

Exits with status 1 after 3 consecutive claim rejections (HTTP 401):
the credential was revoked in the dispatcher web UI. Regenerate it
there and update this machine's environment file; network errors are
never fatal and retry on the next poll.

Environment:
  IMS_AGENT_TOKEN        (required) credential minted in the dispatcher
                         web UI (settings -> agent credentials)
  IMS_DISPATCHER_URL     (required) dispatcher address, e.g.
                         http://192.168.201.23:8080 — the agent box is
                         a different machine, never assume 127.0.0.1
  IMS_AGENT_ID           agent identity for multi-network routing
                         (default: default)
  IMS_POLL_INTERVAL      claim poll cadence in seconds (default: 2)
  IMS_LEASE_SECS         lease length in seconds (default: 60)
  IMS_HEARTBEAT_SECS     heartbeat cadence in seconds (default: 20, must
                         stay below IMS_LEASE_SECS)
  IMS_MAX_RUNNING        concurrent task limit (default: 2)
  IMS_RETRY_LIMIT        requeue limit (default: 3)
  IMS_SOURCE_HOST        remote repository host, when the model weights
                         live on a different machine than this agent —
                         used ONLY for catalog scans; set only for that
                         case; unset = read the local IMS_MODEL_ROOT
                         directly (no SSH, no IMS_SOURCE_USER/
                         IMS_SOURCE_PASS needed)
  IMS_SOURCE_USER        remote repository SSH user (default: root)
  IMS_SOURCE_PASS        remote repository SSH password
  IMS_IDENTITY           private key for keyless target logins (transfers
                         run on this machine; the controller has no
                         identity configuration anymore)
  IMS_MODEL_ROOT         (required) model weight directory on this
                         machine, e.g. /data/models — catalog scans and
                         rsync reads happen from here
  IMS_TARGET_ROOT        landing root on target machines
                         (default: /data/models)
  RUST_LOG               log filter (default: info — startup summary,
                         claim, key install, transfer start/done with
                         speed, verify verdict, terminal state; debug
                         adds heartbeats and SSH channel forensics)

Example:
  IMS_AGENT_TOKEN=secret IMS_AGENT_ID=net-a ./ims-agent
";

fn main() -> anyhow::Result<()> {
    // Multi-threaded runtime: transfers, heartbeats and the catalog loop
    // run concurrently
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime")
        .block_on(run())
}
