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

async fn run(config: Config) -> Result<kuberic_node::Outcome> {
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
        // Keep the explicitly configured ring backend, which lacks post-quantum support.
        #[allow(deprecated)]
        rustls::crypto::ring::default_provider()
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
    let result = match Config::read(&Arguments::parse().config) {
        Ok(config) => run(config).await,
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
