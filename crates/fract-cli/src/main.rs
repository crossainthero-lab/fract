//! `fract`: the command line for hosting and renting compute.

mod hostcmd;
mod market;
mod ui;
mod wallet;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "fract", version, about = "Peer-to-peer compute, priced by the owner", max_term_width = 100)]
struct Cli {
    /// State directory (identity, configuration, wallets, jobs).
    #[arg(long, global = true, env = "FRACT_HOME")]
    home: Option<PathBuf>,
    /// Machine-readable output on stdout.
    #[arg(long, global = true)]
    json: bool,
    /// Command and arguments, after `--`
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create your identity and configuration.
    Init {
        /// Name shown to others when hosting.
        #[arg(long)]
        name: Option<String>,
        /// A node to join the network through (repeatable).
        #[arg(long)]
        bootstrap: Vec<String>,
    },
    /// Inspect the peer-to-peer network.
    Network {
        /// Command and arguments, after `--`
        #[command(subcommand)]
        command: NetworkCmd,
    },
    /// Run a standalone node that helps others: DHT, bootstrap and relay.
    Node {
        /// Command and arguments, after `--`
        #[command(subcommand)]
        command: NodeCmd,
    },
    /// Rent out this machine.
    Host {
        /// Command and arguments, after `--`
        #[command(subcommand)]
        command: hostcmd::HostCmd,
    },
    /// Find hosts.
    Search(market::SearchArgs),
    /// Rent compute and run a workload.
    Run {
        /// Command and arguments, after `--`
        #[command(subcommand)]
        command: market::RunCmd,
    },
    /// Jobs you have submitted.
    Jobs,
    /// Show a job's log.
    Logs {
        /// Job id (a unique prefix is enough)
        job: String,
        /// Keep printing until the job ends
        #[arg(short, long)]
        follow: bool,
    },
    /// Stop a job.
    Cancel {
        /// Job id (a unique prefix is enough)
        job: String,
    },
    /// Fetch and verify a finished job's results, paying anything still owed.
    Download {
        /// Job id (a unique prefix is enough)
        job: String,
        /// Where results are written
        #[arg(long, default_value = "fract-results")]
        out: PathBuf,
    },
    /// Reconnect to a running job: keep paying, follow it and collect results.
    Attach {
        /// Job id (a unique prefix is enough)
        job: String,
        /// Where results are written
        #[arg(long, default_value = "fract-results")]
        out: PathBuf,
    },
    /// Reclaim the deposit of an expired, unsettled channel.
    Refund {
        /// Job id (a unique prefix is enough)
        job: String,
    },
    /// Rate a host for a finished job (`good` or `bad`).
    Rate {
        /// Job id (a unique prefix is enough)
        job: String,
        #[arg(value_parser = ["good", "bad"])]
        rating: String,
    },
    /// Connect wallets and see balances.
    Wallet {
        /// Command and arguments, after `--`
        #[command(subcommand)]
        command: wallet::WalletCmd,
    },
    /// Tools for development networks. No real money.
    Dev {
        /// Command and arguments, after `--`
        #[command(subcommand)]
        command: wallet::DevCmd,
    },
}

#[derive(Subcommand)]
enum NetworkCmd {
    /// Whether this machine can reach the network.
    Status,
    /// Peers currently connected.
    Peers,
}

#[derive(Subcommand)]
enum NodeCmd {
    /// Run until interrupted.
    Run {
        /// Multiaddresses to listen on.
        #[arg(long, default_values_t = ["/ip4/0.0.0.0/tcp/4600".to_string(), "/ip4/0.0.0.0/udp/4600/quic-v1".to_string()])]
        listen: Vec<String>,
        /// Other nodes to join.
        #[arg(long)]
        bootstrap: Vec<String>,
        /// Relay traffic for peers behind NAT.
        #[arg(long)]
        relay: bool,
        /// Public addresses of this node.
        #[arg(long)]
        external: Vec<String>,
    },
}

/// Paths under the state directory.
#[derive(Clone)]
pub struct Ctx {
    pub home: PathBuf,
    pub json: bool,
}

impl Ctx {
    pub fn host_config(&self) -> PathBuf {
        self.home.join("host.toml")
    }
    pub fn client_config(&self) -> PathBuf {
        self.home.join("client.toml")
    }
    pub fn host_dir(&self) -> PathBuf {
        self.home.join("host")
    }
    pub fn client_dir(&self) -> PathBuf {
        self.home.join("client")
    }
    pub fn key(&self, role: &str) -> Result<fract_core::Keypair> {
        fract_core::identity::load_or_create(&self.home.join(role).join("identity.key"))
    }
}

async fn run(cli: Cli) -> Result<()> {
    let ctx = Ctx { home: cli.home.unwrap_or_else(fract_core::fract_home), json: cli.json };
    match cli.command {
        Command::Init { name, bootstrap } => hostcmd::init(&ctx, name, bootstrap).await,
        Command::Network { command: NetworkCmd::Status } => market::network_status(&ctx, false).await,
        Command::Network { command: NetworkCmd::Peers } => market::network_status(&ctx, true).await,
        Command::Node { command: NodeCmd::Run { listen, bootstrap, relay, external } } => {
            hostcmd::node_run(&ctx, listen, bootstrap, relay, external).await
        }
        Command::Host { command } => hostcmd::run(&ctx, command).await,
        Command::Search(args) => market::search(&ctx, args).await,
        Command::Run { command } => market::run(&ctx, command).await,
        Command::Jobs => market::jobs(&ctx).await,
        Command::Logs { job, follow } => market::logs(&ctx, &job, follow).await,
        Command::Cancel { job } => market::cancel(&ctx, &job).await,
        Command::Download { job, out } | Command::Attach { job, out } => market::attach(&ctx, &job, &out).await,
        Command::Refund { job } => market::refund(&ctx, &job).await,
        Command::Rate { job, rating } => market::rate(&ctx, &job, rating == "good").await,
        Command::Wallet { command } => wallet::run(&ctx, command).await,
        Command::Dev { command } => wallet::dev(&ctx, command).await,
    }
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("FRACT_LOG").unwrap_or_else(|_| "warn".into()))
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
    let json = cli.json;
    match run(cli).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            if json && !e.is::<ui::Reported>() {
                println!("{}", serde_json::json!({"error": format!("{e:#}")}));
            } else {
                eprintln!("error: {e:#}");
            }
            std::process::ExitCode::FAILURE
        }
    }
}
