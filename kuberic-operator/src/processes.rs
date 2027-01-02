use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use k8s_openapi::api::core::v1::Pod;
use kube::{Api, Client, ResourceExt};
use tokio::sync::Mutex;

use crate::{
    node::Report, resources, Allocation, BackendAdmission, CleanupState, FrozenCohort, NodeCleanup,
    PairExit, ProcessApi, ProcessObservation,
};

pub const FINALIZER: &str = "operator.kuberic.io/cleanup-report";

pub struct PodProcesses {
    admission: BackendAdmission,
    pods: Api<Pod>,
    cohort: Mutex<Option<FrozenCohort>>,
    reports: Mutex<BTreeMap<String, Report>>,
    pairs: Mutex<PairTracker>,
}

#[derive(Default)]
struct PairTracker {
    running: BTreeMap<String, String>,
    exit: Option<PairExit>,
}

impl PairTracker {
    fn observe(
        &mut self,
        pod: &Pod,
        cohort: &FrozenCohort,
        index: usize,
        allow_cleanup: bool,
    ) -> Result<bool> {
        let uid = &cohort.bindings[index].pod_uid;
        let spec = pod.spec.as_ref().context("missing pair Pod spec")?;
        ensure!(
            pod.uid().as_ref() == Some(uid)
                && spec.restart_policy.as_deref() == Some("Never")
                && spec.host_pid != Some(true)
                && spec.share_process_namespace != Some(true)
                && spec.containers.len() == 1
                && spec.containers[0].name == "node",
            "pair requires an isolated, non-restarting container"
        );
        let Some(containers) = pod
            .status
            .as_ref()
            .and_then(|s| s.container_statuses.as_ref())
        else {
            return Ok(false);
        };
        ensure!(
            containers.len() == 1 && containers[0].name == "node",
            "unexpected pair containers"
        );
        let container = &containers[0];
        ensure!(
            container.restart_count == 0
                && container
                    .last_state
                    .as_ref()
                    .is_none_or(|s| s.terminated.is_none()),
            "pair container lifetime changed"
        );
        let Some(state) = &container.state else {
            return Ok(false);
        };
        if state.running.is_none() && state.terminated.is_none() {
            return Ok(false);
        }
        let id = container
            .container_id
            .as_ref()
            .filter(|id| !id.is_empty())
            .context("unidentified container")?;
        if state.running.is_some() {
            ensure!(
                state.terminated.is_none()
                    && self
                        .running
                        .entry(uid.clone())
                        .or_insert_with(|| id.clone())
                        == id,
                "pair container identity changed"
            );
            return Ok(false);
        }
        let terminated = state
            .terminated
            .as_ref()
            .context("missing termination state")?;
        ensure!(
            self.running.get(uid) == Some(id)
                && terminated.container_id.as_ref() == Some(id)
                && terminated.finished_at.is_some(),
            "termination does not match observed running container"
        );
        if terminated.exit_code == 0 {
            return Ok(false);
        }
        ensure!(
            ((pod.metadata.deletion_timestamp.is_none()
                && pod.finalizers().iter().any(|f| f == FINALIZER))
                || (allow_cleanup && pod.metadata.deletion_timestamp.is_some()))
                && terminated.exit_code == 1
                && terminated.signal.unwrap_or(0) == 0,
            "unverified abnormal container termination"
        );
        let crash: crate::node::PairCrash = serde_json::from_str(
            terminated
                .message
                .as_deref()
                .context("missing supervisor crash report")?,
        )?;
        ensure!(
            crash.resource_uid == cohort.allocation.resource_uid
                && crash.pod_uid == *uid
                && crash.deployment == cohort.allocation.deployment
                && crash.placement == cohort.fm_config()?.nodes[index]
                && crash.host_pid > 1
                && crash.application_pid > 1
                && crash.host_pid != crash.application_pid,
            "foreign pair crash report"
        );
        let proof = PairExit {
            pod_uid: uid.clone(),
            placement: crash.placement,
            container_id: Some(id.clone()),
            host_pid: crash.host_pid,
            application_pid: crash.application_pid,
        };
        ensure!(
            self.exit.as_ref().is_none_or(|old| old == &proof),
            "another pair failed during recovery"
        );
        self.exit = Some(proof);
        Ok(true)
    }
}

impl PodProcesses {
    /// Only the committed exit, native removal and cleanup intent together survive
    /// deletion of the failed Pod. Absence is not termination evidence.
    pub(crate) fn cleanup_exit(status: &crate::KubericSetStatus) -> Result<PairExit> {
        let binding = status.cleanup_binding().context("missing cleanup intent")?;
        let cohort = status.cohort().context("missing cleanup bindings")?;
        let index = cohort
            .bindings
            .iter()
            .position(|b| b == binding)
            .context("retired pair was already rebound")?;
        let authority = status
            .native_authority
            .as_ref()
            .context("missing cleanup authority")?;
        let repair = authority.repair.as_ref().context("missing repair")?;
        let (container_id, host_pid, application_pid, epoch) =
            if let Some(failed) = &status.failed_replacement {
                ensure!(
                    repair.idle_removed == Some(true),
                    "unconfirmed Idle cleanup"
                );
                (
                    &failed.container_id,
                    failed.host_pid,
                    failed.application_pid,
                    failed.removal_epoch,
                )
            } else {
                let retired = status
                    .pair_retirement
                    .as_ref()
                    .context("missing retirement")?;
                let replay = retired
                    .removal_replay
                    .as_ref()
                    .context("missing voter removal")?;
                ensure!(
                    repair.successor.is_none() || retired.vacated,
                    "replacement before vacancy"
                );
                (
                    retired
                        .container_id
                        .as_ref()
                        .context("missing voter container")?,
                    replay.host_pid,
                    replay.application_pid,
                    retired
                        .removal_epoch
                        .context("voter removal not committed")?,
                )
            };
        ensure!(
            repair.node_id == cohort.allocation.nodes[index].node_id
                && status.configuration_epoch == Some(epoch)
                && authority.accepted.is_none()
                && authority.members.len() == 2
                && !authority.members.contains_key(&repair.node_id)
                && !container_id.is_empty(),
            "unconfirmed pair cleanup"
        );
        Ok(PairExit {
            pod_uid: binding.pod_uid.clone(),
            placement: cohort.fm_config()?.nodes[index].clone(),
            container_id: Some(container_id.clone()),
            host_pid,
            application_pid,
        })
    }

    pub fn new(client: Client, namespace: &str) -> Self {
        Self {
            admission: BackendAdmission::default(),
            pods: Api::namespaced(client, namespace),
            cohort: Mutex::new(None),
            reports: Mutex::new(BTreeMap::new()),
            pairs: Mutex::default(),
        }
    }

    fn retained_container(status: &crate::KubericSetStatus) -> Result<(&crate::Binding, &str)> {
        if let Some(failed) = &status.failed_replacement {
            ensure!(!failed.vacated, "failed Idle already vacated");
            return Ok((&failed.binding, &failed.container_id));
        }
        let retired = status
            .pair_retirement
            .as_ref()
            .context("missing retirement")?;
        ensure!(!retired.vacated, "predecessor already vacated");
        Ok((
            &retired.predecessor,
            retired
                .container_id
                .as_deref()
                .context("missing retained container")?,
        ))
    }

    pub(crate) fn retain_container(&mut self, status: &crate::KubericSetStatus) -> Result<()> {
        if status.cleanup_binding().is_some() {
            self.pairs.get_mut().exit = Some(Self::cleanup_exit(status)?);
            return Ok(());
        }
        let (binding, id) = Self::retained_container(status)?;
        self.pairs
            .get_mut()
            .running
            .insert(binding.pod_uid.clone(), id.into());
        Ok(())
    }

    pub async fn reports(&self, cohort: &FrozenCohort) -> Result<BTreeMap<String, Report>> {
        self.admission.require(&cohort.allocation).await?;
        ensure!(
            self.cohort.lock().await.as_ref() == Some(cohort),
            "cleanup report cohort changed"
        );
        let exit = self.pair_exit().await?;
        let reports = self.reports.lock().await;
        ensure!(
            reports.len() + usize::from(exit.is_some()) == cohort.bindings.len(),
            "missing original physical cleanup reports"
        );
        for binding in &cohort.bindings {
            if exit.as_ref().is_some_and(|e| e.pod_uid == binding.pod_uid) {
                continue;
            }
            reports
                .get(&binding.pod_uid)
                .context("missing Pod cleanup report")?
                .receipt()?;
        }
        Ok(reports.clone())
    }

    /// The previous owner committed the ID it observed running. Recheck the
    /// actual terminated container and supervisor report, not just cached exit.
    pub(crate) fn confirmed_removal(
        pod: &Pod,
        cohort: &FrozenCohort,
        status: &crate::KubericSetStatus,
        termination: &kuberic_fm::PairTermination,
    ) -> Result<PairExit> {
        let (binding, id) = Self::retained_container(status)?;
        let index = cohort
            .bindings
            .iter()
            .position(|b| b == binding)
            .context("missing retained Pod binding")?;
        let exit = Self::confirmed_exit(pod, cohort, index, id, false)?;
        ensure!(
            exit.placement == termination.placement
                && exit.host_pid == termination.host_pid
                && exit.application_pid == termination.application_pid,
            "retained supervisor evidence changed"
        );
        Ok(exit)
    }

    pub(crate) fn confirmed_exit(
        pod: &Pod,
        cohort: &FrozenCohort,
        index: usize,
        container_id: &str,
        allow_cleanup: bool,
    ) -> Result<PairExit> {
        let mut tracker = PairTracker::default();
        tracker
            .running
            .insert(cohort.bindings[index].pod_uid.clone(), container_id.into());
        ensure!(
            pod.status
                .as_ref()
                .is_some_and(|s| s.phase.as_deref() == Some("Failed"))
                && tracker.observe(pod, cohort, index, allow_cleanup)?,
            "pair is not verifiably terminated"
        );
        tracker.exit.context("missing retained exit")
    }

    pub async fn verify_complete(&self, cohort: &FrozenCohort) -> Result<()> {
        let reports = self.reports(cohort).await?;
        println!(
            "{}",
            serde_json::json!({"event": "physical_cleanup", "reports": reports})
        );
        Ok(())
    }
}

#[async_trait]
impl ProcessApi for PodProcesses {
    async fn pair_exit(&self) -> Result<Option<PairExit>> {
        Ok(self.pairs.lock().await.exit.clone())
    }

    async fn bind_pair(
        &self,
        cohort: &FrozenCohort,
        assignment: &kuberic_fm::PairReplacement,
    ) -> Result<()> {
        let mut active = self.cohort.lock().await;
        let old = active.as_ref().context("missing current cohort")?;
        crate::pairs::validate_rebind(old, cohort, assignment)?;
        if old == cohort {
            return Ok(());
        }
        let mut pairs = self.pairs.lock().await;
        let exit = pairs
            .exit
            .as_ref()
            .context("missing terminated container")?;
        let index = old
            .fm_config()?
            .nodes
            .iter()
            .position(|p| *p == assignment.predecessor.placement)
            .context("missing predecessor placement")?;
        ensure!(
            exit.pod_uid == old.bindings[index].pod_uid
                && exit.placement == assignment.predecessor.placement
                && exit.host_pid == assignment.predecessor.host_pid
                && exit.application_pid == assignment.predecessor.application_pid,
            "pair assignment changed termination proof"
        );
        pairs.running.remove(&old.bindings[index].pod_uid);
        pairs.exit = None;
        *active = Some(cohort.clone());
        Ok(())
    }

    async fn reserve(&self, allocation: &Allocation) -> Result<()> {
        self.admission.reserve(allocation).await
    }

    async fn allocation(&self) -> Result<Option<Allocation>> {
        Ok(self.admission.allocation().await)
    }

    async fn observe(&self, cohort: &FrozenCohort) -> Result<Option<ProcessObservation>> {
        if !self
            .admission
            .allocation()
            .await
            .as_ref()
            .is_some_and(|reserved| cohort.allocation.matches_reservation(reserved))
        {
            return Ok(None);
        }
        let mut original = self.cohort.lock().await;
        if let Some(original) = original.as_ref() {
            if original != cohort {
                return Ok(Some(ProcessObservation {
                    cohort: original.clone(),
                    nodes: original
                        .bindings
                        .iter()
                        .map(|binding| NodeCleanup {
                            pod_uid: binding.pod_uid.clone(),
                            outcome: CleanupState::Failed("original cleanup cohort changed".into()),
                        })
                        .collect(),
                }));
            }
        } else {
            ensure!(
                cohort.bindings.len() == 3 && cohort.allocation.nodes.len() == 3,
                "cannot observe an incomplete original cohort"
            );
            *original = Some(cohort.clone());
        }
        drop(original);
        let mut reports = self.reports.lock().await;
        let mut nodes = Vec::new();
        for (index, (node, binding)) in cohort
            .allocation
            .nodes
            .iter()
            .zip(&cohort.bindings)
            .enumerate()
        {
            if self
                .pair_exit()
                .await?
                .is_some_and(|e| e.pod_uid == binding.pod_uid)
            {
                nodes.push(NodeCleanup {
                    pod_uid: binding.pod_uid.clone(),
                    outcome: CleanupState::Pending,
                });
                continue;
            }
            let pod = self.pods.get_opt(&node.pod_name).await?;
            let outcome = match pod {
                Some(pod) => {
                    let owned = pod
                        .metadata
                        .owner_references
                        .as_ref()
                        .is_some_and(|owners| {
                            owners
                                .iter()
                                .filter(|owner| owner.controller == Some(true))
                                .count()
                                == 1
                                && owners.iter().any(|owner| {
                                    owner.controller == Some(true)
                                        && owner.uid == cohort.allocation.resource_uid
                                        && owner.name == cohort.allocation.resource_name
                                        && owner.kind == "KubericSet"
                                        && owner.api_version == "operator.kuberic.io/v1alpha2"
                                })
                        });
                    if pod.uid().as_deref() != Some(&binding.pod_uid)
                        || !owned
                        || pod.labels().get(resources::SET_UID)
                            != Some(&cohort.allocation.resource_uid)
                        || pod.labels().get(resources::DEPLOYMENT)
                            != Some(&cohort.allocation.deployment)
                    {
                        nodes.push(NodeCleanup {
                            pod_uid: binding.pod_uid.clone(),
                            outcome: CleanupState::Failed(
                                "cleanup cannot adopt a replacement or foreign Pod".into(),
                            ),
                        });
                        continue;
                    }
                    match self.pairs.lock().await.observe(&pod, cohort, index, false) {
                        Ok(false) => {}
                        result => {
                            nodes.push(NodeCleanup {
                                pod_uid: binding.pod_uid.clone(),
                                outcome: match result {
                                    Ok(_) => CleanupState::Pending,
                                    Err(error) => CleanupState::Failed(format!("{error:#}")),
                                },
                            });
                            continue;
                        }
                    }
                    let container = pod
                        .status
                        .as_ref()
                        .and_then(|status| status.container_statuses.as_ref())
                        .and_then(|containers| {
                            containers.iter().find(|container| container.name == "node")
                        });
                    if container.is_some_and(|container| container.restart_count != 0) {
                        nodes.push(NodeCleanup {
                            pod_uid: binding.pod_uid.clone(),
                            outcome: CleanupState::Failed(
                                "original node container restarted".into(),
                            ),
                        });
                        continue;
                    }
                    let terminated = container
                        .and_then(|container| container.state.as_ref())
                        .and_then(|state| state.terminated.as_ref());
                    if let Some(terminated) = terminated {
                        let report = validate_report(
                            cohort,
                            &binding.pod_uid,
                            &node.node_id,
                            terminated.exit_code,
                            terminated.signal,
                            terminated.message.as_deref(),
                        );
                        let report = match report {
                            Ok(report) => report,
                            Err(error) => {
                                nodes.push(NodeCleanup {
                                    pod_uid: binding.pod_uid.clone(),
                                    outcome: CleanupState::Failed(format!("{error:#}")),
                                });
                                continue;
                            }
                        };
                        reports.insert(binding.pod_uid.clone(), report);
                    }
                    let complete = reports.get(&binding.pod_uid);
                    let held = pod.finalizers().iter().any(|value| value == FINALIZER);
                    if complete.is_none() && !held && pod.metadata.deletion_timestamp.is_some() {
                        nodes.push(NodeCleanup {
                            pod_uid: binding.pod_uid.clone(),
                            outcome: CleanupState::Failed(
                                "Pod deletion began without retained cleanup evidence".into(),
                            ),
                        });
                        continue;
                    }
                    match complete {
                        Some(report) => CleanupState::Complete(report.receipt()?),
                        None => CleanupState::Pending,
                    }
                }
                None => match reports.get(&binding.pod_uid) {
                    Some(report) => CleanupState::Complete(report.receipt()?),
                    None => CleanupState::Failed(
                        "original Pod disappeared without a physical cleanup report".into(),
                    ),
                },
            };
            nodes.push(NodeCleanup {
                pod_uid: binding.pod_uid.clone(),
                outcome,
            });
        }
        Ok(Some(ProcessObservation {
            cohort: cohort.clone(),
            nodes,
        }))
    }
}

fn validate_report(
    cohort: &FrozenCohort,
    uid: &str,
    node_id: &str,
    exit_code: i32,
    signal: Option<i32>,
    message: Option<&str>,
) -> Result<Report> {
    ensure!(
        exit_code == 0 && signal.is_none_or(|value| value == 0),
        "original node container failed or was killed: exit={exit_code}, signal={signal:?}, message={message:?}"
    );
    let report: Report =
        serde_json::from_str(message.context("node exited without a cleanup report")?)?;
    ensure!(
        report.resource_uid == cohort.allocation.resource_uid
            && report.deployment == cohort.allocation.deployment
            && report.pod_uid == uid
            && report.node_id == node_id,
        "cleanup report changed original deployment, Pod UID or native identity"
    );
    report.receipt()?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn removed_set(victim: usize) -> crate::KubericSet {
        let mut set: crate::KubericSet =
            serde_json::from_str(include_str!("../examples/kubericset.json")).unwrap();
        set.metadata.uid = Some("set-uid".into());
        set.metadata.generation = Some(1);
        set.metadata.resource_version = Some("10".into());
        let settings = crate::Settings {
            namespace: set.namespace().unwrap(),
            fm: crate::FmAuthority {
                id: "f".into(),
                instance: 1,
                address: None,
                service_uid: None,
                generation: 1,
            },
            node_port: 19002,
            teardown_timeout_ms: 10_000,
        };
        let mut allocation = crate::plan::new_allocation(&set, &settings).unwrap();
        allocation.fm.address = Some("10.0.0.1:19000".into());
        allocation.fm.service_uid = Some("service".into());
        let cohort = FrozenCohort {
            bindings: (0..3)
                .map(|i| crate::Binding {
                    pod_uid: format!("pod-{i}"),
                    config_map_uid: format!("map-{i}"),
                    ip: format!("10.0.1.{}", i + 1),
                    control_port: settings.node_port,
                    pair: crate::pairs::initial(&allocation, i),
                })
                .collect(),
            allocation,
        };
        let retired = crate::PairRetirement {
            launch_pending: false,
            node_up_pending: false,
            cleanup_started: false,
            node_id: cohort.allocation.nodes[victim].node_id.clone(),
            container_id: Some("containerd://original".into()),
            predecessor: cohort.bindings[victim].clone(),
            removal_epoch: Some(if victim == 1 {
                0x2_0000_0003
            } else {
                0x1_0000_0003
            }),
            removal_replay: Some(kuberic_api::RemovalReplay {
                service_endpoint: (victim == 1).then(|| "old-primary".to_string()),
                host_pid: 19,
                application_pid: 23,
                replication_endpoint: "old".into(),
            }),
            vacated: false,
        };
        let mut native =
            crate::NativeAuthority::initial(uuid::Uuid::new_v4().to_string(), &cohort.allocation);
        native.accepted = None;
        for i in (0..3).filter(|i| *i != victim) {
            native.members.insert(
                cohort.allocation.nodes[i].node_id.clone(),
                cohort.bindings[i].pair.replica.clone(),
            );
        }
        native.repair = Some(crate::NativeRepairIntent {
            idle_removed: None,
            idle_ready_endpoint: None,
            node_id: retired.node_id.clone(),
            predecessor: crate::NativePredecessor {
                replica_id: cohort.allocation.nodes[victim].replica_id,
                replica_instance: 1,
                configuration_epoch: 0x1_0000_0002,
            },
            successor: None,
        });
        let primary = cohort.allocation.nodes[if victim == 1 { 0 } else { 1 }]
            .node_id
            .clone();
        set.status = Some(crate::KubericSetStatus {
            phase: crate::ControllerPhase::Restoring,
            configuration_epoch: retired.removal_epoch,
            primary_node_id: Some(primary.clone()),
            target_primary_node_id: Some(primary),
            allocation: Some(cohort.allocation),
            bindings: Some(cohort.bindings),
            pair_retirement: Some(Box::new(retired)),
            native_authority: Some(native),
            ..Default::default()
        });
        set
    }

    fn bound_replacement(victim: usize) -> crate::KubericSet {
        let mut set = removed_set(victim);
        let status = set.status.as_mut().unwrap();
        status.pair_retirement.as_mut().unwrap().vacated = true;
        let successor = crate::NativeReplicaIdentity {
            replica_id: 31,
            replica_instance: 31,
        };
        let binding = &mut status.bindings.as_mut().unwrap()[victim];
        binding.pod_uid = "new-pod".into();
        binding.config_map_uid = "new-map".into();
        binding.ip = "10.0.1.4".into();
        binding.pair = crate::PairIdentity {
            node_instance: 2,
            replica: successor.clone(),
        };
        let native = status.native_authority.as_mut().unwrap();
        native.repair.as_mut().unwrap().successor = Some(successor);
        set
    }

    #[test]
    fn healthy_restart_checks_issued_ids_even_when_older_bindings_are_gone() {
        let mut set = bound_replacement(0);
        let status = set.status.as_mut().unwrap();
        status.phase = crate::ControllerPhase::Serving;
        status.pair_retirement = None;
        status.configuration_epoch = Some(0x1_0000_0008);
        let native = status.native_authority.as_mut().unwrap();
        native.repair = None;
        // Secondary repairs at slots 0, 2, 0. The last admission superseded ID 31.
        for (slot, instance, id) in [(0, 3, 33), (2, 2, 32)] {
            let binding = &mut status.bindings.as_mut().unwrap()[slot];
            binding.pair.node_instance = instance;
            binding.pair.replica.replica_id = id;
            binding.pair.replica.replica_instance = id;
            native.members.insert(
                status.allocation.as_ref().unwrap().nodes[slot]
                    .node_id
                    .clone(),
                binding.pair.replica.clone(),
            );
        }
        kuberic_api::healthy_recovery(&set).unwrap();
        for fault in 0..6 {
            let mut changed = set.clone();
            let status = changed.status.as_mut().unwrap();
            let bindings = status.bindings.as_mut().unwrap();
            match fault {
                0 => status.configuration_epoch = Some(0x1_0000_000a),
                1 => status.configuration_epoch = Some(0x1_0000_0007),
                2 => bindings[0].pair.node_instance = u64::MAX,
                3 => bindings[0].pair.node_instance = 2,
                4 => bindings[0].pair.replica.replica_instance = 31,
                _ => {
                    let pair = &mut bindings[0].pair;
                    pair.replica.replica_id = 34;
                    pair.replica.replica_instance = 34;
                    let node = &status.allocation.as_ref().unwrap().nodes[0].node_id;
                    status
                        .native_authority
                        .as_mut()
                        .unwrap()
                        .members
                        .insert(node.clone(), pair.replica.clone());
                }
            }
            assert!(
                kuberic_api::healthy_recovery(&changed).is_err(),
                "fault {fault}"
            );
        }
    }

    fn retiring_set(victim: usize) -> crate::KubericSet {
        let mut set = bound_replacement(victim);
        let status = set.status.as_mut().unwrap();
        let native = status.native_authority.as_mut().unwrap();
        native.repair.as_mut().unwrap().idle_removed = Some(false);
        status.failed_replacement = Some(Box::new(kuberic_api::FailedReplacement {
            cleanup_started: false,
            vacated: false,
            binding: status.bindings.as_ref().unwrap()[victim].clone(),
            removal_epoch: status.configuration_epoch.unwrap(),
            container_id: "containerd://idle".into(),
            host_pid: 20,
            application_pid: 24,
        }));
        set
    }

    #[test]
    fn interrupted_cleanup_requires_intent_and_checks_every_remaining_resource() {
        let mut set = retiring_set(0);
        let status = set.status.as_mut().unwrap();
        status.failed_replacement.as_mut().unwrap().cleanup_started = true;
        assert!(kuberic_api::restart_recovery(&set).is_err());
        let status = set.status.as_mut().unwrap();
        status
            .native_authority
            .as_mut()
            .unwrap()
            .repair
            .as_mut()
            .unwrap()
            .idle_removed = Some(true);
        check_interrupted_cleanup(&set);
        let failed = set
            .status
            .as_mut()
            .unwrap()
            .failed_replacement
            .as_mut()
            .unwrap();
        failed.cleanup_started = false;
        assert!(PodProcesses::cleanup_exit(set.status.as_ref().unwrap()).is_err());
        set.status
            .as_mut()
            .unwrap()
            .failed_replacement
            .as_mut()
            .unwrap()
            .vacated = true;
        assert!(kuberic_api::restart_recovery(&set).is_err());

        let mut set = removed_set(0);
        assert!(PodProcesses::cleanup_exit(set.status.as_ref().unwrap()).is_err());
        set.status
            .as_mut()
            .unwrap()
            .pair_retirement
            .as_mut()
            .unwrap()
            .cleanup_started = true;
        check_interrupted_cleanup(&set);
        set.status
            .as_mut()
            .unwrap()
            .pair_retirement
            .as_mut()
            .unwrap()
            .vacated = true;
        let recovery = kuberic_api::restart_recovery(&set).unwrap();
        assert!(recovery.removed.is_some() && recovery.pending_removal.is_none());
        let status = set.status.as_mut().unwrap();
        status.pair_retirement.as_mut().unwrap().removal_epoch = None;
        assert!(PodProcesses::cleanup_exit(status).is_err());
        assert!(kuberic_api::restart_recovery(&set).is_err());
    }

    fn check_interrupted_cleanup(set: &crate::KubericSet) {
        let status = set.status.as_ref().unwrap();
        let cohort = status.cohort().unwrap();
        let binding = &cohort.bindings[0];
        let exit = PodProcesses::cleanup_exit(status).unwrap();
        let mut map = resources::config_map(set, &cohort.allocation, 0).unwrap();
        map.metadata.uid = Some(binding.config_map_uid.clone());
        map.immutable = Some(true);
        map.data.as_mut().unwrap().insert(
            "node.json".into(),
            serde_json::to_string(&resources::runner_config(&cohort, 0).unwrap()).unwrap(),
        );
        let mut pod = resources::pod(set, &cohort.allocation, 0).unwrap();
        pod.metadata.uid = Some(binding.pod_uid.clone());
        pod.labels_mut()
            .insert(resources::POD_UID.into(), binding.pod_uid.clone());
        pod.metadata.deletion_timestamp =
            Some(serde_json::from_str("\"2026-01-01T00:00:01Z\"").unwrap());
        pod.metadata.finalizers = Some(vec![FINALIZER.into()]);
        let report = serde_json::json!({
            "resource_uid": cohort.allocation.resource_uid, "pod_uid":binding.pod_uid,
            "deployment":cohort.allocation.deployment, "placement":exit.placement,
            "host_pid":exit.host_pid, "application_pid":exit.application_pid,
        });
        pod.status = Some(
            serde_json::from_value(serde_json::json!({
                "phase":"Failed", "podIP":binding.ip, "containerStatuses":[{
                    "name":"node","image":"node","imageID":"sample","ready":false,"restartCount":0,
                    "containerID":exit.container_id,"state":{"terminated":{
                        "containerID":exit.container_id,"exitCode":1,
                        "finishedAt":"2026-01-01T00:00:00Z","message":report.to_string()
                    }}
                }]}
            ))
            .unwrap(),
        );
        let check = |pod: Option<&Pod>, map: Option<&k8s_openapi::api::core::v1::ConfigMap>| {
            crate::pairs::cleanup_exit(set, &cohort, 0, pod, map)
        };
        assert_eq!(check(Some(&pod), Some(&map)).unwrap(), exit);
        pod.metadata.finalizers = None;
        assert_eq!(check(Some(&pod), Some(&map)).unwrap(), exit);
        assert_eq!(check(None, Some(&map)).unwrap(), exit);
        assert_eq!(check(None, None).unwrap(), exit);
        assert!(check(Some(&pod), None).is_err());
        pod.status
            .as_mut()
            .unwrap()
            .container_statuses
            .as_mut()
            .unwrap()[0]
            .restart_count = 1;
        assert!(check(Some(&pod), Some(&map)).is_err());
        map.metadata.uid = Some("foreign".into());
        assert!(check(None, Some(&map)).is_err());
    }

    #[test]
    fn vacant_restart_distinguishes_staging_from_a_committed_reservation() {
        let mut voter = removed_set(0);
        let retired = voter
            .status
            .as_mut()
            .unwrap()
            .pair_retirement
            .as_mut()
            .unwrap();
        retired.cleanup_started = true;
        retired.vacated = true;
        check_staged_reservation(voter, 31);

        let mut set = retiring_set(0);
        let status = set.status.as_mut().unwrap();
        status.failed_replacement.as_mut().unwrap().cleanup_started = true;
        status.failed_replacement.as_mut().unwrap().vacated = true;
        status
            .native_authority
            .as_mut()
            .unwrap()
            .repair
            .as_mut()
            .unwrap()
            .idle_removed = Some(true);
        check_staged_reservation(set, 32);
    }

    fn check_staged_reservation(mut set: crate::KubericSet, id: i64) {
        let cohort = set.status.as_ref().unwrap().cohort().unwrap();
        let mut map = resources::config_map(&set, &cohort.allocation, 0).unwrap();
        map.metadata.uid = Some("retry-map".into());
        let mut pod = resources::pod(&set, &cohort.allocation, 0).unwrap();
        pod.metadata.uid = Some("retry-pod".into());
        let vacancy = |set: &crate::KubericSet,
                       pod: Option<&Pod>,
                       map: Option<&k8s_openapi::api::core::v1::ConfigMap>| {
            crate::pairs::cleanup_exit(set, &cohort, 0, pod, map)
        };
        let replay = kuberic_api::restart_recovery(&set).unwrap();
        assert_eq!(
            vacancy(&set, None, None).unwrap().placement,
            replay.exited().unwrap().placement
        );
        vacancy(&set, None, Some(&map)).unwrap();
        vacancy(&set, Some(&pod), Some(&map)).unwrap();
        let status = set.status.as_mut().unwrap();
        status
            .native_authority
            .as_mut()
            .unwrap()
            .repair
            .as_mut()
            .unwrap()
            .successor = Some(crate::NativeReplicaIdentity {
            replica_id: id,
            replica_instance: id,
        });
        let replay = kuberic_api::restart_recovery(&set).unwrap();
        if let Some(idle) = replay.retiring_idle() {
            assert!(idle.vacated && replay.reserved_successor.is_none());
        } else {
            assert_eq!(replay.reserved_successor.unwrap().replica_id, id);
            assert!(replay.removed.is_some() && replay.pending_removal.is_none());
            for fault in 0..3 {
                let mut changed = set.clone();
                let status = changed.status.as_mut().unwrap();
                let retired = status.pair_retirement.as_mut().unwrap();
                match fault {
                    0 => retired.vacated = false,
                    1 => retired.cleanup_started = false,
                    _ => {
                        status
                            .native_authority
                            .as_mut()
                            .unwrap()
                            .repair
                            .as_mut()
                            .unwrap()
                            .successor
                            .as_mut()
                            .unwrap()
                            .replica_instance += 1
                    }
                }
                assert!(kuberic_api::restart_recovery(&changed).is_err());
            }
        }
        assert!(replay.pending_build.is_none());
        assert!(vacancy(&set, None, None).is_err());
        assert!(vacancy(&set, None, Some(&map)).is_err());
        assert!(vacancy(&set, Some(&pod), None).is_err());
        assert!(vacancy(&set, Some(&pod), Some(&map)).is_err());
        pod.labels_mut()
            .insert(resources::POD_UID.into(), "retry-pod".into());
        pod.status = Some(serde_json::from_value(serde_json::json!({"podIP":"10.0.1.5"})).unwrap());
        vacancy(&set, Some(&pod), Some(&map)).unwrap();
        for fault in 0..5 {
            let mut pod = pod.clone();
            let mut map = map.clone();
            match fault {
                0 => pod.metadata.uid = Some(cohort.bindings[0].pod_uid.clone()),
                1 => map.metadata.uid = Some(cohort.bindings[0].config_map_uid.clone()),
                2 => map.immutable = Some(true),
                3 => {
                    map.data
                        .as_mut()
                        .unwrap()
                        .insert("node.json".into(), "{}".into());
                }
                _ => {
                    pod.annotations_mut().remove(resources::REPLACES);
                }
            }
            assert!(
                vacancy(&set, Some(&pod), Some(&map)).is_err(),
                "fault {fault}"
            );
        }
    }

    #[test]
    fn second_binding_requires_the_first_idle_exit_removal_and_vacancy() {
        for victim in [0, 1] {
            let mut set = retiring_set(victim);
            let before = kuberic_api::validate_authority(&set).unwrap();
            for removed in [false, true] {
                let mut retained = set.clone();
                let native = retained
                    .status
                    .as_mut()
                    .unwrap()
                    .native_authority
                    .as_mut()
                    .unwrap();
                native.repair.as_mut().unwrap().idle_removed = Some(removed);
                let recovery = kuberic_api::restart_recovery(&retained).unwrap();
                assert!(kuberic_api::healthy_recovery(&retained).is_err());
                assert!(!crate::runtime::RepairRecoveryPolicy::default().allows(&recovery));
                let replay = recovery.retiring_idle().unwrap();
                assert_eq!(
                    replay.before,
                    kuberic_api::validate_authority(&retained).unwrap()
                );
                assert_eq!(replay.exit.placement, replay.assignment.replacement);
                assert_eq!(replay.assignment.predecessor.placement.identity.instance, 1);
                assert_eq!(replay.exit.placement.identity.instance, 2);
                for fault in 0..5 {
                    let mut changed = retained.clone();
                    let status = changed.status.as_mut().unwrap();
                    let failed = status.failed_replacement.as_mut().unwrap();
                    let repair = status
                        .native_authority
                        .as_mut()
                        .unwrap()
                        .repair
                        .as_mut()
                        .unwrap();
                    match fault {
                        0 => {
                            failed.vacated = true;
                            repair.idle_removed = Some(false);
                        }
                        1 => failed.container_id = "containerd://original".into(),
                        2 => repair.idle_ready_endpoint = Some(String::new()),
                        3 => status.pair_retirement.as_mut().unwrap().removal_replay = None,
                        _ => status.phase = crate::ControllerPhase::Blocked,
                    }
                    assert!(
                        kuberic_api::restart_recovery(&changed).is_err(),
                        "fault {fault}"
                    );
                }
            }
            let status = set.status.as_mut().unwrap();
            let repair = status
                .native_authority
                .as_mut()
                .unwrap()
                .repair
                .as_mut()
                .unwrap();
            repair.idle_removed = Some(true);
            status.failed_replacement.as_mut().unwrap().cleanup_started = true;
            status.failed_replacement.as_mut().unwrap().vacated = true;
            let binding = &mut status.bindings.as_mut().unwrap()[victim];
            binding.pod_uid = "third-pod".into();
            binding.config_map_uid = "third-map".into();
            binding.ip = "10.0.1.5".into();
            let pair = &mut binding.pair;
            pair.node_instance = 3;
            pair.replica.replica_id = 32;
            pair.replica.replica_instance = 32;
            repair.successor = Some(pair.replica.clone());
            let after = kuberic_api::validate_authority(&set).unwrap();
            let build = kuberic_api::restart_recovery(&set).unwrap();
            assert!(build.exited().is_none());
            assert!(build.retiring_idle().is_none());
            assert_eq!(build.idle_retirement.as_ref().unwrap().before, after);
            let assignment = build.pending_build.unwrap();
            assert_eq!(assignment.predecessor.placement.identity.instance, 2);
            assert_eq!(assignment.replacement.replica_id, 32);
            let mut admitting = set.clone();
            let status = admitting.status.as_mut().unwrap();
            let epoch = status.configuration_epoch.unwrap() + 1;
            status.native_authority.as_mut().unwrap().accepted =
                Some(crate::AcceptedNativeIntent::AdmitRepair {
                    configuration_epoch: epoch,
                });
            let admission = kuberic_api::restart_recovery(&admitting).unwrap();
            assert!(admission.exited().is_none());
            assert_eq!(admission.expected.configuration_epoch, epoch);
            assert_eq!(
                admission.pending_admission.as_ref().unwrap().completed,
                after.completed
            );
            assert_eq!(
                admission.expected.members[&assignment.replacement.identity.id].replica_id,
                32
            );
            assert!(kuberic_api::healthy_recovery(&admitting).is_err());
            assert_eq!(before.completed, after.completed);
            assert_eq!(
                before.repair.unwrap().predecessor,
                after.repair.unwrap().predecessor
            );
            for fault in 0..10 {
                let mut changed = set.clone();
                let status = changed.status.as_mut().unwrap();
                let native = status.native_authority.as_mut().unwrap();
                let repair = native.repair.as_mut().unwrap();
                let binding = &mut status.bindings.as_mut().unwrap()[victim];
                match fault {
                    0 => status.failed_replacement = None,
                    1 => status.failed_replacement.as_mut().unwrap().vacated = false,
                    2 => repair.idle_removed = Some(false),
                    3 => repair.idle_removed = None,
                    4 => native.schema_version = 2,
                    5 => native.owner.generation += 1,
                    6 => binding.pod_uid = "new-pod".into(),
                    7 => binding.config_map_uid = "new-map".into(),
                    8 => binding.pair.node_instance = 4,
                    _ => {
                        binding.pair.replica.replica_id += 1;
                        repair.successor = Some(binding.pair.replica.clone());
                    }
                }
                assert!(
                    kuberic_api::validate_authority(&changed).is_err(),
                    "fault {fault}"
                );
            }
        }
    }

    #[test]
    fn failed_idle_fences_exactly_the_unadmitted_binding_without_changing_voters() {
        for victim in [0, 1] {
            let mut set = bound_replacement(victim);
            let original = kuberic_api::validate_authority(&set).unwrap();
            let status = set.status.as_mut().unwrap();
            status.phase = crate::ControllerPhase::Blocked;
            status.failed_replacement = Some(Box::new(kuberic_api::FailedReplacement {
                cleanup_started: false,
                vacated: false,
                binding: status.bindings.as_ref().unwrap()[victim].clone(),
                removal_epoch: status.configuration_epoch.unwrap(),
                container_id: "containerd://idle".into(),
                host_pid: 19,
                application_pid: 23,
            }));
            assert_eq!(kuberic_api::validate_authority(&set).unwrap(), original);
            assert!(kuberic_api::restart_recovery(&set).is_err());
            for fault in 0..9 {
                let mut changed = set.clone();
                let status = changed.status.as_mut().unwrap();
                let failed = status.failed_replacement.as_mut().unwrap();
                match fault {
                    0 => failed.binding.pod_uid = "stale-pod".into(),
                    1 => failed.binding.config_map_uid = "stale-map".into(),
                    2 => failed.binding.pair.node_instance += 1,
                    3 => failed.container_id = "containerd://original".into(),
                    4 => failed.application_pid = failed.host_pid,
                    5 => failed.removal_epoch += 1,
                    6 => status.phase = crate::ControllerPhase::Restoring,
                    7 => status.service_endpoint = Some("routed".into()),
                    _ => {
                        status.native_authority.as_mut().unwrap().accepted =
                            Some(crate::AcceptedNativeIntent::AdmitRepair {
                                configuration_epoch: failed.removal_epoch + 1,
                            })
                    }
                }
                assert!(
                    kuberic_api::validate_authority(&changed).is_err(),
                    "fault {fault}"
                );
            }
        }
    }

    #[test]
    fn launch_recovery_requires_a_vacated_predecessor_and_an_unadmitted_binding() {
        let mut set = bound_replacement(0);
        let retired = set
            .status
            .as_mut()
            .unwrap()
            .pair_retirement
            .as_mut()
            .unwrap();
        retired.cleanup_started = true;
        retired.launch_pending = true;
        let launch = kuberic_api::restart_recovery(&set).unwrap();
        assert!(launch.launch_pending);
        assert_eq!(launch.build_peer().unwrap().identity.instance, 1);
        assert_eq!(launch.first_build_target().unwrap().identity.instance, 2);
        for fault in 0..5 {
            let mut changed = set.clone();
            let status = changed.status.as_mut().unwrap();
            let retired = status.pair_retirement.as_mut().unwrap();
            match fault {
                0 => retired.cleanup_started = false,
                1 => retired.vacated = false,
                2 => status.bindings.as_mut().unwrap()[0] = retired.predecessor.clone(),
                3 => status.service_endpoint = Some("premature".into()),
                _ => {
                    status.native_authority.as_mut().unwrap().accepted =
                        Some(crate::AcceptedNativeIntent::AdmitRepair {
                            configuration_epoch: status.configuration_epoch.unwrap() + 1,
                        })
                }
            }
            assert!(
                kuberic_api::validate_authority(&changed).is_err(),
                "fault {fault}"
            );
        }
    }

    #[test]
    fn admission_restart_requires_the_bound_successor_and_preserves_the_two_member_baseline() {
        for victim in [0, 1] {
            let mut set = bound_replacement(victim);
            let epoch = set.status.as_ref().unwrap().configuration_epoch.unwrap() + 1;
            let build = kuberic_api::restart_recovery(&set).unwrap();
            assert!(!crate::runtime::RepairRecoveryPolicy::default().allows(&build));
            assert!(kuberic_api::healthy_recovery(&set).is_err());
            assert!(build.pending_admission.is_none());
            assert_eq!(build.expected.members.len(), 2);
            assert_eq!(build.expected.configuration_epoch, epoch - 1);
            let pair = build.pending_build.unwrap();
            assert_eq!(pair.replacement.replica_id, 31);
            assert_eq!(pair.predecessor.placement.identity.instance, 1);
            let mut missing = set.clone();
            missing
                .status
                .as_mut()
                .unwrap()
                .pair_retirement
                .as_mut()
                .unwrap()
                .removal_replay = None;
            assert!(kuberic_api::restart_recovery(&missing).is_err());
            set.status
                .as_mut()
                .unwrap()
                .native_authority
                .as_mut()
                .unwrap()
                .accepted = Some(crate::AcceptedNativeIntent::AdmitRepair {
                configuration_epoch: epoch,
            });
            let replay = kuberic_api::restart_recovery(&set).unwrap();
            assert_eq!(
                *replay.pending_admission.unwrap(),
                kuberic_api::validate_authority(&set).unwrap()
            );
            assert_eq!(replay.expected.configuration_epoch, epoch);
            assert_eq!(replay.expected.members.len(), 3);
            assert!(kuberic_api::healthy_recovery(&set).is_err());
            for fault in 0..4 {
                let mut changed = set.clone();
                let status = changed.status.as_mut().unwrap();
                let retired = status.pair_retirement.as_mut().unwrap();
                match fault {
                    0 => retired.vacated = false,
                    1 => retired.container_id = None,
                    2 => status.bindings.as_mut().unwrap()[victim] = retired.predecessor.clone(),
                    _ => {
                        status.native_authority.as_mut().unwrap().accepted =
                            Some(crate::AcceptedNativeIntent::AdmitRepair {
                                configuration_epoch: epoch + 1,
                            })
                    }
                }
                assert!(kuberic_api::restart_recovery(&changed).is_err());
            }
        }
    }

    #[test]
    fn removed_primary_requires_the_old_endpoint_and_committed_candidate_for_its_epoch() {
        let set = removed_set(1);
        let recovery = kuberic_api::restart_recovery(&set).unwrap();
        assert!(recovery.primary_removed());
        assert!(kuberic_api::healthy_recovery(&set).is_err());
        let mut redirected = set.clone();
        let status = redirected.status.as_mut().unwrap();
        let other = status.allocation.as_ref().unwrap().nodes[2].node_id.clone();
        status.primary_node_id = Some(other.clone());
        status.target_primary_node_id = Some(other.clone());
        status.configuration_epoch = Some(0x3_0000_0004);
        status.pair_retirement.as_mut().unwrap().removal_epoch = status.configuration_epoch;
        let recovery = kuberic_api::restart_recovery(&redirected).unwrap();
        assert_eq!(recovery.expected.primary_node_id, other);
        assert!(recovery.pending_removal.is_none());
        for fault in 0..4 {
            let mut changed = set.clone();
            let status = changed.status.as_mut().unwrap();
            let retired = status.pair_retirement.as_mut().unwrap();
            let replay = retired.removal_replay.as_mut().unwrap();
            match fault {
                0 => replay.service_endpoint = None,
                1 => replay.service_endpoint = Some(String::new()),
                2 => {
                    let other = status.allocation.as_ref().unwrap().nodes[2].node_id.clone();
                    status.primary_node_id = Some(other.clone());
                    status.target_primary_node_id = Some(other);
                }
                _ => {
                    status.configuration_epoch = Some(0x3_0000_0004);
                    retired.removal_epoch = status.configuration_epoch;
                }
            }
            assert!(kuberic_api::restart_recovery(&changed).is_err());
        }
    }

    #[test]
    fn pending_promotion_requires_the_candidate_for_that_epoch_and_retained_primary() {
        let mut set = removed_set(1);
        let status = set.status.as_mut().unwrap();
        status.phase = crate::ControllerPhase::Reconfiguring;
        status.configuration_epoch = Some(0x1_0000_0002);
        let native = status.native_authority.as_mut().unwrap();
        let retired = status.pair_retirement.as_mut().unwrap();
        let candidate = status
            .primary_node_id
            .replace(retired.node_id.clone())
            .unwrap();
        status
            .target_primary_node_id
            .clone_from(&status.primary_node_id);
        native.accepted = Some(crate::AcceptedNativeIntent::Loss {
            configuration_epoch: retired.removal_epoch.take().unwrap(),
            candidate_node_id: Some(candidate.clone()),
        });
        native.members.insert(
            retired.node_id.clone(),
            retired.predecessor.pair.replica.clone(),
        );
        let recovery = kuberic_api::restart_recovery(&set).unwrap();
        assert!(recovery.primary_removed());
        assert!(!crate::runtime::RepairRecoveryPolicy::default().allows(&recovery));
        assert_eq!(recovery.expected.primary_node_id, candidate);
        assert_eq!(recovery.expected.configuration_epoch, 0x2_0000_0003);
        assert_eq!(
            *recovery.pending_removal.unwrap(),
            kuberic_api::validate_authority(&set).unwrap()
        );
        let mut redirected = set.clone();
        let status = redirected.status.as_mut().unwrap();
        let other = status.allocation.as_ref().unwrap().nodes[2].node_id.clone();
        status.native_authority.as_mut().unwrap().accepted =
            Some(crate::AcceptedNativeIntent::Loss {
                configuration_epoch: 0x3_0000_0004,
                candidate_node_id: Some(other.clone()),
            });
        let recovery = kuberic_api::restart_recovery(&redirected).unwrap();
        assert_eq!(recovery.expected.primary_node_id, other);
        assert_eq!(recovery.expected.configuration_epoch, 0x3_0000_0004);
        assert_eq!(
            *recovery.pending_removal.unwrap(),
            kuberic_api::validate_authority(&redirected).unwrap()
        );
        for fault in 0..6 {
            let mut changed = set.clone();
            let status = changed.status.as_mut().unwrap();
            let retired = status.pair_retirement.as_mut().unwrap();
            let Some(crate::AcceptedNativeIntent::Loss {
                configuration_epoch,
                candidate_node_id,
            }) = &mut status.native_authority.as_mut().unwrap().accepted
            else {
                unreachable!()
            };
            match fault {
                0 => retired.removal_replay.as_mut().unwrap().service_endpoint = None,
                1 => retired.removal_replay = None,
                2 => *candidate_node_id = None,
                3 => {
                    *candidate_node_id =
                        Some(status.allocation.as_ref().unwrap().nodes[2].node_id.clone())
                }
                4 => *configuration_epoch += 0x1_0000_0001,
                _ => status.target_primary_node_id = Some(candidate.clone()),
            }
            assert!(
                kuberic_api::restart_recovery(&changed).is_err(),
                "fault {fault}"
            );
        }
    }

    #[test]
    fn pending_removal_preserves_three_voters_and_requires_the_original_secondary_loss() {
        let mut set = removed_set(0);
        let status = set.status.as_mut().unwrap();
        status.phase = crate::ControllerPhase::Reconfiguring;
        status.configuration_epoch = Some(0x1_0000_0002);
        let native = status.native_authority.as_mut().unwrap();
        let retired = status.pair_retirement.as_mut().unwrap();
        native.accepted = Some(crate::AcceptedNativeIntent::Loss {
            configuration_epoch: retired.removal_epoch.take().unwrap(),
            candidate_node_id: None,
        });
        native.members.insert(
            retired.node_id.clone(),
            retired.predecessor.pair.replica.clone(),
        );
        let recovery = kuberic_api::restart_recovery(&set).unwrap();
        assert!(!crate::runtime::RepairRecoveryPolicy::default().allows(&recovery));
        assert!(kuberic_api::healthy_recovery(&set).is_err());
        assert_eq!(recovery.expected.members.len(), 2);
        assert_eq!(recovery.expected.configuration_epoch, 0x1_0000_0003);
        assert_eq!(
            *recovery.pending_removal.unwrap(),
            kuberic_api::validate_authority(&set).unwrap()
        );
        for fault in 0..8 {
            let mut changed = set.clone();
            let status = changed.status.as_mut().unwrap();
            let retired = status.pair_retirement.as_mut().unwrap();
            match fault {
                0 => retired.removal_replay = None,
                1 => retired.container_id = None,
                2 => retired.removal_epoch = Some(0x1_0000_0003),
                3 => retired.vacated = true,
                4 => status.service_endpoint = Some("routed".into()),
                5 => {
                    retired.removal_replay.as_mut().unwrap().service_endpoint =
                        Some("primary".into())
                }
                6 => status.phase = crate::ControllerPhase::Restoring,
                _ => retired.predecessor.pod_uid.push('x'),
            }
            assert!(
                kuberic_api::restart_recovery(&changed).is_err(),
                "fault {fault}"
            );
        }
    }

    #[test]
    fn removed_secondary_restart_excludes_missing_evidence_and_started_replacement() {
        let set = removed_set(0);
        assert!(kuberic_api::healthy_recovery(&set).is_err());
        kuberic_api::restart_recovery(&set).unwrap();
        for fault in 0..5 {
            let mut changed = set.clone();
            let status = changed.status.as_mut().unwrap();
            let retired = status.pair_retirement.as_mut().unwrap();
            match fault {
                0 => retired.removal_replay = None,
                1 => retired.container_id = None,
                2 => retired.vacated = true,
                3 => status.service_endpoint = Some("premature".into()),
                _ => {
                    status
                        .native_authority
                        .as_mut()
                        .unwrap()
                        .repair
                        .as_mut()
                        .unwrap()
                        .successor = Some(crate::NativeReplicaIdentity {
                        replica_id: 31,
                        replica_instance: 31,
                    })
                }
            }
            assert!(kuberic_api::restart_recovery(&changed).is_err());
        }
    }

    #[test]
    fn removed_secondary_requires_the_retained_container_and_original_supervisor_report() {
        let set = removed_set(0);
        let removed = kuberic_api::restart_recovery(&set)
            .unwrap()
            .removed
            .unwrap();
        let status = set.status.unwrap();
        let cohort = status.cohort().unwrap();
        let report = serde_json::json!({
            "resource_uid": "set-uid", "pod_uid":"pod-0", "deployment":cohort.allocation.deployment,
            "placement":removed.termination.placement, "host_pid":19, "application_pid":23,
        });
        let pod = serde_json::json!({
            "metadata":{"uid":"pod-0","finalizers":[FINALIZER]},
            "spec":{"restartPolicy":"Never","containers":[{"name":"node"}]},
            "status":{"phase":"Failed","containerStatuses":[{
                "name":"node","image":"node","imageID":"sample","ready":false,"restartCount":0,
                "containerID":"containerd://original","state":{"terminated":{
                    "containerID":"containerd://original","exitCode":1,
                    "finishedAt":"2026-01-01T00:00:00Z","message":report.to_string()
                }}
            }]}
        });
        let verify = |pod| {
            PodProcesses::confirmed_removal(
                &serde_json::from_value(pod).unwrap(),
                &cohort,
                &status,
                &removed.termination,
            )
        };
        verify(pod.clone()).unwrap();
        for fault in 0..5 {
            let mut changed = pod.clone();
            let container = &mut changed["status"]["containerStatuses"][0];
            match fault {
                0 => {
                    container["containerID"] = "containerd://different".into();
                    container["state"]["terminated"]["containerID"] =
                        "containerd://different".into();
                }
                1 => container["restartCount"] = 1.into(),
                2 => container["state"]["terminated"]["message"] = serde_json::Value::Null,
                3 => {
                    let mut stale = report.clone();
                    stale["application_pid"] = 42.into();
                    container["state"]["terminated"]["message"] = stale.to_string().into();
                }
                _ => changed["metadata"]["uid"] = "another-pod".into(),
            }
            assert!(verify(changed).is_err());
        }
    }

    #[test]
    fn cleanup_requires_successful_exact_nonforced_physical_evidence() {
        let cohort = removed_set(0).status.unwrap().cohort().unwrap();
        let report = serde_json::json!({
            "resource_uid": cohort.allocation.resource_uid, "deployment": cohort.allocation.deployment,
            "pod_uid": "uid", "node_id": "node",
            "node_reaped": true, "node_exit_success": true,
            "application_reaped": true, "resources_joined": true, "forced": false
        });
        let validate = |value: &serde_json::Value, exit, signal| {
            validate_report(
                &cohort,
                "uid",
                "node",
                exit,
                signal,
                Some(&value.to_string()),
            )
        };
        assert!(validate(&report, 0, None).is_ok());
        assert!(validate(&report, 137, Some(9)).is_err());
        assert!(validate_report(&cohort, "uid", "node", 0, None, None).is_err());
        for field in ["resource_uid", "deployment", "pod_uid", "node_id"] {
            let mut changed = report.clone();
            changed[field] = "replacement".into();
            assert!(validate(&changed, 0, None).is_err());
        }
        for field in [
            "node_reaped",
            "node_exit_success",
            "application_reaped",
            "resources_joined",
            "forced",
        ] {
            let mut changed = report.clone();
            changed[field] = (field == "forced").into();
            assert!(validate(&changed, 0, None).is_err());
        }
    }
}
