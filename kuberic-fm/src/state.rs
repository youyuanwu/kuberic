use std::{collections::VecDeque, time::Duration};

use anyhow::{bail, ensure, Context, Result};
use fube_node::control::wire;
use fube_ra::protocol::*;
use fubst::serde::ObjectArray;
use furpc::{Body, Message};
use serde::{Deserialize, Serialize};

use crate::native::{NativeDecision, NativeOutcome, NativeProposal};
use crate::operations::{Command, Delivery, Evidence, Report};
use crate::{
    AcceptedIntent, AuthorityProjection, CompletedConfiguration, Config, PairReplacement,
    PredecessorReplica, RepairIntent, ReplicaIdentity,
};

const REPLAY_HISTORY: usize = 32;

pub(crate) fn repair_target(placement: &crate::Placement, service: &Service) -> Result<Replica> {
    Ok(Replica {
        node: placement.identity.native().map_err(anyhow::Error::msg)?,
        id: placement.replica_id,
        instance: placement.replica_instance,
        current_role: NativeReplicaRole::Idle,
        state: NativeReplicaState::InBuild,
        up: true,
        first_lsn: -1,
        last_lsn: -1,
        version: service.version.clone(),
        ..Replica::default()
    })
}

pub(crate) fn dropped_idle(mut replica: Replica) -> Replica {
    replica.up = false;
    replica.state = NativeReplicaState::Dropped;
    replica.current_role = NativeReplicaRole::None;
    replica
}

/// RAP removes the opened Idle, not the FM's down, role-less descriptor
/// or the Primary's Dropped/down InDrop inventory entry.
pub fn matches_idle_removal(
    unit: &FailoverUnit,
    target: &Replica,
    reply: &RemoveReplicaReply,
) -> bool {
    let mut expected = target.clone();
    expected.up = true;
    expected.current_role = NativeReplicaRole::Idle;
    expected.state = NativeReplicaState::Dropped;
    if expected.replication_endpoint.is_empty() {
        expected
            .replication_endpoint
            .clone_from(&reply.replica.replication_endpoint);
    }
    reply.error == 0
        && &reply.unit == unit
        && !expected.replication_endpoint.is_empty()
        && reply.replica == expected
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Bootstrap,
    Recovering,
    Creating,
    Building,
    Configuring,
    AwaitingTermination,
    Reconfiguring,
    Switching,
    Restoring,
    Serving,
    Degraded,
    Deleting,
    AwaitingNodeShutdown,
    Stopped,
    ControlUnknown,
}

/// A trusted process owner's attestation, never inferred from a native report or EOF.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairTermination {
    pub deployment: String,
    pub partition: String,
    pub placement: crate::Placement,
    pub configuration_epoch: i64,
    pub host_pid: u32,
    pub application_pid: u32,
}

#[derive(Clone)]
struct PairLoss {
    node: usize,
    unit: FailoverUnit,
    report: Option<ReplicaUp>,
    termination: Option<PairTermination>,
    reserved: Option<ReplicaIdentity>,
}

#[derive(Clone)]
struct IdleLoss {
    original: PairTermination,
    target: Replica,
    started: Duration,
    termination: Option<PairTermination>,
    retried: bool,
    removed: bool,
    reserved: Option<ReplicaIdentity>,
}

impl IdleLoss {
    fn matches_reply(&self, unit: &FailoverUnit, reply: &RemoveReplicaReply) -> bool {
        // The first RAP completion is Dropped. Once the Idle is absent,
        // the RA echoes the exact retry descriptor instead.
        matches_idle_removal(unit, &self.target, reply)
            || (self.retried
                && reply.error == 0
                && &reply.unit == unit
                && reply.replica == self.target)
    }

    fn from_retirement(
        idle: &crate::IdleRetirement,
        unit: &FailoverUnit,
        service: &Service,
        started: Duration,
        removed: bool,
    ) -> Result<Self> {
        Ok(Self {
            original: idle.assignment.predecessor.clone(),
            target: idle.request(unit.clone(), service.clone())?.replica,
            started,
            termination: Some(idle.exit.clone()),
            retried: false,
            removed,
            reserved: idle.reservation().cloned(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Status {
    pub deployment: String,
    pub phase: Phase,
    pub bootstrapped_nodes: usize,
    pub deleted_nodes: usize,
    pub primary_node_id: String,
    pub configuration_epoch: Option<i64>,
    pub service_endpoint: Option<String>,
    pub replication_endpoint: Option<String>,
    pub error: Option<String>,
    pub restoring_node_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pair_replacement: Option<PairReplacement>,
    pub switchover: Option<Switchover>,
    pub completed_configuration: Option<CompletedConfiguration>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Switchover {
    pub source_node_id: String,
    pub target_node_id: String,
    pub previous_configuration_epoch: i64,
    pub configuration_epoch: i64,
    pub completed: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct ProposalAuthority {
    deployment: String,
    fm: NodeInstance,
    generation: GenerationHeader,
}

/// An unaccepted handoff frozen against exact membership and FM authority.
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct SwitchoverProposal {
    authority: ProposalAuthority,
    baseline: ConfigurationReply,
    configuration: DoReconfiguration,
    switchover: Switchover,
}

impl SwitchoverProposal {
    pub fn intent(&self) -> &Switchover {
        &self.switchover
    }
}

/// A validated final handoff reply, not yet accepted as completed membership.
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct SwitchoverCompletionProposal {
    authority: ProposalAuthority,
    baseline: ConfigurationReply,
    configuration: DoReconfiguration,
    switchover: Switchover,
    completion: Evidence,
    reply: ConfigurationReply,
}

/// A verified application-loss decision, not an acknowledgement or native completion.
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct AppHostLossProposal {
    authority: ProposalAuthority,
    node: usize,
    report: ReplicaUp,
    baseline: ConfigurationReply,
    configuration: DoReconfiguration,
    reconfiguration: Reconfiguration,
}

#[derive(Clone, Debug, PartialEq)]
enum LossCompletion {
    Application {
        report: ReplicaUp,
        repair: Box<Repair>,
    },
    Pair(PairTermination),
}

/// Final loss evidence. Only a surviving fixed Node can repair an application in place.
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct AppHostLossCompletionProposal {
    authority: ProposalAuthority,
    baseline: ConfigurationReply,
    configuration: DoReconfiguration,
    reconfiguration: Reconfiguration,
    loss: LossCompletion,
    completion: Evidence,
    reply: ConfigurationReply,
}

/// An unaccepted native candidate recommendation and its frozen successor request.
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct CandidateChangeProposal {
    authority: ProposalAuthority,
    node: usize,
    report: Configuration,
    request: DoReconfiguration,
    configuration: DoReconfiguration,
    target: usize,
    reply: FailoverUnitReply,
}

/// A frozen admission request derived from actual native creation/build completions.
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct AdmissionProposal {
    authority: ProposalAuthority,
    configuration: DoReconfiguration,
}

/// A final bootstrap/repair reply frozen against accepted intent and native evidence.
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct AdmissionCompletionProposal {
    authority: ProposalAuthority,
    baseline: Option<ConfigurationReply>,
    configuration: DoReconfiguration,
    repair: Option<Repair>,
    predecessor_loss: Option<ReplicaUp>,
    completion: Evidence,
    reply: ConfigurationReply,
}

/// A native command selected without accepting intent or changing execution bookkeeping.
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct OperationProposal {
    authority: ProposalAuthority,
    operation: Operation,
    outbound: Delivery,
    admission: Option<AdmissionProposal>,
}

/// Exact create/build/delete evidence, not yet recorded as completed native work.
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct LifecycleCompletionProposal {
    authority: ProposalAuthority,
    request: Delivery,
    completion: Evidence,
    outcome: LifecycleCompletion,
}

#[derive(Clone, Debug, PartialEq)]
enum LifecycleCompletion {
    Primary(Box<AddPrimaryReply>),
    Build(Box<AddReplicaReply>),
    RepairBuild(Box<AddReplicaReply>),
    RemoveIdle,
    Delete(usize),
    RepairDelete(usize),
}

/// Validated native evidence and any justified reply, awaiting explicit acceptance.
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct ObservationProposal {
    source: NodeInstance,
    authority: ProposalAuthority,
    observation: Evidence,
    decision: ObservationDecision,
    response: Option<Delivery>,
}

#[derive(Clone, Debug, PartialEq)]
enum ObservationDecision {
    NoChange,
    NodeUp(Box<NodeUp>),
    Bootstrap,
    AppHostLoss(Box<AppHostLossProposal>),
    PairReport(Box<ReplicaUp>),
    CandidateChange(Box<CandidateChangeProposal>),
    SwitchoverCompletion(Box<SwitchoverCompletionProposal>),
    AdmissionCompletion(Box<AdmissionCompletionProposal>),
    AppHostLossCompletion(Box<AppHostLossCompletionProposal>),
    LifecycleCompletion(Box<LifecycleCompletionProposal>),
}

impl NativeProposal {
    fn replacement_observation(&self) -> Option<&ObservationDecision> {
        let NativeDecision::Observation(proposal) = &self.decision else {
            return None;
        };
        let pair = self.status().pair_replacement.as_ref()?;
        (proposal.source == pair.replacement.identity.native().ok()?).then_some(&proposal.decision)
    }

    pub fn is_replacement_node_up(&self) -> bool {
        matches!(
            self.replacement_observation(),
            Some(ObservationDecision::NodeUp(_))
        )
    }

    pub fn completes_replacement_bootstrap(&self) -> bool {
        matches!(
            self.replacement_observation(),
            Some(ObservationDecision::Bootstrap)
        )
    }

    pub fn starts_repair_build(&self) -> bool {
        matches!(&self.decision, NativeDecision::Operation(op) if matches!(op.operation, Operation::RepairBuild(_)))
    }

    pub fn supersedable_idle_work(&self) -> bool {
        match &self.decision {
            NativeDecision::Operation(op) => op.operation == Operation::RepairConfigure,
            NativeDecision::Retry(outbound) => outbound.is_add_replica(),
            NativeDecision::Observation(proposal) => matches!(
                &proposal.decision,
                ObservationDecision::LifecycleCompletion(completion)
                    if matches!(completion.outcome, LifecycleCompletion::RepairBuild(_))
            ),
            _ => false,
        }
    }

    pub fn removed_pair(&self) -> Option<crate::RemovedPair> {
        let NativeDecision::Observation(observation) = &self.decision else {
            return None;
        };
        let ObservationDecision::AppHostLossCompletion(completion) = &observation.decision else {
            return None;
        };
        let LossCompletion::Pair(termination) = &completion.loss else {
            return None;
        };
        crate::RemovedPair::from_request(termination, &completion.configuration)
    }
}

impl crate::RemovedPair {
    fn from_request(termination: &PairTermination, request: &DoReconfiguration) -> Option<Self> {
        let placement = &termination.placement;
        let node = placement.identity.native().ok()?;
        let replica = request.configuration.replicas.0.iter().find(|r| {
            r.previous_role.is_active()
                && r.current_role == NativeReplicaRole::None
                && r.node == node
                && r.id == placement.replica_id
                && r.instance == placement.replica_instance
        })?;
        Some(Self {
            termination: termination.clone(),
            replication_endpoint: replica.replication_endpoint.clone(),
            service_endpoint: (replica.previous_role == NativeReplicaRole::Primary)
                .then(|| replica.service_endpoint.clone()),
        })
    }
}

/// A shutdown decision frozen against completed Serving membership.
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct ShutdownProposal {
    authority: ProposalAuthority,
    baseline: ConfigurationReply,
}

#[derive(Clone, Debug)]
pub struct Outbound {
    pub node: usize,
    pub message: Message,
}

impl PartialEq for Outbound {
    fn eq(&self, other: &Self) -> bool {
        self.node == other.node
            && self
                .message
                .headers()
                .records()
                .map(|header| (header.id(), header.value()))
                .eq(other
                    .message
                    .headers()
                    .records()
                    .map(|header| (header.id(), header.value())))
            && self.message.body().segments().flatten().eq(other
                .message
                .body()
                .segments()
                .flatten())
    }
}

impl Eq for Outbound {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Primary,
    Build(usize),
    Configure,
    Delete(usize),
    RepairDelete(usize),
    RepairBuild(usize),
    RemoveIdle,
    RepairConfigure,
    Switchover(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reconfiguration {
    Failover(usize),
    RemoveSecondary(usize),
}

#[derive(Clone)]
struct Pending {
    operation: Operation,
    outbound: Delivery,
    started: Duration,
    sent: Option<Duration>,
}

#[derive(Clone)]
struct Completion {
    node: usize,
    action: std::mem::Discriminant<Report>,
    body: Body,
}

#[derive(Clone)]
struct CandidateChange {
    node: usize,
    report: Configuration,
    request: DoReconfiguration,
    reply: FailoverUnitReply,
}

#[derive(Clone, Debug, PartialEq)]
struct Repair {
    node: usize,
    target: Replica,
    predecessor: RepairPredecessor,
    built: Option<AddReplicaReply>,
}

#[derive(Clone, Debug, PartialEq)]
enum RepairPredecessor {
    PendingDelete,
    Deleted,
    Terminated {
        assignment: Box<PairReplacement>,
        started: Duration,
    },
}

#[derive(Clone)]
pub struct State {
    config: Config,
    lifetime: crate::Lifetime,
    primary: usize,
    initial: AddPrimary,
    node_up: Vec<Option<NodeDescription>>,
    bootstrapped: [bool; 3],
    primary_reply: Option<AddPrimaryReply>,
    builds: Vec<AddReplicaReply>,
    configuration: Option<DoReconfiguration>,
    configured: Option<ConfigurationReply>,
    reconfiguration: Option<Reconfiguration>,
    losses: Vec<Option<ReplicaUp>>,
    pair_loss: Option<PairLoss>,
    idle_loss: Option<IdleLoss>,
    retired_losses: VecDeque<(usize, ReplicaUp)>,
    identities: Vec<(i64, i64)>,
    repair: Option<Repair>,
    switchover: Option<Switchover>,
    pending: Option<Pending>,
    completed: VecDeque<Completion>,
    candidate_changes: VecDeque<CandidateChange>,
    deleting: [bool; 3],
    deleted: [bool; 3],
    disconnected: [bool; 3],
    stopping_at: Option<Duration>,
    now: Duration,
    error: Option<String>,
}

impl State {
    pub fn new(config: Config) -> Result<Self> {
        config.validate()?;
        let primary = config.primary_index()?;
        let service = config.service.native();
        let partition = config.partition_id()?;
        let node = &config.nodes[primary];
        let initial = AddPrimary {
            unit: FailoverUnit {
                id: partition.clone(),
                consistency: ConsistencyUnit {
                    id: partition,
                    ..ConsistencyUnit::default()
                },
                current: Epoch {
                    data_loss: 1,
                    configuration: (1 << 32) + 1,
                },
                target: 3,
                minimum: 2,
                ..FailoverUnit::default()
            },
            replica: Replica {
                node: node.identity.native().map_err(anyhow::Error::msg)?,
                id: node.replica_id,
                instance: node.replica_instance,
                current_role: NativeReplicaRole::Primary,
                state: NativeReplicaState::InBuild,
                version: service.version.clone(),
                ..Replica::default()
            },
            service,
        };
        let identities = config
            .nodes
            .iter()
            .map(|node| (node.replica_id, node.replica_instance))
            .collect();
        Ok(Self {
            lifetime: crate::Lifetime::from_schema(config.schema_version)
                .map_err(anyhow::Error::msg)?,
            config,
            primary,
            initial,
            node_up: vec![None; 3],
            bootstrapped: [false; 3],
            primary_reply: None,
            builds: Vec::new(),
            configuration: None,
            configured: None,
            reconfiguration: None,
            losses: vec![None; 3],
            pair_loss: None,
            idle_loss: None,
            retired_losses: VecDeque::new(),
            identities,
            repair: None,
            switchover: None,
            pending: None,
            completed: VecDeque::new(),
            candidate_changes: VecDeque::new(),
            deleting: [false; 3],
            deleted: [false; 3],
            disconnected: [false; 3],
            stopping_at: None,
            now: Duration::ZERO,
            error: None,
        })
    }

    fn restore_nodes(
        &self,
        recovery: &crate::Recovery,
        descriptions: Vec<Option<NodeDescription>>,
    ) -> Result<Self> {
        let completed = &recovery.expected;
        ensure!(
            self.phase() == Phase::Bootstrap
                && descriptions.len() == 3
                && descriptions
                    .iter()
                    .zip(&self.config.nodes)
                    .all(|(d, n)| d.is_some() == recovery.participates(n)),
            "not a fresh recovery session"
        );
        let mut recovered = self.clone();
        recovered.primary = self
            .config
            .nodes
            .iter()
            .position(|node| node.identity.id == completed.primary_node_id)
            .context("missing committed Primary")?;
        recovered.bootstrapped = std::array::from_fn(|index| descriptions[index].is_some());
        recovered.node_up = descriptions;
        Ok(recovered)
    }

    pub(crate) fn restore_retiring_idle(
        &self,
        recovery: &crate::Recovery,
        descriptions: Vec<Option<NodeDescription>>,
        node: usize,
        voters: ConfigurationReply,
        completed: bool,
    ) -> Result<(Self, Delivery)> {
        let idle = recovery.retiring_idle().context("missing failed Idle")?;
        let mut restored = self.restore_nodes(recovery, descriptions)?;
        let service = &self.initial.service;
        let mut loss = IdleLoss::from_retirement(idle, &voters.unit, service, self.now, false)?;
        loss.retried = completed;
        restored.idle_loss = Some(loss);
        restored.configured = Some(voters);
        restored.disconnected[node] = true;
        restored.repair = Some(Repair {
            node,
            target: repair_target(&idle.assignment.replacement, service)?,
            predecessor: RepairPredecessor::Terminated {
                assignment: Box::new(idle.assignment.clone()),
                started: self.now,
            },
            built: None,
        });
        let mut pending = idle.before.clone();
        pending
            .repair
            .as_mut()
            .context("missing Idle intent")?
            .idle_removed = Some(false);
        ensure!(
            restored.authority_projection() == pending,
            "changed Idle replay baseline"
        );
        let proposal = restored
            .propose_operation()?
            .context("missing Idle removal")?;
        ensure!(
            proposal.operation == Operation::RemoveIdle,
            "unexpected Idle replay"
        );
        let request = proposal.outbound.clone();
        restored.accept_operation(proposal, self.now)?;
        Ok((restored, request))
    }

    pub(crate) fn accept_idle_replay(&mut self, evidence: &Evidence) -> Result<()> {
        let completion = self
            .lifecycle_completion(evidence)?
            .context("missing Idle removal reply")?;
        self.accept_lifecycle_completion(completion)
    }

    pub(crate) fn restore_build_assignment(
        &self,
        recovery: &crate::Recovery,
        descriptions: Vec<Option<NodeDescription>>,
        node: usize,
        baseline: ConfigurationReply,
    ) -> Result<Self> {
        let mut recovered = self.restore_nodes(recovery, descriptions)?;
        if let Some(idle) = &recovery.idle_retirement {
            recovered.idle_loss = Some(IdleLoss::from_retirement(
                idle,
                &baseline.unit,
                &self.initial.service,
                self.now,
                true,
            )?);
        }
        recovered.configured = Some(baseline);
        recovered.repair = Some(Repair {
            node,
            target: repair_target(&self.config.nodes[node], &self.initial.service)?,
            predecessor: RepairPredecessor::Terminated {
                assignment: recovery
                    .pending_build
                    .clone()
                    .context("missing build assignment")?,
                started: self.now,
            },
            built: None,
        });
        ensure!(
            recovered.completed_configuration().as_ref() == Some(&recovery.expected)
                && recovery
                    .idle_retirement
                    .as_ref()
                    .is_none_or(|idle| recovered.authority_projection() == idle.before),
            "build replay changed the committed voters or retirement"
        );
        Ok(recovered)
    }

    pub(crate) fn restored_build(
        &self,
        recovery: &crate::Recovery,
        descriptions: Vec<Option<NodeDescription>>,
        replay: crate::recovery::BuildReplay,
        evidence: Evidence,
    ) -> Result<Self> {
        let mut recovered =
            self.restore_build_assignment(recovery, descriptions, replay.node, replay.baseline)?;
        recovered.validate_evidence(&evidence)?;
        let Report::AddReplicaReply(reply) = evidence.report.as_ref() else {
            bail!("missing build replay");
        };
        ensure!(
            evidence.frame.node == recovered.primary && reply == &replay.expected,
            "build reply differs from Idle inventory"
        );
        recovered
            .repair
            .as_mut()
            .context("missing build assignment")?
            .built = Some(reply.clone());
        recovered.record_completion(&evidence);
        Ok(recovered)
    }

    pub(crate) fn restore_promotion(
        &self,
        recovery: &crate::Recovery,
        descriptions: Vec<Option<NodeDescription>>,
        baseline: ConfigurationReply,
        redirect: Option<(i64, i64)>,
    ) -> Result<Self> {
        let mut recovered = self.restore_nodes(recovery, descriptions)?;
        let removed = recovery
            .removed
            .as_ref()
            .context("missing failed Primary")?;
        let original = self.config.primary_index()?;
        recovered.primary = original;
        let (request, transition) = recovered.loss_configuration(original, &baseline)?;
        ensure!(
            crate::RemovedPair::from_request(&removed.termination, &request).as_ref()
                == Some(removed),
            "original inventory changed the failed Primary endpoints"
        );
        recovered.pair_loss = Some(PairLoss {
            node: original,
            unit: baseline.unit.clone(),
            report: None,
            termination: Some(removed.termination.clone()),
            reserved: None,
        });
        recovered.disconnected[original] = true;
        recovered.configured = Some(baseline);
        recovered.configuration = Some(request);
        recovered.reconfiguration = Some(transition);
        if let Some((first, last)) = redirect {
            let Reconfiguration::Failover(node) = transition else {
                bail!("redirect requires a Primary loss");
            };
            let mut report = recovered
                .configuration
                .as_ref()
                .unwrap()
                .configuration
                .clone();
            for replica in &mut report.replicas.0 {
                replica.previous_role = NativeReplicaRole::None;
                if replica.current_role == NativeReplicaRole::Secondary {
                    (replica.first_lsn, replica.last_lsn) = (first, last);
                }
            }
            let proposal = recovered.candidate_change(node, &report)?;
            // The successor has not dispatched E2. Let propose_operation
            // start its deadline only after the parent grants permission.
            recovered.install_candidate_change(proposal);
        }
        ensure!(
            recovery.pending_removal.as_deref() == Some(&recovered.authority_projection()),
            "promotion changed the accepted loss"
        );
        Ok(recovered)
    }

    pub(crate) fn restored_configuration(
        &self,
        recovery: &crate::Recovery,
        descriptions: Vec<Option<NodeDescription>>,
        replay: crate::recovery::Replay,
        evidence: Evidence,
    ) -> Result<Self> {
        let mut recovered = self.restore_nodes(recovery, descriptions)?;
        recovered.validate_evidence(&evidence)?;
        let Report::DoReconfigurationReply(reply) = evidence.report.as_ref() else {
            bail!("missing configuration replay");
        };
        let crate::recovery::Replay { request, expected } = replay;
        if let Some(removed) = &recovery.removed {
            let node = recovered
                .node_up
                .iter()
                .position(Option::is_none)
                .context("missing removed slot")?;
            let mut unit = expected.unit.clone();
            unit.current = request.configuration.unit.previous;
            recovered.pair_loss = Some(PairLoss {
                node,
                unit,
                report: None,
                termination: Some(removed.termination.clone()),
                reserved: recovery.reserved_successor.clone(),
            });
            recovered.disconnected[node] = true;
        }
        // The candidate verifies its retained election samples. Both LFUM
        // and the ordinary failover reply omit them on the wire.
        ensure!(
            evidence.frame.node == recovered.primary && reply == &expected,
            "replayed configuration differs from stable inventory"
        );
        recovered.configuration = Some(request);
        recovered.configured = Some(reply.clone());
        ensure!(
            recovered.completed_configuration().as_ref() == Some(&recovery.expected),
            "replayed configuration differs from committed membership"
        );
        recovered.record_completion(&evidence);
        Ok(recovered)
    }

    pub fn phase(&self) -> Phase {
        if self.error.is_some() {
            Phase::ControlUnknown
        } else if self.stopping_at.is_some() {
            if self.disconnected.iter().all(|closed| *closed) {
                Phase::Stopped
            } else if (0..3).all(|node| self.deleted[node] || self.terminated(node)) {
                Phase::AwaitingNodeShutdown
            } else {
                Phase::Deleting
            }
        } else if self
            .retiring_idle()
            .is_some_and(|loss| loss.termination.is_none())
        {
            Phase::AwaitingTermination
        } else if let Some(loss) = &self.pair_loss {
            if loss.termination.is_none() {
                Phase::AwaitingTermination
            } else if self.reconfiguration.is_some() {
                Phase::Reconfiguring
            } else {
                Phase::Degraded
            }
        } else if self.switchover.as_ref().is_some_and(|swap| !swap.completed) {
            Phase::Switching
        } else if matches!(self.reconfiguration, Some(Reconfiguration::Failover(_))) {
            Phase::Reconfiguring
        } else if self.reconfiguration.is_some() || self.repair.is_some() {
            Phase::Restoring
        } else if !self.bootstrapped.iter().all(|ready| *ready) {
            Phase::Bootstrap
        } else if self.configured.is_some() {
            Phase::Serving
        } else if self.primary_reply.is_none() {
            Phase::Creating
        } else if self.builds.len() != 2 {
            Phase::Building
        } else {
            Phase::Configuring
        }
    }

    pub fn status(&self) -> Status {
        let primary = self.configured.as_ref().and_then(|configuration| {
            configuration.replicas.0.iter().find(|replica| {
                replica.node
                    == self.config.nodes[self.primary]
                        .identity
                        .native()
                        .expect("validated node identity")
            })
        });
        let serving = matches!(
            self.phase(),
            Phase::Serving | Phase::Restoring | Phase::Degraded
        );
        let completed_configuration = self.completed_configuration();
        Status {
            deployment: self.config.deployment.clone(),
            phase: self.phase(),
            bootstrapped_nodes: self.bootstrapped.iter().filter(|ready| **ready).count(),
            deleted_nodes: self.deleted.iter().filter(|deleted| **deleted).count(),
            primary_node_id: self.config.nodes[self.primary].identity.id.clone(),
            configuration_epoch: completed_configuration
                .as_ref()
                .map(|configuration| configuration.configuration_epoch),
            service_endpoint: primary
                .filter(|_| serving)
                .map(|replica| replica.service_endpoint.clone()),
            replication_endpoint: primary
                .filter(|_| serving)
                .map(|replica| replica.replication_endpoint.clone()),
            error: self.error.clone(),
            pair_replacement: self.replacement().cloned(),
            restoring_node_id: self
                .repair
                .as_ref()
                .map(|repair| repair.node)
                .or_else(|| self.pair_loss.as_ref().map(|loss| loss.node))
                .or(match self.reconfiguration {
                    Some(Reconfiguration::RemoveSecondary(node)) => Some(node),
                    _ => None,
                })
                .map(|node| self.config.nodes[node].identity.id.clone()),
            switchover: self.switchover.clone(),
            completed_configuration,
        }
    }

    fn completed_configuration(&self) -> Option<CompletedConfiguration> {
        self.configured.as_ref().map(|completed| {
            let members = completed
                .replicas
                .0
                .iter()
                .map(|replica| {
                    let placement = self
                        .config
                        .nodes
                        .iter()
                        .find(|placement| {
                            placement
                                .identity
                                .native()
                                .expect("validated node identity")
                                == replica.node
                        })
                        .expect("accepted membership contains only original node incarnations");
                    (
                        placement.identity.id.clone(),
                        ReplicaIdentity {
                            replica_id: replica.id,
                            replica_instance: replica.instance,
                        },
                    )
                })
                .collect();
            CompletedConfiguration {
                configuration_epoch: completed.unit.current.configuration,
                primary_node_id: self.config.nodes[self.primary].identity.id.clone(),
                members,
            }
        })
    }

    pub fn authority_projection(&self) -> AuthorityProjection {
        let completed = self.completed_configuration();
        let accepted = if completed.is_none() {
            Some(AcceptedIntent::Bootstrap)
        } else if let Some(swap) = self.switchover.as_ref().filter(|swap| !swap.completed) {
            Some(AcceptedIntent::Switchover {
                source_node_id: swap.source_node_id.clone(),
                target_node_id: swap.target_node_id.clone(),
                previous_configuration_epoch: swap.previous_configuration_epoch,
                configuration_epoch: swap.configuration_epoch,
            })
        } else if let Some(reconfiguration) = self.reconfiguration {
            let request = self
                .configuration
                .as_ref()
                .expect("accepted loss retains its request");
            Some(AcceptedIntent::Loss {
                configuration_epoch: request.configuration.unit.current.configuration,
                candidate_node_id: match reconfiguration {
                    Reconfiguration::Failover(candidate) => {
                        Some(self.config.nodes[candidate].identity.id.clone())
                    }
                    Reconfiguration::RemoveSecondary(_) => None,
                },
            })
        } else if self.repair.is_some() {
            self.configuration
                .as_ref()
                .filter(|request| {
                    request.configuration.unit.current.configuration
                        > completed
                            .as_ref()
                            .expect("repair retains completed membership")
                            .configuration_epoch
                })
                .map(|request| AcceptedIntent::AdmitRepair {
                    configuration_epoch: request.configuration.unit.current.configuration,
                })
        } else {
            None
        };
        let repair = self.losses.iter().enumerate().find_map(|(node, report)| {
            let report = report.as_ref()?;
            let predecessor = &report.dropped.0[0].replicas.0[0].description;
            let allocated = self.repair.as_ref().filter(|repair| repair.node == node);
            Some(RepairIntent {
                idle_removed: None,
                idle_ready_endpoint: None,
                node_id: self.config.nodes[node].identity.id.clone(),
                predecessor: PredecessorReplica {
                    identity: ReplicaIdentity {
                        replica_id: predecessor.id,
                        replica_instance: predecessor.instance,
                    },
                    configuration_epoch: report.dropped.0[0].unit.current.configuration,
                },
                successor: allocated.map(|repair| ReplicaIdentity {
                    replica_id: repair.target.id,
                    replica_instance: repair.target.instance,
                }),
                predecessor_deleted: allocated
                    .is_some_and(|repair| repair.predecessor == RepairPredecessor::Deleted),
            })
        });
        let repair = repair.or_else(|| {
            let replacement = self.replacement();
            let termination = self
                .idle_loss
                .as_ref()
                .map(|loss| &loss.original)
                .or_else(|| replacement.map(|pair| &pair.predecessor))
                .or_else(|| self.pair_loss.as_ref()?.termination.as_ref())?;
            Some(RepairIntent {
                idle_removed: self
                    .idle_loss
                    .as_ref()
                    .and_then(|loss| loss.termination.as_ref().map(|_| loss.removed)),
                idle_ready_endpoint: self
                    .idle_loss
                    .as_ref()
                    .filter(|loss| {
                        loss.termination.is_some() && !loss.target.replication_endpoint.is_empty()
                    })
                    .map(|loss| loss.target.replication_endpoint.clone()),
                node_id: termination.placement.identity.id.clone(),
                predecessor: PredecessorReplica {
                    identity: ReplicaIdentity {
                        replica_id: termination.placement.replica_id,
                        replica_instance: termination.placement.replica_instance,
                    },
                    configuration_epoch: termination.configuration_epoch,
                },
                successor: self.reserved_successor().cloned().or_else(|| {
                    replacement.map(|pair| ReplicaIdentity {
                        replica_id: pair.replacement.replica_id,
                        replica_instance: pair.replacement.replica_instance,
                    })
                }),
                predecessor_deleted: false,
            })
        });
        AuthorityProjection {
            completed,
            accepted,
            repair,
        }
    }

    fn native_proposal(
        &self,
        serial: u64,
        mut decision: NativeDecision,
        now: Duration,
    ) -> Result<NativeProposal> {
        let mut prospective = self.clone();
        let outcome = prospective.accept_native_decision(decision.clone(), now)?;
        drop(outcome);
        // Stable survivor inventories omit the dropped replica. Freeze its
        // original endpoints from the validated request, never from the winner.
        if let NativeDecision::Pair(crate::PairEvent::Terminated(receipt), replay) = &mut decision {
            let request = prospective
                .configuration
                .as_ref()
                .context("missing loss request")?;
            *replay = Some(Box::new(
                crate::RemovedPair::from_request(receipt, request)
                    .context("loss request omitted the predecessor")?,
            ));
        }
        let deletion_receipt = self
            .deleted
            .iter()
            .zip(&prospective.deleted)
            .position(|(before, after)| !before && *after)
            .map(|node| self.config.nodes[node].identity.id.clone());
        Ok(NativeProposal::new(
            serial,
            &self.config,
            self.authority_projection(),
            prospective.authority_projection(),
            prospective.status(),
            deletion_receipt,
            decision,
        ))
    }

    pub fn propose_native_operation(
        &self,
        serial: u64,
        now: Duration,
    ) -> Result<Option<NativeProposal>> {
        self.propose_operation()?
            .map(|proposal| {
                self.native_proposal(serial, NativeDecision::Operation(Box::new(proposal)), now)
            })
            .transpose()
    }

    pub fn propose_native_pair(
        &self,
        serial: u64,
        event: crate::PairEvent,
        now: Duration,
    ) -> Result<NativeProposal> {
        self.native_proposal(serial, NativeDecision::Pair(event, None), now)
    }

    pub fn propose_native_observation(
        &self,
        serial: u64,
        node: usize,
        message: &Message,
        now: Duration,
    ) -> Result<NativeProposal> {
        self.propose_native_report(serial, self.propose_observation(node, message)?, now)
    }

    pub(crate) fn propose_native_report(
        &self,
        serial: u64,
        proposal: ObservationProposal,
        now: Duration,
    ) -> Result<NativeProposal> {
        self.native_proposal(serial, NativeDecision::Observation(proposal), now)
    }

    pub(crate) fn propose_native_retry(
        &self,
        serial: u64,
        outbound: Delivery,
        now: Duration,
    ) -> Result<NativeProposal> {
        self.native_proposal(serial, NativeDecision::Retry(outbound), now)
    }

    pub fn accept_native_proposal(
        &mut self,
        proposal: NativeProposal,
        now: Duration,
    ) -> Result<(Vec<Outbound>, Option<Message>)> {
        let outcome = self.accept_native_work(proposal, now)?;
        Ok((
            outcome
                .outbound
                .into_iter()
                .map(Outbound::try_from)
                .collect::<Result<_>>()?,
            outcome
                .response
                .as_ref()
                .map(Delivery::message)
                .transpose()?,
        ))
    }

    pub(crate) fn accept_native_work(
        &mut self,
        proposal: NativeProposal,
        now: Duration,
    ) -> Result<NativeOutcome> {
        self.healthy()?;
        ensure!(
            proposal.matches_config(&self.config)
                && proposal.before() == &self.authority_projection(),
            "native work differs from the original session or accepted authority"
        );
        self.accept_native_decision(proposal.decision, now)
    }

    fn accept_native_decision(
        &mut self,
        decision: NativeDecision,
        now: Duration,
    ) -> Result<NativeOutcome> {
        if self.retiring_idle().is_some() {
            self.validate_time(now)?;
        }
        match decision {
            NativeDecision::ReplayedAdmission
            | NativeDecision::ReplayedRemoval(_)
            | NativeDecision::ReplayedIdle(_) => {
                bail!("configuration replay belongs to the recovery barrier")
            }
            NativeDecision::Pair(event, _) => {
                self.validate_time(now)?;
                self.clock(now)?;
                match event {
                    crate::PairEvent::Terminated(receipt) => {
                        self.confirm_pair_termination(receipt)?;
                    }
                    crate::PairEvent::RetireIdle { idle } => {
                        self.retire_idle(idle)?;
                    }
                    crate::PairEvent::Replace {
                        predecessor,
                        removal_epoch,
                        ip,
                    } => {
                        self.begin_pair_repair_at(predecessor, removal_epoch, ip)?;
                    }
                }
                Ok(NativeOutcome {
                    outbound: Vec::new(),
                    response: None,
                })
            }
            NativeDecision::Operation(proposal) => {
                self.accept_operation(*proposal, now)?;
                Ok(NativeOutcome {
                    outbound: self.poll_delivery(now)?,
                    response: None,
                })
            }
            NativeDecision::Observation(proposal) => Ok(NativeOutcome {
                outbound: Vec::new(),
                response: self.accept_report(proposal)?,
            }),
            NativeDecision::Retry(outbound) => {
                self.validate_time(now)?;
                self.clock(now)?;
                let pending = self
                    .pending
                    .as_mut()
                    .context("native retry has no accepted request")?;
                ensure!(
                    pending.outbound == outbound
                        && now - pending.started < Duration::from_millis(self.config.operation_timeout_ms),
                    "native retry changed its exact request or exceeded its semantic reply deadline"
                );
                pending.sent = Some(now);
                Ok(NativeOutcome {
                    outbound: vec![outbound],
                    response: None,
                })
            }
        }
    }

    pub fn fail(&mut self, error: impl Into<String>) {
        if self.error.is_none() {
            self.error = Some(error.into());
        }
    }

    fn healthy(&self) -> Result<()> {
        if let Some(error) = &self.error {
            bail!("{error}");
        }
        Ok(())
    }

    fn proposal_authority(&self) -> Result<ProposalAuthority> {
        Ok(ProposalAuthority {
            deployment: self.config.deployment.clone(),
            fm: self
                .config
                .fm
                .identity
                .native()
                .map_err(anyhow::Error::msg)?,
            generation: self.config.generation()?,
        })
    }

    fn clock(&mut self, now: Duration) -> Result<()> {
        ensure!(now >= self.now, "FM clock moved backwards");
        self.now = now;
        Ok(())
    }

    pub fn reconcile(&mut self, now: Duration) -> Result<Vec<Outbound>> {
        let result = self.reconcile_inner(now);
        if let Err(error) = &result {
            self.fail(format!("{error:#}"));
        }
        result
    }

    fn reconcile_inner(&mut self, now: Duration) -> Result<Vec<Outbound>> {
        self.validate_time(now)?;
        if let Some(proposal) = self.propose_operation()? {
            self.accept_operation(proposal, now)?;
        }
        self.poll_operation(now)
    }

    fn validate_time(&self, now: Duration) -> Result<()> {
        self.healthy()?;
        ensure!(now >= self.now, "FM clock moved backwards");
        if let Some(loss) = self.retiring_idle() {
            ensure!(
                now - loss.started < Duration::from_millis(self.config.operation_timeout_ms),
                "failed Idle retirement timed out"
            );
        }
        if let Some(stopping) = self.stopping_at {
            ensure!(
                self.phase() == Phase::Stopped
                    || now - stopping < Duration::from_millis(self.config.shutdown_timeout_ms),
                "shutdown timed out; native deletion or original node disconnects remain unconfirmed"
            );
        }
        if self.phase() == Phase::Bootstrap {
            ensure!(
                now < Duration::from_millis(self.config.operation_timeout_ms),
                "fresh node bootstrap timed out"
            );
        }
        if let Some(Repair {
            node,
            predecessor: RepairPredecessor::Terminated { started, .. },
            ..
        }) = &self.repair
        {
            ensure!(
                self.bootstrapped[*node]
                    || now - *started < Duration::from_millis(self.config.operation_timeout_ms),
                "fresh replacement bootstrap timed out"
            );
        }
        Ok(())
    }

    /// Advances only local retry/timeout bookkeeping for an already accepted operation.
    pub fn poll_operation(&mut self, now: Duration) -> Result<Vec<Outbound>> {
        self.poll_delivery(now)?
            .into_iter()
            .map(Outbound::try_from)
            .collect()
    }

    pub(crate) fn poll_delivery(&mut self, now: Duration) -> Result<Vec<Delivery>> {
        let result = self.poll_operation_inner(now);
        if let Err(error) = &result {
            self.fail(format!("{error:#}"));
        }
        result
    }

    fn poll_operation_inner(&mut self, now: Duration) -> Result<Vec<Delivery>> {
        self.validate_time(now)?;
        self.clock(now)?;
        let Some(pending) = &mut self.pending else {
            return Ok(Vec::new());
        };
        ensure!(
            now - pending.started < Duration::from_millis(self.config.operation_timeout_ms),
            "native {} semantic reply timed out",
            pending.outbound.name()
        );
        if pending
            .sent
            .is_none_or(|sent| now - sent >= Duration::from_millis(self.config.retry_interval_ms))
        {
            if pending.operation == Operation::RemoveIdle && pending.sent.is_some() {
                self.idle_loss
                    .as_mut()
                    .context("missing failed Idle")?
                    .retried = true;
            }
            pending.sent = Some(now);
            return Ok(vec![pending.outbound.clone()]);
        }
        Ok(Vec::new())
    }

    /// Selects a command from accepted authority and native evidence without mutation.
    pub fn propose_operation(&self) -> Result<Option<OperationProposal>> {
        self.healthy()?;
        if self.pending.is_some() || self.phase() == Phase::Bootstrap {
            return Ok(None);
        }
        let generation = self.config.generation()?;
        let mut admission = None;
        let (operation, node, command) = if self.stopping_at.is_some() {
            let Some(node) = (0..3)
                .filter(|node| *node != self.primary)
                .chain(std::iter::once(self.primary))
                .find(|node| !self.deleted[*node] && !self.terminated(*node))
            else {
                return Ok(None);
            };
            let (unit, replica) = self.deletion_target(node)?;
            let request = DeleteReplica::new(
                AddInstance {
                    unit,
                    service: self.initial.service.clone(),
                    replica,
                },
                false,
            );
            (
                Operation::Delete(node),
                node,
                Command::DeleteReplica(request),
            )
        } else if let Some(swap) = self.switchover.as_ref().filter(|swap| !swap.completed) {
            let target = self
                .config
                .nodes
                .iter()
                .position(|node| node.identity.id == swap.target_node_id)
                .context("missing retained switchover target")?;
            (
                Operation::Switchover(target),
                self.primary,
                Command::DoReconfiguration(
                    self.configuration
                        .as_ref()
                        .context("missing switchover intent")?
                        .clone(),
                ),
            )
        } else if let Some(reconfiguration) = self.reconfiguration {
            let destination = match reconfiguration {
                Reconfiguration::Failover(candidate) => candidate,
                Reconfiguration::RemoveSecondary(_) => self.primary,
            };
            (
                Operation::Configure,
                destination,
                Command::DoReconfiguration(
                    self.configuration
                        .as_ref()
                        .context("missing loss reconfiguration intent")?
                        .clone(),
                ),
            )
        } else if let Some(loss) = self.retiring_idle() {
            if loss.termination.is_none() || loss.removed {
                return Ok(None);
            }
            (
                Operation::RemoveIdle,
                self.primary,
                Command::RemoveReplica(RemoveReplica {
                    unit: self
                        .configured
                        .as_ref()
                        .context("missing survivor membership")?
                        .unit
                        .clone(),
                    service: self.initial.service.clone(),
                    replica: loss.target.clone(),
                }),
            )
        } else if let Some(repair) = &self.repair {
            if !self.bootstrapped[repair.node] {
                return Ok(None);
            }
            if repair.predecessor == RepairPredecessor::PendingDelete {
                let (unit, replica) = self.deletion_target(repair.node)?;
                (
                    Operation::RepairDelete(repair.node),
                    repair.node,
                    Command::DeleteReplica(DeleteReplica::new(
                        AddInstance {
                            unit,
                            replica,
                            service: self.initial.service.clone(),
                        },
                        false,
                    )),
                )
            } else if repair.built.is_none() {
                (
                    Operation::RepairBuild(repair.node),
                    self.primary,
                    Command::AddReplica(AddReplica {
                        unit: self
                            .configured
                            .as_ref()
                            .context("missing repair base")?
                            .unit
                            .clone(),
                        service: self.initial.service.clone(),
                        replica: repair.target.clone(),
                    }),
                )
            } else {
                let (proposal, message) = self.admission_command()?;
                admission = proposal;
                (Operation::RepairConfigure, self.primary, message)
            }
        } else if self.configured.is_some() {
            return Ok(None);
        } else if self.primary_reply.is_none() {
            (
                Operation::Primary,
                self.primary,
                Command::AddPrimary(self.initial.clone()),
            )
        } else if self.builds.len() < 2 {
            let node = (0..3)
                .filter(|node| *node != self.primary)
                .nth(self.builds.len())
                .context("missing build destination")?;
            let placement = &self.config.nodes[node];
            let request = AddReplica {
                replica: Replica {
                    node: placement.identity.native().map_err(anyhow::Error::msg)?,
                    id: placement.replica_id,
                    instance: placement.replica_instance,
                    current_role: NativeReplicaRole::Idle,
                    state: NativeReplicaState::InBuild,
                    version: self.initial.service.version.clone(),
                    ..Replica::default()
                },
                ..self.initial.clone()
            };
            (
                Operation::Build(node),
                self.primary,
                Command::AddReplica(request),
            )
        } else {
            let (proposal, message) = self.admission_command()?;
            admission = proposal;
            (Operation::Configure, self.primary, message)
        };
        Ok(Some(OperationProposal {
            authority: self.proposal_authority()?,
            operation,
            outbound: Delivery::new(node, generation, command)?,
            admission,
        }))
    }

    /// Freezes an eligible command; exact duplicates leave local retry clocks untouched.
    pub fn accept_operation(&mut self, proposal: OperationProposal, now: Duration) -> Result<()> {
        self.healthy()?;
        ensure!(
            proposal.authority == self.proposal_authority()?,
            "operation proposal targets a different deployment or FM authority"
        );
        if let Some(pending) = &self.pending {
            ensure!(
                pending.operation == proposal.operation && pending.outbound == proposal.outbound,
                "operation proposal differs from the retained native request"
            );
            if let Some(admission) = &proposal.admission {
                ensure!(
                    self.configuration.as_ref() == Some(&admission.configuration),
                    "operation proposal differs from accepted admission"
                );
            }
            return Ok(());
        }
        let expected = self
            .propose_operation()?
            .context("operation is no longer eligible")?;
        ensure!(
            proposal.operation == expected.operation
                && proposal.outbound == expected.outbound
                && (proposal.admission == expected.admission
                    || (expected.admission.is_none()
                        && proposal.admission.as_ref().is_some_and(|admission| {
                            self.configuration.as_ref() == Some(&admission.configuration)
                        }))),
            "operation proposal differs from current authority or native evidence"
        );
        self.validate_time(now)?;
        self.clock(now)?;
        if let Some(admission) = proposal.admission {
            self.accept_admission(admission)?;
        }
        if let Operation::Delete(node) = proposal.operation {
            self.deleting[node] = true;
        }
        self.pending = Some(Pending {
            operation: proposal.operation,
            outbound: proposal.outbound,
            started: now,
            sent: None,
        });
        Ok(())
    }

    /// Returns no proposal until required native work completes, or if already accepted.
    pub fn propose_admission(&self) -> Result<Option<AdmissionProposal>> {
        self.healthy()?;
        if self.retiring_idle().is_some() {
            return Ok(None);
        }
        let configuration = match self.phase() {
            Phase::Configuring => {
                let mut replicas = vec![self
                    .primary_reply
                    .as_ref()
                    .context("missing primary")?
                    .replica
                    .clone()];
                replicas[0].previous_role = NativeReplicaRole::Primary;
                for build in &self.builds {
                    let mut replica = build.replica.clone();
                    replica.previous_role = NativeReplicaRole::Idle;
                    replica.current_role = NativeReplicaRole::Secondary;
                    replicas.push(replica);
                }
                let mut unit = self.initial.unit.clone();
                Self::advance_same_primary_epoch(&mut unit)?;
                Configuration {
                    unit,
                    replicas: ObjectArray(replicas),
                    service: self.initial.service.clone(),
                }
            }
            Phase::Restoring if self.reconfiguration.is_none() => {
                let repair = self.repair.as_ref().context("missing retained repair")?;
                if repair.predecessor == RepairPredecessor::PendingDelete {
                    return Ok(None);
                }
                let Some(built) = &repair.built else {
                    return Ok(None);
                };
                let completed = self.configured.as_ref().context("missing repair base")?;
                let mut unit = completed.unit.clone();
                Self::advance_same_primary_epoch(&mut unit)?;
                let mut replicas = completed.replicas.clone();
                for replica in &mut replicas.0 {
                    replica.previous_role = replica.current_role;
                }
                let mut built = built.replica.clone();
                built.previous_role = NativeReplicaRole::Idle;
                built.current_role = NativeReplicaRole::Secondary;
                replicas.0.push(built);
                if self.lifetime == crate::Lifetime::DisposablePair {
                    // Canonical P/P, S/S, I/S admission. GetLSN samples from the
                    // preceding election are not part of this operation or LFUM.
                    replicas.0.sort_by_key(|r| match r.previous_role {
                        NativeReplicaRole::Primary => 0,
                        NativeReplicaRole::Secondary => 1,
                        _ => 2,
                    });
                    for replica in &mut replicas.0 {
                        replica.first_lsn = -1;
                        replica.last_lsn = -1;
                    }
                }
                Configuration {
                    unit,
                    replicas,
                    service: self.initial.service.clone(),
                }
            }
            _ => return Ok(None),
        };
        let request = DoReconfiguration {
            configuration,
            phase0_duration: i64::MAX,
        };
        if self.configuration.as_ref() == Some(&request) {
            return Ok(None);
        }
        ensure!(
            self.pending.is_none(),
            "admission requires completion of preceding native work"
        );
        Ok(Some(AdmissionProposal {
            authority: self.proposal_authority()?,
            configuration: request,
        }))
    }

    /// Acceptance freezes intent, not membership; only final native completion admits it.
    pub fn accept_admission(&mut self, proposal: AdmissionProposal) -> Result<()> {
        self.healthy()?;
        ensure!(
            proposal.authority == self.proposal_authority()?,
            "admission proposal targets a different deployment or FM authority"
        );
        if self.configuration.as_ref() == Some(&proposal.configuration) {
            return Ok(());
        }
        let expected = self
            .propose_admission()?
            .context("admission proposal is no longer eligible")?;
        ensure!(
            proposal == expected,
            "admission proposal differs from current native completion evidence"
        );
        self.configuration = Some(proposal.configuration);
        Ok(())
    }

    fn admission_command(&self) -> Result<(Option<AdmissionProposal>, Command)> {
        let proposal = self.propose_admission()?;
        let configuration = proposal
            .as_ref()
            .map(|proposal| &proposal.configuration)
            .or(self.configuration.as_ref())
            .context("missing admission intent")?;
        let message = Command::DoReconfiguration(configuration.clone());
        Ok((proposal, message))
    }

    pub fn observe(&mut self, node: usize, message: &Message) -> Result<Option<Message>> {
        let result = (|| {
            let proposal = self.propose_observation(node, message)?;
            self.accept_observation(proposal)
        })();
        if let Err(error) = &result {
            self.fail(format!("{error:#}"));
        }
        result
    }

    fn validate_evidence(&self, evidence: &Evidence) -> Result<()> {
        self.healthy()?;
        let Outbound { node, ref message } = evidence.frame;
        ensure!(
            node < 3 && (!self.disconnected[node] || self.is_lost_pair(node)),
            "foreign or disconnected source node"
        );
        let generation = self.config.generation()?;
        let mut generations = message
            .headers()
            .records()
            .filter(|header| header.id().get() == GENERATION_HEADER);
        if let Some(header) = generations.next() {
            ensure!(
                generations.next().is_none()
                    && wire::decode::<GenerationHeader>(header.value())
                        .map_err(anyhow::Error::msg)?
                        == generation,
                "foreign, stale or duplicate FM generation"
            );
        }
        ensure!(
            message.headers().effective().actor.get() == FM_ACTOR,
            "foreign native FM message actor"
        );
        let report = evidence.report.as_ref();
        ensure!(
            !self.disconnected[node] || matches!(report, Report::ReplicaUp(_)),
            "only a delayed loss report may follow pair disconnect"
        );
        ensure!(
            self.bootstrapped[node] || matches!(report, Report::NodeUp(_) | Report::ReplicaUp(_)),
            "node report arrived before fresh bootstrap completed"
        );
        Ok(())
    }

    /// Validates native evidence and plans replies/decisions without accepting any of them.
    pub fn propose_observation(
        &self,
        node: usize,
        message: &Message,
    ) -> Result<ObservationProposal> {
        self.propose_report(&Evidence::decode(node, message)?)
    }

    pub(crate) fn propose_report(&self, evidence: &Evidence) -> Result<ObservationProposal> {
        self.validate_evidence(evidence)?;
        let node = evidence.frame.node;
        let generation = self.config.generation()?;
        let mut decision = ObservationDecision::NoChange;
        let response = match evidence.report.as_ref() {
            Report::NodeUp(body) => {
                body.validate_fresh_stateless()?;
                let placement = &self.config.nodes[node];
                ensure!(
                    body.node.address == placement.address.ip().to_string()
                        && body.node.cluster_connection_port == u32::from(placement.address.port())
                        && body.node.version == FabricVersionInstance::native_default()
                        && !body.node.name.is_empty()
                        && body.node.node_type == self.lifetime.node_type()
                        && self.node_up[node]
                            .as_ref()
                            .is_none_or(|original| original == &body.node),
                    "NodeUp changed the original node address, version or description"
                );
                let ack = NodeUpAck::fresh_activated(body.node.version.clone(), 0)?;
                decision = ObservationDecision::NodeUp(Box::new(body.clone()));
                Some(Command::NodeUpAck(ack))
            }
            Report::ReplicaUp(body) => {
                ensure!(!body.from_fmm, "foreign replica inventory owner");
                ensure!(
                    self.node_up[node].is_some(),
                    "ReplicaUp arrived before NodeUp"
                );
                let retired = self
                    .retired_losses
                    .iter()
                    .any(|(source, original)| *source == node && original == body);
                ensure!(
                    !self.disconnected[node] || !body.dropped.0.is_empty(),
                    "stale disconnected inventory"
                );
                if !retired && body.replicas.0.is_empty() && body.dropped.0.is_empty() && body.last
                {
                    decision = ObservationDecision::Bootstrap;
                } else if !retired {
                    self.validate_app_host_loss_report(node, body)?;
                    let report = &body.dropped.0[0];
                    if self.deleting[node]
                        || self
                            .repair
                            .as_ref()
                            .is_some_and(|repair| repair.node == node)
                    {
                        ensure!(
                            report.unit == self.deletion_target(node)?.0,
                            "dropped inventory changed the retained deletion epoch"
                        );
                    } else if self.lifetime == crate::Lifetime::DisposablePair {
                        let unit = self.pair_loss_unit(node)?;
                        ensure!(
                            report.unit == *unit,
                            "pair report changed the predecessor epoch"
                        );
                        ensure!(
                            self.pair_loss
                                .as_ref()
                                .and_then(|loss| loss.report.as_ref())
                                .is_none_or(|original| original == body),
                            "changed pair loss report"
                        );
                        decision = ObservationDecision::PairReport(Box::new(body.clone()));
                    } else if let Some(proposal) = self.propose_app_host_loss(node, body)? {
                        decision = ObservationDecision::AppHostLoss(Box::new(proposal));
                    }
                }
                Some(Command::ReplicaUpReply(body.clone()))
            }
            Report::ServiceTypeNotification(body) => {
                ensure!(
                    !body.infos.0.is_empty()
                        && body.infos.0.iter().all(|info| {
                            info.versioned.id == self.initial.service.service_type
                                && info.versioned.version == self.initial.service.version
                        }),
                    "foreign service-type notification"
                );
                Some(Command::ServiceTypeNotificationReply(body.clone()))
            }
            Report::ServiceTypeStatus(enabled, body) => {
                ensure!(
                    !body.types.0.is_empty()
                        && body
                            .types
                            .0
                            .iter()
                            .all(|kind| kind == &self.initial.service.service_type),
                    "foreign service-type status"
                );
                let reply = ServiceTypeUpdateReply {
                    sequence: body.sequence,
                };
                Some(if *enabled {
                    Command::ServiceTypeEnabledReply(reply)
                } else {
                    Command::ServiceTypeDisabledReply(reply)
                })
            }
            Report::ReplicaEndpointUpdated(body) => {
                self.validate_replica(node, &body.replica)?;
                ensure!(
                    body.service == self.initial.service
                        && (body.unit == self.initial.unit
                            || self
                                .configuration
                                .as_ref()
                                .is_some_and(|request| request.configuration.unit == body.unit)
                            || self
                                .configured
                                .as_ref()
                                .is_some_and(|reply| reply.unit == body.unit)
                            || self
                                .candidate_changes
                                .iter()
                                .any(|change| { change.request.configuration.unit == body.unit })),
                    "endpoint report does not match the original service/epoch"
                );
                Some(Command::ReplicaEndpointUpdatedReply(AddInstanceReply {
                    unit: body.unit.clone(),
                    replica: body.replica.clone(),
                    error: 0,
                }))
            }
            Report::ChangeConfiguration(body) => {
                self.propose_candidate_change(node, body)?.map(|proposal| {
                    let reply = Command::ChangeConfigurationReply(proposal.reply.clone());
                    decision = ObservationDecision::CandidateChange(Box::new(proposal));
                    reply
                })
            }
            Report::DoReconfigurationReply(reply) => {
                let retired = self.candidate_changes.iter().any(|change| {
                    change.node == node
                        && Self::loss_completion_matches(reply, &change.request.configuration)
                });
                if !retired && !self.completion_seen(evidence) {
                    decision = match self.pending.as_ref().map(|pending| pending.operation) {
                        Some(Operation::Switchover(_)) => {
                            ObservationDecision::SwitchoverCompletion(Box::new(
                                self.switchover_completion(evidence)?
                                    .context("missing unaccepted handoff completion")?,
                            ))
                        }
                        Some(Operation::Configure) if self.reconfiguration.is_some() => {
                            ObservationDecision::AppHostLossCompletion(Box::new(
                                self.app_host_loss_completion(evidence)?
                                    .context("missing unaccepted application-loss completion")?,
                            ))
                        }
                        Some(Operation::Configure | Operation::RepairConfigure) => {
                            ObservationDecision::AdmissionCompletion(Box::new(
                                self.admission_completion(evidence)?
                                    .context("missing unaccepted admission completion")?,
                            ))
                        }
                        _ => bail!("unexpected configuration completion"),
                    };
                }
                None
            }
            Report::AddPrimaryReply(_)
            | Report::AddReplicaReply(_)
            | Report::RemoveReplicaReply(_)
            | Report::DeleteReplicaReply(_) => {
                if let Some(proposal) = self.lifecycle_completion(evidence)? {
                    decision = ObservationDecision::LifecycleCompletion(Box::new(proposal));
                }
                None
            }
        };
        Ok(ObservationProposal {
            source: self.config.nodes[node]
                .identity
                .native()
                .map_err(anyhow::Error::msg)?,
            authority: self.proposal_authority()?,
            observation: evidence.clone(),
            decision,
            response: response
                .map(|command| Delivery::new(node, generation, command))
                .transpose()?,
        })
    }

    /// Records/accepts current evidence before returning its justified native reply.
    pub fn accept_observation(&mut self, proposal: ObservationProposal) -> Result<Option<Message>> {
        self.accept_report(proposal)?
            .as_ref()
            .map(Delivery::message)
            .transpose()
    }

    pub(crate) fn accept_report(
        &mut self,
        proposal: ObservationProposal,
    ) -> Result<Option<Delivery>> {
        self.healthy()?;
        let node = proposal.observation.frame.node;
        ensure!(
            proposal.authority == self.proposal_authority()?,
            "observation proposal targets a different deployment or FM authority"
        );
        ensure!(
            proposal.source
                == self.config.nodes[node]
                    .identity
                    .native()
                    .map_err(anyhow::Error::msg)?,
            "observation belongs to a different Node incarnation"
        );
        let expected = self.propose_report(&proposal.observation)?;
        ensure!(
            proposal.response == expected.response,
            "observation proposal changed its justified native response"
        );
        if expected.decision != ObservationDecision::NoChange {
            ensure!(
                proposal == expected,
                "observation proposal differs from current native evidence"
            );
            match proposal.decision {
                ObservationDecision::NoChange => {}
                ObservationDecision::NodeUp(body) => self.node_up[node] = Some(body.node),
                ObservationDecision::Bootstrap => self.bootstrapped[node] = true,
                ObservationDecision::AppHostLoss(proposal) => {
                    self.accept_app_host_loss(*proposal)?
                }
                ObservationDecision::PairReport(report) => {
                    self.suspect_pair(node)?.report = Some(*report);
                }
                ObservationDecision::CandidateChange(proposal) => {
                    self.accept_candidate_change(*proposal)?
                }
                ObservationDecision::SwitchoverCompletion(proposal) => {
                    self.accept_switchover_completion(*proposal)?
                }
                ObservationDecision::AdmissionCompletion(proposal) => {
                    self.accept_admission_completion(*proposal)?
                }
                ObservationDecision::AppHostLossCompletion(proposal) => {
                    self.accept_app_host_loss_completion(*proposal)?
                }
                ObservationDecision::LifecycleCompletion(proposal) => {
                    self.accept_lifecycle_completion(*proposal)?
                }
            }
        }
        Ok(expected.response)
    }

    fn retained_candidate_change(
        &self,
        node: usize,
        report: &Configuration,
    ) -> Option<&CandidateChange> {
        self.candidate_changes
            .iter()
            .find(|change| change.node == node && change.report == *report)
    }

    /// Validates the native recommendation without allocating an epoch or resetting retries.
    pub fn propose_candidate_change(
        &self,
        node: usize,
        report: &Configuration,
    ) -> Result<Option<CandidateChangeProposal>> {
        self.healthy()?;
        ensure!(
            node < self.config.nodes.len() && !self.disconnected[node] && self.bootstrapped[node],
            "foreign, disconnected or unregistered candidate-change source"
        );
        if self.retained_candidate_change(node, report).is_some() {
            return Ok(None);
        }
        let Some(Reconfiguration::Failover(candidate)) = self.reconfiguration else {
            bail!("candidate change requires an active Primary failover");
        };
        let pending = self
            .pending
            .as_ref()
            .context("unsolicited candidate change")?;
        ensure!(
            self.phase() == Phase::Reconfiguring
                && node == candidate
                && pending.outbound.node == candidate
                && matches!(pending.operation, Operation::Configure)
                && pending.sent.is_some(),
            "candidate change came from the wrong original channel or operation"
        );
        self.candidate_change(node, report).map(Some)
    }

    fn candidate_change(
        &self,
        node: usize,
        report: &Configuration,
    ) -> Result<CandidateChangeProposal> {
        let request = self
            .configuration
            .as_ref()
            .context("missing failover intent")?;
        ensure!(
            report.unit == request.configuration.unit
                && report.service == request.configuration.service
                && report.replicas.0.len() == request.configuration.replicas.0.len(),
            "candidate change altered the frozen partition, epoch, service or membership"
        );
        let mut selected = None;
        for expected in &request.configuration.replicas.0 {
            let mut matching = report.replicas.0.iter().filter(|r| r.node == expected.node);
            let actual = matching
                .next()
                .context("candidate change omitted an original member")?;
            // ChangeConfiguration reports current roles only. The frozen
            // request, not the recommendation, owns the previous roles.
            let mut projected = expected.clone();
            projected.previous_role = NativeReplicaRole::None;
            projected.first_lsn = actual.first_lsn;
            projected.last_lsn = actual.last_lsn;
            ensure!(
                matching.next().is_none() && projected == *actual,
                "candidate change altered replica identity, roles, state or endpoints"
            );
            if actual.last_lsn >= 0 {
                ensure!(
                    selected.is_none()
                        && actual.first_lsn >= 0
                        && actual.current_role == NativeReplicaRole::Secondary
                        && actual.up
                        && actual.state == NativeReplicaState::Ready,
                    "candidate change must recommend exactly one live Ready Secondary"
                );
                let index = self
                    .config
                    .nodes
                    .iter()
                    .position(|placement| {
                        placement
                            .identity
                            .native()
                            .expect("validated node identity")
                            == actual.node
                    })
                    .context("unknown recommended Secondary")?;
                selected = Some((index, actual));
            } else {
                ensure!(
                    actual.first_lsn == -1 && actual.last_lsn == -1,
                    "candidate change exposed progress for a nonselected member"
                );
            }
        }
        let (selected, sample) =
            selected.context("candidate change omitted its selected Secondary")?;
        ensure!(
            self.candidate_changes
                .iter()
                .filter(|change| {
                    change.request.configuration.unit.previous
                        == request.configuration.unit.previous
                })
                .count()
                < self.config.nodes.len(),
            "native failover candidate redirection budget exhausted"
        );
        let mut next = request.clone();
        next.configuration.unit.current.configuration = next
            .configuration
            .unit
            .current
            .configuration
            .checked_add(0x1_0000_0001)
            .context("candidate redirection epoch overflow")?;
        for replica in &mut next.configuration.replicas.0 {
            if replica.current_role == NativeReplicaRole::Primary {
                replica.current_role = NativeReplicaRole::Secondary;
            }
            if replica.node == sample.node {
                replica.current_role = NativeReplicaRole::Primary;
                (replica.first_lsn, replica.last_lsn) = (sample.first_lsn, sample.last_lsn);
            } else {
                (replica.first_lsn, replica.last_lsn) = (-1, -1);
            }
        }
        let reply = FailoverUnitReply {
            unit: next.configuration.unit.clone(),
            error: 0,
        };
        Ok(CandidateChangeProposal {
            authority: self.proposal_authority()?,
            node,
            report: report.clone(),
            request: request.clone(),
            configuration: next,
            target: selected,
            reply,
        })
    }

    /// Accepts current intent or an exact retained decision without restarting its work.
    pub fn accept_candidate_change(&mut self, proposal: CandidateChangeProposal) -> Result<()> {
        self.healthy()?;
        ensure!(
            proposal.authority == self.proposal_authority()?,
            "candidate-change proposal targets a different deployment or FM authority"
        );
        if let Some(expected) = self.propose_candidate_change(proposal.node, &proposal.report)? {
            ensure!(
                proposal == expected,
                "candidate-change proposal differs from current native intent or recommendation"
            );
        } else {
            let previous = self
                .retained_candidate_change(proposal.node, &proposal.report)
                .context("missing retained candidate decision")?;
            ensure!(
                previous.request == proposal.request && previous.reply == proposal.reply,
                "candidate-change proposal differs from the retained request or acknowledgement"
            );
            return Ok(());
        }
        let outbound = Delivery::new(
            proposal.target,
            self.config.generation()?,
            Command::DoReconfiguration(proposal.configuration.clone()),
        )?;
        self.pending = Some(Pending {
            operation: Operation::Configure,
            outbound,
            started: self.now,
            sent: None,
        });
        self.install_candidate_change(proposal);
        Ok(())
    }

    fn install_candidate_change(&mut self, proposal: CandidateChangeProposal) {
        self.configuration = Some(proposal.configuration);
        self.reconfiguration = Some(Reconfiguration::Failover(proposal.target));
        if self.candidate_changes.len() == REPLAY_HISTORY {
            self.candidate_changes.pop_front();
        }
        self.candidate_changes.push_back(CandidateChange {
            node: proposal.node,
            report: proposal.report,
            request: proposal.request,
            reply: proposal.reply,
        });
    }

    fn loss_completion_matches(reply: &ConfigurationReply, request: &Configuration) -> bool {
        let mut unit = request.unit.clone();
        unit.previous = Epoch::default();
        let survivors: Vec<_> = request
            .replicas
            .0
            .iter()
            .filter(|replica| replica.current_role.is_active())
            .collect();
        reply.error == 0
            && reply.unit == unit
            && reply.replicas.0.len() == 2
            && survivors.len() == 2
            && survivors.iter().all(|replica| {
                reply
                    .replicas
                    .0
                    .iter()
                    .filter(|actual| {
                        actual.node == replica.node
                            && actual.id == replica.id
                            && actual.instance == replica.instance
                            && actual.version == replica.version
                            && actual.previous_role == NativeReplicaRole::None
                            && actual.current_role == replica.current_role
                            && actual.state == NativeReplicaState::Ready
                            && actual.up
                            && !actual.replication_endpoint.is_empty()
                            && if actual.current_role == NativeReplicaRole::Primary {
                                !actual.service_endpoint.is_empty()
                            } else {
                                actual.service_endpoint.is_empty()
                            }
                    })
                    .count()
                    == 1
            })
    }

    fn completion_seen(&self, evidence: &Evidence) -> bool {
        self.completed.iter().any(|completed| {
            completed.node == evidence.frame.node
                && completed.action == std::mem::discriminant(evidence.report.as_ref())
                && completed.body.segments().flatten().eq(evidence
                    .frame
                    .message
                    .body()
                    .segments()
                    .flatten())
        })
    }

    fn record_completion(&mut self, evidence: &Evidence) {
        if self.completed.len() == REPLAY_HISTORY {
            self.completed.pop_front();
        }
        self.completed.push_back(Completion {
            node: evidence.frame.node,
            action: std::mem::discriminant(evidence.report.as_ref()),
            body: evidence.frame.message.body().clone(),
        });
    }

    fn completion_membership(request: &Configuration) -> Configuration {
        let mut expected = request.clone();
        expected.unit.previous = Epoch::default();
        for replica in &mut expected.replicas.0 {
            replica.previous_role = NativeReplicaRole::None;
        }
        expected
    }

    /// Plans completion and repair allocation without advancing Primary, membership or retries.
    pub fn propose_app_host_loss_completion(
        &self,
        node: usize,
        message: &Message,
    ) -> Result<Option<AppHostLossCompletionProposal>> {
        self.app_host_loss_completion(&Evidence::decode(node, message)?)
    }

    fn app_host_loss_completion(
        &self,
        evidence: &Evidence,
    ) -> Result<Option<AppHostLossCompletionProposal>> {
        self.validate_evidence(evidence)?;
        let node = evidence.frame.node;
        let Report::DoReconfigurationReply(reply) = evidence.report.as_ref() else {
            bail!("application-loss completion requires a final configuration reply");
        };
        if self.completion_seen(evidence) {
            return Ok(None);
        }
        let pending = self
            .pending
            .as_ref()
            .context("unsolicited native completion")?;
        ensure!(
            matches!(pending.operation, Operation::Configure),
            "completion does not target retained loss reconfiguration"
        );
        ensure!(
            node == pending.outbound.node,
            "completion came from the wrong original channel"
        );
        let reconfiguration = self
            .reconfiguration
            .context("missing loss reconfiguration")?;
        ensure!(
            self.repair.is_none(),
            "loss completion cannot replace existing repair work"
        );
        let configuration = self
            .configuration
            .as_ref()
            .context("missing frozen configuration")?;
        ensure!(
            reply.error == 0,
            "DoReconfigurationReply failed with native error {}",
            reply.error
        );
        let request = &configuration.configuration;
        ensure!(
            Self::loss_completion_matches(reply, request),
            "loss reconfiguration completion differs from the retained epoch, quorum or original membership"
        );
        if matches!(reconfiguration, Reconfiguration::RemoveSecondary(_)) {
            let mut expected = Self::completion_membership(request);
            expected
                .replicas
                .0
                .retain(|replica| replica.current_role.is_active());
            ensure!(
                expected
                    .replicas
                    .0
                    .iter()
                    .all(|replica| { reply.replicas.0.iter().any(|actual| actual == replica) }),
                "secondary removal changed the admitted primary or survivor endpoints"
            );
        }
        let loss = if let Some(pair) = &self.pair_loss {
            LossCompletion::Pair(
                pair.termination
                    .clone()
                    .context("missing pair termination")?,
            )
        } else {
            let (lost, report) = self
                .losses
                .iter()
                .enumerate()
                .find_map(|(node, report)| report.as_ref().map(|report| (node, report)))
                .context("missing failed replica")?;
            LossCompletion::Application {
                report: report.clone(),
                repair: Box::new(self.fresh_repair(lost)?),
            }
        };
        Ok(Some(AppHostLossCompletionProposal {
            authority: self.proposal_authority()?,
            baseline: self
                .configured
                .as_ref()
                .context("missing loss base")?
                .clone(),
            configuration: configuration.clone(),
            reconfiguration,
            loss,
            completion: evidence.clone(),
            reply: reply.clone(),
        }))
    }

    /// Revalidates completion/allocation together; exact retained duplicates preserve newer work.
    pub fn accept_app_host_loss_completion(
        &mut self,
        proposal: AppHostLossCompletionProposal,
    ) -> Result<()> {
        self.healthy()?;
        ensure!(
            proposal.authority == self.proposal_authority()?,
            "application-loss completion proposal targets a different deployment or FM authority"
        );
        if let Some(expected) = self.app_host_loss_completion(&proposal.completion)? {
            ensure!(
                proposal == expected,
                "application-loss completion proposal differs from current membership, intent or repair allocation"
            );
            if let Reconfiguration::Failover(candidate) = proposal.reconfiguration {
                self.primary = candidate;
            }
            self.configured = Some(proposal.reply);
            self.reconfiguration = None;
            if let LossCompletion::Application { repair, .. } = proposal.loss {
                self.repair = Some(*repair);
            }
            self.record_completion(&proposal.completion);
            self.pending = None;
        }
        Ok(())
    }

    /// Validates final admission evidence without updating membership or repair identities.
    pub fn propose_admission_completion(
        &self,
        node: usize,
        message: &Message,
    ) -> Result<Option<AdmissionCompletionProposal>> {
        self.admission_completion(&Evidence::decode(node, message)?)
    }

    fn admission_completion(
        &self,
        evidence: &Evidence,
    ) -> Result<Option<AdmissionCompletionProposal>> {
        self.validate_evidence(evidence)?;
        let node = evidence.frame.node;
        let Report::DoReconfigurationReply(reply) = evidence.report.as_ref() else {
            bail!("admission completion requires a final configuration reply");
        };
        if self.completion_seen(evidence) {
            return Ok(None);
        }
        let pending = self
            .pending
            .as_ref()
            .context("unsolicited native completion")?;
        ensure!(
            node == pending.outbound.node,
            "completion came from the wrong original channel"
        );
        ensure!(
            self.reconfiguration.is_none(),
            "admission completion cannot accept loss reconfiguration"
        );
        let repair = match pending.operation {
            Operation::Configure => {
                ensure!(
                    self.configured.is_none() && self.repair.is_none(),
                    "bootstrap admission already has completed membership or repair work"
                );
                None
            }
            Operation::RepairConfigure => {
                let repair = self.repair.as_ref().context("missing retained repair")?;
                ensure!(
                    repair.predecessor != RepairPredecessor::PendingDelete && repair.built.is_some() && self.configured.is_some(),
                    "repair admission requires predecessor retirement and actual Ready Idle completion"
                );
                Some(repair.clone())
            }
            _ => bail!("completion does not target retained bootstrap or repair admission"),
        };
        let predecessor_loss = repair
            .as_ref()
            .filter(|repair| repair.predecessor == RepairPredecessor::Deleted)
            .map(|repair| {
                self.losses[repair.node]
                    .clone()
                    .context("missing predecessor loss")
            })
            .transpose()?;
        let configuration = self
            .configuration
            .as_ref()
            .context("missing frozen configuration")?;
        ensure!(
            reply.error == 0,
            "DoReconfigurationReply failed with native error {}",
            reply.error
        );
        let expected = Self::completion_membership(&configuration.configuration);
        ensure!(
            reply.unit == expected.unit
                && reply.replicas.0.len() == 3
                && expected.replicas.0.iter().all(|replica| {
                    reply
                        .replicas
                        .0
                        .iter()
                        .filter(|actual| *actual == replica)
                        .count()
                        == 1
                }),
            "configuration completion differs from the exact frozen native membership"
        );
        Ok(Some(AdmissionCompletionProposal {
            authority: self.proposal_authority()?,
            baseline: self.configured.clone(),
            configuration: configuration.clone(),
            repair,
            predecessor_loss,
            completion: evidence.clone(),
            reply: reply.clone(),
        }))
    }

    /// Accepts current native evidence; exact retained duplicates cannot discharge newer work.
    pub fn accept_admission_completion(
        &mut self,
        proposal: AdmissionCompletionProposal,
    ) -> Result<()> {
        self.healthy()?;
        ensure!(
            proposal.authority == self.proposal_authority()?,
            "admission completion proposal targets a different deployment or FM authority"
        );
        if let Some(expected) = self.admission_completion(&proposal.completion)? {
            ensure!(
                proposal == expected,
                "admission completion proposal differs from current membership or native evidence"
            );
            if let Some(repair) = proposal.repair {
                self.identities[repair.node] = (repair.target.id, repair.target.instance);
                self.repair = None;
                self.idle_loss = None;
                if let Some(loss) = proposal.predecessor_loss {
                    self.losses[repair.node] = None;
                    if self.retired_losses.len() == REPLAY_HISTORY {
                        self.retired_losses.pop_front();
                    }
                    self.retired_losses.push_back((repair.node, loss));
                }
                self.deleting[repair.node] = false;
            }
            self.configured = Some(proposal.reply);
            self.record_completion(&proposal.completion);
            self.pending = None;
        }
        Ok(())
    }

    /// Validates final native evidence without advancing membership or retry state.
    pub fn propose_switchover_completion(
        &self,
        node: usize,
        message: &Message,
    ) -> Result<Option<SwitchoverCompletionProposal>> {
        self.switchover_completion(&Evidence::decode(node, message)?)
    }

    fn switchover_completion(
        &self,
        evidence: &Evidence,
    ) -> Result<Option<SwitchoverCompletionProposal>> {
        self.validate_evidence(evidence)?;
        let node = evidence.frame.node;
        let Report::DoReconfigurationReply(reply) = evidence.report.as_ref() else {
            bail!("handoff completion requires a final configuration reply");
        };
        if self.completion_seen(evidence) {
            return Ok(None);
        }
        let pending = self
            .pending
            .as_ref()
            .context("unsolicited native completion")?;
        let Operation::Switchover(target) = pending.operation else {
            bail!("completion does not target the retained handoff");
        };
        ensure!(
            node == target,
            "completion came from the wrong original channel"
        );
        let switchover = self
            .switchover
            .as_ref()
            .context("missing accepted switchover")?;
        let configuration = self
            .configuration
            .as_ref()
            .context("missing frozen switchover")?;
        let expected = Self::completion_membership(&configuration.configuration);
        ensure!(
            reply.error == 0
                && reply.unit == expected.unit
                && reply.replicas.0.len() == 3
                && expected.replicas.0.iter().all(|replica| {
                    reply.replicas.0.iter().filter(|actual| {
                        let mut normalized = (*actual).clone();
                        normalized.first_lsn = replica.first_lsn;
                        normalized.last_lsn = replica.last_lsn;
                        normalized.service_endpoint = replica.service_endpoint.clone();
                        normalized == *replica
                            && if actual.current_role == NativeReplicaRole::Primary {
                                !actual.service_endpoint.is_empty()
                            } else {
                                actual.service_endpoint.is_empty()
                            }
                    }).count() == 1
                }),
            "switchover completion changed the frozen epoch, identities, roles or endpoints, or failed with native error {}",
            reply.error
        );
        Ok(Some(SwitchoverCompletionProposal {
            authority: self.proposal_authority()?,
            baseline: self
                .configured
                .as_ref()
                .context("missing handoff base")?
                .clone(),
            configuration: configuration.clone(),
            switchover: switchover.clone(),
            completion: evidence.clone(),
            reply: reply.clone(),
        }))
    }

    /// Accepts exact current evidence; retained duplicate completions leave work untouched.
    pub fn accept_switchover_completion(
        &mut self,
        proposal: SwitchoverCompletionProposal,
    ) -> Result<()> {
        self.healthy()?;
        ensure!(
            proposal.authority == self.proposal_authority()?,
            "handoff completion proposal targets a different deployment or FM authority"
        );
        if let Some(expected) = self.switchover_completion(&proposal.completion)? {
            ensure!(
                proposal == expected,
                "handoff completion proposal differs from current membership or accepted intent"
            );
            self.primary = proposal.completion.frame.node;
            self.configured = Some(proposal.reply);
            let mut switchover = proposal.switchover;
            switchover.completed = true;
            self.switchover = Some(switchover);
            self.record_completion(&proposal.completion);
            self.pending = None;
        }
        Ok(())
    }

    /// Validates actual lifecycle completion without recording outcomes or clearing requests.
    pub fn propose_lifecycle_completion(
        &self,
        node: usize,
        message: &Message,
    ) -> Result<Option<LifecycleCompletionProposal>> {
        self.lifecycle_completion(&Evidence::decode(node, message)?)
    }

    fn lifecycle_completion(
        &self,
        evidence: &Evidence,
    ) -> Result<Option<LifecycleCompletionProposal>> {
        self.validate_evidence(evidence)?;
        let node = evidence.frame.node;
        let report = evidence.report.as_ref();
        ensure!(
            matches!(
                report,
                Report::AddPrimaryReply(_)
                    | Report::AddReplicaReply(_)
                    | Report::RemoveReplicaReply(_)
                    | Report::DeleteReplicaReply(_)
            ),
            "lifecycle completion requires a create, build or delete reply"
        );
        if self.completion_seen(evidence) {
            return Ok(None);
        }
        if let (Some(loss), Report::RemoveReplicaReply(reply)) = (&self.idle_loss, report) {
            // The other successful reply shape may arrive after A.3 starts.
            if loss.removed
                && node == self.primary
                && loss.matches_reply(
                    &self.configured.as_ref().context("missing survivors")?.unit,
                    reply,
                )
            {
                return Ok(None);
            }
        }
        if let (Some(loss), Report::AddReplicaReply(reply)) = (&self.idle_loss, report) {
            if node == self.primary
                && reply.unit == self.configured.as_ref().context("missing survivors")?.unit
                && reply.replica.node == loss.target.node
                && reply.replica.id == loss.target.id
                && reply.replica.instance == loss.target.instance
            {
                return Ok(None);
            }
        }
        let pending = self
            .pending
            .as_ref()
            .context("unsolicited native completion")?;
        ensure!(
            node == pending.outbound.node,
            "completion came from the wrong original channel"
        );
        let outcome = match (pending.operation, report) {
            (Operation::RemoveIdle, Report::RemoveReplicaReply(reply)) => {
                let loss = self.retiring_idle().context("missing failed Idle")?;
                let voters = self.configured.as_ref().context("missing survivors")?;
                ensure!(
                    node == self.primary && loss.matches_reply(&voters.unit, reply),
                    "removal did not confirm the exact repair Idle"
                );
                LifecycleCompletion::RemoveIdle
            }
            (Operation::RepairBuild(target), Report::AddReplicaReply(reply)) => {
                let repair = self.repair.as_ref().context("missing retained repair")?;
                ensure!(
                    reply.error == 0
                        && repair.node == target
                        && reply.unit
                            == self
                                .configured
                                .as_ref()
                                .context("missing repair base")?
                                .unit
                        && reply.replica.node == repair.target.node
                        && reply.replica.id == repair.target.id
                        && reply.replica.instance == repair.target.instance
                        && reply.replica.version == repair.target.version
                        && reply.replica.previous_role == NativeReplicaRole::None
                        && reply.replica.current_role == NativeReplicaRole::Idle
                        && reply.replica.state == NativeReplicaState::Ready
                        && reply.replica.up
                        && reply.replica.service_endpoint.is_empty()
                        && !reply.replica.replication_endpoint.is_empty(),
                    "repair build did not complete the exact fresh Ready Idle"
                );
                LifecycleCompletion::RepairBuild(Box::new(reply.clone()))
            }
            (Operation::Primary, Report::AddPrimaryReply(reply))
            | (Operation::Build(_), Report::AddReplicaReply(reply)) => {
                ensure!(
                    reply.error == 0,
                    "{} failed with native error {}",
                    pending.outbound.name(),
                    reply.error
                );
                ensure!(
                    reply.unit == self.initial.unit,
                    "completion changed the original partition/epoch"
                );
                let target = match pending.operation {
                    Operation::Build(target) => target,
                    _ => self.primary,
                };
                self.validate_replica(target, &reply.replica)?;
                ensure!(
                    reply.replica.current_role
                        == if target == self.primary {
                            NativeReplicaRole::Primary
                        } else {
                            NativeReplicaRole::Idle
                        }
                        && reply.replica.state == NativeReplicaState::Ready
                        && reply.replica.up
                        && !reply.replica.replication_endpoint.is_empty()
                        && if target == self.primary {
                            !reply.replica.service_endpoint.is_empty()
                        } else {
                            reply.replica.service_endpoint.is_empty()
                        },
                    "completion is not the exact Ready primary or built Idle"
                );
                if target == self.primary {
                    LifecycleCompletion::Primary(Box::new(reply.clone()))
                } else {
                    LifecycleCompletion::Build(Box::new(reply.clone()))
                }
            }
            (
                Operation::Delete(target) | Operation::RepairDelete(target),
                Report::DeleteReplicaReply(reply),
            ) => {
                ensure!(
                    reply.error == 0,
                    "DeleteReplicaReply failed with native error {}",
                    reply.error
                );
                ensure!(
                    reply.unit == self.deletion_target(target)?.0
                        && reply.replica == self.dropped(target)?,
                    "deletion completion differs from the exact original replica"
                );
                if matches!(pending.operation, Operation::RepairDelete(_)) {
                    ensure!(self.repair.is_some(), "missing retained repair");
                    LifecycleCompletion::RepairDelete(target)
                } else {
                    LifecycleCompletion::Delete(target)
                }
            }
            _ => bail!(
                "unexpected completion for retained {}",
                pending.outbound.name()
            ),
        };
        Ok(Some(LifecycleCompletionProposal {
            authority: self.proposal_authority()?,
            request: pending.outbound.clone(),
            completion: evidence.clone(),
            outcome,
        }))
    }

    /// Records current lifecycle evidence; retained exact replies cannot clear later work.
    pub fn accept_lifecycle_completion(
        &mut self,
        proposal: LifecycleCompletionProposal,
    ) -> Result<()> {
        self.healthy()?;
        ensure!(
            proposal.authority == self.proposal_authority()?,
            "lifecycle completion targets a different deployment or FM authority"
        );
        if let Some(expected) = self.lifecycle_completion(&proposal.completion)? {
            ensure!(
                proposal == expected,
                "lifecycle completion differs from the current exact request"
            );
            match proposal.outcome {
                LifecycleCompletion::RemoveIdle => {
                    self.idle_loss
                        .as_mut()
                        .context("missing failed Idle")?
                        .removed = true;
                }
                LifecycleCompletion::Primary(reply) => self.primary_reply = Some(*reply),
                LifecycleCompletion::Build(reply) => self.builds.push(*reply),
                LifecycleCompletion::RepairBuild(reply) => {
                    self.repair
                        .as_mut()
                        .context("missing retained repair")?
                        .built = Some(*reply);
                }
                LifecycleCompletion::Delete(node) => self.deleted[node] = true,
                LifecycleCompletion::RepairDelete(node) => {
                    let repair = self.repair.as_mut().context("missing retained repair")?;
                    ensure!(
                        repair.node == node,
                        "repair deletion changed its retained target"
                    );
                    repair.predecessor = RepairPredecessor::Deleted;
                }
            }
            self.record_completion(&proposal.completion);
            self.pending = None;
        }
        Ok(())
    }

    fn validate_replica(&self, node: usize, replica: &Replica) -> Result<()> {
        let placement = &self.config.nodes[node];
        let identity = (replica.id, replica.instance);
        let current = self.identities[node];
        let repairing = self.repair.as_ref().is_some_and(|repair| {
            repair.node == node && identity == (repair.target.id, repair.target.instance)
        });
        ensure!(
            replica.node == placement.identity.native().map_err(anyhow::Error::msg)?
                && (identity == current || repairing)
                && replica.version == self.initial.service.version,
            "foreign node, replica instance or package version"
        );
        Ok(())
    }

    fn validate_app_host_loss_report(&self, node: usize, report: &ReplicaUp) -> Result<()> {
        ensure!(
            node < self.config.nodes.len()
                && (!self.disconnected[node] || self.is_lost_pair(node))
                && self.node_up[node].is_some(),
            "foreign, disconnected or unregistered loss source"
        );
        ensure!(
            !report.from_fmm
                && !report.last
                && report.replicas.0.is_empty()
                && report.dropped.0.len() == 1,
            "unsupported replica inventory"
        );
        let dropped = &report.dropped.0[0];
        ensure!(
            dropped.service == self.initial.service
                && dropped.intermediate == Epoch::default()
                && !dropped.report_from_primary
                && !dropped.local_deleted
                && dropped.replicas.0.len() == 1
                && dropped.replicas.0[0].intermediate_role == NativeReplicaRole::None
                && dropped.replicas.0[0].description == self.dropped(node)?,
            "dropped inventory does not match the exact original replica"
        );
        Ok(())
    }

    /// Returns no proposal for the same currently retained application-loss report.
    pub fn propose_app_host_loss(
        &self,
        node: usize,
        report: &ReplicaUp,
    ) -> Result<Option<AppHostLossProposal>> {
        self.healthy()?;
        self.validate_app_host_loss_report(node, report)?;
        ensure!(
            self.lifetime == crate::Lifetime::FixedNode,
            "disposable pair loss requires verified termination, not application-only repair"
        );
        if let Some(original) = &self.losses[node] {
            ensure!(
                original == report,
                "changed original application-loss report"
            );
            return Ok(None);
        }
        ensure!(
            self.switchover.as_ref().is_none_or(|swap| swap.completed),
            "application loss during planned switchover is not qualified"
        );
        ensure!(
            self.phase() == Phase::Serving && self.pending.is_none(),
            "only verified Serving application loss admits repair; bootstrap and interrupted reconfiguration are unsupported"
        );
        let completed = self
            .configured
            .as_ref()
            .context("missing committed history")?;
        ensure!(
            report.dropped.0[0].unit == completed.unit
                && completed.unit.previous == Epoch::default()
                && completed.replicas.0.len() == 3
                && completed.replicas.0.iter().all(|replica| {
                    replica.up
                        && replica.state == NativeReplicaState::Ready
                        && replica.current_role.is_active()
                })
                && self.losses.iter().all(Option::is_none),
            "application loss has stale history or insufficient original quorum"
        );
        let (configuration, reconfiguration) = self.loss_configuration(node, completed)?;
        Ok(Some(AppHostLossProposal {
            authority: self.proposal_authority()?,
            node,
            report: report.clone(),
            baseline: completed.clone(),
            configuration,
            reconfiguration,
        }))
    }

    fn loss_configuration(
        &self,
        node: usize,
        completed: &ConfigurationReply,
    ) -> Result<(DoReconfiguration, Reconfiguration)> {
        let reconfiguration = if node == self.primary {
            Reconfiguration::Failover(
                (0..3)
                    .find(|index| *index != node)
                    .context("no original failover candidate")?,
            )
        } else {
            Reconfiguration::RemoveSecondary(node)
        };
        let mut configuration = Configuration {
            unit: completed.unit.clone(),
            replicas: completed.replicas.clone(),
            service: self.initial.service.clone(),
        };
        match reconfiguration {
            Reconfiguration::Failover(_) => {
                configuration.unit.previous = configuration.unit.current;
                configuration.unit.current.configuration = configuration
                    .unit
                    .current
                    .configuration
                    .checked_add(0x1_0000_0001)
                    .context("failover configuration epoch overflow")?;
            }
            Reconfiguration::RemoveSecondary(_) => {
                Self::advance_same_primary_epoch(&mut configuration.unit)?;
            }
        }
        for replica in &mut configuration.replicas.0 {
            replica.previous_role = replica.current_role;
            if replica.node
                == self.config.nodes[node]
                    .identity
                    .native()
                    .map_err(anyhow::Error::msg)?
            {
                replica.current_role = NativeReplicaRole::None;
                replica.up = false;
                replica.state = NativeReplicaState::Dropped;
            } else if let Reconfiguration::Failover(candidate) = reconfiguration {
                if replica.node
                    == self.config.nodes[candidate]
                        .identity
                        .native()
                        .map_err(anyhow::Error::msg)?
                {
                    replica.current_role = NativeReplicaRole::Primary;
                }
            }
            if matches!(reconfiguration, Reconfiguration::Failover(_)) {
                // GetLSN and PC/CC quorum selection belong to native RA, not FM guesses.
                replica.first_lsn = -1;
                replica.last_lsn = -1;
            }
        }
        Ok((
            DoReconfiguration {
                configuration,
                phase0_duration: i64::MAX,
            },
            reconfiguration,
        ))
    }

    /// Revalidates the decision; an already retained report cannot replace current intent.
    pub fn accept_app_host_loss(&mut self, proposal: AppHostLossProposal) -> Result<()> {
        self.healthy()?;
        ensure!(
            proposal.authority == self.proposal_authority()?,
            "application-loss proposal targets a different deployment or FM authority"
        );
        if let Some(expected) = self.propose_app_host_loss(proposal.node, &proposal.report)? {
            ensure!(
                proposal == expected,
                "application-loss proposal differs from the current completed membership"
            );
            self.configuration = Some(proposal.configuration);
            self.losses[proposal.node] = Some(proposal.report);
            self.reconfiguration = Some(proposal.reconfiguration);
        }
        Ok(())
    }

    fn advance_same_primary_epoch(unit: &mut FailoverUnit) -> Result<()> {
        unit.previous = unit.current;
        unit.current.configuration = unit
            .current
            .configuration
            .checked_add(1)
            .context("same-primary configuration epoch overflow")?;
        ensure!(
            unit.previous.configuration & !0xffff_ffff == unit.current.configuration & !0xffff_ffff,
            "same-primary configuration epoch exhausted"
        );
        Ok(())
    }

    fn fresh_repair(&self, node: usize) -> Result<Repair> {
        let next = crate::next_replica_identity(self.identities.iter().copied())?;
        let mut placement = self.config.nodes[node].clone();
        placement.replica_id = next.replica_id;
        placement.replica_instance = next.replica_instance;
        Ok(Repair {
            node,
            target: repair_target(&placement, &self.initial.service)?,
            predecessor: RepairPredecessor::PendingDelete,
            built: None,
        })
    }

    fn deletion_target(&self, node: usize) -> Result<(FailoverUnit, Replica)> {
        if let Some(report) = &self.losses[node] {
            return Ok((report.dropped.0[0].unit.clone(), self.dropped(node)?));
        }
        let completed = self
            .configured
            .as_ref()
            .context("missing completed configuration")?;
        let replica = completed
            .replicas
            .0
            .iter()
            .find(|replica| {
                replica.node
                    == self.config.nodes[node]
                        .identity
                        .native()
                        .expect("validated node identity")
            })
            .context("completed configuration omitted an original live node")?;
        Ok((completed.unit.clone(), replica.clone()))
    }

    fn dropped(&self, node: usize) -> Result<Replica> {
        let placement = &self.config.nodes[node];
        Ok(Replica {
            node: placement.identity.native().map_err(anyhow::Error::msg)?,
            id: self.identities[node].0,
            instance: self.identities[node].1,
            up: false,
            state: NativeReplicaState::Dropped,
            ..Replica::default()
        })
    }

    /// Returns no proposal for an already accepted matching handoff.
    pub fn propose_switchover(
        &self,
        target_node_id: &str,
        previous_configuration_epoch: i64,
    ) -> Result<Option<SwitchoverProposal>> {
        self.healthy()?;
        if let Some(swap) = self
            .switchover
            .as_ref()
            .filter(|swap| swap.previous_configuration_epoch == previous_configuration_epoch)
        {
            ensure!(
                swap.target_node_id == target_node_id,
                "accepted switchover cannot be retargeted"
            );
            return Ok(None);
        }
        ensure!(
            self.phase() == Phase::Serving && self.pending.is_none(),
            "switchover requires healthy completed Serving membership"
        );
        let target = self
            .config
            .nodes
            .iter()
            .position(|node| node.identity.id == target_node_id)
            .context("switchover target is not an original node")?;
        ensure!(
            target != self.primary,
            "switchover target is already Primary"
        );
        let completed = self
            .configured
            .as_ref()
            .context("missing admitted membership")?;
        ensure!(
            completed.unit.previous == Epoch::default()
                && completed.unit.current.data_loss == self.initial.unit.current.data_loss
                && completed.unit.current.configuration == previous_configuration_epoch
                && completed.unit.target == 3
                && completed.unit.minimum == 2
                && completed.replicas.0.len() == 3
                && completed.replicas.0.iter().all(|r| {
                    r.up && r.state == NativeReplicaState::Ready && r.current_role.is_active()
                })
                && self.losses.iter().all(Option::is_none),
            "switchover requires the exact current healthy completed 3/2 membership"
        );
        let mut configuration = Configuration {
            unit: completed.unit.clone(),
            service: self.initial.service.clone(),
            replicas: completed.replicas.clone(),
        };
        configuration.unit.previous = configuration.unit.current;
        configuration.unit.current.configuration = configuration
            .unit
            .current
            .configuration
            .checked_add(0x1_0000_0001)
            .context("switchover epoch overflow")?;
        let target_node = self.config.nodes[target]
            .identity
            .native()
            .map_err(anyhow::Error::msg)?;
        for replica in &mut configuration.replicas.0 {
            replica.previous_role = replica.current_role;
            replica.current_role = if replica.node == target_node {
                NativeReplicaRole::Primary
            } else {
                NativeReplicaRole::Secondary
            };
            replica.service_endpoint.clear();
            replica.first_lsn = -1;
            replica.last_lsn = -1;
        }
        let configuration_epoch = configuration.unit.current.configuration;
        Ok(Some(SwitchoverProposal {
            authority: self.proposal_authority()?,
            baseline: completed.clone(),
            configuration: DoReconfiguration {
                configuration,
                phase0_duration: i64::MAX,
            },
            switchover: Switchover {
                source_node_id: self.config.nodes[self.primary].identity.id.clone(),
                target_node_id: target_node_id.into(),
                previous_configuration_epoch,
                configuration_epoch,
                completed: false,
            },
        }))
    }

    /// Accepts a current proposal or exact retained duplicate without restarting retries.
    pub fn accept_switchover(&mut self, proposal: SwitchoverProposal, now: Duration) -> Result<()> {
        self.healthy()?;
        ensure!(
            proposal.authority == self.proposal_authority()?,
            "switchover proposal targets a different deployment or FM authority"
        );
        if let Some(expected) = self.propose_switchover(
            &proposal.switchover.target_node_id,
            proposal.switchover.previous_configuration_epoch,
        )? {
            ensure!(
                proposal == expected,
                "switchover proposal differs from the current completed membership"
            );
            self.clock(now)?;
            self.configuration = Some(proposal.configuration);
            self.switchover = Some(proposal.switchover);
        } else {
            let accepted = self
                .switchover
                .as_ref()
                .context("missing accepted switchover")?;
            let mut intent = proposal.switchover;
            intent.completed = accepted.completed;
            ensure!(
                intent == *accepted && self.configuration.as_ref() == Some(&proposal.configuration),
                "switchover proposal differs from the accepted handoff"
            );
        }
        Ok(())
    }

    pub fn request_switchover(
        &mut self,
        target_node_id: &str,
        previous_configuration_epoch: i64,
        now: Duration,
    ) -> Result<()> {
        if let Some(proposal) =
            self.propose_switchover(target_node_id, previous_configuration_epoch)?
        {
            self.accept_switchover(proposal, now)?;
        }
        Ok(())
    }

    pub fn request_shutdown(&mut self, now: Duration) -> Result<()> {
        let result = (|| {
            let proposal = self.propose_shutdown()?;
            self.accept_shutdown(proposal, now)
        })();
        if let Err(error) = &result {
            self.fail(format!("{error:#}"));
        }
        result
    }

    pub fn propose_shutdown(&self) -> Result<ShutdownProposal> {
        self.healthy()?;
        ensure!(
            matches!(self.phase(), Phase::Serving | Phase::Degraded),
            "shutdown before initial create completes requires external node teardown"
        );
        Ok(ShutdownProposal {
            authority: self.proposal_authority()?,
            baseline: self
                .configured
                .as_ref()
                .context("missing shutdown membership")?
                .clone(),
        })
    }

    pub fn accept_shutdown(&mut self, proposal: ShutdownProposal, now: Duration) -> Result<()> {
        self.healthy()?;
        ensure!(
            proposal.authority == self.proposal_authority()?
                && self.configured.as_ref() == Some(&proposal.baseline),
            "shutdown proposal differs from current FM authority or completed membership"
        );
        if self.stopping_at.is_none() {
            ensure!(
                proposal == self.propose_shutdown()?,
                "shutdown proposal is no longer eligible"
            );
            self.clock(now)?;
            self.stopping_at = Some(now);
        }
        Ok(())
    }

    pub(crate) fn is_lost_pair(&self, node: usize) -> bool {
        self.pair_loss
            .as_ref()
            .is_some_and(|loss| loss.node == node)
    }

    pub(crate) fn placement(&self, node: usize) -> &crate::Placement {
        &self.config.nodes[node]
    }

    fn replacement(&self) -> Option<&PairReplacement> {
        match &self.repair.as_ref()?.predecessor {
            RepairPredecessor::Terminated { assignment, .. } => Some(assignment),
            _ => None,
        }
    }

    fn reserved_successor(&self) -> Option<&ReplicaIdentity> {
        self.pair_loss
            .as_ref()
            .and_then(|loss| loss.reserved.as_ref())
            .or_else(|| self.retiring_idle().and_then(|loss| loss.reserved.as_ref()))
    }

    fn retiring_idle(&self) -> Option<&IdleLoss> {
        self.idle_loss.as_ref().filter(|loss| {
            self.repair
                .as_ref()
                .is_some_and(|repair| repair.target.node == loss.target.node)
        })
    }

    pub(crate) fn idle_permit_budget(&self) -> Option<Duration> {
        if !self.config.retry_failed_idle || self.replacement().is_none() {
            return None;
        }
        let start = self
            .retiring_idle()
            .map(|loss| loss.started)
            .or_else(|| self.pending.as_ref().map(|p| p.started))
            .unwrap_or(self.now);
        Some(
            Duration::from_millis(self.config.operation_timeout_ms)
                .saturating_sub(self.now - start),
        )
    }

    pub(crate) fn suspend_idle(&mut self) -> Result<()> {
        if self.retiring_idle().is_some() {
            return Ok(());
        }
        let pair = self.replacement().context("missing repair assignment")?;
        let repair = self.repair.as_ref().context("missing repair")?;
        ensure!(
            self.config.retry_failed_idle
                && self.idle_loss.is_none()
                && pair.predecessor.placement.identity.instance == 1
                && self.authority_projection().accepted.is_none()
                && self.stopping_at.is_none()
                && (self
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.operation == Operation::RepairBuild(repair.node))
                    || (self.pending.is_none() && repair.built.is_some())),
            "only the first unadmitted repair build can be retired"
        );
        self.idle_loss = Some(IdleLoss {
            reserved: None,
            original: pair.predecessor.clone(),
            target: dropped_idle(
                repair
                    .built
                    .as_ref()
                    .map_or(&repair.target, |reply| &reply.replica)
                    .clone(),
            ),
            started: self.now,
            termination: None,
            retried: false,
            removed: false,
        });
        self.pending = None;
        Ok(())
    }

    fn retire_idle(&mut self, receipt: PairTermination) -> Result<()> {
        let pair = self.replacement().context("missing repair assignment")?;
        ensure!(
            receipt.deployment == self.config.deployment
                && receipt.partition == self.config.partition
                && receipt.placement == pair.replacement
                && receipt.configuration_epoch == pair.removal_epoch
                && receipt.host_pid > 1
                && receipt.application_pid > 1
                && receipt.host_pid != receipt.application_pid,
            "invalid failed Idle termination"
        );
        self.suspend_idle()?;
        let loss = self.idle_loss.as_mut().context("missing failed Idle")?;
        ensure!(
            loss.termination.as_ref().is_none_or(|old| old == &receipt),
            "changed Idle termination"
        );
        loss.termination = Some(receipt);
        self.disconnected[self.repair.as_ref().unwrap().node] = true;
        Ok(())
    }

    /// Rebind one slot only after the exact two-survivor completion. The
    /// successor must still complete fresh NodeUp and empty inventory.
    pub fn begin_pair_repair(
        &mut self,
        predecessor: PairTermination,
        removal_epoch: i64,
    ) -> Result<Option<usize>> {
        self.begin_pair_repair_at(predecessor, removal_epoch, None)
    }

    fn begin_pair_repair_at(
        &mut self,
        predecessor: PairTermination,
        removal_epoch: i64,
        ip: Option<std::net::Ipv4Addr>,
    ) -> Result<Option<usize>> {
        self.healthy()?;
        let ip = ip.unwrap_or(*predecessor.placement.address.ip());
        if let Some(pair) = self
            .replacement()
            .filter(|pair| pair.predecessor == predecessor)
        {
            ensure!(
                pair.removal_epoch == removal_epoch && *pair.replacement.address.ip() == ip,
                "conflicting pair replacement request"
            );
            return Ok(None);
        }
        ensure!(
            self.pending.is_none(),
            "pair replacement overlaps native work"
        );
        let (node, termination) = if let Some(loss) = self.retiring_idle() {
            ensure!(loss.removed, "missing native Idle removal");
            (self.repair.as_ref().unwrap().node, &loss.termination)
        } else {
            ensure!(
                self.phase() == Phase::Degraded,
                "pair replacement requires completed survivor removal"
            );
            let loss = self.pair_loss.as_ref().context("missing pair loss")?;
            (loss.node, &loss.termination)
        };
        let completed = self
            .configured
            .as_ref()
            .context("missing survivor membership")?;
        ensure!(
            termination.as_ref() == Some(&predecessor)
                && self.disconnected[node]
                && completed.unit.current.configuration == removal_epoch
                && completed.replicas.0.len() == 2,
            "pair replacement changed the predecessor or survivor epoch"
        );
        let survivors =
            std::array::from_fn(|i| self.config.nodes[if i < node { i } else { i + 1 }].clone());
        let assignment = PairReplacement::allocate(predecessor, removal_epoch, survivors, ip)?;
        if let Some(reserved) = self.reserved_successor() {
            ensure!(
                assignment.replacement.replica_id == reserved.replica_id
                    && assignment.replacement.replica_instance == reserved.replica_instance,
                "replacement changed its committed replica identity"
            );
        }
        ensure!(
            assignment.replacement.address != self.config.fm.address,
            "replacement collides with FM"
        );
        let target = repair_target(&assignment.replacement, &self.initial.service)?;
        self.config.nodes[node] = assignment.replacement.clone();
        self.repair = Some(Repair {
            node,
            target,
            built: None,
            predecessor: RepairPredecessor::Terminated {
                assignment: Box::new(assignment),
                started: self.now,
            },
        });
        self.pair_loss = None;
        self.disconnected[node] = false;
        self.node_up[node] = None;
        self.bootstrapped[node] = false;
        Ok(Some(node))
    }

    pub(crate) fn superseded(&self, receipt: &PairTermination) -> bool {
        receipt.deployment == self.config.deployment
            && receipt.partition == self.config.partition
            && self.config.nodes.iter().any(|current| {
                current.identity.id == receipt.placement.identity.id
                    && current.identity.instance > receipt.placement.identity.instance
            })
    }

    fn terminated(&self, node: usize) -> bool {
        self.pair_loss
            .as_ref()
            .is_some_and(|loss| loss.node == node && loss.termination.is_some())
    }

    fn pair_loss_unit(&self, node: usize) -> Result<&FailoverUnit> {
        ensure!(
            self.lifetime == crate::Lifetime::DisposablePair,
            "not a disposable pair"
        );
        if let Some(loss) = &self.pair_loss {
            ensure!(loss.node == node, "another pair failed before repair");
            return Ok(&loss.unit);
        }
        if let Some(pair) = self
            .replacement()
            .filter(|p| p.replacement == self.config.nodes[node])
        {
            let target = &pair.replacement;
            bail!(
                "replacement replica {}/{} on {} unavailable before admission was confirmed; cannot allocate another pair",
                target.replica_id, target.replica_instance, target.identity.id
            );
        }
        ensure!(
            self.phase() == Phase::Serving && self.pending.is_none(),
            "pair loss requires stable Serving membership"
        );
        let completed = self
            .configured
            .as_ref()
            .context("missing completed membership")?;
        let placement = &self.config.nodes[node];
        let instance = placement.identity.native().map_err(anyhow::Error::msg)?;
        ensure!(
            completed.unit.previous == Epoch::default()
                && completed.replicas.0.len() == 3
                && completed.replicas.0.iter().all(|replica| replica.up
                    && replica.current_role.is_active()
                    && replica.state == NativeReplicaState::Ready)
                && completed
                    .replicas
                    .0
                    .iter()
                    .any(|replica| replica.node == instance
                        && replica.id == placement.replica_id
                        && replica.instance == placement.replica_instance),
            "pair loss does not match stable three-member configuration"
        );
        Ok(&completed.unit)
    }

    fn suspect_pair(&mut self, node: usize) -> Result<&mut PairLoss> {
        let unit = self.pair_loss_unit(node)?.clone();
        Ok(self.pair_loss.get_or_insert(PairLoss {
            node,
            unit,
            report: None,
            termination: None,
            reserved: None,
        }))
    }

    /// Accept only the process owner's evidence for the exact current assignment.
    /// Replays return the same slot without starting a second transition.
    pub fn confirm_pair_termination(&mut self, receipt: PairTermination) -> Result<usize> {
        self.healthy()?;
        ensure!(
            receipt.deployment == self.config.deployment
                && receipt.partition == self.config.partition
                && receipt.host_pid != 0
                && receipt.application_pid != 0
                && receipt.host_pid != receipt.application_pid,
            "foreign or invalid pair termination"
        );
        let node = self
            .config
            .nodes
            .iter()
            .position(|placement| *placement == receipt.placement)
            .context("stale or foreign pair incarnation")?;
        let unit = self.pair_loss_unit(node)?;
        ensure!(
            receipt.configuration_epoch == unit.current.configuration,
            "stale pair termination epoch"
        );
        if let Some(original) = self
            .pair_loss
            .as_ref()
            .and_then(|loss| loss.termination.as_ref())
        {
            ensure!(*original == receipt, "changed pair termination receipt");
            return Ok(node);
        }
        let (configuration, reconfiguration) = self.loss_configuration(
            node,
            self.configured.as_ref().context("missing membership")?,
        )?;
        self.suspect_pair(node)?.termination = Some(receipt);
        self.disconnected[node] = true;
        self.configuration = Some(configuration);
        self.reconfiguration = Some(reconfiguration);
        Ok(node)
    }

    pub fn disconnected(&mut self, node: usize) -> Result<()> {
        self.healthy()?;
        ensure!(node < 3, "foreign disconnected node");
        if !self.deleted[node] {
            if self.lifetime == crate::Lifetime::DisposablePair {
                if self.config.retry_failed_idle
                    && self
                        .replacement()
                        .is_some_and(|p| p.replacement == self.config.nodes[node])
                {
                    if let Err(error) = self.suspend_idle() {
                        self.fail(format!("pair {node} channel lost: {error:#}"));
                        return Err(error);
                    }
                    self.disconnected[node] = true;
                    return Ok(());
                }
                if let Err(error) = self.suspect_pair(node) {
                    self.fail(format!("pair {node} channel lost: {error:#}"));
                    return Err(error);
                }
            } else {
                self.fail(format!(
                    "original node {node} channel lost; reconnect and promotion are unsupported"
                ));
                self.healthy()?;
            }
        }
        self.disconnected[node] = true;
        Ok(())
    }
}
