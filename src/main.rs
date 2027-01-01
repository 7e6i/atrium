mod hub;
mod images;
mod node;
mod rates;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "atrium", version, about = "Atrium mesh hub and node agent")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the mesh hub (control plane + web portal)
    Hub {
        /// Address to bind
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Port to listen on
        #[arg(long, default_value_t = 8787)]
        port: u16,
        /// Path to the SQLite database
        #[arg(long, default_value = "atrium.db")]
        db: String,
    },
    /// Run the node agent (API-only Incus service)
    Node {
        /// Path to node.json config (created if missing)
        #[arg(long, default_value = "node.json")]
        config: String,
        /// Override listen address, e.g. 127.0.0.1:8790
        #[arg(long)]
        listen: Option<String>,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match cli.command {
        Commands::Hub { host, port, db } => {
            if let Err(err) = hub::run(host, port, db).await {
                eprintln!("atrium hub error: {err}");
                std::process::exit(1);
            }
        }
        Commands::Node { config, listen } => {
            if let Err(err) = node::run(config, listen).await {
                eprintln!("atrium node error: {err}");
                std::process::exit(1);
            }
        }
    }
}
