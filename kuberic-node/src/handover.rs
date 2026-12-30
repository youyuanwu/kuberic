use std::{collections::VecDeque, time::Duration};

use fube_node::control::wire::{self, Link, Target, Targets};
use fube_ra::protocol::*;
use kuberic_fm::Recovery;
use tokio::time::Instant;

use crate::{err, observer::pairs::Grant, ra, Config, Fm, Host, Incoming, Node, Result};

// A completed failover keeps the earlier admission in `reconfiguration`.
// Only the swap intent can replay that epoch without starting new work.
fn retained_request(state: &ra::EntityState) -> Result<&Configuration> {
    let completed = state
        .reconfiguration
        .as_ref()
        .filter(|r| r.stage == ra::ConfigurationStage::Complete && r.error == 0)
        .ok_or("missing completed configuration")?;
    let epoch = state.body.unit.current;
    if let Some(swap) = &state.swap {
        if !swap.failover
            || swap.stage != ra::SwapStage::Complete
            || swap.error != 0
            || swap.body.unit.current.configuration > epoch.configuration
        {
            return Err("unresolved or conflicting Primary transition".into());
        }
        if swap.body.unit.current == epoch {
            if swap.intent.unit.current != epoch
                || swap.intent.unit.previous != completed.request.unit.current
                || swap.body.unit != state.body.unit
                || swap.body.replicas.0.len() != 2
                || state
                    .primary_deactivation
                    .is_none_or(|(e, lsn)| e != epoch || lsn < 0)
            {
                return Err("missing completed failover history".into());
            }
            return Ok(&swap.intent);
        }
    }
    if completed.request.unit.current != epoch {
        return Err("stale completed configuration".into());
    }
    Ok(&completed.request)
}

// The new owner has no committed winner yet. Require the original candidate's
// successful progress exchange, not a new GetLSN round or a role alone.
fn promotion_progress(result: &Configuration, local: &Replica, remote: &Replica) -> bool {
    result.replicas.0.len() == 2
        && [
            (NativeReplicaRole::Primary, local),
            (NativeReplicaRole::Secondary, remote),
        ]
        .into_iter()
        .all(|(role, sample)| {
            sample.first_lsn >= 0
                && sample.last_lsn >= 0
                && result.replicas.0.iter().any(|voter| {
                    voter.current_role == role
                        && voter.node == sample.node
                        && voter.id == sample.id
                        && voter.instance == sample.instance
                        && voter.first_lsn >= 0
                        && voter.last_lsn >= 0
                })
        })
}

// The completed swap retains election progress. The subsequent admission
// deliberately omits those samples, but must preserve both voters and endpoints.
fn promotion_matches(
    initial: &Configuration,
    intent: &Configuration,
    result: &Configuration,
    request: &Configuration,
) -> bool {
    let [primary, survivor, fresh] = request.replicas.0.as_slice() else {
        return false;
    };
    let [old, candidate, other] = intent.replicas.0.as_slice() else {
        return false;
    };
    let mut expected_unit = request.unit.clone();
    expected_unit.current = request.unit.previous;
    expected_unit.previous = Epoch::default();
    if result.unit != expected_unit
        || result.service != request.service
        || result.replicas.0.len() != 2
        || primary.service_endpoint.is_empty()
        || old.node.id != fresh.node.id
        || old.node.instance.checked_add(1) != Some(fresh.node.instance)
        || old.previous_role != NativeReplicaRole::Primary
        || old.current_role != NativeReplicaRole::None
        || old.up
        || old.state != NativeReplicaState::Dropped
        || old.service_endpoint.is_empty()
        || request.unit.current.data_loss != request.unit.previous.data_loss
    {
        return false;
    }
    expected_unit.previous = initial.unit.current;
    if intent.unit != expected_unit
        || intent.service != request.service
        || initial.service != request.service
        || initial.unit.current.data_loss != intent.unit.current.data_loss
        || initial
            .unit
            .current
            .configuration
            .checked_add(0x1_0000_0001)
            != Some(intent.unit.current.configuration)
        || intent.unit.current.configuration.checked_add(1)
            != Some(request.unit.current.configuration)
        || initial.replicas.0.len() != 3
    {
        return false;
    }
    for (prior, next) in initial.replicas.0.iter().zip(&intent.replicas.0) {
        let mut expected = prior.clone();
        expected.previous_role = prior.current_role;
        expected.first_lsn = -1;
        expected.last_lsn = -1;
        if prior.node == old.node {
            expected.current_role = NativeReplicaRole::None;
            expected.up = false;
            expected.state = NativeReplicaState::Dropped;
        } else if prior.node == primary.node {
            expected.current_role = NativeReplicaRole::Primary;
        }
        if *next != expected {
            return false;
        }
    }
    [(candidate, primary), (other, survivor)]
        .into_iter()
        .all(|(elected, voter)| {
            if elected.node != voter.node
                || elected.id != voter.id
                || elected.instance != voter.instance
                || elected.previous_role != NativeReplicaRole::Secondary
                || elected.current_role != voter.current_role
                || elected.replication_endpoint != voter.replication_endpoint
            {
                return false;
            }
            result.replicas.0.iter().any(|actual| {
                let mut stable = actual.clone();
                stable.previous_role = stable.current_role;
                stable.first_lsn = -1;
                stable.last_lsn = -1;
                actual.previous_role == NativeReplicaRole::None
                    && actual.first_lsn >= 0
                    && actual.last_lsn >= 0
                    && stable == *voter
            })
        })
}

#[test]
fn promotion_history_binds_both_voters_and_the_retired_primary() {
    use NativeReplicaRole::{Idle, Primary, Secondary};
    let mut initial = Configuration::default();
    initial.unit.current = Epoch {
        data_loss: 1,
        configuration: 0x1_0000_0002,
    };
    for id in 1..=3 {
        initial.replicas.0.push(Replica {
            node: NodeInstance {
                id: [id; 16],
                instance: 1,
            },
            id: i64::from(id) * 10,
            instance: 1,
            current_role: if id == 1 { Primary } else { Secondary },
            replication_endpoint: format!("replication-{id}"),
            service_endpoint: if id == 1 {
                "original".into()
            } else {
                String::new()
            },
            ..Default::default()
        });
    }
    let mut intent = initial.clone();
    intent.unit.previous = initial.unit.current;
    intent.unit.current.configuration = 0x2_0000_0003;
    for r in &mut intent.replicas.0 {
        r.previous_role = r.current_role;
    }
    let lost = &mut intent.replicas.0[0];
    lost.current_role = NativeReplicaRole::None;
    lost.state = NativeReplicaState::Dropped;
    lost.up = false;
    intent.replicas.0[1].current_role = Primary;
    let mut result = intent.clone();
    result.unit.previous = Epoch::default();
    result.replicas.0.remove(0);
    result.replicas.0[0].service_endpoint = "winner".into();
    for r in &mut result.replicas.0 {
        r.previous_role = NativeReplicaRole::None;
        r.first_lsn = 1;
        r.last_lsn = 7;
    }
    let mut request = result.clone();
    let local = &result.replicas.0[0];
    let remote = &result.replicas.0[1];
    assert!(promotion_progress(&result, local, remote));
    assert!(!promotion_progress(&result, remote, local));
    let mut stale = remote.clone();
    stale.instance += 1;
    assert!(!promotion_progress(&result, local, &stale));
    let mut missing = local.clone();
    missing.last_lsn = -1;
    assert!(!promotion_progress(&result, &missing, remote));
    request.unit.previous = result.unit.current;
    request.unit.current.configuration += 1;
    for r in &mut request.replicas.0 {
        r.previous_role = r.current_role;
        r.first_lsn = -1;
        r.last_lsn = -1;
    }
    request.replicas.0.push(Replica {
        node: NodeInstance {
            id: [1; 16],
            instance: 2,
        },
        id: 31,
        instance: 31,
        previous_role: Idle,
        current_role: Secondary,
        ..Default::default()
    });
    assert!(promotion_matches(&initial, &intent, &result, &request));
    for fault in 0..7 {
        let mut intent = intent.clone();
        let mut result = result.clone();
        match fault {
            0 => intent.unit.previous.configuration -= 1,
            1 => intent.replicas.0[0].instance += 1,
            2 => intent.replicas.0.swap(1, 2),
            3 => result.unit.current.configuration += 1,
            4 => result.replicas.0[0].service_endpoint = "other".into(),
            5 => result.replicas.0[1].replication_endpoint.clear(),
            _ => result.replicas.0[0].last_lsn = -1,
        }
        assert!(!promotion_matches(&initial, &intent, &result, &request));
    }
}

// Only a Primary waiting for the built replacement's ActivateReply.
// Replaying this request asks fube for that reply, not another role change.
fn activation_request(state: &ra::EntityState) -> Result<&Configuration> {
    let pending = state.reconfiguration.as_ref().ok_or("missing activation")?;
    let request = &pending.request;
    let [primary, survivor, fresh] = request.replicas.0.as_slice() else {
        return Err("unexpected activation membership".into());
    };
    if !state.fm_primary
        || state.phase != ra::Phase::Ready
        || state.runtime.is_none()
        || pending.stage != ra::ConfigurationStage::Activate
        || pending.error != 0
        || state.body.unit != request.unit
        || state.intermediate_configuration.as_ref() != Some(request)
        || state.configuration.as_ref() != Some(request)
        || state.body.replica != *primary
        || primary.current_role != NativeReplicaRole::Primary
        || primary.previous_role != NativeReplicaRole::Primary
        || survivor.current_role != NativeReplicaRole::Secondary
        || survivor.previous_role != NativeReplicaRole::Secondary
        || fresh.current_role != NativeReplicaRole::Secondary
        || fresh.previous_role != NativeReplicaRole::Idle
        || fresh.node.instance != 2
        || pending.deactivated.as_slice() != std::slice::from_ref(&survivor.node)
        || pending.activated.as_slice() != std::slice::from_ref(&survivor.node)
    {
        return Err("not the retained single-Secondary activation".into());
    }
    match &state.swap {
        None if pending.secondary_loss => {}
        Some(swap) if !pending.secondary_loss => {
            let [initial] = pending.history.as_slice() else {
                return Err("missing pre-failover admission".into());
            };
            if !swap.failover
                || swap.stage != ra::SwapStage::Complete
                || swap.error != 0
                || swap.change.is_some()
                || !swap.restarting.is_empty()
                || swap.activated.as_slice() != std::slice::from_ref(&survivor.node)
                || swap.deactivated.as_slice() != std::slice::from_ref(&survivor.node)
                || state
                    .primary_deactivation
                    .is_none_or(|(e, lsn)| e != request.unit.current || lsn < 0)
                || !promotion_matches(initial, &swap.intent, &swap.body, request)
            {
                return Err("activation does not follow the retained Primary failover".into());
            }
        }
        _ => return Err("conflicting activation history".into()),
    }
    Ok(request)
}

// With no retained success, even an identical AddReplica can start BuildIdle.
fn completed_build(remote: &ra::RemoteIdle, body: &AddReplica) -> bool {
    remote.target == body.replica.node
        && remote.fm_request.as_deref() == Some(body)
        && remote.build.as_ref().and_then(|b| b.result) == Some(0)
        && remote.add_reply().is_some_and(|reply| {
            let mut expected = body.replica.clone();
            expected.state = NativeReplicaState::Ready;
            expected
                .replication_endpoint
                .clone_from(&reply.replica.replication_endpoint);
            reply.error == 0
                && reply.unit == body.unit
                && reply.replica == expected
                && !reply.replica.replication_endpoint.is_empty()
        })
}

// Diagnostic only. The adapter exposes neither a per-dispatch FM session nor
// send history. Never infer "unsent" from a matching queue entry after a send.
pub(super) struct OfflineReply {
    session: ra::FmSession,
    operation: u64,
    entity: ra::EntityId,
}

impl OfflineReply {
    pub(super) fn observe(
        observation: &mut Option<Self>,
        previously_empty: bool,
        offered_link: bool,
        replies: &VecDeque<ra::Dispatched>,
        session: impl FnOnce() -> ra::FmSession,
    ) {
        if offered_link || replies.len() != 1 {
            *observation = None;
        } else if previously_empty {
            *observation = Some(Self {
                session: session(),
                operation: replies[0].operation,
                entity: replies[0].entity,
            });
        } else if observation.as_ref().is_some_and(|old| {
            old.operation != replies[0].operation || old.entity != replies[0].entity
        }) {
            *observation = None;
        }
    }

    fn matches_session(&self, expected: &ra::FmSession, generations: &ra::GenerationState) -> bool {
        self.session == *expected
            && generations.proposed == expected.generation
            && generations.receive == expected.generation
            && generations.send == expected.generation
            && !generations.upload_pending
    }

    pub(super) fn evidence(
        &self,
        node: &Node,
        config: &Config,
        state: &ra::EntityState,
        replies: &VecDeque<ra::Dispatched>,
    ) -> Option<serde_json::Value> {
        let session = node.fm_session();
        let partition = config.partition_id().ok()?;
        let dispatch = replies.front()?;
        if replies.len() != 1
            || dispatch.operation != self.operation
            || dispatch.entity != self.entity
            || self.entity != partition.guid.0
            || session.source != config.fm.identity.native().ok()?
            || session.generation != config.generation().ok()?.number
            || !self.matches_session(&session, &node.generation_state())
            || node.pending_lfum_uploads() != 0
            || !state.fm_primary
            || state.phase != ra::Phase::Ready
            || state.runtime.is_none()
            || state.intermediate_configuration.is_some()
            || state.body.unit.id != partition
            || state.body.replica.current_role != NativeReplicaRole::Primary
            || state.body.replica.node != config.node.identity.native().ok()?
            || state.body.replica.id != config.node.replica_id
            || state.body.replica.instance != config.node.replica_instance
        {
            return None;
        }
        let kind = match &dispatch.effect {
            ra::Effect::AddReplicaReply(reply) => {
                let remote = state.remote_idle(&reply.replica.node)?;
                let request = remote.fm_request.as_deref()?;
                if request.unit != state.body.unit
                    || request.service != state.body.service
                    || !config.peers.iter().any(|peer| {
                        peer.identity.native().is_ok_and(|n| n == remote.target)
                            && peer.replica_id == reply.replica.id
                            && peer.replica_instance == reply.replica.instance
                    })
                    || !completed_build(remote, request)
                    || remote.add_reply().as_ref() != Some(reply)
                {
                    return None;
                }
                "build"
            }
            ra::Effect::DoReconfigurationReply(reply) => {
                let request = retained_request(state).ok()?;
                let swap = state
                    .swap
                    .as_ref()
                    .filter(|s| s.body.unit.current == state.body.unit.current);
                let result = state.configuration.as_ref()?;
                if request.service != state.body.service
                    || result.service != state.body.service
                    || result.unit != state.body.unit
                    || reply.error != 0
                    || reply.unit != result.unit
                    || reply.replicas != result.replicas
                    || swap.is_some_and(|s| &s.body != result)
                {
                    return None;
                }
                if swap.is_some() {
                    "promotion"
                } else {
                    "configuration"
                }
            }
            _ => return None,
        };
        Some(serde_json::json!({
            "kind": kind,
            "operation": self.operation,
            "fm_instance": self.session.source.instance,
            "generation": self.session.generation.generation,
            "epoch": state.body.unit.current,
        }))
    }
}

#[cfg(test)]
#[test]
fn offline_observation_cannot_reclassify_a_send_or_a_mixed_batch() {
    let session = || ra::FmSession {
        source: NodeInstance {
            id: [1; 16],
            instance: 1,
        },
        generation: GenerationNumber {
            owner: [1; 16],
            generation: 1,
        },
    };
    let reply = ra::Dispatched {
        operation: 7,
        entity: [2; 16],
        effect: ra::Effect::AddReplicaReply(Default::default()),
    };
    let mut queue = VecDeque::from([reply.clone()]);
    let mut observed = None;
    OfflineReply::observe(&mut observed, true, false, &queue, session);
    let original = session();
    let mut generations = ra::GenerationState {
        proposed: original.generation.clone(),
        receive: original.generation.clone(),
        send: original.generation.clone(),
        upload_pending: false,
    };
    let stamp = observed.as_ref().unwrap();
    assert!(stamp.matches_session(&original, &generations));
    let mut changed = original.clone();
    changed.source.instance += 1;
    assert!(!stamp.matches_session(&changed, &generations));
    generations.send.generation += 1;
    assert!(!stamp.matches_session(&original, &generations));

    // A failed or cancelled send can leave the same dispatch at the front.
    OfflineReply::observe(&mut observed, false, true, &queue, session);
    OfflineReply::observe(&mut observed, false, false, &queue, session);
    assert!(observed.is_none());
    queue.push_back(reply);
    OfflineReply::observe(&mut observed, true, false, &queue, session);
    queue.pop_front();
    OfflineReply::observe(&mut observed, false, false, &queue, session);
    assert!(observed.is_none());
    OfflineReply::observe(&mut observed, true, false, &queue, session);
    queue[0].operation += 1;
    OfflineReply::observe(&mut observed, false, false, &queue, session);
    assert!(observed.is_none());
}

#[cfg(test)]
#[test]
fn build_replay_needs_the_exact_terminal_success_even_for_an_opened_idle() {
    let mut request = AddReplica::default();
    request.replica.current_role = NativeReplicaRole::Idle;
    request.replica.state = NativeReplicaState::InBuild;
    let mut opened = request.replica.clone();
    opened.replication_endpoint = "idle".into();
    let mut remote = ra::RemoteIdle {
        target: opened.node.clone(),
        body: CreateReplica::new(request.clone(), Default::default()).into(),
        fm_request: Some(request.clone().into()),
        reply: Some(AddReplicaReply {
            unit: request.unit.clone(),
            replica: opened,
            error: 0,
        }),
        build: Some(ra::RemoteBuild {
            body: AddInstance::default().into(),
            result: None,
            detail: Default::default(),
        }),
        removal: None,
        ready: false,
    };
    assert!(!completed_build(&remote, &request));
    remote.ready = true;
    for result in [None, Some(-1)] {
        remote.build.as_mut().unwrap().result = result;
        assert!(!completed_build(&remote, &request));
    }
    remote.build.as_mut().unwrap().result = Some(0);
    assert!(completed_build(&remote, &request));
    let mut changed = request.clone();
    changed.replica.instance += 1;
    assert!(!completed_build(&remote, &changed));
    remote.reply.as_mut().unwrap().error = -1;
    assert!(!completed_build(&remote, &request));
    remote.reply = None;
    assert!(!completed_build(&remote, &request));
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Replay {
    Configuration,
    Activation,
    Build,
}

#[derive(Default)]
pub(super) enum Handover {
    #[default]
    Original,
    Requested(Fm, Box<Recovery>, Grant),
    Connecting(
        tokio::task::JoinHandle<Result<(Link, Fm)>>,
        Replay,
        Box<Recovery>,
    ),
    Negotiating(Replay),
    Updated(Replay),
    Replay(Replay),
    Active,
    Blocked,
}

impl Handover {
    pub(super) async fn generation(
        &self,
        ingress: &crate::Ingress,
        node: &Node,
        link: &Link,
        frame: &mut Incoming,
    ) -> Result<Option<crate::Admission>> {
        if !matches!(self, Self::Negotiating(_)) {
            return ingress.generation(node, link, frame).await;
        }
        // Ingress::generation requires the current FM source. The recovery link
        // is still a candidate until the RA accepts its exact GenerationUpdate.
        if !link.is_live() || link.manager_owner()? != Owner::Fm {
            return Err("inactive or foreign recovery link".into());
        }
        link.validate(&frame.message)?;
        match frame.action()?.as_str() {
            "GenerationProposal" => {
                frame
                    .reply
                    .take()
                    .ok_or("missing proposal response slot")?
                    .generation_proposal(link, |header| {
                        node.process_generation_proposal(link.remote(), &header)
                            .map_err(err)
                    })
                    .await?;
            }
            "GenerationUpdate" => {
                let (body, header) = decode_generation_update(&frame.message).map_err(err)?;
                match node.process_generation_update(link.remote(), &body, &header) {
                    Ok(ra::GenerationUpdateOutcome::UploadRequired) => {
                        link.advance_generation(&header)
                    }
                    Err(fube_node::local::Error::Ra(ra::Failure::Capacity)) => {
                        return Ok(Some(crate::Admission::Retained));
                    }
                    Ok(other) => {
                        return Err(format!("successor generation was not applied: {other:?}"))
                    }
                    Err(error) => return Err(err(error)),
                }
            }
            _ => return Err("expected successor generation exchange".into()),
        }
        Ok(Some(crate::Admission::Submitted(None)))
    }

    pub fn request(&mut self, successor: Fm, recovery: Box<Recovery>, grant: Grant) {
        if matches!(self, Self::Original) {
            *self = Self::Requested(successor, recovery, grant);
        }
    }

    pub fn negotiating(&self) -> bool {
        matches!(
            self,
            Self::Negotiating(_) | Self::Updated(_) | Self::Replay(_)
        )
    }

    pub fn waiting_for_activation_replay(&self) -> bool {
        matches!(
            self,
            Self::Connecting(_, Replay::Activation, _)
                | Self::Negotiating(Replay::Activation)
                | Self::Updated(Replay::Activation)
                | Self::Replay(Replay::Activation)
        )
    }

    // A retained frame must pass the same gate again, not the next one.
    pub fn transition(&self, node: &Node, incoming: &Incoming, config: &Config) -> Result<Self> {
        match (self, incoming.action()?.as_str()) {
            (Self::Negotiating(replay), "GenerationProposal") => Ok(Self::Negotiating(*replay)),
            (Self::Negotiating(replay), "GenerationUpdate") => Ok(Self::Updated(*replay)),
            (Self::Updated(replay), "GenerationProposal") => {
                let generation = config.generation()?.number;
                let state = node.generation_state();
                if state.receive != generation
                    || state.send != generation
                    || node.pending_lfum_uploads() != 0
                {
                    return Err("FM recovery probe before correlated LFUM completion".into());
                }
                let state = node
                    .snapshot(config.partition_id()?.guid.0)
                    .committed
                    .ok_or("missing survivor")?;
                Ok(
                    if state.body.replica.current_role == NativeReplicaRole::Primary {
                        Self::Replay(*replay)
                    } else {
                        Self::Active
                    },
                )
            }
            (Self::Replay(Replay::Build), "AddReplica") => {
                let (body, generation) = decode_add_replica(&incoming.message).map_err(err)?;
                let snapshot = node.snapshot(config.partition_id()?.guid.0);
                let state = snapshot.committed.ok_or("missing Primary")?;
                if snapshot.fenced
                    || !state.fm_primary
                    || state.phase != ra::Phase::Ready
                    || state.body.replica.current_role != NativeReplicaRole::Primary
                    || body.unit != state.body.unit
                    || body.service != state.body.service
                    || generation != config.generation()?
                    || !config.peers.iter().any(|peer| {
                        peer.identity.instance == 2
                            && peer.identity.native().is_ok_and(|n| n == body.replica.node)
                            && peer.replica_id == body.replica.id
                            && peer.replica_instance == body.replica.instance
                    })
                    || !state
                        .remote_idle(&body.replica.node)
                        .is_some_and(|remote| completed_build(remote, &body))
                {
                    return Err(
                        "candidate request is not an exact replay of a completed build".into(),
                    );
                }
                Ok(Self::Active)
            }
            (
                Self::Replay(kind @ (Replay::Configuration | Replay::Activation)),
                "DoReconfiguration",
            ) => {
                let (body, generation) =
                    decode_do_reconfiguration(&incoming.message).map_err(err)?;
                let snapshot = node.snapshot(config.partition_id()?.guid.0);
                let state = snapshot.committed.ok_or("missing Primary")?;
                let request = match kind {
                    Replay::Activation => activation_request(&state)?,
                    _ => retained_request(&state)?,
                };
                if snapshot.fenced
                    || state.body.replica.current_role != NativeReplicaRole::Primary
                    || request != &body.configuration
                    || body.phase0_duration != i64::MAX
                    || generation != config.generation()?
                {
                    return Err(
                        "candidate request is not an exact replay of retained configuration".into(),
                    );
                }
                Ok(Self::Active)
            }
            _ => Err("non-negotiation work on candidate FM link".into()),
        }
    }
}

impl Host {
    pub(super) async fn advance_handover(&mut self) {
        if let Err(error) = self.try_handover().await {
            self.fm_loss = Some(error);
            self.handover = Handover::Blocked;
            if let Some(link) = &self.fm {
                link.retire();
            }
        }
    }

    async fn try_handover(&mut self) -> Result<()> {
        match &mut self.handover {
            Handover::Requested(_, recovery, grant) => {
                let node = self.node.as_mut().expect("started Node");
                // drive() can have just produced an old-session reply. Capture
                // it before checking the adapter, not after changing owners.
                self.adapter.capture(node);
                if !self.adapter.fm_quiescent(node)
                    || self.upload.is_pending()
                    || self.fm_incoming.is_some()
                {
                    return Ok(());
                }
                if let Some(pair) = &recovery.pending_build {
                    if self.config.node.identity.id == recovery.expected.primary_node_id {
                        let partition = self.config.partition_id().expect("validated partition");
                        let target = pair.replacement.identity.native().expect("validated peer");
                        let snapshot = node.snapshot(partition.guid.0);
                        if !snapshot.committed.as_ref().is_some_and(|state| {
                            state.remote_idle(&target).is_some_and(|remote| {
                                remote
                                    .fm_request
                                    .as_ref()
                                    .is_some_and(|request| completed_build(remote, request))
                            })
                        }) {
                            return Ok(());
                        }
                    }
                }
                // Adapter quiescence does not prove the application returned
                // from its Secondary role callback.
                if recovery.pending_admission.is_some() && self.config.node.identity.instance == 2 {
                    let partition = self.config.partition_id().expect("validated partition");
                    let snapshot = node.snapshot(partition.guid.0);
                    if snapshot.committed.as_ref().is_some_and(|state| {
                        state.reconfiguration.as_ref().is_some_and(|c| {
                            c.stage == ra::ConfigurationStage::Secondary && c.error == 0
                        })
                    }) {
                        return Ok(());
                    }
                }
                if !grant.ready()? {
                    return Ok(());
                }
                let Handover::Requested(successor, recovery, grant) =
                    std::mem::take(&mut self.handover)
                else {
                    unreachable!()
                };
                self.start_handover(successor, recovery, grant)?;
            }
            Handover::Connecting(task, _, _) if task.is_finished() => {
                let Handover::Connecting(task, replay, recovery) =
                    std::mem::take(&mut self.handover)
                else {
                    unreachable!()
                };
                let (link, successor) = task.await.map_err(err)??;
                self.fm = Some(link);
                let node = self.node.as_mut().expect("started Node");
                self.adapter.capture(node);
                if !self.adapter.replies().is_empty() || self.upload.is_pending() {
                    return Err("predecessor FM work appeared during connection".into());
                }
                if self.recovery_replay(&recovery)? != replay {
                    return Err("local recovery evidence changed during FM connection".into());
                }
                let node = self.node.as_ref().expect("started Node");
                let previous = node.fm_session();
                let mut next = self.config.clone();
                next.fm = successor;
                let ingress = next.ingress()?;
                let candidate = ra::FmSession {
                    source: next.fm.identity.native()?,
                    generation: next.generation()?.number,
                };
                let authority = self.authority.as_ref().ok_or("missing owner policy")?;
                node.with_generation_state(|generations| {
                    authority.authorize(&previous, candidate, generations)
                })
                .map_err(err)?;
                self.ingress = ingress;
                self.config.fm = next.fm;
                self.fm_loss = None;
                self.handover = Handover::Negotiating(replay);
            }
            _ => {}
        }
        Ok(())
    }

    fn recovery_replay(&self, recovery: &Recovery) -> Result<Replay> {
        let node = self.node.as_ref().expect("started Node");
        let snapshot = node.snapshot(self.config.partition_id()?.guid.0);
        let state = snapshot.committed.ok_or("missing stable replica")?;
        let epoch = recovery.expected.configuration_epoch;
        let removed = recovery.removed.as_ref().map(|r| &r.termination.placement);
        let build = recovery.pending_build.as_deref();
        let idle = build.is_some_and(|p| p.replacement == self.config.node);
        let activating = recovery.pending_admission.is_some()
            && self.config.node.identity.id == recovery.expected.primary_node_id
            && state.intermediate_configuration.is_some();
        let failover = state
            .swap
            .as_ref()
            .is_some_and(|swap| swap.body.unit.current == state.body.unit.current);
        if idle {
            if state.body.replica.current_role != NativeReplicaRole::Idle
                || state.body.replica.state != NativeReplicaState::InBuild
                || !state.peer_opened_lifetime()
                || state.peer_terminal_report()
                || state.reconfiguration.is_some()
                || state.swap.is_some()
            {
                return Err("build recovery requires the original opened Idle".into());
            }
        } else if activating {
            activation_request(&state)?;
            let launch = self
                .config
                .authority
                .as_ref()
                .ok_or("missing original assignment")?;
            let original = launch.cohort.fm_config().map_err(err)?;
            if state.swap.is_some() != (self.config.node.identity.id != original.primary_node_id) {
                return Err("activation history contradicts the original Primary".into());
            }
            if let Some(swap) = &state.swap {
                let predecessor = &recovery
                    .pending_admission
                    .as_ref()
                    .and_then(|before| before.repair.as_ref())
                    .ok_or("missing repair predecessor")?
                    .predecessor;
                let old = &swap.intent.replicas.0[0];
                if old.node
                    != original.nodes[original.primary_index().map_err(err)?]
                        .identity
                        .native()?
                    || old.id != predecessor.identity.replica_id
                    || old.instance != predecessor.identity.replica_instance
                    || swap.intent.unit.previous.configuration != predecessor.configuration_epoch
                {
                    return Err("promotion changed the retired Primary".into());
                }
            }
        } else {
            let request = retained_request(&state)?;
            if recovery.pending_removal.is_some() && recovery.primary_removed() {
                let swap = state
                    .swap
                    .as_ref()
                    .filter(|_| failover)
                    .ok_or("missing completed promotion")?;
                if self.config.node.identity.id == recovery.expected.primary_node_id {
                    let (Some(local), [remote]) =
                        (&swap.local_progress, swap.remote_progress.as_slice())
                    else {
                        return Err("missing original promotion progress".into());
                    };
                    if !state.fm_primary
                        || remote.replica.error != 0
                        || !promotion_progress(&swap.body, local, &remote.replica.replica)
                    {
                        return Err("promotion progress contradicts the two survivors".into());
                    }
                }
            }
            let lost = recovery
                .removed
                .as_ref()
                .map(|r| &r.termination)
                .or_else(|| build.map(|p| &p.predecessor));
            if let Some(lost) = lost {
                let old = &lost.placement;
                let peer = build.map_or(old, |p| &p.replacement);
                if !self.config.peers.contains(peer)
                    || request.unit.previous.configuration != lost.configuration_epoch
                    || (!failover
                        && !state
                            .reconfiguration
                            .as_ref()
                            .is_some_and(|r| r.secondary_loss))
                    || !request.replicas.0.iter().any(|r| {
                        old.identity.native().is_ok_and(|n| n == r.node)
                            && old.replica_id == r.id
                            && old.replica_instance == r.instance
                            && r.previous_role
                                == if failover {
                                    NativeReplicaRole::Primary
                                } else {
                                    NativeReplicaRole::Secondary
                                }
                            && !r.up
                            && r.state == NativeReplicaState::Dropped
                            && r.current_role == NativeReplicaRole::None
                    })
                {
                    return Err("recovery changed the retained removal".into());
                }
            }
        }
        if snapshot.fenced
            || state.phase != ra::Phase::Ready
            || state.runtime.is_none()
            || (failover && removed.is_none() && build.is_none())
            || (!activating && state.intermediate_configuration.is_some())
            || state.body.unit.current.configuration != epoch
            || self.peers.iter().any(|p| {
                let expected_live = Some(&p.placement) != removed;
                p.link.as_ref().is_some_and(Link::is_live) != expected_live
            })
        {
            return Err("FM recovery requires the quiescent committed membership".into());
        }
        Ok(if build.is_some() {
            Replay::Build
        } else if activating {
            Replay::Activation
        } else {
            Replay::Configuration
        })
    }

    fn start_handover(
        &mut self,
        successor: Fm,
        recovery: Box<Recovery>,
        grant: Grant,
    ) -> Result<()> {
        let replay = self.recovery_replay(&recovery)?;
        let node = self.node.as_ref().expect("started Node");
        let mut next = self.config.clone();
        next.fm = successor;
        let source = next.fm.identity.native()?;
        self.adapter.resume_fm_after_quiescence(node)?;
        let mut targets = Targets::new(
            next.node.identity.native()?,
            vec![Target::new(
                source.clone(),
                wire::Role::Node,
                Some(next.fm.address.into()),
                next.generation()?,
            )?],
        )?
        .source_ip((*next.node.address.ip()).into());
        let old = self.fm.take();
        self.fm_loss = Some("negotiating successor FM".into());
        self.handover = Handover::Connecting(
            tokio::spawn(async move {
                if let Some(old) = old {
                    old.close().await?;
                }
                let link = targets
                    .connect(&source, Instant::now() + Duration::from_secs(30))
                    .await?;
                if let Err(error) = grant.read().await {
                    link.retire();
                    link.close().await?;
                    return Err(error);
                }
                Ok((link, next.fm))
            }),
            replay,
            recovery,
        );
        Ok(())
    }
}
