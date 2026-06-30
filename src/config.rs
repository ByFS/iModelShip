//! Runtime configuration, assembled from CLI args and environment variables.
//!
//! Environment variables override CLI defaults so that systemd units can
//! configure the service without editing a binary or a checked-in file.

/// Runtime configuration for `ims serve`.
///
/// The controller never touches the model repository: it holds no
/// repository-side or target identity credentials. Every path and key
/// is the agent's own environment.
#[derive(Debug, Clone)]
pub struct Config {
    pub port: u16,
    /// Destination root on the target machine (reported for display;
    /// the agent's own `IMS_TARGET_ROOT` is what transfers use).
    pub target_root: String,
    pub max_running: usize,
    pub db_path: String,
    /// Secret used to derive the AES key that encrypts the source-node
    /// credential at rest (`IMS_SECRET`). `None` falls back to a
    /// deterministic development key — set it in production.
    pub secret: Option<String>,
    /// Shared bearer token for the transfer agents (`IMS_AGENT_TOKEN`).
    /// `None` rejects every agent endpoint with 401 — the dispatcher then
    /// runs without agents until it is configured.
    pub agent_token: Option<String>,
    /// Lease length handed out by claim and renewed by every report
    /// (`IMS_LEASE_SECS`, default 60).
    pub lease_secs: i64,
    /// How often a failing task is requeued before it is Done(Fail)
    /// (`IMS_RETRY_LIMIT`, default 3).
    pub retry_limit: i64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            port: 8080,
            target_root: "/data/models".to_string(),
            max_running: 2,
            db_path: "/var/lib/ims/ims.db".to_string(),
            secret: None,
            agent_token: None,
            lease_secs: 60,
            retry_limit: 3,
        }
    }
}


impl Config {
    /// Build config from CLI args, then override with environment variables.
    pub fn from_env_or_args(port: u16) -> Config {
        let mut cfg = Config { port, ..Config::default() };
        if let Ok(v) = std::env::var("IMS_TARGET_ROOT") {
            cfg.target_root = v;
        }
        if let Ok(v) = std::env::var("IMS_DB_PATH") {
            cfg.db_path = v;
        }
        if let Ok(v) = std::env::var("IMS_MAX_RUNNING") {
            if let Ok(n) = v.parse::<usize>() {
                cfg.max_running = n.max(1);
            }
        }
        if let Ok(v) = std::env::var("IMS_SECRET") {
            if !v.is_empty() {
                cfg.secret = Some(v);
            }
        }
        if let Ok(v) = std::env::var("IMS_AGENT_TOKEN") {
            if !v.is_empty() {
                cfg.agent_token = Some(v);
            }
        }
        if let Ok(v) = std::env::var("IMS_LEASE_SECS") {
            if let Ok(n) = v.parse::<i64>() {
                cfg.lease_secs = n.max(1);
            }
        }
        if let Ok(v) = std::env::var("IMS_RETRY_LIMIT") {
            if let Ok(n) = v.parse::<i64>() {
                cfg.retry_limit = n.max(1);
            }
        }
        cfg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let cfg = Config::default();
        assert_eq!(cfg.port, 8080);
        assert_eq!(cfg.max_running, 2);
    }

    #[test]
    fn env_overrides_defaults() {
        // Env vars are process-global and tests run in parallel, so set unique
        // names is not possible; instead exercise the override directly.
        std::env::set_var("IMS_TARGET_ROOT", "/env/models");
        let cfg = Config::from_env_or_args(9090);
        assert_eq!(cfg.port, 9090);
        assert_eq!(cfg.target_root, "/env/models");
    }
}
