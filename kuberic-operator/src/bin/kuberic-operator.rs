use std::{net::Ipv4Addr, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use kube::CustomResourceExt;
use kuberic_operator::{Config, Operator};
use tokio::signal::unix::{signal, SignalKind};

#[derive(Parser)]
struct Arguments {
    #[command(subcommand)]
    command: Operation,
}

#[derive(Subcommand)]
enum Operation {
    Run {
        #[arg(long)]
        experimental_disposable_pairs: bool,
        #[arg(long, requires = "experimental_disposable_pairs")]
        experimental_healthy_fm_restart: bool,
        #[arg(long, requires = "experimental_healthy_fm_restart")]
        experimental_removed_secondary_restart: bool,
        #[arg(long, requires = "experimental_healthy_fm_restart")]
        experimental_removed_primary_restart: bool,
        #[arg(long, requires = "experimental_healthy_fm_restart")]
        experimental_pending_removal_restart: bool,
        #[arg(long, requires = "experimental_healthy_fm_restart")]
        experimental_pending_promotion_restart: bool,
        #[arg(long, requires = "experimental_healthy_fm_restart")]
        experimental_admission_restart: bool,
        #[arg(long, requires = "experimental_admission_restart")]
        experimental_activation_restart: bool,
        #[arg(long, requires = "experimental_admission_restart")]
        experimental_promoted_activation_restart: bool,
        #[arg(long, requires = "experimental_healthy_fm_restart")]
        experimental_build_restart: bool,
        #[arg(long, env = "POD_NAMESPACE")]
        namespace: String,
        #[arg(long, env = "POD_IP")]
        advertise_ip: Ipv4Addr,
        #[arg(long, default_value_t = 19001)]
        node_port: u16,
        #[arg(long, default_value_t = 180_000)]
        teardown_timeout_ms: u64,
        #[arg(long, default_value_t = 250)]
        requeue_ms: u64,
    },
    Crd,
    Manifests {
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        image: String,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    match Arguments::parse().command {
        Operation::Crd => println!(
            "{}",
            serde_json::to_string_pretty(&kuberic_operator::KubericSet::crd())?
        ),
        Operation::Manifests { namespace, image } => println!(
            "{}",
            serde_json::to_string_pretty(&kuberic_operator::deploy::installation(
                &namespace, &image
            )?)?
        ),
        Operation::Run {
            experimental_disposable_pairs,
            experimental_healthy_fm_restart,
            experimental_removed_secondary_restart,
            experimental_removed_primary_restart,
            experimental_pending_removal_restart,
            experimental_pending_promotion_restart,
            experimental_admission_restart,
            experimental_activation_restart,
            experimental_promoted_activation_restart,
            experimental_build_restart,
            namespace,
            advertise_ip,
            node_port,
            teardown_timeout_ms,
            requeue_ms,
        } => {
            kuberic_api::tls::ring_provider()
                .install_default()
                .map_err(|_| anyhow::anyhow!("operator TLS provider was already installed"))?;
            let mut term =
                signal(SignalKind::terminate()).context("installing operator SIGTERM handler")?;
            let mut interrupt =
                signal(SignalKind::interrupt()).context("installing operator SIGINT handler")?;
            let operator = Operator::new(
                kube::Client::try_default().await?,
                Config {
                    namespace,
                    advertise_ip,
                    node_port,
                    teardown_timeout_ms,
                    requeue: Duration::from_millis(requeue_ms),
                },
            )?;
            let operator = if experimental_disposable_pairs {
                operator.with_disposable_pairs()
            } else {
                operator
            };
            let operator = if experimental_healthy_fm_restart {
                operator.with_healthy_restart()
            } else {
                operator
            };
            let operator = if experimental_removed_secondary_restart {
                operator.with_removed_secondary_restart()
            } else {
                operator
            };
            let operator = if experimental_removed_primary_restart {
                operator.with_removed_primary_restart()
            } else {
                operator
            };
            let operator = if experimental_pending_removal_restart {
                operator.with_pending_removal_restart()
            } else {
                operator
            };
            let operator = if experimental_pending_promotion_restart {
                operator.with_pending_promotion_restart()
            } else {
                operator
            };
            let operator = if experimental_build_restart {
                operator.with_build_restart()
            } else {
                operator
            };
            let operator = if experimental_activation_restart {
                operator.with_activation_restart()
            } else if experimental_admission_restart {
                operator.with_admission_restart()
            } else {
                operator
            };
            let operator = Arc::new(if experimental_promoted_activation_restart {
                operator.with_promoted_activation_restart()
            } else {
                operator
            });
            operator
                .run(async move {
                    tokio::select! {
                        _ = term.recv() => {}
                        _ = interrupt.recv() => {}
                    }
                })
                .await?;
        }
    }
    Ok(())
}
