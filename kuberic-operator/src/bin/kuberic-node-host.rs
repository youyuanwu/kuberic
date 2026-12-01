use std::{path::PathBuf, process::ExitCode};

use clap::Parser;
use kuberic_node::{Config, Result};

#[derive(Parser)]
#[command(version, about = "Run one original Kuberic volatile 3/2 Node")]
struct Arguments {
    #[arg(long)]
    config: PathBuf,
}

async fn stop() -> Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).map_err(|error| error.to_string())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result.map_err(|error| error.to_string()),
        result = term.recv() => result.ok_or_else(|| "SIGTERM stream closed".into()),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let result = match Config::read(&Arguments::parse().config) {
        Ok(config) => kuberic_node::run(config, stop()).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(outcome) if outcome.clean => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{}", serde_json::json!({"event": "error", "error": error}));
            ExitCode::FAILURE
        }
    }
}
