use crate::{err, Result};
use fube_ra::protocol::{GenerationHeader, GenerationNumber, PartitionId};
use fubst::serde::Guid;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::Read,
    net::SocketAddrV4,
    path::{Component, Path, PathBuf},
    time::Duration,
};

use kuberic_api::FrozenCohort;
pub use kuberic_fm::{Fm, Identity, Lifetime, Placement};

pub const RUN_ROOT: &str = "/run/fube";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityBinding {
    pub cohort: FrozenCohort,
    pub pod_uid: String,
}

impl AuthorityBinding {
    fn validate(&self, config: &Config) -> Result<()> {
        let native = self.cohort.fm_config().map_err(err)?;
        let index = self
            .cohort
            .bindings
            .iter()
            .position(|binding| binding.pod_uid == self.pod_uid)
            .ok_or("Node authority Pod is not in the original cohort")?;
        let allocation = &self.cohort.allocation;
        if config.deployment != allocation.deployment
            || config.name != allocation.nodes[index].pod_name
            || config.node != native.nodes[index]
            || config.fm != native.fm
            || config.peers
                != native
                    .nodes
                    .iter()
                    .enumerate()
                    .filter(|(peer, _)| *peer != index)
                    .map(|(_, node)| node.clone())
                    .collect::<Vec<_>>()
            || config.partition != allocation.partition
            || config.package != Path::new(&allocation.spec.package_path)
            || config.application != allocation.spec.service.application
            || config.package_version_instance != allocation.spec.service.package_version_instance
            || config.parameters != self.cohort.node_parameters(index).map_err(err)?
            || config
                .run_directory
                .file_name()
                .and_then(|name| name.to_str())
                != Some(&self.pod_uid)
        {
            return Err("Node authority configuration changed original Pod, native identity or application bindings".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement: Option<Box<kuberic_fm::PairReplacement>>,
    pub deployment: String,
    pub name: String,
    pub node: Placement,
    pub fm: Fm,
    pub peers: Vec<Placement>,
    pub partition: String,
    pub target: i32,
    pub minimum: i32,
    pub package: PathBuf,
    pub application: String,
    pub package_version_instance: u64,
    #[serde(default)]
    pub parameters: Vec<(String, String)>,
    pub run_directory: PathBuf,
    #[serde(default = "startup_ms")]
    pub startup_timeout_ms: u64,
    #[serde(default = "shutdown_ms")]
    pub shutdown_timeout_ms: u64,
    #[serde(default = "progress_query_wait_ms")]
    pub remote_replica_progress_query_wait_ms: u32,
    /// Absent only for the standalone native driver, which has no KubericSet.
    pub authority: Option<Box<AuthorityBinding>>,
}

fn progress_query_wait_ms() -> u32 {
    fube_ra::entity::Settings::default().remote_replica_progress_query_wait_ms
}

fn startup_ms() -> u64 {
    30_000
}
fn shutdown_ms() -> u64 {
    20_000
}

fn address(value: SocketAddrV4) -> Result<()> {
    if value.port() == 0
        || value.ip().is_unspecified()
        || value.ip().is_multicast()
        || value.ip().is_broadcast()
    {
        return Err("configured TCP address must be concrete unicast with a nonzero port".into());
    }
    Ok(())
}

fn absolute(path: &Path) -> bool {
    path.to_str().is_some()
        && path.is_absolute()
        && path.parent().is_some()
        && !path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
}

impl Config {
    pub fn for_cohort(cohort: &FrozenCohort, index: usize) -> anyhow::Result<Self> {
        use anyhow::Context;
        let fm = cohort.fm_config()?;
        let allocation = &cohort.allocation;
        let node = fm.nodes.get(index).context("foreign Node index")?;
        let binding = cohort
            .bindings
            .get(index)
            .context("missing original Pod binding")?;
        let config = Self {
            schema_version: fm.schema_version,
            replacement: None,
            deployment: allocation.deployment.clone(),
            name: allocation.nodes[index].pod_name.clone(),
            node: node.clone(),
            fm: fm.fm,
            peers: fm
                .nodes
                .iter()
                .enumerate()
                .filter(|(peer, _)| *peer != index)
                .map(|(_, peer)| peer.clone())
                .collect(),
            partition: allocation.partition.clone(),
            target: 3,
            minimum: 2,
            package: PathBuf::from(&allocation.spec.package_path),
            application: allocation.spec.service.application.clone(),
            package_version_instance: allocation.spec.service.package_version_instance,
            parameters: cohort.node_parameters(index)?,
            run_directory: PathBuf::from(RUN_ROOT)
                .join(&allocation.deployment)
                .join(&binding.pod_uid),
            startup_timeout_ms: 30_000,
            shutdown_timeout_ms: 20_000,
            remote_replica_progress_query_wait_ms: 30_000,
            authority: (!allocation.spec.disposable_pairs).then(|| {
                Box::new(AuthorityBinding {
                    cohort: cohort.clone(),
                    pod_uid: binding.pod_uid.clone(),
                })
            }),
        };
        config.validate().map_err(anyhow::Error::msg)?;
        Ok(config)
    }

    pub fn control_profile(&self) -> fube_node::control::ingress::Profile {
        fube_node::control::ingress::Profile::Stateful {
            target: self.target,
            minimum: self.minimum,
        }
    }

    pub fn hosting_profile(&self) -> fube_hosting::local::Profile {
        fube_hosting::local::Profile::VolatileStatefulExternalFm {
            target: self.target,
            minimum: self.minimum,
        }
    }

    pub fn ingress(&self) -> Result<fube_node::control::ingress::Ingress> {
        use fube_node::control::ingress::{Ingress, Placement as ControlPlacement};
        let placement = |value: &Placement| -> Result<ControlPlacement> {
            Ok(ControlPlacement {
                node: value.identity.native()?,
                replica: value.replica_id,
                incarnation: value.replica_instance,
            })
        };
        Ingress::new(
            self.control_profile(),
            true,
            self.partition_id()?,
            self.fm.identity.native()?,
            placement(&self.node)?,
            self.peers
                .iter()
                .map(placement)
                .collect::<Result<Vec<_>>>()?,
        )
    }

    pub fn read(path: &Path) -> Result<Self> {
        if !fs::symlink_metadata(path).map_err(err)?.is_file() {
            return Err("configuration must be a regular file".into());
        }
        let mut bytes = vec![];
        fs::File::open(path)
            .map_err(err)?
            .take((fube_node::control::MAX_BODY_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(err)?;
        if bytes.len() > fube_node::control::MAX_BODY_BYTES {
            return Err("configuration exceeds 64 KiB".into());
        }
        let config: Self = serde_json::from_slice(&bytes).map_err(err)?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        let deployment = uuid::Uuid::parse_str(&self.deployment).map_err(err)?;
        let partition = uuid::Uuid::parse_str(&self.partition).map_err(err)?;
        let lifetime = Lifetime::from_schema(self.schema_version)?;
        if lifetime == Lifetime::DisposablePair && self.authority.is_some() {
            return Err("disposable pairs require a standalone Node without a Pod binding".into());
        }
        if let Some(pair) = &self.replacement {
            pair.validate(&self.deployment, &self.partition)
                .map_err(err)?;
            if lifetime != Lifetime::DisposablePair
                || self.node != pair.replacement
                || self.peers != pair.survivors
            {
                return Err("replacement Node does not match the FM assignment".into());
            }
        }
        if deployment.is_nil()
            || partition.is_nil()
            || self.name.is_empty()
            || self.name.len() > 128
            || self.package_version_instance == 0
            || !(100..=60_000).contains(&self.startup_timeout_ms)
            || !(1_000..=30_000).contains(&self.shutdown_timeout_ms)
            || !absolute(&self.package)
            || !absolute(&self.run_directory)
            || self.run_directory.starts_with(&self.package)
            || !self.application.starts_with("fabric:/")
            || self.application.len() > 1024
            || self.parameters.len() > 32
        {
            return Err("unsupported Kuberic Node configuration".into());
        }
        if self.target != 3 || self.minimum != 2 || self.peers.len() != 2 {
            return Err("Kuberic requires the original three-Node volatile 3/2 cohort".into());
        }
        self.node.validate()?;
        let fm = self.fm.identity.native()?;
        address(self.fm.address)?;
        let profile = self.control_profile();
        profile.validate_node_pool(self.peers.len() + 1)?;
        if self.fm.generation <= 0 {
            return Err("positive initial FM generation is required".into());
        }
        let mut ids = BTreeSet::from([fm.id]);
        let mut ips = BTreeSet::new();
        let mut replicas = BTreeSet::new();
        for node in std::iter::once(&self.node).chain(&self.peers) {
            node.validate()?;
            if node.address == self.fm.address
                || !ids.insert(node.identity.native()?.id)
                || !ips.insert(*node.address.ip())
                || !replicas.insert(node.replica_id)
            {
                return Err(
                    "Node IDs, Node IPv4 addresses and replica IDs must be distinct".into(),
                );
            }
        }
        let mut names = BTreeSet::new();
        let mut bytes = 0usize;
        for (name, value) in &self.parameters {
            bytes += name.len() + value.len();
            if name.is_empty() || name.len() > 128 || value.len() > 4096 || !names.insert(name) {
                return Err("invalid or duplicate application parameter".into());
            }
        }
        if bytes > 16 * 1024 {
            return Err("application parameter budget exceeded".into());
        }
        if let Some(authority) = &self.authority {
            authority.validate(self)?;
        }
        Ok(())
    }

    pub fn generation(&self) -> Result<GenerationHeader> {
        Ok(GenerationHeader {
            number: GenerationNumber {
                owner: self.fm.identity.native()?.id,
                generation: self.fm.generation,
            },
            for_fm_replica: false,
        })
    }

    pub fn partition_id(&self) -> Result<PartitionId> {
        Ok(PartitionId {
            guid: Guid(
                uuid::Uuid::parse_str(&self.partition)
                    .map_err(err)?
                    .to_bytes_le(),
            ),
        })
    }

    pub fn startup_budget(&self) -> Duration {
        Duration::from_millis(self.startup_timeout_ms)
    }
    pub fn shutdown_budget(&self) -> Duration {
        Duration::from_millis(self.shutdown_timeout_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "deployment": uuid::Uuid::new_v4().to_string(),
            "name": "original-node",
            "node": {"identity": {"id": "1", "instance": 1}, "address": "127.0.0.2:19002", "replica_id": 10, "replica_instance": 1},
            "fm": {"identity": {"id": "f", "instance": 1}, "address": "127.0.0.1:19000", "generation": 1},
            "peers": [
                {"identity": {"id": "2", "instance": 1}, "address": "127.0.0.3:19002", "replica_id": 20, "replica_instance": 1},
                {"identity": {"id": "3", "instance": 1}, "address": "127.0.0.4:19002", "replica_id": 30, "replica_instance": 1}
            ],
            "partition": uuid::Uuid::new_v4().to_string(),
            "target": 3,
            "minimum": 2,
            "package": "/opt/kuberic/package",
            "application": "fabric:/External",
            "package_version_instance": 1,
            "run_directory": "/tmp/kuberic-node-not-acquired"
        })).unwrap()
    }

    #[tokio::test]
    async fn owned_profile_rejects_other_sizes_and_spares_before_acquiring_a_runtime() {
        let root = tempfile::tempdir().unwrap();
        let baseline = config();
        baseline.validate().unwrap();
        for (target, minimum, peers) in [(1, 1, 0), (3, 3, 2), (4, 2, 3), (3, 2, 3)] {
            let mut config = baseline.clone();
            config.target = target;
            config.minimum = minimum;
            config.peers.resize(peers, baseline.peers[0].clone());
            config.run_directory = root.path().join("not-acquired");
            let error = crate::run(config.clone(), std::future::pending(), None)
                .await
                .unwrap_err();
            assert!(error.contains("original three-Node"), "{error}");
            assert!(!config.run_directory.exists());
        }
    }
}
