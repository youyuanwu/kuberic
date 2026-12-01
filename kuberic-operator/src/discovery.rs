use std::net::SocketAddrV4;

use anyhow::{ensure, Context, Result};
use k8s_openapi::{
    api::{
        core::v1::{Service, ServicePort, ServiceSpec},
        discovery::v1::{Endpoint, EndpointConditions, EndpointPort, EndpointSlice},
    },
    apimachinery::pkg::util::intstr::IntOrString,
};
use kube::ResourceExt;

use crate::{plan, resources, Allocation, KubericSet, Observation, Plan};

pub const PORT: u16 = 19000;
pub const SERVICE_UID: &str = "operator.kuberic.io/fm-service-uid";
pub const HOLDER: &str = "operator.kuberic.io/fm-holder";
pub const INSTANCE: &str = "operator.kuberic.io/fm-instance";
pub const GENERATION: &str = "operator.kuberic.io/fm-generation";
const SERVICE_NAME: &str = "kubernetes.io/service-name";
const MANAGED_BY: &str = "endpointslice.kubernetes.io/managed-by";
const MANAGER: &str = "operator.kuberic.io";

pub fn name(set: &str) -> String {
    format!("{set}-fm")
}

pub fn service(set: &KubericSet, allocation: &Allocation) -> Result<Service> {
    Ok(Service {
        metadata: resources::metadata(set, allocation, &name(&set.name_any()))?,
        spec: Some(ServiceSpec {
            type_: Some("ClusterIP".into()),
            ip_family_policy: Some("SingleStack".into()),
            ip_families: Some(vec!["IPv4".into()]),
            ports: Some(vec![ServicePort {
                name: Some("fm".into()),
                port: i32::from(PORT),
                target_port: Some(IntOrString::Int(i32::from(PORT))),
                protocol: Some("TCP".into()),
                ..ServicePort::default()
            }]),
            ..ServiceSpec::default()
        }),
        ..Service::default()
    })
}

pub fn endpoint_slice(
    set: &KubericSet,
    allocation: &Allocation,
    listener: SocketAddrV4,
) -> Result<EndpointSlice> {
    ensure!(
        listener.port() != 0
            && !listener.ip().is_unspecified()
            && !listener.ip().is_multicast()
            && !listener.ip().is_broadcast(),
        "FM projection requires a concrete original listener"
    );
    let owner = &set
        .status
        .as_ref()
        .and_then(|status| status.native_authority.as_ref())
        .context("FM projection has no committed owner")?
        .owner;
    let service_uid = allocation
        .fm
        .service_uid
        .as_ref()
        .context("FM projection has no committed Service UID")?;
    let mut metadata = resources::metadata(set, allocation, &name(&set.name_any()))?;
    metadata.labels.get_or_insert_default().extend([
        (SERVICE_NAME.into(), name(&set.name_any())),
        (MANAGED_BY.into(), MANAGER.into()),
    ]);
    metadata.annotations.get_or_insert_default().extend([
        (SERVICE_UID.into(), service_uid.clone()),
        (HOLDER.into(), owner.holder_id.clone()),
        (INSTANCE.into(), owner.instance.to_string()),
        (GENERATION.into(), owner.generation.to_string()),
    ]);
    Ok(EndpointSlice {
        metadata,
        address_type: "IPv4".into(),
        endpoints: vec![Endpoint {
            addresses: vec![listener.ip().to_string()],
            conditions: Some(EndpointConditions {
                ready: Some(true),
                ..EndpointConditions::default()
            }),
            ..Endpoint::default()
        }],
        ports: Some(vec![EndpointPort {
            name: Some("fm".into()),
            port: Some(i32::from(listener.port())),
            protocol: Some("TCP".into()),
            ..EndpointPort::default()
        }]),
    })
}

fn service_address(
    observation: &Observation,
    allow_deleting: bool,
) -> Result<Option<SocketAddrV4>> {
    let set = &observation.set;
    let allocation = set
        .status
        .as_ref()
        .and_then(|status| status.allocation.as_ref())
        .context("FM discovery has no allocation")?;
    let Some(actual) = &observation.fm_service else {
        return Ok(None);
    };
    plan::metadata(&actual.metadata, set, allocation, allow_deleting)?;
    let spec = actual.spec.as_ref().context("FM Service has no spec")?;
    let expected = service(set, allocation)?
        .spec
        .context("missing desired FM Service spec")?;
    let ip = spec
        .cluster_ip
        .as_ref()
        .context("FM Service has no assigned ClusterIP")?
        .parse()?;
    let address = SocketAddrV4::new(ip, PORT);
    ensure!(
        spec.type_ == expected.type_
            && spec.ports == expected.ports
            && spec.selector.is_none()
            && spec.ip_family_policy == expected.ip_family_policy
            && spec.ip_families == expected.ip_families
            && spec.cluster_ips.as_ref() == Some(&vec![ip.to_string()])
            && spec.external_ips.as_ref().is_none_or(Vec::is_empty)
            && spec.external_name.is_none()
            && !ip.is_unspecified()
            && !ip.is_multicast()
            && !ip.is_broadcast(),
        "owned FM discovery Service address, ports or routing changed"
    );
    if let Some(bound) = allocation.fm.discovery()? {
        ensure!(
            allocation.fm.service_uid == actual.uid() && bound == address,
            "bound FM discovery Service UID or address changed; rebinding is unsupported"
        );
    }
    Ok(Some(address))
}

/// Validate existing projections even when resource cleanup permits their absence.
pub(crate) fn validate(observation: &Observation, cleanup: bool) -> Result<()> {
    ensure!(
        !observation.fm_foreign_endpoints,
        "FM Service has additional unowned EndpointSlices; routing authority is ambiguous"
    );
    let allocation = observation
        .set
        .status
        .as_ref()
        .and_then(|status| status.allocation.as_ref())
        .context("FM discovery has no allocation")?;
    let address = service_address(observation, cleanup)?;
    ensure!(
        cleanup || allocation.fm.discovery()?.is_none() || address.is_some(),
        "bound FM discovery Service disappeared; replacement is unsupported"
    );
    if let Some(actual) = &observation.fm_endpoints {
        plan::metadata(&actual.metadata, &observation.set, allocation, cleanup)?;
        let expected = endpoint_slice(
            &observation.set,
            allocation,
            observation
                .fm_listener
                .context("original FM listener ownership is unavailable")?,
        )?;
        ensure!(
            actual.address_type == expected.address_type
                && actual.endpoints == expected.endpoints
                && actual.ports == expected.ports
                && expected.metadata.labels.as_ref().is_some_and(|labels| {
                    labels
                        .iter()
                        .all(|(key, value)| actual.labels().get(key) == Some(value))
                })
                && expected
                    .metadata
                    .annotations
                    .as_ref()
                    .is_some_and(|annotations| {
                        annotations
                            .iter()
                            .all(|(key, value)| actual.annotations().get(key) == Some(value))
                    }),
            "FM EndpointSlice changed its committed Service, owner fence or original listener"
        );
    }
    Ok(())
}

pub(crate) fn plan(observation: &Observation) -> Result<Option<Plan>> {
    validate(observation, false)?;
    let set = &observation.set;
    let status = set.status.as_ref().context("missing accepted status")?;
    let allocation = status.allocation.as_ref().context("missing allocation")?;
    if allocation.fm.discovery()?.is_none() {
        let Some(address) = service_address(observation, false)? else {
            return Ok(Some(Plan::CreateFmService));
        };
        let mut next = status.clone();
        let fm = &mut next.allocation.as_mut().context("missing allocation")?.fm;
        fm.address = Some(address.to_string());
        fm.service_uid = Some(
            observation
                .fm_service
                .as_ref()
                .context("missing FM Service")?
                .uid()
                .context("FM Service has no UID")?,
        );
        return Ok(Some(Plan::Status(Box::new(next))));
    }
    if observation.fm_endpoints.is_none() {
        ensure!(
            observation.fm_listener.is_some(),
            "original FM listener ownership is unavailable"
        );
        return Ok(Some(Plan::CreateFmEndpointSlice));
    }
    Ok(None)
}
