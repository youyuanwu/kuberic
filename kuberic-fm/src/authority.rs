use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use serde::Serialize;

pub fn next_replica_identity(
    identities: impl IntoIterator<Item = (i64, i64)>,
) -> Result<ReplicaIdentity> {
    let maximum = identities
        .into_iter()
        .try_fold(None, |maximum: Option<i64>, (id, instance)| -> Result<_> {
            ensure!(id >= 0 && instance > 0, "invalid retained replica identity");
            let value = id.max(instance);
            Ok(Some(maximum.map_or(value, |maximum| maximum.max(value))))
        })?
        .context("missing replica identities")?;
    let next = maximum.checked_add(1).context("repair identity overflow")?;
    Ok(ReplicaIdentity {
        replica_id: next,
        replica_instance: next,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReplicaIdentity {
    pub replica_id: i64,
    pub replica_instance: i64,
}

/// Membership from an accepted final native configuration, not current liveness.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CompletedConfiguration {
    pub configuration_epoch: i64,
    pub primary_node_id: String,
    pub members: BTreeMap<String, ReplicaIdentity>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AcceptedIntent {
    Bootstrap,
    Switchover {
        source_node_id: String,
        target_node_id: String,
        previous_configuration_epoch: i64,
        configuration_epoch: i64,
    },
    Loss {
        configuration_epoch: i64,
        candidate_node_id: Option<String>,
    },
    AdmitRepair {
        configuration_epoch: i64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PredecessorReplica {
    pub identity: ReplicaIdentity,
    pub configuration_epoch: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RepairIntent {
    /// None before retirement, false while pending, true only after native success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_removed: Option<bool>,
    /// Present only if the FM accepted the Ready Idle before retirement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_ready_endpoint: Option<String>,
    pub node_id: String,
    pub predecessor: PredecessorReplica,
    pub successor: Option<ReplicaIdentity>,
    pub predecessor_deleted: bool,
}

/// Exact semantic records held by the original session, not a recovery store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuthorityProjection {
    pub completed: Option<CompletedConfiguration>,
    pub accepted: Option<AcceptedIntent>,
    pub repair: Option<RepairIntent>,
}
