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
        #[arg(long, requires = "disposable_pairs")]
        healthy_fm_restart: bool,
        #[arg(long, requires = "healthy_fm_restart", value_parser = ["primary", "secondary"])]
        after_repair: Option<String>,
        #[arg(
            long,
            requires = "disposable_pairs",
            conflicts_with = "healthy_fm_restart"
        )]
        after_secondary_removal: bool,
        #[arg(long, requires = "after_secondary_removal")]
        pending_removal: bool,
        #[arg(long, requires = "pending_removal")]
        late_removal: bool,
        #[arg(long, requires = "disposable_pairs", conflicts_with_all = ["healthy_fm_restart", "after_secondary_removal"])]
        after_primary_removal: bool,
        #[arg(long, requires = "after_primary_removal")]
        pending_promotion: bool,
        #[arg(long, requires = "pending_promotion")]
        active_promotion: bool,
        #[arg(
            long,
            requires = "pending_promotion",
            conflicts_with = "active_promotion"
        )]
        late_promotion: bool,
        #[arg(long, value_enum, requires = "pending_promotion", conflicts_with_all = ["active_promotion", "late_promotion"])]
        catchup: Option<CatchupCut>,
        #[arg(long, value_enum, requires = "pending_promotion", conflicts_with_all = ["active_promotion", "late_promotion", "catchup"])]
        peer_reply: Option<PeerCut>,
        #[arg(long, requires = "disposable_pairs", conflicts_with_all = ["healthy_fm_restart", "after_secondary_removal", "after_primary_removal"])]
        admission_restart: bool,
        #[arg(long, requires = "admission_restart", conflicts_with = "activation_restart", value_parser = ["original", "promoted"])]
        late_admission: Option<String>,
        #[arg(long, requires = "admission_restart")]
        activation_restart: bool,
        #[arg(long, requires = "activation_restart")]
        after_promotion: bool,
        #[arg(long, requires = "disposable_pairs", conflicts_with_all = ["healthy_fm_restart", "after_secondary_removal", "after_primary_removal", "admission_restart"])]
        build_restart: bool,
        #[arg(long, requires = "build_restart")]
        active_copy: bool,
        #[arg(long, requires = "build_restart", conflicts_with = "active_copy")]
        lost_build_reply: bool,
        #[arg(long, value_enum, requires = "disposable_pairs", conflicts_with_all = ["healthy_fm_restart", "after_secondary_removal", "after_primary_removal", "admission_restart", "build_restart"])]
        lost_configuration_reply: Option<ConfigurationCut>,
        #[arg(long, conflicts_with_all = ["early_delete", "staggered_shutdown", "primary_app_failover", "secondary_app_repair", "hold_copy", "switchover", "node_authority"])]
        disposable_pairs: bool,
        #[arg(long, requires = "disposable_pairs", conflicts_with_all = ["healthy_fm_restart", "after_secondary_removal", "after_primary_removal", "admission_restart", "build_restart", "lost_configuration_reply"])]
        replacement_loss: bool,
        #[arg(
            long,
            value_enum,
            requires = "disposable_pairs",
            conflicts_with = "replacement_loss"
        )]
        retry_idle: Option<kuberic_kind_tests::IdleCut>,
        #[arg(long, requires = "retry_idle")]
        promoted_idle: bool,
        #[arg(long, conflicts_with_all = ["staggered_shutdown", "primary_app_failover", "secondary_app_repair"])]
        early_delete: bool,
        #[arg(long, conflicts_with_all = ["primary_app_failover", "secondary_app_repair"])]
        staggered_shutdown: bool,
        #[arg(long, conflicts_with = "secondary_app_repair")]
        primary_app_failover: bool,
        #[arg(long)]
        secondary_app_repair: bool,
        #[arg(long, requires = "secondary_app_repair")]
        hold_copy: bool,
        #[arg(long, conflicts_with_all = ["early_delete", "staggered_shutdown", "primary_app_failover", "secondary_app_repair", "hold_copy"])]
        switchover: bool,
        #[arg(long, conflicts_with_all = ["early_delete", "staggered_shutdown", "primary_app_failover", "secondary_app_repair", "hold_copy", "switchover"])]
        node_authority: bool,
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
        #[arg(long, value_enum, conflicts_with_all = ["activation", "promotion", "current_configuration", "admission", "removal", "build_replay", "configuration_replay", "catchup"])]
        peer_reply: Option<PeerCut>,
        #[arg(long, value_enum, conflicts_with_all = ["activation", "promotion", "current_configuration", "admission", "removal", "build_replay", "configuration_replay"])]
        catchup: Option<CatchupCut>,
        #[arg(long, value_enum, conflicts_with_all = ["activation", "promotion", "current_configuration", "admission", "removal", "build_replay"])]
        configuration_replay: Option<ConfigurationCut>,
        #[arg(long, conflicts_with_all = ["activation", "promotion", "current_configuration", "admission", "removal"])]
        build_replay: bool,
        #[arg(long, requires_all = ["build_replay", "release"])]
        during_copy: bool,
        #[arg(long, conflicts_with_all = ["activation", "promotion", "current_configuration", "admission"])]
        removal: bool,
        #[arg(long, conflicts_with_all = ["activation", "promotion", "current_configuration"])]
        admission: bool,
        #[arg(long, conflicts_with_all = ["activation", "promotion"])]
        current_configuration: bool,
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
        Operation::Run {
            healthy_fm_restart,
            after_repair,
            after_secondary_removal,
            pending_removal,
            late_removal,
            after_primary_removal,
            pending_promotion,
            active_promotion,
            late_promotion,
            catchup,
            peer_reply,
            admission_restart,
            late_admission,
            activation_restart,
            after_promotion,
            build_restart,
            active_copy,
            lost_build_reply,
            lost_configuration_reply,
            disposable_pairs,
            replacement_loss,
            retry_idle,
            promoted_idle,
            early_delete,
            staggered_shutdown,
            primary_app_failover,
            secondary_app_repair,
            hold_copy,
            switchover,
            node_authority,
        } => {
            let scenario = if let Some(cut) = lost_configuration_reply {
                Scenario::LostConfigurationReply(cut)
            } else if after_promotion {
                Scenario::PromotedActivationFmRestart
            } else if activation_restart {
                Scenario::ActivationFmRestart
            } else if active_copy {
                Scenario::ActiveCopyFmRestart
            } else if lost_build_reply {
                Scenario::LostBuildReplyFmRestart
            } else if build_restart {
                Scenario::BuildFmRestart
            } else if late_admission.as_deref() == Some("promoted") {
                Scenario::PromotedLateAdmissionFmRestart
            } else if late_admission.is_some() {
                Scenario::LateAdmissionFmRestart
            } else if admission_restart {
                Scenario::AdmissionFmRestart
            } else if let Some(cut) = peer_reply {
                Scenario::PeerPromotionFmRestart(cut)
            } else if let Some(cut) = catchup {
                Scenario::CatchupFmRestart(cut)
            } else if late_promotion {
                Scenario::LatePromotionFmRestart
            } else if active_promotion {
                Scenario::ActivePromotionFmRestart
            } else if pending_promotion {
                Scenario::PendingPromotionFmRestart
            } else if after_primary_removal {
                Scenario::RemovedPrimaryFmRestart
            } else if late_removal {
                Scenario::LateRemovalFmRestart
            } else if pending_removal {
                Scenario::PendingRemovalFmRestart
            } else if after_secondary_removal {
                Scenario::RemovedSecondaryFmRestart
            } else if after_repair.as_deref() == Some("secondary") {
                Scenario::SecondaryRepairedFmRestart
            } else if after_repair.is_some() {
                Scenario::RepairedFmRestart
            } else if healthy_fm_restart {
                Scenario::HealthyFmRestart
            } else if let Some(cut) = retry_idle {
                Scenario::RetryIdle {
                    cut,
                    promoted: promoted_idle,
                }
            } else if replacement_loss {
                Scenario::ReplacementLoss
            } else if disposable_pairs {
                Scenario::DisposablePairs
            } else if node_authority {
                Scenario::NodeAuthority
            } else if switchover {
                Scenario::Switchover
            } else if early_delete {
                Scenario::DeleteDuringBootstrap
            } else if staggered_shutdown {
                Scenario::StaggeredShutdown
            } else if primary_app_failover {
                Scenario::PrimaryAppFailover
            } else if hold_copy {
                Scenario::CopyHeldSecondaryRepair
            } else if secondary_app_repair {
                Scenario::SecondaryAppRepair
            } else {
                Scenario::Bootstrap
            };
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
            peer_reply,
            catchup,
            configuration_replay,
            build_replay,
            during_copy,
            removal,
            admission,
            activation,
            promotion,
            current_configuration,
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
                    if let Some(cut) = peer_reply {
                        driver::Barrier::PeerReply(cut)
                    } else if let Some(cut) = catchup {
                        driver::Barrier::Catchup(cut)
                    } else if let Some(cut) = configuration_replay {
                        driver::Barrier::ConfigurationReplay(cut)
                    } else if during_copy {
                        driver::Barrier::NegotiatingCopy
                    } else if build_replay {
                        driver::Barrier::BuildReplay
                    } else if removal {
                        driver::Barrier::Removal
                    } else if admission {
                        driver::Barrier::Admission
                    } else if current_configuration {
                        driver::Barrier::CurrentConfiguration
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
