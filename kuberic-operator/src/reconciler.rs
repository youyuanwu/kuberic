use std::{
    collections::BTreeMap,
    fmt,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{ensure, Context, Result};
use k8s_openapi::api::core::v1::{ConfigMap, Pod, Service};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use kube::{
    api::{DeleteParams, ListParams, ObjectMeta, PostParams, Preconditions},
    Api, Client, ResourceExt,
};

use crate::{
    authority::AuthorityView,
    plan::{new_allocation, owned},
    resources::{self, POD_UID},
    BootstrapWait, ControllerPhase, FmApi, KubericSet, KubericSetStatus, NativeAuthority,
    Observation, Plan, ProcessApi, ProjectionTarget, Settings, Teardown, TeardownStage,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReconcileOutcome {
    pub changed: bool,
    pub blocked: Option<String>,
    /// Kubernetes object absence only; never a process-cleanup receipt.
    pub resource_absent: bool,
}

/// No effect was applied; callers may retry with a fresh observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaleObservation {
    Resources,
    Premise,
    Owner,
    Projection,
}

impl fmt::Display for StaleObservation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Resources => {
                "observation changed before effect; reobserve instead of applying stale authority"
            }
            Self::Premise => "reconciliation premise changed before effect",
            Self::Owner => {
                "native authority belongs to another owner; stale workers have no effect rights"
            }
            Self::Projection => "child projection belongs to different or newer authority",
        })
    }
}

impl std::error::Error for StaleObservation {}

pub struct Reconciler {
    settings: Settings,
    sets: Api<KubericSet>,
    pods: Api<Pod>,
    maps: Api<ConfigMap>,
    services: Api<Service>,
    endpoints: Api<EndpointSlice>,
    access: crate::access::AccessApi,
    fm: Arc<dyn FmApi>,
    processes: Arc<dyn ProcessApi>,
    clock: Arc<dyn Fn() -> Result<u64> + Send + Sync>,
}

impl Reconciler {
    pub fn new(
        client: Client,
        settings: Settings,
        fm: Arc<dyn FmApi>,
        processes: Arc<dyn ProcessApi>,
    ) -> Result<Self> {
        ensure!(
            !settings.namespace.is_empty(),
            "installation namespace is required"
        );
        Ok(Self {
            sets: Api::namespaced(client.clone(), &settings.namespace),
            pods: Api::namespaced(client.clone(), &settings.namespace),
            maps: Api::namespaced(client.clone(), &settings.namespace),
            services: Api::namespaced(client.clone(), &settings.namespace),
            endpoints: Api::namespaced(client.clone(), &settings.namespace),
            access: crate::access::AccessApi::new(client, &settings.namespace),
            settings,
            fm,
            processes,
            clock: Arc::new(|| {
                Ok(u64::try_from(
                    SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
                )?)
            }),
        })
    }

    pub fn with_clock(mut self, clock: impl Fn() -> Result<u64> + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    pub async fn observe(&self, name: &str) -> Result<Observation> {
        let set = self.sets.get(name).await?;
        self.observe_set(set).await
    }

    /// Only a new, unpinned backend may claim a healthy pair cohort.
    /// No listener or local process evidence is admitted until this CAS wins.
    pub async fn claim_healthy(
        &self,
        set: &KubericSet,
        predecessor: &crate::NativeOwner,
    ) -> Result<()> {
        self.claim_recovery(set, predecessor, Default::default())
            .await
    }

    pub(crate) async fn claim_recovery(
        &self,
        set: &KubericSet,
        predecessor: &crate::NativeOwner,
        policy: crate::runtime::RepairRecoveryPolicy,
    ) -> Result<()> {
        ensure!(
            self.sets.get(&set.name_any()).await? == *set,
            StaleObservation::Resources
        );
        let recovery = kuberic_api::restart_recovery(set)?;
        let mut next = set.status.clone().context("missing recovery status")?;
        let allocation = next
            .allocation
            .clone()
            .context("missing recovery allocation")?;
        crate::plan::validate_allocation(set, &allocation, &self.settings, true)?;
        if recovery.repairing() {
            ensure!(
                policy.allows(&recovery),
                "restart at this repair stage is disabled"
            );
        }
        if let Some(exit) = recovery.exited() {
            let retired = next
                .pair_retirement
                .as_ref()
                .context("missing retirement")?;
            let index = allocation
                .nodes
                .iter()
                .position(|n| n.node_id == retired.node_id)
                .context("missing retired slot")?;
            let slot = &allocation.nodes[index];
            let cohort = next.cohort().context("missing cohort")?;
            if let Some(failed) = next
                .failed_replacement
                .as_ref()
                .filter(|f| f.cleanup_started)
            {
                if failed.vacated {
                    let previous = resources::incarnation_config_map_name(
                        &slot.config_map_name,
                        cohort.bindings[index].pair.node_instance,
                    );
                    ensure!(
                        self.maps.get_opt(&previous).await?.is_none(),
                        "vacated Idle ConfigMap still exists"
                    );
                }
                let map = resources::config_map_name(set, index, &slot.config_map_name)?;
                let pod = self.pods.get_opt(&slot.pod_name).await?;
                let map = self.maps.get_opt(&map).await?;
                crate::pairs::cleanup_exit(set, &cohort, index, pod.as_ref(), map.as_ref())?;
            } else {
                let pod = self.pods.get(&slot.pod_name).await?;
                crate::plan::metadata(&pod.metadata, set, &allocation, false)?;
                crate::processes::PodProcesses::confirmed_removal(&pod, &cohort, &next, exit)?;
            }
        }
        let native = next
            .native_authority
            .as_mut()
            .context("missing recovery authority")?;
        ensure!(
            self.fm.allocation().await?.is_none()
                && self.processes.allocation().await?.is_none()
                && self
                    .fm
                    .owner_scope(&allocation.resource_uid, None)
                    .await
                    .is_none()
                && set.finalizers().iter().any(|f| f == resources::FINALIZER)
                && allocation.fm.discovery()?.is_some()
                && predecessor.instance == allocation.fm.instance
                && predecessor.generation == allocation.fm.generation
                && predecessor.holder_id != self.fm.holder_id(),
            "invalid or already occupied FM recovery scope"
        );
        let successor = crate::NativeOwner {
            holder_id: self.fm.holder_id(),
            instance: predecessor
                .instance
                .checked_add(1)
                .context("FM instance exhausted")?,
            generation: predecessor
                .generation
                .checked_add(1)
                .context("FM generation exhausted")?,
        };
        if native.owner != successor {
            ensure!(
                &native.owner == predecessor
                    && if recovery.pending_removal.is_some() {
                        next.phase == ControllerPhase::Reconfiguring
                    } else if recovery.repairing() {
                        next.phase == ControllerPhase::Restoring
                    } else {
                        next.phase == ControllerPhase::Serving
                            && next
                                .service_endpoint
                                .as_ref()
                                .is_some_and(|e| !e.is_empty())
                    },
                StaleObservation::Owner
            );
            native.owner = successor.clone();
            next.phase = ControllerPhase::Configuring;
            next.service_endpoint = None;
            self.commit_authority(set, next).await?;
        } else {
            ensure!(
                next.phase == ControllerPhase::Configuring && next.service_endpoint.is_none(),
                StaleObservation::Owner
            );
        }
        self.fm.reserve(&allocation).await?;
        self.processes.reserve(&allocation).await?;
        ensure!(
            self.fm
                .owner_scope(&allocation.resource_uid, Some(&successor))
                .await
                .as_ref()
                == Some(&successor),
            StaleObservation::Owner
        );
        Ok(())
    }

    async fn observe_set(&self, set: KubericSet) -> Result<Observation> {
        let name = set.name_any();
        let uid = set.uid().context("KubericSet has no UID")?;
        let owner_scope = self
            .fm
            .owner_scope(
                &uid,
                set.status
                    .as_ref()
                    .and_then(|status| status.native_authority.as_ref())
                    .map(|native| &native.owner),
            )
            .await;
        let discovery_name = crate::discovery::name(&name);
        let mut slices = self
            .endpoints
            .list(
                &ListParams::default()
                    .labels(&format!("kubernetes.io/service-name={discovery_name}")),
            )
            .await?
            .items;
        let fm_foreign_endpoints = slices
            .iter()
            .any(|slice| slice.name_any() != discovery_name);
        let fm_endpoints = if let Some(index) = slices
            .iter()
            .position(|slice| slice.name_any() == discovery_name)
        {
            Some(slices.swap_remove(index))
        } else {
            self.endpoints.get_opt(&discovery_name).await?
        };
        let mut pods = Vec::new();
        let mut config_maps = Vec::new();
        for index in 0..3 {
            let pod_name = format!("{name}-node-{}", index + 1);
            let map_name = resources::config_map_name(&set, index, &pod_name)?;
            pods.push(self.pods.get_opt(&pod_name).await?);
            config_maps.push(self.maps.get_opt(&map_name).await?);
        }
        let processes = if let Some(cohort) = set.status.as_ref().and_then(KubericSetStatus::cohort)
        {
            self.processes.observe(&cohort).await?
        } else {
            None
        };
        let node_access = self.access.observe(&name).await?;
        Ok(Observation {
            pair_exit: self.processes.pair_exit().await?,
            set,
            pods,
            config_maps,
            node_access,
            service: self
                .services
                .get_opt(&resources::write_service_name(&name))
                .await?,
            fm_service: self
                .services
                .get_opt(&crate::discovery::name(&name))
                .await?
                .map(Box::new),
            fm_endpoints: fm_endpoints.map(Box::new),
            fm_foreign_endpoints,
            fm_listener: self.fm.listener_address().await?,
            fm: self.fm.observe().await?,
            processes,
            fm_allocation: self.fm.allocation().await?,
            process_allocation: self.processes.allocation().await?,
            now_unix_ms: (self.clock)()?,
            fm_holder_id: self.fm.holder_id(),
            owner_scope,
        })
    }

    async fn current(&self, observation: &Observation) -> Result<Observation> {
        let current = self.observe(&observation.set.name_any()).await?;
        ensure!(
            current.set.uid() == observation.set.uid()
                && current.set.resource_version() == observation.set.resource_version()
                && current
                    .pods
                    .iter()
                    .zip(&observation.pods)
                    .all(|(current, old)| {
                        current
                            .as_ref()
                            .map(|object| (object.uid(), object.resource_version()))
                            == old
                                .as_ref()
                                .map(|object| (object.uid(), object.resource_version()))
                    })
                && current
                    .config_maps
                    .iter()
                    .zip(&observation.config_maps)
                    .all(|(current, old)| {
                        current
                            .as_ref()
                            .map(|object| (object.uid(), object.resource_version()))
                            == old
                                .as_ref()
                                .map(|object| (object.uid(), object.resource_version()))
                    })
                && current
                    .service
                    .as_ref()
                    .map(|object| (object.uid(), object.resource_version()))
                    == observation
                        .service
                        .as_ref()
                        .map(|object| (object.uid(), object.resource_version()))
                && current
                    .fm_service
                    .as_ref()
                    .map(|object| (object.uid(), object.resource_version()))
                    == observation
                        .fm_service
                        .as_ref()
                        .map(|object| (object.uid(), object.resource_version()))
                && current
                    .fm_endpoints
                    .as_ref()
                    .map(|object| (object.uid(), object.resource_version()))
                    == observation
                        .fm_endpoints
                        .as_ref()
                        .map(|object| (object.uid(), object.resource_version()))
                && current.fm_listener == observation.fm_listener
                && current.node_access == observation.node_access
                && current.fm_foreign_endpoints == observation.fm_foreign_endpoints
                && current.owner_scope == observation.owner_scope,
            StaleObservation::Resources
        );
        Ok(current)
    }

    async fn require_owner(&self, set: &KubericSet) -> Result<()> {
        self.require_scope(set).await?;
        if self.fm.allocation().await?.is_some() {
            if let Some(native) = set
                .status
                .as_ref()
                .and_then(|status| status.native_authority.as_ref())
            {
                let allocation = set
                    .status
                    .as_ref()
                    .and_then(|status| status.allocation.as_ref())
                    .context("owner fence has no allocation")?;
                ensure!(
                    native.owner.holder_id == self.fm.holder_id()
                        && ((native.owner.instance == allocation.fm.instance
                            && native.owner.generation == allocation.fm.generation)
                            || kuberic_api::successor_of(&native.owner, &allocation.fm)),
                    StaleObservation::Owner
                );
            }
        }
        Ok(())
    }

    async fn require_scope(&self, set: &KubericSet) -> Result<()> {
        if let Some(native) = set
            .status
            .as_ref()
            .and_then(|status| status.native_authority.as_ref())
        {
            ensure!(
                self.fm
                    .owner_scope(&set.uid().context("KubericSet has no UID")?, None)
                    .await
                    .as_ref()
                    == Some(&native.owner),
                StaleObservation::Owner
            );
        }
        Ok(())
    }

    async fn require_projection_writer(&self, set: &KubericSet) -> Result<()> {
        self.require_scope(set).await?;
        ensure!(
            set.status
                .as_ref()
                .and_then(|status| status.native_authority.as_ref())
                .is_some_and(|native| native.owner.holder_id == self.fm.holder_id()),
            StaleObservation::Owner
        );
        Ok(())
    }

    async fn status(&self, set: &KubericSet, status: KubericSetStatus) -> Result<()> {
        let mut next = set.clone();
        next.status = Some(status);
        if next.status.as_ref().is_some_and(|status| {
            status.native_authority.is_some() && status.phase != ControllerPhase::Blocked
        }) {
            AuthorityView::new(&next)?;
        }
        self.sets
            .replace_status(&set.name_any(), &PostParams::default(), &next)
            .await?;
        Ok(())
    }

    async fn commit_authority(&self, set: &KubericSet, status: KubericSetStatus) -> Result<()> {
        match self.status(set, status.clone()).await {
            Ok(()) => Ok(()),
            Err(error) => {
                if matches!(error.downcast_ref::<kube::Error>(), Some(kube::Error::Api(response)) if response.code == 409)
                {
                    return Err(error);
                }
                let current = self.sets.get(&set.name_any()).await.with_context(|| {
                    format!("resolving ambiguous native authority acceptance: {error:#}")
                })?;
                ensure!(
                    current.uid() == set.uid() && current.status.as_ref() == Some(&status),
                    error.context(
                        "ambiguous native write did not confirm the exact accepted authority"
                    )
                );
                Ok(())
            }
        }
    }

    pub async fn reconcile(&self, name: &str) -> Result<ReconcileOutcome> {
        self.reconcile_for(name, None).await
    }

    pub async fn reconcile_uid(&self, name: &str, uid: &str) -> Result<ReconcileOutcome> {
        self.reconcile_for(name, Some(uid)).await
    }

    async fn reconcile_for(&self, name: &str, uid: Option<&str>) -> Result<ReconcileOutcome> {
        let Some(set) = self.sets.get_opt(name).await? else {
            return Ok(ReconcileOutcome {
                changed: false,
                blocked: None,
                resource_absent: true,
            });
        };
        ensure!(
            uid.is_none_or(|uid| set.uid().as_deref() == Some(uid)),
            StaleObservation::Resources
        );
        let observation = self.observe_set(set).await?;
        let plan = crate::evaluate(&observation, &self.settings);
        self.apply(&observation, plan).await
    }

    pub async fn apply(&self, observation: &Observation, plan: Plan) -> Result<ReconcileOutcome> {
        // Bound both runtime and direct library callers' async frames.
        Box::pin(self.apply_inner(observation, plan)).await
    }

    async fn apply_inner(&self, observation: &Observation, plan: Plan) -> Result<ReconcileOutcome> {
        if matches!(plan, Plan::FenceProjection(_)) {
            self.require_projection_writer(&observation.set).await?;
        } else {
            self.require_owner(&observation.set).await?;
        }
        if let Plan::Blocked(reason) = plan {
            return self.block(observation, reason).await;
        }
        if matches!(plan, Plan::Wait) {
            return Ok(ReconcileOutcome {
                changed: false,
                blocked: None,
                resource_absent: false,
            });
        }
        let current = self.current(observation).await?;
        if matches!(plan, Plan::FenceProjection(_)) {
            self.require_projection_writer(&current.set).await?;
        } else {
            self.require_owner(&current.set).await?;
            crate::projection::require_current(&current)?;
        }
        ensure!(
            crate::evaluate(&current, &self.settings) == plan,
            StaleObservation::Premise
        );
        let set = &current.set;
        let accepted = set.status.as_ref().cloned().unwrap_or_default();
        let allocation = accepted.allocation.as_ref();
        match plan {
            Plan::PairEvent(event) => {
                let cohort = accepted.cohort().context("missing pair cohort")?;
                self.fm.pair_event(&cohort, *event).await?;
            }
            Plan::BindPair(assignment) => {
                let cohort = accepted.cohort().context("missing replacement binding")?;
                self.fm.bind_pair(&cohort, &assignment).await?;
                self.processes.bind_pair(&cohort, &assignment).await?;
            }
            Plan::FenceProjection(target) => {
                Box::pin(self.fence_projection(&current, target)).await?;
            }
            Plan::AddFinalizer | Plan::RemoveFinalizer => {
                let mut next = set.clone();
                let finalizers = next.metadata.finalizers.get_or_insert_default();
                if matches!(plan, Plan::AddFinalizer) {
                    if !finalizers
                        .iter()
                        .any(|finalizer| finalizer == resources::FINALIZER)
                    {
                        finalizers.push(resources::FINALIZER.into());
                    }
                } else {
                    finalizers.retain(|finalizer| finalizer != resources::FINALIZER);
                }
                self.sets
                    .replace(&set.name_any(), &PostParams::default(), &next)
                    .await?;
            }
            Plan::Allocate => {
                let draft = match current.fm_allocation.as_ref() {
                    Some(draft) => draft.clone(),
                    None => new_allocation(set, &self.settings)?,
                };
                self.fm.reserve(&draft).await?;
                self.processes.reserve(&draft).await?;
                self.status(
                    set,
                    KubericSetStatus {
                        native_authority: Some(NativeAuthority::initial(
                            self.fm.holder_id(),
                            &draft,
                        )),
                        allocation: Some(draft),
                        ..KubericSetStatus::default()
                    },
                )
                .await?;
            }
            Plan::CreateConfigMap(index) => {
                self.maps
                    .create(
                        &PostParams::default(),
                        &resources::config_map(
                            set,
                            allocation.context("missing allocation")?,
                            index,
                        )?,
                    )
                    .await?;
            }
            Plan::CreateService => {
                self.services
                    .create(
                        &PostParams::default(),
                        &resources::service(set, allocation.context("missing allocation")?)?,
                    )
                    .await?;
            }
            Plan::CreateFmService => {
                self.services
                    .create(
                        &PostParams::default(),
                        &crate::discovery::service(set, allocation.context("missing allocation")?)?,
                    )
                    .await?;
            }
            Plan::CreateFmEndpointSlice => {
                self.endpoints
                    .create(
                        &PostParams::default(),
                        &crate::discovery::endpoint_slice(
                            set,
                            allocation.context("missing allocation")?,
                            current
                                .fm_listener
                                .context("original FM listener is unavailable")?,
                        )?,
                    )
                    .await?;
            }
            Plan::CreatePod(index) => {
                self.pods
                    .create(
                        &PostParams::default(),
                        &resources::pod(set, allocation.context("missing allocation")?, index)?,
                    )
                    .await?;
            }
            Plan::CreateNodeAccess(kind) => {
                self.access
                    .create(
                        kind,
                        set,
                        allocation.context("missing Node access allocation")?,
                    )
                    .await?;
            }
            Plan::LabelPod(index) => {
                let mut pod = current
                    .pods
                    .get(index)
                    .and_then(Option::as_ref)
                    .context("missing original Pod")?
                    .clone();
                let uid = pod.uid().context("Pod has no UID")?;
                pod.metadata
                    .labels
                    .get_or_insert_default()
                    .insert(POD_UID.into(), uid);
                self.pods
                    .replace(&pod.name_any(), &PostParams::default(), &pod)
                    .await?;
            }
            Plan::RetainCleanupReport(index) | Plan::ReleaseCleanupReport(index) => {
                let mut pod = current
                    .pods
                    .get(index)
                    .and_then(Option::as_ref)
                    .context("missing original cleanup-report Pod")?
                    .clone();
                let finalizers = pod.metadata.finalizers.get_or_insert_default();
                if matches!(plan, Plan::RetainCleanupReport(_)) {
                    finalizers.push(crate::processes::FINALIZER.into());
                } else {
                    finalizers.retain(|value| value != crate::processes::FINALIZER);
                }
                self.pods
                    .replace(&pod.name_any(), &PostParams::default(), &pod)
                    .await?;
            }
            Plan::Freeze(bindings) => {
                let mut next = accepted;
                next.bindings = Some(bindings);
                next.phase = if set.metadata.deletion_timestamp.is_some() {
                    ControllerPhase::Stopping
                } else {
                    ControllerPhase::Configuring
                };
                self.status(set, next).await?;
            }
            Plan::StartFm(cohort) => {
                self.fm.start(&cohort).await?;
            }
            Plan::RecoverFm(recovery) => {
                let cohort = accepted.cohort().context("missing recovery bindings")?;
                let owner = &accepted
                    .native_authority
                    .as_ref()
                    .context("missing recovery owner")?
                    .owner;
                self.fm.recover(&cohort, owner, *recovery).await?;
            }
            Plan::ConfigureNode(index) => {
                let cohort = accepted.cohort().context("missing frozen cohort")?;
                let mut map = current
                    .config_maps
                    .get(index)
                    .and_then(Option::as_ref)
                    .context("missing original ConfigMap")?
                    .clone();
                map.data = Some(BTreeMap::from([(
                    "node.json".into(),
                    serde_json::to_string(&resources::runner_config(&cohort, index)?)?,
                )]));
                map.immutable = Some(true);
                self.maps
                    .replace(&map.name_any(), &PostParams::default(), &map)
                    .await?;
            }
            Plan::Route(selector) => {
                let mut service = current.service.context("missing owned Service")?;
                crate::projection::stamp_epoch(
                    &mut service.metadata,
                    set.status
                        .as_ref()
                        .and_then(|status| status.configuration_epoch),
                );
                service
                    .spec
                    .as_mut()
                    .context("Service has no spec")?
                    .selector = Some(selector);
                self.services
                    .replace(&service.name_any(), &PostParams::default(), &service)
                    .await?;
            }
            Plan::Status(status) => {
                if status.allocation != accepted.allocation
                    || status.pair_retirement != accepted.pair_retirement
                    || status.failed_replacement != accepted.failed_replacement
                    || status.bindings != accepted.bindings
                    || status.native_authority != accepted.native_authority
                    || status.primary_node_id != accepted.primary_node_id
                    || status.configuration_epoch != accepted.configuration_epoch
                    || status
                        .teardown
                        .as_ref()
                        .map(|teardown| &teardown.native_deleted)
                        != accepted
                            .teardown
                            .as_ref()
                            .map(|teardown| &teardown.native_deleted)
                {
                    self.commit_authority(set, *status).await?;
                } else {
                    self.status(set, *status).await?;
                }
            }
            Plan::AwaitBootstrap => {
                let mut next = accepted;
                next.phase = ControllerPhase::Stopping;
                next.service_endpoint = None;
                next.reason = None;
                next.bootstrap_wait = Some(BootstrapWait {
                    started_unix_ms: current.now_unix_ms,
                    deadline_unix_ms: current
                        .now_unix_ms
                        .checked_add(self.settings.teardown_timeout_ms)
                        .context("bootstrap completion deadline overflow")?,
                });
                self.status(set, next).await?;
            }
            Plan::BeginTeardown {
                cohort,
                service_uid,
            } => {
                let mut next = accepted;
                next.phase = ControllerPhase::Stopping;
                next.service_endpoint = None;
                next.reason = None;
                next.teardown = Some(Teardown {
                    cohort,
                    service_uid,
                    started_unix_ms: current.now_unix_ms,
                    deadline_unix_ms: current
                        .now_unix_ms
                        .checked_add(self.settings.teardown_timeout_ms)
                        .context("teardown deadline overflow")?,
                    stage: TeardownStage::NativeDeletion,
                    native_deleted: Default::default(),
                    cleanup_confirmed: Default::default(),
                });
                self.status(set, next).await?;
            }
            Plan::AdvanceTeardown(stage) => {
                let mut next = accepted;
                let teardown = next
                    .teardown
                    .as_mut()
                    .context("missing retained teardown")?;
                teardown.stage = stage;
                next.phase = if stage == TeardownStage::Complete {
                    ControllerPhase::Stopped
                } else {
                    ControllerPhase::Stopping
                };
                self.status(set, next).await?;
            }
            Plan::ShutdownFm(cohort) => self.fm.shutdown(&cohort).await?,
            Plan::Switchover {
                cohort,
                target_node_id,
                previous_configuration_epoch,
            } => {
                let intent = match self
                    .fm
                    .propose_switchover(&cohort, &target_node_id, previous_configuration_epoch)
                    .await
                {
                    Ok(intent) => intent,
                    Err(error) => {
                        if error.is::<StaleObservation>() {
                            return Err(error);
                        }
                        return self
                            .block(&current, format!("native switchover refused: {error:#}"))
                            .await;
                    }
                };
                let revalidated = self.current(&current).await?;
                ensure!(
                    matches!(
                        crate::evaluate(&revalidated, &self.settings),
                        Plan::Switchover { .. }
                    ),
                    StaleObservation::Premise
                );
                let report = revalidated
                    .fm
                    .as_ref()
                    .context("missing original native handoff evidence")?;
                let next = AuthorityView::handoff(&revalidated.set, report)?.accept(&intent)?;
                self.commit_authority(&revalidated.set, next).await?;
            }
            Plan::ExecuteSwitchover(committed) => {
                if let Err(error) = self.fm.accept_switchover(&committed).await {
                    if error.is::<StaleObservation>() {
                        return Err(error);
                    }
                    return self
                        .block(
                            &current,
                            format!("committed native switchover refused: {error:#}"),
                        )
                        .await;
                }
            }
            Plan::Native(proposal) => {
                if let Err(error) = self.fm.accept_native(&proposal).await {
                    if error.is::<StaleObservation>() {
                        return Err(error);
                    }
                    return self
                        .block(
                            &current,
                            format!("committed native execution failed: {error:#}"),
                        )
                        .await;
                }
            }
            Plan::JoinFm(cohort) => self.fm.join(&cohort).await?,
            Plan::DeletePod(index) => {
                let pod = current
                    .pods
                    .get(index)
                    .and_then(Option::as_ref)
                    .context("missing original Pod")?;
                self.pods
                    .delete(&pod.name_any(), &delete_params(&pod.metadata, true)?)
                    .await?;
            }
            Plan::DeleteConfigMap(index) => {
                let map = current
                    .config_maps
                    .get(index)
                    .and_then(Option::as_ref)
                    .context("missing original ConfigMap")?;
                self.maps
                    .delete(&map.name_any(), &delete_params(&map.metadata, false)?)
                    .await?;
            }
            Plan::DeleteNodeAccess(kind) => {
                let metadata = current
                    .node_access
                    .metadata(kind)
                    .context("missing Node access delete target")?;
                self.access
                    .delete(
                        kind,
                        metadata
                            .name
                            .as_deref()
                            .context("missing Node access name")?,
                        &delete_params(metadata, false)?,
                    )
                    .await?;
            }
            Plan::DeleteService => {
                let service = current
                    .service
                    .as_ref()
                    .context("missing original Service")?;
                self.services
                    .delete(
                        &service.name_any(),
                        &delete_params(&service.metadata, false)?,
                    )
                    .await?;
            }
            Plan::DeleteFmService => {
                let service = current
                    .fm_service
                    .as_ref()
                    .context("missing bound FM Service")?;
                self.services
                    .delete(
                        &service.name_any(),
                        &delete_params(&service.metadata, false)?,
                    )
                    .await?;
            }
            Plan::DeleteFmEndpointSlice => {
                let endpoints = current
                    .fm_endpoints
                    .as_ref()
                    .context("missing FM EndpointSlice")?;
                self.endpoints
                    .delete(
                        &endpoints.name_any(),
                        &delete_params(&endpoints.metadata, false)?,
                    )
                    .await?;
            }
            Plan::Wait | Plan::Blocked(_) => unreachable!("handled before effects"),
        }
        Ok(ReconcileOutcome {
            changed: true,
            blocked: None,
            resource_absent: false,
        })
    }

    async fn block(&self, observation: &Observation, reason: String) -> Result<ReconcileOutcome> {
        let current = self.current(observation).await?;
        self.require_owner(&current.set).await?;
        crate::projection::require_current(&current)?;
        let mut errors = Vec::new();
        if let Some(report) = &current.fm {
            if report.cohort.allocation.resource_uid
                == current.set.uid().context("KubericSet has no UID")?
                && current
                    .fm_allocation
                    .as_ref()
                    .is_some_and(|reserved| report.cohort.allocation.matches_reservation(reserved))
                && !report.joined
            {
                if let Err(error) = self.fm.invalidate(&report.cohort, &reason).await {
                    errors.push(format!("invalidating native FM: {error:#}"));
                }
            }
        }
        let failed_replacement = crate::pairs::failed_replacement(&current).filter(|_| {
            current
                .set
                .status
                .as_ref()
                .is_none_or(|s| s.failed_replacement.is_none())
        });
        let mut changed = false;
        if let Some(mut service) = current.service {
            let original_service = current
                .set
                .status
                .as_ref()
                .and_then(|status| status.teardown.as_ref())
                .is_none_or(|teardown| {
                    service.metadata.uid.as_deref() == Some(teardown.service_uid.as_str())
                });
            if owned(&service.metadata, &current.set) && original_service {
                let metadata = service.metadata.clone();
                if current
                    .set
                    .status
                    .as_ref()
                    .is_some_and(|status| status.native_authority.is_some())
                {
                    crate::projection::stamp_epoch(
                        &mut service.metadata,
                        current
                            .set
                            .status
                            .as_ref()
                            .and_then(|status| status.configuration_epoch),
                    );
                }
                let spec = service.spec.as_mut().context("Service has no spec")?;
                let disabled = resources::disabled_selector(&current.set)?;
                if spec.selector.as_ref() != Some(&disabled) || service.metadata != metadata {
                    spec.selector = Some(disabled);
                    match self
                        .services
                        .replace(&service.name_any(), &PostParams::default(), &service)
                        .await
                    {
                        Ok(_) => changed = true,
                        Err(error) => errors.push(format!("withdrawing client Service: {error}")),
                    }
                }
            }
        }
        let mut next = current.set.status.clone().unwrap_or_default();
        next.phase = ControllerPhase::Blocked;
        next.service_endpoint = None;
        next.reason = Some(reason.clone());
        if let Some(failed) = failed_replacement {
            let mut candidate = current.set.clone();
            next.failed_replacement = Some(Box::new(failed));
            candidate.status = Some(next.clone());
            if kuberic_api::validate_authority(&candidate).is_err() {
                next.failed_replacement = None;
            }
        }
        if current.set.status.as_ref() != Some(&next) {
            match self.status(&current.set, next).await {
                Ok(()) => changed = true,
                Err(error) => errors.push(format!("persisting blocked status: {error:#}")),
            }
        }
        ensure!(errors.is_empty(), "{}", errors.join("; "));
        Ok(ReconcileOutcome {
            changed,
            blocked: Some(reason),
            resource_absent: false,
        })
    }

    async fn fence_projection(
        &self,
        current: &Observation,
        target: ProjectionTarget,
    ) -> Result<()> {
        let owner = &current
            .set
            .status
            .as_ref()
            .and_then(|status| status.native_authority.as_ref())
            .context("missing committed projection owner")?
            .owner;
        let mut metadata = target.metadata(current)?.clone();
        crate::projection::stamp_owner(&mut metadata, owner);
        match target {
            ProjectionTarget::ClientService | ProjectionTarget::FmService => {
                let mut service = match target {
                    ProjectionTarget::ClientService => current
                        .service
                        .as_ref()
                        .context("missing client Service")?
                        .clone(),
                    _ => current
                        .fm_service
                        .as_deref()
                        .context("missing FM Service")?
                        .clone(),
                };
                service.metadata = metadata;
                if target == ProjectionTarget::ClientService
                    && current.set.status.as_ref().is_some_and(|status| {
                        status.phase == ControllerPhase::Configuring
                            && status.configuration_epoch.is_some()
                    })
                {
                    service
                        .spec
                        .as_mut()
                        .context("missing client service spec")?
                        .selector = Some(resources::disabled_selector(&current.set)?);
                }
                self.services
                    .replace(&service.name_any(), &PostParams::default(), &service)
                    .await?;
            }
            ProjectionTarget::Pod(index) => {
                let mut pod = current
                    .pods
                    .get(index)
                    .and_then(Option::as_ref)
                    .context("missing original Pod")?
                    .clone();
                pod.metadata = metadata;
                self.pods
                    .replace(&pod.name_any(), &PostParams::default(), &pod)
                    .await?;
            }
            ProjectionTarget::ConfigMap(index) => {
                let mut map = current
                    .config_maps
                    .get(index)
                    .and_then(Option::as_ref)
                    .context("missing original ConfigMap")?
                    .clone();
                map.metadata = metadata;
                self.maps
                    .replace(&map.name_any(), &PostParams::default(), &map)
                    .await?;
            }
            ProjectionTarget::FmEndpointSlice => {
                let mut endpoints = current
                    .fm_endpoints
                    .as_deref()
                    .context("missing FM EndpointSlice")?
                    .clone();
                endpoints.metadata = metadata;
                let allocation = current
                    .set
                    .status
                    .as_ref()
                    .and_then(|s| s.allocation.as_ref())
                    .context("missing discovery allocation")?;
                if kuberic_api::successor_of(owner, &allocation.fm) {
                    ensure!(
                        !current.fm_foreign_endpoints
                            && endpoints
                                .metadata
                                .annotations
                                .as_ref()
                                .and_then(|a| a.get(crate::discovery::SERVICE_UID))
                                == allocation.fm.service_uid.as_ref()
                            && current
                                .fm_service
                                .as_ref()
                                .and_then(|service| service.uid())
                                == allocation.fm.service_uid,
                        "cannot replace foreign FM discovery"
                    );
                    let desired = crate::discovery::endpoint_slice(
                        &current.set,
                        allocation,
                        current.fm_listener.context("missing recovery listener")?,
                    )?;
                    endpoints.endpoints = desired.endpoints;
                    endpoints.ports = desired.ports;
                    endpoints
                        .metadata
                        .annotations
                        .get_or_insert_default()
                        .extend(desired.metadata.annotations.unwrap_or_default());
                }
                self.endpoints
                    .replace(&endpoints.name_any(), &PostParams::default(), &endpoints)
                    .await?;
            }
            ProjectionTarget::NodeAccess(kind) => {
                self.access.fence(kind, &current.node_access, owner).await?;
            }
        }
        Ok(())
    }
}

fn delete_params(metadata: &ObjectMeta, graceful_pod: bool) -> Result<DeleteParams> {
    Ok(DeleteParams {
        preconditions: Some(Preconditions {
            uid: Some(metadata.uid.clone().context("delete target has no UID")?),
            resource_version: Some(
                metadata
                    .resource_version
                    .clone()
                    .context("delete target has no resourceVersion")?,
            ),
        }),
        grace_period_seconds: graceful_pod.then_some(30),
        ..DeleteParams::default()
    })
}
