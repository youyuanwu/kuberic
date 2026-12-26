use std::time::Duration;

use fube_node::control::wire::{self, Link, Target, Targets};
use fube_ra::protocol::*;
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

#[derive(Default)]
pub(super) enum Handover {
    #[default]
    Original,
    Requested(Fm, i64, Option<crate::Placement>),
    Connecting(tokio::task::JoinHandle<Result<Link>>),
    Negotiating,
    Updated,
    Replay,
    Active,
    Blocked,
}

impl Handover {
    pub fn request(&mut self, successor: Fm, epoch: i64, removed: Option<crate::Placement>) {
        if matches!(self, Self::Original) {
            *self = Self::Requested(successor, epoch, removed);
        }
    }

    pub fn negotiating(&self) -> bool {
        matches!(self, Self::Negotiating | Self::Updated | Self::Replay)
    }

    pub fn admit(&mut self, node: &Node, incoming: &Incoming, config: &Config) -> Result<()> {
        match (&*self, incoming.action()?.as_str()) {
            (Self::Negotiating, "GenerationProposal") => Ok(()),
            (Self::Negotiating, "GenerationUpdate") => {
                *self = Self::Updated;
                Ok(())
            }
            (Self::Updated, "GenerationProposal") => {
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
                    Self::Replay
                } else {
                    Self::Active
                };
                Ok(())
            }
            (Self::Replay, "DoReconfiguration") => {
                let (body, generation) =
                    decode_do_reconfiguration(&incoming.message).map_err(err)?;
                let snapshot = node.snapshot(config.partition_id()?.guid.0);
                let state = snapshot.committed.ok_or("missing Primary")?;
                if snapshot.fenced
                    || state.body.replica.current_role != NativeReplicaRole::Primary
                    || retained_request(&state)? != &body.configuration
                    || body.phase0_duration != i64::MAX
                    || generation != config.generation()?
                {
                    return Err(
                        "candidate request is not an exact replay of completed configuration"
                            .into(),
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
            Handover::Requested(successor, epoch, removed) => {
                let removed = removed.clone();
                let epoch = *epoch;
                let successor = successor.clone();
                let node = self.node.as_ref().expect("started Node");
                if !self.adapter.fm_quiescent(node)
                    || self.upload.is_pending()
                    || self.fm_incoming.is_some()
                {
                    return;
                }
                if let Err(error) = self.start_handover(successor, epoch, removed.as_ref()) {
                    self.fm_loss = Some(error);
                    self.handover = Handover::Blocked;
                    if let Some(link) = self.fm.take() {
                        link.retire();
                    }
                }
            }
            Handover::Connecting(task) if task.is_finished() => {
                match task.await.map_err(err).and_then(|result| result) {
                    Ok(link) => {
                        self.fm = Some(link);
                        self.fm_loss = None;
                        self.handover = Handover::Negotiating;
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

    fn start_handover(
        &mut self,
        successor: Fm,
        epoch: i64,
        removed: Option<&crate::Placement>,
    ) -> Result<()> {
        let node = self.node.as_ref().expect("started Node");
        let snapshot = node.snapshot(self.config.partition_id()?.guid.0);
        let state = snapshot.committed.ok_or("missing stable replica")?;
        let request = retained_request(&state)?;
        let failover = state
            .swap
            .as_ref()
            .is_some_and(|swap| swap.body.unit.current == state.body.unit.current);
        if snapshot.fenced
            || state.phase != ra::Phase::Ready
            || state.runtime.is_none()
            || (failover && removed.is_none())
            || state.intermediate_configuration.is_some()
            || state.body.unit.current.configuration != epoch
            || removed.is_some_and(|lost| {
                !self.peers.iter().any(|p| &p.placement == lost)
                    || (!failover
                        && !state
                            .reconfiguration
                            .as_ref()
                            .is_some_and(|r| r.secondary_loss))
                    || !request.replicas.0.iter().any(|r| {
                        lost.identity.native().is_ok_and(|node| node == r.node)
                            && r.id == lost.replica_id
                            && r.instance == lost.replica_instance
                            && r.previous_role
                                == if failover {
                                    NativeReplicaRole::Primary
                                } else {
                                    NativeReplicaRole::Secondary
                                }
                            && r.current_role == NativeReplicaRole::None
                            && !r.up
                            && r.state == NativeReplicaState::Dropped
                    })
            })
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
        self.handover = Handover::Connecting(tokio::spawn(async move {
            if let Some(old) = old {
                old.close().await?;
            }
            targets
                .connect(&candidate.source, Instant::now() + Duration::from_secs(30))
                .await
        }));
        Ok(())
    }
}
