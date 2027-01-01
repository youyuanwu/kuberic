use super::{channel_loss, handover, wire, Binding, Host, Instant, Lifetime, Link, Owner, Result};
use fube_node::control::{
    controlled::{Admission, BindingId, ControlEvent, RouteEvent, RoutePhase},
    dispatch::{ActionKind, Destination, ManagerId},
};
use fube_ra::protocol::{decode_activate, decode_add_replica, decode_get_lsn};
use futures_util::FutureExt;
use std::time::Duration;

impl Host {
    pub(super) fn held_input(&self) -> usize {
        usize::from(self.fm_incoming.is_some())
            + self.peers.iter().filter(|p| p.incoming.is_some()).count()
    }

    pub(super) fn revoke_fm(&mut self, until: Instant) -> Result<()> {
        self.coordination = None;
        if let Binding::Open(id) = self.fm_binding {
            let owner = self.node.as_mut().expect("attached FM");
            if !owner
                .logical()
                .is_some_and(|l| l.route().1 == RoutePhase::Disconnected)
            {
                owner.revoke_fm(id, until)?;
            }
            if let Some(logical) = owner.logical() {
                if logical.route().0 != id {
                    self.fm_binding = Binding::Closed(logical.route().0);
                    return Ok(());
                }
            }
            self.fm_binding = Binding::Closing(id);
            self.activation_drain = None;
        }
        Ok(())
    }

    pub(super) fn lose_fm(&mut self, stopping: bool) -> Result<()> {
        let Binding::Open(id) = self.fm_binding else {
            return Ok(());
        };
        if stopping || self.is_logical() {
            return self.revoke_fm(wire::deadline());
        }
        if let Some(drain) = &self.activation_drain {
            return if Instant::now() >= drain.until {
                self.revoke_fm(wire::deadline())
            } else {
                Ok(())
            };
        }
        let node = self.node.as_mut().expect("attached Node");
        if matches!(
            self.handover,
            handover::Handover::Original | handover::Handover::Requested(..)
        ) {
            if let Some(drain) = handover::ActivationDrain::new(node, &self.config) {
                self.fm.as_ref().expect("registered FM").retire();
                node.configured()?
                    .begin_fm_drain(id, drain.until + Duration::from_secs(3))?;
                self.activation_drain = Some(drain);
                return Ok(());
            }
        }
        self.revoke_fm(wire::deadline())
    }

    pub(super) async fn finish_activation_drain(&mut self) -> Result<()> {
        // Join the already retired transport in this drained turn. Another
        // local drive could regenerate Activate before permit preparation.
        let deadline = wire::deadline();
        self.revoke_fm(deadline)?;
        let node = self.node.as_mut().expect("attached Node");
        let event = tokio::time::timeout_at(deadline, node.next_event())
            .await
            .map_err(super::err)??;
        self.event(event)?;
        if !matches!(self.fm_binding, Binding::Closed(_)) {
            return Err("activation drain did not join the predecessor".into());
        }
        Ok(())
    }

    pub(super) fn observe_channels(&mut self, stopping: bool) -> Result<()> {
        if let Binding::Open(_) = self.fm_binding {
            if let Some(error) = self.fm.as_ref().and_then(Link::terminal_error) {
                self.lose_fm(stopping)?;
                channel_loss(&mut self.fm_loss, "FM", error, stopping)?;
            }
        }
        for peer in &mut self.peers {
            if let Binding::Open(id) = peer.binding {
                if let Some(error) = peer.link.as_ref().and_then(Link::terminal_error) {
                    self.node
                        .as_mut()
                        .expect("attached peer")
                        .retire_peer_link(id, wire::deadline())?;
                    peer.binding = Binding::Closing(id);
                    channel_loss(
                        &mut peer.loss,
                        &format!("peer {}", peer.placement.identity.id),
                        error,
                        stopping,
                    )?;
                }
            }
        }
        Ok(())
    }

    fn closed(&mut self, id: BindingId) -> Result<()> {
        let binding = std::iter::once(&mut self.fm_binding)
            .chain(self.peers.iter_mut().map(|p| &mut p.binding))
            .find(|b| **b == Binding::Closing(id))
            .ok_or("unexpected control channel closure")?;
        *binding = Binding::Closed(id);
        Ok(())
    }

    fn event(&mut self, event: RouteEvent) -> Result<()> {
        let RouteEvent::Control(event) = event else {
            return self.route_event(event);
        };
        match event {
            ControlEvent::Closed(id) => self.closed(id)?,
            ControlEvent::WriteFailed {
                action,
                binding,
                error,
            } => {
                self.reply_attempt = None;
                let reason = format!("uncertain write {action:?} on {binding:?}: {error}");
                if self.fm_binding.matches(binding) {
                    self.fm_loss = Some(reason.clone());
                    self.revoke_fm(wire::deadline())?;
                    return Err(reason);
                }
                let peer = self
                    .peers
                    .iter_mut()
                    .find(|p| p.binding.matches(binding))
                    .ok_or("unknown peer write binding")?;
                peer.loss = Some(reason);
                if let Binding::Open(id) = peer.binding {
                    self.node
                        .as_mut()
                        .expect("attached peer")
                        .retire_peer_link(id, wire::deadline())?;
                    peer.binding = Binding::Closing(id);
                }
            }
            ControlEvent::NotSubmitted(_) => self.reply_attempt = None,
            // A completed write is diagnostic, not an FM acknowledgement.
            ControlEvent::Written(id) => {
                if let Some((_, kind)) = self
                    .reply_attempt
                    .take()
                    .filter(|(action, _)| *action == id)
                {
                    let count = match kind {
                        ActionKind::AddReplicaReply => &mut self.build_reply_writes,
                        ActionKind::DoReconfigurationReply => &mut self.configuration_reply_writes,
                        _ => return Ok(()),
                    };
                    *count = count.saturating_add(1);
                }
            }
            ControlEvent::Upload(_) => {
                if let handover::Handover::Updated(replay) = self.handover {
                    let node = self.node.as_ref().expect("attached Node");
                    if !node.generation_state().upload_pending
                        && node.pending().uploads == 0
                        && node
                            .logical()
                            .is_none_or(|n| n.route().1 == RoutePhase::Reconciling)
                    {
                        self.handover = handover::Handover::Uploaded(replay);
                    }
                }
            }
            ControlEvent::ProposalApplied | ControlEvent::GenerationReply => {}
        }
        Ok(())
    }

    pub(super) fn poll_events(&mut self) -> Result<()> {
        let node = self.node.as_mut().expect("attached Node");
        // A logical read owns the frame even if local work prevents immediate
        // admission. Leave the generation update on the link until it can apply.
        if matches!(self.handover, handover::Handover::Ready(_)) {
            if let Some(logical) = node.logical() {
                let round = self.coordination.as_ref().ok_or("missing recovery grant")?;
                if !logical.inventory_ready() || round.check_inventory(logical.control()).is_err() {
                    return Ok(());
                }
            }
        }
        if let Some(result) = node.next_event().now_or_never() {
            match result {
                Ok(event) => self.event(event)?,
                Err(error) => self.route_failure(error)?,
            }
        }
        Ok(())
    }

    fn dispatch(&mut self) -> Result<()> {
        let node = self.node.as_mut().expect("attached Node");
        let offers = node.offers();
        for offset in 0..offers.len() {
            let index = (self.next_offer + offset) % offers.len();
            let offer = &offers[index];
            if self
                .activation_drain
                .as_ref()
                .is_some_and(|drain| !drain.permits(offer))
            {
                continue;
            }
            let binding = match &offer.destination {
                Destination::Manager(ManagerId::Fm) => self.fm_binding,
                Destination::Manager(ManagerId::Fmm) => continue,
                Destination::Peer(target) => {
                    let Some(peer) = self.peers.iter().find(|p| {
                        p.link
                            .as_ref()
                            .is_some_and(|l| l.remote() == target && l.is_live())
                    }) else {
                        continue;
                    };
                    peer.binding
                }
            };
            if let Binding::Open(id) = binding {
                // KinD can delay one peer reply before claim without stopping
                // the Node, its lease renewals or its FM transport.
                #[cfg(feature = "kind-faults")]
                if matches!(
                    offer.kind,
                    ActionKind::GetLsnReply
                        | ActionKind::DeactivateReply
                        | ActionKind::ActivateReply
                ) && self
                    .config
                    .run_directory
                    .join(format!("kind-{:?}.block", offer.kind))
                    .try_exists()
                    .map_err(super::err)?
                {
                    self.held_peer_reply = Some(offer.id);
                    continue;
                }
                if binding == self.fm_binding {
                    self.offline_reply = None;
                }
                node.start_send(offer.id, id, wire::deadline())?;
                self.reply_attempt = (binding == self.fm_binding).then_some((offer.id, offer.kind));
                self.next_offer = index + 1;
                break;
            }
        }
        Ok(())
    }

    pub(super) async fn step(&mut self, stopping: bool) -> Result<()> {
        let logical = self.is_logical();
        if logical {
            self.observe_channels(stopping)?;
        }
        self.drive_node(stopping)?;
        self.observe_channels(stopping)?;
        let node = self.node.as_mut().expect("attached Node");
        let empty = node.pending_fm_replies().next().is_none();
        // collect can consume command receipts even with a blocked response.
        if let Some(reply) = &mut self.offline_reply {
            reply.observe_backlog(&node.pending());
        }
        if let Owner::Configured(node) = node {
            node.collect(Instant::now())?;
        }
        if !logical && self.lifetime == Lifetime::DisposablePair {
            handover::OfflineReply::observe(
                &mut self.offline_reply,
                empty,
                matches!(self.fm_binding, Binding::Open(_)),
                node,
                &self.config,
            );
        }
        self.poll_events()?;
        if !stopping && self.replacement.events.is_some() {
            self.advance_replacement().await?;
            self.advance_handover().await?;
        }
        // A loss observed during an authority check must fence the owner before
        // advance can retire an obsolete predecessor response.
        self.observe_channels(stopping)?;
        if self.error.is_some() {
            return Ok(());
        }
        // Never run native obsolescence or timers on the lost FM binding.
        if !logical && self.activation_drain.is_none() {
            self.node
                .as_mut()
                .expect("attached Node")
                .configured()?
                .advance(Instant::now())?;
        }
        self.dispatch()?;
        self.poll_events()?;
        self.receive_peers(stopping).await?;
        if logical {
            Ok(())
        } else {
            self.receive_fm(stopping).await
        }
    }

    async fn receive_peers(&mut self, stopping: bool) -> Result<()> {
        let logical = self.is_logical();
        let published = logical
            && self
                .coordination
                .as_ref()
                .is_some_and(|round| round.admission_published());
        let ordinary = logical
            || (matches!(self.fm_binding, Binding::Open(_))
                && !self.handover.negotiating()
                && self.control_error().is_none());
        if !ordinary && self.lifetime == Lifetime::FixedNode {
            return Ok(());
        }
        let empty_input = self.held_input() == 0;
        let node = self.node.as_mut().expect("attached Node");
        if let Some(drain) = &mut self.activation_drain {
            if empty_input && !drain.observed_empty && node.pending().drained {
                drain.observed_empty = true;
            }
        }
        for peer in &mut self.peers {
            let Binding::Open(id) = peer.binding else {
                continue;
            };
            let link = peer.link.as_ref().expect("registered peer");
            // Delay one retry, not the peer's wire handoff. Later frames still
            // need to be received before the transport's handler deadline.
            #[cfg(feature = "kind-faults")]
            if peer.incoming.is_none()
                && self
                    .delayed_activate
                    .as_ref()
                    .is_some_and(|(binding, _)| *binding == id)
            {
                let gate = self.config.run_directory.join("kind-ActivateRetry.block");
                let phase = match self.handover {
                    handover::Handover::Ready(_) => Some("ready"),
                    handover::Handover::Uploaded(_) => Some("uploaded"),
                    _ => None,
                };
                if let Some(phase) = phase {
                    if std::fs::read_to_string(&gate).map_err(super::err)? == phase {
                        std::fs::remove_file(gate).map_err(super::err)?;
                        peer.incoming = self.delayed_activate.take().map(|(_, frame)| *frame);
                    }
                }
            }
            if peer.incoming.is_none() {
                match link
                    .receive_checked(Instant::now() + Duration::from_millis(1))
                    .await
                {
                    Ok(incoming) => peer.incoming = incoming,
                    Err(wire::ReceiveError::Transport(error)) => {
                        node.retire_peer_link(id, wire::deadline())?;
                        peer.binding = Binding::Closing(id);
                        channel_loss(
                            &mut peer.loss,
                            &format!("peer {}", peer.placement.identity.id),
                            error,
                            stopping,
                        )?;
                        if self.lifetime == Lifetime::FixedNode {
                            break;
                        }
                        continue;
                    }
                    Err(wire::ReceiveError::Invalid(error))
                        if self.lifetime == Lifetime::DisposablePair
                            && kuberic_fm::closed_one_way(link, &error) =>
                    {
                        continue
                    }
                    Err(wire::ReceiveError::Invalid(error)) => return Err(error),
                }
            }
            // Do not start new RA work after voting. Coordination checks the
            // buffered frame; fube consumes exact retries as stale after activation.
            if published {
                continue;
            }
            // Service the bounded wire handoff even while RA admission is paused.
            if !ordinary
                && !self.handover.waiting_for_activation_replay()
                && !self.activation_drain.as_ref().is_some_and(|drain| {
                    peer.incoming
                        .as_ref()
                        .is_some_and(|frame| drain.retry(node, link, frame))
                })
            {
                continue;
            }
            let Some(frame) = peer.incoming.take() else {
                continue;
            };
            let generation = decode_activate(&frame.message)
                .ok()
                .map(|(_, header)| header.number.generation);
            #[cfg(feature = "kind-faults")]
            if generation == Some(1)
                && self.activate_submissions == 1
                && self.delayed_activate.is_none()
                && self
                    .config
                    .run_directory
                    .join("kind-ActivateRetry.block")
                    .try_exists()
                    .map_err(super::err)?
            {
                self.delayed_activate = Some((id, Box::new(frame)));
                continue;
            }
            let get_lsn = generation
                .is_none()
                .then(|| decode_get_lsn(&frame.message).ok())
                .flatten();
            #[cfg(feature = "kind-faults")]
            let retry = get_lsn.as_ref().is_some_and(|(request, header)| {
                !header.for_fm_replica
                    && header.number.generation == 1
                    && header.number == node.generation_state().receive
                    && node.snapshot().committed.is_some_and(|state| {
                        state.progress_query.as_ref().is_some_and(|query| {
                            query.source == *link.remote()
                                && query.request == *request
                                && query.error == 0
                                && query.reply.is_some()
                        })
                    })
            });
            match node.admit_peer(id, frame)? {
                Admission::Retained(frame) => peer.incoming = Some(*frame),
                Admission::Accepted => {
                    if let Some(generation) = generation {
                        self.activate_submissions = self.activate_submissions.saturating_add(1);
                        self.last_activate_generation = Some(generation);
                    } else if get_lsn.is_some() {
                        self.get_lsn_submissions = self.get_lsn_submissions.saturating_add(1);
                        #[cfg(feature = "kind-faults")]
                        if retry {
                            self.get_lsn_retries = self.get_lsn_retries.saturating_add(1);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn receive_fm(&mut self, stopping: bool) -> Result<()> {
        let Binding::Open(id) = self.fm_binding else {
            return Ok(());
        };
        if self.control_error().is_some() || stopping && self.handover.negotiating() {
            return Ok(());
        }
        let link = self.fm.as_ref().expect("registered FM");
        if self.fm_incoming.is_none() {
            match link
                .receive_checked(Instant::now() + Duration::from_millis(1))
                .await
            {
                Ok(incoming) => self.fm_incoming = incoming,
                Err(wire::ReceiveError::Transport(error)) => {
                    self.lose_fm(stopping)?;
                    return channel_loss(&mut self.fm_loss, "FM", error, stopping);
                }
                Err(wire::ReceiveError::Invalid(error)) => return Err(error),
            }
        }
        let node = self.node.as_mut().expect("attached Node");
        if self.handover.negotiating() {
            if self.fm_incoming.is_some()
                && (self.peers.iter().any(|p| p.incoming.is_some())
                    || matches!(
                        self.handover,
                        handover::Handover::Proposed(_)
                            | handover::Handover::Updated(_)
                            | handover::Handover::Uploaded(_)
                    ))
            {
                return self.block_handover("native input before recovery readiness".into());
            }
            let pending = node.pending();
            if pending.generation_exchanges != 0
                || pending.uploads != 0
                || node.generation_state().upload_pending
                || handover::local_work_pending(&pending)
            {
                return Ok(());
            }
        }
        let Some(frame) = &self.fm_incoming else {
            return Ok(());
        };
        if matches!(
            self.handover,
            handover::Handover::Ready(_) | handover::Handover::Replay(_)
        ) {
            match self
                .coordination
                .as_mut()
                .ok_or("missing recovery grant")?
                .authorized(id)
            {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(reason) => return self.block_handover(reason),
            }
        }
        if stopping
            && (frame.bootstrap_method() == Some(wire::BootstrapMethod::GenerationProposal)
                || frame.is_generation_update())
        {
            return Ok(());
        }
        let add_replica = decode_add_replica(&frame.message).is_ok();
        let frame = self.fm_incoming.take().expect("checked incoming FM frame");
        let transition = if self.handover.negotiating() {
            match self.handover.transition(node, &frame, &self.config) {
                Ok(next) => Some(next),
                Err(reason) => return self.block_handover(reason),
            }
        } else {
            None
        };
        match node.configured()?.admit_fm(id, frame)? {
            Admission::Retained(frame) => self.fm_incoming = Some(*frame),
            Admission::Accepted => {
                if add_replica {
                    self.add_replica_submissions = self.add_replica_submissions.saturating_add(1);
                }
                if let Some(next) = transition {
                    self.submitted(id, next)?;
                }
            }
        }
        Ok(())
    }

    pub(super) async fn settle_generation(&mut self, deadline: Instant) -> Result<()> {
        let until = deadline.min(wire::deadline());
        while let Some(node) = &mut self.node {
            if node.pending().generation_exchanges == 0 {
                break;
            }
            let event = tokio::time::timeout_at(until, node.next_event())
                .await
                .map_err(super::err)??;
            self.event(event)?;
        }
        Ok(())
    }

    pub(super) async fn close_channels(&mut self, deadline: Instant) -> Result<()> {
        if let Err(error) = self.observe_channels(true) {
            self.fail(error);
        }
        self.revoke_fm(deadline)?;
        for peer in &mut self.peers {
            if let Binding::Open(id) = peer.binding {
                self.node
                    .as_mut()
                    .expect("attached peer")
                    .retire_peer_link(id, deadline)?;
                peer.binding = Binding::Closing(id);
            }
        }
        let mut failure = None;
        for link in self
            .fm
            .iter()
            .filter(|_| self.fm_binding == Binding::Unregistered)
            .chain(
                self.peers
                    .iter()
                    .filter(|p| p.binding == Binding::Unregistered)
                    .filter_map(|p| p.link.as_ref()),
            )
            .chain(self.replacement.candidate.iter())
            .chain(self.fm_candidate.iter())
        {
            link.retire();
            if let Err(error) = link.closed(deadline).await {
                failure = Some(error);
            }
        }
        while let Some(node) = &mut self.node {
            let p = node.pending();
            if p.closing == 0
                && p.in_flight.is_none()
                && p.generation_exchanges == 0
                && !node
                    .logical()
                    .is_some_and(|n| n.route().1 == RoutePhase::Connecting)
            {
                break;
            }
            let event = tokio::time::timeout_at(deadline, node.next_event())
                .await
                .map_err(super::err)?;
            if let Err(error) = event.and_then(|event| self.event(event)) {
                // A failed write or exchange is not a failed link join. Only
                // Closed can move a registered binding out of Closing.
                self.fail(error);
            }
        }
        if matches!(self.fm_binding, Binding::Closing(_))
            || self
                .peers
                .iter()
                .any(|peer| matches!(peer.binding, Binding::Closing(_)))
        {
            return Err("original control Channel cleanup incomplete".into());
        }
        failure.map_or(Ok(()), Err)
    }
}
