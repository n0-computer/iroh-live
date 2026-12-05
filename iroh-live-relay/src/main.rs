//! The media relay binary: [`iroh_live_relay::run`] behind a command line.

use clap::{CommandFactory, FromArgMatches, Parser};

/// The media relay's command line.
#[derive(Parser)]
#[command(about = "iroh-live relay: bridges iroh P2P and WebTransport/browser clients")]
struct Cli {
    /// Reads settings from this TOML file, below the flags on the command line.
    ///
    /// The auth settings go in an `[auth]` table, and an unknown key is an
    /// error. A flag on the command line replaces the file's value, a list
    /// included. A relative path in the file resolves against the working
    /// directory, not the file's.
    #[arg(long = "config", value_name = "PATH")]
    config: Option<std::path::PathBuf>,

    #[command(flatten)]
    relay: iroh_live_relay::Config,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // The relay's startup and session lines are at info, which `RUST_LOG`
    // left unset would hide.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|err| err.exit());
    let config = cli.relay.merge_file(cli.config.as_deref(), &matches)?;
    Ok(iroh_live_relay::run(config).await?)
}
