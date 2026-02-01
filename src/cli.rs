use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "ims", version, about = "iModelShip — internal-network LLM model dispatch and transfer platform")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start the web UI + REST API + task queue
    Serve(ServeArgs),
}

#[derive(Debug, clap::Args)]
pub struct ServeArgs {
    /// HTTP listen port
    #[arg(long, default_value_t = 8080)]
    pub port: u16,
}
