use std::{path::PathBuf, process::ExitCode};

use clap::Parser;
use kuberic_node::{Config, Result};

#[derive(Parser)]
#[command(version, about = "Run one original Kuberic volatile 3/2 Node")]
struct Arguments {
    #[arg(long)]
    config: PathBuf,
    /// Receive FM peer assignments on the trusted standalone owner's private pipe.
    #[arg(long)]
    pair_events_stdin: bool,
}

async fn stop() -> Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).map_err(|error| error.to_string())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result.map_err(|error| error.to_string()),
        result = term.recv() => result.ok_or_else(|| "SIGTERM stream closed".into()),
    }
}

async fn run(config: Config, pair_events: bool) -> Result<kuberic_node::Outcome> {
    if pair_events {
        return kuberic_node::run_with_pair_events(config, stop()).await;
    }
    if let Some(binding) = &config.authority {
        for (variable, expected) in [
            ("POD_UID", binding.pod_uid.as_str()),
            (
                "KUBERIC_SET_UID",
                binding.cohort.allocation.resource_uid.as_str(),
            ),
        ] {
            if std::env::var(variable).as_deref() != Ok(expected) {
                return Err(format!(
                    "{variable} does not match the original Node authority binding"
                ));
            }
        }
        kuberic_api::tls::ring_provider()
            .install_default()
            .map_err(|_| "Node API TLS provider was already installed".to_owned())?;
        let api = kube::Config::incluster().map_err(|error| error.to_string())?;
        if api.default_namespace != binding.cohort.allocation.namespace {
            return Err("Node API credentials belong to another namespace".into());
        }
        let client = kube::Client::try_from(api).map_err(|error| error.to_string())?;
        kuberic_node::observer::run_host(config, client, stop()).await
    } else {
        kuberic_node::run(config, stop(), None).await
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = Arguments::parse();
    let result = match Config::read(&args.config) {
        Ok(config) => run(config, args.pair_events_stdin).await,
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
