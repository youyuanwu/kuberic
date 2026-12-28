use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Context, Result};
use k8s_openapi::{
    api::core::v1::{
        ConfigMap, ConfigMapVolumeSource, Container, EnvVar, Pod, PodSpec, Service, ServicePort,
        ServiceSpec, Volume, VolumeMount,
    },
    apimachinery::pkg::{apis::meta::v1::OwnerReference, util::intstr::IntOrString},
};
use kube::{api::ObjectMeta, ResourceExt};

use crate::{Allocation, FrozenCohort, KubericSet};

pub use crate::projection::{PUBLICATION_EPOCH, WRITER_GENERATION, WRITER_HOLDER, WRITER_INSTANCE};
pub const SET_UID: &str = "operator.kuberic.io/set-uid";
pub const NODE_ID: &str = "operator.kuberic.io/node-id";
pub const POD_UID: &str = "operator.kuberic.io/pod-uid";
pub const DEPLOYMENT: &str = "operator.kuberic.io/deployment";
pub const SPEC: &str = "operator.kuberic.io/frozen-spec";
pub const REPLACES: &str = "operator.kuberic.io/replaces";
pub const CONTROLLER: &str = "kuberic-controller";
pub const FINALIZER: &str = "operator.kuberic.io/owned-teardown";
pub use kuberic_node::RUN_ROOT;

pub fn write_service_name(name: &str) -> String {
    format!("{name}-write")
}

pub fn disabled_selector(set: &KubericSet) -> Result<BTreeMap<String, String>> {
    Ok(BTreeMap::from([
        (SET_UID.into(), set.uid().context("KubericSet has no UID")?),
        (NODE_ID.into(), "disabled".into()),
    ]))
}

pub fn owner(set: &KubericSet) -> Result<OwnerReference> {
    Ok(OwnerReference {
        api_version: "operator.kuberic.io/v1alpha2".into(),
        kind: "KubericSet".into(),
        name: set.name_any(),
        uid: set.uid().context("KubericSet has no UID")?,
        controller: Some(true),
        block_owner_deletion: Some(true),
    })
}

pub(crate) fn metadata(
    set: &KubericSet,
    allocation: &Allocation,
    name: &str,
) -> Result<ObjectMeta> {
    let mut metadata = ObjectMeta {
        name: Some(name.into()),
        namespace: set.namespace(),
        owner_references: Some(vec![owner(set)?]),
        labels: Some(BTreeMap::from([
            (SET_UID.into(), allocation.resource_uid.clone()),
            (DEPLOYMENT.into(), allocation.deployment.clone()),
        ])),
        annotations: Some(BTreeMap::from([(
            SPEC.into(),
            serde_json::to_string(&allocation.spec)?,
        )])),
        ..ObjectMeta::default()
    };
    crate::projection::stamp_owner(
        &mut metadata,
        &set.status
            .as_ref()
            .and_then(|status| status.native_authority.as_ref())
            .context("child creation requires a committed owner fence")?
            .owner,
    );
    Ok(metadata)
}

fn node_metadata(
    set: &KubericSet,
    allocation: &Allocation,
    node: usize,
    name: &str,
) -> Result<ObjectMeta> {
    let mut metadata = metadata(set, allocation, name)?;
    if let Some(retired) = set
        .status
        .as_ref()
        .and_then(|status| status.pair_retirement.as_ref())
    {
        if retired.vacated && allocation.nodes[node].node_id == retired.node_id {
            metadata
                .annotations
                .get_or_insert_default()
                .insert(REPLACES.into(), retired.predecessor.pod_uid.clone());
        }
    }
    Ok(metadata)
}

// Kubelet can still have the immutable predecessor cached by namespace/name.
// The successor map is created before its Pod binding is committed.
pub(crate) fn config_map_name(set: &KubericSet, node: usize, base: &str) -> Result<String> {
    let Some(status) = &set.status else {
        return Ok(base.into());
    };
    let Some(binding) = status.bindings.as_ref().and_then(|b| b.get(node)) else {
        return Ok(base.into());
    };
    let Some(pair) = &binding.pair else {
        return Ok(base.into());
    };
    let instance = if status
        .pair_retirement
        .as_ref()
        .is_some_and(|r| r.vacated && r.predecessor == *binding)
    {
        pair.node_instance
            .checked_add(1)
            .context("Node instance exhausted")?
    } else {
        pair.node_instance
    };
    Ok(if instance == 1 {
        base.into()
    } else {
        format!("{base}-i{instance}")
    })
}

pub fn config_map(set: &KubericSet, allocation: &Allocation, node: usize) -> Result<ConfigMap> {
    let name = config_map_name(set, node, &allocation.nodes[node].config_map_name)?;
    Ok(ConfigMap {
        metadata: node_metadata(set, allocation, node, &name)?,
        data: Some(BTreeMap::new()),
        ..ConfigMap::default()
    })
}

pub fn pod(set: &KubericSet, allocation: &Allocation, node: usize) -> Result<Pod> {
    let assigned = &allocation.nodes[node];
    let mut metadata = node_metadata(set, allocation, node, &assigned.pod_name)?;
    metadata
        .labels
        .get_or_insert_default()
        .insert(NODE_ID.into(), assigned.node_id.clone());
    let parent = PathBuf::from(RUN_ROOT).join(&allocation.deployment);
    let mut pod = Pod {
        metadata,
        spec: Some(PodSpec {
            automount_service_account_token: Some(false),
            restart_policy: Some("Never".into()),
            containers: vec![Container {
                name: "node".into(),
                image: Some(allocation.spec.image.clone()),
                command: Some(vec!["/sbin/tini".into(), "-g".into(), "--".into(), "/bin/sh".into(), "-ec".into()]),
                args: Some(vec![
                    "while [ ! -s /etc/fube/node.json ]; do sleep 1; done\nmkdir -p \"$KUBERIC_RUN_PARENT\"\nexec /opt/fube/fube-node --config /etc/fube/node.json".into()
                ]),
                env: Some(vec![EnvVar {
                    name: "KUBERIC_RUN_PARENT".into(),
                    value: Some(parent.to_str().context("run root is not UTF-8")?.into()),
                    ..EnvVar::default()
                }, EnvVar {
                    name: "POD_UID".into(),
                    value_from: Some(k8s_openapi::api::core::v1::EnvVarSource {
                        field_ref: Some(k8s_openapi::api::core::v1::ObjectFieldSelector {
                            api_version: Some("v1".into()),
                            field_path: "metadata.uid".into(),
                        }),
                        ..Default::default()
                    }),
                    ..EnvVar::default()
                }, EnvVar {
                    name: "KUBERIC_SET_UID".into(),
                    value: Some(allocation.resource_uid.clone()),
                    ..EnvVar::default()
                }]),
                volume_mounts: Some(vec![
                    VolumeMount { name: "config".into(), mount_path: "/etc/fube".into(), read_only: Some(true), ..VolumeMount::default() },
                    VolumeMount { name: "run".into(), mount_path: RUN_ROOT.into(), ..VolumeMount::default() },
                ]),
                ..Container::default()
            }],
            volumes: Some(vec![
                Volume {
                    name: "config".into(),
                    config_map: Some(ConfigMapVolumeSource {
                        name: config_map_name(set, node, &assigned.config_map_name)?,
                        ..ConfigMapVolumeSource::default()
                    }),
                    ..Volume::default()
                },
                Volume {
                    name: "run".into(),
                    empty_dir: Some(Default::default()),
                    ..Volume::default()
                },
            ]),
            ..PodSpec::default()
        }),
        ..Pod::default()
    };
    crate::access::configure_pod(
        pod.spec.as_mut().context("missing Node Pod spec")?,
        &set.name_any(),
    )?;
    Ok(pod)
}

pub fn service(set: &KubericSet, allocation: &Allocation) -> Result<Service> {
    let mut metadata = metadata(set, allocation, &write_service_name(&set.name_any()))?;
    crate::projection::stamp_epoch(
        &mut metadata,
        set.status
            .as_ref()
            .and_then(|status| status.configuration_epoch),
    );
    Ok(Service {
        metadata,
        spec: Some(ServiceSpec {
            selector: Some(disabled_selector(set)?),
            type_: Some("ClusterIP".into()),
            ports: Some(vec![ServicePort {
                name: Some("client".into()),
                port: i32::from(allocation.spec.client_port),
                target_port: Some(IntOrString::Int(i32::from(allocation.spec.client_port))),
                protocol: Some("TCP".into()),
                ..ServicePort::default()
            }]),
            ..ServiceSpec::default()
        }),
        ..Service::default()
    })
}

pub fn runner_config(cohort: &FrozenCohort, index: usize) -> Result<kuberic_node::Config> {
    kuberic_node::Config::for_cohort(cohort, index)
}

pub(crate) fn matches_config(map: &ConfigMap, cohort: &FrozenCohort, index: usize) -> Result<bool> {
    let Some(json) = map
        .data
        .as_ref()
        .filter(|data| data.len() == 1)
        .and_then(|data| data.get("node.json"))
    else {
        return Ok(false);
    };
    let expected = runner_config(cohort, index)?;
    if cohort.allocation.spec.disposable_pairs {
        // A survivor's immutable launch map predates any live peer updates.
        let launched: kuberic_node::Config = serde_json::from_str(json)?;
        return Ok(map.immutable == Some(true) && launch_matches(&launched, cohort, index)?);
    }
    Ok(map.immutable == Some(true) && *json == serde_json::to_string(&expected)?)
}

pub fn launch_matches(
    launched: &kuberic_node::Config,
    current: &FrozenCohort,
    index: usize,
) -> Result<bool> {
    launched.validate().map_err(anyhow::Error::msg)?;
    let original = &launched
        .authority
        .as_ref()
        .context("missing launch authority")?
        .cohort;
    if original.allocation != current.allocation
        || original.bindings[index] != current.bindings[index]
        || serde_json::to_value(launched)? != serde_json::to_value(runner_config(original, index)?)?
    {
        return Ok(false);
    }
    Ok(current
        .bindings
        .iter()
        .zip(&original.bindings)
        .all(|(now, old)| {
            now == old
                || now
                    .pair
                    .as_ref()
                    .zip(old.pair.as_ref())
                    .is_some_and(|(next, prev)| {
                        next.node_instance > prev.node_instance
                            && next.replica.replica_id > prev.replica.replica_id
                            && next.replica.replica_instance > prev.replica.replica_instance
                            && now.pod_uid != old.pod_uid
                            && now.config_map_uid != old.config_map_uid
                    })
        }))
}
