//! Kubernetes grants and evidence for fube's exclusive logical FM route.
use fube_node::control::{
    controlled::{BindingId, RouteEvent, RoutePhase},
    LogicalNode,
};
use fube_ra::protocol::NativeReplicaRole;
use kuberic_fm::Recovery;
use tokio::time::{Duration, Instant};

use crate::{
    channel_loss,
    config::control_placement,
    handover::{self, Handover, Replay},
    ra, Binding, Config, Fm, Host, Owner, Peer, Result,
};

pub(super) fn connected(phase: RoutePhase) -> bool {
    !matches!(phase, RoutePhase::Disconnected | RoutePhase::Connecting)
}

impl Host {
    pub(super) fn is_logical(&self) -> bool {
        matches!(self.node, Some(Owner::Logical(_)))
    }

    pub(super) fn grant_logical(
        &mut self,
        previous: BindingId,
        successor: Fm,
        until: Instant,
    ) -> Result<BindingId> {
        let Some(Owner::Logical(owner)) = &mut self.node else {
            return Err("logical route requires a fresh logical attachment".into());
        };
        let authority = self.authority.as_ref().ok_or("missing owner policy")?;
        let original = owner.control().fm_session();
        let mut next = self.config.clone();
        next.fm = successor;
        let candidate = ra::FmSession {
            source: next.fm.identity.native()?,
            generation: next.generation()?.number,
        };
        owner.control().with_generation_state(|generations| {
            authority.authorize(&original, candidate.clone(), generations)
        })?;
        let id = owner.grant_fm(previous, candidate, next.fm.address.into(), until)?;
        self.config.fm = next.fm;
        self.fm = None;
        self.fm_binding = Binding::Open(id);
        Ok(id)
    }

    pub(super) fn route_event(&mut self, event: RouteEvent) -> Result<()> {
        let logical = self
            .node
            .as_ref()
            .and_then(Owner::logical)
            .ok_or("unexpected logical route")?;
        let (binding, phase) = logical.route();
        match event {
            RouteEvent::Connected(id)
                if self.fm_binding == Binding::Open(id)
                    && binding == id
                    && matches!(self.handover, Handover::Negotiating(_))
                    && phase == RoutePhase::Negotiating =>
            {
                self.fm_loss = None;
            }
            RouteEvent::Received(id) if self.fm_binding == Binding::Open(id) && binding == id => {
                match (&self.handover, phase) {
                    (Handover::Negotiating(replay), RoutePhase::Negotiating) => {
                        self.handover = Handover::Proposed(*replay);
                    }
                    (Handover::Ready(replay), RoutePhase::Uploading) => {
                        self.handover = Handover::Updated(*replay);
                    }
                    (Handover::Replay(_), RoutePhase::Reconciling)
                    | (Handover::Original | Handover::Active, RoutePhase::Active) => {}
                    _ => return self.block_handover("unexpected input on logical FM route".into()),
                }
            }
            RouteEvent::Fenced(id) if self.fm_binding.matches(id) => {
                self.fm_binding = Binding::Closing(id);
                self.fm_loss = Some("logical FM grant fenced".into());
                self.coordination = None;
                self.handover = Handover::Blocked;
            }
            _ => return Err("stale logical FM binding event".into()),
        }
        Ok(())
    }

    pub(super) fn route_failure(&mut self, error: String) -> Result<()> {
        let Some(logical) = self.node.as_ref().and_then(Owner::logical) else {
            return Err(error);
        };
        let (binding, phase) = logical.route();
        if phase != RoutePhase::Disconnected || !matches!(self.fm_binding, Binding::Open(_)) {
            return Err(error);
        }
        // Fube has already revoked this route. A failed dial, unlike an
        // installed binding, has no new channel to join.
        if !self.fm_binding.matches(binding) {
            self.fm_binding = Binding::Closed(binding);
            // EndpointSlice publication can precede Service convergence.
            // Only a dial which installed no binding can be retried.
            if let Handover::Negotiating(replay) = self.handover {
                self.fm_loss = Some(error);
                self.handover =
                    Handover::Redial(replay, Instant::now() + Duration::from_millis(100));
                return Ok(());
            }
            return Err(error);
        }
        self.fm_binding = Binding::Closing(binding);
        if let Some(link) = &self.fm {
            let failure = link.terminal_error().ok_or(error)?;
            channel_loss(&mut self.fm_loss, "FM", failure, false)
        } else {
            self.block_handover(error)
        }
    }

    pub(super) fn finish_logical_replay(&mut self) -> Result<()> {
        let Some(Owner::Logical(node)) = &mut self.node else {
            unreachable!()
        };
        let (binding, phase) = node.route();
        if phase != RoutePhase::Reconciling {
            return Err("logical replay route changed".into());
        }
        if !node.inventory_ready() || node.control().pending_fm_replies().count() < 2 {
            return Ok(());
        }
        let round = self.coordination.as_mut().ok_or("missing replay grant")?;
        if !round.authorized(binding)? {
            return Ok(());
        }
        // Only fube can prove the retry was applied and supersede the old head.
        node.activate_fm(binding)?;
        self.logical_replays = self.logical_replays.saturating_add(1);
        self.coordination = None;
        self.handover = Handover::Active;
        Ok(())
    }
}

pub(super) fn prepare_replay(
    owner: &mut LogicalNode,
    config: &Config,
    peers: &[Peer],
    recovery: &Recovery,
    binding: BindingId,
    replay: Replay,
) -> Result<()> {
    if owner.route() != (binding, RoutePhase::Reconciling) || !owner.inventory_ready() {
        return Err("logical upload has not settled".into());
    }
    let control = owner.control();
    let snapshot = control.snapshot();
    let Some(state) = snapshot.committed else {
        return if !snapshot.fenced
            && replay == Replay::Build
            && recovery.first_build_target() == Some(&config.node)
            && control.pending().drained
        {
            Ok(())
        } else {
            Err("missing replay state".into())
        };
    };
    let primary = config.node.identity.id == recovery.expected.primary_node_id;
    if primary != state.fm_primary
        || primary != (state.body.replica.current_role == NativeReplicaRole::Primary)
    {
        return Err("recovery changed the committed Primary".into());
    }
    let build = if primary && replay == Replay::Build {
        let pair = recovery
            .pending_build
            .as_ref()
            .ok_or("missing repair assignment")?;
        let target = pair.replacement.identity.native()?;
        let Some(remote) = state.remote_idle(&target) else {
            // A first dispatch is possible only before Open. An existing
            // RemoteIdle without a successful result must never take this path.
            let retired = recovery
                .idle_retirement
                .as_ref()
                .map(|idle| idle.request(state.body.unit.clone(), state.body.service.clone()))
                .transpose()
                .map_err(crate::err)?;
            return if recovery
                .build_peer()
                .is_some_and(|peer| config.peers.contains(peer))
                && state
                    .configuration
                    .as_ref()
                    .is_some_and(|c| c.replicas.0.len() == 2)
                && handover::unstarted_build(&state.remote_idles, &target, retired.as_ref())
                && control.pending().drained
            {
                Ok(())
            } else {
                Err("unverified first build or prior Idle removal".into())
            };
        };
        let request = remote
            .fm_request
            .as_deref()
            .ok_or("missing retained build")?;
        if recovery.needs_bootstrap()
            || !config.peers.contains(&pair.replacement)
            || request.unit != state.body.unit
            || request.service != state.body.service
            || request.replica.id != pair.replacement.replica_id
            || request.replica.instance != pair.replacement.replica_instance
            || !handover::completed_build(remote, request)
        {
            return Err("completed build differs from the assigned Idle".into());
        }
        remote.add_reply()
    } else {
        None
    };
    let held = {
        let mut replies = control.pending_fm_replies();
        let Some(reply) = replies.next() else {
            return if control.pending().drained {
                Ok(())
            } else {
                Err("undrained logical recovery".into())
            };
        };
        if replies.next().is_some() || !primary || reply.entity() != config.partition_id()?.guid.0 {
            return Err("ambiguous logical recovery result".into());
        }
        match replay {
            Replay::IdleRemoval => {
                #[cfg(feature = "kind-faults")]
                if reply.action().kind
                    == fube_node::control::dispatch::ActionKind::RemoveReplicaReply
                    && config
                        .run_directory
                        .join("kind-idle-removal.probe")
                        .try_exists()
                        .map_err(crate::err)?
                {
                    let held = reply.action();
                    drop(replies);
                    let idle = &recovery
                        .retiring_idle()
                        .ok_or("missing retirement")?
                        .exit
                        .placement;
                    let Some(Binding::Closed(closed)) = peers
                        .iter()
                        .find(|p| p.placement == *idle)
                        .map(|p| p.binding)
                    else {
                        return Err("missing closed Idle binding".into());
                    };
                    // Probe the native grant only. Never submit a retry or activate this route.
                    let result = owner.authorize_replay_after_peer_exit(
                        binding,
                        held.id,
                        closed,
                        &control_placement(idle)?,
                    );
                    let retained = owner
                        .control()
                        .pending_fm_replies()
                        .any(|r| r.action() == held);
                    crate::emit(
                        &mut std::io::stderr().lock(),
                        &serde_json::json!({
                            "event": "idle_removal_replay_probe", "authorized": result.is_ok(), "error": result.err(),
                            "fm_instance": config.fm.identity.instance, "operation": held.operation,
                            "replica_id": idle.replica_id, "replica_instance": idle.replica_instance,
                            "epoch": state.body.unit.current.configuration, "retained": retained,
                        }),
                    )?;
                }
                return Err("Idle removal replay requires a drained original FM route".into());
            }
            Replay::Build => {
                if !build.is_some_and(|body| reply.matches_add_replica(&body)) {
                    return Err("held build differs from the assigned Idle".into());
                }
            }
            Replay::Configuration => {
                let stable = state
                    .configuration
                    .as_ref()
                    .ok_or("missing stable configuration")?;
                if !reply.matches_reconfiguration(&handover::success(stable)) {
                    return Err("held result differs from completed configuration".into());
                }
            }
        }
        reply.action().id
    };
    if let Some(removed) = &recovery.removed {
        let old = &removed.termination.placement;
        let peer = peers
            .iter()
            .find(|p| p.placement == *old)
            .ok_or("missing exited placement")?;
        let Binding::Closed(closed) = peer.binding else {
            return Err("exited peer has not joined".into());
        };
        owner.authorize_replay_after_peer_exit(binding, held, closed, &control_placement(old)?)
    } else {
        owner.authorize_replay(binding, held)
    }
}
