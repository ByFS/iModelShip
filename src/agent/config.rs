//! ims-agent runtime configuration, read from the environment (systemd
//! units configure agents without arguments or config files).
//!
//! Required: `IMS_AGENT_TOKEN`. Everything else has a default that fits an
//! internal-network transfer agent.

use std::time::Duration;

/// Configuration for one `ims-agent` process.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// Base URL of the dispatcher's HTTP API, e.g. `http://10.0.0.5:8080`
    pub dispatcher_url: String,
    /// Shared bearer token checked by the dispatcher's agent middleware
    pub token: String,
    /// How long to wait between claim polls when idle (`IMS_POLL_INTERVAL`,
    /// default 2s)
    pub poll_interval: Duration,
    /// Lease length the dispatcher grants per claim (`IMS_LEASE_SECS`,
    /// default 60)
    pub lease_secs: u64,
    /// Progress-report cadence while transferring (`IMS_HEARTBEAT_SECS`,
    /// default 20; must stay below `lease_secs` so reports renew the lease)
    pub heartbeat_secs: Duration,
    /// Concurrent transfers this agent runs (`IMS_MAX_RUNNING`, default 2)
    pub max_running: usize,
    /// Stable identity this agent presents to the dispatcher via the
    /// `x-ims-agent-id` header (`IMS_AGENT_ID`, default "default"). Tasks
    /// can request a specific agent by this id.
    pub agent_id: String,
    /// How often a failing task is requeued before Done(Fail)
    /// (`IMS_RETRY_LIMIT`, default 3)
    pub retry_limit: u64,
    /// Source node the agent SSHes to for catalog scans
    /// (`IMS_SOURCE_HOST`). `None` = the agent runs on (or beside) the
    /// source node and scans the local filesystem — no SSH leg, no
    /// credentials. Set only for a genuinely remote source node
    pub source_host: Option<String>,
    /// Source node SSH user (`IMS_SOURCE_USER`, default root) — only
    /// used when `source_host` is set
    pub source_user: String,
    /// Source node SSH password (`IMS_SOURCE_PASS`) — only used when
    /// `source_host` is set
    pub source_pass: Option<String>,
    /// Optional SSH private key path for the source leg
    pub identity: Option<String>,
    /// Model root on the source node (default `/data/models`)
    pub model_root: String,
    /// Destination root on every target machine (default `/data/models`)
    pub target_root: String,
}

/// Defaults for every env-tunable field, so tests and the help text agree
/// on one set of values.
mod defaults {
    pub const POLL_INTERVAL_SECS: u64 = 2;
    pub const LEASE_SECS: u64 = 60;
    pub const HEARTBEAT_SECS: u64 = 20;
    pub const MAX_RUNNING: usize = 2;
    pub const RETRY_LIMIT: u64 = 3;
    pub const TARGET_ROOT: &str = "/data/models";
}

impl AgentConfig {
    /// Read the agent configuration from the environment. `Err` carries a
    /// human-readable message naming the offending variable (used verbatim
    /// by the agent's startup log).
    pub fn from_env() -> Result<AgentConfig, String> {
        let token = env_nonempty("IMS_AGENT_TOKEN").ok_or_else(|| {
            "IMS_AGENT_TOKEN is required (the dispatcher rejects agents without it)".to_string()
        })?;

        // The dispatcher address is required: a wrong default would
        // silently point the agent at another HTTP server on its own
        // host (symptom: claim 404) or at itself. Fail fast instead.
        let dispatcher_url = env_nonempty("IMS_DISPATCHER_URL")
            .ok_or_else(|| {
                "IMS_DISPATCHER_URL 为必填项 (调度器地址, 如 http://192.0.2.10:8080; \
                 不要猜测 127.0.0.1: agent 与调度器不在同一台机器)"
                    .to_string()
            })?
            .trim_end_matches('/')
            .to_string();

        // The model root is required: it points at the source node's
        // weight directory the catalog scan enumerates and rsync reads.
        // A silent /mnt/models default just reports "source unreachable"
        // from a wrong path on a misconfigured box, so fail fast.
        let model_root = env_nonempty("IMS_MODEL_ROOT")
            .ok_or_else(|| {
                "IMS_MODEL_ROOT 为必填项 (源节点的模型权重目录, 如 /data/models; \
                 catalog 枚举与 rsync 传输都从这里读取)"
                    .to_string()
            })?
            .trim_end_matches('/')
            .to_string();

        let poll_interval =
            Duration::from_secs(env_secs("IMS_POLL_INTERVAL", defaults::POLL_INTERVAL_SECS)?);
        let lease_secs = env_secs("IMS_LEASE_SECS", defaults::LEASE_SECS)?;
        let heartbeat_secs =
            Duration::from_secs(env_secs("IMS_HEARTBEAT_SECS", defaults::HEARTBEAT_SECS)?);
        if heartbeat_secs >= Duration::from_secs(lease_secs) {
            return Err(format!(
                "IMS_HEARTBEAT_SECS ({}) must be below IMS_LEASE_SECS ({}) so reports renew the lease before it expires",
                heartbeat_secs.as_secs(),
                lease_secs
            ));
        }

        let max_running = env_num("IMS_MAX_RUNNING", defaults::MAX_RUNNING)?;
        let retry_limit = env_secs("IMS_RETRY_LIMIT", defaults::RETRY_LIMIT)?;

        Ok(AgentConfig {
            dispatcher_url,
            token,
            agent_id: env_or("IMS_AGENT_ID", "default"),
            poll_interval,
            lease_secs,
            heartbeat_secs,
            max_running,
            retry_limit,
            source_host: env_nonempty("IMS_SOURCE_HOST"),
            source_user: env_or("IMS_SOURCE_USER", "root"),
            source_pass: env_nonempty("IMS_SOURCE_PASS"),
            identity: env_nonempty("IMS_IDENTITY"),
            model_root,
            target_root: env_or("IMS_TARGET_ROOT", defaults::TARGET_ROOT),
        })
    }
}

/// First non-empty value of the variable, or `None`
fn env_nonempty(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

/// Value of the variable, or `default` when unset/empty
fn env_or(k: &str, default: &str) -> String {
    env_nonempty(k).unwrap_or_else(|| default.to_string())
}

/// Seconds-valued variable: must parse as u64 and be >= 1
fn env_secs(k: &str, default: u64) -> Result<u64, String> {
    match env_nonempty(k) {
        None => Ok(default),
        Some(v) => v
            .parse::<u64>()
            .map(|n| n.max(1))
            .map_err(|_| format!("{k} must be a positive number of seconds, got {v}")),
    }
}

/// Numeric variable: must parse and be >= 1
fn env_num<T: std::str::FromStr>(k: &str, default: T) -> Result<T, String> {
    match env_nonempty(k) {
        None => Ok(default),
        Some(v) => v
            .parse::<T>()
            .map_err(|_| format!("{k} must be a number, got {v}")),
    }
}
