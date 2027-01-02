use std::{collections::BTreeMap, path::Path};

use anyhow::{ensure, Context, Result};
use k8s_openapi::api::core::v1::{ConfigMap, Pod, PodSpec, Service};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use kube::{api::ObjectMeta, ResourceExt};
use kuberic_fm::Phase;

use crate::{
    authority::AuthorityView,
    resources::{self, DEPLOYMENT, NODE_ID, POD_UID, SET_UID, SPEC},
    Allocation, Binding, CommittedSwitchover, ControllerPhase, FmObservation, FrozenCohort,
    KubericSet, KubericSetStatus, NodeAllocation, ProcessObservation, Settings, TeardownStage,
};

#[derive(Clone, Debug)]
pub struct Observation {
    pub pair_exit: Option<crate::PairExit>,
    pub set: KubericSet,
    pub pods: Vec<Option<Pod>>,
    pub config_maps: Vec<Option<ConfigMap>>,
    pub node_access: Box<crate::access::AccessObservation>,
    pub service: Option<Service>,
    pub fm_service: Option<Box<Service>>,
    pub fm_endpoints: Option<Box<EndpointSlice>>,
    pub fm_foreign_endpoints: bool,
    pub fm_listener: Option<std::net::SocketAddrV4>,
    pub fm: Option<FmObservation>,
    pub processes: Option<ProcessObservation>,
    pub fm_allocation: Option<Allocation>,
    pub process_allocation: Option<Allocation>,
    pub now_unix_ms: u64,
    pub fm_holder_id: String,
    pub owner_scope: Option<crate::NativeOwner>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    PairEvent(Box<kuberic_fm::PairEvent>),
    BindPair(Box<kuberic_fm::PairReplacement>),
    AddFinalizer,
    RemoveFinalizer,
    Allocate,
    FenceProjection(crate::ProjectionTarget),
    CreateConfigMap(usize),
    CreateService,
    CreateFmService,
    CreateFmEndpointSlice,
    CreatePod(usize),
    CreateNodeAccess(crate::access::AccessKind),
    LabelPod(usize),
    Freeze(Vec<Binding>),
    StartFm(FrozenCohort),
    RecoverFm(Box<kuberic_fm::Recovery>),
    ConfigureNode(usize),
    RetainCleanupReport(usize),
    ReleaseCleanupReport(usize),
    Route(BTreeMap<String, String>),
    Status(Box<KubericSetStatus>),
    AwaitBootstrap,
    BeginTeardown {
        cohort: FrozenCohort,
        service_uid: String,
    },
    AdvanceTeardown(TeardownStage),
    ShutdownFm(FrozenCohort),
    Switchover {
        cohort: FrozenCohort,
        target_node_id: String,
        previous_configuration_epoch: i64,
    },
    ExecuteSwitchover(CommittedSwitchover),
    Native(Box<kuberic_fm::NativeProposal>),
    JoinFm(FrozenCohort),
    DeletePod(usize),
    DeleteConfigMap(usize),
    DeleteNodeAccess(crate::access::AccessKind),
    DeleteService,
    DeleteFmService,
    DeleteFmEndpointSlice,
    Wait,
    Blocked(String),
}

pub(crate) use kuberic_api::component;

fn allocation_template(set: &KubericSet, settings: &Settings) -> Result<Allocation> {
    let name = set.name_any();
    ensure!(
        !name.is_empty() && name.len() <= 40,
        "KubericSet name must have at most 40 characters"
    );
    ensure!(component(&name), "invalid KubericSet name");
    ensure!(
        settings.fm.discovery()?.is_none(),
        "bootstrap seeds cannot prebind an FM discovery Service"
    );
    let fm = kuberic_fm::Identity {
        id: settings.fm.id.clone(),
        instance: settings.fm.instance,
    };
    let mut node_id = u128::from_le_bytes(fm.native().map_err(anyhow::Error::msg)?.id);
    let allocation = Allocation {
        resource_uid: set.uid().context("KubericSet has no UID")?,
        resource_name: name.clone(),
        namespace: settings.namespace.clone(),
        generation: set
            .metadata
            .generation
            .context("KubericSet has no generation")?,
        deployment: uuid::Uuid::from_u128(1).to_string(),
        partition: uuid::Uuid::from_u128(2).to_string(),
        fm: settings.fm.clone(),
        spec: set.spec.clone(),
        nodes: (1..=3)
            .map(|id| {
                node_id = node_id.wrapping_add(1);
                if node_id == 0 {
                    node_id = 1;
                }
                NodeAllocation {
                    node_id: format!("{node_id:x}"),
                    replica_id: id * 10,
                    pod_name: format!("{name}-node-{id}"),
                    config_map_name: format!("{name}-node-{id}"),
                }
            })
            .collect(),
    };
    validate_allocation(set, &allocation, settings, true)?;
    Ok(allocation)
}

pub(crate) fn new_allocation(set: &KubericSet, settings: &Settings) -> Result<Allocation> {
    let mut allocation = allocation_template(set, settings)?;
    allocation.deployment = uuid::Uuid::new_v4().to_string();
    allocation.partition = uuid::Uuid::new_v4().to_string();
    for node in &mut allocation.nodes {
        node.node_id = uuid::Uuid::new_v4().simple().to_string();
    }
    validate_allocation(set, &allocation, settings, true)?;
    Ok(allocation)
}

pub(crate) fn validate_allocation(
    set: &KubericSet,
    allocation: &Allocation,
    settings: &Settings,
    check_desired: bool,
) -> Result<()> {
    ensure!(
        set.namespace().as_deref() == Some(settings.namespace.as_str())
            && component(&settings.namespace),
        "KubericSet is outside the installation namespace"
    );
    ensure!(
        allocation.resource_uid == set.uid().context("KubericSet has no UID")?
            && component(&allocation.resource_uid)
            && allocation.resource_name == set.name_any()
            && allocation.namespace == settings.namespace,
        "allocation changed its Kubernetes resource identity"
    );
    if check_desired {
        // API deletion advances generation without changing the accepted spec.
        ensure!(
            (set.metadata.deletion_timestamp.is_some()
                || allocation.generation
                    == set
                        .metadata
                        .generation
                        .context("KubericSet has no generation")?)
                && allocation.spec == set.spec
                && allocation.fm.same_seed(&settings.fm),
            "resource spec/generation or native FM authority changed; replacement and rolling upgrade are unsupported"
        );
    }
    ensure!(
        allocation.spec.replicas == 3
            && !allocation.spec.image.is_empty()
            && allocation.spec.image.len() <= 1024
            && allocation.spec.client_port != 0
            && Path::new(&allocation.spec.package_path).is_absolute(),
        "only a fresh volatile 3/2 service with explicit image, package and ports is supported"
    );
    ensure!(
        (100..=600_000).contains(&settings.teardown_timeout_ms),
        "invalid teardown timeout"
    );
    for (name, value) in [("TargetReplicaSetSize", "3"), ("MinReplicaSetSize", "2")] {
        ensure!(
            allocation
                .spec
                .parameters
                .get(name)
                .is_none_or(|actual| actual == value),
            "unsupported {name}"
        );
    }
    ensure!(
        allocation.nodes.len() == 3,
        "allocation must contain three original nodes"
    );
    for (index, node) in allocation.nodes.iter().enumerate() {
        ensure!(
            node.pod_name == format!("{}-node-{}", set.name_any(), index + 1)
                && node.config_map_name == node.pod_name
                && node.replica_id == i64::try_from(index + 1)? * 10,
            "allocation changed original node slots"
        );
    }
    allocation.fm.discovery()?;
    let mut validation = allocation.clone();
    if validation.fm.address.is_none() {
        // The preflight cohort already uses synthetic Pod bindings; no endpoint is persisted.
        validation.fm.address = Some("127.0.0.1:19000".into());
        validation.fm.service_uid = Some("validation".into());
    }
    let cohort = FrozenCohort {
        allocation: validation,
        bindings: (0..3)
            .map(|index| Binding {
                pod_uid: format!("validation-{index}"),
                config_map_uid: format!("validation-map-{index}"),
                ip: format!("127.0.0.{}", index + 2),
                control_port: settings.node_port,
                pair: crate::pairs::initial(allocation, index),
            })
            .collect(),
    };
    cohort.fm_config()?;
    for index in 0..3 {
        resources::runner_config(&cohort, index)?;
    }
    Ok(())
}

pub(crate) fn admitted(observation: &Observation, allocation: &Allocation) -> Result<()> {
    ensure!(
        observation
            .fm_allocation
            .as_ref()
            .is_some_and(|reserved| allocation.matches_reservation(reserved)),
        "native FM backend has no original allocation admission; status cannot restore it"
    );
    ensure!(
        observation
            .process_allocation
            .as_ref()
            .is_some_and(|reserved| allocation.matches_reservation(reserved)),
        "process backend has no original allocation admission; cleanup ownership is unknown"
    );
    Ok(())
}

pub(crate) fn owned(metadata: &ObjectMeta, set: &KubericSet) -> bool {
    let Some(uid) = set.uid() else {
        return false;
    };
    metadata.owner_references.as_ref().is_some_and(|owners| {
        owners
            .iter()
            .filter(|owner| owner.controller == Some(true))
            .count()
            == 1
            && owners.iter().any(|owner| {
                owner.controller == Some(true)
                    && owner.uid == uid
                    && owner.name == set.name_any()
                    && owner.kind == "KubericSet"
                    && owner.api_version == "operator.kuberic.io/v1alpha2"
            })
    })
}

pub(crate) fn pod_spec_matches(actual: &PodSpec, expected: &PodSpec) -> bool {
    actual.restart_policy == expected.restart_policy
        && actual.automount_service_account_token == expected.automount_service_account_token
        && actual.service_account_name == expected.service_account_name
        && actual.containers.len() == expected.containers.len()
        && actual
            .containers
            .iter()
            .zip(&expected.containers)
            .all(|(actual, expected)| {
                actual.name == expected.name
                    && actual.image == expected.image
                    && actual.command == expected.command
                    && actual.args == expected.args
                    && actual.env == expected.env
                    && actual.volume_mounts == expected.volume_mounts
            })
        && match (&actual.volumes, &expected.volumes) {
            (Some(actual), Some(expected)) => {
                actual.len() == expected.len()
                    && expected.iter().all(|expected| {
                        actual.iter().any(|actual| {
                            actual.name == expected.name
                                && match (
                                    &expected.config_map,
                                    &expected.empty_dir,
                                    &expected.projected,
                                ) {
                                    (Some(expected), None, None) => {
                                        actual.empty_dir.is_none()
                                            && actual.projected.is_none()
                                            && actual.config_map.as_ref().is_some_and(|actual| {
                                                actual.name == expected.name
                                                    && actual.items == expected.items
                                                    && actual.optional != Some(true)
                                            })
                                    }
                                    (None, Some(expected), None) => {
                                        actual.config_map.is_none()
                                            && actual.projected.is_none()
                                            && actual.empty_dir.as_ref() == Some(expected)
                                    }
                                    (None, None, Some(expected)) => {
                                        actual.config_map.is_none()
                                            && actual.empty_dir.is_none()
                                            && actual.projected.as_ref() == Some(expected)
                                    }
                                    _ => false,
                                }
                        })
                    })
            }
            _ => false,
        }
}

pub(crate) fn metadata(
    metadata: &ObjectMeta,
    set: &KubericSet,
    allocation: &Allocation,
    allow_deleting: bool,
) -> Result<()> {
    ensure!(
        owned(metadata, set),
        "resource name collides with foreign ownership"
    );
    ensure!(
        (allow_deleting || metadata.deletion_timestamp.is_none())
            && metadata.labels.as_ref().is_some_and(|labels| {
                labels.get(SET_UID) == Some(&allocation.resource_uid)
                    && labels.get(DEPLOYMENT) == Some(&allocation.deployment)
            })
            && metadata
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.get(SPEC))
                == Some(&serde_json::to_string(&allocation.spec)?),
        "owned resource is deleting or its frozen metadata changed"
    );
    Ok(())
}

pub(crate) fn validate_service(
    set: &KubericSet,
    allocation: &Allocation,
    service: &Service,
) -> Result<()> {
    metadata(&service.metadata, set, allocation, false)?;
    let expected = resources::service(set, allocation)?;
    let spec = service.spec.as_ref().context("owned Service has no spec")?;
    ensure!(
        spec.ports == expected.spec.context("missing desired Service spec")?.ports
            && spec.type_.as_deref() == Some("ClusterIP"),
        "client Service ports changed"
    );
    Ok(())
}

pub fn evaluate(observation: &Observation, settings: &Settings) -> Plan {
    match evaluate_inner(observation, settings) {
        Ok(plan) => plan,
        Err(error) => Plan::Blocked(format!("{error:#}")),
    }
}

fn evaluate_inner(observation: &Observation, settings: &Settings) -> Result<Plan> {
    let set = &observation.set;
    ensure!(
        observation.pods.len() == 3 && observation.config_maps.len() == 3,
        "incomplete resource observation"
    );
    if set
        .status
        .as_ref()
        .is_some_and(|status| status.allocation.is_some() || status.native_authority.is_some())
    {
        AuthorityView::new(set)?;
        if let Some(plan) = crate::projection::plan(observation)? {
            return Ok(plan);
        }
        if let Some(plan) = crate::pairs::plan(observation, settings)? {
            return Ok(plan);
        }
    }
    if set.metadata.deletion_timestamp.is_some() {
        return crate::teardown::evaluate(observation, settings);
    }
    bootstrap(observation, settings)
}

pub(crate) fn bootstrap(observation: &Observation, settings: &Settings) -> Result<Plan> {
    let set = &observation.set;
    let deleting = set.metadata.deletion_timestamp.is_some();
    if let Some(status) = &set.status {
        if status.phase == ControllerPhase::Blocked {
            return Ok(Plan::Blocked(
                status
                    .reason
                    .clone()
                    .context("blocked status has no reason")?,
            ));
        }
        ensure!(
            status.teardown.is_none() && (deleting || status.bootstrap_wait.is_none()),
            "retained teardown cannot return to bootstrap"
        );
    }
    if !set
        .finalizers()
        .iter()
        .any(|finalizer| finalizer == resources::FINALIZER)
    {
        ensure!(
            set.status
                .as_ref()
                .and_then(|status| status.allocation.as_ref())
                .is_none(),
            "owned finalizer disappeared after allocation"
        );
        allocation_template(set, settings)?;
        return Ok(Plan::AddFinalizer);
    }
    let Some(allocation) = set
        .status
        .as_ref()
        .and_then(|status| status.allocation.as_ref())
    else {
        ensure!(
            observation.pods.iter().all(Option::is_none)
                && observation.config_maps.iter().all(Option::is_none)
                && observation.service.is_none()
                && observation.fm_service.is_none()
                && observation.fm_endpoints.is_none()
                && observation.node_access.present().next().is_none()
                && !observation.fm_foreign_endpoints
                && observation.fm.is_none(),
            "existing resources or FM session have no accepted allocation; adoption is unsupported"
        );
        if let Some(draft) = &observation.fm_allocation {
            validate_allocation(set, draft, settings, true)?;
            ensure!(
                observation
                    .process_allocation
                    .as_ref()
                    .is_none_or(|allocation| allocation == draft),
                "backends retained different fresh allocation drafts"
            );
        } else {
            ensure!(
                observation.process_allocation.is_none(),
                "native FM draft is unavailable; a process backend cannot restore it"
            );
            allocation_template(set, settings)?;
        }
        return Ok(Plan::Allocate);
    };
    validate_allocation(set, allocation, settings, !deleting)?;
    admitted(observation, allocation)?;
    let authority = AuthorityView::new(set)?;
    ensure!(
        set.status
            .as_ref()
            .and_then(|status| status.native_authority.as_ref())
            .is_some_and(|native| native.owner.holder_id == observation.fm_holder_id),
        "original native owner fence is unavailable; takeover is unsupported"
    );
    let status = set.status.as_ref().context("missing accepted status")?;
    let cohort = status.cohort();
    let launch_slot = status
        .pending_launch()
        .and_then(|r| allocation.nodes.iter().position(|n| n.node_id == r.node_id));
    let recovery = if observation.fm.is_none() && authority.projection().completed.is_some() {
        Some(kuberic_api::restart_recovery(set)?)
    } else {
        None
    };
    let removed = recovery.as_ref().and_then(kuberic_fm::Recovery::exited);
    let cleanup_slot = removed
        .filter(|_| status.cleanup_binding().is_some())
        .and_then(|exit| {
            allocation
                .nodes
                .iter()
                .position(|n| n.node_id == exit.placement.identity.id)
        });
    if let Some(cohort) = &cohort {
        if let Some(nodes) = crate::teardown::process_nodes(observation, cohort)? {
            ensure!(
                nodes
                    .iter()
                    .all(|node| matches!(node.outcome, crate::CleanupState::Pending)),
                "owned process exited outside retained teardown"
            );
        }
    }
    if let Some(report) = &observation.fm {
        ensure!(
            cohort.as_ref() == Some(&report.cohort),
            "FM report belongs to a different frozen cohort"
        );
        report.primary_index()?;
        ensure!(
            report.status.phase != Phase::ControlUnknown && report.status.error.is_none(),
            "native FM control uncertainty: {}",
            report
                .status
                .error
                .as_deref()
                .unwrap_or("unknown native authority")
        );
    }
    for (index, pod) in observation.pods.iter().enumerate() {
        if cleanup_slot == Some(index) {
            continue;
        }
        if let Some(pod) = pod {
            metadata(&pod.metadata, set, allocation, false)?;
            let desired = resources::pod(set, allocation, index)?;
            let actual = pod.spec.as_ref().context("owned Pod has no spec")?;
            let expected = desired.spec.as_ref().context("missing desired Pod spec")?;
            ensure!(
                pod_spec_matches(actual, expected)
                    && pod.labels().get(NODE_ID) == Some(&allocation.nodes[index].node_id)
                    && pod.status.as_ref().is_none_or(|status| {
                        (removed.is_some_and(|r| {
                            r.placement.identity.id == allocation.nodes[index].node_id
                        }) || !matches!(status.phase.as_deref(), Some("Failed" | "Succeeded")))
                            && status.container_statuses.as_ref().is_none_or(|containers| {
                                containers
                                    .iter()
                                    .all(|container| container.restart_count == 0)
                            })
                    }),
                "original Pod spec, process lifetime or node identity changed"
            );
        }
    }
    for (index, map) in observation.config_maps.iter().enumerate() {
        let Some(map) = map else { continue };
        if cleanup_slot == Some(index) {
            continue;
        }
        metadata(&map.metadata, set, allocation, false)?;
        ensure!(
            map.binary_data.as_ref().is_none_or(BTreeMap::is_empty),
            "unexpected binary node configuration"
        );
    }
    if let Some(service) = &observation.service {
        validate_service(set, allocation, service)?;
    }
    if let Some(cohort) = &cohort {
        ensure!(cohort.bindings.len() == 3, "incomplete frozen Pod bindings");
        for (index, binding) in cohort.bindings.iter().enumerate() {
            if cleanup_slot == Some(index) {
                let exit = crate::pairs::cleanup_exit(
                    set,
                    cohort,
                    index,
                    observation.pods[index].as_ref(),
                    observation.config_maps[index].as_ref(),
                )?;
                ensure!(
                    observation.pair_exit.as_ref() == Some(&exit),
                    "missing committed pair exit"
                );
                continue;
            }
            let pod = observation.pods[index]
                .as_ref()
                .context("original Pod is missing; replacement is unsupported")?;
            let map = observation.config_maps[index]
                .as_ref()
                .context("original ConfigMap is missing")?;
            ensure!(
                component(&binding.pod_uid)
                    && component(&binding.config_map_uid)
                    && pod.uid().as_deref() == Some(&binding.pod_uid)
                    && map.uid().as_deref() == Some(&binding.config_map_uid)
                    && pod
                        .status
                        .as_ref()
                        .and_then(|status| status.pod_ip.as_deref())
                        == Some(&binding.ip)
                    && pod.labels().get(POD_UID) == Some(&binding.pod_uid),
                "original Pod/ConfigMap UID or Pod IP changed"
            );
            if launch_slot == Some(index) {
                let previous = status
                    .vacated_binding()
                    .context("missing launch predecessor")?;
                ensure!(
                    pod.annotations().get(resources::REPLACES) == Some(&previous.pod_uid)
                        && map.annotations().get(resources::REPLACES) == Some(&previous.pod_uid),
                    "pending launch changed the retired binding"
                );
            }
        }
        cohort.fm_config()?;
    } else {
        ensure!(
            observation.fm.is_none(),
            "FM started before Pod bindings were accepted"
        );
        for map in observation.config_maps.iter().flatten() {
            ensure!(
                map.data.as_ref().is_none_or(BTreeMap::is_empty) && map.immutable != Some(true),
                "node configuration was published before exact Pod binding"
            );
        }
    }
    if let Some(plan) = crate::discovery::plan(observation)? {
        return Ok(plan);
    }
    if let Some(plan) = crate::access::provision(observation)? {
        return Ok(plan);
    }
    if cleanup_slot.is_none() {
        if let Some(index) = observation.config_maps.iter().position(Option::is_none) {
            return Ok(Plan::CreateConfigMap(index));
        }
        if observation.service.is_none() {
            return Ok(Plan::CreateService);
        }
        if let Some(index) = observation.pods.iter().position(Option::is_none) {
            return Ok(Plan::CreatePod(index));
        }
    }
    let Some(cohort) = cohort else {
        for (index, pod) in observation.pods.iter().enumerate() {
            let pod = pod.as_ref().context("missing Pod")?;
            let uid = pod.uid().context("Pod has no UID")?;
            ensure!(component(&uid), "invalid Pod UID");
            if pod.labels().get(POD_UID) != Some(&uid) {
                return Ok(Plan::LabelPod(index));
            }
        }
        let mut bindings = Vec::new();
        for (pod, map) in observation.pods.iter().zip(&observation.config_maps) {
            let pod = pod.as_ref().context("missing Pod")?;
            let Some(ip) = pod
                .status
                .as_ref()
                .and_then(|status| status.pod_ip.as_ref())
            else {
                return Ok(Plan::Wait);
            };
            bindings.push(Binding {
                pod_uid: pod.uid().context("Pod has no UID")?,
                config_map_uid: map
                    .as_ref()
                    .context("missing ConfigMap")?
                    .uid()
                    .context("ConfigMap has no UID")?,
                ip: ip.clone(),
                control_port: settings.node_port,
                pair: crate::pairs::initial(allocation, bindings.len()),
            });
        }
        FrozenCohort {
            allocation: allocation.clone(),
            bindings: bindings.clone(),
        }
        .fm_config()?;
        return Ok(Plan::Freeze(bindings));
    };
    for (index, pod) in observation.pods.iter().enumerate() {
        if cleanup_slot == Some(index) {
            continue;
        }
        let pod = pod.as_ref().context("missing original Pod")?;
        if !pod
            .finalizers()
            .iter()
            .any(|value| value == crate::processes::FINALIZER)
        {
            let map = observation.config_maps[index]
                .as_ref()
                .context("missing original ConfigMap")?;
            ensure!(
                pod.metadata.deletion_timestamp.is_none()
                    && map.immutable != Some(true)
                    && map.data.as_ref().is_none_or(BTreeMap::is_empty),
                "original cleanup retention disappeared after node configuration publication"
            );
            return Ok(Plan::RetainCleanupReport(index));
        }
    }
    let Some(report) = &observation.fm else {
        if let Some(recovery) = recovery {
            let owner = &status
                .native_authority
                .as_ref()
                .context("missing owner")?
                .owner;
            ensure!(
                kuberic_api::successor_of(owner, &allocation.fm)
                    && status.service_endpoint.is_none()
                    && matches!(
                        status.phase,
                        ControllerPhase::Configuring | ControllerPhase::Recovering
                    ),
                "recovery requires a committed fenced successor"
            );
            for (index, map) in observation.config_maps.iter().enumerate() {
                if cleanup_slot == Some(index) {
                    continue;
                }
                let map = map.as_ref().context("missing recovery configuration")?;
                ensure!(
                    resources::matches_config(map, &cohort, index)?
                        || (launch_slot == Some(index)
                            && map.immutable != Some(true)
                            && map.data.as_ref().is_none_or(BTreeMap::is_empty)),
                    "changed recovery configuration"
                );
                let pod = observation.pods[index]
                    .as_ref()
                    .context("missing survivor")?;
                if let Some(removed) = recovery
                    .exited()
                    .filter(|r| r.placement.identity.id == allocation.nodes[index].node_id)
                {
                    let exit = crate::processes::PodProcesses::confirmed_removal(
                        pod, &cohort, status, removed,
                    )?;
                    ensure!(
                        observation.pair_exit.as_ref() == Some(&exit),
                        "process owner lost removal evidence"
                    );
                    continue;
                }
                ensure!(
                    pod.status
                        .as_ref()
                        .is_some_and(|s| s.phase.as_deref() == Some("Running")
                            && s.container_statuses.as_ref().is_some_and(|cs| cs.len() == 1
                                && cs[0].restart_count == 0
                                && cs[0]
                                    .state
                                    .as_ref()
                                    .is_some_and(|state| state.running.is_some()))),
                    "recovery requires live containers for every survivor"
                );
            }
            let disabled = resources::disabled_selector(set)?;
            if !crate::projection::routing_matches(observation, &disabled)? {
                return Ok(Plan::Route(disabled));
            }
            if status.phase == ControllerPhase::Configuring {
                let mut next = status.clone();
                next.phase = ControllerPhase::Recovering;
                return Ok(Plan::Status(Box::new(next)));
            }
            return Ok(Plan::RecoverFm(Box::new(recovery)));
        }
        ensure!(
            authority.projection().completed.is_none()
                && matches!(
                    authority.projection().accepted,
                    Some(kuberic_fm::AcceptedIntent::Bootstrap)
                ),
            "completed authority cannot initialize a fresh native session"
        );
        return Ok(Plan::StartFm(cohort));
    };
    if (launch_slot.is_some() || status.pending_node_up().is_some())
        && report.status.phase == Phase::Recovering
    {
        ensure!(
            status.phase == ControllerPhase::Recovering && report.native_work.is_none(),
            "unexpected native work before replacement launch"
        );
        return Ok(Plan::Wait);
    }
    for (index, map) in observation.config_maps.iter().enumerate() {
        let map = map.as_ref().context("missing ConfigMap")?;
        if resources::matches_config(map, &cohort, index)? {
            continue;
        }
        ensure!(
            map.data.as_ref().is_none_or(BTreeMap::is_empty) && map.immutable != Some(true),
            "frozen node configuration changed"
        );
        return Ok(Plan::ConfigureNode(index));
    }
    if let Some(retired) = status.pending_launch().or_else(|| status.pending_node_up()) {
        let index = allocation
            .nodes
            .iter()
            .position(|n| n.node_id == retired.node_id)
            .context("missing replacement slot")?;
        let pair = report
            .status
            .pair_replacement
            .as_ref()
            .context("missing launch assignment")?;
        ensure!(
            report.status.phase == Phase::Restoring
                && report.status.configuration_epoch == status.configuration_epoch
                && pair.replacement == cohort.fm_config()?.nodes[index]
                && crate::projection::routing_matches(
                    observation,
                    &resources::disabled_selector(set)?
                )?,
            "unconfirmed replacement launch"
        );
        if status.pending_node_up().is_some() && status.phase == ControllerPhase::Restoring {
            return Ok(native_work_plan(observation)?.unwrap_or(Plan::Wait));
        }
        ensure!(
            report.native_work.is_none() && report.status.bootstrapped_nodes == 2,
            "native work preceded bootstrap authorization"
        );
        let mut next = status.clone();
        let retired = next.pair_retirement.as_mut().unwrap();
        retired.launch_pending = false;
        retired.node_up_pending = true;
        next.phase = ControllerPhase::Restoring;
        return Ok(Plan::Status(Box::new(next)));
    }
    if report.status.phase == Phase::Recovering {
        ensure!(
            status.phase == ControllerPhase::Recovering && !report.joined,
            "lost recovery session"
        );
        if let Some(work) = &report.native_work {
            ensure!(
                work.is_replayed_admission() && !deleting && status.service_endpoint.is_none(),
                "unexpected work during recovery"
            );
            let replay = kuberic_api::restart_recovery(set)?;
            ensure!(
                work.after().completed.as_ref() == Some(&replay.expected)
                    && (replay.pending_admission.as_deref() == Some(work.before())
                        || authority.projection() == work.after()),
                "admission result no longer matches recovery authority"
            );
            let disabled = resources::disabled_selector(set)?;
            if !crate::projection::routing_matches(observation, &disabled)? {
                return Ok(Plan::Route(disabled));
            }
            return native_work_plan(observation)?.context("missing replayed admission");
        }
        return Ok(Plan::Wait);
    }
    if let Some(plan) = native_work_plan(observation)? {
        return Ok(plan);
    }
    if let Some(intent) = status
        .switchover
        .as_ref()
        .filter(|intent| !intent.completed)
    {
        let authority = AuthorityView::handoff(set, report)?;
        let observed = report
            .status
            .switchover
            .as_ref()
            .map(crate::SwitchoverStatus::from);
        if let Some(observed) = observed
            .as_ref()
            .filter(|observed| observed.configuration_epoch == intent.configuration_epoch)
        {
            let mut pending = observed.clone();
            pending.completed = false;
            ensure!(
                &pending == intent,
                "native handoff differs from accepted parent authority"
            );
            if observed.completed {
                ensure!(
                    report.status.configuration_epoch == Some(intent.configuration_epoch)
                        && report.status.primary_node_id == intent.target_node_id
                        && report.status.phase == Phase::Serving,
                    "native handoff completion contradicts its final configuration"
                );
                anyhow::bail!("native handoff completion lost its retained acceptance proposal");
            }
        } else {
            ensure!(
                report.status.phase == Phase::Serving
                    && report.status.configuration_epoch
                        == Some(intent.previous_configuration_epoch)
                    && report.status.primary_node_id == intent.source_node_id
                    && observed.as_ref().is_none_or(|previous| {
                        previous.completed
                            && previous.configuration_epoch < intent.configuration_epoch
                    })
                    && !report.joined,
                "accepted handoff has no matching original native baseline"
            );
            return Ok(Plan::ExecuteSwitchover(authority.effect()?));
        }
    }
    if let Some(swap) = &report.status.switchover {
        if let Some(accepted) = &status.switchover {
            if accepted.configuration_epoch == swap.configuration_epoch {
                ensure!(
                    accepted.source_node_id == swap.source_node_id
                        && accepted.target_node_id == swap.target_node_id
                        && accepted.previous_configuration_epoch
                            == swap.previous_configuration_epoch
                        && (!accepted.completed || swap.completed),
                    "switchover status differs from original native authority"
                );
            } else {
                ensure!(
                    accepted.completed
                        && accepted.configuration_epoch < swap.configuration_epoch
                        && status.configuration_epoch == Some(swap.previous_configuration_epoch),
                    "switchover status has a stale or uncompleted operation"
                );
            }
        }
        let observed_completion = status.switchover.as_ref().is_some_and(|accepted| {
            accepted.configuration_epoch == swap.configuration_epoch && accepted.completed
        });
        if !swap.completed || !observed_completion {
            ensure!(
                status.target_primary_node_id.as_ref() == Some(&swap.target_node_id),
                "accepted switchover cannot be cancelled or retargeted before completion is observed"
            );
        }
    }
    if let Some(target) = status.target_primary_node_id.as_ref().filter(|target| {
        Some(*target) != status.primary_node_id.as_ref()
            && *target != &report.status.primary_node_id
            && report.status.switchover.as_ref().is_none_or(|swap| {
                swap.completed
                    && status.switchover.as_ref().is_some_and(|accepted| {
                        accepted.configuration_epoch == swap.configuration_epoch
                            && accepted.completed
                    })
            })
    }) {
        ensure!(
            report.status.phase == Phase::Serving
                && status.configuration_epoch == report.status.configuration_epoch
                && cohort
                    .allocation
                    .nodes
                    .iter()
                    .any(|node| &node.node_id == target),
            "switchover requires Serving membership and an original Secondary target"
        );
        let disabled = resources::disabled_selector(set)?;
        if !crate::projection::routing_matches(observation, &disabled)? {
            return Ok(Plan::Route(disabled));
        }
        if status.phase != ControllerPhase::Switching || status.service_endpoint.is_some() {
            let mut next = status.clone();
            next.phase = ControllerPhase::Switching;
            next.service_endpoint = None;
            return Ok(Plan::Status(Box::new(next)));
        }
        ensure!(
            !deleting,
            "unaccepted switchover cannot start during deletion"
        );
        return Ok(Plan::Switchover {
            cohort,
            target_node_id: target.clone(),
            previous_configuration_epoch: report
                .status
                .configuration_epoch
                .context("missing completed handoff baseline")?,
        });
    }
    ensure!(
        report.status.switchover.is_some() || status.switchover.is_none(),
        "switchover status has no original native owner"
    );
    let serving = matches!(report.status.phase, Phase::Serving | Phase::Restoring);
    ensure!(
        !serving
            || report
                .status
                .service_endpoint
                .as_ref()
                .is_some_and(|endpoint| !endpoint.is_empty()),
        "serving FM report has no native service endpoint"
    );
    ensure!(
        report.status.completed_configuration.as_ref() == authority.projection().completed.as_ref(),
        "native completed membership has no matched committed authority"
    );
    let publish = serving && !deleting && status.failed_replacement.is_none();
    let primary = report.primary_index()?;
    let selector = if publish {
        BTreeMap::from([
            (SET_UID.into(), allocation.resource_uid.clone()),
            (DEPLOYMENT.into(), allocation.deployment.clone()),
            (NODE_ID.into(), allocation.nodes[primary].node_id.clone()),
            (POD_UID.into(), cohort.bindings[primary].pod_uid.clone()),
        ])
    } else {
        resources::disabled_selector(set)?
    };
    if !crate::projection::routing_matches(observation, &selector)? {
        return Ok(Plan::Route(selector));
    }
    let mut next = status.clone();
    next.phase = if deleting {
        ControllerPhase::Stopping
    } else {
        match report.status.phase {
            Phase::Serving => ControllerPhase::Serving,
            Phase::Reconfiguring => ControllerPhase::Reconfiguring,
            Phase::Switching => ControllerPhase::Switching,
            Phase::Restoring => ControllerPhase::Restoring,
            Phase::Deleting | Phase::AwaitingNodeShutdown => ControllerPhase::Stopping,
            Phase::Stopped => ControllerPhase::Stopped,
            _ => ControllerPhase::Starting,
        }
    };
    next.service_endpoint = report.status.service_endpoint.clone().filter(|_| publish);
    next.reason = None;
    if &next != status {
        return Ok(Plan::Status(Box::new(next)));
    }
    Ok(Plan::Wait)
}

pub(crate) fn native_work_plan(observation: &Observation) -> Result<Option<Plan>> {
    let Some(report) = &observation.fm else {
        return Ok(None);
    };
    let Some(proposal) = &report.native_work else {
        return Ok(None);
    };
    ensure!(
        report.status.error.is_none() && !report.joined,
        "original native work owner is unavailable"
    );
    let authority = AuthorityView::new(&observation.set)?;
    #[cfg(feature = "kind-faults")]
    if observation.set.status.as_ref().is_some_and(|s| {
        s.native_authority
            .as_ref()
            .is_some_and(|a| a.owner.generation == 1)
    }) {
        let cut = std::env::var("KUBERIC_TEST_HOLD_BOOTSTRAP").unwrap_or_default();
        let pending = observation
            .set
            .status
            .as_ref()
            .unwrap()
            .pending_node_up()
            .is_some();
        let retry = proposal
            .before()
            .repair
            .as_ref()
            .is_some_and(|r| r.idle_removed == Some(true));
        if (pending && !retry && proposal.is_replacement_node_up() && cut == "node-up")
            || (proposal.completes_replacement_bootstrap()
                && ((pending && retry && cut == "replica-up")
                    || (!pending && !retry && cut == "lost-reply")
                    || (!pending && retry && cut == "lost-retry-reply")))
        {
            eprintln!("holding fresh replacement {cut} before acceptance");
            return Ok(Some(Plan::Wait));
        }
    }
    #[cfg(feature = "kind-faults")]
    if proposal.starts_repair_build()
        && observation
            .set
            .status
            .as_ref()
            .and_then(|s| s.native_authority.as_ref())
            .is_some_and(|a| a.owner.generation == 1)
        && proposal
            .status()
            .pair_replacement
            .as_ref()
            .is_some_and(|pair| {
                std::env::var("KUBERIC_TEST_HOLD_BEFORE_BUILD")
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    == Some(pair.replacement.identity.instance)
            })
    {
        eprintln!("holding first repair AddReplica before dispatch");
        return Ok(Some(Plan::Wait));
    }
    #[cfg(feature = "kind-faults")]
    if observation.pair_exit.is_none()
        && proposal.supersedable_idle_work()
        && proposal.before().repair.as_ref().is_some_and(|r| {
            r.idle_removed.is_none() && r.predecessor.configuration_epoch == 0x1_0000_0002
        })
    {
        let stage = if proposal.is_observation() {
            "queued"
        } else {
            "ready"
        };
        if std::env::var("KUBERIC_TEST_IDLE_HOLD").as_deref() == Ok(stage)
            && (proposal.is_observation() || proposal.after().accepted.is_some())
        {
            eprintln!("holding repair Idle: {stage}");
            return Ok(Some(Plan::Wait));
        }
    }
    if let Some(mut status) = authority.native_status(proposal, observation)? {
        if let Some(removed) = proposal.loss_replay() {
            let exit = observation
                .pair_exit
                .as_ref()
                .context("missing pair exit")?;
            let retired = status
                .pair_retirement
                .as_mut()
                .context("missing pair retirement")?;
            retired.container_id.clone_from(&exit.container_id);
            if exit.container_id.is_some() {
                retired.removal_replay = Some(kuberic_api::RemovalReplay {
                    replication_endpoint: removed.replication_endpoint.clone(),
                    service_endpoint: removed.service_endpoint.clone(),
                    host_pid: removed.termination.host_pid,
                    application_pid: removed.termination.application_pid,
                });
            }
        }
        return Ok(Some(Plan::Status(Box::new(status))));
    }
    let canonical = authority.projection();
    #[cfg(feature = "kind-faults")]
    if std::env::var_os("KUBERIC_TEST_HOLD_FIRST_PROMOTION").is_some()
        && canonical == proposal.after()
        && matches!(
            proposal.pair_event(),
            Some(kuberic_fm::PairEvent::Terminated(_))
        )
        && matches!(
            canonical.accepted,
            Some(kuberic_fm::AcceptedIntent::Loss {
                configuration_epoch: 0x2_0000_0003,
                candidate_node_id: Some(_),
            })
        )
    {
        eprintln!("holding first promotion before dispatch");
        return Ok(Some(Plan::Wait));
    }
    #[cfg(feature = "kind-faults")]
    if std::env::var_os("KUBERIC_TEST_HOLD_REDIRECT").is_some()
        && canonical == proposal.after()
        && matches!(
            (&proposal.before().accepted, &canonical.accepted),
            (Some(kuberic_fm::AcceptedIntent::Loss { candidate_node_id: Some(first), .. }),
             Some(kuberic_fm::AcceptedIntent::Loss { candidate_node_id: Some(next), .. })) if first != next
        )
        && !std::path::Path::new("/tmp/kuberic-redirect.release").try_exists()?
    {
        return Ok(Some(Plan::Wait));
    }
    #[cfg(feature = "kind-faults")]
    if matches!(
        proposal.pair_event(),
        Some(kuberic_fm::PairEvent::RetireIdle { .. })
    ) && canonical == proposal.after()
        && std::env::var_os("KUBERIC_TEST_HOLD_BEFORE_REMOVE").is_some()
    {
        // A held provider read has only eight seconds for exit detection,
        // operator restart and successor cancellation. Avoid a host round trip.
        if std::env::var("KUBERIC_TEST_IDLE_HOLD").as_deref() == Ok("copy") {
            eprintln!("exiting after committed retirement before RemoveReplica");
            std::process::exit(1);
        }
        eprintln!("holding committed retirement before RemoveReplica");
        return Ok(Some(Plan::Wait));
    }
    let must_withdraw = observation.set.metadata.deletion_timestamp.is_some()
        || matches!(
            canonical.accepted,
            Some(kuberic_fm::AcceptedIntent::Switchover { .. })
        )
        || (matches!(
            canonical.accepted,
            Some(kuberic_fm::AcceptedIntent::Loss { .. })
        ) && canonical.repair.as_ref().is_some_and(|repair| {
            canonical
                .completed
                .as_ref()
                .is_some_and(|completed| repair.node_id == completed.primary_node_id)
        }));
    if must_withdraw {
        let disabled = resources::disabled_selector(&observation.set)?;
        if !crate::projection::routing_matches(observation, &disabled)? {
            return Ok(Some(Plan::Route(disabled)));
        }
    }
    Ok(Some(Plan::Native(Box::new(proposal.clone()))))
}
