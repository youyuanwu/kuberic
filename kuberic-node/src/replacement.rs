use std::time::Duration;

use fube_node::control::{
    controlled::PeerReplacementError,
    wire::{self, Target},
};
use kuberic_fm::PairReplacement;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::Instant,
};

use crate::{err, observer::Grant, Binding, Host, Peer, Placement, Result};

pub(super) enum Events {
    Supervisor(mpsc::Receiver<anyhow::Result<PairReplacement>>),
    Parent {
        launch_owner: kuberic_api::NativeOwner,
        launch_grant: Option<Grant>,
        updates: mpsc::Receiver<ParentUpdate>,
    },
}

pub(super) enum ParentUpdate {
    Peer(Update, Grant),
    Owner(crate::Fm, Box<kuberic_fm::Recovery>, Grant),
    Bootstrap(crate::Fm, Grant),
}

pub(super) struct Update {
    pub previous: Placement,
    pub replacement: Placement,
    pub survivors: [Placement; 2],
    pub removal_epoch: i64,
}

#[derive(Default)]
pub(super) struct Updates {
    pub events: Option<Events>,
    pending: Option<(Update, Instant)>,
    listener: Option<(usize, TcpListener, Instant)>,
    connecting: Option<TcpStream>,
    grant: Option<Grant>,
    pub candidate: Option<wire::Link>,
    #[cfg(feature = "kind-faults")]
    pub held_peer: Option<u64>,
}

impl Updates {
    pub fn new(events: Option<Events>) -> Self {
        Self {
            events,
            ..Default::default()
        }
    }

    pub(super) fn stop_listening(&mut self) {
        self.connecting = None;
        self.listener = None;
    }

    fn can_resume_registration(&self) -> bool {
        self.grant.as_ref().is_some_and(Grant::pending_registration)
    }

    fn authorized(&mut self, disconnected: bool) -> Result<bool> {
        match (&self.events, &mut self.grant) {
            (Some(Events::Parent { .. }), Some(grant)) => grant.peer_ready(disconnected),
            (Some(Events::Supervisor(_)), None) => Ok(true),
            _ => Err("missing replacement authority".into()),
        }
    }
}

impl Host {
    pub(super) async fn advance_replacement(&mut self) -> Result<()> {
        let disconnected = self.control_error().is_some();
        if let Some((slot, listener, deadline)) = &self.replacement.listener {
            if Instant::now() >= *deadline {
                return Err("replacement peer connection timed out".into());
            }
            let slot = *slot;
            let deadline = *deadline;
            #[cfg(feature = "kind-faults")]
            {
                let peer = &self.peers[slot].placement.identity;
                if !disconnected
                    && self
                        .config
                        .run_directory
                        .join(format!("kind-peer-{}-{}.block", peer.id, peer.instance))
                        .try_exists()
                        .map_err(err)?
                {
                    self.replacement.held_peer = Some(peer.instance);
                    return Ok(());
                }
                self.replacement.held_peer = None;
            }
            if self.replacement.candidate.is_none() && self.replacement.connecting.is_none() {
                let Ok(accepted) =
                    tokio::time::timeout(Duration::from_millis(1), listener.accept()).await
                else {
                    return Ok(());
                };
                let (stream, address) = accepted.map_err(err)?;
                let peer = &self.peers[slot];
                if address.ip() != *peer.placement.address.ip() {
                    return Ok(());
                }
                self.replacement.connecting = Some(stream);
            }
            if disconnected && !self.replacement.can_resume_registration() {
                return Err("control lost during peer replacement".into());
            }
            if self.replacement.connecting.is_some() {
                // Completing the handshake lets the replacement dial the FM.
                // Wait out discovery fencing before releasing that last link.
                if disconnected && !self.replacement.authorized(true)? {
                    return Ok(());
                }
                let stream = self.replacement.connecting.take().unwrap();
                self.replacement.candidate = Some(
                    self.targets
                        .accept(
                            &self.peers[slot].placement.identity.native()?,
                            stream,
                            deadline.min(wire::deadline()),
                        )
                        .await?,
                );
            }
            if !self.replacement.authorized(disconnected)? {
                return Ok(());
            }
            let link = self
                .replacement
                .candidate
                .as_ref()
                .expect("accepted replacement");
            let id = self
                .node
                .as_mut()
                .expect("attached Node")
                .register_peer(&self.peers[slot].placement.identity.native()?, link.clone())?;
            self.peers[slot].binding = Binding::Open(id);
            self.peers[slot].link = self.replacement.candidate.take();
            self.replacement.grant = None;
            self.replacement.listener = None;
            return Ok(());
        }

        let (assignment, deadline) = match self.replacement.pending.take() {
            Some(pending) => pending,
            None => {
                let events = self.replacement.events.as_mut().expect("pair owner");
                let update = match events {
                    Events::Supervisor(events) => {
                        let Ok(event) = events.try_recv() else {
                            return Ok(());
                        };
                        let pair = event.map_err(err)?;
                        pair.validate(&self.config.deployment, &self.config.partition)
                            .map_err(err)?;
                        Update {
                            previous: pair.predecessor.placement,
                            replacement: pair.replacement,
                            survivors: pair.survivors,
                            removal_epoch: pair.removal_epoch,
                        }
                    }
                    Events::Parent { updates, .. } => {
                        let Ok(event) = updates.try_recv() else {
                            return Ok(());
                        };
                        match event {
                            ParentUpdate::Peer(update, grant) => {
                                self.replacement.grant = Some(grant);
                                update
                            }
                            ParentUpdate::Owner(fm, recovery, grant) => {
                                self.handover.request(fm, recovery, grant);
                                return Ok(());
                            }
                            ParentUpdate::Bootstrap(..) => {
                                return Err("fresh bootstrap grant after Node attachment".into());
                            }
                        }
                    }
                };
                (update, Instant::now() + self.config.startup_budget())
            }
        };
        if Instant::now() >= deadline {
            return Err("peer replacement did not drain before deadline".into());
        }
        if disconnected && !self.replacement.can_resume_registration() {
            self.replacement.grant = None;
            return Ok(());
        }
        let old = &assignment.previous;
        if self.peers.iter().any(|peer| {
            peer.placement.identity.id == old.identity.id
                && peer.placement.identity.instance > old.identity.instance
        }) {
            self.replacement.grant = None;
            return Ok(());
        }
        let slot = self
            .peers
            .iter()
            .position(|peer| peer.placement == *old)
            .ok_or("replacement does not match the exact predecessor")?;
        if !assignment.survivors.contains(&self.config.node)
            || !assignment
                .survivors
                .contains(&self.peers[1 - slot].placement)
        {
            return Err("replacement changed a surviving placement".into());
        }
        let node = self.node.as_mut().expect("started Node");
        let state = node
            .snapshot()
            .committed
            .ok_or("replacement requires a surviving replica")?;
        if state.body.unit.current.configuration != assignment.removal_epoch {
            return Err("peer replacement does not match local removal epoch".into());
        }
        let previous = old.identity.native()?;
        let successor = assignment.replacement.identity.native()?;
        match self.replacement.authorized(disconnected) {
            Ok(true) => {}
            Ok(false) => {
                self.replacement.pending = Some((assignment, deadline));
                return Ok(());
            }
            Err(error) => {
                // No native mutation yet: refuse the grant, not the surviving process.
                self.replacement.grant = None;
                eprintln!("peer replacement refused: {error}");
                return Ok(());
            }
        }
        let peer = &mut self.peers[slot];
        if let Binding::Open(id) = peer.binding {
            node.retire_peer_link(id, deadline.min(wire::deadline()))?;
            peer.binding = Binding::Closing(id);
        }
        if !matches!(peer.binding, Binding::Closed(_)) {
            self.replacement.pending = Some((assignment, deadline));
            return Ok(());
        }
        match node.replace_peer_after_fencing(
            &previous,
            crate::config::control_placement(&assignment.replacement)?,
        ) {
            Ok(()) => {}
            Err(PeerReplacementError::Busy) => {
                self.replacement.pending = Some((assignment, deadline));
                return Ok(());
            }
            Err(error) => return Err(err(error)),
        }
        // Only the exact incarnation fence can discard its unadmitted frame.
        peer.incoming = None;
        // Once the RA advances, a partial transport/ingress rebind is fatal.
        self.targets
            .replace_after_fencing(
                &previous,
                Target::new(successor, wire::Role::Peer, None, self.config.generation()?)?,
                deadline.min(wire::deadline()),
            )
            .await?;
        self.peers[slot] = Peer {
            placement: assignment.replacement.clone(),
            link: None,
            binding: Binding::Unregistered,
            incoming: None,
            loss: None,
        };
        self.config.peers[slot] = assignment.replacement;
        let listener = TcpListener::bind(self.config.node.address)
            .await
            .map_err(err)?;
        self.replacement.listener = Some((slot, listener, deadline));
        Ok(())
    }
}
