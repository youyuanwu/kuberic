use std::{
    collections::BTreeMap,
    fmt,
    future::Future,
    net::{Ipv4Addr, SocketAddrV4},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use futures_util::StreamExt;
use k8s_openapi::api::core::v1::{ConfigMap, Pod, Service, ServiceAccount};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use k8s_openapi::api::rbac::v1::{Role, RoleBinding};
use kube::{api::ListParams, Api, Client, ResourceExt};
use kube_runtime::{controller::Action, reflector::ObjectRef, watcher, Controller};
use tokio::{
    net::TcpListener,
    sync::{mpsc, Mutex},
};

use crate::{
    processes::PodProcesses, resources, FmApi, FmAuthority, KubericSet, Plan, ProcessApi,
    ProcessFm, Reconciler, Settings, StaleObservation, TeardownStage,
};

#[derive(Clone, Debug)]
pub struct Config {
    pub namespace: String,
    pub advertise_ip: Ipv4Addr,
    pub node_port: u16,
    pub teardown_timeout_ms: u64,
    pub requeue: Duration,
}

struct Owner {
    predecessor: Option<crate::NativeOwner>,
    name: String,
    uid: String,
    reconciler: Reconciler,
    fm: Arc<ProcessFm>,
    processes: Arc<PodProcesses>,
    completed: AtomicBool,
}

pub struct Operator {
    healthy_restart: bool,
    repair_restart: RepairRecoveryPolicy,
    disposable_pairs: bool,
    client: Client,
    config: Config,
    owners: Mutex<BTreeMap<String, Arc<Owner>>>,
    holder_id: uuid::Uuid,
    native_events: mpsc::UnboundedSender<ObjectRef<KubericSet>>,
    native_receiver: Mutex<Option<mpsc::UnboundedReceiver<ObjectRef<KubericSet>>>>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct RepairRecoveryPolicy {
    primary: bool,
    secondary: bool,
    pending_removal: bool,
    pending_promotion: bool,
    build: bool,
    admission: bool,
    activation: kuberic_fm::ActivationRecovery,
}

impl RepairRecoveryPolicy {
    pub(crate) fn allows(self, recovery: &kuberic_fm::Recovery) -> bool {
        if recovery.pending_removal.is_some() && recovery.primary_removed() {
            self.pending_promotion
        } else if recovery.pending_removal.is_some() {
            self.pending_removal
        } else if recovery.pending_build.is_some() {
            self.build
        } else if recovery.pending_admission.is_some() {
            self.admission
        } else if recovery.primary_removed() {
            self.primary
        } else {
            self.secondary && recovery.removed.is_some()
        }
    }
}

impl Operator {
    pub fn new(client: Client, config: Config) -> Result<Self> {
        ensure!(
            !config.namespace.is_empty()
                && config.namespace.len() <= 63
                && config
                    .namespace
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
                && !config.namespace.starts_with('-')
                && !config.namespace.ends_with('-'),
            "a valid installation namespace is required"
        );
        ensure!(
            !config.advertise_ip.is_unspecified()
                && !config.advertise_ip.is_multicast()
                && config.node_port != 0
                && (100..=600_000).contains(&config.teardown_timeout_ms)
                && (Duration::from_millis(20)..=Duration::from_secs(30)).contains(&config.requeue),
            "invalid operator address, ports, deadline or requeue interval"
        );
        let (native_events, native_receiver) = mpsc::unbounded_channel();
        Ok(Self {
            disposable_pairs: false,
            healthy_restart: false,
            repair_restart: RepairRecoveryPolicy::default(),
            client,
            config,
            owners: Mutex::new(BTreeMap::new()),
            holder_id: uuid::Uuid::new_v4(),
            native_events,
            native_receiver: Mutex::new(Some(native_receiver)),
        })
    }

    pub fn with_disposable_pairs(mut self) -> Self {
        self.disposable_pairs = true;
        self
    }

    pub fn with_healthy_restart(mut self) -> Self {
        self.healthy_restart = true;
        self
    }

    pub fn with_removed_secondary_restart(mut self) -> Self {
        self.repair_restart.secondary = true;
        self
    }

    pub fn with_removed_primary_restart(mut self) -> Self {
        self.repair_restart.primary = true;
        self
    }

    pub fn with_pending_removal_restart(mut self) -> Self {
        self.repair_restart.pending_removal = true;
        self
    }

    pub fn with_pending_promotion_restart(mut self) -> Self {
        self.repair_restart.pending_promotion = true;
        self
    }

    pub fn with_admission_restart(mut self) -> Self {
        self.repair_restart.admission = true;
        self
    }

    pub fn with_activation_restart(mut self) -> Self {
        self.repair_restart.activation.original = true;
        self.with_admission_restart()
    }

    pub fn with_promoted_activation_restart(mut self) -> Self {
        self.repair_restart.activation.promoted = true;
        self.with_admission_restart()
    }

    pub fn with_build_restart(mut self) -> Self {
        self.repair_restart.build = true;
        self
    }

    async fn owner(&self, set: &KubericSet) -> Result<Arc<Owner>> {
        let uid = set.uid().context("KubericSet has no UID")?;
        ensure!(
            set.namespace().as_deref() == Some(&self.config.namespace),
            "KubericSet is outside the installation namespace"
        );
        let mut owners = self.owners.lock().await;
        if let Some(owner) = owners.get(&uid) {
            ensure!(
                owner.name == set.name_any(),
                "KubericSet UID changed its name"
            );
            return Ok(owner.clone());
        }
        // Keep the socket reserved until native startup; closing a probe listener
        // would permit another allocation to acquire the accepted address.
        let listener = TcpListener::bind(SocketAddrV4::new(self.config.advertise_ip, 0)).await?;
        let events = self.native_events.clone();
        let object = ObjectRef::<KubericSet>::new(&set.name_any()).within(&self.config.namespace);
        let fm = Arc::new(
            ProcessFm::with_discovery_listener_owner(listener, self.holder_id, move || {
                events
                    .send(object.clone())
                    .context("operator native event queue closed")
            })
            .with_activation_restart(self.repair_restart.activation),
        );
        let processes = PodProcesses::new(self.client.clone(), &self.config.namespace);
        let mut processes = if self.disposable_pairs && set.spec.disposable_pairs {
            processes.with_disposable_pairs()
        } else {
            processes
        };
        let recovery = set.status.as_ref().filter(|s| {
            self.healthy_restart
                && self.disposable_pairs
                && set.spec.disposable_pairs
                && s.native_authority
                    .as_ref()
                    .zip(s.allocation.as_ref())
                    .is_some_and(|(native, allocation)| {
                        native.owner.instance == allocation.fm.instance
                            && native.owner.generation == allocation.fm.generation
                    })
                && kuberic_api::restart_recovery(set).is_ok_and(|recovery| {
                    s.phase == crate::ControllerPhase::Serving
                        || (matches!(
                            s.phase,
                            crate::ControllerPhase::Restoring
                                | crate::ControllerPhase::Reconfiguring
                        ) && self.repair_restart.allows(&recovery))
                })
        });
        if let Some(retired) = recovery
            .and_then(|s| s.pair_retirement.as_ref())
            .filter(|r| !r.vacated)
        {
            processes.retain_container(retired)?;
        }
        let processes = Arc::new(processes);
        let predecessor = recovery
            .and_then(|s| s.native_authority.as_ref())
            .map(|a| a.owner.clone());
        let seed = recovery.and_then(|s| s.allocation.as_ref()).map(|a| &a.fm);
        let reconciler = Reconciler::new(
            self.client.clone(),
            Settings {
                namespace: self.config.namespace.clone(),
                fm: FmAuthority {
                    id: seed.map_or_else(
                        || uuid::Uuid::new_v4().simple().to_string(),
                        |fm| fm.id.clone(),
                    ),
                    instance: seed.map_or(1, |fm| fm.instance),
                    address: None,
                    service_uid: None,
                    generation: seed.map_or(1, |fm| fm.generation),
                },
                node_port: self.config.node_port,
                teardown_timeout_ms: self.config.teardown_timeout_ms,
            },
            fm.clone(),
            processes.clone(),
        )?;
        let owner = Arc::new(Owner {
            predecessor,
            name: set.name_any(),
            uid: uid.clone(),
            reconciler,
            fm,
            processes,
            completed: AtomicBool::new(false),
        });
        owners.insert(uid, owner.clone());
        Ok(owner)
    }

    pub async fn reconcile(&self, set: &KubericSet) -> Result<Action> {
        let sets: Api<KubericSet> = Api::namespaced(self.client.clone(), &self.config.namespace);
        let Some(current) = sets.get_opt(&set.name_any()).await? else {
            return Ok(Action::await_change());
        };
        if current.uid() != set.uid() {
            return Ok(Action::await_change());
        }
        let owner = self.owner(&current).await?;
        if let Some(predecessor) = &owner.predecessor {
            if owner.fm.allocation().await?.is_none() {
                owner
                    .reconciler
                    .claim_recovery(&current, predecessor, self.repair_restart)
                    .await?;
                return Ok(Action::requeue(Duration::from_millis(10)));
            }
        }
        let outcome = if current
            .status
            .as_ref()
            .and_then(|status| status.allocation.as_ref())
            .is_some()
            && owner.fm.allocation().await?.is_none()
        {
            let observation = owner.reconciler.observe(&owner.name).await?;
            ensure!(
                observation.set.uid().as_deref() == Some(&owner.uid),
                StaleObservation::Resources
            );
            owner.reconciler.apply(&observation, Plan::Blocked(
                "original operator backend ownership is unavailable; restart recovery and adoption are unsupported; remote writers may still be running".into()
            )).await?
        } else {
            owner
                .reconciler
                .reconcile_uid(&owner.name, &owner.uid)
                .await?
        };
        if let Some(reason) = outcome.blocked {
            if outcome.changed {
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "reconcile_blocked", "name": owner.name, "set_uid": owner.uid,
                        "reason": reason, "writer_stopped": false
                    })
                );
            }
        }
        let after = sets.get_opt(&owner.name).await?;
        if after.as_ref().is_none_or(|set| {
            set.uid().as_deref() == Some(&owner.uid)
                && set
                    .status
                    .as_ref()
                    .and_then(|status| status.teardown.as_ref())
                    .is_some_and(|teardown| teardown.stage == TeardownStage::Complete)
        }) {
            self.complete(&owner).await?;
        }
        if after.is_none()
            && (owner.completed.load(Ordering::Acquire)
                || (owner.fm.allocation().await?.is_none()
                    && owner.processes.allocation().await?.is_none()))
        {
            self.owners.lock().await.remove(&owner.uid);
            return Ok(Action::await_change());
        }
        Ok(Action::requeue(if outcome.changed {
            self.config.requeue.min(Duration::from_millis(50))
        } else {
            self.config.requeue
        }))
    }

    async fn complete(&self, owner: &Owner) -> Result<()> {
        if owner.completed.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(native) = owner.fm.observe().await? else {
            return Ok(());
        };
        if !native.joined || native.status.phase != kuberic_fm::Phase::Stopped {
            return Ok(());
        }
        let exit = owner.processes.pair_exit().await?;
        ensure!(
            native.status.error.is_none()
                && native.status.deleted_nodes + usize::from(exit.is_some())
                    == native.cohort.bindings.len(),
            "native FM joined without original deletion acknowledgements"
        );
        let reports = owner.processes.reports(&native.cohort).await?;
        let selector =
            ListParams::default().labels(&format!("{}={}", resources::SET_UID, owner.uid));
        if !Api::<Pod>::namespaced(self.client.clone(), &self.config.namespace)
            .list(&selector)
            .await?
            .items
            .is_empty()
            || !Api::<ConfigMap>::namespaced(self.client.clone(), &self.config.namespace)
                .list(&selector)
                .await?
                .items
                .is_empty()
            || !Api::<Service>::namespaced(self.client.clone(), &self.config.namespace)
                .list(&selector)
                .await?
                .items
                .is_empty()
            || !Api::<EndpointSlice>::namespaced(self.client.clone(), &self.config.namespace)
                .list(&selector)
                .await?
                .items
                .is_empty()
        {
            return Ok(());
        }
        println!(
            "{}",
            serde_json::json!({
                "event": "lifecycle_complete", "name": owner.name, "set_uid": owner.uid,
                "cohort": native.cohort,
                "deployment": native.cohort.allocation.deployment, "reports": reports,
                "primary_node_id": native.status.primary_node_id,
                "native_joined": true, "resources_absent": true
            })
        );
        owner.completed.store(true, Ordering::Release);
        Ok(())
    }

    pub async fn stop(&self) -> Result<()> {
        let owners: Vec<_> = self.owners.lock().await.values().cloned().collect();
        let sets: Api<KubericSet> = Api::namespaced(self.client.clone(), &self.config.namespace);
        let mut errors = Vec::new();
        for owner in owners {
            if owner.completed.load(Ordering::Acquire) {
                continue;
            }
            let result: Result<()> = async {
                let Some(set) = sets.get_opt(&owner.name).await? else {
                    return Ok(());
                };
                ensure!(set.uid().as_deref() == Some(&owner.uid), "original KubericSet was replaced");
                let observation = owner.reconciler.observe(&owner.name).await?;
                ensure!(observation.set.uid().as_deref() == Some(&owner.uid), "KubericSet changed before operator withdrawal");
                let outcome = owner.reconciler.apply(
                    &observation,
                    Plan::Blocked("operator stopped; restart recovery is unsupported; remote writers may still be running".into()),
                ).await?;
                ensure!(outcome.blocked.is_some(), "operator shutdown did not withdraw publication");
                Ok(())
            }.await;
            if let Err(error) = result {
                errors.push(format!("{}: {error:#}", owner.name));
            }
        }
        ensure!(
            errors.is_empty(),
            "operator withdrawal failed: {}",
            errors.join("; ")
        );
        Ok(())
    }

    pub async fn run(
        self: Arc<Self>,
        stop: impl Future<Output = ()> + Send + Sync + 'static,
    ) -> Result<()> {
        let sets: Api<KubericSet> = Api::namespaced(self.client.clone(), &self.config.namespace);
        // Fail startup explicitly for a missing CRD or inaccessible namespace.
        sets.list(&ListParams::default().limit(1)).await?;
        println!(
            "{}",
            serde_json::json!({
                "event": "operator_started", "namespace": self.config.namespace,
                "restart_recovery": self.healthy_restart
            })
        );
        let receiver = self
            .native_receiver
            .lock()
            .await
            .take()
            .context("operator native event stream already started")?;
        let native_events = futures_util::stream::unfold(receiver, |mut receiver| async {
            receiver.recv().await.map(|event| (event, receiver))
        });
        Controller::new(sets, watcher::Config::default())
            .reconcile_on(native_events)
            .owns(Api::<Pod>::namespaced(self.client.clone(), &self.config.namespace), watcher::Config::default())
            .owns(Api::<ConfigMap>::namespaced(self.client.clone(), &self.config.namespace), watcher::Config::default())
            .owns(Api::<Service>::namespaced(self.client.clone(), &self.config.namespace), watcher::Config::default())
            .owns(Api::<EndpointSlice>::namespaced(self.client.clone(), &self.config.namespace), watcher::Config::default())
            .owns(Api::<ServiceAccount>::namespaced(self.client.clone(), &self.config.namespace), watcher::Config::default())
            .owns(Api::<Role>::namespaced(self.client.clone(), &self.config.namespace), watcher::Config::default())
            .owns(Api::<RoleBinding>::namespaced(self.client.clone(), &self.config.namespace), watcher::Config::default())
            .graceful_shutdown_on(stop)
            .run(
                |set, operator: Arc<Self>| async move {
                    operator.reconcile(&set).await.map_err(ReconcileError)
                },
                |set, error, operator| {
                    let transient = error.0.is::<StaleObservation>()
                        || matches!(error.0.downcast_ref::<kube::Error>(),
                            Some(kube::Error::Api(response)) if response.code == 409 && response.reason == "Conflict");
                    eprintln!("{}", serde_json::json!({
                        "event": "reconcile_error", "name": set.name_any(), "set_uid": set.uid(),
                        "retry_observation": transient, "error": format!("{error:#}")
                    }));
                    Action::requeue(if transient {
                        Duration::from_millis(50)
                    } else {
                        operator.config.requeue.max(Duration::from_secs(1))
                    })
                },
                self.clone(),
            )
            .for_each(|result| async {
                if let Err(error) = result {
                    eprintln!("{}", serde_json::json!({"event": "controller_error", "error": error.to_string()}));
                }
            })
            .await;
        self.stop().await
    }
}

#[derive(Debug)]
struct ReconcileError(anyhow::Error);

impl fmt::Display for ReconcileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:#}", self.0)
    }
}

impl std::error::Error for ReconcileError {}
