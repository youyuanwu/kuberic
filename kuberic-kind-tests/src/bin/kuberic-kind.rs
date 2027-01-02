use anyhow::Result;
use clap::{Parser, Subcommand};
use kube::CustomResourceExt;
use kuberic_kind_tests::{driver, host::Cluster, CatchupCut, ConfigurationCut, PeerCut, Scenario};

#[derive(Parser)]
struct Arguments {
    #[command(subcommand)]
    command: Operation,
}

#[derive(Subcommand)]
enum Operation {
    Create,
    Verify,
    Delete,
    BuildImage,
    Images,
    Install,
    Diagnostics,
    Crd,
    Run {
        #[arg(long)]
        scenario: Option<String>,
    },
    CrashPrimaryApp {
        #[arg(long)]
        host: bool,
        #[arg(long)]
        cohort: String,
        #[arg(long)]
        node_index: usize,
    },
    CrashSecondaryApp {
        #[arg(long)]
        cohort: String,
        #[arg(long)]
        node_index: usize,
    },
    CrashIdleHost {
        #[arg(long)]
        cohort: String,
        #[arg(long)]
        node_index: usize,
    },
    InspectNode {
        #[arg(long)]
        cohort: String,
        #[arg(long)]
        node_index: usize,
    },
    ProbeNodeAuthority {
        #[arg(long)]
        cohort: String,
        #[arg(long)]
        node_index: usize,
    },
    CopyBarrier {
        #[arg(long, requires = "hold", conflicts_with_all = ["idle_removal", "activation", "promotion", "build_replay", "configuration_replay", "catchup", "peer_reply"])]
        unsent_add: bool,
        #[arg(long, conflicts_with_all = ["activation", "promotion", "build_replay", "configuration_replay", "catchup", "peer_reply"])]
        idle_removal: bool,
        #[arg(long, requires_all = ["idle_removal", "release"])]
        fail_removal: bool,
        #[arg(long, value_enum, conflicts_with_all = ["activation", "promotion", "build_replay", "configuration_replay", "catchup"])]
        peer_reply: Option<PeerCut>,
        #[arg(long, value_enum, conflicts_with_all = ["activation", "promotion", "build_replay", "configuration_replay"])]
        catchup: Option<CatchupCut>,
        #[arg(long, value_enum, conflicts_with_all = ["activation", "promotion", "build_replay"])]
        configuration_replay: Option<ConfigurationCut>,
        #[arg(long, conflicts_with_all = ["activation", "promotion"])]
        build_replay: bool,
        #[arg(long, requires_all = ["build_replay", "release"])]
        during_copy: bool,
        #[arg(long, conflicts_with = "activation")]
        promotion: bool,
        #[arg(long)]
        activation: bool,
        #[arg(long)]
        cohort: String,
        #[arg(long)]
        node_index: usize,
        #[arg(long, conflicts_with = "release")]
        hold: bool,
        #[arg(long)]
        release: bool,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    match Arguments::parse().command {
        Operation::Create => Cluster::requested()?.create()?,
        Operation::Verify => Cluster::from_env()?.verify()?,
        Operation::Delete => Cluster::from_env()?.delete()?,
        Operation::BuildImage => println!("{}", kuberic_kind_tests::host::build_image()?),
        Operation::Images => {
            println!(
                "{}",
                kuberic_kind_tests::host::prepare_image(&Cluster::from_env()?)?
            );
        }
        Operation::Install => Cluster::from_env()?.install()?,
        Operation::Diagnostics => Cluster::from_env()?.diagnostics()?,
        Operation::Crd => println!(
            "{}",
            serde_json::to_string_pretty(&kuberic_operator::KubericSet::crd())?
        ),
        Operation::Run { scenario } => {
            let scenario = scenario
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?
                .unwrap_or(Scenario::Bootstrap);
            driver::run(scenario).await?;
        }
        Operation::CrashPrimaryApp {
            cohort,
            node_index,
            host,
        } => {
            driver::crash_primary_app(&serde_json::from_str(&cohort)?, node_index, host)?;
        }
        Operation::CrashSecondaryApp { cohort, node_index } => {
            driver::crash_secondary_app(&serde_json::from_str(&cohort)?, node_index)?;
        }
        Operation::CrashIdleHost { cohort, node_index } => {
            driver::crash_idle_host(&serde_json::from_str(&cohort)?, node_index)?;
        }
        Operation::InspectNode { cohort, node_index } => {
            println!(
                "{}",
                driver::inspect_node(&serde_json::from_str(&cohort)?, node_index)?
            );
        }
        Operation::ProbeNodeAuthority { cohort, node_index } => {
            println!(
                "{}",
                driver::probe_node_authority(&serde_json::from_str(&cohort)?, node_index).await?
            );
        }
        Operation::CopyBarrier {
            unsent_add,
            idle_removal,
            fail_removal,
            peer_reply,
            catchup,
            configuration_replay,
            build_replay,
            during_copy,
            activation,
            promotion,
            cohort,
            node_index,
            hold,
            release,
        } => {
            println!(
                "{}",
                driver::copy_barrier(
                    &serde_json::from_str(&cohort)?,
                    node_index,
                    hold,
                    release,
                    if unsent_add {
                        driver::Barrier::UnsentAdd
                    } else if fail_removal {
                        driver::Barrier::FailIdleRemoval
                    } else if idle_removal {
                        driver::Barrier::IdleRemoval
                    } else if let Some(cut) = peer_reply {
                        driver::Barrier::PeerReply(cut)
                    } else if let Some(cut) = catchup {
                        driver::Barrier::Catchup(cut)
                    } else if let Some(cut) = configuration_replay {
                        driver::Barrier::ConfigurationReplay(cut)
                    } else if during_copy {
                        driver::Barrier::NegotiatingCopy
                    } else if build_replay {
                        driver::Barrier::BuildReplay
                    } else if promotion {
                        driver::Barrier::Promotion
                    } else if activation {
                        driver::Barrier::Activation
                    } else {
                        driver::Barrier::Copy
                    }
                )?
            );
        }
    }
    Ok(())
}
