use std::time::Duration;

use anyhow::{ensure, Context, Result};
use k8s_openapi::api::core::v1::{ConfigMap, Pod, Service};
use kube::{
    api::{DeleteParams, ListParams, Patch, PatchParams, PostParams, Preconditions},
    Api, Client, ResourceExt,
};
use kuberic_operator::{resources, ControllerPhase, KubericSet};
use tokio::time::Instant;

use crate::{
    driver::{application, wait_for_service},
    PeerCut, Scenario,
};

fn staged_replacement(
    pod: Option<Pod>,
    map: Option<ConfigMap>,
    repair: &kuberic_api::NativeRepairIntent,
) -> Result<(String, String, kuberic_api::NativeReplicaIdentity)> {
    let pod = pod.context("missing staged Pod")?;
    let map = map.context("missing staged map")?;
    ensure!(
        map.data.as_ref().is_none_or(|d| d.is_empty())
            && map.binary_data.as_ref().is_none_or(|d| d.is_empty())
            && map.immutable != Some(true),
        "replacement launched before binding"
    );
    Ok((
        pod.uid().context("missing staged Pod UID")?,
        map.uid().context("missing staged ConfigMap UID")?,
        repair
            .successor
            .clone()
            .context("missing reserved replica")?,
    ))
}

pub async fn run(scenario: Scenario) -> Result<()> {
    kuberic_api::tls::ring_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("driver TLS provider was already installed"))?;
    let namespace = std::env::var("POD_NAMESPACE").context("POD_NAMESPACE is required")?;
    let image = std::env::var("KUBERIC_TEST_IMAGE").context("KUBERIC_TEST_IMAGE is required")?;
    let client = Client::try_default().await?;
    let sets: Api<KubericSet> = Api::namespaced(client.clone(), &namespace);
    let services: Api<Service> = Api::namespaced(client.clone(), &namespace);
    let mut desired: KubericSet = serde_json::from_str(include_str!(
        "../../kuberic-operator/examples/kubericset.json"
    ))?;
    desired.metadata.namespace = Some(namespace.clone());
    desired.spec.image = image;
    let pairs = scenario.repairs_pair();
    let retry_idle = matches!(scenario, Scenario::RetryIdle { .. });
    let original = sets.create(&PostParams::default(), &desired).await?;
    let name = original.name_any();
    let uid = original.uid().context("missing original KubericSet UID")?;
    let early = scenario == Scenario::DeleteDuringBootstrap;
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut last_phase = None;
    let started = loop {
        let current = sets.get(&name).await?;
        ensure!(
            current.uid().as_deref() == Some(&uid),
            "original KubericSet changed"
        );
        let status = current.status.as_ref();
        let phase = status.map(|status| status.phase);
        ensure!(
            phase != Some(ControllerPhase::Blocked),
            "operator blocked: {status:?}"
        );
        if phase != last_phase {
            println!("{}", serde_json::json!({"event": "phase", "phase": phase}));
            last_phase = phase;
        }
        if early && status.and_then(|status| status.cohort()).is_some() {
            ensure!(
                phase != Some(ControllerPhase::Serving)
                    && status.is_some_and(|status| status.service_endpoint.is_none()),
                "early deletion missed accepted bootstrap"
            );
            break current;
        }
        if !early && phase == Some(ControllerPhase::Serving) {
            break current;
        }
        ensure!(
            Instant::now() < deadline,
            "deployed bootstrap timed out: {current:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let mut cohort = started
        .status
        .as_ref()
        .and_then(|status| status.cohort())
        .context("missing accepted original cohort")?;
    let fm_name = kuberic_operator::discovery::name(&name);
    let discovery = services.get(&fm_name).await?;
    let projection = Api::<k8s_openapi::api::discovery::v1::EndpointSlice>::namespaced(
        client.clone(),
        &namespace,
    )
    .get(&fm_name)
    .await?;
    let advertised = cohort.allocation.fm.native()?.address;
    let owner = &started
        .status
        .as_ref()
        .and_then(|status| status.native_authority.as_ref())
        .context("missing discovery owner")?
        .owner;
    if scenario == Scenario::NodeAuthority || pairs {
        println!(
            "{}",
            serde_json::json!({
                "event": "node_authority_ready", "set_uid": uid, "cohort": cohort,
            })
        );
        let proof = Api::<ConfigMap>::namespaced(client.clone(), &namespace);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(proof) = proof.get_opt("node-access-proven").await? {
                ensure!(
                    proof.data.as_ref().and_then(|data| data.get("setUid")) == Some(&uid),
                    "Node access proof changed original lifetime"
                );
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "Node credentials were not verified"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        println!(
            "{}",
            serde_json::json!({"event": "node_authority_access", "set_uid": uid, "read_only": true})
        );
    }
    ensure!(
        discovery.uid() == cohort.allocation.fm.service_uid
            && discovery.spec.as_ref().is_some_and(|spec| {
                spec.selector.is_none()
                    && spec.cluster_ip.as_deref() == Some(advertised.ip().to_string().as_str())
            })
            && projection.endpoints.len() == 1
            && projection.endpoints[0].addresses.len() == 1
            && projection.endpoints[0].addresses[0] != advertised.ip().to_string()
            && projection
                .annotations()
                .get(kuberic_operator::discovery::HOLDER)
                == Some(&owner.holder_id)
            && projection
                .annotations()
                .get(kuberic_operator::discovery::SERVICE_UID)
                == cohort.allocation.fm.service_uid.as_ref(),
        "native bootstrap did not use the committed stable FM discovery and separate listener"
    );
    if !early {
        ensure!(
            started
                .status
                .as_ref()
                .and_then(|status| status.service_endpoint.as_ref())
                .is_some_and(|endpoint| !endpoint.is_empty()),
            "Serving omitted the native endpoint"
        );
        let service = services.get(&resources::write_service_name(&name)).await?;
        ensure!(
            service.annotations().get(resources::WRITER_HOLDER) == Some(&owner.holder_id)
                && service.annotations().get(resources::WRITER_INSTANCE)
                    == Some(&owner.instance.to_string())
                && service.annotations().get(resources::WRITER_GENERATION)
                    == Some(&owner.generation.to_string())
                && service.annotations().get(resources::PUBLICATION_EPOCH)
                    == started
                        .status
                        .as_ref()
                        .and_then(|status| status.configuration_epoch)
                        .map(|epoch| epoch.to_string())
                        .as_ref(),
            "client Service publication lost its committed writer or native configuration identity"
        );
        ensure!(
            service
                .spec
                .as_ref()
                .and_then(|spec| spec.selector.as_ref())
                .and_then(|selector| selector.get(resources::POD_UID))
                == Some(&cohort.bindings[1].pod_uid),
            "Service does not select the original primary Pod UID"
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
        let read = application(&endpoint, "read").await?;
        ensure!(
            written.starts_with("OK") && read.contains("value=acknowledged"),
            "application write/read failed: {written:?}; {read:?}"
        );
        println!(
            "{}",
            serde_json::json!({
                "event": "application_write_read", "write": written, "read": read
            })
        );
        let restart =
            async |stable: &KubericSet, before: &str, command: &str, after: &str| -> Result<()> {
                let initial = stable.status.as_ref().context("missing stable baseline")?;
                let cohort = initial.cohort().context("missing stable bindings")?;
                let baseline = initial
                    .native_authority
                    .as_ref()
                    .context("missing initial authority")?;
                ensure!(&baseline.owner == owner, "owner changed before restart");
                println!(
                    "{}",
                    serde_json::json!({"event":"restart_ready","cohort":cohort, "set_uid":uid})
                );
                let deadline = Instant::now() + Duration::from_secs(90);
                loop {
                    let current = sets.get(&name).await?;
                    let status = current.status.as_ref().context("missing recovery status")?;
                    let authority = status
                        .native_authority
                        .as_ref()
                        .context("missing recovered authority")?;
                    ensure!(
                        current.uid().as_ref() == Some(&uid)
                            && status.cohort().as_ref() == Some(&cohort)
                            && status.configuration_epoch == initial.configuration_epoch
                            && status.primary_node_id == initial.primary_node_id
                            && authority.members == baseline.members
                            && authority.repair.is_none()
                            && authority.accepted.is_none()
                            && status.phase != ControllerPhase::Blocked,
                        "recovery changed stable membership or blocked: {status:?}"
                    );
                    if authority.owner.holder_id != owner.holder_id {
                        ensure!(
                            kuberic_api::successor_of(&authority.owner, &cohort.allocation.fm),
                            "wrong takeover term"
                        );
                        if status.phase == ControllerPhase::Serving {
                            ensure!(
                                status.service_endpoint == initial.service_endpoint,
                                "recovery changed native endpoint"
                            );
                            break;
                        }
                        ensure!(
                            status.service_endpoint.is_none(),
                            "published before recovery"
                        );
                    }
                    ensure!(
                        Instant::now() < deadline,
                        "FM restart timed out: {status:?}"
                    );
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                wait_for_service(&endpoint).await?;
                ensure!(
                    application(&endpoint, "read")
                        .await?
                        .contains(&format!("value={before}"))
                        && application(&endpoint, command).await?.starts_with("OK")
                        && application(&endpoint, "read")
                            .await?
                            .contains(&format!("value={after}")),
                    "lost data after restart"
                );
                println!(
                    "{}",
                    serde_json::json!({"event":"restart_complete","cohort":cohort, "set_uid":uid})
                );
                await_host_restoration(&client, &namespace, 2, &uid).await
            };
        if scenario == Scenario::HealthyFmRestart {
            restart(&started, "acknowledged", "write-more", "continued").await?;
        }
        if scenario == Scenario::Switchover {
            let mut current = started.clone();
            let mut next_write = 2;
            for target in [0, 1, 2] {
                current = switchover(
                    &sets, &services, &client, &current, &endpoint, target, next_write,
                )
                .await?;
                next_write += 1;
            }
            for (cycle, victim) in [2, 0].into_iter().enumerate() {
                current = recover_after_handoff(
                    &sets,
                    &services,
                    &client,
                    &current,
                    &endpoint,
                    (cycle, victim, next_write),
                )
                .await?;
                next_write += 1;
                current = switchover(
                    &sets, &services, &client, &current, &endpoint, victim, next_write,
                )
                .await?;
                next_write += 1;
            }
            cohort = current
                .status
                .as_ref()
                .and_then(|s| s.cohort())
                .context("missing final handoff cohort")?;
        }
        if pairs {
            let mut previous_endpoint = started
                .status
                .as_ref()
                .and_then(|status| status.service_endpoint.clone());
            let unequal = scenario.unequal_progress();
            let cycles = if unequal {
                [(1, 2), (2, 0)]
            } else if scenario.secondary_first() {
                [(0, 1), (1, 0)]
            } else {
                [(1, 0), (0, 1)]
            };
            let writes = if scenario == Scenario::HealthyFmRestart {
                [
                    ("continued", "write-final", "final"),
                    ("final", "write 4", "write-4"),
                ]
            } else if scenario.repairs_before_restart() == 1 {
                [
                    ("acknowledged", "write-more", "continued"),
                    ("final", "write 4", "write-4"),
                ]
            } else {
                [
                    ("acknowledged", "write-more", "continued"),
                    ("continued", "write-final", "final"),
                ]
            };
            for (cycle, ((victim, primary), (before, command, after))) in
                cycles.into_iter().zip(writes).enumerate()
            {
                let secondary = scenario.secondary_first() && cycle == 0;
                let missing = scenario.removed_slot() == Some(victim) && cycle == 0;
                let reserved =
                    missing && matches!(scenario, Scenario::ReservedReplacementFmRestart { .. });
                let pending_removal = missing && scenario.pending_removal();
                let activation =
                    scenario.activation_slots() == Some((victim, primary)) && cycle == 0;
                let interrupt_build = scenario.recovers_build() && cycle == 0;
                let lost_admission = cycle == 0
                    && scenario
                        .lost_configuration()
                        .is_some_and(|cut| cut.admission());
                let interrupt_admission = interrupt_build
                    || lost_admission
                    || (scenario.replays_admission() && cycle == 0)
                    || activation;
                let admission_epoch = if secondary {
                    0x1_0000_0004
                } else {
                    0x2_0000_0004
                };
                let promoted_endpoint = format!(
                    "{}:{}",
                    cohort.bindings[primary].ip, started.spec.client_port
                );
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    let state: serde_json::Value =
                        serde_json::from_str(&application(&endpoint, "state").await?)?;
                    let peers = state["peers"].as_array().context("replication peers")?;
                    let last = state["provider"]["last"].as_i64().context("provider LSN")?;
                    if unequal && cycle == 0 {
                        ensure!(
                            last == 1
                                && peers.len() == 2
                                && peers.iter().any(|p| p["replica"]
                                    == cohort.bindings[0].pair.replica.replica_id
                                    && p["received"] == 0
                                    && p["applied"] == 0)
                                && peers.iter().any(|p| p["replica"]
                                    == cohort.bindings[2].pair.replica.replica_id
                                    && p["applied"] == last),
                            "write did not commit on just the Primary and second survivor: {state}"
                        );
                        break;
                    }
                    if peers.len() == 2
                        && last >= 1
                        && peers
                            .iter()
                            .all(|peer| peer["applied"].as_i64().is_some_and(|lsn| lsn >= last))
                    {
                        if unequal {
                            ensure!(
                                last == 2
                                    && peers.iter().any(|p| p["replica"]
                                        == cohort.bindings[0].pair.replica.replica_id
                                        && p["applied"] == last),
                                "the original lagging Secondary did not catch up: {state}"
                            );
                        }
                        break;
                    }
                    ensure!(
                        Instant::now() < deadline,
                        "original peers did not apply: {state}"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "application_fault_ready", "set_uid": uid, "cohort": cohort,
                        "cycle": cycle, "victim": victim, "primary_endpoint": previous_endpoint
                    })
                );
                let deadline = Instant::now() + Duration::from_secs(180);
                let mut removal = None;
                let mut idle = None;
                let mut removed_idle = false;
                let mut redirected = false;
                let retirement = scenario.retirement_restart().filter(|_| cycle == 0);
                let mut retirement_held = false;
                let mut staged = None;
                let mut loss: Option<kuberic_operator::KubericSetStatus> = None;
                let mut removal_committed = false;
                let mut admission: Option<kuberic_operator::KubericSetStatus> = None;
                let mut arm_role = activation || lost_admission;
                let mut release_role =
                    activation || (missing && scenario.promotion_barrier().is_some());
                let promoted = loop {
                    let current = sets.get(&name).await?;
                    let status = current.status.as_ref().context("failover status")?;
                    if unequal && cycle == 0 && !redirected {
                        let native = status
                            .native_authority
                            .as_ref()
                            .context("missing loss authority")?;
                        if let Some(kuberic_api::AcceptedNativeIntent::Loss {
                            configuration_epoch: 0x3_0000_0004,
                            candidate_node_id: Some(candidate),
                        }) = &native.accepted
                        {
                            ensure!(
                                candidate == &cohort.allocation.nodes[2].node_id
                                    && native.owner == *owner
                                    && status.phase == ControllerPhase::Reconfiguring
                                    && status.configuration_epoch == Some(0x1_0000_0002)
                                    && status.primary_node_id.as_ref()
                                        == Some(&cohort.allocation.nodes[1].node_id)
                                    && status.service_endpoint.is_none()
                                    && status.cohort().as_ref() == Some(&cohort)
                                    && services
                                        .get(&resources::write_service_name(&name))
                                        .await?
                                        .spec
                                        .context("write Service")?
                                        .selector
                                        == Some(resources::disabled_selector(&current)?),
                                "redirect changed the old membership or exposed a writer"
                            );
                            println!(
                                "{}",
                                serde_json::json!({"event":"redirect_committed","cohort":cohort,"set_uid":uid})
                            );
                            redirected = true;
                        }
                    }
                    ensure!(
                        current.uid().as_deref() == Some(&uid)
                            && status.phase != ControllerPhase::Blocked,
                        "failover changed original authority or blocked: {current:?}"
                    );
                    if retry_idle && cycle == 0 {
                        let current_cohort = status.cohort().context("missing pair bindings")?;
                        let binding = &current_cohort.bindings[victim];
                        let native = status
                            .native_authority
                            .as_ref()
                            .context("missing native authority")?;
                        if binding.pair.node_instance == 2 && idle.is_none() {
                            ensure!(
                                native.members.len() == 2 && native.accepted.is_none(),
                                "Idle admitted before fault"
                            );
                            idle = Some(binding.clone());
                            println!(
                                "{}",
                                serde_json::json!({"event":"idle_bound", "cohort":current_cohort, "set_uid":uid})
                            );
                        }
                        if let Some(failed) = &status.failed_replacement {
                            ensure!(
                                Some(&failed.binding) == idle.as_ref()
                                    && status.configuration_epoch == Some(admission_epoch - 1)
                                    && native.members.len() == 2
                                    && status.service_endpoint.is_none()
                                    && !native
                                        .members
                                        .contains_key(&cohort.allocation.nodes[victim].node_id),
                                "Idle loss changed membership or publication"
                            );
                            if let Some(cut) = retirement {
                                let committed = !matches!(
                                    cut,
                                    crate::IdleRestart::BeforeRemove
                                        | crate::IdleRestart::InDrop
                                        | crate::IdleRestart::UnsentRemoval
                                        | crate::IdleRestart::PendingRemoval
                                );
                                let vacant = matches!(
                                    cut,
                                    crate::IdleRestart::Vacated | crate::IdleRestart::Reserved
                                );
                                let reserved = cut == crate::IdleRestart::Reserved;
                                let cleanup = matches!(
                                    cut,
                                    crate::IdleRestart::PodFinalizer
                                        | crate::IdleRestart::ConfigMapDeletion
                                        | crate::IdleRestart::PendingVacancy
                                );
                                let repair = native
                                    .repair
                                    .as_ref()
                                    .context("missing failed Idle repair")?;
                                if !retirement_held
                                    && repair.idle_removed == Some(committed)
                                    && (!cleanup || failed.cleanup_started)
                                    && failed.vacated == vacant
                                    && (repair.successor.as_ref()
                                        != Some(&failed.binding.pair.replica))
                                        == reserved
                                {
                                    ensure!(
                                        &native.owner == owner
                                            && binding == &failed.binding
                                            && repair.idle_ready_endpoint.is_some()
                                                == matches!(
                                                    scenario,
                                                    Scenario::RetryIdle {
                                                        cut: crate::IdleCut::Ready,
                                                        ..
                                                    }
                                                )
                                            && kuberic_api::restart_recovery(&current)?
                                                .retiring_idle()
                                                .is_some(),
                                        "missed failed Idle restart point"
                                    );
                                    if vacant {
                                        let slot = &cohort.allocation.nodes[victim];
                                        let pod =
                                            Api::<Pod>::namespaced(client.clone(), &namespace)
                                                .get_opt(&slot.pod_name)
                                                .await?;
                                        let map = Api::<ConfigMap>::namespaced(
                                            client.clone(),
                                            &namespace,
                                        )
                                        .get_opt(&format!("{}-i3", slot.config_map_name))
                                        .await?;
                                        if reserved {
                                            staged = Some(staged_replacement(pod, map, repair)?);
                                        } else {
                                            ensure!(
                                                pod.is_none() && map.is_none(),
                                                "missed empty slot"
                                            );
                                        }
                                    }
                                    println!(
                                        "{}",
                                        serde_json::json!({"event":"restart_ready", "cohort":current_cohort, "set_uid":uid})
                                    );
                                    retirement_held = true;
                                }
                                if matches!(
                                    cut,
                                    crate::IdleRestart::InDrop | crate::IdleRestart::UnsentRemoval
                                ) || scenario.unsent_add()
                                {
                                    ensure!(
                                        if repair.idle_removed == Some(true) {
                                            native.owner.holder_id != owner.holder_id
                                        } else {
                                            repair.idle_removed == Some(false)
                                                && !failed.cleanup_started
                                                && !failed.vacated
                                                && binding == &failed.binding
                                                && repair.successor.as_ref()
                                                    == Some(&binding.pair.replica)
                                        },
                                        "Idle cleanup or reassignment preceded replay acceptance"
                                    );
                                }
                                if native.owner.holder_id != owner.holder_id {
                                    ensure!(
                                        retirement_held
                                            && kuberic_api::successor_of(
                                                &native.owner,
                                                &cohort.allocation.fm
                                            )
                                            && (!failed.vacated
                                                || repair.idle_removed == Some(true)),
                                        "unfenced Idle retirement takeover"
                                    );
                                }
                            }
                            if !removed_idle
                                && native.repair.as_ref().and_then(|r| r.idle_removed) == Some(true)
                            {
                                ensure!(
                                    services
                                        .get(&resources::write_service_name(&name))
                                        .await?
                                        .spec
                                        .context("client Service")?
                                        .selector
                                        == Some(resources::disabled_selector(&current)?),
                                    "routing restored before Idle admission"
                                );
                                removed_idle = true;
                            }
                        }
                    }
                    if interrupt_admission {
                        let native = status
                            .native_authority
                            .as_ref()
                            .context("missing admission owner")?;
                        if arm_role
                            && status
                                .cohort()
                                .is_some_and(|c| c.bindings[victim] != cohort.bindings[victim])
                        {
                            ensure!(
                                native.accepted.is_none()
                                    && kuberic_api::restart_recovery(&current)?
                                        .pending_build
                                        .is_some(),
                                "replacement missed the held copy"
                            );
                            println!(
                                "{}",
                                serde_json::json!({"event":"activation_bound","cohort":status.cohort(),"set_uid":uid})
                            );
                            arm_role = false;
                        }
                        if let Some(before) = &admission {
                            let resumed_admission = interrupt_build
                                && native.owner != *owner
                                && matches!(
                                    &native.accepted,
                                    Some(kuberic_api::AcceptedNativeIntent::AdmitRepair {
                                        configuration_epoch
                                    }) if *configuration_epoch == admission_epoch
                                );
                            let original = before
                                .native_authority
                                .as_ref()
                                .context("missing original authority")?;
                            ensure!(
                                status.cohort() == before.cohort()
                                    && status.primary_node_id == before.primary_node_id,
                                "recovery reallocated the successor or changed Primary"
                            );
                            if native.owner != *owner {
                                ensure!(
                                    native.owner.holder_id != owner.holder_id
                                        && kuberic_api::successor_of(
                                            &native.owner,
                                            &cohort.allocation.fm
                                        )
                                        && (status.service_endpoint.is_none()
                                            || (status.service_endpoint.as_ref()
                                                == Some(&promoted_endpoint)
                                                && (status.phase == ControllerPhase::Serving
                                                    || (interrupt_build
                                                        && status.phase
                                                            == ControllerPhase::Restoring
                                                        && (scenario.first_build()
                                                            || scenario.needs_bootstrap()
                                                            || resumed_admission
                                                            || status.configuration_epoch
                                                                == Some(admission_epoch)))))),
                                    "unfenced admission takeover: {status:?}"
                                );
                                if release_role && status.phase == ControllerPhase::Recovering {
                                    let service =
                                        services.get(&resources::write_service_name(&name)).await?;
                                    ensure!(
                                        service.spec.context("client Service")?.selector
                                            == Some(resources::disabled_selector(&current)?)
                                            && status.configuration_epoch
                                                == before.configuration_epoch
                                            && native.accepted == original.accepted,
                                        "activation takeover lost routing fence or intent"
                                    );
                                    println!(
                                        "{}",
                                        serde_json::json!({"event":"activation_release_ready","cohort":status.cohort(),"set_uid":uid})
                                    );
                                    release_role = false;
                                }
                            }
                            if status.configuration_epoch == before.configuration_epoch {
                                let mut retirement = before.pair_retirement.clone();
                                if (scenario.pending_launch() || scenario.node_up_pending())
                                    && native.owner != *owner
                                    && status.pending_launch().is_none()
                                {
                                    let retired =
                                        retirement.as_mut().context("missing launch retirement")?;
                                    retired.launch_pending = false;
                                    retired.node_up_pending = status.pending_node_up().is_some();
                                }
                                ensure!(
                                    native.members == original.members
                                        && (native.accepted == original.accepted
                                            || resumed_admission)
                                        && native.repair == original.repair
                                        && status.failed_replacement == before.failed_replacement
                                        && status.pair_retirement == retirement,
                                    "lost committed intent before replay"
                                );
                            } else {
                                ensure!(
                                    native.owner != *owner
                                        && !release_role
                                        && status.configuration_epoch == Some(admission_epoch)
                                        && native.members.len() == 3
                                        && native.repair.is_none()
                                        && native.accepted.is_none()
                                        && status.pair_retirement.is_none(),
                                    "unexpected membership after admission replay"
                                );
                            }
                        } else if (interrupt_build
                            && native.accepted.is_none()
                            && status.pending_launch().is_some() == scenario.pending_launch()
                            && status.pending_node_up().is_some() == scenario.node_up_pending()
                            && status.cohort().is_some_and(|c| {
                                c.bindings[victim].pair.node_instance
                                    == if retry_idle { 3 } else { 2 }
                            }))
                            || matches!(
                                native.accepted,
                                Some(kuberic_api::AcceptedNativeIntent::AdmitRepair { .. })
                            )
                        {
                            let replay = kuberic_api::restart_recovery(&current)?;
                            ensure!(
                                native.owner == *owner
                                    && native.members.len() == 2
                                    && (!retry_idle
                                        || (removed_idle
                                            && replay.idle_retirement.is_some()
                                            && replay.exited().is_none()
                                            && status
                                                .failed_replacement
                                                .as_ref()
                                                .is_some_and(|f| f.vacated)))
                                    && replay.expected.primary_node_id
                                        == cohort.allocation.nodes[primary].node_id
                                    && if interrupt_build {
                                        replay.pending_build.is_some()
                                            && replay.launch_pending == scenario.pending_launch()
                                            && replay.node_up_pending == scenario.node_up_pending()
                                            && replay.expected.configuration_epoch
                                                == admission_epoch - 1
                                    } else {
                                        replay.pending_admission.is_some()
                                            && replay.expected.configuration_epoch
                                                == admission_epoch
                                    },
                                "unexpected repair admission"
                            );
                            admission = Some(status.clone());
                            println!(
                                "{}",
                                serde_json::json!({"event":"restart_ready","cohort":status.cohort(),"set_uid":uid})
                            );
                        }
                    }
                    if missing {
                        let native = status
                            .native_authority
                            .as_ref()
                            .context("missing native owner")?;
                        if let Some((epoch, retired, repair, members)) = &removal {
                            if native.owner != *owner {
                                ensure!(
                                    native.owner.holder_id != owner.holder_id
                                        && kuberic_api::successor_of(
                                            &native.owner,
                                            &cohort.allocation.fm
                                        ),
                                    "wrong owner after pair removal"
                                );
                            }
                            if let Some(before) = loss.as_ref().filter(|before| {
                                status.configuration_epoch == before.configuration_epoch
                            }) {
                                let accepted =
                                    before.native_authority.as_ref().context("loss intent")?;
                                ensure!(
                                    native.members == accepted.members
                                        && native.repair == accepted.repair
                                        && native.accepted == accepted.accepted
                                        && status.pair_retirement == before.pair_retirement
                                        && status.cohort().as_ref() == Some(&cohort)
                                        && status.primary_node_id == before.primary_node_id
                                        && status.target_primary_node_id
                                            == before.target_primary_node_id
                                        && status.service_endpoint.is_none()
                                        && !removal_committed,
                                    "uncommitted removal changed the retained loss or bindings"
                                );
                                if release_role
                                    && native.owner != *owner
                                    && status.phase == ControllerPhase::Recovering
                                {
                                    let service =
                                        services.get(&resources::write_service_name(&name)).await?;
                                    ensure!(
                                        service.spec.context("client Service")?.selector
                                            == Some(resources::disabled_selector(&current)?),
                                        "promotion recovery exposed client routing"
                                    );
                                    let access = match scenario {
                                        Scenario::ActivePromotionFmRestart
                                        | Scenario::PeerPromotionFmRestart(PeerCut::Election) => {
                                            CandidateAccess::NoListener
                                        }
                                        Scenario::CatchupFmRestart(_) => {
                                            CandidateAccess::CatchingUp
                                        }
                                        _ => CandidateAccess::ReadOnly,
                                    };
                                    candidate_access(&cohort, access).await?;
                                    println!(
                                        "{}",
                                        serde_json::json!({"event":"promotion_release_ready","set_uid":uid,"cohort":cohort})
                                    );
                                    release_role = false;
                                }
                            } else if status.configuration_epoch == Some(*epoch) {
                                if let Some((_, _, identity)) = &staged {
                                    ensure!(
                                        native.repair.as_ref().and_then(|r| r.successor.as_ref())
                                            == Some(identity),
                                        "takeover changed the committed reservation"
                                    );
                                }
                                if pending_removal && !removal_committed {
                                    let before =
                                        loss.as_ref().context("missing interrupted loss")?;
                                    let mut expected = before
                                        .pair_retirement
                                        .clone()
                                        .context("missing predecessor")?;
                                    expected.removal_epoch = Some(*epoch);
                                    expected.cleanup_started = status
                                        .pair_retirement
                                        .as_ref()
                                        .is_some_and(|r| r.cleanup_started);
                                    ensure!(
                                        !release_role
                                            && native.owner != *owner
                                            && native.accepted.is_none()
                                            && status.phase == ControllerPhase::Restoring
                                            && status.target_primary_node_id
                                                == status.primary_node_id
                                            && status.service_endpoint.is_none()
                                            && status.pair_retirement.as_ref() == Some(&expected)
                                            && status.cohort().as_ref() == Some(&cohort)
                                            && native.repair
                                                == before
                                                    .native_authority
                                                    .as_ref()
                                                    .context("loss intent")?
                                                    .repair,
                                        "predecessor released before committing the exact removal"
                                    );
                                    removal_committed = true;
                                }
                                // Normal repair can route the two-member quorum
                                // after replay and binding, before Idle admission.
                                ensure!(
                                    (status.service_endpoint.is_none()
                                        || (native.owner != *owner
                                            && status.phase == ControllerPhase::Restoring
                                            && status.service_endpoint.as_ref()
                                                == Some(&promoted_endpoint)
                                            && status.cohort().is_some_and(|next| next.bindings
                                                [victim]
                                                != *retired)))
                                        && status.primary_node_id.as_ref()
                                            == Some(&cohort.allocation.nodes[primary].node_id)
                                        && native.members == *members
                                        && status
                                            .pair_retirement
                                            .as_ref()
                                            .is_some_and(|r| r.predecessor == *retired)
                                        && native
                                            .repair
                                            .as_ref()
                                            .is_some_and(|r| r.predecessor == *repair),
                                    "lost removal evidence during takeover"
                                );
                            } else {
                                ensure!(native.owner != *owner && status.configuration_epoch == Some(*epoch + 1),
                                    "restart advanced membership without a single successor admission");
                            }
                        } else if (pending_removal
                            && (!unequal || redirected)
                            && status.phase == ControllerPhase::Reconfiguring)
                            || (!pending_removal
                                && status.phase == ControllerPhase::Restoring
                                && (!scenario.voter_cleanup()
                                    || status.pair_retirement.as_ref().is_some_and(|r| {
                                        r.cleanup_started
                                            && r.vacated
                                                == (reserved
                                                    || scenario == Scenario::VacatedVoterFmRestart)
                                            && (!reserved
                                                || native
                                                    .repair
                                                    .as_ref()
                                                    .is_some_and(|r| r.successor.is_some()))
                                    }))
                                && native.members.len() == 2)
                        {
                            let replay = kuberic_api::restart_recovery(&current)?;
                            let retired = status
                                .pair_retirement
                                .as_ref()
                                .context("missing retirement")?;
                            ensure!(
                                native.owner == *owner
                                    && replay.removed.is_some()
                                    && replay.pending_removal.is_some() == pending_removal
                                    && replay.primary_removed() != secondary
                                    && replay.expected.primary_node_id
                                        == cohort.allocation.nodes[primary].node_id
                                    && status.cohort().as_ref() == Some(&cohort)
                                    && retired.predecessor == cohort.bindings[victim],
                                "missed original pair removal"
                            );
                            let mut survivors = native.members.clone();
                            if reserved {
                                let slot = &cohort.allocation.nodes[victim];
                                let pod = Api::<Pod>::namespaced(client.clone(), &namespace)
                                    .get_opt(&slot.pod_name)
                                    .await?;
                                let map = Api::<ConfigMap>::namespaced(client.clone(), &namespace)
                                    .get_opt(&format!("{}-i2", slot.config_map_name))
                                    .await?;
                                let staged_pair = staged_replacement(
                                    pod,
                                    map,
                                    native.repair.as_ref().context("missing repair")?,
                                )?;
                                ensure!(
                                    replay.reserved_successor == Some((&staged_pair.2).into())
                                        && replay.pending_build.is_none(),
                                    "staged replacement was treated as bound"
                                );
                                staged = Some(staged_pair);
                            }
                            if pending_removal {
                                ensure!(
                                    survivors.len() == 3
                                        && survivors.remove(&retired.node_id).is_some()
                                        && retired.removal_epoch.is_none()
                                        && status.configuration_epoch == Some(0x1_0000_0002)
                                        && status.primary_node_id.as_ref()
                                            == Some(&cohort.allocation.nodes[1].node_id)
                                        && (secondary
                                            || retired.removal_replay.as_ref().is_some_and(|r| r
                                                .service_endpoint
                                                == previous_endpoint))
                                        && services
                                            .get(&resources::write_service_name(&name))
                                            .await?
                                            .spec
                                            .context("client Service")?
                                            .selector
                                            == Some(resources::disabled_selector(&current)?),
                                    "loss did not retain the original fenced membership"
                                );
                                loss = Some(status.clone());
                            }
                            removal = Some((
                                replay.expected.configuration_epoch,
                                retired.predecessor.clone(),
                                native
                                    .repair
                                    .as_ref()
                                    .context("missing repair")?
                                    .predecessor
                                    .clone(),
                                survivors,
                            ));
                            println!(
                                "{}",
                                serde_json::json!({"event":"restart_ready","cohort":cohort,"set_uid":uid})
                            );
                        }
                    }
                    if status.phase == ControllerPhase::Serving
                        && status.primary_node_id.as_ref()
                            == Some(&cohort.allocation.nodes[primary].node_id)
                        && status
                            .cohort()
                            .is_some_and(|next| next.bindings[victim] != cohort.bindings[victim])
                    {
                        break current;
                    }
                    ensure!(
                        Instant::now() < deadline,
                        "deployed failover timed out: {current:?}"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                };
                ensure!(
                    !interrupt_admission || admission.is_some(),
                    "skipped admission restart"
                );
                ensure!(
                    !missing || (removal.is_some() && (!pending_removal || removal_committed)),
                    "repair skipped the missing-pair restart"
                );
                let status = promoted
                    .status
                    .as_ref()
                    .context("missing restored status")?;
                ensure!(
                    !(missing || activation)
                        || status.service_endpoint.as_ref() == Some(&promoted_endpoint),
                    "replay did not retain the committed Primary's endpoint"
                );
                let next = status.cohort().context("missing new cohort")?;
                if unequal && cycle == 0 {
                    ensure!(
                        redirected
                            && status.configuration_epoch == Some(0x3_0000_0005)
                            && status.service_endpoint.as_ref() == Some(&promoted_endpoint),
                        "repair did not follow the committed redirect"
                    );
                }
                let old = &cohort.bindings[victim];
                let new = &next.bindings[victim];
                if let Some((pod, map, replica)) = staged {
                    ensure!(
                        pod == new.pod_uid
                            && map == new.config_map_uid
                            && replica == new.pair.replica,
                        "recovery replaced the staged reservation"
                    );
                }
                if retry_idle && cycle == 0 {
                    let idle = idle.context("missing A.2")?;
                    ensure!(
                        removed_idle
                            && (retirement.is_none()
                                || (retirement_held
                                    && status.native_authority.as_ref().is_some_and(|a| a
                                        .owner
                                        .holder_id
                                        != owner.holder_id
                                        && kuberic_api::successor_of(
                                            &a.owner,
                                            &cohort.allocation.fm
                                        ))))
                            && status.failed_replacement.is_none()
                            && new.pod_uid != idle.pod_uid
                            && new.config_map_uid != idle.config_map_uid
                            && next.fm_config()?.nodes[victim].identity.instance == 3
                            && status.configuration_epoch == Some(admission_epoch),
                        "missing accepted retirement and fresh A.3 admission"
                    );
                }
                ensure!(
                    next.allocation == cohort.allocation
                        && status.pair_retirement.is_none()
                        && old.pod_uid != new.pod_uid
                        && old.config_map_uid != new.config_map_uid
                        && old.ip != new.ip
                        && (0..3)
                            .filter(|i| *i != victim)
                            .all(|i| next.bindings[i] == cohort.bindings[i])
                        && next.fm_config()?.nodes[victim].identity.instance
                            > cohort.fm_config()?.nodes[victim].identity.instance,
                    "repair did not replace exactly one pair and its address: {next:?}"
                );
                cohort = next;
                let service = services.get(&resources::write_service_name(&name)).await?;
                ensure!(
                    service
                        .spec
                        .as_ref()
                        .and_then(|spec| spec.selector.as_ref())
                        .and_then(|selector| selector.get(resources::POD_UID))
                        == Some(&cohort.bindings[primary].pod_uid)
                        && (promoted
                            .status
                            .as_ref()
                            .and_then(|status| status.service_endpoint.as_ref())
                            == previous_endpoint.as_ref())
                            == secondary,
                    "repair selected the wrong original primary or endpoint"
                );
                wait_for_service(&endpoint).await?;
                let preserved = application(&endpoint, "read").await?;
                let written = application(&endpoint, command).await?;
                let continued = application(&endpoint, "read").await?;
                ensure!(
                preserved.contains(&format!("value={before}"))
                    && written.starts_with("OK")
                    && continued.contains(&format!("value={after}")),
                "failover lost data or stopped writes: {preserved:?}; {written:?}; {continued:?}"
            );
                for (node, binding) in cohort.allocation.nodes.iter().zip(&cohort.bindings) {
                    let pod = Api::<Pod>::namespaced(client.clone(), &namespace)
                        .get(&node.pod_name)
                        .await?;
                    ensure!(
                        pod.uid().as_deref() == Some(&binding.pod_uid)
                            && pod.metadata.deletion_timestamp.is_none()
                            && pod
                                .status
                                .as_ref()
                                .is_some_and(|status| status.phase.as_deref() == Some("Running")
                                    && status.container_statuses.as_ref().is_some_and(
                                        |containers| containers.iter().all(|container| container
                                            .restart_count
                                            == 0
                                            && container
                                                .state
                                                .as_ref()
                                                .is_some_and(|state| state.running.is_some()))
                                    )),
                        "application failover replaced or restarted an original node: {pod:?}"
                    );
                }
                println!(
                    "{}",
                    serde_json::json!({
                        "event": if secondary { "secondary_app_repair" } else { "primary_app_failover" },
                        "set_uid": uid, "cohort": cohort,
                        "primary_node_id": cohort.allocation.nodes[primary].node_id,
                        "cycle": cycle,
                        "data_preserved": true, "writes_continued": true, "pair_replaced": true
                    })
                );
                previous_endpoint = promoted
                    .status
                    .as_ref()
                    .and_then(|status| status.service_endpoint.clone());
                if missing || interrupt_admission || retirement.is_some() {
                    println!(
                        "{}",
                        serde_json::json!({"event":"restart_complete","cohort":cohort,"set_uid":uid})
                    );
                    await_host_restoration(&client, &namespace, 2, &uid).await?;
                }
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "repair_complete", "set_uid": uid, "cohort": cohort,
                        "cycle": cycle, "victim": victim
                    })
                );
                await_host_restoration(&client, &namespace, cycle, &uid).await?;
                if scenario.repairs_before_restart() == cycle + 1 {
                    let (write, value) = if cycle == 0 {
                        ("write-final", "final")
                    } else {
                        ("write 4", "write-4")
                    };
                    restart(&promoted, after, write, value).await?;
                }
            }
        }
    }
    sets.delete(
        &name,
        &DeleteParams {
            preconditions: Some(Preconditions {
                uid: Some(uid.clone()),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await?;
    let deadline = Instant::now() + Duration::from_secs(if early { 360 } else { 180 });
    let mut bootstrap_wait = false;
    loop {
        let Some(current) = sets.get_opt(&name).await? else {
            break;
        };
        ensure!(
            current.uid().as_deref() == Some(&uid),
            "deletion adopted another KubericSet"
        );
        let status = current
            .status
            .as_ref()
            .context("missing accepted deletion status")?;
        ensure!(
            status.phase != ControllerPhase::Blocked,
            "operator blocked teardown: {status:?}"
        );
        if early {
            ensure!(
                status.phase != ControllerPhase::Serving && status.service_endpoint.is_none(),
                "deleting bootstrap published client access"
            );
            bootstrap_wait |= status.bootstrap_wait.is_some();
            if let Some(service) = services
                .get_opt(&resources::write_service_name(&name))
                .await?
            {
                ensure!(
                    service.spec.context("Service spec")?.selector
                        == Some(resources::disabled_selector(&current)?),
                    "deleting bootstrap enabled client routing"
                );
            }
        }
        ensure!(
            Instant::now() < deadline,
            "deployed teardown timed out: {current:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ensure!(
        bootstrap_wait == early,
        "early deletion omitted accepted bootstrap completion"
    );
    let selector = ListParams::default().labels(&format!("{}={uid}", resources::SET_UID));
    ensure!(
        Api::<Pod>::namespaced(client.clone(), &namespace)
            .list(&selector)
            .await?
            .items
            .is_empty()
            && Api::<ConfigMap>::namespaced(client.clone(), &namespace)
                .list(&selector)
                .await?
                .items
                .is_empty()
            && services.list(&selector).await?.items.is_empty()
            && Api::<k8s_openapi::api::discovery::v1::EndpointSlice>::namespaced(
                client, &namespace
            )
            .list(&selector)
            .await?
            .items
            .is_empty(),
        "owned resources remain after parent finalization"
    );
    println!(
        "{}",
        serde_json::json!({
            "event": "scenario_complete", "scenario": scenario.name(), "mode": "deployed-operator",
            "set_uid": uid, "cohort": cohort, "resources_absent": true
        })
    );
    Ok(())
}

#[derive(PartialEq, Eq)]
enum CandidateAccess {
    NoListener,
    CatchingUp,
    ReadOnly,
}

async fn candidate_access(
    cohort: &kuberic_operator::FrozenCohort,
    access: CandidateAccess,
) -> Result<()> {
    // Bypass the disabled Service. Native access can change without an FM reply.
    let candidate = format!(
        "{}:{}",
        cohort.bindings[0].ip, cohort.allocation.spec.client_port
    );
    if access == CandidateAccess::NoListener {
        let connection = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::TcpStream::connect(&candidate),
        )
        .await
        .context("candidate listener probe timed out")?;
        ensure!(
            connection.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused),
            "candidate did not refuse the connection during GetLSN"
        );
        return Ok(());
    }
    let read = application(&candidate, "read").await?;
    let write = application(&candidate, "write-more").await?;
    let after = application(&candidate, "read").await?;
    let readable = read.starts_with("OK role=Primary epoch=1:8589934595 read=Granted ")
        && read.trim_end().ends_with("value=acknowledged");
    ensure!(
        match access {
            CandidateAccess::NoListener => unreachable!(),
            CandidateAccess::CatchingUp =>
                read.trim() == "ERR NotPrimary" && write.trim() == "ERR NotPrimary" && after == read,
            CandidateAccess::ReadOnly =>
                readable
                    && read.contains("write=ReconfigurationPending ")
                    && write.trim() == "ERR NotPrimary"
                    && after == read,
        },
        "unexpected candidate access: {read:?}; {write:?}; {after:?}"
    );
    println!(
        "{}",
        serde_json::json!({
            "event":"candidate_access", "set_uid":cohort.allocation.resource_uid,
            "read":read, "write":write, "after":after,
        })
    );
    Ok(())
}

async fn await_host_restoration(
    client: &Client,
    namespace: &str,
    cycle: usize,
    uid: &str,
) -> Result<()> {
    let maps: Api<ConfigMap> = Api::namespaced(client.clone(), namespace);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(receipt) = maps.get_opt(&format!("host-restored-{cycle}")).await? {
            ensure!(
                receipt
                    .data
                    .as_ref()
                    .and_then(|data| data.get("setUid"))
                    .map(String::as_str)
                    == Some(uid),
                "host restoration evidence changed cohort"
            );
            return Ok(());
        }

        ensure!(
            Instant::now() < deadline,
            "host did not verify physical restoration"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn switchover(
    sets: &Api<KubericSet>,
    services: &Api<Service>,
    client: &Client,
    original: &KubericSet,
    endpoint: &str,
    target_index: usize,
    next_write: usize,
) -> Result<KubericSet> {
    let name = original.name_any();
    let uid = original.uid().context("switchover parent UID")?;
    let before = original.status.as_ref().context("original status")?;
    let cohort = before.cohort().context("switchover cohort")?;
    let old_endpoint = before
        .service_endpoint
        .as_ref()
        .context("old Primary endpoint")?;
    let target = &cohort.allocation.nodes[target_index].node_id;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let state: serde_json::Value =
            serde_json::from_str(&application(endpoint, "state").await?)?;
        let last = state["provider"]["last"].as_i64().context("provider LSN")?;
        if state["peers"].as_array().is_some_and(|peers| {
            peers.len() == 2
                && peers
                    .iter()
                    .all(|peer| peer["applied"].as_i64().is_some_and(|lsn| lsn >= last))
        }) {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "switchover peers did not catch up: {state}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    loop {
        let current = sets.get(&name).await?;
        ensure!(
            current.uid().as_deref() == Some(&uid)
                && current.status.as_ref().is_some_and(|status| status.phase
                    == ControllerPhase::Serving
                    && status.primary_node_id == before.primary_node_id
                    && status.configuration_epoch == before.configuration_epoch
                    && status.target_primary_node_id == before.target_primary_node_id),
            "switchover request raced changed authority: {current:?}"
        );
        let patch = serde_json::json!({
            "metadata": {"uid": uid, "resourceVersion": current.resource_version()},
            "status": {"targetPrimaryNodeId": target}
        });
        match sets
            .patch_status(&name, &PatchParams::default(), &Patch::Merge(patch))
            .await
        {
            Ok(_) => break,
            Err(kube::Error::Api(error)) if error.code == 409 => {
                ensure!(
                    Instant::now() < deadline,
                    "switchover request conflicts exceeded deadline"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let current = sets.get(&name).await?;
        let status = current.status.as_ref().context("switchover status")?;
        ensure!(
            current.uid().as_deref() == Some(&uid)
                && status.cohort().as_ref() == Some(&cohort)
                && status.phase != ControllerPhase::Blocked,
            "deployed switchover blocked or changed authority: {current:?}"
        );
        if status.phase == ControllerPhase::Serving
            && status.primary_node_id.as_ref() == Some(target)
            && status.target_primary_node_id.as_ref() == Some(target)
            && status.switchover.as_ref().is_some_and(|swap| {
                swap.completed
                    && Some(swap.previous_configuration_epoch) == before.configuration_epoch
                    && Some(swap.configuration_epoch) == status.configuration_epoch
            })
        {
            let service = services.get(&resources::write_service_name(&name)).await?;
            ensure!(
                service
                    .spec
                    .as_ref()
                    .and_then(|spec| spec.selector.as_ref())
                    .and_then(|selector| selector.get(resources::POD_UID))
                    == Some(&cohort.bindings[target_index].pod_uid),
                "Service selected the wrong switchover Pod UID"
            );
            let rejected = application(old_endpoint, "write 9999").await?;
            ensure!(
                rejected.contains("NotPrimary"),
                "old writer remained writable: {rejected}"
            );
            wait_for_service(endpoint).await?;
            let preserved = application(endpoint, "read").await?;
            ensure!(
                preserved.contains(&format!("committed={} ", next_write - 1)),
                "handoff lost data: {preserved}"
            );
            let written = application(endpoint, &format!("write {next_write}")).await?;
            let continued = application(endpoint, "read").await?;
            ensure!(
                written.starts_with("OK")
                    && continued.contains(&format!("committed={next_write} ")),
                "switched Service did not continue writes: {written}; {continued}"
            );
            let pods: Api<Pod> = Api::namespaced(client.clone(), &cohort.allocation.namespace);
            for (node, binding) in cohort.allocation.nodes.iter().zip(&cohort.bindings) {
                let pod = pods.get(&node.pod_name).await?;
                ensure!(
                    pod.uid().as_deref() == Some(&binding.pod_uid)
                        && pod.metadata.deletion_timestamp.is_none()
                        && pod
                            .status
                            .as_ref()
                            .is_some_and(|status| status.phase.as_deref() == Some("Running")
                                && status
                                    .container_statuses
                                    .as_ref()
                                    .is_some_and(|containers| !containers.is_empty()
                                        && containers.iter().all(|container| container
                                            .restart_count
                                            == 0
                                            && container
                                                .state
                                                .as_ref()
                                                .is_some_and(|state| state.running.is_some())))),
                    "switchover changed an original Pod lifetime: {pod:?}"
                );
            }
            println!(
                "{}",
                serde_json::json!({
                    "event": "switchover_complete", "set_uid": uid, "cohort": cohort,
                    "primary_node_id": target, "data_preserved": true,
                    "configuration_epoch": status.configuration_epoch,
                    "old_writer_revoked": true, "original_nodes_unchanged": true
                })
            );
            return Ok(current);
        }
        ensure!(
            Instant::now() < deadline,
            "deployed switchover deadline: {current:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn recover_after_handoff(
    sets: &Api<KubericSet>,
    services: &Api<Service>,
    client: &Client,
    original: &KubericSet,
    endpoint: &str,
    step: (usize, usize, usize),
) -> Result<KubericSet> {
    let (cycle, victim, next_write) = step;
    let before = original
        .status
        .as_ref()
        .context("completed handoff status")?;
    let cohort = before.cohort().context("completed handoff cohort")?;
    let primary_loss =
        before.primary_node_id.as_ref() == Some(&cohort.allocation.nodes[victim].node_id);
    let primary = if primary_loss {
        (0..3)
            .find(|node| *node != victim)
            .context("surviving candidate")?
    } else {
        cohort
            .allocation
            .nodes
            .iter()
            .position(|node| Some(&node.node_id) == before.primary_node_id.as_ref())
            .context("current Primary")?
    };
    let namespace = &cohort.allocation.namespace;
    let uid = original.uid().context("original KubericSet UID")?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let state: serde_json::Value =
            serde_json::from_str(&application(endpoint, "state").await?)?;
        let last = state["provider"]["last"].as_i64().context("provider LSN")?;
        if state["peers"].as_array().is_some_and(|peers| {
            peers.len() == 2
                && peers
                    .iter()
                    .all(|peer| peer["applied"].as_i64().is_some_and(|lsn| lsn >= last))
        }) {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "post-handoff peers did not apply: {state}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    println!(
        "{}",
        serde_json::json!({
            "event": "application_fault_ready", "set_uid": uid, "cohort": cohort,
            "cycle": cycle, "victim": victim, "primary_loss": primary_loss,
            "configuration_epoch": before.configuration_epoch,
            "primary_endpoint": before.service_endpoint,
        })
    );
    let deadline = Instant::now() + Duration::from_secs(180);
    let current = loop {
        let current = sets.get(&original.name_any()).await?;
        let status = current
            .status
            .as_ref()
            .context("post-handoff repair status")?;
        ensure!(
            current.uid().as_deref() == Some(&uid)
                && status.allocation.as_ref() == Some(&cohort.allocation)
                && status.phase != ControllerPhase::Blocked,
            "post-handoff recovery lost original authority: {current:?}"
        );
        if status.phase == ControllerPhase::Serving
            && status.configuration_epoch > before.configuration_epoch
            && status.primary_node_id.as_ref() == Some(&cohort.allocation.nodes[primary].node_id)
        {
            break current;
        }
        ensure!(
            Instant::now() < deadline,
            "post-handoff repair timed out: {current:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let status = current.status.as_ref().context("repaired status")?;
    let repaired = status.cohort().context("post-handoff pair bindings")?;
    ensure!(
        repaired.bindings[victim].pod_uid != cohort.bindings[victim].pod_uid
            && repaired.bindings[victim].config_map_uid != cohort.bindings[victim].config_map_uid
            && (0..3)
                .filter(|i| *i != victim)
                .all(|i| repaired.bindings[i] == cohort.bindings[i]),
        "handoff repair did not replace exactly the failed pair"
    );
    println!(
        "{}",
        serde_json::json!({
            "event":"repair_complete", "set_uid":uid, "cohort":repaired, "cycle":cycle, "victim":victim
        })
    );
    await_host_restoration(client, namespace, cycle, &uid).await?;
    let service = services
        .get(&resources::write_service_name(&original.name_any()))
        .await?;
    ensure!(
        service
            .spec
            .as_ref()
            .and_then(|spec| spec.selector.as_ref())
            .and_then(|selector| selector.get(resources::POD_UID))
            == Some(&cohort.bindings[primary].pod_uid)
            && (status.service_endpoint == before.service_endpoint) != primary_loss
            && status.target_primary_node_id == status.primary_node_id,
        "post-handoff repair published the wrong Primary"
    );
    wait_for_service(endpoint).await?;
    let preserved = application(endpoint, "read").await?;
    ensure!(
        preserved.contains(&format!("committed={} ", next_write - 1)),
        "repair lost writes: {preserved}"
    );
    let written = application(endpoint, &format!("write {next_write}")).await?;
    ensure!(
        written.starts_with("OK") && written.contains(&format!("committed={next_write} ")),
        "repair stopped writes: {written}"
    );
    println!(
        "{}",
        serde_json::json!({
            "event": if primary_loss { "primary_app_failover" } else { "secondary_app_repair" },
            "set_uid": uid, "cohort": repaired, "cycle": cycle,
            "primary_node_id": cohort.allocation.nodes[primary].node_id,
            "data_preserved": true, "writes_continued": true, "pair_replaced": true,
        })
    );
    Ok(current)
}
