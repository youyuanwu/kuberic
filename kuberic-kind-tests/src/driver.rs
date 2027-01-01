use std::{sync::Arc, time::Duration};

use anyhow::{bail, ensure, Context, Result};
use k8s_openapi::api::core::v1::{ConfigMap, Pod, Service};
use kube::{
    api::{DeleteParams, ListParams, Patch, PatchParams, PostParams, Preconditions, WatchParams},
    Api, Client, ResourceExt,
};
use kuberic_operator::{
    processes::PodProcesses, resources, CleanupState, ControllerPhase, FmApi, FmAuthority,
    FrozenCohort, KubericSet, ProcessFm, Reconciler, Settings, StaleObservation, TeardownStage,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::Instant,
};

use crate::{CatchupCut, ConfigurationCut, PeerCut, Scenario};

const BUDGET: Duration = Duration::from_secs(180);
pub const COPY_CONTROL_ROOT: &str = "/run/fube/qualification";

pub fn inspect_node(cohort: &FrozenCohort, node_index: usize) -> Result<serde_json::Value> {
    cohort.fm_config()?;
    ensure!(
        node_index < cohort.bindings.len(),
        "invalid original node index"
    );
    let config = resources::runner_config(cohort, node_index)?;
    ensure!(
        std::env::var("POD_UID")? == cohort.bindings[node_index].pod_uid
            && std::env::var("KUBERIC_SET_UID")? == cohort.allocation.resource_uid,
        "inspection does not own this original Pod"
    );
    let projected: serde_json::Value =
        serde_json::from_slice(&std::fs::read("/etc/fube/node.json")?)?;
    ensure!(
        resources::launch_matches(&serde_json::from_value(projected)?, cohort, node_index)?,
        "fault injection configuration differs from the accepted original cohort"
    );
    let status: serde_json::Value =
        serde_json::from_slice(&std::fs::read(config.run_directory.join("status.json"))?)?;
    ensure!(
        status["deployment"] == config.deployment
            && status["node"] == serde_json::to_value(&config.node.identity)?
            && status["stage"] == "running",
        "original node is not running: {status}"
    );
    Ok(status)
}

pub async fn probe_node_authority(
    cohort: &FrozenCohort,
    node_index: usize,
) -> Result<serde_json::Value> {
    let status = inspect_node(cohort, node_index)?;
    kuberic_api::tls::ring_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("Node probe TLS provider was already installed"))?;
    let client = Client::try_from(kube::Config::incluster()?)?;
    let sets = Api::<KubericSet>::namespaced(client.clone(), &cohort.allocation.namespace);
    let name = &cohort.allocation.resource_name;
    ensure!(
        sets.get(name).await?.uid().as_deref() == Some(&cohort.allocation.resource_uid),
        "Node credentials read another original parent"
    );
    let selector = format!("metadata.name={name}");
    let listed = sets.list(&ListParams::default().fields(&selector)).await?;
    ensure!(
        listed.items.len() == 1
            && listed.items[0].uid().as_deref() == Some(&cohort.allocation.resource_uid),
        "Node credentials could not list their exact parent"
    );
    let watch = sets
        .watch(&WatchParams::default().fields(&selector).timeout(1), "0")
        .await?;
    drop(watch);
    ensure!(
        matches!(sets.get("not-the-original-parent").await,
        Err(kube::Error::Api(error)) if error.code == 403),
        "Node credentials can read another parent"
    );
    let status_write = sets
        .patch_status(
            name,
            &PatchParams {
                dry_run: true,
                ..PatchParams::default()
            },
            &Patch::Merge(serde_json::json!({"status": {"reason": "dry-run permission probe"}})),
        )
        .await;
    ensure!(
        matches!(status_write, Err(kube::Error::Api(error)) if error.code == 403),
        "Node credentials can write parent status"
    );
    let child_read = Api::<Pod>::namespaced(client.clone(), &cohort.allocation.namespace)
        .get(&cohort.allocation.nodes[node_index].pod_name)
        .await;
    ensure!(
        matches!(child_read, Err(kube::Error::Api(error)) if error.code == 403),
        "Node credentials can read workload children"
    );
    let lease_read = Api::<k8s_openapi::api::coordination::v1::Lease>::namespaced(
        client,
        &cohort.allocation.namespace,
    )
    .get("node-access-probe")
    .await;
    ensure!(
        matches!(lease_read, Err(kube::Error::Api(error)) if error.code == 403),
        "Node credentials can access Leases"
    );
    Ok(serde_json::json!({
        "event": "node_authority_proven", "set_uid": cohort.allocation.resource_uid,
        "pod_uid": cohort.bindings[node_index].pod_uid,
        "node_id": status["node"]["id"], "read_only": true, "scoped_list_watch": true,
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Barrier {
    Copy,
    BuildReplay,
    NegotiatingCopy,
    ConfigurationReplay(ConfigurationCut),
    Activation,
    Promotion,
    Catchup(CatchupCut),
    PeerReply(PeerCut),
    CurrentConfiguration,
    Admission,
    Removal,
}

impl Barrier {
    pub(crate) fn promotion_slot(self) -> usize {
        if matches!(self, Self::PeerReply(_)) {
            2
        } else {
            0
        }
    }
}

pub fn copy_barrier(
    cohort: &FrozenCohort,
    node_index: usize,
    hold: bool,
    release: bool,
    barrier: Barrier,
) -> Result<serde_json::Value> {
    ensure!(!(hold && release), "conflicting copy barrier actions");
    let mut status = inspect_node(cohort, node_index)?;
    if barrier == Barrier::NegotiatingCopy {
        ensure!(
            release && cohort.allocation.spec.logical_fm,
            "expected logical copy release"
        );
        // Poll the local snapshot, not kubectl. The original stream has only
        // eight seconds including operator restart and Service convergence.
        let until = Instant::now() + Duration::from_secs(6);
        loop {
            ensure!(
                status["fm_instance"] == 1
                    && status["generations"]["send"] == 1
                    && status["generations"]["receive"] == 1
                    && status["replica_role"] == 4
                    && Instant::now() < until,
                "missed generation-one negotiation during copy: {status}"
            );
            if status["logical_route"] == "Negotiating" {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            status = inspect_node(cohort, node_index)?;
        }
    }
    let config = resources::runner_config(cohort, node_index)?;
    if let Barrier::PeerReply(cut) = barrier {
        let fm = cohort.fm_config()?;
        let gate = config
            .run_directory
            .join(format!("kind-{}.block", cut.reply()));
        let reply = &status["held_peer_reply"];
        ensure!(
            cohort.allocation.spec.disposable_pairs
                && node_index == barrier.promotion_slot()
                && fm.primary_index()? == 1
                && fm.nodes.iter().all(|n| n.identity.instance == 1)
                && status["replica_role"] == 3
                && status["fm_instance"] == 1,
            "not the surviving Secondary of the first promotion: {status}"
        );
        if hold {
            ensure!(
                status["fm_connected"] == true
                    && reply.is_null()
                    && status["primary_swap_stage"].is_null()
                    && !gate.try_exists()?,
                "promotion reply gate was not initially clear: {status}"
            );
            std::fs::write(&gate, b"hold before peer send")?;
        } else if release {
            ensure!(
                (if cohort.allocation.spec.logical_fm {
                    status["logical_route"] == "Negotiating"
                        && status["generations"]["send"] == 1
                        && status["generations"]["receive"] == 1
                } else {
                    status["fm_connected"] == false
                }) && reply["kind"] == cut.reply()
                    && reply["target"]
                        == serde_json::to_value(
                            fm.nodes[0].identity.native().map_err(anyhow::Error::msg)?
                        )?,
                "peer reply was not fenced on its original session: {status}"
            );
            std::fs::remove_file(&gate)?;
        }
        return Ok(serde_json::json!({
            "event": "copy_barrier", "set_uid": cohort.allocation.resource_uid,
            "pod_uid": cohort.bindings[node_index].pod_uid, "node_index": node_index,
            "held": gate.try_exists()? && reply["kind"] == cut.reply(), "status": status,
        }));
    }
    let root = std::path::PathBuf::from(
        status["runtime_root"]
            .as_str()
            .context("owned Hosting root")?,
    );
    ensure!(
        root.starts_with(config.run_directory.join("hosting")),
        "copy barrier changed original Hosting ownership"
    );
    let work = root.join(format!(
        "deployment/{}_App{}/work",
        cohort.allocation.spec.service.application_type,
        cohort.allocation.spec.service.application_number,
    ));
    let connected_release = matches!(barrier, Barrier::ConfigurationReplay(_));
    let barrier = match barrier {
        Barrier::ConfigurationReplay(cut) => {
            ensure!(
                node_index == cut.primary(),
                "wrong configuration replay target"
            );
            match cut {
                ConfigurationCut::Removal => Barrier::Removal,
                ConfigurationCut::Promotion => Barrier::CurrentConfiguration,
                ConfigurationCut::Admission | ConfigurationCut::PromotedAdmission => {
                    Barrier::Admission
                }
            }
        }
        other => other,
    };
    let activation = barrier == Barrier::Activation;
    let admission = barrier == Barrier::Admission;
    let removal = barrier == Barrier::Removal;
    let promotion = matches!(
        barrier,
        Barrier::Promotion | Barrier::Catchup(_) | Barrier::CurrentConfiguration
    );
    if removal || admission || promotion || (activation && config.node.identity.instance == 2) {
        let (name, stage) = match barrier {
            Barrier::Promotion => ("local-primary-role", "Catchup"),
            Barrier::Catchup(CatchupCut::Install) => ("local-catchup-install", "Catchup"),
            Barrier::Catchup(CatchupCut::Quorum) => ("local-catchup", "Catchup"),
            Barrier::CurrentConfiguration | Barrier::Admission | Barrier::Removal => {
                ("local-current-configuration", "End")
            }
            Barrier::Activation => ("local-secondary-role", "Secondary"),
            Barrier::Copy
            | Barrier::BuildReplay
            | Barrier::NegotiatingCopy
            | Barrier::ConfigurationReplay(_)
            | Barrier::PeerReply(_) => {
                unreachable!()
            }
        };
        let gate = work.join(format!("{name}.block"));
        let held = work.join(format!("{name}.held"));
        let released = work.join(format!("{name}.release"));
        let installed = work.join("local-catchup-install.installed");
        ensure!(
            cohort.allocation.spec.disposable_pairs
                && if removal {
                    node_index == cohort.fm_config()?.primary_index()?
                        && cohort
                            .fm_config()?
                            .nodes
                            .iter()
                            .all(|p| p.identity.instance == 1)
                        && status["replica_role"] == 4
                } else if admission {
                    node_index < 2
                        && config.node.identity.instance == 1
                        && cohort.fm_config()?.nodes[1 - node_index].identity.instance == 2
                        && status["replica_role"] == 4
                } else if promotion {
                    node_index == 0
                        && cohort.fm_config()?.primary_index()? == 1
                        && config.node.identity.instance == 1
                } else {
                    node_index < 2
                },
            "unexpected role barrier target"
        );
        if hold {
            ensure!(
                (if removal {
                    status["local_configuration_complete"] == true
                        && status["configuration_members"] == 3
                        && status["primary_swap_stage"].is_null()
                } else if admission {
                    work.join("local-copy-state.held").exists()
                        && !work.join("local-copy-state.retired").exists()
                } else {
                    status["replica_role"] == if promotion { 3 } else { 2 }
                        && status["primary_swap_stage"].is_null()
                }) && !gate.exists()
                    && !held.exists()
                    && (barrier != Barrier::Catchup(CatchupCut::Install) || !installed.exists())
                    && !released.exists(),
                "not the original role before transition: {status}"
            );
            std::fs::write(&gate, b"hold configuration callback")?;
            if activation && cohort.allocation.spec.logical_fm {
                let release_at = if node_index == cohort.fm_config()?.primary_index()? {
                    "uploaded"
                } else {
                    "ready"
                };
                std::fs::write(
                    config.run_directory.join("kind-ActivateRetry.block"),
                    release_at,
                )?;
            }
        } else if release {
            ensure!(
                held.exists()
                    && !released.exists()
                    && (barrier != Barrier::Catchup(CatchupCut::Install) || !installed.exists())
                    && if promotion && !connected_release && cohort.allocation.spec.logical_fm {
                        status["logical_route"] == "Negotiating"
                            && status["generations"]["send"] == 1
                            && status["generations"]["receive"] == 1
                    } else if (connected_release || activation) && cohort.allocation.spec.logical_fm
                    {
                        status["logical_route"] != "Active"
                    } else {
                        status["fm_connected"] == connected_release
                    }
                    && status["fm_instance"] == 1
                    && if promotion {
                        status["primary_swap_stage"] == stage && status["replica_role"] == 4
                    } else {
                        status["local_configuration_stage"] == stage
                    },
                "unexpected configuration callback or original FM session: {status}"
            );
            std::fs::write(&released, b"finish original configuration callback")?;
            std::fs::remove_file(gate)?;
        }
        return Ok(serde_json::json!({
            "event": "copy_barrier", "set_uid": cohort.allocation.resource_uid,
            "pod_uid": cohort.bindings[node_index].pod_uid, "node_index": node_index,
            "held": held.exists() && !released.exists(), "status": status,
            "installed": installed.exists(),
        }));
    }
    if cohort.allocation.spec.disposable_pairs {
        let original = cohort.fm_config()?.primary_index()?;
        // Arm the future winner before the original Primary exits. On every
        // subsequent observation it must have completed that failover.
        let promoted = (activation || cohort.allocation.spec.retry_failed_idle)
            && node_index == 0
            && original == 1;
        ensure!(
            if promoted && hold {
                status["replica_role"] == 3 && status["primary_swap_stage"].is_null()
            } else {
                status["replica_role"] == 4
                    && (node_index == original
                        || (promoted
                            && status["primary_swap_stage"] == "Complete"
                            && status["failover_progress"].is_object()))
            },
            "copy-state barrier changed the expected Primary: {status}"
        );
        let held = work.join("local-copy-state.held");
        let retired = work.join("local-copy-state.retired");
        let gate = work.join("local-copy-state.block");
        let released = work.join("local-copy-state.release");
        let replay = matches!(barrier, Barrier::BuildReplay | Barrier::NegotiatingCopy);
        if hold {
            if replay && cohort.fm_config()?.nodes[0].identity.instance == 2 {
                // After the original stream drains, trap any second enumeration.
                ensure!(
                    status["fm_instance"] == 1
                        && status["fm_connected"] == true
                        && status["fm_quiescent"] == true
                        && std::fs::read_to_string(&retired)? == "completed"
                        && !gate.exists(),
                    "original build did not drain before replay"
                );
                std::fs::remove_file(&released)?;
                std::fs::remove_file(&held)?;
                std::fs::remove_file(&retired)?;
            }
            ensure!(
                !held.exists() && !retired.exists() && !gate.exists() && !released.exists(),
                "stale copy-state barrier"
            );
            std::fs::write(&gate, b"hold original provider stream")?;
        } else if release {
            ensure!(
                held.exists()
                    && !retired.exists()
                    && if replay && cohort.allocation.spec.logical_fm {
                        status["logical_route"] != "Active"
                    } else {
                        status["fm_connected"] == (activation || replay)
                    }
                    && status["fm_instance"] == 1,
                "unexpected FM session at copy release"
            );
            let held_at_release = held.exists() && !retired.exists();
            std::fs::write(&released, b"finish original provider stream")?;
            std::fs::remove_file(&gate)?;
            if barrier == Barrier::NegotiatingCopy {
                return Ok(serde_json::json!({
                    "event": "copy_barrier", "set_uid": cohort.allocation.resource_uid,
                    "pod_uid": cohort.bindings[node_index].pod_uid, "node_index": node_index,
                    "held": held_at_release, "status": status,
                }));
            }
        }
        let retirement = std::fs::read_to_string(&retired).ok();
        if cohort.allocation.spec.retry_failed_idle
            && gate.exists()
            && retirement.as_deref() == Some("cancelled")
        {
            std::fs::remove_file(&gate)?;
        }
        return Ok(serde_json::json!({
            "event": "copy_barrier", "set_uid": cohort.allocation.resource_uid,
            "pod_uid": cohort.bindings[node_index].pod_uid, "node_index": node_index,
            "held": held.exists() && !retired.exists(), "status": status,
            "retired": retirement,
            "armed": gate.exists() && !held.exists() && !retired.exists() && !released.exists(),
        }));
    }
    let controls = std::path::Path::new(COPY_CONTROL_ROOT);
    let flag = controls.join(format!("copy-{}", config.node.address.ip()));
    if hold {
        ensure!(
            status["replica_role"] == 3,
            "copy fault target is not a Secondary"
        );
        std::fs::create_dir_all(controls)?;
        std::fs::write(&flag, b"hold exact fresh-host copy")?;
    } else if release {
        ensure!(
            status["replica_role"] == 2 && work.join("local-copy.held").exists(),
            "fresh Idle has not reached the actual copy barrier"
        );
        std::fs::write(work.join("local-copy.release"), b"finish exact copy")?;
        std::fs::remove_file(&flag)?;
    }
    Ok(serde_json::json!({
        "event": "copy_barrier", "set_uid": cohort.allocation.resource_uid,
        "pod_uid": cohort.bindings[node_index].pod_uid, "node_index": node_index,
        "held": work.join("local-copy.held").exists(), "status": status,
    }))
}

pub fn crash_primary_app(cohort: &FrozenCohort, node_index: usize, host: bool) -> Result<()> {
    crash_application(cohort, node_index, 4, "primary_app_crashed", host)
}

pub fn crash_secondary_app(cohort: &FrozenCohort, node_index: usize) -> Result<()> {
    crash_application(cohort, node_index, 3, "secondary_app_crashed", false)
}

pub fn crash_idle_host(cohort: &FrozenCohort, node_index: usize) -> Result<()> {
    crash_application(cohort, node_index, 2, "idle_host_crashed", true)
}

fn crash_application(
    cohort: &FrozenCohort,
    node_index: usize,
    role: i32,
    event: &str,
    host: bool,
) -> Result<()> {
    let status = inspect_node(cohort, node_index)?;
    ensure!(
        status["replica_role"] == role,
        "fault target does not have the expected native role"
    );
    let config = resources::runner_config(cohort, node_index)?;
    if role == 2 {
        ensure!(
            config.node.identity.instance == 2
                && status["replica_id"] == config.node.replica_id
                && status["replica_instance"] == config.node.replica_instance
                && status["local_configuration_stage"].is_null()
                && status["fm_connected"] == true,
            "fault target is not the opened replacement Idle: {status}"
        );
    }
    let pid = status["application_pid"]
        .as_u64()
        .context("original application PID")?;
    let executable = std::fs::read_link(format!("/proc/{pid}/exe"))?;
    ensure!(
        pid > 1
            && executable.starts_with(config.run_directory.join("hosting"))
            && executable
                .file_name()
                .is_some_and(|name| name == "hosting-local-app"),
        "fault target is not the original sample application"
    );
    let target = if host {
        let parent = std::fs::read_to_string(format!("/proc/{pid}/status"))?
            .lines()
            .find_map(|line| line.strip_prefix("PPid:"))
            .context("missing application parent")?
            .trim()
            .parse::<u64>()?;
        ensure!(
            cohort.allocation.spec.disposable_pairs
                && parent > 1
                && std::fs::read_link(format!("/proc/{parent}/exe"))?
                    == std::path::Path::new("/opt/kuberic/kuberic-node-host"),
            "unexpected paired application parent"
        );
        parent
    } else {
        pid
    };
    ensure!(
        std::process::Command::new("/bin/kill")
            .args(["-KILL", &target.to_string()])
            .status()?
            .success(),
        "crashing the exact original application failed"
    );
    println!(
        "{}",
        serde_json::json!({
            "event": event, "set_uid": cohort.allocation.resource_uid, "host_fault": host,
            "pod_uid": cohort.bindings[node_index].pod_uid, "application_pid": pid,
            "node_index": node_index, "replica_id": status["replica_id"],
            "replica_instance": status["replica_instance"]
        })
    );
    Ok(())
}

pub async fn run(scenario: Scenario) -> Result<()> {
    if scenario != Scenario::StaggeredShutdown {
        return crate::deployed::run(scenario).await;
    }
    run_staggered().await
}

async fn run_staggered() -> Result<()> {
    kuberic_api::tls::ring_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("driver TLS provider was already installed"))?;
    let namespace = std::env::var("POD_NAMESPACE").context("POD_NAMESPACE is required")?;
    let ip = std::env::var("POD_IP").context("POD_IP is required")?;
    let image = std::env::var("KUBERIC_TEST_IMAGE").context("KUBERIC_TEST_IMAGE is required")?;
    let client = Client::try_default().await?;
    let fm = Arc::new(ProcessFm::with_discovery_listener(
        tokio::net::TcpListener::bind(format!("{ip}:19000")).await?,
    ));
    let processes = Arc::new(PodProcesses::new(client.clone(), &namespace));
    let controller = Reconciler::new(
        client.clone(),
        Settings {
            namespace: namespace.clone(),
            fm: FmAuthority {
                id: uuid::Uuid::new_v4().simple().to_string(),
                instance: 1,
                address: None,
                service_uid: None,
                generation: 1,
            },
            node_port: 19001,
            teardown_timeout_ms: u64::try_from(BUDGET.as_millis())?,
        },
        fm.clone(),
        processes.clone(),
    )?;
    let sets: Api<KubericSet> = Api::namespaced(client.clone(), &namespace);
    let pods: Api<Pod> = Api::namespaced(client.clone(), &namespace);
    let maps: Api<ConfigMap> = Api::namespaced(client.clone(), &namespace);
    let services: Api<Service> = Api::namespaced(client, &namespace);
    let mut desired: KubericSet = serde_json::from_str(include_str!(
        "../../kuberic-operator/examples/kubericset.json"
    ))?;
    desired.metadata.namespace = Some(namespace);
    desired.spec.image = image;
    let original = sets.create(&PostParams::default(), &desired).await?;
    let name = original.name_any();
    let deadline = Instant::now() + BUDGET;
    let mut last_phase = None;
    let started = loop {
        reconcile(&controller, &name).await?;
        let current = sets.get(&name).await?;
        let phase = current.status.as_ref().map(|status| status.phase);
        if phase != last_phase {
            println!("{}", serde_json::json!({"event": "phase", "phase": phase}));
            last_phase = phase;
        }
        if phase == Some(ControllerPhase::Serving) {
            break current;
        }
        ensure!(
            Instant::now() < deadline,
            "bootstrap timed out: {current:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let cohort = started
        .status
        .as_ref()
        .and_then(|status| status.cohort())
        .context("missing original cohort")?;
    {
        let native = fm.observe().await?.context("missing native FM")?;
        ensure!(
            native.status.phase == kuberic_fm::Phase::Serving
                && started
                    .status
                    .as_ref()
                    .and_then(|status| status.service_endpoint.as_ref())
                    == native.status.service_endpoint.as_ref(),
            "controller publication preceded native configuration completion"
        );
        let service = services.get(&resources::write_service_name(&name)).await?;
        ensure!(
            service
                .spec
                .as_ref()
                .and_then(|spec| spec.selector.as_ref())
                .and_then(|selector| selector.get(resources::POD_UID))
                == Some(&cohort.bindings[1].pod_uid),
            "client Service does not select the exact original primary"
        );
        let endpoint = format!(
            "{}:{}",
            service
                .spec
                .context("Service spec")?
                .cluster_ip
                .context("Service ClusterIP")?,
            started.spec.client_port
        );
        wait_for_service(&endpoint).await?;
        let written = application(&endpoint, "write").await?;
        ensure!(
            written.starts_with("OK"),
            "application write failed: {written}"
        );
        let read = application(&endpoint, "read").await?;
        ensure!(
            read.contains("value=acknowledged"),
            "application read failed: {read}"
        );
        println!(
            "{}",
            serde_json::json!({"event": "application_write_read", "write": written, "read": read})
        );
    }

    sets.delete(
        &name,
        &DeleteParams {
            preconditions: Some(Preconditions {
                uid: started.uid(),
                resource_version: started.resource_version(),
            }),
            ..DeleteParams::default()
        },
    )
    .await?;
    let deadline = Instant::now() + BUDGET;
    let mut staggered_shutdown = false;
    loop {
        reconcile(&controller, &name).await?;
        let Some(current) = sets.get_opt(&name).await? else {
            break;
        };
        if !staggered_shutdown
            && current
                .status
                .as_ref()
                .and_then(|status| status.teardown.as_ref())
                .is_some_and(|teardown| teardown.stage == TeardownStage::Pods)
        {
            let first = pods.get(&cohort.allocation.nodes[0].pod_name).await?;
            ensure!(
                first.uid().as_deref() == Some(&cohort.bindings[0].pod_uid),
                "staggered shutdown cannot adopt a replacement first Pod"
            );
            if first.metadata.deletion_timestamp.is_some() {
                // Pause effects, not node signals: the first wrapper must finish
                // before reconciliation can request deletion of any remaining Pod.
                await_first_shutdown(&controller, &name, &cohort, deadline).await?;
                staggered_shutdown = true;
            }
        }
        ensure!(
            Instant::now() < deadline,
            "owned teardown timed out: {current:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ensure!(
        staggered_shutdown,
        "staggered shutdown was not independently verified"
    );
    processes.verify_complete(&cohort).await?;
    verify_native_cleanup(&fm, &cohort).await?;
    let selector = ListParams::default().labels(&format!(
        "{}={}",
        resources::SET_UID,
        original.uid().context("original set UID")?
    ));
    ensure!(
        pods.list(&selector).await?.items.is_empty()
            && maps.list(&selector).await?.items.is_empty()
            && services.list(&selector).await?.items.is_empty(),
        "owned resources remain after finalizer completion"
    );
    println!(
        "{}",
        serde_json::json!({
            "event": "scenario_complete",
            "scenario": Scenario::StaggeredShutdown.name(),
            "set_uid": original.uid(), "native_joined": true, "resources_absent": true
        })
    );
    Ok(())
}

async fn await_first_shutdown(
    controller: &Reconciler,
    name: &str,
    cohort: &FrozenCohort,
    deadline: Instant,
) -> Result<()> {
    let deadline = deadline.min(Instant::now() + Duration::from_secs(60));
    let first_uid = &cohort.bindings[0].pod_uid;
    loop {
        ensure!(
            Instant::now() < deadline,
            "first original Pod did not finish before remaining Pod deletions"
        );
        let observation = match controller.observe(name).await {
            Ok(observation) => observation,
            Err(error) if retry_observation(&error) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            Err(error) => return Err(error),
        };
        ensure!(
            observation.set.uid().as_deref() == Some(&cohort.allocation.resource_uid)
                && observation.set.metadata.deletion_timestamp.is_some()
                && observation
                    .set
                    .status
                    .as_ref()
                    .and_then(|status| status.teardown.as_ref())
                    .is_some_and(|teardown| teardown.stage == TeardownStage::Pods
                        && teardown.cohort == *cohort),
            "staggered shutdown lost original teardown authority"
        );
        let native = observation
            .fm
            .as_ref()
            .context("missing original native owner")?;
        ensure!(
            native.cohort == *cohort
                && native.status.phase == kuberic_fm::Phase::AwaitingNodeShutdown
                && native.status.deleted_nodes == cohort.bindings.len(),
            "staggered Pod termination preceded native deletion completion"
        );
        let mut remaining_running = true;
        for (pod, binding) in observation.pods.iter().zip(&cohort.bindings).skip(1) {
            let pod = pod.as_ref().context("remaining original Pod disappeared")?;
            ensure!(
                pod.uid().as_deref() == Some(&binding.pod_uid)
                    && pod.metadata.deletion_timestamp.is_none(),
                "remaining original Pod was replaced or deletion started before first cleanup"
            );
            let state = pod
                .status
                .as_ref()
                .and_then(|status| status.container_statuses.as_ref())
                .and_then(|containers| containers.iter().find(|container| container.name == "node"))
                .and_then(|container| container.state.as_ref());
            ensure!(
                state.is_none_or(|state| state.terminated.is_none()),
                "remaining node terminated before its Pod deletion"
            );
            remaining_running &= state.is_some_and(|state| state.running.is_some());
        }
        let processes = observation
            .processes
            .as_ref()
            .context("missing physical cleanup observation")?;
        ensure!(
            processes.cohort == *cohort,
            "staggered cleanup observation changed the original cohort"
        );
        let first = processes
            .nodes
            .iter()
            .find(|node| &node.pod_uid == first_uid)
            .context("missing first original cleanup observation")?;
        match &first.outcome {
            CleanupState::Complete(receipt) => {
                receipt.validate()?;
                if remaining_running {
                    println!(
                        "{}",
                        serde_json::json!({
                            "event": "staggered_node_shutdown",
                            "stopped_pod_uid": first_uid,
                            "running_pod_uids": cohort.bindings.iter().skip(1)
                                .map(|binding| &binding.pod_uid).collect::<Vec<_>>()
                        })
                    );
                    return Ok(());
                }
            }
            CleanupState::Failed(reason) => bail!("first original cleanup failed: {reason}"),
            CleanupState::Pending => {}
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn verify_native_cleanup(fm: &ProcessFm, cohort: &FrozenCohort) -> Result<()> {
    let native = fm
        .observe()
        .await?
        .context("missing original native owner")?;
    ensure!(
        native.cohort == *cohort
            && native.joined
            && native.status.phase == kuberic_fm::Phase::Stopped
            && native.status.deleted_nodes == cohort.bindings.len(),
        "original native deletion or FM joining is incomplete: {native:?}"
    );
    Ok(())
}

async fn reconcile(controller: &Reconciler, name: &str) -> Result<()> {
    match controller.reconcile(name).await {
        Ok(outcome) => ensure!(outcome.blocked.is_none(), "controller blocked: {outcome:?}"),
        Err(error) if retry_observation(&error) => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

fn retry_observation(error: &anyhow::Error) -> bool {
    let retry = error.is::<StaleObservation>()
        || matches!(error.downcast_ref::<kube::Error>(),
            Some(kube::Error::Api(response)) if response.code == 409 && response.reason == "Conflict");
    if retry {
        eprintln!("Reobserving concurrent controller/Kubernetes update: {error}");
    }
    retry
}

pub(crate) async fn wait_for_service(endpoint: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match application(endpoint, "read").await {
            Ok(reply) if reply.starts_with("OK role=Primary ") => return Ok(()),
            result if Instant::now() >= deadline => {
                anyhow::bail!(
                    "primary Service did not serve a Primary read: {endpoint}: {result:?}"
                )
            }
            result => eprintln!("Waiting for primary Service dataplane: {result:?}"),
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

pub(crate) async fn application(endpoint: &str, command: &str) -> Result<String> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut stream = TcpStream::connect(endpoint).await?;
        stream.write_all(format!("{command}\n").as_bytes()).await?;
        let mut response = String::new();
        BufReader::new(stream).read_line(&mut response).await?;
        Ok(response)
    })
    .await
    .context("application request timed out")?
}
