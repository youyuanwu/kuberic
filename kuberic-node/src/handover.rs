use std::time::Duration;

use fube_node::control::wire::{self, Link, Target, Targets};
use fube_ra::protocol::*;
use kuberic_fm::Recovery;
use tokio::time::Instant;

use crate::{err, ra, Config, Fm, Host, Incoming, Node, Result};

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

// Only the original Primary waiting for the built replacement's ActivateReply.
// Replaying this request asks fube for that reply, not another role change.
fn activation_request(state: &ra::EntityState) -> Result<&Configuration> {
    let pending = state.reconfiguration.as_ref().ok_or("missing activation")?;
    let request = &pending.request;
    let [primary, survivor, fresh] = request.replicas.0.as_slice() else {
        return Err("unexpected activation membership".into());
    };
    if !state.fm_primary
        || state.swap.is_some()
        || state.phase != ra::Phase::Ready
        || state.runtime.is_none()
        || !pending.secondary_loss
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

#[derive(Clone, Copy)]
pub(super) enum Replay {
    Configuration,
    Activation,
    Build,
}

#[derive(Default)]
pub(super) enum Handover {
    #[default]
    Original,
    Requested(Fm, Box<Recovery>),
    Connecting(tokio::task::JoinHandle<Result<Link>>, Replay),
    Negotiating(Replay),
    Updated(Replay),
    Replay(Replay),
    Active,
    Blocked,
}

impl Handover {
    pub fn request(&mut self, successor: Fm, recovery: Box<Recovery>) {
        if matches!(self, Self::Original) {
            *self = Self::Requested(successor, recovery);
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
            Self::Negotiating(Replay::Activation)
                | Self::Updated(Replay::Activation)
                | Self::Replay(Replay::Activation)
        )
    }

    pub fn admit(&mut self, node: &Node, incoming: &Incoming, config: &Config) -> Result<()> {
        match (&*self, incoming.action()?.as_str()) {
            (Self::Negotiating(_), "GenerationProposal") => Ok(()),
            (Self::Negotiating(replay), "GenerationUpdate") => {
                *self = Self::Updated(*replay);
                Ok(())
            }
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
                *self = if state.body.replica.current_role == NativeReplicaRole::Primary {
                    Self::Replay(*replay)
                } else {
                    Self::Active
                };
                Ok(())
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
                *self = Self::Active;
                Ok(())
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
                *self = Self::Active;
                Ok(())
            }
            _ => Err("non-negotiation work on candidate FM link".into()),
        }
    }
}

impl Host {
    pub(super) async fn advance_handover(&mut self) {
        match &mut self.handover {
            Handover::Requested(_, recovery) => {
                let node = self.node.as_mut().expect("started Node");
                // drive() can have just produced an old-session reply. Capture
                // it before checking the adapter, not after changing owners.
                self.adapter.capture(node);
                if !self.adapter.fm_quiescent(node)
                    || self.upload.is_pending()
                    || self.fm_incoming.is_some()
                {
                    return;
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
                            return;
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
                        return;
                    }
                }
                let Handover::Requested(successor, recovery) = std::mem::take(&mut self.handover)
                else {
                    unreachable!()
                };
                if let Err(error) = self.start_handover(successor, &recovery) {
                    self.fm_loss = Some(error);
                    self.handover = Handover::Blocked;
                    if let Some(link) = self.fm.take() {
                        link.retire();
                    }
                }
            }
            Handover::Connecting(task, replay) if task.is_finished() => {
                match task.await.map_err(err).and_then(|result| result) {
                    Ok(link) => {
                        self.fm = Some(link);
                        self.fm_loss = None;
                        self.handover = Handover::Negotiating(*replay);
                    }
                    Err(error) => {
                        self.fm_loss = Some(error);
                        self.handover = Handover::Blocked;
                    }
                }
            }
            _ => {}
        }
    }

    fn start_handover(&mut self, successor: Fm, recovery: &Recovery) -> Result<()> {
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
        } else {
            let request = retained_request(&state)?;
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
        let previous = node.fm_session();
        let mut next = self.config.clone();
        next.fm = successor;
        let candidate = ra::FmSession {
            source: next.fm.identity.native()?,
            generation: next.generation()?.number,
        };
        let authority = self.authority.as_ref().ok_or("missing owner policy")?;
        node.with_generation_state(|generations| {
            authority.authorize(&previous, candidate.clone(), generations)
        })
        .map_err(err)?;
        self.adapter.resume_fm_after_quiescence(node)?;
        let mut targets = Targets::new(
            next.node.identity.native()?,
            vec![Target::new(
                candidate.source.clone(),
                wire::Role::Node,
                Some(next.fm.address.into()),
                next.generation()?,
            )?],
        )?
        .source_ip((*next.node.address.ip()).into());
        self.ingress = next.ingress()?;
        self.config.fm = next.fm;
        let old = self.fm.take();
        self.fm_loss = Some("negotiating successor FM".into());
        let replay = if build.is_some() {
            Replay::Build
        } else if activating {
            Replay::Activation
        } else {
            Replay::Configuration
        };
        self.handover = Handover::Connecting(
            tokio::spawn(async move {
                if let Some(old) = old {
                    old.close().await?;
                }
                targets
                    .connect(&candidate.source, Instant::now() + Duration::from_secs(30))
                    .await
            }),
            replay,
        );
        Ok(())
    }
}
