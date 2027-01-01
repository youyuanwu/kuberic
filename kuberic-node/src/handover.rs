use std::{sync::Arc, time::Duration};

use fube_node::control::{
    controlled::{Admission, BindingId, PendingWork, RebindPermit},
    dispatch::{ActionId, ActionKind, ActionScope, Destination, PendingAction},
    wire::{self, Link, Target, Targets},
    ControlledNode,
};
use fube_ra::protocol::*;
use futures_util::{future::BoxFuture, FutureExt};
use kuberic_fm::{Readiness, Recovery};
use tokio::time::Instant;

use crate::{err, observer::pairs::Grant, ra, Binding, Config, Fm, Host, Incoming, Owner, Result};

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
pub(super) fn completed_build(remote: &ra::RemoteIdle, body: &AddReplica) -> bool {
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

pub(super) fn success(body: &Configuration) -> ConfigurationReply {
    ConfigurationReply {
        unit: body.unit.clone(),
        replicas: body.replicas.clone(),
        error: 0,
    }
}

// Diagnostic only. A matching response after a send is not evidence of non-delivery.
pub(super) struct OfflineReply {
    session: ra::FmSession,
    id: ActionId,
    operation: u64,
    entity: ra::EntityId,
    pub buffered: bool,
}

fn has_receipts(pending: &PendingWork) -> bool {
    pending.effect_receipts != 0 || pending.command_receipts != 0
}

impl OfflineReply {
    pub fn observe_backlog(&mut self, pending: &PendingWork) {
        self.buffered |= has_receipts(pending);
    }

    pub(super) fn observe(
        observation: &mut Option<Self>,
        previously_empty: bool,
        live: bool,
        node: &ControlledNode,
        config: &Config,
    ) {
        if live || (!previously_empty && observation.is_none()) {
            *observation = None;
            return;
        }
        let pending = node.pending();
        if previously_empty {
            *observation = node.pending_fm_replies().next().map(|reply| {
                let action = reply.action();
                Self {
                    session: node.fm_session(),
                    id: action.id,
                    operation: action.operation,
                    entity: reply.entity(),
                    buffered: false,
                }
            });
        }
        if let Some(stamp) = observation {
            stamp.observe_backlog(&pending);
            let snapshot = node.snapshot();
            if snapshot.fenced
                || snapshot
                    .committed
                    .as_deref()
                    .and_then(|state| stamp.kind(node, config, state, &pending))
                    .is_none()
            {
                *observation = None;
            }
        }
    }

    fn kind(
        &self,
        node: &ControlledNode,
        config: &Config,
        state: &ra::EntityState,
        pending: &PendingWork,
    ) -> Option<&'static str> {
        let mut replies = node.pending_fm_replies();
        let dispatch = replies.next()?;
        let action = dispatch.action();
        let partition = config.partition_id().ok()?;
        let generations = node.generation_state();
        if replies.next().is_some()
            || action.id != self.id
            || action.operation != self.operation
            || dispatch.entity() != self.entity
            || self.entity != partition.guid.0
            || pending.in_flight == Some(self.id)
            || pending.uncertain.contains(&self.id)
            || node.fm_session() != self.session
            || self.session.source != config.fm.identity.native().ok()?
            || self.session.generation != config.generation().ok()?.number
            || generations.proposed != self.session.generation
            || generations.receive != self.session.generation
            || generations.send != self.session.generation
            || generations.upload_pending
            || pending.uploads != 0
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
        for remote in &state.remote_idles {
            let Some(reply) = remote.add_reply() else {
                continue;
            };
            if !dispatch.matches_add_replica(&reply) {
                continue;
            }
            let request = remote.fm_request.as_deref()?;
            if request.unit == state.body.unit
                && request.service == state.body.service
                && config.peers.iter().any(|peer| {
                    peer.identity.native().is_ok_and(|n| n == remote.target)
                        && peer.replica_id == reply.replica.id
                        && peer.replica_instance == reply.replica.instance
                })
                && completed_build(remote, request)
            {
                return Some("build");
            }
            return None;
        }
        let request = retained_request(state).ok()?;
        let swap = state
            .swap
            .as_ref()
            .filter(|s| s.body.unit.current == state.body.unit.current);
        let result = state.configuration.as_ref()?;
        if request.service != state.body.service
            || result.service != state.body.service
            || result.unit != state.body.unit
            || !dispatch.matches_reconfiguration(&success(result))
            || swap.is_some_and(|s| &s.body != result)
        {
            return None;
        }
        Some(if swap.is_some() {
            "promotion"
        } else {
            "configuration"
        })
    }

    pub(super) fn evidence(
        &self,
        node: &ControlledNode,
        config: &Config,
        state: &ra::EntityState,
    ) -> Option<serde_json::Value> {
        let pending = node.pending();
        if self.buffered || has_receipts(&pending) {
            return None;
        }
        let kind = self.kind(node, config, state, &pending)?;
        Some(serde_json::json!({
            "kind": kind,
            "operation": self.operation,
            "fm_instance": self.session.source.instance,
            "generation": self.session.generation.generation,
            "epoch": state.body.unit.current,
        }))
    }
}

#[test]
fn delayed_activation_requires_the_stable_reply_from_the_exact_replacement() {
    let mut request = Configuration::default();
    request.unit.previous.configuration = 4;
    request.unit.current.configuration = 5;
    let fresh = Replica {
        node: NodeInstance {
            id: [2; 16],
            instance: 2,
        },
        id: 31,
        instance: 31,
        up: true,
        previous_role: NativeReplicaRole::Idle,
        current_role: NativeReplicaRole::Secondary,
        ..Default::default()
    };
    request.replicas.0.push(fresh.clone());
    let mut reply = ActivateReply {
        unit: request.unit.clone(),
        replica: fresh.clone(),
        error: 0,
    };
    reply.unit.previous = Epoch::default();
    reply.replica.previous_role = NativeReplicaRole::None;
    assert!(exact_activation_reply(&request, &fresh.node, &reply));
    for fault in 0..6 {
        let mut peer = fresh.node.clone();
        let mut changed = reply.clone();
        match fault {
            0 => changed.error = -1,
            1 => changed.replica.instance += 1,
            2 => changed.unit.current.configuration += 1,
            3 => changed.replica.previous_role = NativeReplicaRole::Idle,
            4 => changed.replica.replication_endpoint = "other".into(),
            _ => peer.instance -= 1,
        }
        assert!(!exact_activation_reply(&request, &peer, &changed));
    }
}

#[tokio::test]
async fn collecting_a_command_receipt_cannot_restore_single_reply_evidence() {
    let root = tempfile::tempdir().unwrap();
    let (mut host, remotes) =
        crate::tests::starting_host(&root, b"#!/bin/sh\nexec sleep 60\n").await;
    host.attach(NodeDescription::default()).unwrap();
    let Binding::Open(binding) = host.fm_binding else {
        unreachable!()
    };
    let node = host.node.as_mut().unwrap().configured().unwrap();
    let fm = &remotes[0];
    let mut stamp: Option<OfflineReply> = None;
    for sequence in [42, 43] {
        fm.send(
            node_activate_request_message(
                &NodeActivationRequest {
                    sequence,
                    from_fmm: false,
                },
                &fm.generation(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        let incoming = host
            .fm
            .as_ref()
            .unwrap()
            .receive(wire::deadline())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            node.admit_fm(binding, incoming).unwrap(),
            Admission::Accepted
        ));
        assert!(local_work_pending(&node.pending()));
        let until = wire::deadline();
        while node.pending().command_receipts == 0 {
            assert!(Instant::now() < until);
            node.drive().unwrap();
            tokio::task::yield_now().await;
        }
        if let Some(stamp) = &mut stamp {
            let mut commands_only = node.pending();
            commands_only.effect_receipts = 0;
            stamp.observe_backlog(&commands_only);
            assert!(stamp.buffered);
        }
        node.collect(Instant::now()).unwrap();
        assert_eq!(node.pending().command_receipts, 0);
        let reply = node.pending_fm_replies().next().unwrap();
        let action = reply.action();
        let stamp = stamp.get_or_insert_with(|| OfflineReply {
            id: action.id,
            entity: reply.entity(),
            operation: action.operation,
            session: node.fm_session(),
            buffered: false,
        });
        assert_eq!(stamp.id, action.id);
        let mut cleared = node.pending();
        cleared.effect_receipts = 0;
        stamp.observe_backlog(&cleared);
        assert_eq!(stamp.buffered, sequence == 43);
    }
    assert!(host.shutdown().await.clean);
    for remote in remotes {
        remote.close().await.unwrap();
    }
}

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
        fm_operation: Some(1),
        reply: Some(AddReplicaReply {
            unit: request.unit.clone(),
            replica: opened,
            error: 0,
        }),
        build: Some(ra::RemoteBuild {
            body: AddInstance::default().into(),
            result: None,
            refresh_pending: false,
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

// Revocation disables peer offers as well as FM offers. Finish only this
// already admitted activation on its original peers before that boundary.
pub(super) struct ActivationDrain {
    pub until: Instant,
    peer: NodeInstance,
    kind: ActionKind,
    scope: ActionScope,
    pub observed_empty: bool,
}

impl ActivationDrain {
    pub fn new(node: &ControlledNode, config: &Config) -> Option<Self> {
        config.authority.as_ref()?;
        let snapshot = node.snapshot();
        let state = snapshot.committed?;
        let c = state.reconfiguration.as_ref()?;
        if snapshot.fenced
            || state.phase != ra::Phase::Ready
            || c.error != 0
            || c.request.unit.current != state.body.unit.current
        {
            return None;
        }
        let (kind, peer) = if state.fm_primary {
            let request = activation_request(&state).ok()?;
            (
                ActionKind::Activate,
                request.replicas.0.last()?.node.clone(),
            )
        } else {
            let [primary, _, fresh] = c.request.replicas.0.as_slice() else {
                return None;
            };
            if !matches!(
                c.stage,
                ra::ConfigurationStage::Secondary | ra::ConfigurationStage::Complete
            ) || primary.current_role != NativeReplicaRole::Primary
                || fresh.previous_role != NativeReplicaRole::Idle
                || fresh.current_role != NativeReplicaRole::Secondary
                || fresh.node != state.body.replica.node
                || fresh.id != state.body.replica.id
                || fresh.instance != state.body.replica.instance
                || fresh.node.instance != 2
                || state
                    .peer_creation
                    .as_ref()
                    .is_none_or(|origin| origin.source != primary.node)
            {
                return None;
            }
            (ActionKind::ActivateReply, primary.node.clone())
        };
        let drain = Self {
            until: Instant::now() + config.startup_budget(),
            peer,
            kind,
            scope: ActionScope::Entity {
                partition: c.request.unit.id.clone(),
                epoch: Some(c.request.unit.current),
            },
            observed_empty: false,
        };
        if c.stage == ra::ConfigurationStage::Complete {
            // The RA commits Complete before drive transfers the peer reply.
            let pending = node.pending();
            if !pending.executing
                && pending.effect_receipts == 0
                && !pending.actions.iter().any(|action| drain.permits(action))
            {
                return None;
            }
        }
        Some(drain)
    }

    pub fn permits(&self, offer: &PendingAction) -> bool {
        self.kind == offer.kind
            && self.scope == offer.scope
            && matches!(&offer.destination, Destination::Peer(peer) if peer == &self.peer)
    }

    fn delayed_reply(&self, node: &ControlledNode, peer: &crate::Peer) -> bool {
        if self.kind != ActionKind::Activate
            || !self.observed_empty
            || !matches!(peer.binding, Binding::Open(_))
            || !peer
                .link
                .as_ref()
                .is_some_and(|link| link.remote() == &self.peer && link.is_live())
        {
            return false;
        }
        let Some(frame) = &peer.incoming else {
            return false;
        };
        let Ok((body, header)) = decode_activate_reply(&frame.message) else {
            return false;
        };
        let snapshot = node.snapshot();
        let Some(state) = snapshot.committed else {
            return false;
        };
        let Ok(request) = activation_request(&state) else {
            return false;
        };
        !snapshot.fenced
            && !header.for_fm_replica
            && header.number == node.generation_state().receive
            && exact_activation_reply(request, &self.peer, &body)
    }

    pub fn retry(&self, node: &ControlledNode, link: &Link, frame: &Incoming) -> bool {
        if self.kind != ActionKind::ActivateReply || link.remote() != &self.peer {
            return false;
        }

        let Ok((body, header)) = decode_activate(&frame.message) else {
            return false;
        };
        node.snapshot().committed.is_some_and(|state| {
            !header.for_fm_replica
                && header.number == node.generation_state().receive
                && state.peer_creation.as_ref().is_some_and(|origin| {
                    origin.source == self.peer && origin.deactivation == body.deactivation
                })
                && state
                    .reconfiguration
                    .as_ref()
                    .is_some_and(|c| c.request == body.configuration)
        })
    }
}

fn completed_activation_retry(
    state: &ra::EntityState,
    peer: &NodeInstance,
    frame: &Incoming,
    previous: &GenerationHeader,
) -> bool {
    let Some(completed) = state.reconfiguration.as_ref().filter(|c| {
        c.stage == ra::ConfigurationStage::Complete
            && c.error == 0
            && c.request.unit.current == state.body.unit.current
    }) else {
        return false;
    };
    let request = &completed.request;
    let [primary, _, fresh] = request.replicas.0.as_slice() else {
        return false;
    };
    if state.fm_primary {
        return completed.activated.contains(peer)
            && decode_activate_reply(&frame.message).is_ok_and(|(reply, header)| {
                header == *previous && exact_activation_reply(request, peer, &reply)
            });
    }
    primary.node == *peer
        && fresh.node == state.body.replica.node
        && fresh.previous_role == NativeReplicaRole::Idle
        && decode_activate(&frame.message).is_ok_and(|(body, header)| {
            header == *previous
                && body.configuration == *request
                && state.peer_creation.as_ref().is_some_and(|origin| {
                    origin.source == *peer && origin.deactivation == body.deactivation
                })
        })
}

fn exact_activation_reply(
    request: &Configuration,
    peer: &NodeInstance,
    reply: &ActivateReply,
) -> bool {
    let Some(fresh) = request.replicas.0.last() else {
        return false;
    };
    let mut replica = fresh.clone();
    replica.previous_role = NativeReplicaRole::None;
    let mut unit = request.unit.clone();
    unit.previous = Epoch::default();
    reply.error == 0
        && fresh.up
        && &fresh.node == peer
        && fresh.previous_role == NativeReplicaRole::Idle
        && fresh.current_role == NativeReplicaRole::Secondary
        && reply.unit == unit
        && reply.replica == replica
}

pub(super) fn local_work_pending(pending: &PendingWork) -> bool {
    pending.executing || has_receipts(pending)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Replay {
    Configuration,
    Activation,
    Build,
}

pub(super) struct Coordination {
    binding: BindingId,
    recovery: Box<Recovery>,
    grant: Grant,
    until: Instant,
    exchange: Exchange,
    inventory: Option<Arc<ra::EntityState>>,
}

enum Exchange {
    Waiting,
    Inventory(BoxFuture<'static, Result<Readiness>>),
    Connected(Readiness),
    Confirming(BoxFuture<'static, Result<()>>),
    Confirmed,
}

impl Coordination {
    pub(super) fn check_inventory(&self, node: &ControlledNode) -> Result<()> {
        if let Some(voted) = &self.inventory {
            let snapshot = node.snapshot();
            if snapshot.fenced || snapshot.committed.as_ref() != Some(voted) {
                return Err("committed inventory changed after readiness".into());
            }
        }
        Ok(())
    }

    pub(super) fn admission_published(&self) -> bool {
        self.recovery.pending_admission.is_some()
            && matches!(
                self.exchange,
                Exchange::Connected(_) | Exchange::Confirming(_) | Exchange::Confirmed
            )
    }

    pub fn authorized(&mut self, binding: BindingId) -> Result<bool> {
        if binding != self.binding || Instant::now() >= self.until {
            return Err("retired recovery grant".into());
        }
        self.grant.ready()
    }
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
        RebindPermit,
        Grant,
    ),
    Redial(Replay, Instant),
    Negotiating(Replay),
    Proposed(Replay),
    Ready(Replay),
    Updated(Replay),
    Uploaded(Replay),
    Replay(Replay),
    Active,
    Blocked,
}

impl Handover {
    pub fn request(&mut self, successor: Fm, recovery: Box<Recovery>, grant: Grant) {
        if matches!(self, Self::Original) {
            *self = Self::Requested(successor, recovery, grant);
        }
    }

    pub fn negotiating(&self) -> bool {
        matches!(
            self,
            Self::Redial(..)
                | Self::Negotiating(_)
                | Self::Proposed(_)
                | Self::Ready(_)
                | Self::Updated(_)
                | Self::Uploaded(_)
                | Self::Replay(_)
        )
    }

    pub fn waiting_for_activation_replay(&self) -> bool {
        matches!(
            self,
            Self::Connecting(_, Replay::Activation, ..)
                | Self::Negotiating(Replay::Activation)
                | Self::Proposed(Replay::Activation)
                | Self::Ready(Replay::Activation)
                | Self::Updated(Replay::Activation)
                | Self::Uploaded(Replay::Activation)
                | Self::Replay(Replay::Activation)
        )
    }

    // A retained frame must pass the same gate again, not the next one.
    pub fn transition(
        &self,
        node: &ControlledNode,
        incoming: &Incoming,
        config: &Config,
    ) -> Result<Self> {
        let proposal =
            incoming.bootstrap_method() == Some(wire::BootstrapMethod::GenerationProposal);
        match self {
            Self::Negotiating(replay) if proposal => Ok(Self::Proposed(*replay)),
            Self::Ready(replay)
                if incoming.is_generation_update()
                    && node.generation_state().proposed == config.generation()?.number =>
            {
                Ok(Self::Updated(*replay))
            }
            Self::Replay(Replay::Build) => {
                let (body, generation) = decode_add_replica(&incoming.message).map_err(err)?;
                let snapshot = node.snapshot();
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
            Self::Replay(kind @ (Replay::Configuration | Replay::Activation)) => {
                let (body, generation) =
                    decode_do_reconfiguration(&incoming.message).map_err(err)?;
                let snapshot = node.snapshot();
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
    pub(super) fn submitted(&mut self, id: BindingId, next: Handover) -> Result<()> {
        let node = self.node.as_mut().expect("attached Node");
        if matches!(next, Handover::Updated(_))
            && (node.fm_session().source != self.config.fm.identity.native()?
                || node.generation_state().receive != self.config.generation()?.number)
        {
            return self.block_handover("successor generation update rejected".into());
        }
        if matches!(next, Handover::Active) {
            if matches!(self.handover, Handover::Replay(Replay::Activation)) {
                self.activation_replays = self.activation_replays.saturating_add(1);
            } else if matches!(self.handover, Handover::Replay(Replay::Configuration)) {
                self.configuration_replays = self.configuration_replays.saturating_add(1);
            }
            node.activate_fm(id)?;
            self.coordination = None;
        }
        self.handover = next;
        Ok(())
    }

    pub(super) fn block_handover(&mut self, reason: String) -> Result<()> {
        let diagnostic = serde_json::json!({
            "event": "handover_blocked", "error": reason,
            "node": self.config.node.identity, "fm_instance": self.config.fm.identity.instance,
            "held_input": self.held_input(),
        });
        self.coordination = None;
        self.fm_loss = Some(reason);
        self.handover = Handover::Blocked;
        self.revoke_fm(wire::deadline())?;
        crate::emit(&mut std::io::stderr().lock(), &diagnostic)
    }

    pub(super) async fn advance_handover(&mut self) -> Result<()> {
        if let Err(error) = self.try_handover().await {
            if let Some(link) = &self.fm_candidate {
                link.retire();
                link.close().await?;
                self.fm_candidate = None;
            }
            self.block_handover(error)?;
        }
        Ok(())
    }

    async fn try_handover(&mut self) -> Result<()> {
        if self.is_logical() && matches!(self.handover, Handover::Requested(..)) {
            self.fm_loss
                .get_or_insert_with(|| "predecessor FM revoked".into());
            self.lose_fm(false)?;
            let Binding::Closed(previous) = self.fm_binding else {
                return Ok(());
            };
            let Handover::Requested(_, _, grant) = &mut self.handover else {
                unreachable!()
            };
            if !grant.ready()? {
                return Ok(());
            }
            let Handover::Requested(successor, recovery, grant) =
                std::mem::take(&mut self.handover)
            else {
                unreachable!()
            };
            let replay = if recovery.pending_build.is_some() {
                Replay::Build
            } else {
                Replay::Configuration
            };
            let until = Instant::now() + Duration::from_secs(45);
            let binding = self.grant_logical(previous, successor, until)?;
            self.coordination = Some(Coordination {
                binding,
                recovery,
                grant,
                until,
                exchange: Exchange::Waiting,
                inventory: None,
            });
            self.handover = Handover::Negotiating(replay);
            return Ok(());
        }
        let mut delayed = None;
        if matches!(self.handover, Handover::Requested(..)) {
            self.fm_loss
                .get_or_insert_with(|| "predecessor FM revoked".into());
            self.lose_fm(false)?;
            if self.activation_drain.is_none() && !matches!(self.fm_binding, Binding::Closed(_)) {
                return Ok(());
            }
            if self.held_input() != 0 {
                let Some(drain) = &self.activation_drain else {
                    return Ok(());
                };
                let node = self.node.as_ref().expect("attached Node");
                delayed = self
                    .peers
                    .iter()
                    .position(|peer| drain.delayed_reply(node, peer));
                if self.held_input() != 1 || delayed.is_none() {
                    return Ok(());
                }
            }
        }
        match &mut self.handover {
            Handover::Requested(_, recovery, grant) => {
                let node = self.node.as_ref().expect("started Node");
                if !node.pending().drained {
                    return Ok(());
                }
                if let Some(pair) = &recovery.pending_build {
                    if self.config.node.identity.id == recovery.expected.primary_node_id {
                        let target = pair.replacement.identity.native().expect("validated peer");
                        let snapshot = node.snapshot();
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
                // Transport quiescence does not prove the application returned
                // from its Secondary role callback.
                if recovery.pending_admission.is_some() && self.config.node.identity.instance == 2 {
                    let snapshot = node.snapshot();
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
                if self.activation_drain.is_some() {
                    self.finish_activation_drain().await?;
                }
                let Handover::Requested(successor, recovery, grant) =
                    std::mem::take(&mut self.handover)
                else {
                    unreachable!()
                };
                self.start_handover(successor, recovery, grant, delayed)?;
            }
            Handover::Connecting(task, _, _, _, grant) if task.is_finished() => {
                // A native retry may still be executing. Rebind consumes its
                // permit even on refusal; only collected retries may be held.
                if local_work_pending(&self.node.as_ref().expect("attached Node").pending()) {
                    return Ok(());
                }
                let checked = grant.ready();
                if matches!(checked, Ok(false)) {
                    return Ok(());
                }
                let Handover::Connecting(task, replay, recovery, permit, grant) =
                    std::mem::take(&mut self.handover)
                else {
                    unreachable!()
                };
                let connected = task.await.map_err(err).and_then(|result| result);
                let result = connected.and_then(|(link, successor)| {
                    self.fm_candidate = Some(link);
                    checked?;
                    if self.held_input() != 0 || self.recovery_replay(&recovery)? != replay {
                        return Err("local recovery evidence changed during FM connection".into());
                    }
                    Ok(successor)
                });
                let successor = match result {
                    Ok(successor) => successor,
                    Err(error) => {
                        self.cancel_permit()?;
                        return Err(error);
                    }
                };
                let link = self.fm_candidate.as_ref().expect("connected candidate");
                let id = self
                    .node
                    .as_mut()
                    .expect("attached Node")
                    .configured()?
                    .rebind_fm(permit, link.clone())?;
                self.fm_binding = Binding::Open(id);
                self.fm = self.fm_candidate.take();
                self.config.fm = successor;
                self.fm_loss = None;
                self.coordination = Some(Coordination {
                    binding: id,
                    recovery,
                    grant,
                    until: Instant::now() + Duration::from_secs(45),
                    exchange: Exchange::Waiting,
                    inventory: None,
                });
                self.handover = Handover::Negotiating(replay);
            }
            Handover::Redial(replay, retry) if Instant::now() >= *retry => {
                let replay = *replay;
                let Binding::Closed(previous) = self.fm_binding else {
                    return Err("logical redial requires the joined predecessor".into());
                };
                let round = self.coordination.as_mut().ok_or("missing recovery grant")?;
                if !round.authorized(round.binding)? {
                    return Ok(());
                }
                let until = round.until;
                let id = self.grant_logical(previous, self.config.fm.clone(), until)?;
                self.coordination.as_mut().expect("checked grant").binding = id;
                self.handover = Handover::Negotiating(replay);
            }
            Handover::Negotiating(replay)
            | Handover::Proposed(replay)
            | Handover::Ready(replay)
            | Handover::Updated(replay)
            | Handover::Uploaded(replay)
            | Handover::Replay(replay) => {
                let replay = *replay;
                self.coordinate(replay)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn peer_work_pending(&self, round: &Coordination) -> Result<bool> {
        if self.peers.iter().all(|p| p.incoming.is_none()) {
            return Ok(false);
        }
        if !self.is_logical() || !round.admission_published() {
            return Ok(true);
        }
        let snapshot = self.node.as_ref().expect("attached Node").snapshot();
        let state = snapshot.committed.ok_or("missing admission state")?;
        let original = self
            .config
            .authority
            .as_ref()
            .ok_or("missing launch binding")?;
        let mut previous = self.config.generation()?;
        previous.number.generation = original.cohort.allocation.fm.generation;
        for peer in &self.peers {
            let Some(frame) = &peer.incoming else {
                continue;
            };
            let link = peer.link.as_ref().ok_or("missing activation peer")?;
            if snapshot.fenced
                || !link.is_live()
                || !matches!(peer.binding, Binding::Open(_))
                || !completed_activation_retry(&state, link.remote(), frame, &previous)
            {
                return Err("unexpected peer input after admission readiness".into());
            }
        }
        Ok(false)
    }

    fn coordinate(&mut self, replay: Replay) -> Result<()> {
        let round = self.coordination.as_ref().ok_or("missing recovery grant")?;
        if self.fm_binding != Binding::Open(round.binding) || Instant::now() >= round.until {
            return Err("retired recovery grant".into());
        }
        let peer_input = self.peer_work_pending(round)?;
        if let Some(owner) = self.node.as_ref().and_then(Owner::logical) {
            round.check_inventory(owner.control())?;
            if matches!(
                self.handover,
                Handover::Negotiating(_) | Handover::Updated(_)
            ) {
                return Ok(());
            }
            if matches!(self.handover, Handover::Replay(_)) {
                if peer_input {
                    return Err("logical replay route changed".into());
                }
                return self.finish_logical_replay();
            }
            // GetLSN installs the new epoch on the Secondary before Deactivate
            // creates its swap. A quiet link in between is not a stable LFUM.
            if matches!(round.exchange, Exchange::Waiting)
                && round.recovery.pending_removal.is_some()
                && round.recovery.primary_removed()
                && self.config.node.identity.id != round.recovery.expected.primary_node_id
                && owner.control().snapshot().committed.is_some_and(|state| {
                    state.swap.is_none()
                        && state.body.replica.current_role == NativeReplicaRole::Secondary
                        && state.body.unit.current.configuration
                            == round.recovery.expected.configuration_epoch
                })
            {
                return Ok(());
            }
            let pending = owner.pending();
            if !owner.inventory_ready() || peer_input || pending.closing != 0 {
                // A participant can be awaiting its challenge while another
                // finishes copy. No inventory vote has been released yet.
                if matches!(round.exchange, Exchange::Waiting | Exchange::Inventory(_)) {
                    return Ok(());
                }
                // A local timer or receipt can temporarily make execution busy
                // without changing the committed inventory. Never confirm while busy.
                if round.inventory.is_some()
                    && !peer_input
                    && pending.closing == 0
                    && pending.in_flight.is_none()
                    && pending.uncertain.is_empty()
                    && owner.control().peer_command_error().is_none()
                    && !pending
                        .actions
                        .iter()
                        .any(|a| matches!(a.destination, Destination::Peer(_)))
                    && self.recovery_replay(&round.recovery)? == replay
                {
                    return Ok(());
                }
                return Err("logical inventory readiness changed".into());
            }
        } else if !self.fm.as_ref().is_some_and(Link::is_live) {
            return Err("lost configured recovery link".into());
        }
        if peer_input || self.recovery_replay(&round.recovery)? != replay {
            return Err("participant changed during recovery readiness".into());
        }
        let round = self.coordination.as_mut().unwrap();
        let node = self.node.as_mut().expect("attached Node");
        let pending = node.pending();
        if pending.in_flight.is_some()
            || !pending.uncertain.is_empty()
            || pending.closing != 0
            || node.peer_command_error().is_some()
            || (node.logical().is_none() && node.pending_fm_replies().next().is_some())
        {
            return Err("unsettled delivery during recovery readiness".into());
        }
        if pending.generation_exchanges != 0 || local_work_pending(&pending) {
            return Ok(());
        }
        let generation = self.config.generation()?.number;
        let state = node.generation_state();
        match self.handover {
            Handover::Proposed(_) => {
                if state.proposed != generation
                    || state.upload_pending
                    || pending.uploads != 0
                    || (node.logical().is_none()
                        && replay != Replay::Activation
                        && !pending.drained)
                {
                    return Err("inventory readiness outside proposed generation".into());
                }
                if matches!(round.exchange, Exchange::Waiting) {
                    let scope = round.grant.recovery_scope(&round.recovery)?;
                    let local = self.config.node.clone();
                    let check = round.grant.read();
                    round.exchange = Exchange::Inventory(
                        async move {
                            let mut channel = scope.connect(&local).await.map_err(err)?;
                            channel.inventory(check).await.map_err(err)?;
                            Ok(channel)
                        }
                        .boxed(),
                    );
                }
                let Exchange::Inventory(task) = &mut round.exchange else {
                    return Err("duplicate inventory readiness".into());
                };
                if let Some(result) = task.now_or_never() {
                    round.exchange = Exchange::Connected(result?);
                    if node.logical().is_some() {
                        round.inventory =
                            Some(node.snapshot().committed.ok_or("missing voted inventory")?);
                    }
                    self.handover = Handover::Ready(replay);
                }
            }
            Handover::Uploaded(_) => {
                if node.fm_session().source != self.config.fm.identity.native()?
                    || state.receive != generation
                    || state.send != generation
                    || state.upload_pending
                    || pending.uploads != 0
                {
                    return Err("uncorrelated recovery LFUM completion".into());
                }
                if matches!(round.exchange, Exchange::Connected(_)) {
                    if let Owner::Logical(logical) = node {
                        if !round.authorized(round.binding)? {
                            return Ok(());
                        }
                        super::logical::prepare_replay(
                            logical,
                            &self.config,
                            &self.peers,
                            &round.recovery,
                            round.binding,
                            replay,
                        )?;
                    }
                    let Exchange::Connected(channel) =
                        std::mem::replace(&mut round.exchange, Exchange::Waiting)
                    else {
                        unreachable!()
                    };
                    let check = round.grant.read();
                    round.exchange = Exchange::Confirming(
                        async move { channel.consumed(check).await.map_err(err) }.boxed(),
                    );
                }
                let Exchange::Confirming(task) = &mut round.exchange else {
                    return Err("missing readiness channel".into());
                };
                let Some(result) = task.now_or_never() else {
                    return Ok(());
                };
                result?;
                round.exchange = Exchange::Confirmed;
                let state = node.snapshot().committed.ok_or("missing survivor")?;
                if state.body.replica.current_role == NativeReplicaRole::Primary
                    && (node.logical().is_none() || node.pending_fm_replies().next().is_some())
                {
                    self.handover = Handover::Replay(replay);
                } else {
                    node.activate_fm(round.binding)?;
                    self.handover = Handover::Active;
                    self.coordination = None;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn recovery_replay(&self, recovery: &Recovery) -> Result<Replay> {
        let node = self.node.as_ref().expect("started Node");
        let snapshot = node.snapshot();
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
        delayed: Option<usize>,
    ) -> Result<()> {
        let replay = self.recovery_replay(&recovery)?;
        if delayed.is_some() && replay != Replay::Activation {
            return Err("delayed peer reply outside activation recovery".into());
        }
        let Binding::Closed(old) = self.fm_binding else {
            return Err("FM predecessor not closed".into());
        };
        let node = self.node.as_mut().expect("started Node").configured()?;
        let mut next = self.config.clone();
        next.fm = successor;
        let source = next.fm.identity.native()?;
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
        let previous = node.fm_session();
        let candidate = ra::FmSession {
            source: source.clone(),
            generation: next.generation()?.number,
        };
        let authority = self.authority.as_ref().ok_or("missing owner policy")?;
        node.with_generation_state(|generations| {
            authority.authorize(&previous, candidate.clone(), generations)
        })?;
        let permit = node.prepare_fm_rebind(old, candidate)?;
        if let Some(slot) = delayed {
            // Transfer the frame to fube's validated hold in this same turn,
            // before dialing. Never submit it as an old-generation vote.
            let peer = &mut self.peers[slot];
            let Binding::Open(id) = peer.binding else {
                unreachable!()
            };
            let incoming = peer.incoming.take().expect("checked delayed reply");
            match node.admit_peer(id, incoming) {
                Ok(Admission::Accepted) => self.early_activation_held = true,
                Ok(Admission::Retained(frame)) => {
                    peer.incoming = Some(*frame);
                    node.cancel_fm_rebind(old)?;
                    return Err("could not hold delayed activation reply".into());
                }
                Err(error) => {
                    node.cancel_fm_rebind(old)?;
                    return Err(error);
                }
            }
        }
        self.fm_loss = Some("negotiating successor FM".into());
        self.handover = Handover::Connecting(
            tokio::spawn(async move {
                let link = targets
                    .connect(&source, Instant::now() + Duration::from_secs(30))
                    .await?;
                Ok((link, next.fm))
            }),
            replay,
            recovery,
            permit,
            grant,
        );
        Ok(())
    }

    pub(super) fn cancel_permit(&mut self) -> Result<()> {
        let Binding::Closed(old) = self.fm_binding else {
            return Err("missing closed FM predecessor".into());
        };
        self.node
            .as_mut()
            .expect("attached Node")
            .configured()?
            .cancel_fm_rebind(old)
    }
}
