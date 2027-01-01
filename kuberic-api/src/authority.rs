use anyhow::{ensure, Context, Result};
use kube::ResourceExt;
use kuberic_fm::{AcceptedIntent, AuthorityProjection, CompletedConfiguration};

use crate::{AcceptedNativeIntent, KubericSet};

const PRIMARY_INCREMENT: i64 = 0x1_0000_0001;

/// Only fully admitted membership, with no outstanding repair.
pub fn healthy_recovery(set: &KubericSet) -> Result<kuberic_fm::Recovery> {
    let recovery = restart_recovery(set)?;
    ensure!(
        !recovery.repairing(),
        "healthy recovery requires three live pairs"
    );
    Ok(recovery)
}

/// Validate the parent only. A removed pair also requires independent
/// revalidation of the retained Pod or committed cleanup by the process owner.
pub fn restart_recovery(set: &KubericSet) -> Result<kuberic_fm::Recovery> {
    let projection = validate_authority(set)?;
    let status = set.status.as_ref().context("missing accepted status")?;
    let cohort = status.cohort().context("missing recovery bindings")?;
    let mut expected = projection
        .completed
        .clone()
        .context("missing completed configuration")?;
    let original_phase = match projection.accepted {
        Some(AcceptedIntent::Loss { .. }) => crate::ControllerPhase::Reconfiguring,
        _ if projection.repair.is_some() => crate::ControllerPhase::Restoring,
        _ => crate::ControllerPhase::Serving,
    };
    ensure!(
        set.metadata.deletion_timestamp.is_none()
            && set.spec == cohort.allocation.spec
            && set.metadata.generation == Some(cohort.allocation.generation)
            && (status.phase == original_phase
                || matches!(
                    status.phase,
                    crate::ControllerPhase::Configuring | crate::ControllerPhase::Recovering
                ))
            && status.target_primary_node_id.as_ref() == Some(&expected.primary_node_id)
            && status.switchover.is_none()
            && status.teardown.is_none()
            && status.bootstrap_wait.is_none(),
        "FM recovery requires stable membership or an exact repair"
    );
    let config = cohort.fm_config()?;
    let mut pending_build = None;
    let mut idle_retirement = None;
    let mut reserved_successor = None;
    let removed = match (
        &projection.accepted,
        &projection.repair,
        &status.pair_retirement,
    ) {
        (None, None, None) => None,
        (
            intent @ (None | Some(AcceptedIntent::AdmitRepair { .. })),
            Some(repair),
            Some(retired),
        ) if repair.successor.is_some() && !cohort.bindings.contains(&retired.predecessor) => {
            let index = config
                .nodes
                .iter()
                .position(|node| node.identity.id == repair.node_id)
                .context("missing repair slot")?;
            let successor = repair
                .successor
                .as_ref()
                .context("missing repair successor")?;
            ensure!(
                (status.phase == crate::ControllerPhase::Restoring
                    || status.service_endpoint.is_none())
                    && retired.vacated
                    && retired
                        .container_id
                        .as_ref()
                        .is_some_and(|id| !id.is_empty())
                    && retired.predecessor != cohort.bindings[index]
                    && retired.predecessor.pair.node_instance == 1
                    && repair.predecessor.identity.replica_id
                        == cohort.allocation.nodes[index].replica_id
                    && !expected.members.contains_key(&repair.node_id),
                "repair replay requires an exact bound replacement"
            );
            if intent.is_none() || status.failed_replacement.is_some() {
                let replay = retired
                    .removal_replay
                    .as_ref()
                    .context("missing predecessor receipt")?;
                let mut previous = cohort.clone();
                previous.bindings[index] = retired.predecessor.clone();
                let first = if let Some(failed) = &status.failed_replacement {
                    ensure!(
                        repair.idle_removed.is_some(),
                        "failed Idle requires an accepted retirement"
                    );
                    let mut issued = cohort.clone();
                    issued.bindings[index] = failed.binding.clone();
                    issued.fm_config()?.nodes[index].clone()
                } else {
                    config.nodes[index].clone()
                };
                let assignment = kuberic_fm::PairReplacement {
                    predecessor: kuberic_fm::PairTermination {
                        deployment: config.deployment.clone(),
                        partition: config.partition.clone(),
                        placement: previous.fm_config()?.nodes[index].clone(),
                        configuration_epoch: repair.predecessor.configuration_epoch,
                        host_pid: replay.host_pid,
                        application_pid: replay.application_pid,
                    },
                    removal_epoch: expected.configuration_epoch,
                    replacement: first,
                    survivors: std::array::from_fn(|i| {
                        config.nodes[if i < index { i } else { i + 1 }].clone()
                    }),
                };
                if let Some(failed) = &status.failed_replacement {
                    let idle = kuberic_fm::IdleRetirement {
                        vacated: failed.vacated,
                        exit: kuberic_fm::PairTermination {
                            deployment: config.deployment.clone(),
                            partition: config.partition.clone(),
                            placement: assignment.replacement.clone(),
                            configuration_epoch: failed.removal_epoch,
                            host_pid: failed.host_pid,
                            application_pid: failed.application_pid,
                        },
                        assignment,
                        before: projection.clone(),
                    };
                    if failed.binding != cohort.bindings[index] && intent.is_none() {
                        pending_build =
                            Some(Box::new(idle.retry_assignment(config.nodes[index].clone())));
                    }
                    idle_retirement = Some(Box::new(idle));
                } else {
                    pending_build = Some(Box::new(assignment));
                }
            }
            if let Some(AcceptedIntent::AdmitRepair {
                configuration_epoch,
            }) = intent
            {
                // T describes the only acceptable native result. Keep the original
                // projection intact until the Primary actually replays that result.
                expected.configuration_epoch = *configuration_epoch;
                expected
                    .members
                    .insert(repair.node_id.clone(), successor.clone());
            }
            None
        }
        (intent @ (None | Some(AcceptedIntent::Loss { .. })), Some(repair), Some(retired)) => {
            let replay = retired
                .removal_replay
                .as_ref()
                .context("missing pair removal replay")?;
            ensure!(
                status.service_endpoint.is_none()
                    && (!retired.vacated || retired.cleanup_started)
                    && retired.removal_epoch
                        == intent.is_none().then_some(expected.configuration_epoch)
                    && retired
                        .container_id
                        .as_ref()
                        .is_some_and(|id| !id.is_empty())
                    && (repair.successor.is_none() || (intent.is_none() && retired.vacated)),
                "restart requires verified pair termination before replacement binding"
            );
            reserved_successor.clone_from(&repair.successor);
            if let Some(AcceptedIntent::Loss {
                configuration_epoch,
                candidate_node_id,
            }) = intent
            {
                expected.configuration_epoch = *configuration_epoch;
                if let Some(candidate) = candidate_node_id {
                    expected.primary_node_id.clone_from(candidate);
                }
                expected
                    .members
                    .remove(&repair.node_id)
                    .context("missing lost pair")?;
            }
            let placement = config
                .nodes
                .iter()
                .find(|p| p.identity.id == repair.node_id)
                .context("missing removed placement")?;
            Some(kuberic_fm::RemovedPair {
                termination: kuberic_fm::PairTermination {
                    deployment: config.deployment.clone(),
                    partition: config.partition.clone(),
                    placement: placement.clone(),
                    configuration_epoch: repair.predecessor.configuration_epoch,
                    host_pid: replay.host_pid,
                    application_pid: replay.application_pid,
                },
                replication_endpoint: replay.replication_endpoint.clone(),
                service_endpoint: replay.service_endpoint.clone(),
            })
        }
        _ => anyhow::bail!("incomplete recovery lineage"),
    };
    let (pending_removal, pending_admission) = match projection.accepted {
        Some(AcceptedIntent::Loss { .. }) => (Some(Box::new(projection)), None),
        Some(AcceptedIntent::AdmitRepair { .. }) => (None, Some(Box::new(projection))),
        _ => (None, None),
    };
    let recovery = kuberic_fm::Recovery {
        launch_pending: status.pending_launch().is_some(),
        node_up_pending: status.pending_node_up().is_some(),
        reserved_successor,
        idle_retirement,
        pending_build,
        pending_removal,
        pending_admission,
        removed,
        expected,
        names: cohort
            .allocation
            .nodes
            .iter()
            .map(|node| node.pod_name.clone())
            .collect(),
    };
    recovery.validate(&config)?;
    validate_replacement_ids(&cohort)?;
    Ok(recovery)
}

fn validate_replacement_ids(cohort: &crate::FrozenCohort) -> Result<()> {
    let mut replacements: Vec<_> = cohort
        .bindings
        .iter()
        .map(|binding| &binding.pair)
        .filter(|pair| pair.node_instance > 1)
        .collect();
    replacements.sort_by_key(|pair| pair.replica.replica_id);
    let mut issued = cohort
        .allocation
        .nodes
        .iter()
        .map(|node| node.replica_id.max(1))
        .max()
        .context("missing original replica identities")?;
    // Each binding consumes one global replica ID and one local incarnation,
    // even if it failed as an Idle. Superseded IDs can leave gaps between slots.
    for pair in &replacements {
        issued = issued
            .checked_add(i64::try_from(pair.node_instance - 1)?)
            .context("repair identity overflow")?;
        ensure!(
            pair.replica.replica_id >= issued,
            "replacement predates its issued incarnations"
        );
    }
    ensure!(
        replacements
            .last()
            .is_none_or(|pair| pair.replica.replica_id == issued),
        "latest replacement differs from the allocation high-water mark"
    );
    Ok(())
}

pub fn successor_of(owner: &crate::NativeOwner, seed: &crate::FmAuthority) -> bool {
    seed.instance.checked_add(1) == Some(owner.instance)
        && seed.generation.checked_add(1) == Some(owner.generation)
}

/// Interpret one canonical parent revision without performing effects.
pub fn validate_authority(set: &KubericSet) -> Result<AuthorityProjection> {
    let status = set
        .status
        .as_ref()
        .context("missing native authority status")?;
    let allocation = status
        .allocation
        .as_ref()
        .context("native authority has no allocation")?;
    let authority = status
        .native_authority
        .as_ref()
        .context("unversioned native authority cannot be adopted or restored")?;
    if allocation.fm.discovery()?.is_none() {
        ensure!(
            status.bindings.is_none()
                && status.configuration_epoch.is_none()
                && status.primary_node_id.is_none()
                && status.teardown.is_none()
                && matches!(authority.accepted, Some(AcceptedNativeIntent::Bootstrap)),
            "unbound FM discovery cannot authorize native configuration or cleanup"
        );
    }
    ensure!(
        set.uid().as_deref() == Some(allocation.resource_uid.as_str())
            && set.name_any() == allocation.resource_name
            && set.namespace().as_deref() == Some(allocation.namespace.as_str())
            && set
                .resource_version()
                .is_some_and(|revision| !revision.is_empty()),
        "native authority changed its parent identity or revision"
    );
    let holder = uuid::Uuid::parse_str(&authority.owner.holder_id)?;
    ensure!(
        authority.schema_version == crate::NativeAuthority::VERSION
            && !holder.is_nil()
            && authority.owner.instance >= allocation.fm.instance
            && authority.owner.instance > 0
            && authority.owner.generation >= allocation.fm.generation
            && authority.owner.generation > 0,
        "incompatible native authority version or owner fence"
    );
    if let Some(cohort) = status.cohort() {
        cohort.fm_config()?;
        validate_pairs(status, &cohort, authority)?;
    } else {
        ensure!(
            matches!(authority.accepted, Some(AcceptedNativeIntent::Bootstrap))
                && authority.members.is_empty()
                && authority.repair.is_none(),
            "pair authority lost its bindings"
        );
    }
    ensure!(
        status.pair_retirement.is_none() || status.bindings.is_some(),
        "pair retirement has no versioned bindings"
    );
    ensure!(
        status.failed_replacement.is_none() || status.pair_retirement.is_some(),
        "failed replacement has no predecessor retirement"
    );
    ensure!(
        authority
            .repair
            .as_ref()
            .is_none_or(
                |r| (r.idle_removed.is_none() || status.failed_replacement.is_some())
                    && r.idle_ready_endpoint
                        .as_ref()
                        .is_none_or(|e| !e.is_empty() && r.idle_removed.is_some())
            ),
        "Idle removal lacks physical evidence or allocation authority"
    );
    let mut ids = std::collections::BTreeSet::new();
    ensure!(
        authority.members.iter().all(|(node, replica)| {
            allocation
                .nodes
                .iter()
                .any(|original| &original.node_id == node)
                && replica.replica_id >= 0
                && replica.replica_instance > 0
                && ids.insert(replica.replica_id)
        }),
        "native authority changed original member or replica identities"
    );
    let completed = match (status.configuration_epoch, &status.primary_node_id) {
        (None, None) => {
            ensure!(
                authority.members.is_empty(),
                "membership exists without completed configuration"
            );
            None
        }
        (Some(epoch), Some(primary)) => {
            ensure!(
                epoch >= 0x1_0000_0002
                    && (2..=3).contains(&authority.members.len())
                    && authority.members.contains_key(primary),
                "invalid completed native configuration"
            );
            Some(CompletedConfiguration {
                configuration_epoch: epoch,
                primary_node_id: primary.clone(),
                members: authority
                    .members
                    .iter()
                    .map(|(node, identity)| (node.clone(), identity.into()))
                    .collect(),
            })
        }
        _ => anyhow::bail!("partially written completed configuration"),
    };
    let accepted = match &authority.accepted {
        Some(AcceptedNativeIntent::Bootstrap) => {
            ensure!(
                completed.is_none() && authority.repair.is_none() && status.teardown.is_none(),
                "bootstrap intent contradicts completed membership or lifecycle"
            );
            ensure!(
                status.target_primary_node_id.as_ref().is_none_or(|target| {
                    allocation
                        .nodes
                        .get(1)
                        .is_some_and(|node| &node.node_id == target)
                }),
                "bootstrap cannot retarget its original Primary"
            );
            Some(AcceptedIntent::Bootstrap)
        }
        Some(AcceptedNativeIntent::Switchover) => {
            let completed = completed
                .as_ref()
                .context("handoff has no completed baseline")?;
            let swap = status
                .switchover
                .as_ref()
                .context("handoff has no frozen receipt")?;
            ensure!(
                completed.members.len() == 3
                    && authority.repair.is_none()
                    && status.teardown.is_none()
                    && !swap.completed
                    && swap.source_node_id == completed.primary_node_id
                    && swap.previous_configuration_epoch == completed.configuration_epoch
                    && swap.source_node_id != swap.target_node_id
                    && completed.members.contains_key(&swap.target_node_id)
                    && swap
                        .previous_configuration_epoch
                        .checked_add(PRIMARY_INCREMENT)
                        == Some(swap.configuration_epoch)
                    && status.target_primary_node_id.as_ref() == Some(&swap.target_node_id),
                "accepted handoff contradicts its exact baseline or target"
            );
            Some(AcceptedIntent::Switchover {
                source_node_id: swap.source_node_id.clone(),
                target_node_id: swap.target_node_id.clone(),
                previous_configuration_epoch: swap.previous_configuration_epoch,
                configuration_epoch: swap.configuration_epoch,
            })
        }
        Some(AcceptedNativeIntent::Loss {
            configuration_epoch,
            candidate_node_id,
        }) => {
            let completed = completed
                .as_ref()
                .context("loss has no completed baseline")?;
            let repair = authority
                .repair
                .as_ref()
                .context("loss has no retained predecessor")?;
            ensure!(
                completed.members.len() == 3
                    && repair.successor.is_none()
                    && completed
                        .members
                        .get(&repair.node_id)
                        .is_some_and(|identity| {
                            identity.replica_id == repair.predecessor.replica_id
                                && identity.replica_instance == repair.predecessor.replica_instance
                        })
                    && repair.predecessor.configuration_epoch == completed.configuration_epoch,
                "loss intent contradicts its completed predecessor"
            );
            if repair.node_id == completed.primary_node_id {
                let delta = configuration_epoch
                    .checked_sub(completed.configuration_epoch)
                    .context("loss epoch overflow")?;
                ensure!(
                    delta >= PRIMARY_INCREMENT
                        && delta % PRIMARY_INCREMENT == 0
                        && delta / PRIMARY_INCREMENT - 1 <= i64::try_from(allocation.nodes.len())?
                        && candidate_node_id.as_ref().is_some_and(|candidate| {
                            candidate != &repair.node_id
                                && completed.members.contains_key(candidate)
                        }),
                    "loss intent has an invalid epoch or native candidate"
                );
            } else {
                ensure!(
                    candidate_node_id.is_none()
                        && completed.configuration_epoch.checked_add(1)
                            == Some(*configuration_epoch)
                        && (completed.configuration_epoch & !0xffff_ffff)
                            == (configuration_epoch & !0xffff_ffff),
                    "Secondary loss changed Primary lineage"
                );
            }
            Some(AcceptedIntent::Loss {
                configuration_epoch: *configuration_epoch,
                candidate_node_id: candidate_node_id.clone(),
            })
        }
        Some(AcceptedNativeIntent::AdmitRepair {
            configuration_epoch,
        }) => {
            let completed = completed
                .as_ref()
                .context("repair admission has no completed baseline")?;
            let repair = authority
                .repair
                .as_ref()
                .context("repair admission has no lineage")?;
            ensure!(
                completed.members.len() == 2
                    && repair.successor.is_some()
                    && completed.configuration_epoch.checked_add(1) == Some(*configuration_epoch)
                    && (completed.configuration_epoch & !0xffff_ffff)
                        == (configuration_epoch & !0xffff_ffff),
                "repair admission lacks allocation or its same-Primary epoch"
            );
            Some(AcceptedIntent::AdmitRepair {
                configuration_epoch: *configuration_epoch,
            })
        }
        None => {
            ensure!(
                completed.is_some(),
                "missing bootstrap intent cannot authorize native work"
            );
            None
        }
    };
    let repair = authority
        .repair
        .as_ref()
        .map(|repair| -> Result<_> {
            let completed = completed
                .as_ref()
                .context("repair has no completed configuration")?;
            ensure!(
                allocation
                    .nodes
                    .iter()
                    .any(|node| node.node_id == repair.node_id)
                    && repair.predecessor.replica_id >= 0
                    && repair.predecessor.replica_instance > 0
                    && repair.predecessor.configuration_epoch > 0
                    && (status.teardown.is_none() || repair.successor.is_none()),
                "repair changed its original predecessor scope"
            );
            if !matches!(accepted, Some(AcceptedIntent::Loss { .. })) {
                ensure!(
                    completed.members.len() == 2
                        && !completed.members.contains_key(&repair.node_id)
                        && repair.predecessor.configuration_epoch < completed.configuration_epoch,
                    "repair predecessor is still admitted or has contradictory history"
                );
                let mut expected = kuberic_fm::next_replica_identity(
                    allocation
                        .nodes
                        .iter()
                        .map(|node| (node.replica_id, 1))
                        .chain(
                            completed
                                .members
                                .values()
                                .map(|identity| (identity.replica_id, identity.replica_instance)),
                        )
                        .chain(std::iter::once((
                            repair.predecessor.replica_id,
                            repair.predecessor.replica_instance,
                        ))),
                )?;
                if let Some(failed) = &status.failed_replacement {
                    let idle = &failed.binding.pair;
                    ensure!(
                        kuberic_fm::ReplicaIdentity::from(&idle.replica) == expected,
                        "failed Idle was not the first issued successor"
                    );
                    if failed.vacated && repair.successor.as_ref() != Some(&idle.replica) {
                        expected = kuberic_fm::next_replica_identity([(
                            expected.replica_id,
                            expected.replica_instance,
                        )])?;
                    }
                }
                ensure!(
                    repair.successor.as_ref().is_none_or(|successor| {
                        successor.replica_id == expected.replica_id
                            && successor.replica_instance == expected.replica_instance
                    }),
                    "repair discarded or reallocated its fresh successor"
                );
            }
            Ok(kuberic_fm::RepairIntent {
                idle_removed: repair.idle_removed,
                idle_ready_endpoint: repair.idle_ready_endpoint.clone(),
                node_id: repair.node_id.clone(),
                predecessor: kuberic_fm::PredecessorReplica {
                    identity: kuberic_fm::ReplicaIdentity {
                        replica_id: repair.predecessor.replica_id,
                        replica_instance: repair.predecessor.replica_instance,
                    },
                    configuration_epoch: repair.predecessor.configuration_epoch,
                },
                successor: repair.successor.as_ref().map(Into::into),
                predecessor_deleted: false,
            })
        })
        .transpose()?;
    if let Some(completed) = &completed {
        ensure!(
            completed.members.len() == 3 || repair.is_some(),
            "reduced completed membership lost its repair authority"
        );
        if let Some(target) = &status.target_primary_node_id {
            ensure!(
                completed.members.contains_key(target)
                    && (target == &completed.primary_node_id
                        || matches!(accepted, Some(AcceptedIntent::Switchover { .. }))
                        || (accepted.is_none()
                            && repair.is_none()
                            && completed.members.len() == 3)),
                "requested target cannot queue or retarget accepted native work"
            );
        }
    }
    if let Some(swap) = &status.switchover {
        let completed = completed
            .as_ref()
            .context("handoff receipt exists before native admission")?;
        if swap.completed {
            ensure!(
                swap.previous_configuration_epoch
                    .checked_add(PRIMARY_INCREMENT)
                    == Some(swap.configuration_epoch)
                    && completed.configuration_epoch >= swap.configuration_epoch
                    && (completed.configuration_epoch != swap.configuration_epoch
                        || completed.primary_node_id == swap.target_node_id),
                "completed handoff receipt contradicts canonical membership"
            );
        } else {
            ensure!(
                matches!(accepted, Some(AcceptedIntent::Switchover { .. })),
                "incomplete handoff receipt lost accepted intent"
            );
        }
    }
    if let Some(teardown) = &status.teardown {
        let retired = status
            .pair_retirement
            .as_ref()
            .is_some_and(|r| r.vacated && r.removal_epoch.is_some());
        ensure!(
            status.cohort().as_ref() == Some(&teardown.cohort)
                && completed
                    .as_ref()
                    .is_some_and(|completed| completed.members.len() == if retired { 2 } else { 3 })
                && accepted.is_none() && (repair.is_none() || retired),
            "teardown changed frozen membership or overlapped native intent"
        );
    }

    Ok(AuthorityProjection {
        completed,
        accepted,
        repair,
    })
}

fn validate_pairs(
    status: &crate::KubericSetStatus,
    cohort: &crate::FrozenCohort,
    authority: &crate::NativeAuthority,
) -> Result<()> {
    let mut uids = std::collections::BTreeSet::new();
    for (slot, binding) in cohort.allocation.nodes.iter().zip(&cohort.bindings) {
        let pair = &binding.pair;
        ensure!(
            crate::component(&binding.pod_uid)
                && crate::component(&binding.config_map_uid)
                && uids.insert(&binding.pod_uid)
                && uids.insert(&binding.config_map_uid)
                && (pair.node_instance > 1
                    || (pair.replica.replica_id == slot.replica_id
                        && pair.replica.replica_instance == 1))
                && authority
                    .members
                    .get(&slot.node_id)
                    .is_none_or(|member| *member == pair.replica),
            "pair binding differs from admitted replica or Pod identity"
        );
    }
    let (retired, repair) = match (&status.pair_retirement, &authority.repair) {
        (None, None) => return Ok(()),
        (Some(retired), Some(repair)) => (retired, repair),
        _ => anyhow::bail!("pair repair lost its termination evidence"),
    };
    let node = cohort
        .allocation
        .nodes
        .iter()
        .position(|slot| slot.node_id == retired.node_id)
        .context("foreign retired slot")?;
    let old = &retired.predecessor.pair;
    let current = &cohort.bindings[node];
    let mut previous = old;
    if let Some(failed) = &status.failed_replacement {
        let retry = repair.idle_removed.is_some();
        let rebound = current != &failed.binding;
        let idle = &failed.binding.pair;
        let successor = successor_of(&authority.owner, &cohort.allocation.fm);
        let retained = successor && !failed.vacated && !rebound;
        let recovering = successor
            && matches!(
                status.phase,
                crate::ControllerPhase::Configuring | crate::ControllerPhase::Recovering
            );
        let original_owner = authority.owner.instance == cohort.allocation.fm.instance
            && authority.owner.generation == cohort.allocation.fm.generation;
        let retirement_owner = original_owner
            || recovering
            || (retained && status.phase == crate::ControllerPhase::Blocked)
            || (successor && repair.idle_removed == Some(true));
        ensure!(
            (status.phase == crate::ControllerPhase::Blocked
                || (retry && (status.phase == crate::ControllerPhase::Restoring || recovering)))
                && status.service_endpoint.is_none()
                && status.teardown.is_none()
                && (authority.accepted.is_none()
                    || (rebound
                        && matches!(
                            authority.accepted,
                            Some(AcceptedNativeIntent::AdmitRepair { .. })
                        )))
                && (!retry
                    || (old.node_instance == 1 && idle.node_instance == 2 && retirement_owner))
                && (!failed.cleanup_started || repair.idle_removed == Some(true))
                && (!failed.vacated || failed.cleanup_started)
                && (!rebound || failed.vacated)
                && repair.successor.is_some()
                && failed.binding.control_port == retired.predecessor.control_port
                && failed.binding.pod_uid != retired.predecessor.pod_uid
                && failed.binding.config_map_uid != retired.predecessor.config_map_uid
                && crate::component(&failed.binding.pod_uid)
                && crate::component(&failed.binding.config_map_uid)
                && failed.binding.ip.parse::<std::net::Ipv4Addr>().is_ok()
                && current != &retired.predecessor
                && retired.removal_epoch == Some(failed.removal_epoch)
                && !failed.container_id.is_empty()
                && retired
                    .container_id
                    .as_ref()
                    .is_some_and(|id| !id.is_empty() && id != &failed.container_id)
                && failed.host_pid > 1
                && failed.application_pid > 1
                && failed.host_pid != failed.application_pid,
            "invalid failed Idle retirement or successor authority"
        );
        if rebound {
            ensure!(
                !uids.contains(&failed.binding.pod_uid)
                    && !uids.contains(&failed.binding.config_map_uid),
                "reused failed Idle resources"
            );
            previous = idle;
        }
    }
    let loss = matches!(authority.accepted, Some(AcceptedNativeIntent::Loss { .. }));
    if retired.launch_pending || retired.node_up_pending {
        ensure!(
            retired.launch_pending != retired.node_up_pending
                && retired.cleanup_started
                && retired.vacated
                && status.vacated_binding().is_some_and(|old| old != current)
                && authority.accepted.is_none()
                && repair.successor.as_ref() == Some(&current.pair.replica)
                && status.service_endpoint.is_none()
                && status.teardown.is_none(),
            "pending launch requires an unrouted, bound replacement"
        );
    }
    if loss || retired.cleanup_started {
        ensure!(
            !retired.cleanup_started || (!loss && retired.removal_replay.is_some()),
            "voter cleanup before verified removal"
        );
        if let Some(replay) = &retired.removal_replay {
            ensure!(
                retired
                    .container_id
                    .as_ref()
                    .is_some_and(|id| !id.is_empty())
                    && (!loss
                        || replay.service_endpoint.is_some()
                            == (status.primary_node_id.as_ref() == Some(&repair.node_id)))
                    && replay
                        .service_endpoint
                        .as_ref()
                        .is_none_or(|e| !e.is_empty())
                    && !replay.replication_endpoint.is_empty()
                    && replay.host_pid > 1
                    && replay.application_pid > 1
                    && replay.host_pid != replay.application_pid,
                "invalid voter removal evidence"
            );
        }
    }
    ensure!(
        retired.node_id == repair.node_id
            && old.replica.replica_id == repair.predecessor.replica_id
            && old.replica.replica_instance == repair.predecessor.replica_instance
            && if loss {
                retired.removal_epoch.is_none() && !retired.vacated
            } else {
                retired.removal_epoch.is_some()
                    && retired.removal_epoch == status.configuration_epoch
            },
        "invalid abnormal retirement lineage"
    );
    if current != &retired.predecessor {
        let new = &current.pair;
        ensure!(
            retired.vacated
                && current.pod_uid != retired.predecessor.pod_uid
                && current.config_map_uid != retired.predecessor.config_map_uid
                && current.control_port == retired.predecessor.control_port
                && previous.node_instance.checked_add(1) == Some(new.node_instance)
                && (repair.successor.as_ref() == Some(&new.replica)
                    || status
                        .failed_replacement
                        .as_ref()
                        .is_some_and(|failed| failed.vacated && current == &failed.binding)),
            "invalid replacement binding"
        );
    } else {
        ensure!(
            !matches!(
                authority.accepted,
                Some(AcceptedNativeIntent::AdmitRepair { .. })
            ),
            "admission before replacement binding"
        );
    }
    Ok(())
}
