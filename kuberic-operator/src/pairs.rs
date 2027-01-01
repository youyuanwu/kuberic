use anyhow::{ensure, Context, Result};
use k8s_openapi::api::core::v1::{ConfigMap, Pod};
use kube::ResourceExt;
use kuberic_fm::{PairEvent, PairReplacement, PairTermination, Phase};

use crate::{
    plan::{admitted, metadata, native_work_plan, pod_spec_matches, validate_allocation},
    resources, Allocation, Binding, FrozenCohort, NativeReplicaIdentity, Observation, PairIdentity,
    Plan, Settings,
};

pub(crate) fn initial(allocation: &Allocation, index: usize) -> PairIdentity {
    PairIdentity {
        node_instance: 1,
        replica: NativeReplicaIdentity {
            replica_id: allocation.nodes[index].replica_id,
            replica_instance: 1,
        },
    }
}

pub(crate) fn validate_rebind(
    old: &FrozenCohort,
    new: &FrozenCohort,
    assignment: &PairReplacement,
) -> Result<()> {
    assignment.validate_for(&new.allocation.deployment, &new.allocation.partition, true)?;
    let nodes = new.fm_config()?.nodes;
    let index = nodes
        .iter()
        .position(|p| p == &assignment.replacement)
        .context("missing successor placement")?;
    ensure!(
        old.allocation == new.allocation
            && (0..3)
                .filter(|i| *i != index)
                .all(|i| old.bindings[i] == new.bindings[i]
                    && assignment.survivors.contains(&nodes[i]))
            && (old == new
                || (old.fm_config()?.nodes[index] == assignment.predecessor.placement
                    && old.bindings[index].pod_uid != new.bindings[index].pod_uid
                    && old.bindings[index].config_map_uid != new.bindings[index].config_map_uid)),
        "replacement changed a survivor or reused the predecessor"
    );
    Ok(())
}

/// A control failure may block the set before the kubelet reports termination.
/// Only record the exit once the running-container observation and retained
/// resources independently agree; never delay blocking to obtain this proof.
pub(crate) fn failed_replacement(
    observation: &Observation,
) -> Option<kuberic_api::FailedReplacement> {
    let exit = observation.pair_exit.as_ref()?;
    let container_id = exit.container_id.as_ref()?;
    let set = &observation.set;
    let status = set.status.as_ref()?;
    let retired = status.pair_retirement.as_ref()?;
    let native = status.native_authority.as_ref()?;
    if !retired.vacated
        || native.accepted.is_some()
        || native.owner.holder_id != observation.fm_holder_id
        || set.metadata.deletion_timestamp.is_some()
        || !matches!(
            status.phase,
            crate::ControllerPhase::Restoring
                | crate::ControllerPhase::Blocked
                | crate::ControllerPhase::Recovering
        )
    {
        return None;
    }
    let cohort = status.cohort()?;
    let index = cohort
        .allocation
        .nodes
        .iter()
        .position(|n| n.node_id == retired.node_id)?;
    let binding = cohort.bindings.get(index)?;
    let pod = observation.pods.get(index)?.as_ref()?;
    let map = observation.config_maps.get(index)?.as_ref()?;
    metadata(&pod.metadata, set, &cohort.allocation, false).ok()?;
    metadata(&map.metadata, set, &cohort.allocation, false).ok()?;
    if binding.pod_uid != exit.pod_uid
        || map.uid().as_ref() != Some(&binding.config_map_uid)
        || !resources::matches_config(map, &cohort, index).ok()?
        || &crate::processes::PodProcesses::confirmed_exit(pod, &cohort, index, container_id, false)
            .ok()?
            != exit
    {
        return None;
    }
    Some(kuberic_api::FailedReplacement {
        cleanup_started: false,
        vacated: false,
        binding: binding.clone(),
        removal_epoch: retired.removal_epoch?,
        container_id: container_id.clone(),
        host_pid: exit.host_pid,
        application_pid: exit.application_pid,
    })
}

pub(crate) fn cleanup_exit(
    set: &crate::KubericSet,
    cohort: &FrozenCohort,
    index: usize,
    pod: Option<&Pod>,
    map: Option<&ConfigMap>,
) -> Result<crate::PairExit> {
    let status = set.status.as_ref().context("missing cleanup authority")?;
    let exit = crate::processes::PodProcesses::cleanup_exit(status)?;
    let binding = &cohort.bindings[index];
    ensure!(binding.pod_uid == exit.pod_uid, "foreign cleanup slot");
    if status.vacated_binding() != Some(binding) {
        // The Pod is released first. Until vacancy commits, no staged
        // successor can stand in for either of its original resources.
        if let Some(map) = map {
            metadata(&map.metadata, set, &cohort.allocation, pod.is_none())?;
            ensure!(
                map.uid().as_ref() == Some(&binding.config_map_uid)
                    && map.binary_data.as_ref().is_none_or(|d| d.is_empty())
                    && resources::matches_config(map, cohort, index)?,
                "retired pair configuration changed during cleanup"
            );
        }
        if let Some(pod) = pod {
            metadata(&pod.metadata, set, &cohort.allocation, true)?;
            let desired = resources::pod(set, &cohort.allocation, index)?;
            ensure!(
                map.is_some()
                    && pod.labels().get(resources::POD_UID) == Some(&binding.pod_uid)
                    && pod.labels().get(resources::NODE_ID)
                        == Some(&cohort.allocation.nodes[index].node_id)
                    && pod.status.as_ref().and_then(|s| s.pod_ip.as_ref()) == Some(&binding.ip)
                    && pod_spec_matches(
                        pod.spec.as_ref().context("missing failed Pod spec")?,
                        desired.spec.as_ref().context("missing desired Pod spec")?
                    )
                    && crate::processes::PodProcesses::confirmed_exit(
                        pod,
                        cohort,
                        index,
                        exit.container_id
                            .as_deref()
                            .context("missing cleanup container")?,
                        true
                    )? == exit,
                "retired pair exit changed during cleanup"
            );
        }
        return Ok(exit);
    }
    let allocated = status
        .native_authority
        .as_ref()
        .and_then(|a| a.repair.as_ref())
        .and_then(|r| r.successor.as_ref())
        .is_some_and(|s| s != &binding.pair.replica);
    ensure!(
        !allocated || pod.is_some(),
        "allocated replacement lost its staged Pod"
    );
    for object in pod
        .map(|p| &p.metadata)
        .into_iter()
        .chain(map.map(|m| &m.metadata))
    {
        metadata(object, set, &cohort.allocation, false)?;
        ensure!(
            object
                .annotations
                .as_ref()
                .and_then(|a| a.get(resources::REPLACES))
                == Some(&exit.pod_uid),
            "staged replacement changed its predecessor"
        );
    }
    if let Some(map) = map {
        ensure!(
            map.uid().is_some_and(|uid| uid != binding.config_map_uid)
                && map.immutable != Some(true)
                && map.data.as_ref().is_none_or(|d| d.is_empty())
                && map.binary_data.as_ref().is_none_or(|d| d.is_empty()),
            "replacement configuration was published before binding"
        );
    }
    if let Some(pod) = pod {
        let uid = pod.uid().context("missing staged Pod UID")?;
        ensure!(
            map.is_some()
                && uid != exit.pod_uid
                && pod.finalizers().is_empty()
                && pod.labels().get(resources::NODE_ID)
                    == Some(&cohort.allocation.nodes[index].node_id)
                && pod
                    .labels()
                    .get(resources::POD_UID)
                    .is_none_or(|label| *label == uid)
                && pod_spec_matches(
                    pod.spec.as_ref().context("missing staged Pod spec")?,
                    resources::pod(set, &cohort.allocation, index)?
                        .spec
                        .as_ref()
                        .context("missing desired Pod spec")?
                )
                && pod.status.as_ref().is_none_or(|s| !matches!(
                    s.phase.as_deref(),
                    Some("Failed" | "Succeeded")
                ) && s
                    .container_statuses
                    .as_ref()
                    .is_none_or(|cs| cs.iter().all(|c| c.restart_count == 0)))
                && (!allocated
                    || (pod.labels().get(resources::POD_UID) == Some(&uid)
                        && pod
                            .status
                            .as_ref()
                            .and_then(|s| s.pod_ip.as_ref())
                            .is_some())),
            "invalid staged replacement Pod"
        );
    }
    Ok(exit)
}

pub(crate) fn plan(observation: &Observation, settings: &Settings) -> Result<Option<Plan>> {
    let set = &observation.set;
    let Some(status) = &set.status else {
        return Ok(None);
    };
    if status.teardown.is_some()
        || (observation.pair_exit.is_none() && status.pair_retirement.is_none())
        || (observation.fm.is_none()
            && matches!(
                status.phase,
                crate::ControllerPhase::Configuring | crate::ControllerPhase::Recovering
            )
            && status.pair_retirement.is_some())
    {
        return Ok(None);
    }
    let cohort = status.cohort().context("pair loss before Pod binding")?;
    let allocation = &cohort.allocation;
    let deleting = set.metadata.deletion_timestamp.is_some();
    validate_allocation(set, allocation, settings, !deleting)?;
    admitted(observation, allocation)?;
    let report = observation.fm.as_ref().context("missing live pair FM")?;
    report.primary_index()?;
    if status.phase == crate::ControllerPhase::Blocked {
        return Ok(Some(Plan::Blocked(
            status
                .reason
                .clone()
                .context("blocked pair status has no reason")?,
        )));
    }
    if let Some(error) = &report.status.error {
        if status.phase == crate::ControllerPhase::Recovering {
            anyhow::bail!("pair FM recovery failed: {error}");
        }
        anyhow::bail!("pair FM failed: {error}");
    }
    ensure!(
        set.finalizers().iter().any(|v| v == resources::FINALIZER)
            && status
                .native_authority
                .as_ref()
                .is_some_and(|a| a.owner.holder_id == observation.fm_holder_id)
            && !report.joined,
        "pair recovery lost its admitted owner or healthy FM"
    );
    crate::discovery::validate(observation, false)?;
    crate::access::validate(observation, false)?;
    crate::plan::validate_service(
        set,
        allocation,
        observation
            .service
            .as_ref()
            .context("missing pair Service")?,
    )?;
    let retired = status.pair_retirement.as_ref();
    let exit = observation.pair_exit.as_ref();
    ensure!(
        !matches!(
            status
                .native_authority
                .as_ref()
                .and_then(|a| a.accepted.as_ref()),
            Some(crate::AcceptedNativeIntent::Switchover)
        ),
        "pair exit during an accepted handoff"
    );
    let index = allocation
        .nodes
        .iter()
        .position(|node| {
            retired.map_or_else(
                || exit.is_some_and(|e| e.placement.identity.id == node.node_id),
                |r| r.node_id == node.node_id,
            )
        })
        .context("unknown failed placement")?;
    let binding = &cohort.bindings[index];
    let idle = retired.is_some_and(|r| r.predecessor != *binding);
    let failed = status.failed_replacement.as_deref();
    if failed.is_some() {
        ensure!(!deleting, "deletion interrupted failed Idle recovery");
    }
    if idle {
        if report.cohort != cohort
            || observation
                .processes
                .as_ref()
                .is_none_or(|p| p.cohort != cohort)
        {
            let pair = report
                .status
                .pair_replacement
                .as_ref()
                .context("missing live repair assignment")?;
            validate_rebind(&report.cohort, &cohort, pair)?;
            return Ok(Some(Plan::BindPair(Box::new(pair.clone()))));
        }
        if exit.is_none() && report.status.phase != Phase::AwaitingTermination {
            ensure!(
                failed.is_none_or(|f| f.binding != *binding),
                "lost the retained failed Idle exit"
            );
            return Ok(None);
        }
        ensure!(
            exit.is_none_or(|e| e.pod_uid == binding.pod_uid),
            "second pair exited during build"
        );
        let native = status
            .native_authority
            .as_ref()
            .context("missing Idle authority")?;
        let pair = &binding.pair;
        ensure!(
            !deleting
                && native.accepted.is_none()
                && ((status.phase == crate::ControllerPhase::Restoring
                    && native.owner.instance == allocation.fm.instance
                    && native.owner.generation == allocation.fm.generation)
                    || (failed.is_some()
                        && kuberic_api::successor_of(&native.owner, &allocation.fm)
                        && matches!(
                            status.phase,
                            crate::ControllerPhase::Recovering | crate::ControllerPhase::Restoring
                        )))
                && pair.node_instance == 2
                && failed.is_none_or(|f| f.binding == *binding),
            "replacement replica {}/{} on {} exited during repair",
            pair.replica.replica_id,
            pair.replica.replica_instance,
            allocation.nodes[index].node_id
        );
        // The process tracker can see the container exit before the
        // retained Pod snapshot reaches Failed. Neither permits removal.
        if failed.is_none()
            && observation.pods[index].as_ref().is_some_and(|pod| {
                pod.uid().as_ref() == Some(&binding.pod_uid)
                    && pod.metadata.deletion_timestamp.is_none()
                    && pod.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Running")
            })
        {
            let disabled = resources::disabled_selector(set)?;
            if !crate::projection::routing_matches(observation, &disabled)? {
                return Ok(Some(Plan::Route(disabled)));
            }
            if status.service_endpoint.is_some() {
                let mut next = status.clone();
                next.service_endpoint = None;
                return Ok(Some(Plan::Status(Box::new(next))));
            }
            return Ok(Some(Plan::Wait));
        }
    }
    ensure!(
        report.cohort == cohort,
        "pair recovery changed the live cohort"
    );
    ensure!(
        crate::teardown::process_nodes(observation, &cohort)?.is_some_and(|nodes| nodes
            .iter()
            .all(|node| matches!(node.outcome, crate::CleanupState::Pending))),
        "recovery requires the live process owner and no normal cleanup receipts"
    );
    let exit = exit.context("missing physical pair termination proof")?;
    if !deleting
        && status.cleanup_binding() == Some(binding)
        && status.vacated_binding() == Some(binding)
    {
        // A reservation must not fall back to creating new resources after takeover.
        ensure!(
            cleanup_exit(
                set,
                &cohort,
                index,
                observation.pods[index].as_ref(),
                observation.config_maps[index].as_ref()
            )? == *exit,
            "staged replacement changed the committed exit"
        );
    }
    let removed = idle
        && status
            .native_authority
            .as_ref()
            .and_then(|a| a.repair.as_ref())
            .and_then(|r| r.idle_removed)
            == Some(true);
    if idle {
        if let Some(failed) = failed {
            ensure!(
                exit.container_id.as_ref() == Some(&failed.container_id)
                    && exit.host_pid == failed.host_pid
                    && exit.application_pid == failed.application_pid,
                "changed failed Idle exit"
            );
        }
        if !removed {
            let proof = failed_replacement(observation).with_context(|| {
                format!(
                    "unverified replacement termination: Pod phase {:?}, parent {:?}",
                    observation.pods[index]
                        .as_ref()
                        .and_then(|p| p.status.as_ref())
                        .and_then(|s| s.phase.as_ref()),
                    status.phase
                )
            })?;
            ensure!(
                failed.is_none_or(|f| *f == proof),
                "failed Idle evidence changed"
            );
        }
    } else {
        ensure!(
            retired.is_none_or(|r| r.container_id == exit.container_id),
            "terminated container changed"
        );
    }
    ensure!(
        binding.pod_uid == exit.pod_uid && exit.placement == cohort.fm_config()?.nodes[index],
        "pair exit changed its Pod UID or incarnation"
    );
    if report.status.phase == Phase::Recovering {
        let replay = kuberic_api::restart_recovery(set)?;
        let terminated = replay.exited().context("missing retained removal")?;
        if let Some(work) = &report.native_work {
            let confirmed = if status.cleanup_binding() == Some(binding) {
                cleanup_exit(
                    set,
                    &cohort,
                    index,
                    observation.pods[index].as_ref(),
                    observation.config_maps[index].as_ref(),
                )?
            } else {
                crate::processes::PodProcesses::confirmed_removal(
                    observation.pods[index]
                        .as_ref()
                        .context("missing retained Pod")?,
                    &cohort,
                    status,
                    terminated,
                )?
            };
            if let Some(idle) = replay.retiring_idle() {
                let mut expected = idle.before.clone();
                expected
                    .repair
                    .as_mut()
                    .context("missing Idle retirement")?
                    .idle_removed = Some(true);
                ensure!(
                    &confirmed == exit
                        && work.replayed_idle() == Some(terminated)
                        && work.after() == &expected
                        && ((status.phase == crate::ControllerPhase::Recovering
                            && work.before() == &idle.before)
                            || (status.phase == crate::ControllerPhase::Restoring
                                && idle.before == expected)),
                    "Idle replay changed the failed assignment or voter configuration"
                );
                ensure!(
                    crate::projection::routing_matches(
                        observation,
                        &resources::disabled_selector(set)?
                    )?,
                    "Idle retirement recovery requires disabled routing"
                );
                return native_work_plan(observation);
            }
            ensure!(
                &confirmed == exit
                    && work.replayed_removal() == replay.removed.as_ref()
                    && work.after().completed.as_ref() == Some(&replay.expected)
                    && work.after().repair == work.before().repair
                    && work.after().accepted.is_none()
                    && ((status.phase == crate::ControllerPhase::Recovering
                        && replay.pending_removal.as_deref() == Some(work.before()))
                        || (status.phase == crate::ControllerPhase::Restoring
                            && kuberic_api::validate_authority(set)? == *work.after())),
                "removal result no longer matches recovery authority"
            );
        } else {
            ensure!(
                status.phase == crate::ControllerPhase::Recovering,
                "unexpected recovery session during retirement"
            );
            return Ok(Some(Plan::Wait));
        }
    }
    let predecessor = PairTermination {
        deployment: allocation.deployment.clone(),
        partition: allocation.partition.clone(),
        placement: exit.placement.clone(),
        configuration_epoch: if idle {
            status
                .configuration_epoch
                .context("missing survivor epoch")?
        } else {
            status
                .native_authority
                .as_ref()
                .and_then(|a| a.repair.as_ref())
                .map(|r| r.predecessor.configuration_epoch)
                .or(status.configuration_epoch)
                .context("pair exit before stable membership")?
        },
        host_pid: exit.host_pid,
        application_pid: exit.application_pid,
    };
    for (slot, current) in cohort.bindings.iter().enumerate() {
        if slot == index
            && (removed || (!idle && retired.is_some_and(|r| r.removal_epoch.is_some())))
        {
            continue;
        }
        let pod = observation.pods[slot]
            .as_ref()
            .context("missing bound pair Pod")?;
        let map = observation.config_maps[slot]
            .as_ref()
            .context("missing bound pair ConfigMap")?;
        metadata(&pod.metadata, set, allocation, false)?;
        metadata(&map.metadata, set, allocation, false)?;
        let desired = resources::pod(set, allocation, slot)?;
        ensure!(
            pod.uid().as_ref() == Some(&current.pod_uid)
                && pod_spec_matches(
                    pod.spec.as_ref().context("missing bound Pod spec")?,
                    desired.spec.as_ref().context("missing desired Pod spec")?
                )
                && pod.status.as_ref().is_some_and(|s| (slot == index
                    || !matches!(s.phase.as_deref(), Some("Failed" | "Succeeded")))
                    && s.container_statuses
                        .as_ref()
                        .is_none_or(|cs| cs.iter().all(|c| c.restart_count == 0)))
                && pod.labels().get(resources::POD_UID) == Some(&current.pod_uid)
                && pod.labels().get(resources::NODE_ID) == Some(&allocation.nodes[slot].node_id)
                && pod
                    .finalizers()
                    .iter()
                    .any(|f| f == crate::processes::FINALIZER)
                && pod.status.as_ref().and_then(|s| s.pod_ip.as_ref()) == Some(&current.ip)
                && map.uid().as_ref() == Some(&current.config_map_uid)
                && resources::matches_config(map, &cohort, slot)?,
            "pair resource binding changed"
        );
    }
    let disabled = resources::disabled_selector(set)?;
    if !crate::projection::routing_matches(observation, &disabled)? {
        return Ok(Some(Plan::Route(disabled)));
    }
    if idle
        && failed.is_none()
        && report
            .native_work
            .as_ref()
            .is_none_or(|work| work.supersedable_idle_work())
    {
        return Ok(Some(Plan::PairEvent(Box::new(PairEvent::RetireIdle {
            idle: predecessor,
        }))));
    }
    if let Some(work) = &report.native_work {
        if let Some(event) = work.pair_event() {
            let proof = match event {
                PairEvent::Terminated(proof)
                | PairEvent::RetireIdle { idle: proof }
                | PairEvent::Replace {
                    predecessor: proof, ..
                } => proof,
            };
            ensure!(
                *proof == predecessor,
                "native decision changed verified pair exit"
            );
        }
        // Survivor traffic can arrive under the new native placement before
        // the supervisor has consumed the committed replacement binding.
        if report
            .status
            .pair_replacement
            .as_ref()
            .is_none_or(|p| p.replacement == predecessor.placement)
            || work.pair_event().is_some()
        {
            return native_work_plan(observation);
        }
    }
    if idle && !removed {
        return Ok(Some(Plan::Wait));
    }
    let Some(retired) = retired else {
        return Ok(Some(Plan::PairEvent(Box::new(PairEvent::Terminated(
            predecessor,
        )))));
    };
    let Some(removal_epoch) = retired.removal_epoch else {
        return Ok(Some(Plan::Wait));
    };
    ensure!(
        report.status.configuration_epoch == Some(removal_epoch)
            && matches!(report.status.phase, Phase::Degraded | Phase::Restoring),
        "missing survivor removal completion"
    );
    let pod = observation.pods[index].as_ref();
    let map = observation.config_maps[index].as_ref();
    if !failed.map_or(retired.vacated, |f| f.vacated) {
        if !idle && !retired.cleanup_started && !deleting {
            if let Some(container) = &retired.container_id {
                let pod = pod.context("voter disappeared before cleanup")?;
                if pod.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Running") {
                    return Ok(Some(Plan::Wait));
                }
                let mut next = status.clone();
                next.pair_retirement.as_mut().unwrap().cleanup_started = true;
                ensure!(
                    crate::processes::PodProcesses::cleanup_exit(&next)? == *exit
                        && crate::processes::PodProcesses::confirmed_exit(
                            pod, &cohort, index, container, false
                        )? == *exit,
                    "voter cleanup differs from verified termination"
                );
                return Ok(Some(Plan::Status(Box::new(next))));
            }
        }
        if let Some(failed) = failed.filter(|f| !f.cleanup_started) {
            ensure!(
                removed && failed_replacement(observation).as_ref() == Some(failed),
                "cannot start cleanup without the original failed Idle and native removal"
            );
            let mut next = status.clone();
            next.failed_replacement
                .as_mut()
                .context("missing failed Idle")?
                .cleanup_started = true;
            return Ok(Some(Plan::Status(Box::new(next))));
        }
        if let Some(pod) = pod {
            metadata(&pod.metadata, set, allocation, true)?;
            ensure!(
                pod.uid().as_ref() == Some(&binding.pod_uid),
                "foreign predecessor Pod"
            );
            if pod.metadata.deletion_timestamp.is_none() {
                return Ok(Some(Plan::DeletePod(index)));
            }
            return Ok(Some(
                if pod
                    .finalizers()
                    .iter()
                    .any(|v| v == crate::processes::FINALIZER)
                {
                    Plan::ReleaseCleanupReport(index)
                } else {
                    Plan::Wait
                },
            ));
        }
        if let Some(map) = map {
            metadata(&map.metadata, set, allocation, true)?;
            ensure!(
                map.uid().as_ref() == Some(&binding.config_map_uid),
                "foreign predecessor ConfigMap"
            );
            return Ok(Some(if map.metadata.deletion_timestamp.is_none() {
                Plan::DeleteConfigMap(index)
            } else {
                Plan::Wait
            }));
        }
        let mut next = status.clone();
        if let Some(failed) = next.failed_replacement.as_mut() {
            failed.vacated = true;
        } else {
            next.pair_retirement.as_mut().unwrap().vacated = true;
        }
        return Ok(Some(Plan::Status(Box::new(next))));
    }
    for object in pod
        .map(|pod| &pod.metadata)
        .into_iter()
        .chain(map.map(|map| &map.metadata))
    {
        metadata(object, set, allocation, deleting)?;
        ensure!(
            object
                .annotations
                .as_ref()
                .and_then(|a| a.get(resources::REPLACES))
                == Some(&binding.pod_uid),
            "successor does not identify its retired predecessor"
        );
    }
    if deleting {
        if report.status.pair_replacement.is_none() {
            if let Some(pod) = pod {
                ensure!(
                    pod.finalizers().is_empty(),
                    "unbound successor already has a cleanup owner"
                );
                return Ok(Some(if pod.metadata.deletion_timestamp.is_some() {
                    Plan::Wait
                } else {
                    Plan::DeletePod(index)
                }));
            }
            if let Some(map) = map {
                ensure!(
                    map.immutable != Some(true),
                    "unbound successor already configured"
                );
                return Ok(Some(if map.metadata.deletion_timestamp.is_some() {
                    Plan::Wait
                } else {
                    Plan::DeleteConfigMap(index)
                }));
            }
            return Ok(None);
        }
        ensure!(
            pod.is_some() && map.is_some(),
            "cannot recreate a missing successor during deletion"
        );
    }
    let Some(map) = map else {
        return Ok(Some(Plan::CreateConfigMap(index)));
    };
    ensure!(
        map.uid().as_ref() != Some(&binding.config_map_uid)
            && map.immutable != Some(true)
            && map.data.as_ref().is_none_or(|data| data.is_empty()),
        "successor configuration published before binding"
    );
    let Some(pod) = pod else {
        return Ok(Some(Plan::CreatePod(index)));
    };
    let uid = pod.uid().context("unidentified successor Pod")?;
    ensure!(
        uid != binding.pod_uid
            && pod.labels().get(resources::NODE_ID) == Some(&retired.node_id)
            && pod.metadata.deletion_timestamp.is_none()
            && map.metadata.deletion_timestamp.is_none()
            && pod_spec_matches(
                pod.spec.as_ref().context("missing replacement spec")?,
                resources::pod(set, allocation, index)?
                    .spec
                    .as_ref()
                    .context("missing desired spec")?
            ),
        "invalid replacement Pod"
    );
    if pod.labels().get(resources::POD_UID) != Some(&uid) {
        return Ok(Some(Plan::LabelPod(index)));
    }
    let Some(ip) = pod.status.as_ref().and_then(|s| s.pod_ip.as_ref()) else {
        return Ok(Some(Plan::Wait));
    };
    let Some(pair) = report
        .status
        .pair_replacement
        .as_ref()
        .filter(|p| p.replacement != predecessor.placement)
    else {
        return Ok(Some(Plan::PairEvent(Box::new(PairEvent::Replace {
            predecessor,
            removal_epoch,
            ip: Some(ip.parse()?),
        }))));
    };
    ensure!(
        pair.predecessor == predecessor
            && pair.removal_epoch == removal_epoch
            && pair.replacement.address.ip().to_string() == *ip,
        "changed FM assignment"
    );
    let mut next = status.clone();
    if retired.cleanup_started && !deleting {
        next.pair_retirement.as_mut().unwrap().launch_pending = true;
        next.service_endpoint = None;
    }
    next.bindings.as_mut().unwrap()[index] = Binding {
        pod_uid: uid,
        config_map_uid: map.uid().context("unidentified replacement map")?,
        ip: ip.clone(),
        control_port: binding.control_port,
        pair: PairIdentity {
            node_instance: pair.replacement.identity.instance,
            replica: NativeReplicaIdentity {
                replica_id: pair.replacement.replica_id,
                replica_instance: pair.replacement.replica_instance,
            },
        },
    };
    validate_rebind(&cohort, &next.cohort().unwrap(), pair)?;
    Ok(Some(Plan::Status(Box::new(next))))
}
