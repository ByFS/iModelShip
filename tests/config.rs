use std::sync::Mutex;

use ims::config::Config;

// Env vars are process-global and these tests set the same IMS_* names, so
// they must not run in parallel with each other. Serialize them with a lock.
static ENV_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn defaults_are_sane() {
    let cfg = Config::default();
    assert_eq!(cfg.port, 8080);
    assert_eq!(cfg.max_running, 2);
    assert_eq!(cfg.model_root, "/mnt/models");
    assert_eq!(cfg.source_host, "127.0.0.1");
    assert_eq!(cfg.source_user, "root");
}

#[test]
fn env_overrides_defaults() {
    let _guard = ENV_LOCK.lock().unwrap();
    std::env::set_var("IMS_MODEL_ROOT", "/env/models");
    std::env::set_var("IMS_SOURCE_HOST", "source.internal");
    std::env::set_var("IMS_SOURCE_USER", "svc");
    let cfg = Config::from_env_or_args(9090);
    assert_eq!(cfg.port, 9090);
    assert_eq!(cfg.model_root, "/env/models");
    assert_eq!(cfg.source_host, "source.internal");
    assert_eq!(cfg.source_user, "svc");
}

#[test]
fn source_user_and_model_root_env_are_read() {
    let _guard = ENV_LOCK.lock().unwrap();
    std::env::set_var("IMS_SOURCE_USER", "backup-svc");
    std::env::set_var("IMS_MODEL_ROOT", "/srv/nfs/models");
    let cfg = Config::from_env_or_args(8080);
    assert_eq!(cfg.source_user, "backup-svc");
    assert_eq!(cfg.model_root, "/srv/nfs/models");
}

#[test]
fn agent_settings_env_are_read() {
    let _guard = ENV_LOCK.lock().unwrap();
    std::env::set_var("IMS_AGENT_TOKEN", "token-value");
    std::env::set_var("IMS_LEASE_SECS", "120");
    std::env::set_var("IMS_RETRY_LIMIT", "5");
    let cfg = Config::from_env_or_args(8080);
    assert_eq!(cfg.agent_token.as_deref(), Some("token-value"));
    assert_eq!(cfg.lease_secs, 120);
    assert_eq!(cfg.retry_limit, 5);

    std::env::remove_var("IMS_AGENT_TOKEN");
    std::env::remove_var("IMS_LEASE_SECS");
    std::env::remove_var("IMS_RETRY_LIMIT");
    let cfg = Config::from_env_or_args(8080);
    assert_eq!(cfg.agent_token, None, "no IMS_AGENT_TOKEN -> None (agents get 401)");
    assert_eq!(cfg.lease_secs, 60, "lease default 60s");
    assert_eq!(cfg.retry_limit, 3, "retry default 3");
}

// ---- AgentConfig (ims-agent side) ----

use ims::agent::config::AgentConfig;

#[test]
fn agent_config_requires_token() {
    let _guard = ENV_LOCK.lock().unwrap();
    std::env::remove_var("IMS_AGENT_TOKEN");
    let err = AgentConfig::from_env().expect_err("missing token must fail");
    assert!(
        err.contains("IMS_AGENT_TOKEN"),
        "error names the missing variable: {err}"
    );
}

#[test]
fn agent_config_requires_dispatcher_url() {
    let _guard = ENV_LOCK.lock().unwrap();
    std::env::set_var("IMS_AGENT_TOKEN", "tok-1");
    std::env::remove_var("IMS_DISPATCHER_URL");
    let err = AgentConfig::from_env().expect_err("missing dispatcher url must fail");
    assert!(
        err.contains("IMS_DISPATCHER_URL"),
        "error names the missing variable: {err}"
    );
    assert!(
        err.contains("调度器"),
        "error explains what the value should be: {err}"
    );
}

#[test]
fn agent_config_requires_model_root() {
    let _guard = ENV_LOCK.lock().unwrap();
    std::env::set_var("IMS_AGENT_TOKEN", "tok-1");
    std::env::set_var("IMS_DISPATCHER_URL", "http://10.0.0.5:8080");
    std::env::remove_var("IMS_MODEL_ROOT");
    let err = AgentConfig::from_env().expect_err("missing model root must fail");
    assert!(
        err.contains("IMS_MODEL_ROOT"),
        "error names the missing variable: {err}"
    );
    assert!(
        err.contains("模型"),
        "error explains what the value should be: {err}"
    );
}


#[test]
fn agent_config_defaults_and_overrides() {
    let _guard = ENV_LOCK.lock().unwrap();
    std::env::set_var("IMS_AGENT_TOKEN", "tok-1");
    // Wipe the optional overrides so defaults apply
    for k in [
        "IMS_POLL_INTERVAL",
        "IMS_HEARTBEAT_SECS",
        "IMS_MAX_RUNNING",
        "IMS_SOURCE_HOST",
        "IMS_SOURCE_USER",
        "IMS_SOURCE_PASS",
        "IMS_IDENTITY",
        "IMS_MODEL_ROOT",
        "IMS_TARGET_ROOT",
        "IMS_LEASE_SECS",
        "IMS_RETRY_LIMIT",
    ] {
        std::env::remove_var(k);
    }
    std::env::set_var("IMS_DISPATCHER_URL", "http://10.0.0.5:8080/");
    std::env::set_var("IMS_MODEL_ROOT", "/data/models-1");
    let cfg = AgentConfig::from_env().unwrap();
    assert_eq!(cfg.token, "tok-1");
    assert_eq!(cfg.dispatcher_url, "http://10.0.0.5:8080", "trailing slash trimmed");
    assert_eq!(cfg.poll_interval, std::time::Duration::from_secs(2));
    assert_eq!(cfg.heartbeat_secs, std::time::Duration::from_secs(20));
    assert!(cfg.heartbeat_secs < std::time::Duration::from_secs(cfg.lease_secs), "heartbeat must fit in the lease");
    assert_eq!(cfg.retry_limit, 3);
    assert_eq!(cfg.source_host, None, "no IMS_SOURCE_HOST = local scan, no SSH");
    assert_eq!(cfg.model_root, "/data/models-1", "model root comes from env, no default");


    // Overrides
    std::env::set_var("IMS_DISPATCHER_URL", "http://10.1.0.9:9090/");
    std::env::set_var("IMS_POLL_INTERVAL", "5");
    std::env::set_var("IMS_HEARTBEAT_SECS", "15");
    std::env::set_var("IMS_MAX_RUNNING", "4");
    std::env::set_var("IMS_SOURCE_HOST", "src.internal");
    std::env::set_var("IMS_SOURCE_USER", "svc");
    std::env::set_var("IMS_SOURCE_PASS", "pw");
    std::env::set_var("IMS_IDENTITY", "/keys/id_ed25519");
    std::env::set_var("IMS_MODEL_ROOT", "/nfs/models");
    std::env::set_var("IMS_TARGET_ROOT", "/data/models");
    let cfg = AgentConfig::from_env().unwrap();
    assert_eq!(cfg.dispatcher_url, "http://10.1.0.9:9090");
    assert_eq!(cfg.poll_interval, std::time::Duration::from_secs(5));
    assert_eq!(cfg.heartbeat_secs, std::time::Duration::from_secs(15));
    assert_eq!(cfg.max_running, 4);
    assert_eq!(cfg.source_host.as_deref(), Some("src.internal"));
    assert_eq!(cfg.source_user, "svc");
    assert_eq!(cfg.source_pass.as_deref(), Some("pw"));
    assert_eq!(cfg.identity.as_deref(), Some("/keys/id_ed25519"));
    assert_eq!(cfg.model_root, "/nfs/models");
    assert_eq!(cfg.target_root, "/data/models");

    std::env::set_var("IMS_HEARTBEAT_SECS", "120");
    std::env::set_var("IMS_LEASE_SECS", "60");
    let err = AgentConfig::from_env().expect_err("heartbeat >= lease must fail");
    assert!(err.contains("HEARTBEAT"), "error explains the heartbeat/lease rule: {err}");

    std::env::remove_var("IMS_AGENT_TOKEN");
    std::env::remove_var("IMS_LEASE_SECS");
    std::env::remove_var("IMS_HEARTBEAT_SECS");
    std::env::remove_var("IMS_DISPATCHER_URL");
    std::env::remove_var("IMS_MODEL_ROOT");
}
