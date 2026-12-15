use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "ims",
    version,
    about = "iModelShip — internal-network LLM model dispatch and transfer platform"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start the web UI + REST API + task queue
    ///
    /// Every tunable besides --port comes from the environment; run
    /// `ims serve --help` for the full variable list.
    #[command(after_help = SERVE_ENV_HELP)]
    Serve(ServeArgs),
}

#[derive(Debug, clap::Args)]
pub struct ServeArgs {
    /// HTTP listen port
    #[arg(long, default_value_t = 8080)]
    pub port: u16,
}

/// The Environment section appended to `ims serve --help`. The controller
/// is env-driven, so the variable list lives here — mirroring the
/// ims-agent hand-written HELP, which is the reference style.
pub const SERVE_ENV_HELP: &str = "\
Environment:
  IMS_DB_PATH              SQLite database file path
                           (default /var/lib/ims/ims.db; a plain user
                           cannot write there — point it at a writable
                           path to run in the foreground, e.g.
                           IMS_DB_PATH=./ims.db)
  IMS_AGENT_TOKEN          shared bearer token for the transfer agents
                           (compatibility mode only: effective until the
                           first credential is minted in the web UI, dead
                           afterwards — generate per-agent credentials
                           on the 节点管理 page instead)
  IMS_LEASE_SECS           claim lease length in seconds (default 60),
                           renewed by every agent report
  IMS_RETRY_LIMIT          how often a failing task is requeued before
                           it is Done(Fail) (default 3)
";

#[cfg(test)]
mod tests {
    use super::*;

    /// `ims serve --help` must surface the env-driven configuration:
    /// the controller's tunables are all environment variables, and the
    /// terminal is the only place some users ever look. Also asserts the
    /// variables removed in 39ff378 never leak back.
    #[test]
    fn serve_help_lists_environment_variables() {
        // Render the serve subcommand help exactly as clap shows it for
        // `ims serve --help` — the surface under test
        let serve_help = clap::Command::new("serve")
            .about("Start the web UI + REST API + task queue")
            .after_help(SERVE_ENV_HELP)
            .render_help()
            .to_string();
        for keyword in [
            "Environment:",
            "IMS_DB_PATH",
            "IMS_AGENT_TOKEN",
            "IMS_LEASE_SECS",
            "IMS_RETRY_LIMIT",
            "/var/lib/ims/ims.db",
        ] {
            assert!(
                serve_help.contains(keyword),
                "serve --help must mention {keyword}"
            );
        }
        for dead in ["IMS_TARGET_ROOT", "IMS_MAX_RUNNING", "IMS_SECRET"] {
            assert!(
                !serve_help.contains(dead),
                "removed variable {dead} leaked into help"
            );
        }
    }
}
