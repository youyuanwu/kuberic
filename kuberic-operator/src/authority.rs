use anyhow::{ensure, Context, Result};
use kube::ResourceExt;
use kuberic_fm::{AcceptedIntent, AuthorityProjection, CompletedConfiguration, NativeProposal};

use crate::{
    AcceptedNativeIntent, ControllerPhase, FmObservation, FrozenCohort, KubericSet,
    KubericSetStatus, NativeAuthorityV1, SwitchoverStatus,
};

const PRIMARY_INCREMENT: i64 = 0x1_0000_0001;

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
    authority: &'a NativeAuthorityV1,
    projection: AuthorityProjection,
}

impl<'a> AuthorityView<'a> {
    pub(crate) fn new(set: &'a KubericSet) -> Result<Self> {
        let status = set
            .status
            .as_ref()
            .context("missing native authority status")?;
        let allocation = status
            .allocation
            .as_ref()
            .context("native authority has no allocation")?;
        let authority = status
            .native_authority
            .as_ref()
            .context("unversioned native authority cannot be adopted or restored")?;
        if allocation.fm.discovery()?.is_none() {
            ensure!(
                status.bindings.is_none()
                    && status.configuration_epoch.is_none()
                    && status.primary_node_id.is_none()
                    && status.teardown.is_none()
                    && matches!(authority.accepted, Some(AcceptedNativeIntent::Bootstrap)),
                "unbound FM discovery cannot authorize native configuration or cleanup"
            );
        }
        ensure!(
            set.uid().as_deref() == Some(allocation.resource_uid.as_str())
                && set.name_any() == allocation.resource_name
                && set.namespace().as_deref() == Some(allocation.namespace.as_str())
                && set
                    .resource_version()
                    .is_some_and(|revision| !revision.is_empty()),
            "native authority changed its parent identity or revision"
        );
        let holder = uuid::Uuid::parse_str(&authority.owner.holder_id)?;
        ensure!(
            authority.schema_version == 1
                && !holder.is_nil()
                && authority.owner.instance >= allocation.fm.instance
                && authority.owner.instance > 0
                && authority.owner.generation >= allocation.fm.generation
                && authority.owner.generation > 0,
            "incompatible native authority version or owner fence"
        );
        if let Some(cohort) = status.cohort() {
            cohort.fm_config()?;
        }
        let mut ids = std::collections::BTreeSet::new();
        ensure!(
            authority.members.iter().all(|(node, replica)| {
                allocation
                    .nodes
                    .iter()
                    .any(|original| &original.node_id == node)
                    && replica.replica_id >= 0
                    && replica.replica_instance > 0
                    && ids.insert(replica.replica_id)
            }),
            "native authority changed original member or replica identities"
        );
        let completed = match (status.configuration_epoch, &status.primary_node_id) {
            (None, None) => {
                ensure!(
                    authority.members.is_empty(),
                    "membership exists without completed configuration"
                );
                None
            }
            (Some(epoch), Some(primary)) => {
                ensure!(
                    epoch >= 0x1_0000_0002
                        && (2..=3).contains(&authority.members.len())
                        && authority.members.contains_key(primary),
                    "invalid completed native configuration"
                );
                Some(CompletedConfiguration {
                    configuration_epoch: epoch,
                    primary_node_id: primary.clone(),
                    members: authority
                        .members
                        .iter()
                        .map(|(node, identity)| (node.clone(), identity.into()))
                        .collect(),
                })
            }
            _ => anyhow::bail!("partially written completed configuration"),
        };
        let accepted = match &authority.accepted {
            Some(AcceptedNativeIntent::Bootstrap) => {
                ensure!(
                    completed.is_none() && authority.repair.is_none() && status.teardown.is_none(),
                    "bootstrap intent contradicts completed membership or lifecycle"
                );
                ensure!(
                    status.target_primary_node_id.as_ref().is_none_or(|target| {
                        allocation
                            .nodes
                            .get(1)
                            .is_some_and(|node| &node.node_id == target)
                    }),
                    "bootstrap cannot retarget its original Primary"
                );
                Some(AcceptedIntent::Bootstrap)
            }
            Some(AcceptedNativeIntent::Switchover) => {
                let completed = completed
                    .as_ref()
                    .context("handoff has no completed baseline")?;
                let swap = status
                    .switchover
                    .as_ref()
                    .context("handoff has no frozen receipt")?;
                ensure!(
                    completed.members.len() == 3
                        && authority.repair.is_none()
                        && status.teardown.is_none()
                        && !swap.completed
                        && swap.source_node_id == completed.primary_node_id
                        && swap.previous_configuration_epoch == completed.configuration_epoch
                        && swap.source_node_id != swap.target_node_id
                        && completed.members.contains_key(&swap.target_node_id)
                        && swap
                            .previous_configuration_epoch
                            .checked_add(PRIMARY_INCREMENT)
                            == Some(swap.configuration_epoch)
                        && status.target_primary_node_id.as_ref() == Some(&swap.target_node_id),
                    "accepted handoff contradicts its exact baseline or target"
                );
                Some(AcceptedIntent::Switchover {
                    source_node_id: swap.source_node_id.clone(),
                    target_node_id: swap.target_node_id.clone(),
                    previous_configuration_epoch: swap.previous_configuration_epoch,
                    configuration_epoch: swap.configuration_epoch,
                })
            }
            Some(AcceptedNativeIntent::Loss {
                configuration_epoch,
                candidate_node_id,
            }) => {
                let completed = completed
                    .as_ref()
                    .context("loss has no completed baseline")?;
                let repair = authority
                    .repair
                    .as_ref()
                    .context("loss has no retained predecessor")?;
                ensure!(
                    completed.members.len() == 3
                        && repair.successor.is_none()
                        && !repair.predecessor_deleted
                        && completed
                            .members
                            .get(&repair.node_id)
                            .is_some_and(|identity| {
                                identity.replica_id == repair.predecessor.replica_id
                                    && identity.replica_instance
                                        == repair.predecessor.replica_instance
                            })
                        && repair.predecessor.configuration_epoch == completed.configuration_epoch,
                    "loss intent contradicts its completed predecessor"
                );
                if repair.node_id == completed.primary_node_id {
                    let delta = configuration_epoch
                        .checked_sub(completed.configuration_epoch)
                        .context("loss epoch overflow")?;
                    ensure!(
                        delta >= PRIMARY_INCREMENT
                            && delta % PRIMARY_INCREMENT == 0
                            && delta / PRIMARY_INCREMENT - 1
                                <= i64::try_from(allocation.nodes.len())?
                            && candidate_node_id.as_ref().is_some_and(|candidate| {
                                candidate != &repair.node_id
                                    && completed.members.contains_key(candidate)
                            }),
                        "loss intent has an invalid epoch or native candidate"
                    );
                } else {
                    ensure!(
                        candidate_node_id.is_none()
                            && completed.configuration_epoch.checked_add(1)
                                == Some(*configuration_epoch)
                            && (completed.configuration_epoch & !0xffff_ffff)
                                == (configuration_epoch & !0xffff_ffff),
                        "Secondary loss changed Primary lineage"
                    );
                }
                Some(AcceptedIntent::Loss {
                    configuration_epoch: *configuration_epoch,
                    candidate_node_id: candidate_node_id.clone(),
                })
            }
            Some(AcceptedNativeIntent::AdmitRepair {
                configuration_epoch,
            }) => {
                let completed = completed
                    .as_ref()
                    .context("repair admission has no completed baseline")?;
                let repair = authority
                    .repair
                    .as_ref()
                    .context("repair admission has no lineage")?;
                ensure!(
                    completed.members.len() == 2
                        && repair.predecessor_deleted
                        && repair.successor.is_some()
                        && completed.configuration_epoch.checked_add(1)
                            == Some(*configuration_epoch)
                        && (completed.configuration_epoch & !0xffff_ffff)
                            == (configuration_epoch & !0xffff_ffff),
                    "repair admission lacks deletion, allocation or its same-Primary epoch"
                );
                Some(AcceptedIntent::AdmitRepair {
                    configuration_epoch: *configuration_epoch,
                })
            }
            None => {
                ensure!(
                    completed.is_some(),
                    "missing bootstrap intent cannot authorize native work"
                );
                None
            }
        };
        let repair = authority
            .repair
            .as_ref()
            .map(|repair| -> Result<_> {
                let completed = completed
                    .as_ref()
                    .context("repair has no completed configuration")?;
                ensure!(
                    allocation
                        .nodes
                        .iter()
                        .any(|node| node.node_id == repair.node_id)
                        && repair.predecessor.replica_id >= 0
                        && repair.predecessor.replica_instance > 0
                        && repair.predecessor.configuration_epoch > 0
                        && status.teardown.is_none(),
                    "repair changed its original predecessor scope"
                );
                if !matches!(accepted, Some(AcceptedIntent::Loss { .. })) {
                    ensure!(
                        completed.members.len() == 2
                            && !completed.members.contains_key(&repair.node_id)
                            && repair.predecessor.configuration_epoch
                                < completed.configuration_epoch,
                        "repair predecessor is still admitted or has contradictory history"
                    );
                    let expected =
                        kuberic_fm::next_replica_identity(
                            allocation
                                .nodes
                                .iter()
                                .map(|node| (node.replica_id, 1))
                                .chain(completed.members.values().map(|identity| {
                                    (identity.replica_id, identity.replica_instance)
                                }))
                                .chain(std::iter::once((
                                    repair.predecessor.replica_id,
                                    repair.predecessor.replica_instance,
                                ))),
                        )?;
                    ensure!(
                        repair.successor.as_ref().is_some_and(|successor| {
                            successor.replica_id == expected.replica_id
                                && successor.replica_instance == expected.replica_instance
                        }),
                        "repair discarded or reallocated its fresh successor"
                    );
                }
                Ok(kuberic_fm::RepairIntent {
                    node_id: repair.node_id.clone(),
                    predecessor: kuberic_fm::PredecessorReplica {
                        identity: kuberic_fm::ReplicaIdentity {
                            replica_id: repair.predecessor.replica_id,
                            replica_instance: repair.predecessor.replica_instance,
                        },
                        configuration_epoch: repair.predecessor.configuration_epoch,
                    },
                    successor: repair.successor.as_ref().map(Into::into),
                    predecessor_deleted: repair.predecessor_deleted,
                })
            })
            .transpose()?;
        if let Some(completed) = &completed {
            ensure!(
                completed.members.len() == 3 || repair.is_some(),
                "reduced completed membership lost its repair authority"
            );
            if let Some(target) = &status.target_primary_node_id {
                ensure!(
                    completed.members.contains_key(target)
                        && (target == &completed.primary_node_id
                            || matches!(accepted, Some(AcceptedIntent::Switchover { .. }))
                            || (accepted.is_none()
                                && repair.is_none()
                                && completed.members.len() == 3)),
                    "requested target cannot queue or retarget accepted native work"
                );
            }
        }
        if let Some(swap) = &status.switchover {
            let completed = completed
                .as_ref()
                .context("handoff receipt exists before native admission")?;
            if swap.completed {
                ensure!(
                    swap.previous_configuration_epoch
                        .checked_add(PRIMARY_INCREMENT)
                        == Some(swap.configuration_epoch)
                        && completed.configuration_epoch >= swap.configuration_epoch
                        && (completed.configuration_epoch != swap.configuration_epoch
                            || completed.primary_node_id == swap.target_node_id),
                    "completed handoff receipt contradicts canonical membership"
                );
            } else {
                ensure!(
                    matches!(accepted, Some(AcceptedIntent::Switchover { .. })),
                    "incomplete handoff receipt lost accepted intent"
                );
            }
        }
        if let Some(teardown) = &status.teardown {
            ensure!(
                status.cohort().as_ref() == Some(&teardown.cohort)
                    && completed
                        .as_ref()
                        .is_some_and(|completed| completed.members.len() == 3)
                    && accepted.is_none()
                    && repair.is_none(),
                "teardown changed frozen membership or overlapped native intent"
            );
        }
        Ok(Self {
            set,
            status,
            authority,
            projection: AuthorityProjection {
                completed,
                accepted,
                repair,
            },
        })
    }

    pub(crate) fn projection(&self) -> &AuthorityProjection {
        &self.projection
    }

    pub(crate) fn native_status(
        &self,
        proposal: &NativeProposal,
    ) -> Result<Option<KubericSetStatus>> {
        let cohort = self
            .status
            .cohort()
            .context("native work requires complete original bindings")?;
        ensure!(
            proposal.matches_config(&cohort.fm_config()?)
                && self.authority.owner.instance == cohort.allocation.fm.instance
                && self.authority.owner.generation == cohort.allocation.fm.generation,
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
        if proposal.before() == &self.projection && proposal.after() != &self.projection {
            next.native_authority
                .as_mut()
                .context("missing versioned native authority")?
                .update(proposal.after());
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
                    kuberic_fm::Phase::Restoring => ControllerPhase::Restoring,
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
