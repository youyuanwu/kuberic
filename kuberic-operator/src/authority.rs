use anyhow::{ensure, Context, Result};
use kuberic_fm::{AcceptedIntent, AuthorityProjection, NativeProposal};

use crate::{
    AcceptedNativeIntent, ControllerPhase, FmObservation, FrozenCohort, KubericSet,
    KubericSetStatus, NativeAuthority, SwitchoverStatus,
};

/// A handoff effect derived from an observed committed parent, not a target request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedSwitchover {
    cohort: FrozenCohort,
    intent: SwitchoverStatus,
}

impl CommittedSwitchover {
    pub fn cohort(&self) -> &FrozenCohort {
        &self.cohort
    }
    pub fn intent(&self) -> &SwitchoverStatus {
        &self.intent
    }
}

/// A checked interpretation of one parent revision, not native readiness or recovery.
pub(crate) struct AuthorityView<'a> {
    set: &'a KubericSet,
    status: &'a KubericSetStatus,
    authority: &'a NativeAuthority,
    projection: AuthorityProjection,
}

impl<'a> AuthorityView<'a> {
    pub(crate) fn new(set: &'a KubericSet) -> Result<Self> {
        let projection = kuberic_api::validate_authority(set)?;
        let status = set
            .status
            .as_ref()
            .context("missing native authority status")?;
        let authority = status
            .native_authority
            .as_ref()
            .context("missing native authority")?;
        Ok(Self {
            set,
            status,
            authority,
            projection,
        })
    }

    pub(crate) fn projection(&self) -> &AuthorityProjection {
        &self.projection
    }

    pub(crate) fn native_status(
        &self,
        proposal: &NativeProposal,
        observation: &crate::Observation,
    ) -> Result<Option<KubericSetStatus>> {
        let cohort = self
            .status
            .cohort()
            .context("native work requires complete original bindings")?;
        let mut config = cohort.fm_config()?;
        if kuberic_api::successor_of(&self.authority.owner, &cohort.allocation.fm) {
            config.fm.identity.instance = self.authority.owner.instance;
            config.fm.generation = self.authority.owner.generation;
        }
        ensure!(
            proposal.matches_config(&config)
                && self.authority.owner.instance == config.fm.identity.instance
                && self.authority.owner.generation == config.fm.generation,
            "native work requires the original admitted owner and exact session scope"
        );
        let unchanged_observation = proposal.is_observation()
            && proposal.before() == proposal.after()
            && proposal.before().completed == self.projection.completed
            && proposal.before().repair == self.projection.repair
            && proposal.before().accepted.is_none()
            && matches!(
                self.projection.accepted,
                Some(AcceptedIntent::Switchover { .. })
            );
        ensure!(
            proposal.before() == &self.projection
                || proposal.after() == &self.projection
                || unchanged_observation,
            "native work no longer matches committed C, intent or repair"
        );
        let mut next = self.status.clone();
        if self.status.pending_node_up().is_some() && proposal.completes_replacement_bootstrap() {
            let pair = proposal
                .status()
                .pair_replacement
                .as_ref()
                .context("missing bootstrap assignment")?;
            ensure!(
                self.status.phase == ControllerPhase::Restoring
                    && proposal.before() == &self.projection
                    && proposal.after() == &self.projection
                    && proposal.status().bootstrapped_nodes == 3
                    && config.nodes.contains(&pair.replacement),
                "bootstrap changed the bound replacement or committed repair"
            );
            // Commit before allowing the empty inventory ACK. Past this point
            // the Node may attach and can no longer repeat fresh bootstrap.
            next.pair_retirement.as_mut().unwrap().node_up_pending = false;
        }
        if proposal.before() == &self.projection && proposal.after() != &self.projection {
            next.native_authority
                .as_mut()
                .context("missing versioned native authority")?
                .update(proposal.after());
            if let Some(kuberic_fm::PairEvent::RetireIdle { .. }) = proposal.pair_event() {
                let failed = crate::pairs::failed_replacement(observation)
                    .context("missing verified failed Idle exit")?;
                next.failed_replacement = Some(Box::new(failed));
                next.service_endpoint = None;
            }
            if let Some(kuberic_fm::PairEvent::Terminated(receipt)) = proposal.pair_event() {
                let index = cohort
                    .fm_config()?
                    .nodes
                    .iter()
                    .position(|node| *node == receipt.placement)
                    .context("foreign terminated placement")?;
                next.pair_retirement = Some(Box::new(crate::PairRetirement {
                    launch_pending: false,
                    node_up_pending: false,
                    cleanup_started: false,
                    container_id: None,
                    node_id: receipt.placement.identity.id.clone(),
                    predecessor: cohort.bindings[index].clone(),
                    removal_epoch: None,
                    removal_replay: None,
                    vacated: false,
                }));
            }
            if let Some(completed) = &proposal.after().completed {
                if completed.members.len() == 2 {
                    let retired = next
                        .pair_retirement
                        .as_mut()
                        .context("missing confirmed predecessor")?;
                    retired.removal_epoch = Some(completed.configuration_epoch);
                    if let Some(removed) = proposal
                        .removed_pair()
                        .filter(|_| retired.container_id.is_some())
                    {
                        let evidence = kuberic_api::RemovalReplay {
                            replication_endpoint: removed.replication_endpoint,
                            service_endpoint: removed.service_endpoint,
                            host_pid: removed.termination.host_pid,
                            application_pid: removed.termination.application_pid,
                        };
                        ensure!(
                            retired
                                .removal_replay
                                .as_ref()
                                .is_none_or(|old| old == &evidence),
                            "removal changed the accepted loss evidence"
                        );
                        retired.removal_replay = Some(evidence);
                    }
                } else if proposal.after().repair.is_none() {
                    next.pair_retirement = None;
                    next.failed_replacement = None;
                }
            }
            next.configuration_epoch = proposal
                .after()
                .completed
                .as_ref()
                .map(|completed| completed.configuration_epoch);
            next.primary_node_id = proposal
                .after()
                .completed
                .as_ref()
                .map(|completed| completed.primary_node_id.clone());
            if proposal.after().completed != self.projection.completed {
                next.target_primary_node_id = next.primary_node_id.clone();
            }
            if matches!(proposal.after().accepted, Some(AcceptedIntent::Loss { .. })) {
                next.target_primary_node_id = next.primary_node_id.clone();
            }
            next.switchover = proposal
                .status()
                .switchover
                .as_ref()
                .map(SwitchoverStatus::from);
            next.phase = if self.set.metadata.deletion_timestamp.is_some() {
                ControllerPhase::Stopping
            } else {
                match proposal.status().phase {
                    kuberic_fm::Phase::Reconfiguring => ControllerPhase::Reconfiguring,
                    kuberic_fm::Phase::Switching => ControllerPhase::Switching,
                    kuberic_fm::Phase::Restoring | kuberic_fm::Phase::Degraded => {
                        ControllerPhase::Restoring
                    }
                    _ => self.status.phase,
                }
            };
            if self.set.metadata.deletion_timestamp.is_some()
                || proposal.status().service_endpoint.is_none()
                || next.primary_node_id != self.status.primary_node_id
            {
                next.service_endpoint = None;
            }
            next.reason = None;
        }
        // Reusing a committed reservation changes the live assignment, not the projection.
        if proposal.replayed_idle().is_some()
            || (self.status.phase == ControllerPhase::Recovering
                && matches!(
                    proposal.pair_event(),
                    Some(kuberic_fm::PairEvent::Replace { .. })
                ))
        {
            next.phase = ControllerPhase::Restoring;
            next.service_endpoint = None;
        }
        if let Some(node) = proposal.deletion_receipt() {
            let teardown = next
                .teardown
                .as_mut()
                .context("native deletion receipt has no accepted teardown")?;
            ensure!(
                teardown
                    .cohort
                    .allocation
                    .nodes
                    .iter()
                    .any(|original| original.node_id == node),
                "native deletion receipt changed its original Node"
            );
            teardown.native_deleted.insert(node.into());
        }
        if &next == self.status {
            return Ok(None);
        }
        let mut proposed = self.set.clone();
        proposed.status = Some(next.clone());
        AuthorityView::new(&proposed)?;
        Ok(Some(next))
    }

    pub(crate) fn handoff(set: &'a KubericSet, report: &FmObservation) -> Result<Self> {
        let view = Self::new(set)?;
        report.primary_index()?;
        let completed = report
            .status
            .completed_configuration
            .as_ref()
            .context("handoff has no native completed baseline")?;
        ensure!(
            view.status.cohort().as_ref() == Some(&report.cohort)
                && view
                    .projection
                    .completed
                    .as_ref()
                    .is_some_and(|canonical| canonical == completed)
                && completed.members.len() == 3,
            "handoff authority differs from exact native completed membership"
        );
        Ok(view)
    }

    pub(crate) fn accept(&self, intent: &kuberic_fm::Switchover) -> Result<KubericSetStatus> {
        let completed = self
            .projection
            .completed
            .as_ref()
            .context("handoff has no completed configuration")?;
        ensure!(
            self.projection.accepted.is_none()
                && self.projection.repair.is_none()
                && completed.members.len() == 3
                && !intent.completed
                && self.status.configuration_epoch == Some(intent.previous_configuration_epoch)
                && self.status.primary_node_id.as_ref() == Some(&intent.source_node_id)
                && self.status.target_primary_node_id.as_ref() == Some(&intent.target_node_id),
            "handoff proposal differs from current parent authority"
        );
        let mut next = self.status.clone();
        next.native_authority
            .as_mut()
            .context("missing versioned native authority")?
            .accepted = Some(AcceptedNativeIntent::Switchover);
        next.switchover = Some(intent.into());
        next.phase = ControllerPhase::Switching;
        next.service_endpoint = None;
        next.reason = None;
        let mut proposed = self.set.clone();
        proposed.status = Some(next.clone());
        AuthorityView::new(&proposed)?;
        Ok(next)
    }

    pub(crate) fn effect(&self) -> Result<CommittedSwitchover> {
        let intent = self
            .status
            .switchover
            .as_ref()
            .context("missing accepted handoff")?;
        ensure!(
            !intent.completed
                && matches!(
                    self.projection.accepted,
                    Some(AcceptedIntent::Switchover { .. })
                )
                && self.status.service_endpoint.is_none()
                && self.status.teardown.is_none(),
            "handoff is not eligible for native execution"
        );
        Ok(CommittedSwitchover {
            cohort: self
                .status
                .cohort()
                .context("handoff has incomplete bindings")?,
            intent: intent.clone(),
        })
    }
}
