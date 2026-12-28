use std::{fs, net::Ipv4Addr, path::Path, sync::Arc, time::Duration};

use k8s_openapi::api::core::v1::Service;
use kube::{
    api::{DeleteParams, PostParams, Preconditions},
    Api, ResourceExt,
};
use kuberic_operator::{
    resources, ControllerPhase, FmApi, FrozenCohort, KubericSet, ProcessFm, Reconciler,
};
use kuberic_tests::{
    controller as support,
    process::{
        application, assert_application_stopped, controller::Supervisor, crash_application,
        reconcile, reserve, wait_replicated,
    },
};
use serde_json::Value;
use support::{NAME, NAMESPACE};
use tokio::time::Instant;

#[tokio::test]
async fn mock_pods_drive_real_controller_fm_nodes_and_application_lifecycle() {
    lifecycle(false, Fault::None).await;
}

#[tokio::test]
async fn deleting_during_node_startup_finishes_real_bootstrap_without_publishing_clients() {
    lifecycle(true, Fault::None).await;
}

#[tokio::test]
async fn disposable_pair_controller_replaces_a_failed_primary_and_secondary_after_status_retries() {
    for victim in [1, 0] {
        lifecycle(false, Fault::Pair(victim)).await;
    }
}

#[tokio::test]
async fn disposable_pair_parent_deletion_after_removal_suppresses_replacement() {
    lifecycle(false, Fault::PairDelete).await;
}

#[tokio::test]
async fn real_primary_app_crash_updates_controller_routing_without_replacing_original_cohort() {
    lifecycle(false, Fault::Primary).await;
}

#[tokio::test]
async fn real_secondary_app_crashes_preserve_controller_primary_routing_and_original_cohort() {
    lifecycle(false, Fault::Secondary).await;
}

#[tokio::test]
async fn real_planned_switchover_fences_old_writer_preserves_data_and_routes_either_secondary() {
    for candidate in [0, 2] {
        lifecycle(false, Fault::Switchover(candidate)).await;
    }
}

#[tokio::test]
async fn real_completed_handoffs_recover_every_lost_role_and_repeat_with_current_replicas() {
    for candidate in [0, 2] {
        for victim in 0..3 {
            lifecycle(false, Fault::Composition(candidate, victim)).await;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    Pair(usize),
    PairDelete,
    None,
    Primary,
    Secondary,
    Switchover(usize),
    Composition(usize, usize),
}

async fn lifecycle(delete_during_bootstrap: bool, fault: Fault) {
    Box::pin(run_lifecycle(delete_during_bootstrap, fault)).await;
}

async fn run_lifecycle(delete_during_bootstrap: bool, fault: Fault) {
    let api = support::api::MockApi::default();
    let client = api.client(NAMESPACE);
    let evidence = Arc::new(support::ProcessEvidence::new());
    let mut supervisor = Supervisor::new(client.clone(), api.clone(), evidence.clone());
    let mut settings = support::settings();
    let replacement = matches!(fault, Fault::Pair(_));
    let pairs = replacement || fault == Fault::PairDelete;
    let (listener, advertised, proxy) =
        kuberic_tests::fm::discovery_listener_for(3 + usize::from(replacement)).await;
    api.set_fm_service_ip(advertised.ip().to_string());
    let fm = Arc::new(ProcessFm::with_listener(listener));
    settings.node_port = reserve(Ipv4Addr::new(127, 0, 0, 12)).port();
    let operation_budget = Duration::from_millis(settings.teardown_timeout_ms);
    let client_port = reserve(Ipv4Addr::new(127, 0, 0, 12)).port();
    let sets: Api<KubericSet> = Api::namespaced(client.clone(), NAMESPACE);
    let mut spec = support::spec("/opt/fube/package".into(), client_port);
    spec.disposable_pairs = pairs;
    let set = sets
        .create(&PostParams::default(), &KubericSet::new(NAME, spec))
        .await
        .unwrap();
    let controller =
        Reconciler::new(client.clone(), settings.clone(), fm.clone(), evidence).unwrap();
    let deadline = Instant::now() + operation_budget;
    let mut started = loop {
        let result = reconcile(&controller, NAME).await.unwrap();
        assert!(
            result.blocked.is_none(),
            "{result:?}; FM={:?}",
            fm.observe().await.unwrap()
        );
        supervisor.tick(&set.uid().unwrap()).await;
        let current = sets.get(NAME).await.unwrap();
        if delete_during_bootstrap && supervisor.nodes.len() == 1 {
            assert_eq!(
                fm.observe().await.unwrap().unwrap().status.phase,
                kuberic_fm::Phase::Bootstrap
            );
            break current;
        }
        if current
            .status
            .as_ref()
            .is_some_and(|status| status.phase == ControllerPhase::Serving)
        {
            break current;
        }
        assert!(
            Instant::now() < deadline,
            "controller bootstrap deadline: {current:?}; FM={:?}; nodes={}",
            fm.observe().await.unwrap(),
            supervisor.diagnostics()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let cohort = started.status.as_ref().unwrap().cohort().unwrap();
    let services: Api<Service> = Api::namespaced(client.clone(), NAMESPACE);
    if !delete_during_bootstrap {
        let endpoint = started
            .status
            .as_ref()
            .unwrap()
            .service_endpoint
            .as_ref()
            .unwrap();
        assert!(application(endpoint, "write").await.starts_with("OK"));
        assert!(application(endpoint, "read")
            .await
            .contains("value=acknowledged"));
        let selector = services
            .get(&resources::write_service_name(NAME))
            .await
            .unwrap()
            .spec
            .unwrap()
            .selector
            .unwrap();
        assert_eq!(
            selector.get(resources::POD_UID),
            Some(&cohort.bindings[1].pod_uid)
        );
        if pairs {
            let victim = if let Fault::Pair(victim) = fault {
                victim
            } else {
                1
            };
            wait_replicated(endpoint).await;
            let old = &cohort.bindings[victim];
            crash_application(&supervisor.configs[&old.pod_uid]);
            let deadline = Instant::now() + operation_budget;
            let mut retried = false;
            let mut removed = false;
            let mut old_release = None;
            started = Box::pin(async { loop {
                Box::pin(supervisor.tick(&set.uid().unwrap())).await;
                let observation = Box::new(Box::pin(controller.observe(NAME)).await.unwrap());
                let plan = kuberic_operator::evaluate(&observation, &settings);
                if matches!(plan, kuberic_operator::Plan::PairEvent(_)) {
                    let mut foreign = observation.clone();
                    foreign.service.as_mut().unwrap().metadata.owner_references = None;
                    assert!(matches!(kuberic_operator::evaluate(&foreign, &settings), kuberic_operator::Plan::Blocked(_)));
                }
                if matches!(&plan, kuberic_operator::Plan::ReleaseCleanupReport(index) if *index == victim)
                {
                    assert!(removed);
                    old_release = Some(observation.clone());
                }
                if !retried
                    && matches!(&plan, kuberic_operator::Plan::Status(next) if next.pair_retirement.is_some())
                {
                    api.conflict_next(support::api::Kind::Set, true);
                    assert!(controller.apply(&observation, plan).await.is_err());
                    assert!(sets
                        .get(NAME)
                        .await
                        .unwrap()
                        .status
                        .unwrap()
                        .pair_retirement
                        .is_none());
                    api.lose_next_response(support::api::Kind::Set, true);
                    retried = true;
                    continue;
                }
                let result = Box::pin(reconcile(&controller, NAME)).await.unwrap();
                assert!(
                    result.blocked.is_none(),
                    "{result:?}; {plan:?}; {:?}",
                    fm.observe().await.unwrap()
                );
                let current = sets.get(NAME).await.unwrap();
                let status = current.status.as_ref().unwrap();
                let authority = status.native_authority.as_ref().unwrap();
                assert_eq!(authority.schema_version, 2);
                if let Some(retirement) = &status.pair_retirement {
                    assert_eq!(retirement.predecessor, *old);
                    assert!(!authority.repair.as_ref().unwrap().predecessor_deleted);
                    if retirement.removal_epoch.is_some() {
                        assert_eq!(authority.members.len(), 2);
                        removed = true;
                        if !replacement {
                            break current;
                        }
                    } else {
                        assert!(!api
                            .deletes()
                            .iter()
                            .any(|(_, _, uid, _)| uid == &old.pod_uid));
                    }
                } else if removed && status.phase == ControllerPhase::Serving {
                    let previous = old_release
                        .take()
                        .expect("missing abnormal finalizer release");
                    let error = controller.apply(&previous, kuberic_operator::Plan::ReleaseCleanupReport(victim)).await.unwrap_err();
                    assert!(error.is::<kuberic_operator::StaleObservation>());
                    let new = status.cohort().unwrap();
                    assert_ne!(old.pod_uid, new.bindings[victim].pod_uid);
                    assert_ne!(old.config_map_uid, new.bindings[victim].config_map_uid);
                    // An immutable ConfigMap may remain cached by name after deletion.
                    assert_ne!(
                        previous.config_maps[victim].as_ref().unwrap().name_any(),
                        observation.config_maps[victim].as_ref().unwrap().name_any()
                    );
                    assert_eq!(new.bindings[victim].pair.as_ref().unwrap().node_instance, 2);
                    for index in (0..3).filter(|i| *i != victim) {
                        assert_eq!(cohort.bindings[index], new.bindings[index]);
                    }
                    let primary = if victim == 1 { 0 } else { 1 };
                    let routed = services
                        .get(&resources::write_service_name(NAME))
                        .await
                        .unwrap();
                    assert_eq!(
                        routed.spec.unwrap().selector.unwrap()[resources::POD_UID],
                        new.bindings[primary].pod_uid
                    );
                    let endpoint = status.service_endpoint.as_ref().unwrap();
                    assert!(application(endpoint, "read")
                        .await
                        .contains("value=acknowledged"));
                    assert!(application(endpoint, "write-more").await.starts_with("OK"));
                    wait_replicated(endpoint).await;
                    break current;
                }
                assert!(
                    Instant::now() < deadline,
                    "pair deadline: {plan:?}; {status:?}; {:?}; {}",
                    fm.observe().await.unwrap(),
                    supervisor.diagnostics()
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }}).await;
            assert!(retried && removed);
        } else if let Fault::Switchover(candidate) | Fault::Composition(candidate, _) = fault {
            let mut journey = Composition {
                controller: &controller,
                fm: &fm,
                supervisor: &mut supervisor,
                sets: &sets,
                services: &services,
                cohort: &cohort,
                budget: operation_budget,
                next_write: 2,
            };
            started = journey.step(started, Step::Transfer(candidate)).await;
            if let Fault::Composition(_, victim) = fault {
                started = journey.step(started, Step::Recover(victim)).await;
                let source = journey.primary(&started);
                for target in [
                    victim,
                    source,
                    (0..3)
                        .find(|node| *node != victim && *node != source)
                        .unwrap(),
                ] {
                    started = journey.step(started, Step::Transfer(target)).await;
                }
            }
        } else if fault != Fault::None {
            let cycles = if fault == Fault::Primary {
                [(1, 0), (0, 1)]
            } else {
                [(0, 1), (2, 1)]
            };
            for ((victim, primary), (before, command, after)) in cycles.into_iter().zip([
                ("acknowledged", "write-more", "continued"),
                ("continued", "write-final", "final"),
            ]) {
                let endpoint = started
                    .status
                    .as_ref()
                    .unwrap()
                    .service_endpoint
                    .as_ref()
                    .unwrap()
                    .clone();
                wait_replicated(&endpoint).await;
                let config = &supervisor.configs[&cohort.bindings[victim].pod_uid];
                let predecessor: Value = serde_json::from_slice(
                    &fs::read(config.run_directory.join("status.json")).unwrap(),
                )
                .unwrap();
                let lost = crash_application(config);
                let deadline = Instant::now() + operation_budget;
                started = loop {
                    let outcome = reconcile(&controller, NAME).await.unwrap();
                    assert!(
                        outcome.blocked.is_none(),
                        "{outcome:?}; FM={:?}",
                        fm.observe().await.unwrap()
                    );
                    supervisor.tick(&set.uid().unwrap()).await;
                    let current = sets.get(NAME).await.unwrap();
                    let status = current.status.as_ref().unwrap();
                    assert_eq!(status.cohort().as_ref(), Some(&cohort));
                    let native: Value = serde_json::from_slice(
                        &fs::read(
                            supervisor.configs[&cohort.bindings[victim].pod_uid]
                                .run_directory
                                .join("status.json"),
                        )
                        .unwrap(),
                    )
                    .unwrap();
                    if status.phase == ControllerPhase::Serving
                        && status.primary_node_id.as_ref()
                            == Some(&cohort.allocation.nodes[primary].node_id)
                        && native["replica_id"].as_i64() > predecessor["replica_id"].as_i64()
                        && native["local_configuration_complete"] == true
                    {
                        let next = status.service_endpoint.as_ref().unwrap();
                        if fault == Fault::Secondary {
                            assert_eq!(next, &endpoint);
                        }
                        assert!(application(next, "read")
                            .await
                            .contains(&format!("value={before}")));
                        assert!(application(next, command).await.starts_with("OK"));
                        assert!(application(next, "read")
                            .await
                            .contains(&format!("value={after}")));
                        let selector = services
                            .get(&resources::write_service_name(NAME))
                            .await
                            .unwrap()
                            .spec
                            .unwrap()
                            .selector
                            .unwrap();
                        assert_eq!(
                            selector.get(resources::POD_UID),
                            Some(&cohort.bindings[primary].pod_uid)
                        );
                        assert_application_stopped(lost);
                        break current;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "controller failover timed out: {status:?}; FM={:?}; nodes={}",
                        fm.observe().await.unwrap(),
                        supervisor.diagnostics()
                    );
                    tokio::time::sleep(Duration::from_millis(5)).await;
                };
            }
        }
    }

    sets.delete(
        NAME,
        &DeleteParams {
            preconditions: Some(Preconditions {
                uid: started.uid(),
                resource_version: started.resource_version(),
            }),
            ..DeleteParams::default()
        },
    )
    .await
    .unwrap();
    let deletion_budget = operation_budget * if delete_during_bootstrap { 2 } else { 1 };
    let deadline = Instant::now() + deletion_budget + Duration::from_secs(5);
    let mut saw_bootstrap_wait = false;
    loop {
        let outcome = reconcile(&controller, NAME).await.unwrap();
        assert!(outcome.blocked.is_none(), "{outcome:?}");
        if outcome.resource_absent || sets.get_opt(NAME).await.unwrap().is_none() {
            break;
        }
        if delete_during_bootstrap {
            let current = sets.get(NAME).await.unwrap();
            let status = current.status.as_ref().unwrap();
            assert_ne!(status.phase, ControllerPhase::Serving);
            assert!(status.service_endpoint.is_none());
            saw_bootstrap_wait |= status.bootstrap_wait.is_some();
            if let Some(service) = services
                .get_opt(&resources::write_service_name(NAME))
                .await
                .unwrap()
            {
                assert_eq!(
                    service.spec.unwrap().selector,
                    Some(resources::disabled_selector(&current).unwrap())
                );
            }
        }
        supervisor.tick(&set.uid().unwrap()).await;
        assert!(
            Instant::now() < deadline,
            "controller-owned teardown deadline; set={:?}; FM={:?}; nodes={}",
            sets.get_opt(NAME).await.unwrap(),
            fm.observe().await.unwrap(),
            supervisor.diagnostics()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(saw_bootstrap_wait, delete_during_bootstrap);
    assert!(services
        .get_opt(&resources::write_service_name(NAME))
        .await
        .unwrap()
        .is_none());
    assert!(sets.get_opt(NAME).await.unwrap().is_none());
    assert_eq!(
        supervisor.finished.len(),
        cohort.bindings.len() + usize::from(replacement)
    );
    assert_eq!(
        fm.observe().await.unwrap().unwrap().status.phase,
        kuberic_fm::Phase::Stopped
    );
    assert!(fm.observe().await.unwrap().unwrap().joined);
    assert_eq!(
        fm.observe().await.unwrap().unwrap().status.deleted_nodes,
        if fault == Fault::PairDelete { 2 } else { 3 }
    );
    for config in supervisor.configs.values() {
        assert_eq!(
            Some(config.fm.address.to_string()),
            cohort.allocation.fm.address
        );
        let status: Value =
            serde_json::from_slice(&fs::read(config.run_directory.join("status.json")).unwrap())
                .unwrap();
        let crashed = pairs
            && cohort.bindings[if let Fault::Pair(index) = fault {
                index
            } else {
                1
            }]
            .pod_uid
                == config.run_directory.file_name().unwrap().to_str().unwrap();
        assert_eq!(status["cleanup"]["clean"], !crashed, "{status}");
        let pid = status["application_pid"].as_u64().unwrap();
        assert!(!Path::new("/proc").join(pid.to_string()).exists());
    }
    tokio::time::timeout(Duration::from_secs(3), proxy)
        .await
        .unwrap()
        .unwrap();
    api.check();
}

#[derive(Clone, Copy)]
enum Step {
    Transfer(usize),
    Recover(usize),
}

struct Composition<'a> {
    controller: &'a Reconciler,
    fm: &'a ProcessFm,
    supervisor: &'a mut Supervisor,
    sets: &'a Api<KubericSet>,
    services: &'a Api<Service>,
    cohort: &'a FrozenCohort,
    budget: Duration,
    next_write: i64,
}

impl Composition<'_> {
    fn primary(&self, set: &KubericSet) -> usize {
        self.cohort
            .allocation
            .nodes
            .iter()
            .position(|node| {
                Some(&node.node_id) == set.status.as_ref().unwrap().primary_node_id.as_ref()
            })
            .unwrap()
    }

    fn native(&self, node: usize) -> Value {
        serde_json::from_slice(
            &fs::read(
                self.supervisor.configs[&self.cohort.bindings[node].pod_uid]
                    .run_directory
                    .join("status.json"),
            )
            .unwrap(),
        )
        .unwrap()
    }

    async fn step(&mut self, before: KubericSet, step: Step) -> KubericSet {
        let status = before.status.as_ref().unwrap();
        let source = self.primary(&before);
        let epoch = status.configuration_epoch.unwrap();
        let endpoint = status.service_endpoint.clone().unwrap();
        wait_replicated(&endpoint).await;
        let owners = (0..3).map(|node| self.native(node)).collect::<Vec<_>>();
        let (primary, lost) = match step {
            Step::Transfer(target) => {
                let mut request = before.clone();
                request.status.as_mut().unwrap().target_primary_node_id =
                    Some(self.cohort.allocation.nodes[target].node_id.clone());
                self.sets
                    .replace_status(NAME, &PostParams::default(), &request)
                    .await
                    .unwrap();
                (target, None)
            }
            Step::Recover(victim) => {
                let config = &self.supervisor.configs[&self.cohort.bindings[victim].pod_uid];
                let lost = crash_application(config);
                (
                    if victim == source {
                        (0..3).find(|node| *node != victim).unwrap()
                    } else {
                        source
                    },
                    Some((victim, lost)),
                )
            }
        };
        let deadline = Instant::now() + self.budget;
        let complete = loop {
            let outcome = reconcile(self.controller, NAME).await.unwrap();
            assert!(
                outcome.blocked.is_none(),
                "{outcome:?}; FM={:?}; nodes={}",
                self.fm.observe().await.unwrap(),
                self.supervisor.diagnostics()
            );
            self.supervisor
                .tick(&self.cohort.allocation.resource_uid)
                .await;
            let current = self.sets.get(NAME).await.unwrap();
            let status = current.status.as_ref().unwrap();
            assert_eq!(status.cohort().as_ref(), Some(self.cohort));
            let selector = self
                .services
                .get(&resources::write_service_name(NAME))
                .await
                .unwrap()
                .spec
                .unwrap()
                .selector
                .unwrap();
            if status.phase == ControllerPhase::Switching {
                assert!(status.service_endpoint.is_none());
                if selector != resources::disabled_selector(&current).unwrap() {
                    let native = self.fm.observe().await.unwrap().unwrap().status;
                    assert!(native.switchover.as_ref().is_some_and(
                        |swap| swap.completed && swap.previous_configuration_epoch == epoch
                    ));
                    assert_eq!(
                        selector.get(resources::POD_UID),
                        Some(&self.cohort.bindings[primary].pod_uid)
                    );
                }
            }
            let ready = status.phase == ControllerPhase::Serving
                && status
                    .configuration_epoch
                    .is_some_and(|current| current > epoch)
                && status.primary_node_id.as_ref()
                    == Some(&self.cohort.allocation.nodes[primary].node_id)
                && match step {
                    Step::Transfer(_) => status.switchover.as_ref().is_some_and(|swap| {
                        swap.completed && swap.previous_configuration_epoch == epoch
                    }),
                    Step::Recover(victim) => {
                        let native = self.native(victim);
                        native["replica_id"].as_i64() > owners[victim]["replica_id"].as_i64()
                            && native["local_configuration_complete"] == true
                    }
                };
            if ready {
                assert_eq!(
                    selector.get(resources::POD_UID),
                    Some(&self.cohort.bindings[primary].pod_uid)
                );
                break current;
            }
            assert!(
                Instant::now() < deadline,
                "composed lifecycle timed out: {current:?}; FM={:?}; nodes={}",
                self.fm.observe().await.unwrap(),
                self.supervisor.diagnostics()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        if matches!(step, Step::Transfer(_)) {
            assert!(application(&endpoint, "write 9999")
                .await
                .contains("NotPrimary"));
        }
        for (node, owner) in owners.iter().enumerate() {
            let native = self.native(node);
            if let Some((victim, pid)) = lost.filter(|(victim, _)| *victim == node) {
                assert_application_stopped(pid);
                assert_ne!(native["application_pid"], owner["application_pid"]);
                assert!(native["replica_id"].as_i64() > owner["replica_id"].as_i64());
                assert!(native["replica_instance"].as_i64() > owner["replica_instance"].as_i64());
                assert!(
                    native["retired_applications"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|retired| {
                            retired["pid"] == pid
                                && retired["reaped"] == true
                                && retired["group_drained"] == true
                                && retired["root_removed"] == true
                        }),
                    "missing positive cleanup for node {victim}: {native}"
                );
            } else {
                for field in [
                    "application_pid",
                    "runtime_root",
                    "replica_id",
                    "replica_instance",
                    "host_replacement_count",
                ] {
                    assert_eq!(native[field], owner[field], "{field}: {native}");
                }
            }
        }
        let next = complete
            .status
            .as_ref()
            .unwrap()
            .service_endpoint
            .as_ref()
            .unwrap();
        let preserved = application(next, "read").await;
        assert!(
            preserved.contains(&format!("committed={} ", self.next_write - 1)),
            "{preserved}"
        );
        let written = application(next, &format!("write {}", self.next_write)).await;
        assert!(
            written.starts_with("OK")
                && written.contains(&format!("committed={} ", self.next_write)),
            "{written}"
        );
        self.next_write += 1;
        complete
    }
}
