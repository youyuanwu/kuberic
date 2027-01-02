use anyhow::{Context, Result};
use tokio::sync::oneshot;

use crate::{
    operations::Delivery, AuthorityProjection, Config, ObservationProposal, OperationProposal,
    Status,
};

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum NativeDecision {
    ReplayedAdmission,
    ReplayedRemoval(Box<crate::RemovedPair>),
    ReplayedIdle(Box<crate::PairTermination>),
    Pair(crate::PairEvent, Option<Box<crate::RemovedPair>>),
    Operation(Box<OperationProposal>),
    Observation(ObservationProposal),
    Retry(Delivery),
}

/// Frozen native work awaiting an external authority writer's acceptance.
#[derive(Clone, Debug)]
pub struct NativeProposal {
    serial: u64,
    config: Config,
    before: AuthorityProjection,
    after: AuthorityProjection,
    status: Status,
    deletion_receipt: Option<String>,
    pub(crate) decision: NativeDecision,
}

impl PartialEq for NativeProposal {
    fn eq(&self, other: &Self) -> bool {
        self.serial == other.serial
            && self.matches_config(&other.config)
            && self.before == other.before
            && self.after == other.after
            && self.status == other.status
            && self.deletion_receipt == other.deletion_receipt
            && self.decision == other.decision
    }
}

impl Eq for NativeProposal {}

impl NativeProposal {
    pub fn replayed_idle(&self) -> Option<&crate::PairTermination> {
        match &self.decision {
            NativeDecision::ReplayedIdle(exit) => Some(exit),
            _ => None,
        }
    }

    pub fn is_replayed_admission(&self) -> bool {
        matches!(self.decision, NativeDecision::ReplayedAdmission)
    }

    pub fn replayed_removal(&self) -> Option<&crate::RemovedPair> {
        match &self.decision {
            NativeDecision::ReplayedRemoval(removed) => Some(removed),
            _ => None,
        }
    }

    pub fn loss_replay(&self) -> Option<&crate::RemovedPair> {
        match &self.decision {
            NativeDecision::Pair(_, removed) => removed.as_deref(),
            _ => None,
        }
    }

    pub fn pair_event(&self) -> Option<&crate::PairEvent> {
        match &self.decision {
            NativeDecision::Pair(event, _) => Some(event),
            _ => None,
        }
    }

    pub(crate) fn new(
        serial: u64,
        config: &Config,
        before: AuthorityProjection,
        after: AuthorityProjection,
        status: Status,
        deletion_receipt: Option<String>,
        decision: NativeDecision,
    ) -> Self {
        Self {
            serial,
            config: config.clone(),
            before,
            after,
            status,
            deletion_receipt,
            decision,
        }
    }

    pub fn before(&self) -> &AuthorityProjection {
        &self.before
    }

    pub fn after(&self) -> &AuthorityProjection {
        &self.after
    }

    pub fn status(&self) -> &Status {
        &self.status
    }

    pub fn deletion_receipt(&self) -> Option<&str> {
        self.deletion_receipt.as_deref()
    }

    pub fn is_observation(&self) -> bool {
        matches!(self.decision, NativeDecision::Observation(_))
    }

    pub fn matches_config(&self, config: &Config) -> bool {
        self.config.schema_version == config.schema_version
            && self.config.retry_failed_idle == config.retry_failed_idle
            && self.config.deployment == config.deployment
            && self.config.partition == config.partition
            && self.config.primary_node_id == config.primary_node_id
            && self.config.fm.identity.id == config.fm.identity.id
            && self.config.fm.identity.instance == config.fm.identity.instance
            && self.config.fm.generation == config.fm.generation
            && self.config.fm.address == config.fm.address
            && self.config.service == config.service
            && self.config.retry_interval_ms == config.retry_interval_ms
            && self.config.operation_timeout_ms == config.operation_timeout_ms
            && self.config.shutdown_timeout_ms == config.shutdown_timeout_ms
            && self.config.nodes.len() == config.nodes.len()
            && self
                .config
                .nodes
                .iter()
                .zip(&config.nodes)
                .all(|(original, node)| {
                    original.identity.id == node.identity.id
                        && original.identity.instance == node.identity.instance
                        && original.address == node.address
                        && original.replica_id == node.replica_id
                        && original.replica_instance == node.replica_instance
                })
    }
}

/// One retained original-channel obligation; dropping it refuses native execution.
#[must_use]
pub struct NativeWork {
    pub proposal: NativeProposal,
    pub(crate) accepted: oneshot::Sender<bool>,
    pub(crate) completed: oneshot::Receiver<Result<()>>,
}

impl NativeWork {
    pub async fn accept(self) -> Result<()> {
        self.resolve(true).await
    }

    pub async fn suspend_idle(self) -> Result<()> {
        self.resolve(false).await
    }

    async fn resolve(self, accept: bool) -> Result<()> {
        self.accepted
            .send(accept)
            .map_err(|_| anyhow::anyhow!("original native work owner closed"))?;
        self.completed
            .await
            .context("native execution result owner closed")?
    }
}

pub(crate) struct NativeOutcome {
    pub outbound: Vec<Delivery>,
    pub response: Option<Delivery>,
}
