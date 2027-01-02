use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddrV4,
};

use anyhow::{ensure, Context, Result};
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServiceTemplate {
    pub application: String,
    pub application_type: String,
    pub application_number: u32,
    pub package: String,
    pub service_type: String,
    pub name: String,
    pub package_version_instance: u64,
}

impl ServiceTemplate {
    pub fn fm(&self) -> kuberic_fm::ServiceConfig {
        kuberic_fm::ServiceConfig {
            application: self.application.clone(),
            application_type: self.application_type.clone(),
            application_number: self.application_number,
            package: self.package.clone(),
            service_type: self.service_type.clone(),
            name: self.name.clone(),
            package_version_instance: self.package_version_instance,
        }
    }
}

#[derive(CustomResource, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "operator.kuberic.io",
    version = "v1alpha2",
    kind = "KubericSet",
    plural = "kubericsets",
    namespaced,
    status = "KubericSetStatus",
    derive = "PartialEq"
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KubericSetSpec {
    #[schemars(range(min = 3, max = 3))]
    pub replicas: u32,
    pub image: String,
    pub package_path: String,
    pub client_port: u16,
    pub service: ServiceTemplate,
    #[serde(default)]
    pub parameters: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FmAuthority {
    pub id: String,
    pub instance: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_uid: Option<String>,
    pub generation: i64,
}

impl FmAuthority {
    pub fn discovery(&self) -> Result<Option<SocketAddrV4>> {
        match (&self.address, &self.service_uid) {
            (None, None) => Ok(None),
            (Some(address), Some(uid)) => {
                let address: SocketAddrV4 = address.parse()?;
                ensure!(
                    crate::component(uid)
                        && address.port() != 0
                        && !address.ip().is_unspecified()
                        && !address.ip().is_multicast()
                        && !address.ip().is_broadcast(),
                    "invalid bound FM discovery identity or address"
                );
                Ok(Some(address))
            }
            _ => anyhow::bail!("partially bound FM discovery authority"),
        }
    }

    pub fn same_seed(&self, other: &Self) -> bool {
        self.id == other.id
            && self.instance == other.instance
            && self.generation == other.generation
    }

    pub fn native(&self) -> Result<kuberic_fm::Fm> {
        Ok(kuberic_fm::Fm {
            identity: kuberic_fm::Identity {
                id: self.id.clone(),
                instance: self.instance,
            },
            address: self
                .discovery()?
                .context("FM discovery has not been bound")?,
            generation: self.generation,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeAllocation {
    pub node_id: String,
    pub replica_id: i64,
    pub pod_name: String,
    pub config_map_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Allocation {
    pub resource_uid: String,
    pub resource_name: String,
    pub namespace: String,
    pub generation: i64,
    pub deployment: String,
    pub partition: String,
    pub fm: FmAuthority,
    pub spec: KubericSetSpec,
    pub nodes: Vec<NodeAllocation>,
}

impl Allocation {
    /// Only the original unbound reservation may acquire its committed discovery binding.
    pub fn matches_reservation(&self, reserved: &Self) -> bool {
        if reserved.fm.address.is_none() && reserved.fm.service_uid.is_none() {
            let mut bound = reserved.clone();
            bound.fm.address.clone_from(&self.fm.address);
            bound.fm.service_uid.clone_from(&self.fm.service_uid);
            bound == *self
        } else {
            reserved == self
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Binding {
    pub pod_uid: String,
    pub config_map_uid: String,
    pub ip: String,
    pub control_port: u16,
    pub pair: PairIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PairIdentity {
    pub node_instance: u64,
    pub replica: NativeReplicaIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PairRetirement {
    /// The successor is bound, but neither its Node nor its peers may start the new link yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub launch_pending: bool,
    /// Launch was released, but the FM has not authorized the final empty ReplicaUp reply.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub node_up_pending: bool,
    /// The terminated voter and completed removal were rechecked before cleanup.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cleanup_started: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_id: Option<String>,
    pub node_id: String,
    pub predecessor: Binding,
    pub removal_epoch: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removal_replay: Option<RemovalReplay>,
    pub vacated: bool,
}

/// Physical exit of a bound, unadmitted Idle, not a native removal receipt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FailedReplacement {
    /// Exact exit and native removal rechecked before deleting the failed pair.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cleanup_started: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vacated: bool,
    pub binding: Binding,
    pub removal_epoch: i64,
    pub container_id: String,
    pub host_pid: u32,
    pub application_pid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemovalReplay {
    pub replication_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_endpoint: Option<String>,
    pub host_pid: u32,
    pub application_pid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FrozenCohort {
    pub allocation: Allocation,
    pub bindings: Vec<Binding>,
}

impl FrozenCohort {
    pub fn recovery_scope(
        &self,
        owner: &NativeOwner,
        recovery: &kuberic_fm::Recovery,
    ) -> Result<kuberic_fm::RecoveryScope> {
        ensure!(
            crate::successor_of(owner, &self.allocation.fm),
            "invalid recovery owner"
        );
        let mut config = self.fm_config()?;
        config.fm.identity.instance = owner.instance;
        config.fm.generation = owner.generation;
        let pods = self
            .bindings
            .iter()
            .map(|b| b.pod_uid.as_str())
            .collect::<Vec<_>>();
        kuberic_fm::RecoveryScope::new(
            &config,
            recovery,
            &self.allocation.resource_uid,
            &owner.holder_id,
            &pods,
        )
    }

    pub fn node_parameters(&self, index: usize) -> Result<Vec<(String, String)>> {
        let binding = self
            .bindings
            .get(index)
            .context("foreign Node parameter index")?;
        let mut parameters = self.allocation.spec.parameters.clone();
        parameters.insert("TargetReplicaSetSize".into(), "3".into());
        parameters.insert("MinReplicaSetSize".into(), "2".into());
        Ok(parameters
            .into_iter()
            .map(|(name, value)| (name, value.replace("{node_ip}", &binding.ip)))
            .collect())
    }

    pub fn fm_config(&self) -> Result<kuberic_fm::Config> {
        ensure!(
            self.bindings.len() == 3 && self.allocation.nodes.len() == 3,
            "incomplete frozen cohort"
        );
        let allocation = &self.allocation;
        let config = kuberic_fm::Config {
            retry_failed_idle: true,
            schema_version: kuberic_fm::Lifetime::DisposablePair as u32,
            deployment: allocation.deployment.clone(),
            fm: allocation.fm.native()?,
            nodes: allocation
                .nodes
                .iter()
                .zip(&self.bindings)
                .map(|(node, binding)| {
                    let pair = &binding.pair;
                    Ok(kuberic_fm::Placement {
                        identity: kuberic_fm::Identity {
                            id: node.node_id.clone(),
                            instance: pair.node_instance,
                        },
                        address: SocketAddrV4::new(binding.ip.parse()?, binding.control_port),
                        replica_id: pair.replica.replica_id,
                        replica_instance: pair.replica.replica_instance,
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            partition: allocation.partition.clone(),
            primary_node_id: allocation.nodes[1].node_id.clone(),
            service: allocation.spec.service.fm(),
            retry_interval_ms: 15_000,
            operation_timeout_ms: 120_000,
            shutdown_timeout_ms: 30_000,
        };
        config.validate()?;
        Ok(config)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ControllerPhase {
    #[default]
    Provisioning,
    Configuring,
    Starting,
    Recovering,
    Reconfiguring,
    Switching,
    Restoring,
    Serving,
    Stopping,
    Stopped,
    Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TeardownStage {
    NativeDeletion,
    Pods,
    Resources,
    Complete,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Teardown {
    pub cohort: FrozenCohort,
    pub service_uid: String,
    pub started_unix_ms: u64,
    pub deadline_unix_ms: u64,
    pub stage: TeardownStage,
    #[serde(default)]
    pub native_deleted: BTreeSet<String>,
    #[serde(default)]
    pub cleanup_confirmed: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BootstrapWait {
    pub started_unix_ms: u64,
    pub deadline_unix_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SwitchoverStatus {
    pub source_node_id: String,
    pub target_node_id: String,
    pub previous_configuration_epoch: i64,
    pub configuration_epoch: i64,
    pub completed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeOwner {
    pub holder_id: String,
    pub instance: u64,
    pub generation: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeReplicaIdentity {
    pub replica_id: i64,
    pub replica_instance: i64,
}

impl From<&kuberic_fm::ReplicaIdentity> for NativeReplicaIdentity {
    fn from(identity: &kuberic_fm::ReplicaIdentity) -> Self {
        Self {
            replica_id: identity.replica_id,
            replica_instance: identity.replica_instance,
        }
    }
}

impl From<&NativeReplicaIdentity> for kuberic_fm::ReplicaIdentity {
    fn from(identity: &NativeReplicaIdentity) -> Self {
        Self {
            replica_id: identity.replica_id,
            replica_instance: identity.replica_instance,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AcceptedNativeIntent {
    Bootstrap,
    Switchover,
    Loss {
        configuration_epoch: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        candidate_node_id: Option<String>,
    },
    AdmitRepair {
        configuration_epoch: i64,
    },
}

impl JsonSchema for AcceptedNativeIntent {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "AcceptedNativeIntent".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        // Kubernetes structural schemas cannot merge different discriminator constants.
        schemars::json_schema!({
            "type": "object",
            "additionalProperties": false,
            "required": ["kind"],
            "properties": {
                "kind": {"type": "string", "enum": ["bootstrap", "switchover", "loss", "admitRepair"]},
                "configurationEpoch": {"type": "integer", "format": "int64", "minimum": 1},
                "candidateNodeId": {"type": "string"}
            },
            "x-kubernetes-validations": [
                {
                    "rule": "(self.kind == 'loss' || self.kind == 'admitRepair') == has(self.configurationEpoch)",
                    "message": "configurationEpoch is required only for loss and repair admission"
                },
                {
                    "rule": "!has(self.candidateNodeId) || self.kind == 'loss'",
                    "message": "candidateNodeId is valid only for loss"
                }
            ]
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativePredecessor {
    pub replica_id: i64,
    pub replica_instance: i64,
    pub configuration_epoch: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeRepairIntent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_removed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_ready_endpoint: Option<String>,
    pub node_id: String,
    pub predecessor: NativePredecessor,
    pub successor: Option<NativeReplicaIdentity>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeAuthority {
    pub schema_version: u32,
    pub owner: NativeOwner,
    pub members: BTreeMap<String, NativeReplicaIdentity>,
    pub accepted: Option<AcceptedNativeIntent>,
    pub repair: Option<NativeRepairIntent>,
}

impl NativeAuthority {
    pub const VERSION: u32 = 3;

    pub fn initial(holder_id: String, allocation: &Allocation) -> Self {
        Self {
            schema_version: Self::VERSION,
            owner: NativeOwner {
                holder_id,
                instance: allocation.fm.instance,
                generation: allocation.fm.generation,
            },
            members: BTreeMap::new(),
            accepted: Some(AcceptedNativeIntent::Bootstrap),
            repair: None,
        }
    }

    pub fn update(&mut self, projection: &kuberic_fm::AuthorityProjection) {
        self.members = projection
            .completed
            .as_ref()
            .map(|completed| {
                completed
                    .members
                    .iter()
                    .map(|(node, identity)| (node.clone(), identity.into()))
                    .collect()
            })
            .unwrap_or_default();
        self.accepted = projection.accepted.as_ref().map(|intent| match intent {
            kuberic_fm::AcceptedIntent::Bootstrap => AcceptedNativeIntent::Bootstrap,
            kuberic_fm::AcceptedIntent::Switchover { .. } => AcceptedNativeIntent::Switchover,
            kuberic_fm::AcceptedIntent::Loss {
                configuration_epoch,
                candidate_node_id,
            } => AcceptedNativeIntent::Loss {
                configuration_epoch: *configuration_epoch,
                candidate_node_id: candidate_node_id.clone(),
            },
            kuberic_fm::AcceptedIntent::AdmitRepair {
                configuration_epoch,
            } => AcceptedNativeIntent::AdmitRepair {
                configuration_epoch: *configuration_epoch,
            },
        });
        self.repair = projection.repair.as_ref().map(|repair| NativeRepairIntent {
            idle_removed: repair.idle_removed,
            idle_ready_endpoint: repair.idle_ready_endpoint.clone(),
            node_id: repair.node_id.clone(),
            predecessor: NativePredecessor {
                replica_id: repair.predecessor.identity.replica_id,
                replica_instance: repair.predecessor.identity.replica_instance,
                configuration_epoch: repair.predecessor.configuration_epoch,
            },
            successor: repair.successor.as_ref().map(Into::into),
        });
    }
}

impl From<&kuberic_fm::Switchover> for SwitchoverStatus {
    fn from(intent: &kuberic_fm::Switchover) -> Self {
        Self {
            source_node_id: intent.source_node_id.clone(),
            target_node_id: intent.target_node_id.clone(),
            previous_configuration_epoch: intent.previous_configuration_epoch,
            configuration_epoch: intent.configuration_epoch,
            completed: intent.completed,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KubericSetStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_retirement: Option<Box<PairRetirement>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_replacement: Option<Box<FailedReplacement>>,
    pub phase: ControllerPhase,
    pub allocation: Option<Allocation>,
    pub bindings: Option<Vec<Binding>>,
    pub service_endpoint: Option<String>,
    #[serde(default)]
    pub primary_node_id: Option<String>,
    #[serde(default)]
    pub configuration_epoch: Option<i64>,
    #[serde(default)]
    pub target_primary_node_id: Option<String>,
    #[serde(default)]
    pub switchover: Option<SwitchoverStatus>,
    pub reason: Option<String>,
    #[serde(default)]
    pub bootstrap_wait: Option<BootstrapWait>,
    #[serde(default)]
    pub teardown: Option<Teardown>,
    #[serde(default)]
    pub native_authority: Option<NativeAuthority>,
}

impl KubericSetStatus {
    pub fn pending_node_up(&self) -> Option<&PairRetirement> {
        self.pair_retirement
            .as_deref()
            .filter(|r| r.node_up_pending)
    }

    pub fn pending_launch(&self) -> Option<&PairRetirement> {
        self.pair_retirement.as_deref().filter(|r| r.launch_pending)
    }

    pub fn cleanup_binding(&self) -> Option<&Binding> {
        if let Some(failed) = &self.failed_replacement {
            return failed.cleanup_started.then_some(&failed.binding);
        }
        let retired = self.pair_retirement.as_ref()?;
        retired.cleanup_started.then_some(&retired.predecessor)
    }

    pub fn vacated_binding(&self) -> Option<&Binding> {
        if let Some(failed) = &self.failed_replacement {
            return failed.vacated.then_some(&failed.binding);
        }
        let retired = self.pair_retirement.as_ref()?;
        retired.vacated.then_some(&retired.predecessor)
    }

    pub fn cohort(&self) -> Option<FrozenCohort> {
        Some(FrozenCohort {
            allocation: self.allocation.clone()?,
            bindings: self.bindings.clone()?,
        })
    }
}
