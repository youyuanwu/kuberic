pub mod api;

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use fube_ra::protocol::*;
use k8s_openapi::api::core::v1::{
    ContainerState, ContainerStateTerminated, ContainerStatus, Pod, PodCondition, PodStatus,
};
use kube::{
    api::{ListParams, PostParams},
    Api, Client, ResourceExt,
};
use kuberic_fm::{Outbound, State};
use kuberic_operator::{
    resources, Allocation, BackendAdmission, CleanupState, CommittedSwitchover, ControllerPhase,
    FmApi, FmAuthority, FmObservation, FrozenCohort, KubericSet, KubericSetSpec, NodeCleanup,
    ProcessApi, ProcessObservation, Reconciler, ServiceTemplate, Settings, SwitchoverStatus,
};
use tokio::sync::Mutex;

pub const NAMESPACE: &str = "test-kuberic";
pub const NAME: &str = "sample";

pub fn spec(package: String, client_port: u16) -> KubericSetSpec {
    KubericSetSpec {
        replicas: 3,
        image: "sample:local".into(),
        package_path: package,
        client_port,
        service: ServiceTemplate {
            application: "fabric:/External".into(),
            application_type: "HostingLocalStatefulApp".into(),
            application_number: 1,
            package: "LocalService".into(),
            service_type: "LocalStatefulType".into(),
            name: "fabric:/External/Singleton".into(),
            package_version_instance: 1,
        },
        parameters: BTreeMap::from([("Arguments".into(), format!(
            "--stateful-lifecycle --data-replicator --replication-listen {{node_ip}}:0 --service-listen {{node_ip}}:{client_port}"
        ))]),
    }
}

pub fn settings() -> Settings {
    Settings {
        namespace: NAMESPACE.into(),
        fm: FmAuthority {
            id: "f".into(),
            instance: 1,
            address: None,
            service_uid: None,
            generation: 1,
        },
        node_port: 19002,
        teardown_timeout_ms: 60_000,
    }
}

struct ScriptedSession {
    cohort: FrozenCohort,
    state: State,
    joined: bool,
    now: Duration,
    prepared_switchovers: Vec<kuberic_fm::SwitchoverProposal>,
    pending: Option<kuberic_fm::NativeProposal>,
    pending_reply: bool,
    incoming: VecDeque<(usize, furpc::Message, bool)>,
    commands: VecDeque<Outbound>,
    responses: VecDeque<furpc::Message>,
    serial: u64,
}

pub struct ScriptedFm {
    admission: BackendAdmission,
    session: Mutex<Option<ScriptedSession>>,
    pub starts: AtomicUsize,
    pub shutdowns: AtomicUsize,
    pub joins: AtomicUsize,
    holder_id: uuid::Uuid,
}

impl Default for ScriptedFm {
    fn default() -> Self {
        Self {
            admission: BackendAdmission::default(),
            session: Mutex::new(None),
            starts: AtomicUsize::new(0),
            shutdowns: AtomicUsize::new(0),
            joins: AtomicUsize::new(0),
            holder_id: uuid::Uuid::new_v4(),
        }
    }
}

impl ScriptedFm {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn bootstrap(&self) {
        let mut session = self.session.lock().await;
        let ScriptedSession {
            cohort, incoming, ..
        } = session.as_mut().expect("accepted FM session");
        let config = cohort.fm_config().unwrap();
        for node in 0..3 {
            let up = NodeUp::fresh_stateless(
                cohort.allocation.nodes[node].pod_name.clone(),
                kuberic_fm::Lifetime::from_schema(config.schema_version)
                    .unwrap()
                    .node_type()
                    .into(),
                config.nodes[node].address.into(),
                FabricVersionInstance::native_default(),
            )
            .unwrap();
            incoming.push_back((node, node_up_message(&up).unwrap(), false));
            incoming.push_back((
                node,
                replica_up_message(
                    &ReplicaUp {
                        last: true,
                        ..ReplicaUp::default()
                    },
                    Owner::Fm,
                )
                .unwrap(),
                false,
            ));
        }
    }

    pub async fn command(&self) -> Outbound {
        let mut session = self.session.lock().await;
        let session = session.as_mut().unwrap();
        session
            .commands
            .pop_front()
            .expect("native command was not accepted by the reconciler")
    }

    pub async fn retry(&self) -> Outbound {
        let mut session = self.session.lock().await;
        let session = session.as_mut().unwrap();
        session.now += Duration::from_millis(session.cohort.fm_config().unwrap().retry_interval_ms);
        session.state.reconcile(session.now).unwrap().pop().unwrap()
    }

    pub async fn complete(&self, outbound: &Outbound) {
        let reply = native_completion(&outbound.message);
        let mut session = self.session.lock().await;
        let session = session.as_mut().unwrap();
        let source = session
            .state
            .status()
            .switchover
            .filter(|swap| !swap.completed)
            .map(|swap| {
                session
                    .cohort
                    .allocation
                    .nodes
                    .iter()
                    .position(|node| node.node_id == swap.target_node_id)
                    .unwrap()
            })
            .unwrap_or(outbound.node);
        session.incoming.push_back((source, reply, false));
    }

    pub async fn deliver(&self, node: usize, message: &furpc::Message) {
        self.session
            .lock()
            .await
            .as_mut()
            .unwrap()
            .incoming
            .push_back((node, message.clone(), true));
    }

    pub async fn response(&self) -> Option<furpc::Message> {
        self.session
            .lock()
            .await
            .as_mut()
            .unwrap()
            .responses
            .pop_front()
    }

    pub async fn accepted_authority(&self) -> kuberic_fm::AuthorityProjection {
        self.session
            .lock()
            .await
            .as_ref()
            .unwrap()
            .state
            .authority_projection()
    }

    pub async fn queued_commands(&self) -> usize {
        self.session.lock().await.as_ref().unwrap().commands.len()
    }

    pub async fn disconnect(&self, node: usize) {
        self.session
            .lock()
            .await
            .as_mut()
            .unwrap()
            .state
            .disconnected(node)
            .unwrap();
    }
}

#[async_trait]
impl FmApi for ScriptedFm {
    async fn pair_event(&self, cohort: &FrozenCohort, event: kuberic_fm::PairEvent) -> Result<()> {
        let mut session = self.session.lock().await;
        let session = session.as_mut().unwrap();
        assert_eq!(cohort, &session.cohort);
        assert!(session.pending.is_none());
        session.serial += 1;
        session.pending = Some(session.state.propose_native_pair(
            session.serial,
            event,
            session.now,
        )?);
        Ok(())
    }

    async fn bind_pair(
        &self,
        cohort: &FrozenCohort,
        assignment: &kuberic_fm::PairReplacement,
    ) -> Result<()> {
        let mut session = self.session.lock().await;
        let session = session.as_mut().unwrap();
        assert_eq!(
            session.state.status().pair_replacement.as_ref(),
            Some(assignment)
        );
        session.cohort = cohort.clone();
        Ok(())
    }

    async fn owner_scope(
        &self,
        uid: &str,
        observed: Option<&kuberic_operator::NativeOwner>,
    ) -> Option<kuberic_operator::NativeOwner> {
        self.admission.owner_scope(uid, observed).await
    }

    fn holder_id(&self) -> String {
        self.holder_id.to_string()
    }
    async fn listener_address(&self) -> Result<Option<std::net::SocketAddrV4>> {
        Ok(Some("127.0.0.1:19001".parse()?))
    }
    async fn reserve(&self, allocation: &Allocation) -> Result<()> {
        self.admission.reserve(allocation).await
    }
    async fn allocation(&self) -> Result<Option<Allocation>> {
        Ok(self.admission.allocation().await)
    }
    async fn observe(&self) -> Result<Option<FmObservation>> {
        let mut session = self.session.lock().await;
        let Some(session) = session.as_mut() else {
            return Ok(None);
        };
        if session.pending.is_none() && session.state.phase() != kuberic_fm::Phase::ControlUnknown {
            session.serial = session
                .serial
                .checked_add(1)
                .context("scripted work sequence exhausted")?;
            if let Some((node, message, reply)) = session.incoming.pop_front() {
                match session.state.propose_native_observation(
                    session.serial,
                    node,
                    &message,
                    session.now,
                ) {
                    Ok(proposal) => {
                        session.pending = Some(proposal);
                        session.pending_reply = reply;
                    }
                    Err(error) => session.state.fail(format!("{error:#}")),
                }
            } else if session.commands.is_empty() {
                session.pending = session
                    .state
                    .propose_native_operation(session.serial, session.now)?;
                session.pending_reply = false;
            }
        }
        Ok(Some(FmObservation {
            cohort: session.cohort.clone(),
            status: session
                .pending
                .as_ref()
                .map(|proposal| proposal.status().clone())
                .unwrap_or_else(|| session.state.status()),
            joined: session.joined,
            native_work: session.pending.clone(),
        }))
    }
    async fn accept_native(&self, proposal: &kuberic_fm::NativeProposal) -> Result<()> {
        let mut session = self.session.lock().await;
        let session = session
            .as_mut()
            .context("missing original scripted session")?;
        ensure!(
            session.pending.as_ref() == Some(proposal),
            kuberic_operator::StaleObservation::Premise
        );
        let (commands, response) = session
            .state
            .accept_native_proposal(proposal.clone(), session.now)?;
        session.commands.extend(commands);
        session
            .commands
            .extend(session.state.poll_operation(session.now)?);
        if session.pending_reply {
            session.responses.extend(response);
        }
        session.pending = None;
        session.pending_reply = false;
        Ok(())
    }
    async fn start(&self, cohort: &FrozenCohort) -> Result<()> {
        self.admission.require(&cohort.allocation).await?;
        let mut session = self.session.lock().await;
        if let Some(existing) = session.as_ref() {
            ensure!(&existing.cohort == cohort, "different scripted cohort");
            return Ok(());
        }
        *session = Some(ScriptedSession {
            cohort: cohort.clone(),
            state: State::new(cohort.fm_config()?)?,
            joined: false,
            now: Duration::ZERO,
            prepared_switchovers: Vec::new(),
            pending: None,
            pending_reply: false,
            incoming: VecDeque::new(),
            commands: VecDeque::new(),
            responses: VecDeque::new(),
            serial: 0,
        });
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn shutdown(&self, cohort: &FrozenCohort) -> Result<()> {
        let mut session = self.session.lock().await;
        let session = session.as_mut().context("missing scripted FM")?;
        ensure!(session.cohort == *cohort, "different scripted shutdown");
        match session.state.phase() {
            kuberic_fm::Phase::Serving | kuberic_fm::Phase::Degraded => {
                session.state.request_shutdown(session.now)?;
                self.shutdowns.fetch_add(1, Ordering::SeqCst);
            }
            kuberic_fm::Phase::Deleting
            | kuberic_fm::Phase::AwaitingNodeShutdown
            | kuberic_fm::Phase::Stopped => {}
            _ => anyhow::bail!("scripted native create has not completed"),
        }
        Ok(())
    }
    async fn propose_switchover(
        &self,
        cohort: &FrozenCohort,
        target_node_id: &str,
        previous_configuration_epoch: i64,
    ) -> Result<kuberic_fm::Switchover> {
        let mut session = self.session.lock().await;
        let session = session.as_mut().context("missing scripted FM")?;
        ensure!(session.cohort == *cohort, "different scripted switchover");
        ensure!(
            session.pending.is_none() && session.incoming.is_empty(),
            kuberic_operator::StaleObservation::Premise
        );
        let proposal = session
            .state
            .propose_switchover(target_node_id, previous_configuration_epoch)?
            .context("scripted handoff is already accepted")?;
        if let Some(previous) = session.prepared_switchovers.iter().find(|previous| {
            previous.intent().target_node_id == target_node_id
                && previous.intent().previous_configuration_epoch == previous_configuration_epoch
        }) {
            ensure!(previous == &proposal, "changed scripted handoff evidence");
            return Ok(previous.intent().clone());
        }
        let intent = proposal.intent().clone();
        session.prepared_switchovers.retain(|previous| {
            previous.intent().previous_configuration_epoch == previous_configuration_epoch
        });
        session.prepared_switchovers.push(proposal);
        Ok(intent)
    }
    async fn accept_switchover(&self, committed: &CommittedSwitchover) -> Result<()> {
        let mut session = self.session.lock().await;
        let session = session.as_mut().context("missing scripted FM")?;
        ensure!(
            session.pending.is_none(),
            kuberic_operator::StaleObservation::Premise
        );
        ensure!(
            &session.cohort == committed.cohort(),
            "different scripted handoff"
        );
        let proposal = session
            .prepared_switchovers
            .iter()
            .find(|proposal| SwitchoverStatus::from(proposal.intent()) == *committed.intent())
            .context("missing exact scripted handoff proposal")?
            .clone();
        session.state.accept_switchover(proposal, session.now)
    }
    async fn join(&self, cohort: &FrozenCohort) -> Result<()> {
        let mut session = self.session.lock().await;
        let session = session.as_mut().context("missing scripted FM")?;
        ensure!(
            session.cohort == *cohort && session.state.phase() == kuberic_fm::Phase::Stopped,
            "scripted native shutdown is incomplete"
        );
        if !session.joined {
            session.joined = true;
            self.joins.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
    async fn invalidate(&self, cohort: &FrozenCohort, reason: &str) -> Result<()> {
        if let Some(session) = self.session.lock().await.as_mut() {
            ensure!(session.cohort == *cohort, "different scripted invalidation");
            session.state.fail(reason);
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct ProcessEvidence {
    admission: BackendAdmission,
    observation: Mutex<Option<ProcessObservation>>,
    pub exit: Mutex<Option<kuberic_operator::PairExit>>,
    pub assignment: Mutex<Option<kuberic_fm::PairReplacement>>,
}

impl ProcessEvidence {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn publish(&self, cohort: &FrozenCohort, node: usize, outcome: CleanupState) {
        self.observe(cohort).await.unwrap();
        let mut observation = self.observation.lock().await;
        let observation = observation.as_mut().unwrap();
        assert_eq!(&observation.cohort, cohort);
        assert!(
            matches!(observation.nodes[node].outcome, CleanupState::Pending)
                || observation.nodes[node].outcome == outcome,
            "terminal cleanup evidence cannot change"
        );
        observation.nodes[node].outcome = outcome;
    }
}

#[async_trait]
impl ProcessApi for ProcessEvidence {
    async fn pair_exit(&self) -> Result<Option<kuberic_operator::PairExit>> {
        Ok(self.exit.lock().await.clone())
    }

    async fn bind_pair(
        &self,
        cohort: &FrozenCohort,
        assignment: &kuberic_fm::PairReplacement,
    ) -> Result<()> {
        let mut observation = self.observation.lock().await;
        let observation = observation
            .as_mut()
            .context("missing local process cohort")?;
        let mut exit = self.exit.lock().await;
        let mut retained = self.assignment.lock().await;
        if observation.cohort == *cohort && retained.as_ref() == Some(assignment) {
            return Ok(());
        }
        let index = cohort
            .fm_config()?
            .nodes
            .iter()
            .position(|p| p == &assignment.replacement)
            .context("unknown replacement")?;
        ensure!(
            exit.as_ref()
                .is_some_and(|e| e.pod_uid == observation.nodes[index].pod_uid
                    && e.placement == assignment.predecessor.placement
                    && e.host_pid == assignment.predecessor.host_pid
                    && e.application_pid == assignment.predecessor.application_pid),
            "replacement changed the process owner's termination proof"
        );
        observation.nodes[index].pod_uid = cohort.bindings[index].pod_uid.clone();
        observation.cohort = cohort.clone();
        *exit = None;
        *retained = Some(assignment.clone());
        Ok(())
    }
    async fn reserve(&self, allocation: &Allocation) -> Result<()> {
        self.admission.reserve(allocation).await
    }
    async fn allocation(&self) -> Result<Option<Allocation>> {
        Ok(self.admission.allocation().await)
    }
    async fn observe(&self, cohort: &FrozenCohort) -> Result<Option<ProcessObservation>> {
        if !self
            .admission
            .allocation()
            .await
            .as_ref()
            .is_some_and(|reserved| cohort.allocation.matches_reservation(reserved))
        {
            return Ok(None);
        }
        let mut observation = self.observation.lock().await;
        if observation.is_none() {
            *observation = Some(ProcessObservation {
                cohort: cohort.clone(),
                nodes: cohort
                    .bindings
                    .iter()
                    .map(|binding| NodeCleanup {
                        pod_uid: binding.pod_uid.clone(),
                        outcome: CleanupState::Pending,
                    })
                    .collect(),
            });
        }
        ensure!(
            observation
                .as_ref()
                .is_some_and(|observation| observation.cohort.allocation == cohort.allocation),
            "process owner cannot adopt another cohort"
        );
        Ok(observation.clone())
    }
}

pub fn native_completion(message: &furpc::Message) -> furpc::Message {
    let action = fube_node::control::wire::action(message).unwrap();
    if action == "DeleteReplica" {
        let request = decode_delete_replica(message).unwrap().0.replica.0;
        return delete_replica_reply_message(
            &AddInstanceReply {
                unit: request.unit,
                replica: Replica {
                    node: request.replica.node,
                    id: request.replica.id,
                    instance: request.replica.instance,
                    up: false,
                    state: NativeReplicaState::Dropped,
                    ..Replica::default()
                },
                error: 0,
            },
            Owner::Fm,
        )
        .unwrap();
    }
    if action == "DoReconfiguration" {
        let mut configuration = decode_do_reconfiguration(message).unwrap().0.configuration;
        configuration.unit.previous = Epoch::default();
        for replica in &mut configuration.replicas.0 {
            replica.previous_role = NativeReplicaRole::None;
            if replica.current_role == NativeReplicaRole::Primary
                && replica.service_endpoint.is_empty()
            {
                replica.service_endpoint = format!("client://native-primary-{}", replica.id);
            }
        }
        configuration
            .replicas
            .0
            .retain(|replica| replica.current_role.is_active());
        return do_reconfiguration_reply_message(
            &ConfigurationReply {
                unit: configuration.unit,
                replicas: configuration.replicas,
                error: 0,
            },
            Owner::Fm,
        )
        .unwrap();
    }
    let request = match action.as_str() {
        "AddPrimary" => decode_add_primary(message).unwrap().0,
        "AddReplica" => decode_add_replica(message).unwrap().0,
        other => panic!("unexpected scripted command {other}"),
    };
    let mut replica = request.replica;
    replica.state = NativeReplicaState::Ready;
    replica.replication_endpoint = format!("native://{}/actor-original", replica.id);
    if action == "AddPrimary" {
        replica.service_endpoint = "client://opaque-original-primary".into();
    }
    let reply = AddInstanceReply {
        unit: request.unit,
        replica,
        error: 0,
    };
    if action == "AddPrimary" {
        add_primary_reply_message(&reply, Owner::Fm).unwrap()
    } else {
        add_replica_reply_message(&reply, Owner::Fm).unwrap()
    }
}

pub struct Fixture {
    pub api: api::MockApi,
    pub client: Client,
    pub fm: Arc<ScriptedFm>,
    pub processes: Arc<ProcessEvidence>,
    pub clock: Arc<AtomicU64>,
    pub controller: Reconciler,
}

impl Fixture {
    pub async fn projection_successor(&self) -> (Arc<ScriptedFm>, Reconciler, KubericSet) {
        let fm = Arc::new(ScriptedFm::new());
        let mut next = self.set().await;
        let owner = &mut next
            .status
            .as_mut()
            .unwrap()
            .native_authority
            .as_mut()
            .unwrap()
            .owner;
        owner.holder_id = fm.holder_id();
        owner.instance += 1;
        owner.generation += 1;
        let committed = Api::<KubericSet>::namespaced(self.client.clone(), NAMESPACE)
            .replace_status(NAME, &PostParams::default(), &next)
            .await
            .unwrap();
        let clock = self.clock.clone();
        let controller = Reconciler::new(
            self.client.clone(),
            settings(),
            fm.clone(),
            self.processes.clone(),
        )
        .unwrap()
        .with_clock(move || Ok(clock.load(Ordering::SeqCst)));
        (fm, controller, committed)
    }

    pub async fn fence_successor(&self, controller: &Reconciler) {
        for _ in 0..16 {
            let observation = controller.observe(NAME).await.unwrap();
            let plan = kuberic_operator::evaluate(&observation, &settings());
            if matches!(plan, kuberic_operator::Plan::FenceProjection(_)) {
                controller.apply(&observation, plan).await.unwrap();
            } else {
                assert!(
                    matches!(&plan, kuberic_operator::Plan::Blocked(reason)
                        if reason.contains("native FM backend has no original allocation admission")),
                    "metadata barriers must converge without granting native admission: {plan:?}"
                );
                return;
            }
        }
        panic!("child metadata barriers did not converge");
    }

    pub async fn new() -> Self {
        let api = api::MockApi::default();
        let client = api.client(NAMESPACE);
        Api::<KubericSet>::namespaced(client.clone(), NAMESPACE)
            .create(
                &PostParams::default(),
                &KubericSet::new(NAME, spec("/opt/fube/package".into(), 8080)),
            )
            .await
            .unwrap();
        let fm = Arc::new(ScriptedFm::new());
        let processes = Arc::new(ProcessEvidence::new());
        let clock = Arc::new(AtomicU64::new(1_000));
        let now = clock.clone();
        let controller = Reconciler::new(client.clone(), settings(), fm.clone(), processes.clone())
            .unwrap()
            .with_clock(move || Ok(now.load(Ordering::SeqCst)));
        Self {
            api,
            client,
            fm,
            processes,
            clock,
            controller,
        }
    }

    pub fn recreate(&self) -> Reconciler {
        let clock = self.clock.clone();
        Reconciler::new(
            self.client.clone(),
            settings(),
            self.fm.clone(),
            self.processes.clone(),
        )
        .unwrap()
        .with_clock(move || Ok(clock.load(Ordering::SeqCst)))
    }

    pub async fn set(&self) -> KubericSet {
        Api::<KubericSet>::namespaced(self.client.clone(), NAMESPACE)
            .get(NAME)
            .await
            .unwrap()
    }

    pub async fn pods(&self) -> Vec<Pod> {
        Api::<Pod>::namespaced(self.client.clone(), NAMESPACE)
            .list(&ListParams::default().labels(&format!(
                "{}={}",
                resources::SET_UID,
                self.set().await.uid().unwrap()
            )))
            .await
            .unwrap()
            .items
    }

    pub async fn drive(&self) {
        for _ in 0..64 {
            let outcome = self.controller.reconcile(NAME).await.unwrap();
            assert!(outcome.blocked.is_none(), "{outcome:?}");
            if !outcome.changed {
                self.api.check();
                return;
            }
        }
        panic!("controller did not reach waiting/stable state");
    }

    pub async fn provision(&self) {
        self.drive().await;
        for (index, pod) in self.pods().await.iter().enumerate() {
            publish_ip(&self.client, pod, &format!("127.0.0.{}", index + 2), true).await;
        }
        self.drive().await;
    }

    pub async fn serving(&self) {
        self.provision().await;
        self.create_native().await;
        self.drive().await;
        assert_eq!(
            self.set().await.status.unwrap().phase,
            ControllerPhase::Serving
        );
    }

    pub async fn command(&self) -> Outbound {
        self.drive().await;
        self.fm.command().await
    }

    pub async fn create_native(&self) {
        self.fm.bootstrap().await;
        for _ in 0..4 {
            let command = self.command().await;
            self.fm.complete(&command).await;
        }
    }

    pub async fn exit_pair(&self, node: usize) {
        let cohort = self.set().await.status.unwrap().cohort().unwrap();
        let exit = kuberic_operator::PairExit {
            pod_uid: cohort.bindings[node].pod_uid.clone(),
            placement: cohort.fm_config().unwrap().nodes[node].clone(),
            container_id: Some(format!("containerd://{}", cohort.bindings[node].pod_uid)),
            host_pid: 42,
            application_pid: 43,
        };
        let pods = Api::<Pod>::namespaced(self.client.clone(), NAMESPACE);
        let name = &cohort.allocation.nodes[node].pod_name;
        let mut pod = pods.get(name).await.unwrap();
        let status = pod.status.as_mut().unwrap();
        status.phase = Some("Failed".into());
        status.container_statuses.as_mut().unwrap()[0].state = Some(ContainerState {
            terminated: Some(ContainerStateTerminated {
                container_id: exit.container_id.clone(),
                finished_at: Some(serde_json::from_str("\"2026-01-01T00:00:00Z\"").unwrap()),
                exit_code: 1,
                message: Some(serde_json::json!({
                    "resource_uid": cohort.allocation.resource_uid, "deployment": cohort.allocation.deployment,
                    "pod_uid": exit.pod_uid, "placement": exit.placement,
                    "host_pid": exit.host_pid, "application_pid": exit.application_pid
                }).to_string()),
                ..Default::default()
            }),
            ..Default::default()
        });
        pods.replace_status(name, &PostParams::default(), &pod)
            .await
            .unwrap();
        *self.processes.exit.lock().await = Some(exit);
    }

    pub async fn propose_exit(&self, node: usize) {
        self.exit_pair(node).await;
        for _ in 0..2 {
            assert!(self.controller.reconcile(NAME).await.unwrap().changed);
        }
    }

    pub async fn bind_successor(&self, node: usize) {
        self.drive().await;
        let old = self.set().await.status.unwrap().cohort().unwrap();
        let name = &old.allocation.nodes[node].pod_name;
        self.api
            .finalize(NAMESPACE, api::Kind::Pod, name, &old.bindings[node].pod_uid);
        self.drive().await;
        let pod = Api::<Pod>::namespaced(self.client.clone(), NAMESPACE)
            .get(name)
            .await
            .unwrap();
        assert_ne!(pod.uid().as_ref(), Some(&old.bindings[node].pod_uid));
        publish_ip(&self.client, &pod, &old.bindings[node].ip, true).await;
        self.drive().await;
        let current = self.set().await.status.unwrap().cohort().unwrap();
        let config = current.fm_config().unwrap();
        self.deliver(node, &crate::fm::node_up(&config, node))
            .await
            .unwrap();
        let inventory = replica_up_message(
            &ReplicaUp {
                last: true,
                ..Default::default()
            },
            Owner::Fm,
        )
        .unwrap();
        self.deliver(node, &inventory).await.unwrap();
    }

    pub async fn complete_repair(&self) {
        for _ in 0..2 {
            let command = self.command().await;
            self.fm.complete(&command).await;
        }
    }

    pub async fn restore(&self, node: usize) {
        self.bind_successor(node).await;
        self.complete_repair().await;
    }

    pub async fn deliver(&self, node: usize, message: &furpc::Message) -> Option<furpc::Message> {
        self.fm.deliver(node, message).await;
        self.drive().await;
        self.fm.response().await
    }
}

pub async fn publish_ip(client: &Client, pod: &Pod, ip: &str, ready: bool) {
    let mut next = pod.clone();
    next.status = Some(PodStatus {
        phase: Some("Running".into()),
        pod_ip: Some(ip.into()),
        container_statuses: Some(vec![ContainerStatus {
            name: "node".into(),
            container_id: Some(format!("containerd://{}", pod.uid().unwrap())),
            state: Some(ContainerState {
                running: Some(Default::default()),
                ..Default::default()
            }),
            ..Default::default()
        }]),
        conditions: Some(vec![PodCondition {
            type_: "Ready".into(),
            status: if ready { "True" } else { "False" }.into(),
            ..PodCondition::default()
        }]),
        ..PodStatus::default()
    });
    Api::<Pod>::namespaced(
        client.clone(),
        &pod.namespace().context("Pod namespace").unwrap(),
    )
    .replace_status(&pod.name_any(), &PostParams::default(), &next)
    .await
    .unwrap();
}

pub fn finish_container(pod: &mut Pod, report: serde_json::Value) {
    let container = &mut pod
        .status
        .as_mut()
        .unwrap()
        .container_statuses
        .as_mut()
        .unwrap()[0];
    container.state = Some(ContainerState {
        terminated: Some(ContainerStateTerminated {
            container_id: container.container_id.clone(),
            finished_at: Some(serde_json::from_str("\"2026-01-01T00:00:00Z\"").unwrap()),
            exit_code: 0,
            message: Some(report.to_string()),
            ..Default::default()
        }),
        ..Default::default()
    });
}
