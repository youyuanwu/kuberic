use std::time::Duration;

use fube_node::control::{
    controlled::{BindingId, PendingWork},
    dispatch::{ActionKind, Destination},
    wire::{self, Link},
    ControlledNode,
};
use fube_ra::protocol::*;
use futures_util::{future::BoxFuture, FutureExt};
use kuberic_fm::{Readiness, Recovery};
use tokio::time::Instant;

use crate::{err, observer::Grant, ra, Binding, Fm, Host, Incoming, Owner, Result};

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

// Require the nominated candidate's original progress exchange, not a new
// GetLSN round or a role alone, on both sides of the promotion status commit.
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

pub(super) fn completed_idle_removal(remote: &ra::RemoteIdle, request: &RemoveReplica) -> bool {
    remote.removal.as_ref().is_some_and(|r| {
        r.fm_request.as_deref() == Some(request)
            && r.fm_operation
                .zip(r.rap_operation)
                .is_some_and(|(fm, rap)| fm < rap)
    }) && remote.remove_reply().is_some_and(|reply| {
        kuberic_fm::matches_idle_removal(&request.unit, &request.replica, &reply)
            && opened_idle(remote, request).is_some_and(|opened| {
                opened.replication_endpoint == reply.replica.replication_endpoint
            })
    })
}

fn original_add(request: &RemoveReplica) -> AddReplica {
    let mut add = request.clone();
    add.replica.up = true;
    add.replica.current_role = NativeReplicaRole::Idle;
    add.replica.state = NativeReplicaState::InBuild;
    add.replica.replication_endpoint.clear();
    add
}

pub(super) fn unstarted_build(
    remotes: &[ra::RemoteIdle],
    target: &NodeInstance,
    retired: Option<&RemoveReplica>,
) -> bool {
    let mut slot = remotes.iter().filter(|r| r.target.id == target.id);
    let Some(request) = retired else {
        return slot.next().is_none();
    };
    // The RA keeps A.2 until the first Add of A.3 supersedes it. Peer
    // rebind alone does not establish that A.2 was opened and removed.
    let Some(old) = slot.next() else {
        return false;
    };
    slot.next().is_none()
        && old.target.instance < target.instance
        && completed_idle_removal(old, request)
}

fn opened_idle(remote: &ra::RemoteIdle, request: &RemoveReplica) -> Option<Replica> {
    let opened = remote.reply.as_ref()?;
    let mut add = original_add(request);
    if remote.target != add.replica.node
        || remote.fm_request.as_deref() != Some(&add)
        || opened.error != 0
        || opened.unit != add.unit
        || opened.replica.replication_endpoint.is_empty()
        || (!request.replica.replication_endpoint.is_empty()
            && request.replica.replication_endpoint != opened.replica.replication_endpoint)
    {
        return None;
    }
    add.replica
        .replication_endpoint
        .clone_from(&opened.replica.replication_endpoint);
    (opened.replica == add.replica).then_some(add.replica)
}

fn unremoved_idle(remote: &ra::RemoteIdle, request: &RemoveReplica) -> Option<Replica> {
    if remote.removal.is_some() || remote.fm_operation.is_none() {
        return None;
    }
    if remote.ready {
        return remote
            .add_reply()
            .filter(|_| completed_build(remote, &original_add(request)))
            .map(|reply| reply.replica);
    }
    let build = remote.build.as_ref()?;
    if !request.replica.replication_endpoint.is_empty()
        || build.result.is_some()
        || build.refresh_pending
    {
        return None;
    }
    opened_idle(remote, request)
}

fn pending_idle_removal(remote: &ra::RemoteIdle, request: &RemoveReplica) -> Option<Replica> {
    let removal = remote.removal.as_ref()?;
    if remote.ready
        || remote.fm_operation? >= removal.fm_operation?
        || removal.fm_request.as_deref() != Some(request)
        || removal.result == Some(0)
        || removal.rap_operation.is_some()
    {
        return None;
    }
    let mut opened = opened_idle(remote, request)?;
    opened.state = NativeReplicaState::Dropped;
    (removal.replica == opened).then_some(opened)
}

pub(super) fn exited_add(
    remote: &ra::RemoteIdle,
    request: &RemoveReplica,
) -> Option<AddReplicaReply> {
    if !request.replica.replication_endpoint.is_empty()
        || remote.fm_operation.is_none()
        || !completed_build(remote, &original_add(request))
    {
        return None;
    }
    remote.add_reply()
}

// A held Add is the one replay that changes the inventory. Keep the entire
// vote fixed except for that Idle's transition to InDrop or removal.
fn applied_add_removal(
    before: &ra::EntityState,
    after: &ra::EntityState,
    request: &RemoveReplica,
) -> Option<()> {
    let target = &request.replica.node;
    let remote = after.remote_idle(target)?;
    let removal = remote.removal.as_ref()?;
    let mut expected = before.clone();
    let old = expected
        .remote_idles
        .iter_mut()
        .find(|r| &r.target == target)?;
    let ready = exited_add(old, request)?;
    if removal.body != before.body || removal.fm_operation? <= old.fm_operation? {
        return None;
    }
    old.ready = false;
    old.removal = Some(removal.clone());
    let replicas = &mut expected.configuration.as_mut()?.replicas.0;
    let index = replicas.iter().position(|r| *r == ready.replica)?;
    if completed_idle_removal(remote, request) {
        replicas.remove(index);
    } else {
        replicas[index] = pending_idle_removal(remote, request)?;
    }
    (expected == *after).then_some(())
}

pub(super) fn success(state: &ra::EntityState, body: &Configuration) -> Option<ConfigurationReply> {
    if let Some(swap) = state.swap.as_ref().filter(|s| s.body.unit == body.unit) {
        return state.completed_swap_reply().filter(|_| swap.body == *body);
    }
    Some(ConfigurationReply {
        unit: body.unit.clone(),
        replicas: body.replicas.clone(),
        error: 0,
    })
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

#[cfg(test)]
fn removed_idle() -> (RemoveReplica, ra::RemoteIdle) {
    let mut request = RemoveReplica::default();
    request.replica.node.instance = 2;
    request.replica.state = NativeReplicaState::Dropped;
    let add = original_add(&request);
    let mut dropped = add.replica.clone();
    dropped.state = NativeReplicaState::Dropped;
    dropped.replication_endpoint = "opened".into();
    let mut opened = add.replica.clone();
    opened
        .replication_endpoint
        .clone_from(&dropped.replication_endpoint);
    let remote = ra::RemoteIdle {
        target: request.replica.node.clone(),
        body: CreateReplica::new(add.clone(), Default::default()).into(),
        reply: Some(AddReplicaReply {
            unit: request.unit.clone(),
            replica: opened,
            error: 0,
        }),
        build: None,
        fm_request: Some(add.into()),
        fm_operation: Some(1),
        ready: false,
        removal: Some(ra::RemoteRemoval {
            body: request.clone().into(),
            replica: dropped,
            fm_request: Some(request.clone().into()),
            fm_operation: Some(2),
            rap_operation: Some(3),
            result: Some(0),
            detail: Default::default(),
        }),
    };
    (request, remote)
}

#[test]
fn first_retry_build_requires_one_exact_retired_idle_for_the_same_slot() {
    let (mut request, mut old) = removed_idle();
    let mut target = old.target.clone();
    target.instance += 1;
    let eligible = |records: &[ra::RemoteIdle], request: &RemoveReplica| {
        unstarted_build(records, &target, Some(request))
    };
    assert!(unstarted_build(&[], &target, None));
    assert!(!unstarted_build(std::slice::from_ref(&old), &target, None));
    assert!(!eligible(&[], &request));
    assert!(!eligible(&[old.clone(), old.clone()], &request));
    assert!(eligible(std::slice::from_ref(&old), &request));
    request.replica.replication_endpoint = "opened".into();
    assert!(!eligible(std::slice::from_ref(&old), &request));
    old.removal.as_mut().unwrap().fm_request = Some(request.clone().into());
    assert!(eligible(std::slice::from_ref(&old), &request));
    for fault in 0..7 {
        let mut changed = old.clone();
        match fault {
            0 => changed.target = target.clone(),
            1 => changed.fm_request = None,
            2 => changed.reply = None,
            3 => changed
                .reply
                .as_mut()
                .unwrap()
                .replica
                .replication_endpoint
                .push('x'),
            4 => changed.removal.as_mut().unwrap().result = None,
            5 => changed.removal.as_mut().unwrap().result = Some(-1),
            _ => changed.removal.as_mut().unwrap().replica.instance += 1,
        }
        assert!(!eligible(&[changed], &request), "fault {fault}");
    }
}

#[test]
fn idle_replay_requires_a_completed_removal_of_the_exact_opened_idle() {
    let (request, mut remote) = removed_idle();
    assert!(completed_idle_removal(&remote, &request));
    assert!(unremoved_idle(&remote, &request).is_none());
    let mut changed = request.clone();
    changed.replica.state = NativeReplicaState::Ready;
    changed.replica.replication_endpoint = "opened".into();
    assert!(!completed_idle_removal(&remote, &changed));
    let mut echo_only = remote.clone();
    echo_only.removal.as_mut().unwrap().rap_operation = None;
    assert!(!completed_idle_removal(&echo_only, &request));
    for result in [None, Some(-1)] {
        remote.removal.as_mut().unwrap().result = result;
        assert!(!completed_idle_removal(&remote, &request));
        assert!(unremoved_idle(&remote, &request).is_none());
    }
    remote.removal.as_mut().unwrap().result = Some(0);
    remote.removal.as_mut().unwrap().replica.instance += 1;
    assert!(!completed_idle_removal(&remote, &request));
}

#[test]
fn pending_removal_requires_the_original_open_and_unfinished_fm_operation() {
    let (request, mut remote) = removed_idle();
    assert!(pending_idle_removal(&remote, &request).is_none());
    for result in [None, Some(-1)] {
        let removal = remote.removal.as_mut().unwrap();
        removal.result = result;
        removal.rap_operation = None;
        let expected = removal.replica.clone();
        assert_eq!(pending_idle_removal(&remote, &request), Some(expected));
        assert!(!completed_idle_removal(&remote, &request));
    }
    for fault in 0..6 {
        let mut changed = remote.clone();
        let removal = changed.removal.as_mut().unwrap();
        match fault {
            0 => removal.fm_operation = Some(1),
            1 => removal.rap_operation = Some(3),
            2 => removal.replica.instance += 1,
            3 => removal.replica.replication_endpoint.push('x'),
            4 => removal.fm_request = None,
            _ => changed.reply = None,
        }
        assert!(
            pending_idle_removal(&changed, &request).is_none(),
            "fault {fault}"
        );
    }
}

#[test]
fn only_an_unaccepted_ready_add_can_be_retired_by_the_down_request() {
    let (mut request, mut remote) = removed_idle();
    let removal = remote.removal.take();
    remote.ready = true;
    remote.build = Some(ra::RemoteBuild {
        body: AddInstance::default().into(),
        result: Some(0),
        refresh_pending: false,
        detail: Default::default(),
    });
    let ready = exited_add(&remote, &request).unwrap();
    assert_eq!(ready.replica.state, NativeReplicaState::Ready);
    assert_eq!(ready.replica.replication_endpoint, "opened");
    request.replica.replication_endpoint = "opened".into();
    assert!(exited_add(&remote, &request).is_none());
    request.replica.replication_endpoint.clear();
    request.replica.instance += 1;
    assert!(exited_add(&remote, &request).is_none());
    request.replica.instance -= 1;
    remote.removal = removal;
    assert!(exited_add(&remote, &request).is_none());
}

#[test]
fn build_replay_needs_the_exact_terminal_success_even_for_an_opened_idle() {
    let mut request = AddReplica::default();
    request.replica.up = true;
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
    assert_eq!(
        unremoved_idle(&remote, &request),
        Some(remote.reply.as_ref().unwrap().replica.clone())
    );
    let mut accepted = request.clone();
    accepted.replica.state = NativeReplicaState::Ready;
    accepted.replica.replication_endpoint = "idle".into();
    assert!(unremoved_idle(&remote, &accepted).is_none());
    for fault in 0..6 {
        let mut changed = remote.clone();
        match fault {
            0 => changed.reply = None,
            1 => changed.reply.as_mut().unwrap().replica.instance += 1,
            2 => changed
                .reply
                .as_mut()
                .unwrap()
                .replica
                .replication_endpoint
                .clear(),
            3 => changed.build.as_mut().unwrap().result = Some(-1),
            4 => changed.build.as_mut().unwrap().refresh_pending = true,
            _ => changed.fm_operation = None,
        }
        assert!(
            unremoved_idle(&changed, &request).is_none(),
            "fault {fault}"
        );
    }
    remote.ready = true;
    for result in [None, Some(-1)] {
        remote.build.as_mut().unwrap().result = result;
        assert!(!completed_build(&remote, &request));
        assert!(unremoved_idle(&remote, &request).is_none());
    }
    remote.build.as_mut().unwrap().result = Some(0);
    assert!(completed_build(&remote, &request));
    assert!(unremoved_idle(&remote, &request).is_some());
    let mut ready = request.clone();
    ready.replica = remote.add_reply().unwrap().replica;
    assert!(unremoved_idle(&remote, &ready).is_some());
    let mut changed = request.clone();
    changed.replica.instance += 1;
    assert!(!completed_build(&remote, &changed));
    assert!(unremoved_idle(&remote, &changed).is_none());
    remote.reply.as_mut().unwrap().error = -1;
    assert!(!completed_build(&remote, &request));
    remote.reply = None;
    assert!(!completed_build(&remote, &request));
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

fn local_work_pending(pending: &PendingWork) -> bool {
    pending.executing || pending.effect_receipts != 0 || pending.command_receipts != 0
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Replay {
    Configuration,
    Build,
    IdleRemoval,
}

impl Replay {
    fn for_recovery(recovery: &Recovery) -> Self {
        if recovery.retiring_idle().is_some() {
            Self::IdleRemoval
        } else if recovery.pending_build.is_some() {
            Self::Build
        } else {
            Self::Configuration
        }
    }
}

pub(super) struct Coordination {
    binding: BindingId,
    recovery: Box<Recovery>,
    grant: Grant,
    until: Instant,
    exchange: Exchange,
    // An empty RA is itself a vote, distinct from not having voted yet.
    inventory: Option<ra::Snapshot>,
}

enum Exchange {
    Waiting,
    Inventory(BoxFuture<'static, Result<Readiness>>),
    Connected(Readiness),
    Confirming(BoxFuture<'static, Result<()>>),
    Confirmed,
    RetiringAdd,
}

impl Coordination {
    pub(super) fn retiring_add(&self) -> bool {
        matches!(self.exchange, Exchange::RetiringAdd)
    }

    pub(super) fn check_inventory(&self, node: &ControlledNode) -> Result<()> {
        if let Some(voted) = &self.inventory {
            let snapshot = node.snapshot();
            if self.retiring_add() && !snapshot.fenced && snapshot.committed != voted.committed {
                let before = voted
                    .committed
                    .as_deref()
                    .ok_or("missing Ready Idle vote")?;
                let after = snapshot
                    .committed
                    .as_deref()
                    .ok_or("missing removal state")?;
                let request = self
                    .recovery
                    .retiring_idle()
                    .ok_or("missing retirement")?
                    .request(before.body.unit.clone(), before.body.service.clone())
                    .map_err(err)?;
                return applied_add_removal(before, after, &request)
                    .ok_or_else(|| "unexpected inventory change during Add retirement".into());
            }
            if snapshot.fenced || snapshot.committed != voted.committed {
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
    Requested(
        Fm,
        Box<Recovery>,
        Grant,
        Option<BoxFuture<'static, Result<()>>>,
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
            *self = Self::Requested(successor, recovery, grant, None);
        }
    }
}

impl Host {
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

    pub(super) fn advance_handover(&mut self) -> Result<()> {
        if let Err(error) = self.try_handover() {
            self.block_handover(error)?;
        }
        Ok(())
    }

    fn try_handover(&mut self) -> Result<()> {
        if matches!(self.handover, Handover::Requested(..)) {
            self.fm_loss
                .get_or_insert_with(|| "predecessor FM revoked".into());
            self.revoke_fm(wire::deadline())?;
            let Binding::Closed(previous) = self.fm_binding else {
                return Ok(());
            };
            let Handover::Requested(_, recovery, grant, attachment) = &mut self.handover else {
                unreachable!()
            };
            if attachment.is_none() {
                if !grant.ready()? {
                    return Ok(());
                }
                if recovery.checks_attachment(&self.config.node) {
                    let connect = grant.connect_attachment(recovery, &self.config.node);
                    let check = grant.read();
                    *attachment = Some(
                        async move {
                            tokio::time::timeout(Duration::from_secs(45), async {
                                connect.await?.attached(check).await
                            })
                            .await
                            .map_err(err)?
                            .map_err(err)
                        }
                        .boxed(),
                    );
                }
            }
            if let Some(task) = attachment {
                let Some(result) = task.now_or_never() else {
                    return Ok(());
                };
                result?;
            }
            let Handover::Requested(successor, recovery, grant, _) =
                std::mem::take(&mut self.handover)
            else {
                unreachable!()
            };
            let replay = Replay::for_recovery(&recovery);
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
        match &mut self.handover {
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
        if !round.admission_published() {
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
        let owner = self
            .node
            .as_ref()
            .and_then(Owner::logical)
            .ok_or("handover requires a logical Node")?;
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
                if state.proposed != generation || state.upload_pending || pending.uploads != 0 {
                    return Err("inventory readiness outside proposed generation".into());
                }
                if matches!(round.exchange, Exchange::Waiting) {
                    let scope = round.grant.recovery_scope(&round.recovery)?;
                    let local = self.config.node.clone();
                    let check = round.grant.read();
                    let snapshot = node.snapshot();
                    if round.recovery.redirected() {
                        round.inventory = Some(snapshot.clone());
                    }
                    round.exchange = Exchange::Inventory(
                        async move {
                            let mut channel = scope
                                .connect_inventory(&local, &snapshot)
                                .await
                                .map_err(err)?;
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
                    round.inventory = Some(node.snapshot());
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
                    let Owner::Logical(logical) = node else {
                        unreachable!()
                    };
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
                if node.snapshot().committed.is_some_and(|state| {
                    state.body.replica.current_role == NativeReplicaRole::Primary
                }) && node.pending_fm_replies().next().is_some()
                {
                    if replay == Replay::IdleRemoval
                        && node
                            .pending_fm_replies()
                            .next()
                            .is_some_and(|r| r.action().kind == ActionKind::AddReplicaReply)
                    {
                        round.exchange = Exchange::RetiringAdd;
                    }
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
        if snapshot.committed.is_none()
            && !snapshot.fenced
            && self.bootstrapped
            && recovery.first_build_target() == Some(&self.config.node)
            && self
                .peers
                .iter()
                .all(|p| p.link.as_ref().is_some_and(Link::is_live))
        {
            return Ok(Replay::Build);
        }
        let state = snapshot.committed.ok_or("missing stable replica")?;
        let baseline = recovery.promotion_baseline(state.body.unit.current.configuration);
        let redirect = recovery
            .redirect_baseline(state.body.unit.current.configuration)
            .is_some();
        let epoch = if redirect {
            recovery.expected.configuration_epoch - 0x1_0000_0001
        } else {
            baseline.unwrap_or(&recovery.expected).configuration_epoch
        };
        let removed = if recovery.launch_pending {
            recovery.build_peer()
        } else {
            recovery.exited().map(|r| &r.placement)
        };
        let build = recovery.pending_build.as_deref();
        let idle = build.is_some_and(|p| p.replacement == self.config.node);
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
        } else if baseline.is_some() || redirect {
            let failed = removed.ok_or("missing original Primary")?;
            if state.fm_primary
                || state.body.replica.current_role != NativeReplicaRole::Secondary
                || !state.peer_opened_lifetime()
                || state.peer_terminal_report()
                || (!redirect
                    && (state.swap.is_some()
                        || state.progress_query.is_some()
                        || retained_request(&state)?.replicas.0.len() != 3))
                || !self
                    .peers
                    .iter()
                    .any(|p| p.placement == *failed && matches!(p.binding, Binding::Closed(_)))
                || node.pending_fm_replies().next().is_some()
            {
                return Err("undispatched promotion requires both drained Secondaries".into());
            }
        } else {
            let request = retained_request(&state)?;
            if recovery.primary_removed() {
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
            if let Some(lost) = recovery.removed_voter() {
                let old = &lost.placement;
                let peer = recovery.build_peer().unwrap_or(old);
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
            if let Some(retirement) = recovery.retiring_idle() {
                if self.config.node.identity.id == recovery.expected.primary_node_id {
                    let request = retirement
                        .request(state.body.unit.clone(), state.body.service.clone())
                        .map_err(err)?;
                    let remote = state
                        .remote_idle(&request.replica.node)
                        .ok_or("missing retired Idle")?;
                    let outstanding = unremoved_idle(remote, &request)
                        .or_else(|| {
                            let pending = state.pending_repair_removal()?;
                            if remote.removal.as_ref() != Some(pending) {
                                return None;
                            }
                            pending_idle_removal(remote, &request)
                        })
                        .is_some_and(|mut opened| {
                            if !state.configuration.as_ref().is_some_and(|c| {
                                c.replicas.0.len() == 3 && c.replicas.0.contains(&opened)
                            }) {
                                return false;
                            }
                            // LFUM projects the local InDrop entry as down.
                            if opened.state == NativeReplicaState::Dropped {
                                opened.up = false;
                            }
                            retirement.unremoved_idle(&request.service, &opened)
                        });
                    if !state.fm_primary
                        || !(completed_idle_removal(remote, &request) || outstanding)
                    {
                        return Err("expected an exact opened, pending or removed Idle".into());
                    }
                }
            }
        }
        if snapshot.fenced
            || state.phase != ra::Phase::Ready
            || state.runtime.is_none()
            || (failover && removed.is_none() && build.is_none())
            || state.intermediate_configuration.is_some()
            || state.body.unit.current.configuration != epoch
            || self.peers.iter().any(|p| {
                let expected_live = Some(&p.placement) != removed;
                p.link.as_ref().is_some_and(Link::is_live) != expected_live
            })
        {
            return Err("FM recovery requires the quiescent committed membership".into());
        }
        Ok(Replay::for_recovery(recovery))
    }
}
