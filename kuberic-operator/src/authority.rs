use anyhow::{ensure, Context, Result};
use kube::ResourceExt;

use crate::{ControllerPhase, FrozenCohort, KubericSet, KubericSetStatus, SwitchoverStatus};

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

/// Validates the existing handoff authority fields; it does not admit native recovery.
pub(crate) struct AuthorityView<'a> {
    status: &'a KubericSetStatus,
    cohort: &'a FrozenCohort,
}

impl<'a> AuthorityView<'a> {
    pub(crate) fn new(set: &'a KubericSet, cohort: &'a FrozenCohort) -> Result<Self> {
        let status = set.status.as_ref().context("missing handoff authority")?;
        ensure!(
            set.uid().as_deref() == Some(cohort.allocation.resource_uid.as_str())
                && set.name_any() == cohort.allocation.resource_name
                && set.namespace().as_deref() == Some(cohort.allocation.namespace.as_str())
                && set
                    .resource_version()
                    .is_some_and(|revision| !revision.is_empty())
                && status.cohort().as_ref() == Some(cohort),
            "handoff authority changed its parent revision or frozen cohort"
        );
        let epoch = status
            .configuration_epoch
            .context("missing completed handoff epoch")?;
        let primary = status
            .primary_node_id
            .as_ref()
            .context("missing completed handoff Primary")?;
        ensure!(
            epoch > 0
                && cohort
                    .allocation
                    .nodes
                    .iter()
                    .any(|node| &node.node_id == primary),
            "invalid completed handoff configuration"
        );
        if let Some(intent) = &status.switchover {
            Self::validate_intent(cohort, intent)?;
            if intent.completed {
                ensure!(
                    epoch >= intent.configuration_epoch
                        && (epoch != intent.configuration_epoch
                            || primary == &intent.target_node_id),
                    "completed handoff receipt contradicts completed configuration"
                );
            } else {
                ensure!(
                    epoch == intent.previous_configuration_epoch
                        && primary == &intent.source_node_id
                        && status.target_primary_node_id.as_ref() == Some(&intent.target_node_id),
                    "accepted handoff contradicts its completed baseline or requested target"
                );
            }
        }
        Ok(Self { status, cohort })
    }

    fn validate_intent(cohort: &FrozenCohort, intent: &SwitchoverStatus) -> Result<()> {
        ensure!(
            intent.source_node_id != intent.target_node_id
                && [&intent.source_node_id, &intent.target_node_id]
                    .iter()
                    .all(|id| {
                        cohort
                            .allocation
                            .nodes
                            .iter()
                            .any(|node| &node.node_id == *id)
                    })
                && intent.previous_configuration_epoch > 0
                && intent
                    .previous_configuration_epoch
                    .checked_add(0x1_0000_0001)
                    == Some(intent.configuration_epoch),
            "invalid handoff source, target or successor epoch"
        );
        Ok(())
    }

    pub(crate) fn accept(&self, intent: &kuberic_fm::Switchover) -> Result<KubericSetStatus> {
        let intent = SwitchoverStatus::from(intent);
        Self::validate_intent(self.cohort, &intent)?;
        ensure!(
            !intent.completed
                && self
                    .status
                    .switchover
                    .as_ref()
                    .is_none_or(|previous| previous.completed)
                && self.status.configuration_epoch == Some(intent.previous_configuration_epoch)
                && self.status.primary_node_id.as_ref() == Some(&intent.source_node_id)
                && self.status.target_primary_node_id.as_ref() == Some(&intent.target_node_id),
            "handoff proposal differs from current parent authority"
        );
        let mut next = self.status.clone();
        next.switchover = Some(intent);
        next.phase = ControllerPhase::Switching;
        next.service_endpoint = None;
        next.reason = None;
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
                    self.status.phase,
                    ControllerPhase::Switching | ControllerPhase::Stopping
                )
                && self.status.service_endpoint.is_none()
                && self.status.teardown.is_none(),
            "handoff is not eligible for native execution"
        );
        Ok(CommittedSwitchover {
            cohort: self.cohort.clone(),
            intent: intent.clone(),
        })
    }
}
