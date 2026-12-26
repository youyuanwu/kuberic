use anyhow::{ensure, Context, Result};
use kube::api::ObjectMeta;

use crate::{plan, resources, KubericSet, NativeOwner, Observation, Plan, StaleObservation};

pub const WRITER_HOLDER: &str = "operator.kuberic.io/writer-holder";
pub const WRITER_INSTANCE: &str = "operator.kuberic.io/writer-instance";
pub const WRITER_GENERATION: &str = "operator.kuberic.io/writer-generation";
pub const PUBLICATION_EPOCH: &str = "operator.kuberic.io/publication-epoch";

/// One existing child whose metadata CAS fences writes from an older owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectionTarget {
    ClientService,
    Pod(usize),
    ConfigMap(usize),
    FmService,
    FmEndpointSlice,
    NodeAccess(crate::access::AccessKind),
}

impl ProjectionTarget {
    pub(crate) fn metadata(self, observation: &Observation) -> Result<&ObjectMeta> {
        Ok(match self {
            Self::ClientService => {
                &observation
                    .service
                    .as_ref()
                    .context("missing client Service")?
                    .metadata
            }
            Self::Pod(index) => {
                &observation
                    .pods
                    .get(index)
                    .and_then(Option::as_ref)
                    .context("missing original Pod")?
                    .metadata
            }
            Self::ConfigMap(index) => {
                &observation
                    .config_maps
                    .get(index)
                    .and_then(Option::as_ref)
                    .context("missing original ConfigMap")?
                    .metadata
            }
            Self::FmService => {
                &observation
                    .fm_service
                    .as_ref()
                    .context("missing FM Service")?
                    .metadata
            }
            Self::FmEndpointSlice => {
                &observation
                    .fm_endpoints
                    .as_ref()
                    .context("missing FM EndpointSlice")?
                    .metadata
            }
            Self::NodeAccess(kind) => observation
                .node_access
                .metadata(kind)
                .context("missing Node access resource")?,
        })
    }
}

fn targets(observation: &Observation) -> Vec<ProjectionTarget> {
    let mut targets = Vec::new();
    if observation.service.is_some() {
        targets.push(ProjectionTarget::ClientService);
    }
    for (index, pod) in observation.pods.iter().enumerate() {
        if pod.is_some() {
            targets.push(ProjectionTarget::Pod(index));
        }
    }
    for (index, map) in observation.config_maps.iter().enumerate() {
        if map.is_some() {
            targets.push(ProjectionTarget::ConfigMap(index));
        }
    }
    if observation.fm_service.is_some() {
        targets.push(ProjectionTarget::FmService);
    }
    if observation.fm_endpoints.is_some() {
        targets.push(ProjectionTarget::FmEndpointSlice);
    }
    targets.extend(
        observation
            .node_access
            .present()
            .map(ProjectionTarget::NodeAccess),
    );
    targets
}

pub(crate) fn stamp_owner(metadata: &mut ObjectMeta, owner: &NativeOwner) {
    metadata.annotations.get_or_insert_default().extend([
        (WRITER_HOLDER.into(), owner.holder_id.clone()),
        (WRITER_INSTANCE.into(), owner.instance.to_string()),
        (WRITER_GENERATION.into(), owner.generation.to_string()),
    ]);
}

fn writer(metadata: &ObjectMeta) -> Result<NativeOwner> {
    let annotations = metadata
        .annotations
        .as_ref()
        .context("missing child writer fence")?;
    let owner = NativeOwner {
        holder_id: annotations
            .get(WRITER_HOLDER)
            .context("missing child writer holder")?
            .clone(),
        instance: annotations
            .get(WRITER_INSTANCE)
            .context("missing child writer instance")?
            .parse()?,
        generation: annotations
            .get(WRITER_GENERATION)
            .context("missing child writer generation")?
            .parse()?,
    };
    ensure!(
        !uuid::Uuid::parse_str(&owner.holder_id)?.is_nil()
            && owner.instance > 0
            && owner.generation > 0,
        "invalid child writer fence"
    );
    Ok(owner)
}

fn epoch(metadata: &ObjectMeta) -> Result<Option<i64>> {
    metadata
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.get(PUBLICATION_EPOCH))
        .map(|value| {
            let epoch = value.parse::<i64>()?;
            ensure!(epoch > 0, "invalid routing publication epoch");
            Ok(epoch)
        })
        .transpose()
}

pub(crate) fn stamp_epoch(metadata: &mut ObjectMeta, epoch: Option<i64>) {
    let annotations = metadata.annotations.get_or_insert_default();
    if let Some(epoch) = epoch {
        annotations.insert(PUBLICATION_EPOCH.into(), epoch.to_string());
    } else {
        annotations.remove(PUBLICATION_EPOCH);
    }
}

fn validate_epoch(observation: &Observation, canonical: Option<i64>) -> Result<()> {
    let Some(service) = &observation.service else {
        return Ok(());
    };
    if !plan::owned(&service.metadata, &observation.set) {
        return Ok(());
    }
    let published = epoch(&service.metadata)?;
    ensure!(
        published.is_none()
            || published
                .zip(canonical)
                .is_some_and(|(published, canonical)| published <= canonical),
        StaleObservation::Projection
    );
    ensure!(
        published.is_some()
            || service
                .spec
                .as_ref()
                .and_then(|spec| spec.selector.as_ref())
                == Some(&resources::disabled_selector(&observation.set)?),
        "enabled routing lost its configuration identity"
    );
    Ok(())
}

pub(crate) fn require_current(observation: &Observation) -> Result<()> {
    for target in targets(observation) {
        let metadata = target.metadata(observation)?;
        if plan::owned(metadata, &observation.set) {
            let actual = writer(metadata)?;
            ensure!(
                observation.owner_scope.as_ref() == Some(&actual),
                StaleObservation::Projection
            );
        }
    }
    // Missing authority permits only owner-preserving diagnostic withdrawal.
    if observation
        .set
        .status
        .as_ref()
        .and_then(|status| status.native_authority.as_ref())
        .is_some()
    {
        validate_epoch(
            observation,
            observation
                .set
                .status
                .as_ref()
                .and_then(|status| status.configuration_epoch),
        )?;
    }
    Ok(())
}

fn original(target: ProjectionTarget, metadata: &ObjectMeta, set: &KubericSet) -> Result<()> {
    let status = set
        .status
        .as_ref()
        .context("missing child projection authority")?;
    let allocation = status
        .allocation
        .as_ref()
        .context("missing child allocation")?;
    plan::metadata(metadata, set, allocation, true)?;
    let expected = match target {
        ProjectionTarget::Pod(index) => status
            .bindings
            .as_ref()
            .and_then(|bindings| bindings.get(index))
            .map(|binding| &binding.pod_uid),
        ProjectionTarget::ConfigMap(index) => status
            .bindings
            .as_ref()
            .and_then(|bindings| bindings.get(index))
            .map(|binding| &binding.config_map_uid),
        ProjectionTarget::ClientService => status
            .teardown
            .as_ref()
            .map(|teardown| &teardown.service_uid),
        ProjectionTarget::FmService => allocation.fm.service_uid.as_ref(),
        ProjectionTarget::FmEndpointSlice | ProjectionTarget::NodeAccess(_) => None,
    };
    let successor = match target {
        ProjectionTarget::Pod(index) | ProjectionTarget::ConfigMap(index) => {
            status.pair_retirement.as_ref().is_some_and(|retired| {
                retired.vacated
                    && allocation.nodes[index].node_id == retired.node_id
                    && status
                        .bindings
                        .as_ref()
                        .is_some_and(|bindings| bindings[index] == retired.predecessor)
                    && metadata
                        .annotations
                        .as_ref()
                        .and_then(|a| a.get(resources::REPLACES))
                        == Some(&retired.predecessor.pod_uid)
            })
        }
        _ => false,
    };
    ensure!(
        expected.is_none_or(|uid| metadata.uid.as_ref() == Some(uid)) || successor,
        "projection barrier cannot adopt a replacement child"
    );
    Ok(())
}

pub(crate) fn plan(observation: &Observation) -> Result<Option<Plan>> {
    let Some(owner) = observation
        .set
        .status
        .as_ref()
        .and_then(|status| status.native_authority.as_ref())
        .map(|native| &native.owner)
    else {
        return Ok(None);
    };
    ensure!(
        observation.owner_scope.as_ref() == Some(owner),
        StaleObservation::Owner
    );
    validate_epoch(
        observation,
        observation
            .set
            .status
            .as_ref()
            .and_then(|status| status.configuration_epoch),
    )?;
    let mut barrier = None;
    for target in targets(observation) {
        let metadata = target.metadata(observation)?;
        if !plan::owned(metadata, &observation.set) {
            continue;
        }
        original(target, metadata, &observation.set)?;
        let previous = writer(metadata)?;
        if &previous != owner {
            ensure!(
                previous.instance < owner.instance && previous.generation <= owner.generation,
                StaleObservation::Projection
            );
            ensure!(
                observation.fm_holder_id == owner.holder_id,
                StaleObservation::Owner
            );
            barrier.get_or_insert(Plan::FenceProjection(target));
        }
    }
    Ok(barrier)
}

pub(crate) fn routing_matches(
    observation: &Observation,
    selector: &std::collections::BTreeMap<String, String>,
) -> Result<bool> {
    let service = observation
        .service
        .as_ref()
        .context("missing owned client Service")?;
    Ok(service
        .spec
        .as_ref()
        .and_then(|spec| spec.selector.as_ref())
        == Some(selector)
        && epoch(&service.metadata)?
            == observation
                .set
                .status
                .as_ref()
                .and_then(|status| status.configuration_epoch))
}
