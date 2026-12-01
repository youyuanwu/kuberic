use anyhow::{ensure, Context, Result};
use k8s_openapi::{
    api::{
        core::v1::ServiceAccount,
        rbac::v1::{PolicyRule, Role, RoleBinding, RoleRef, Subject},
    },
    apimachinery::pkg::apis::meta::v1::ObjectMeta,
};
use kube::{
    api::{DeleteParams, PostParams},
    Api, Client, ResourceExt,
};

use crate::{resources, Allocation, KubericSet, NativeOwner, Observation, Plan};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessKind {
    ServiceAccount,
    Role,
    RoleBinding,
}

const KINDS: [AccessKind; 3] = [
    AccessKind::ServiceAccount,
    AccessKind::Role,
    AccessKind::RoleBinding,
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AccessObservation {
    pub account: Option<ServiceAccount>,
    pub role: Option<Role>,
    pub binding: Option<RoleBinding>,
}

impl AccessObservation {
    pub fn metadata(&self, kind: AccessKind) -> Option<&ObjectMeta> {
        match kind {
            AccessKind::ServiceAccount => self.account.as_ref().map(|object| &object.metadata),
            AccessKind::Role => self.role.as_ref().map(|object| &object.metadata),
            AccessKind::RoleBinding => self.binding.as_ref().map(|object| &object.metadata),
        }
    }

    pub fn present(&self) -> impl Iterator<Item = AccessKind> + '_ {
        KINDS
            .into_iter()
            .filter(|kind| self.metadata(*kind).is_some())
    }
}

pub fn name(parent: &str) -> String {
    format!("{parent}-node-reader")
}

pub(crate) fn configure_pod(
    spec: &mut k8s_openapi::api::core::v1::PodSpec,
    parent: &str,
) -> Result<()> {
    use k8s_openapi::api::core::v1::{
        ConfigMapProjection, DownwardAPIProjection, DownwardAPIVolumeFile, KeyToPath,
        ObjectFieldSelector, ProjectedVolumeSource, ServiceAccountTokenProjection, Volume,
        VolumeMount, VolumeProjection,
    };
    spec.service_account_name = Some(name(parent));
    spec.automount_service_account_token = Some(false);
    spec.volumes.get_or_insert_default().push(Volume {
        name: "node-api".into(),
        projected: Some(ProjectedVolumeSource {
            default_mode: Some(0o400),
            sources: Some(vec![
                VolumeProjection {
                    service_account_token: Some(ServiceAccountTokenProjection {
                        path: "token".into(),
                        expiration_seconds: Some(3600),
                        ..ServiceAccountTokenProjection::default()
                    }),
                    ..VolumeProjection::default()
                },
                VolumeProjection {
                    config_map: Some(ConfigMapProjection {
                        name: "kube-root-ca.crt".into(),
                        items: Some(vec![KeyToPath {
                            key: "ca.crt".into(),
                            path: "ca.crt".into(),
                            mode: None,
                        }]),
                        optional: Some(false),
                    }),
                    ..VolumeProjection::default()
                },
                VolumeProjection {
                    downward_api: Some(DownwardAPIProjection {
                        items: Some(vec![DownwardAPIVolumeFile {
                            path: "namespace".into(),
                            field_ref: Some(ObjectFieldSelector {
                                api_version: Some("v1".into()),
                                field_path: "metadata.namespace".into(),
                            }),
                            ..DownwardAPIVolumeFile::default()
                        }]),
                    }),
                    ..VolumeProjection::default()
                },
            ]),
        }),
        ..Volume::default()
    });
    spec.containers
        .first_mut()
        .context("missing Node container")?
        .volume_mounts
        .get_or_insert_default()
        .push(VolumeMount {
            name: "node-api".into(),
            mount_path: "/var/run/secrets/kubernetes.io/serviceaccount".into(),
            read_only: Some(true),
            ..VolumeMount::default()
        });
    Ok(())
}

fn account(set: &KubericSet, allocation: &Allocation) -> Result<ServiceAccount> {
    Ok(ServiceAccount {
        metadata: resources::metadata(set, allocation, &name(&set.name_any()))?,
        automount_service_account_token: Some(false),
        ..ServiceAccount::default()
    })
}

fn role(set: &KubericSet, allocation: &Allocation) -> Result<Role> {
    Ok(Role {
        metadata: resources::metadata(set, allocation, &name(&set.name_any()))?,
        rules: Some(vec![PolicyRule {
            api_groups: Some(vec!["operator.kuberic.io".into()]),
            resources: Some(vec!["kubericsets".into()]),
            resource_names: Some(vec![set.name_any()]),
            verbs: vec!["get".into(), "list".into(), "watch".into()],
            ..PolicyRule::default()
        }]),
    })
}

fn binding(set: &KubericSet, allocation: &Allocation) -> Result<RoleBinding> {
    let name = name(&set.name_any());
    Ok(RoleBinding {
        metadata: resources::metadata(set, allocation, &name)?,
        role_ref: RoleRef {
            api_group: "rbac.authorization.k8s.io".into(),
            kind: "Role".into(),
            name: name.clone(),
        },
        subjects: Some(vec![Subject {
            kind: "ServiceAccount".into(),
            name,
            namespace: set.namespace(),
            ..Subject::default()
        }]),
    })
}

pub(crate) fn validate(observation: &Observation, cleanup: bool) -> Result<()> {
    let allocation = observation
        .set
        .status
        .as_ref()
        .and_then(|status| status.allocation.as_ref())
        .context("missing access allocation")?;
    let access = &observation.node_access;
    for kind in access.present() {
        crate::plan::metadata(
            access
                .metadata(kind)
                .context("missing Node access metadata")?,
            &observation.set,
            allocation,
            cleanup,
        )?;
    }
    if let Some(actual) = &access.account {
        ensure!(
            actual.automount_service_account_token == Some(false),
            "Node ServiceAccount automount policy changed"
        );
    }
    if let Some(actual) = &access.role {
        ensure!(
            actual.rules == role(&observation.set, allocation)?.rules,
            "Node Role no longer has exact parent-scoped read-only permissions"
        );
    }
    if let Some(actual) = &access.binding {
        let expected = binding(&observation.set, allocation)?;
        ensure!(
            actual.role_ref == expected.role_ref && actual.subjects == expected.subjects,
            "Node RoleBinding changed its role or ServiceAccount"
        );
    }
    Ok(())
}

pub(crate) fn provision(observation: &Observation) -> Result<Option<Plan>> {
    validate(observation, false)?;
    let access = &observation.node_access;
    Ok(KINDS
        .into_iter()
        .find(|kind| access.metadata(*kind).is_none())
        .map(Plan::CreateNodeAccess))
}

pub(crate) struct AccessApi {
    accounts: Api<ServiceAccount>,
    roles: Api<Role>,
    bindings: Api<RoleBinding>,
}

impl AccessApi {
    pub fn new(client: Client, namespace: &str) -> Self {
        Self {
            accounts: Api::namespaced(client.clone(), namespace),
            roles: Api::namespaced(client.clone(), namespace),
            bindings: Api::namespaced(client, namespace),
        }
    }

    // Keep composite client futures off deeply nested reconciliation stacks.
    pub async fn observe(&self, parent: &str) -> Result<Box<AccessObservation>> {
        Box::pin(self.observe_inner(parent)).await.map(Box::new)
    }

    async fn observe_inner(&self, parent: &str) -> Result<AccessObservation> {
        let name = name(parent);
        let (account, role, binding) = tokio::try_join!(
            self.accounts.get_opt(&name),
            self.roles.get_opt(&name),
            self.bindings.get_opt(&name)
        )?;
        Ok(AccessObservation {
            account,
            role,
            binding,
        })
    }

    pub async fn create(
        &self,
        kind: AccessKind,
        set: &KubericSet,
        allocation: &Allocation,
    ) -> Result<()> {
        Box::pin(self.create_inner(kind, set, allocation)).await
    }

    async fn create_inner(
        &self,
        kind: AccessKind,
        set: &KubericSet,
        allocation: &Allocation,
    ) -> Result<()> {
        match kind {
            AccessKind::ServiceAccount => {
                self.accounts
                    .create(&PostParams::default(), &account(set, allocation)?)
                    .await?;
            }
            AccessKind::Role => {
                self.roles
                    .create(&PostParams::default(), &role(set, allocation)?)
                    .await?;
            }
            AccessKind::RoleBinding => {
                self.bindings
                    .create(&PostParams::default(), &binding(set, allocation)?)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn delete(&self, kind: AccessKind, name: &str, params: &DeleteParams) -> Result<()> {
        Box::pin(self.delete_inner(kind, name, params)).await
    }

    async fn delete_inner(
        &self,
        kind: AccessKind,
        name: &str,
        params: &DeleteParams,
    ) -> Result<()> {
        match kind {
            AccessKind::ServiceAccount => {
                self.accounts.delete(name, params).await?;
            }
            AccessKind::Role => {
                self.roles.delete(name, params).await?;
            }
            AccessKind::RoleBinding => {
                self.bindings.delete(name, params).await?;
            }
        }
        Ok(())
    }

    pub async fn fence(
        &self,
        kind: AccessKind,
        observed: &AccessObservation,
        owner: &NativeOwner,
    ) -> Result<()> {
        Box::pin(self.fence_inner(kind, observed, owner)).await
    }

    async fn fence_inner(
        &self,
        kind: AccessKind,
        observed: &AccessObservation,
        owner: &NativeOwner,
    ) -> Result<()> {
        match kind {
            AccessKind::ServiceAccount => {
                let mut object = observed
                    .account
                    .clone()
                    .context("missing Node ServiceAccount")?;
                crate::projection::stamp_owner(&mut object.metadata, owner);
                self.accounts
                    .replace(&object.name_any(), &PostParams::default(), &object)
                    .await?;
            }
            AccessKind::Role => {
                let mut object = observed.role.clone().context("missing Node Role")?;
                crate::projection::stamp_owner(&mut object.metadata, owner);
                self.roles
                    .replace(&object.name_any(), &PostParams::default(), &object)
                    .await?;
            }
            AccessKind::RoleBinding => {
                let mut object = observed
                    .binding
                    .clone()
                    .context("missing Node RoleBinding")?;
                crate::projection::stamp_owner(&mut object.metadata, owner);
                self.bindings
                    .replace(&object.name_any(), &PostParams::default(), &object)
                    .await?;
            }
        }
        Ok(())
    }
}
