use kuberic_tests::controller as support;

use std::{
    collections::BTreeMap,
    sync::{atomic::Ordering, Arc},
};

use k8s_openapi::api::core::v1::{ConfigMap, ContainerStatus, Pod, Service, ServiceSpec};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use kube::{
    api::{DeleteParams, ObjectMeta, PostParams, Preconditions},
    Api, ResourceExt,
};
use kuberic_operator::{
    evaluate,
    resources::{self, POD_UID},
    ControllerPhase, FmApi, KubericSet, Plan, ProcessFm, Reconciler, StaleObservation,
};

use support::{api::Kind, Fixture, NAME, NAMESPACE};

#[tokio::test]
async fn healthy_restart_claim_preserves_membership_and_loser_cannot_borrow_the_new_term() {
    let fixture = Fixture::new().await;
    let sets = Api::<KubericSet>::namespaced(fixture.client.clone(), NAMESPACE);
    let mut set = fixture.set().await;
    set.spec.disposable_pairs = true;
    sets.replace(NAME, &PostParams::default(), &set)
        .await
        .unwrap();
    fixture.serving().await;
    let original = fixture.set().await;
    let baseline = original.status.as_ref().unwrap();
    let owner = &baseline.native_authority.as_ref().unwrap().owner;
    let new_owner = || {
        Reconciler::new(
            fixture.client.clone(),
            support::settings(),
            Arc::new(support::ScriptedFm::new()),
            Arc::new(support::ProcessEvidence::new()),
        )
        .unwrap()
    };
    let next = new_owner();
    let loser = new_owner();
    fixture.api.conflict_next(Kind::Set, true);
    assert!(next.claim_healthy(&original, owner).await.is_err());
    assert_eq!(fixture.set().await.status.as_ref(), Some(baseline));
    fixture.api.lose_next_response(Kind::Set, true);
    next.claim_healthy(&fixture.set().await, owner)
        .await
        .unwrap();
    let committed = fixture.set().await;
    let status = committed.status.as_ref().unwrap();
    let successor = &status.native_authority.as_ref().unwrap().owner;
    assert_ne!(successor.holder_id, owner.holder_id);
    assert_eq!(successor.instance, owner.instance + 1);
    assert_eq!(successor.generation, owner.generation + 1);
    assert!(status.service_endpoint.is_none());
    assert_eq!(status.cohort(), baseline.cohort());
    assert_eq!(status.configuration_epoch, baseline.configuration_epoch);
    assert_eq!(
        status.native_authority.as_ref().unwrap().members,
        baseline.native_authority.as_ref().unwrap().members
    );
    assert!(loser.claim_healthy(&original, owner).await.is_err());
    assert!(loser.claim_healthy(&committed, owner).await.is_err());
    assert!(fixture
        .controller
        .reconcile(NAME)
        .await
        .unwrap_err()
        .is::<StaleObservation>());
    assert_eq!(fixture.set().await.status.as_ref(), Some(status));
    fixture.api.check();
}

#[tokio::test]
async fn repaired_restart_claim_rejects_skipped_replica_allocation_before_owner_cas() {
    let fixture = Fixture::new().await;
    let sets = Api::<KubericSet>::namespaced(fixture.client.clone(), NAMESPACE);
    let mut set = fixture.set().await;
    set.spec.disposable_pairs = true;
    sets.replace(NAME, &PostParams::default(), &set)
        .await
        .unwrap();
    fixture.serving().await;
    let mut set = fixture.set().await;
    let next = Reconciler::new(
        fixture.client.clone(),
        support::settings(),
        Arc::new(support::ScriptedFm::new()),
        Arc::new(support::ProcessEvidence::new()),
    )
    .unwrap();
    let status = set.status.as_mut().unwrap();
    let cohort = status.cohort().unwrap();
    let slot = &cohort.allocation.nodes[0].node_id;
    let owner = status.native_authority.as_ref().unwrap().owner.clone();
    status.configuration_epoch = Some(status.configuration_epoch.unwrap() + 2);
    let binding = &mut status.bindings.as_mut().unwrap()[0];
    binding.pod_uid = "replacement-pod".into();
    binding.config_map_uid = "replacement-map".into();
    binding.pair.as_mut().unwrap().node_instance = 2;
    let expected = kuberic_fm::next_replica_identity(
        cohort
            .allocation
            .nodes
            .iter()
            .map(|node| (node.replica_id, 1)),
    )
    .unwrap();
    for id in [expected.replica_id + 1, expected.replica_id] {
        let status = set.status.as_mut().unwrap();
        let replica = kuberic_operator::NativeReplicaIdentity {
            replica_id: id,
            replica_instance: id,
        };
        status.bindings.as_mut().unwrap()[0]
            .pair
            .as_mut()
            .unwrap()
            .replica = replica.clone();
        status
            .native_authority
            .as_mut()
            .unwrap()
            .members
            .insert(slot.clone(), replica);
        set = sets
            .replace_status(NAME, &PostParams::default(), &set)
            .await
            .unwrap();
        let claim = next.claim_healthy(&set, &owner).await;
        if id == expected.replica_id {
            claim.unwrap();
            let accepted = fixture.set().await.status.unwrap();
            assert_eq!(accepted.cohort(), set.status.as_ref().unwrap().cohort());
            assert!(accepted.service_endpoint.is_none());
        } else {
            assert!(claim.is_err());
            assert_eq!(fixture.set().await, set);
        }
    }
    fixture.api.check();
}

#[tokio::test]
async fn new_owner_child_cas_barrier_rejects_already_queued_routing_and_blocked_writes() {
    for blocked in [false, true] {
        let fixture = Fixture::new().await;
        fixture.serving().await;
        let name = resources::write_service_name(NAME);
        let services: Api<Service> = Api::namespaced(fixture.client.clone(), NAMESPACE);
        if !blocked {
            let mut service = services.get(&name).await.unwrap();
            service.spec.as_mut().unwrap().selector =
                Some(resources::disabled_selector(&fixture.set().await).unwrap());
            services
                .replace(&name, &PostParams::default(), &service)
                .await
                .unwrap();
        }
        let controller = Arc::new(fixture.recreate());
        let observation = controller.observe(NAME).await.unwrap();
        let plan = if blocked {
            Plan::Blocked("paused original failure withdrawal".into())
        } else {
            let plan = evaluate(&observation, &support::settings());
            assert!(matches!(plan, Plan::Route(_)));
            plan
        };
        let (arrived, resume) = fixture
            .api
            .pause_next_write(NAMESPACE, Kind::Service, &name);
        let old = controller.clone();
        let queued = tokio::spawn(async move { old.apply(&observation, plan).await });
        tokio::time::timeout(std::time::Duration::from_secs(3), arrived)
            .await
            .unwrap()
            .unwrap();
        let before = services.get(&name).await.unwrap();
        let (fm, successor, accepted) = fixture.projection_successor().await;
        fixture.fence_successor(&successor).await;
        let fenced = services.get(&name).await.unwrap();
        assert_eq!(fenced.spec, before.spec);
        assert_ne!(fenced.resource_version(), before.resource_version());
        assert_eq!(
            fenced.annotations().get(resources::WRITER_HOLDER),
            Some(&fm.holder_id())
        );
        assert_eq!(fm.starts.load(Ordering::SeqCst), 0);
        resume.send(()).unwrap();
        let error = queued.await.unwrap().unwrap_err();
        if blocked {
            assert!(format!("{error:#}").contains("Conflict"), "{error:#}");
        } else {
            assert!(
                matches!(error.downcast_ref::<kube::Error>(), Some(kube::Error::Api(response)) if response.code == 409)
            );
        }
        assert_eq!(services.get(&name).await.unwrap(), fenced);
        assert_eq!(fixture.set().await, accepted);
        assert!(controller
            .reconcile(NAME)
            .await
            .unwrap_err()
            .is::<StaleObservation>());
        fixture.api.check();
    }
}

#[tokio::test]
async fn recreated_diagnostic_worker_cannot_borrow_a_new_owner_or_newer_publication() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let diagnostic = Arc::new(support::ScriptedFm::new());
    let observer = Reconciler::new(
        fixture.client.clone(),
        support::settings(),
        diagnostic.clone(),
        fixture.processes.clone(),
    )
    .unwrap();
    observer.observe(NAME).await.unwrap();
    let (fm, successor, accepted) = fixture.projection_successor().await;
    fixture.fence_successor(&successor).await;
    let services: Api<Service> = Api::namespaced(fixture.client.clone(), NAMESPACE);
    let name = resources::write_service_name(NAME);
    let fenced = services.get(&name).await.unwrap();
    let recreated = Reconciler::new(
        fixture.client.clone(),
        support::settings(),
        diagnostic.clone(),
        fixture.processes.clone(),
    )
    .unwrap();
    assert!(recreated
        .reconcile(NAME)
        .await
        .unwrap_err()
        .is::<StaleObservation>());
    assert!(diagnostic.allocation().await.unwrap().is_none());
    assert_eq!(services.get(&name).await.unwrap(), fenced);
    assert_eq!(fixture.set().await, accepted);
    assert_eq!(fm.starts.load(Ordering::SeqCst), 0);
    fixture.api.check();
}

#[tokio::test]
async fn newer_child_publication_cannot_be_overwritten_using_a_stale_parent_epoch() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let before = fixture.set().await;
    let services: Api<Service> = Api::namespaced(fixture.client.clone(), NAMESPACE);
    let name = resources::write_service_name(NAME);
    let mut newer = services.get(&name).await.unwrap();
    newer.metadata.annotations.as_mut().unwrap().insert(
        resources::PUBLICATION_EPOCH.into(),
        (before.status.as_ref().unwrap().configuration_epoch.unwrap() + 1).to_string(),
    );
    let newer = services
        .replace(&name, &PostParams::default(), &newer)
        .await
        .unwrap();
    let observation = fixture.controller.observe(NAME).await.unwrap();
    let plan = evaluate(&observation, &support::settings());
    assert!(matches!(plan, Plan::Blocked(_)));
    assert!(fixture
        .controller
        .apply(&observation, plan)
        .await
        .unwrap_err()
        .is::<StaleObservation>());
    assert_eq!(fixture.set().await, before);
    assert_eq!(services.get(&name).await.unwrap(), newer);
    assert!(fixture
        .fm
        .observe()
        .await
        .unwrap()
        .unwrap()
        .status
        .error
        .is_none());
    fixture.api.check();
}

#[tokio::test]
async fn discovery_binding_cas_precedes_projection_and_native_configuration() {
    let fixture = Fixture::new().await;
    for _ in 0..3 {
        fixture.controller.reconcile(NAME).await.unwrap();
    }
    let observation = fixture.controller.observe(NAME).await.unwrap();
    let unbound = observation
        .set
        .status
        .as_ref()
        .unwrap()
        .allocation
        .as_ref()
        .unwrap();
    assert!(unbound.fm.address.is_none());
    assert!(unbound.fm.service_uid.is_none());
    let service = observation.fm_service.as_ref().unwrap();
    let uid = service.uid().unwrap();
    let plan = evaluate(&observation, &support::settings());
    assert!(matches!(plan, Plan::Status(_)));
    fixture.api.conflict_next(Kind::Set, true);
    assert!(fixture.controller.apply(&observation, plan).await.is_err());
    let current = fixture.controller.observe(NAME).await.unwrap();
    assert_eq!(
        current.fm_service.as_ref().unwrap().uid(),
        Some(uid.clone())
    );
    assert!(current.fm_endpoints.is_none());
    assert!(current.pods.iter().all(Option::is_none));
    assert_eq!(fixture.fm.starts.load(Ordering::SeqCst), 0);
    fixture.api.lose_next_response(Kind::Set, true);
    assert!(fixture.controller.reconcile(NAME).await.unwrap().changed);
    let bound = fixture.set().await.status.unwrap().allocation.unwrap();
    assert!(bound.matches_reservation(unbound));
    assert_eq!(bound.fm.service_uid.as_ref(), Some(&uid));
    assert!(fixture
        .controller
        .observe(NAME)
        .await
        .unwrap()
        .fm_endpoints
        .is_none());
    fixture.provision().await;
    let observed = fixture.controller.observe(NAME).await.unwrap();
    let endpoints = observed.fm_endpoints.as_ref().unwrap();
    assert_eq!(
        endpoints
            .annotations()
            .get(kuberic_operator::discovery::SERVICE_UID),
        Some(&uid)
    );
    for map in observed.config_maps.iter().flatten() {
        let config: kuberic_node::Config =
            serde_json::from_str(&map.data.as_ref().unwrap()["node.json"]).unwrap();
        assert_eq!(Some(config.fm.address.to_string()), bound.fm.address);
    }
    fixture.api.check();
}

#[tokio::test]
async fn changed_discovery_cannot_rebind_or_ack_native_loss() {
    for corruption in [
        "missing Service",
        "replacement Service",
        "foreign owner",
        "changed listener",
        "extra endpoint",
    ] {
        let fixture = Fixture::new().await;
        fixture.serving().await;
        let baseline = fixture.set().await.status.unwrap();
        let name = kuberic_operator::discovery::name(NAME);
        let services: Api<Service> = Api::namespaced(fixture.client.clone(), NAMESPACE);
        let slices: Api<EndpointSlice> = Api::namespaced(fixture.client.clone(), NAMESPACE);
        if corruption.ends_with("Service") {
            let mut original = services.get(&name).await.unwrap();
            fixture
                .api
                .lose_object(NAMESPACE, Kind::Service, &name, &original.uid().unwrap());
            if corruption == "replacement Service" {
                original.metadata.uid = None;
                original.metadata.resource_version = None;
                services
                    .create(&PostParams::default(), &original)
                    .await
                    .unwrap();
            }
        } else {
            let mut endpoints = slices.get(&name).await.unwrap();
            if corruption == "extra endpoint" {
                endpoints.metadata.name = Some("unowned-fm-endpoint".into());
                endpoints.metadata.uid = None;
                endpoints.metadata.resource_version = None;
                endpoints.metadata.owner_references = None;
                slices
                    .create(&PostParams::default(), &endpoints)
                    .await
                    .unwrap();
            } else {
                if corruption == "foreign owner" {
                    endpoints.metadata.annotations.as_mut().unwrap().insert(
                        kuberic_operator::discovery::HOLDER.into(),
                        uuid::Uuid::new_v4().to_string(),
                    );
                } else {
                    endpoints.endpoints[0].addresses = vec!["127.0.0.9".into()];
                }
                slices
                    .replace(&name, &PostParams::default(), &endpoints)
                    .await
                    .unwrap();
            }
        }
        let before_service = services.get_opt(&name).await.unwrap();
        let before_slice = slices.get_opt(&name).await.unwrap();
        fixture.fm.lose_application(0).await;
        let observation = fixture.controller.observe(NAME).await.unwrap();
        let plan = evaluate(&observation, &support::settings());
        assert!(matches!(plan, Plan::Blocked(_)), "{corruption}: {plan:?}");
        fixture.controller.apply(&observation, plan).await.unwrap();
        assert_eq!(
            fixture.set().await.status.unwrap().allocation,
            baseline.allocation
        );
        assert!(fixture.fm.response().await.is_none());
        assert_eq!(fixture.fm.queued_commands().await, 0);
        assert_eq!(services.get_opt(&name).await.unwrap(), before_service);
        assert_eq!(slices.get_opt(&name).await.unwrap(), before_slice);
        fixture.api.check();
    }
}

#[tokio::test]
async fn stale_owner_cannot_publish_or_withdraw_a_successor_discovery_projection() {
    let fixture = Fixture::new().await;
    for _ in 0..4 {
        fixture.controller.reconcile(NAME).await.unwrap();
    }
    let observation = fixture.controller.observe(NAME).await.unwrap();
    let plan = evaluate(&observation, &support::settings());
    assert_eq!(plan, Plan::CreateFmEndpointSlice);
    let mut successor = fixture.set().await;
    let native = successor
        .status
        .as_mut()
        .unwrap()
        .native_authority
        .as_mut()
        .unwrap();
    native.owner.holder_id = uuid::Uuid::new_v4().to_string();
    native.owner.instance += 1;
    native.owner.generation += 1;
    let successor = Api::<KubericSet>::namespaced(fixture.client.clone(), NAMESPACE)
        .replace_status(NAME, &PostParams::default(), &successor)
        .await
        .unwrap();
    let projection = kuberic_operator::discovery::endpoint_slice(
        &successor,
        successor
            .status
            .as_ref()
            .unwrap()
            .allocation
            .as_ref()
            .unwrap(),
        observation.fm_listener.unwrap(),
    )
    .unwrap();
    let slices: Api<EndpointSlice> = Api::namespaced(fixture.client.clone(), NAMESPACE);
    let projection = slices
        .create(&PostParams::default(), &projection)
        .await
        .unwrap();
    for stale in [plan, Plan::Blocked("paused old discovery publisher".into())] {
        assert!(fixture
            .controller
            .apply(&observation, stale)
            .await
            .unwrap_err()
            .is::<StaleObservation>());
        assert_eq!(fixture.set().await, successor);
        assert_eq!(
            slices.get(&projection.name_any()).await.unwrap(),
            projection
        );
    }
    fixture.api.check();
}

#[tokio::test]
async fn malformed_canonical_authority_cannot_authorize_native_or_publication_work() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let observation = fixture.controller.observe(NAME).await.unwrap();
    let before = fixture.fm.accepted_authority().await;
    for corruption in [
        "missing marker",
        "unknown version",
        "partial configuration",
        "partial discovery",
    ] {
        let mut invalid = observation.clone();
        let status = invalid.set.status.as_mut().unwrap();
        match corruption {
            "missing marker" => status.native_authority = None,
            "unknown version" => status.native_authority.as_mut().unwrap().schema_version += 1,
            "partial configuration" => status.primary_node_id = None,
            "partial discovery" => status.allocation.as_mut().unwrap().fm.service_uid = None,
            _ => unreachable!(),
        }
        assert!(
            matches!(evaluate(&invalid, &support::settings()), Plan::Blocked(_)),
            "{corruption}"
        );
    }
    assert_eq!(fixture.fm.accepted_authority().await, before);
    assert_eq!(fixture.fm.queued_commands().await, 0);
    fixture.api.check();
}

#[tokio::test]
async fn reduced_membership_cannot_discard_or_reallocate_accepted_repair() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    fixture.fm.lose_application(0).await;
    let reconfiguration = fixture.command().await;
    fixture.fm.complete(&reconfiguration).await;
    fixture.drive().await;
    let observation = fixture.controller.observe(NAME).await.unwrap();
    let before = fixture.fm.accepted_authority().await;
    assert_eq!(before.completed.as_ref().unwrap().members.len(), 2);
    assert!(before.repair.as_ref().unwrap().successor.is_some());
    assert!(!matches!(
        evaluate(&observation, &support::settings()),
        Plan::Blocked(_)
    ));
    for corruption in [
        "missing repair",
        "missing successor",
        "reallocated successor",
    ] {
        let mut invalid = observation.clone();
        let authority = invalid
            .set
            .status
            .as_mut()
            .unwrap()
            .native_authority
            .as_mut()
            .unwrap();
        match corruption {
            "missing repair" => authority.repair = None,
            "missing successor" => authority.repair.as_mut().unwrap().successor = None,
            "reallocated successor" => {
                authority
                    .repair
                    .as_mut()
                    .unwrap()
                    .successor
                    .as_mut()
                    .unwrap()
                    .replica_id += 1;
            }
            _ => unreachable!(),
        }
        assert!(
            matches!(evaluate(&invalid, &support::settings()), Plan::Blocked(_)),
            "{corruption}"
        );
    }
    assert_eq!(fixture.fm.accepted_authority().await, before);
    fixture.api.check();
}

#[tokio::test]
async fn native_loss_ack_and_command_wait_for_exact_parent_authority_acceptance() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let before = fixture.fm.accepted_authority().await;
    let message = fixture.fm.loss_message(1).await;
    fixture.fm.deliver(1, &message).await;
    let observed = fixture.controller.observe(NAME).await.unwrap();
    let proposal = observed
        .fm
        .as_ref()
        .unwrap()
        .native_work
        .as_ref()
        .unwrap()
        .clone();
    assert_eq!(proposal.before(), &before);
    assert!(matches!(
        proposal.after().accepted,
        Some(kuberic_fm::AcceptedIntent::Loss { .. })
    ));
    let plan = evaluate(&observed, &support::settings());
    assert!(matches!(plan, Plan::Status(_)));
    fixture.api.conflict_next(Kind::Set, true);
    assert!(fixture.controller.apply(&observed, plan).await.is_err());
    assert_eq!(fixture.fm.accepted_authority().await, before);
    assert!(fixture.fm.response().await.is_none());
    assert_eq!(fixture.fm.queued_commands().await, 0);
    let current = fixture.controller.observe(NAME).await.unwrap();
    assert_eq!(
        current.fm.as_ref().unwrap().native_work.as_ref(),
        Some(&proposal)
    );
    fixture.api.lose_next_response(Kind::Set, true);
    assert!(fixture.controller.reconcile(NAME).await.unwrap().changed);
    let accepted = fixture.set().await.status.unwrap();
    assert!(matches!(
        accepted.native_authority.as_ref().unwrap().accepted,
        Some(kuberic_operator::AcceptedNativeIntent::Loss { .. })
    ));
    assert_eq!(
        accepted.configuration_epoch,
        before
            .completed
            .as_ref()
            .map(|completed| completed.configuration_epoch)
    );
    assert_eq!(fixture.fm.accepted_authority().await, before);
    assert!(fixture.fm.response().await.is_none());
    assert_eq!(fixture.fm.queued_commands().await, 0);
    fixture.drive().await;
    assert!(fixture.fm.response().await.is_some());
    assert_eq!(fixture.fm.accepted_authority().await, *proposal.after());
    assert_eq!(fixture.fm.queued_commands().await, 1);
    assert_disabled(&fixture).await;
    fixture.api.check();
}

#[tokio::test]
async fn changed_owner_fences_native_and_failure_effects_without_erasing_canonical_state() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    fixture.fm.lose_application(0).await;
    let observation = fixture.controller.observe(NAME).await.unwrap();
    let plan = evaluate(&observation, &support::settings());
    assert!(matches!(plan, Plan::Status(_)));
    let before = fixture.fm.accepted_authority().await;
    let mut successor = fixture.set().await;
    let owner = &mut successor
        .status
        .as_mut()
        .unwrap()
        .native_authority
        .as_mut()
        .unwrap()
        .owner;
    owner.holder_id = uuid::Uuid::new_v4().to_string();
    owner.instance += 1;
    owner.generation += 1;
    let accepted = Api::<KubericSet>::namespaced(fixture.client.clone(), NAMESPACE)
        .replace_status(NAME, &PostParams::default(), &successor)
        .await
        .unwrap();
    for stale in [plan, Plan::Blocked("paused old native worker".into())] {
        let error = fixture
            .controller
            .apply(&observation, stale)
            .await
            .unwrap_err();
        assert!(error.is::<StaleObservation>());
        assert_eq!(fixture.set().await, accepted);
        assert_eq!(fixture.fm.accepted_authority().await, before);
        assert!(fixture
            .fm
            .observe()
            .await
            .unwrap()
            .unwrap()
            .status
            .error
            .is_none());
    }
    fixture.api.check();
}

#[tokio::test]
async fn scripted_candidate_redirection_routes_only_final_native_primary_and_composes_with_repair()
{
    use fube_ra::protocol::*;

    let fixture = Fixture::new().await;
    fixture.serving().await;
    let cohort = fixture.set().await.status.unwrap().cohort().unwrap();
    fixture.fm.lose_primary().await;
    fixture.drive().await;
    assert_disabled(&fixture).await;
    let original = fixture.command().await;
    assert_eq!(original.node, 0);
    let intent = decode_do_reconfiguration(&original.message).unwrap().0;
    let report = change_configuration_message(
        &kuberic_tests::fm::candidate_change(
            &intent,
            &cohort.fm_config().unwrap().nodes[2]
                .identity
                .native()
                .unwrap(),
        ),
        Owner::Fm,
    )
    .unwrap();
    let acknowledgement = fixture.deliver(original.node, &report).await.unwrap();
    fixture.drive().await;
    assert_disabled(&fixture).await;
    let redirected = fixture.command().await;
    assert_eq!(redirected.node, 2);
    kuberic_tests::fm::assert_message_eq(
        &fixture.deliver(original.node, &report).await.unwrap(),
        &acknowledgement,
    );
    fixture
        .fm
        .deliver(
            original.node,
            &support::native_completion(&original.message),
        )
        .await;
    fixture.drive().await;
    assert_disabled(&fixture).await;
    let pending = fixture.set().await.status.unwrap();
    assert_eq!(pending.phase, ControllerPhase::Reconfiguring);
    assert_eq!(
        pending.primary_node_id.as_ref(),
        Some(&cohort.allocation.nodes[1].node_id)
    );
    fixture.fm.complete(&redirected).await;
    fixture.restore().await;
    fixture.drive().await;
    let repaired = fixture.set().await.status.unwrap();
    assert_eq!(repaired.cohort().as_ref(), Some(&cohort));
    assert_eq!(
        repaired.primary_node_id.as_ref(),
        Some(&cohort.allocation.nodes[2].node_id)
    );
    assert_eq!(repaired.target_primary_node_id, repaired.primary_node_id);
    assert_eq!(
        selector(&fixture).await.unwrap().get(POD_UID),
        Some(&cohort.bindings[2].pod_uid)
    );
    request_switchover(&fixture, Some(cohort.allocation.nodes[1].node_id.clone())).await;
    fixture.drive().await;
    assert_disabled(&fixture).await;
    let handoff = fixture.command().await;
    fixture.fm.complete(&handoff).await;
    fixture.drive().await;
    assert_eq!(
        fixture.set().await.status.unwrap().primary_node_id.as_ref(),
        Some(&cohort.allocation.nodes[1].node_id)
    );
    assert_eq!(fixture.fm.starts.load(Ordering::SeqCst), 1);
    fixture.api.check();
}

async fn selector(fixture: &Fixture) -> Option<BTreeMap<String, String>> {
    Api::<Service>::namespaced(fixture.client.clone(), NAMESPACE)
        .get(&resources::write_service_name(NAME))
        .await
        .unwrap()
        .spec
        .unwrap()
        .selector
}

async fn assert_disabled(fixture: &Fixture) {
    assert_eq!(
        selector(fixture).await,
        Some(resources::disabled_selector(&fixture.set().await).unwrap())
    );
}

async fn request_switchover(fixture: &Fixture, target: Option<String>) {
    let mut set = fixture.set().await;
    set.status.as_mut().unwrap().target_primary_node_id = target;
    Api::<KubericSet>::namespaced(fixture.client.clone(), NAMESPACE)
        .replace_status(NAME, &PostParams::default(), &set)
        .await
        .unwrap();
}

async fn prepare_handoff(fixture: &Fixture, target: &str) -> kuberic_operator::Observation {
    request_switchover(fixture, Some(target.into())).await;
    fixture.controller.reconcile(NAME).await.unwrap();
    fixture.controller.reconcile(NAME).await.unwrap();
    let observation = fixture.controller.observe(NAME).await.unwrap();
    assert!(matches!(
        evaluate(&observation, &support::settings()),
        Plan::Switchover { .. }
    ));
    observation
}

#[tokio::test]
async fn handoff_cas_conflicts_and_ambiguous_writes_never_execute_uncommitted_intent() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let original = fixture.set().await.status.unwrap();
    let cohort = original.cohort().unwrap();
    let target = &cohort.allocation.nodes[2].node_id;
    let observation = prepare_handoff(&fixture, target).await;
    let proposed = fixture
        .fm
        .propose_switchover(&cohort, target, original.configuration_epoch.unwrap())
        .await
        .unwrap();
    fixture.api.conflict_next(Kind::Set, true);
    let error = fixture
        .controller
        .apply(&observation, evaluate(&observation, &support::settings()))
        .await
        .unwrap_err();
    assert!(
        matches!(error.downcast_ref::<kube::Error>(), Some(kube::Error::Api(response)) if response.code == 409)
    );
    assert!(fixture.set().await.status.unwrap().switchover.is_none());
    let native = fixture.fm.observe().await.unwrap().unwrap().status;
    assert_eq!(native.phase, kuberic_fm::Phase::Serving);
    assert!(native.switchover.is_none());
    assert_eq!(native.configuration_epoch, original.configuration_epoch);

    fixture.api.fail_next_response(Kind::Set, true);
    assert!(fixture.controller.reconcile(NAME).await.is_err());
    assert!(fixture.set().await.status.unwrap().switchover.is_none());
    assert!(fixture
        .fm
        .observe()
        .await
        .unwrap()
        .unwrap()
        .status
        .switchover
        .is_none());

    fixture.api.lose_next_response(Kind::Set, true);
    assert!(fixture.recreate().reconcile(NAME).await.unwrap().changed);
    let accepted = fixture.set().await.status.unwrap();
    assert_eq!(accepted.switchover, Some((&proposed).into()));
    assert_eq!(accepted.configuration_epoch, original.configuration_epoch);
    assert_eq!(accepted.primary_node_id, original.primary_node_id);
    assert!(fixture
        .fm
        .observe()
        .await
        .unwrap()
        .unwrap()
        .status
        .switchover
        .is_none());
    assert_disabled(&fixture).await;

    // A competing pure proposal must not discard the CAS winner's exact description.
    fixture
        .fm
        .propose_switchover(
            &cohort,
            &cohort.allocation.nodes[0].node_id,
            original.configuration_epoch.unwrap(),
        )
        .await
        .unwrap();
    fixture.recreate().reconcile(NAME).await.unwrap();
    let command = fixture.command().await;
    let native = fixture.fm.observe().await.unwrap().unwrap().status;
    assert_eq!(native.switchover, Some(proposed.clone()));
    assert_eq!(fixture.fm.retry().await, command);
    fixture.fm.complete(&command).await;

    fixture.api.conflict_next(Kind::Set, true);
    assert!(fixture.controller.reconcile(NAME).await.is_err());
    let pending = fixture.set().await.status.unwrap();
    assert_eq!(pending.switchover, Some((&proposed).into()));
    assert_eq!(pending.configuration_epoch, original.configuration_epoch);
    assert_disabled(&fixture).await;
    fixture.api.lose_next_response(Kind::Set, true);
    assert!(fixture.controller.reconcile(NAME).await.unwrap().changed);
    let completed = fixture.set().await.status.unwrap();
    assert!(completed.switchover.unwrap().completed);
    assert_eq!(
        completed.configuration_epoch,
        Some(proposed.configuration_epoch)
    );
    assert_eq!(completed.primary_node_id.as_ref(), Some(target));
    assert!(completed.service_endpoint.is_none());
    assert_disabled(&fixture).await;
    fixture.drive().await;
    assert_eq!(
        fixture.set().await.status.unwrap().primary_node_id.as_ref(),
        Some(target)
    );
    fixture.api.check();
}

#[tokio::test]
async fn stale_handoff_execution_and_blocking_cannot_invalidate_current_authority() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let cohort = fixture.set().await.status.unwrap().cohort().unwrap();
    prepare_handoff(&fixture, &cohort.allocation.nodes[0].node_id).await;
    fixture.controller.reconcile(NAME).await.unwrap();
    let observation = fixture.controller.observe(NAME).await.unwrap();
    let plan = evaluate(&observation, &support::settings());
    assert!(matches!(plan, Plan::ExecuteSwitchover(_)));
    fixture
        .controller
        .apply(&observation, plan.clone())
        .await
        .unwrap();
    let command = fixture.command().await;
    fixture.fm.complete(&command).await;
    fixture.drive().await;
    let completed = fixture.set().await.status.unwrap();
    for stale in [plan, Plan::Blocked("paused old handoff worker".into())] {
        let error = fixture
            .controller
            .apply(&observation, stale)
            .await
            .unwrap_err();
        assert!(error.is::<StaleObservation>());
        assert_eq!(fixture.set().await.status.as_ref(), Some(&completed));
        assert_eq!(
            fixture.fm.observe().await.unwrap().unwrap().status.phase,
            kuberic_fm::Phase::Serving
        );
    }
    fixture.api.check();
}

#[tokio::test]
async fn loss_after_handoff_cas_blocks_without_erasing_or_replanning_accepted_authority() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let cohort = fixture.set().await.status.unwrap().cohort().unwrap();
    prepare_handoff(&fixture, &cohort.allocation.nodes[2].node_id).await;
    fixture.controller.reconcile(NAME).await.unwrap();
    let accepted = fixture.set().await.status.unwrap();
    fixture.fm.lose_application(0).await;
    let outcome = fixture.controller.reconcile(NAME).await.unwrap();
    assert!(outcome.blocked.is_some());
    let blocked = fixture.set().await.status.unwrap();
    assert_eq!(blocked.switchover, accepted.switchover);
    assert_eq!(blocked.primary_node_id, accepted.primary_node_id);
    assert_eq!(blocked.configuration_epoch, accepted.configuration_epoch);
    assert!(fixture
        .fm
        .observe()
        .await
        .unwrap()
        .unwrap()
        .status
        .switchover
        .is_none());
    assert_disabled(&fixture).await;
    fixture.api.check();
}

#[tokio::test]
async fn status_target_withdraws_routing_before_handoff_and_retries_with_original_backend() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let original = fixture.set().await;
    let cohort = original.status.as_ref().unwrap().cohort().unwrap();
    let target = cohort.allocation.nodes[2].node_id.clone();
    request_switchover(&fixture, Some(target.clone())).await;
    let observation = fixture.controller.observe(NAME).await.unwrap();
    let plan = evaluate(&observation, &support::settings());
    assert_eq!(
        plan,
        Plan::Route(resources::disabled_selector(&original).unwrap())
    );
    assert!(fixture
        .fm
        .observe()
        .await
        .unwrap()
        .unwrap()
        .status
        .switchover
        .is_none());
    fixture.controller.apply(&observation, plan).await.unwrap();
    assert_disabled(&fixture).await;
    fixture.api.lose_next_response(Kind::Set, true);
    assert!(fixture.controller.reconcile(NAME).await.is_err());
    fixture.drive().await;
    let switching = fixture.set().await.status.unwrap();
    assert_eq!(switching.phase, ControllerPhase::Switching);
    assert_eq!(
        switching.primary_node_id,
        original.status.as_ref().unwrap().primary_node_id
    );
    assert!(switching.service_endpoint.is_none());
    assert!(!switching.switchover.unwrap().completed);
    let command = fixture.command().await;
    assert_eq!(command.node, 1);
    let recreated = fixture.recreate();
    assert!(!recreated.reconcile(NAME).await.unwrap().changed);
    assert_eq!(fixture.fm.retry().await, command);
    fixture.fm.complete(&command).await;
    fixture.drive().await;
    let complete = fixture.set().await.status.unwrap();
    assert_eq!(complete.phase, ControllerPhase::Serving);
    assert_eq!(complete.primary_node_id, Some(target.clone()));
    assert_eq!(complete.target_primary_node_id, Some(target));
    assert!(complete.switchover.as_ref().unwrap().completed);
    assert_eq!(complete.cohort(), Some(cohort.clone()));
    assert_eq!(
        selector(&fixture).await.unwrap().get(POD_UID),
        Some(&cohort.bindings[2].pod_uid)
    );
    assert!(!fixture.controller.reconcile(NAME).await.unwrap().changed);
    assert_eq!(fixture.fm.starts.load(Ordering::SeqCst), 1);
    fixture.api.check();
}

#[tokio::test]
async fn switchover_refuses_foreign_targets_cancellation_retargeting_and_stale_effects() {
    for fault in 0..4 {
        let fixture = Fixture::new().await;
        fixture.serving().await;
        let cohort = fixture.set().await.status.unwrap().cohort().unwrap();
        if fault == 0 {
            request_switchover(&fixture, Some("foreign".into())).await;
        } else {
            request_switchover(&fixture, Some(cohort.allocation.nodes[0].node_id.clone())).await;
            fixture.drive().await;
            if fault == 3 {
                let command = fixture.command().await;
                fixture.fm.complete(&command).await;
            }
            request_switchover(
                &fixture,
                if fault == 1 {
                    None
                } else {
                    Some(cohort.allocation.nodes[2].node_id.clone())
                },
            )
            .await;
        }
        let outcome = fixture.controller.reconcile(NAME).await.unwrap();
        assert!(outcome.blocked.is_some(), "fault {fault}");
        assert_disabled(&fixture).await;
        fixture.api.check();
    }
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let cohort = fixture.set().await.status.unwrap().cohort().unwrap();
    request_switchover(&fixture, Some(cohort.allocation.nodes[0].node_id.clone())).await;
    fixture.controller.reconcile(NAME).await.unwrap();
    fixture.controller.reconcile(NAME).await.unwrap();
    let observation = fixture.controller.observe(NAME).await.unwrap();
    let plan = evaluate(&observation, &support::settings());
    assert!(matches!(plan, Plan::Switchover { .. }));
    request_switchover(&fixture, Some(cohort.allocation.nodes[2].node_id.clone())).await;
    let error = fixture
        .controller
        .apply(&observation, plan)
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<StaleObservation>(),
        Some(&StaleObservation::Resources)
    );
    assert!(fixture
        .fm
        .observe()
        .await
        .unwrap()
        .unwrap()
        .status
        .switchover
        .is_none());
    fixture.api.check();
}

#[tokio::test]
async fn edited_handoff_receipts_never_grant_native_completion_or_another_transfer() {
    for fault in 0..3 {
        let fixture = Fixture::new().await;
        fixture.serving().await;
        let cohort = fixture.set().await.status.unwrap().cohort().unwrap();
        request_switchover(&fixture, Some(cohort.allocation.nodes[0].node_id.clone())).await;
        fixture.drive().await;
        let mut set = fixture.set().await;
        let receipt = set.status.as_mut().unwrap().switchover.as_mut().unwrap();
        match fault {
            0 => receipt.configuration_epoch += 1,
            1 => receipt.source_node_id = cohort.allocation.nodes[2].node_id.clone(),
            _ => receipt.completed = true,
        }
        Api::<KubericSet>::namespaced(fixture.client.clone(), NAMESPACE)
            .replace_status(NAME, &PostParams::default(), &set)
            .await
            .unwrap();
        let result = fixture.controller.reconcile(NAME).await.unwrap();
        assert!(result.blocked.is_some(), "fault {fault}");
        assert_disabled(&fixture).await;
        fixture.api.check();
    }
}

#[tokio::test]
async fn completed_handoffs_compose_with_each_app_loss_repair_and_new_status_requests() {
    for victim in 0..3 {
        let fixture = Fixture::new().await;
        fixture.serving().await;
        let cohort = fixture.set().await.status.unwrap().cohort().unwrap();
        request_switchover(&fixture, Some(cohort.allocation.nodes[0].node_id.clone())).await;
        fixture.drive().await;
        let first = fixture.command().await;
        fixture.fm.complete(&first).await;
        fixture.drive().await;
        let receipt = fixture.set().await.status.unwrap().switchover.unwrap();
        fixture.fm.lose_application(victim).await;
        fixture.drive().await;
        let removal = fixture.command().await;
        fixture.fm.complete(&removal).await;
        fixture.restore().await;
        fixture.drive().await;
        fixture.drive().await;
        let repaired = fixture.set().await.status.unwrap();
        assert_eq!(repaired.target_primary_node_id, repaired.primary_node_id);
        assert_eq!(repaired.switchover.as_ref(), Some(&receipt));
        assert!(repaired.configuration_epoch.unwrap() > receipt.configuration_epoch);
        for target in [victim, (victim + 1) % 3, victim] {
            request_switchover(
                &fixture,
                Some(cohort.allocation.nodes[target].node_id.clone()),
            )
            .await;
            fixture.drive().await;
            assert_disabled(&fixture).await;
            let switching = fixture.set().await.status.unwrap();
            assert_eq!(switching.phase, ControllerPhase::Switching);
            assert!(switching.service_endpoint.is_none());
            let accepted = switching.switchover.as_ref().unwrap();
            assert_eq!(
                Some(accepted.previous_configuration_epoch),
                switching.configuration_epoch
            );
            assert!(!accepted.completed);
            let command = fixture.command().await;
            fixture.fm.complete(&command).await;
            fixture.drive().await;
            let complete = fixture.set().await.status.unwrap();
            assert_eq!(complete.phase, ControllerPhase::Serving);
            assert_eq!(complete.primary_node_id, complete.target_primary_node_id);
            assert_eq!(
                complete.primary_node_id.as_ref(),
                Some(&cohort.allocation.nodes[target].node_id)
            );
            assert_eq!(
                complete.configuration_epoch,
                Some(accepted.configuration_epoch)
            );
            assert!(complete.switchover.unwrap().completed);
            assert_eq!(
                selector(&fixture).await.unwrap().get(POD_UID),
                Some(&cohort.bindings[target].pod_uid)
            );
        }
        fixture.api.check();
    }
}

#[tokio::test]
async fn completed_repair_fences_a_previously_planned_handoff_effect_and_backend_command() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let cohort = fixture.set().await.status.unwrap().cohort().unwrap();
    let target = &cohort.allocation.nodes[2].node_id;
    request_switchover(&fixture, Some(target.clone())).await;
    fixture.controller.reconcile(NAME).await.unwrap();
    fixture.controller.reconcile(NAME).await.unwrap();
    let observation = fixture.controller.observe(NAME).await.unwrap();
    let plan = evaluate(&observation, &support::settings());
    let Plan::Switchover {
        previous_configuration_epoch,
        ..
    } = &plan
    else {
        panic!("{plan:?}")
    };
    fixture.fm.lose_application(0).await;
    let removal = fixture.command().await;
    fixture.fm.complete(&removal).await;
    fixture.restore().await;
    assert!(fixture
        .fm
        .propose_switchover(&cohort, target, *previous_configuration_epoch)
        .await
        .is_err());
    let error = fixture
        .controller
        .apply(&observation, plan)
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<StaleObservation>(),
        Some(&StaleObservation::Resources)
    );
    assert_eq!(
        selector(&fixture).await.unwrap().get(POD_UID),
        Some(&cohort.bindings[1].pod_uid)
    );
    fixture.api.check();
}

#[tokio::test]
async fn primary_application_failover_withdraws_then_routes_only_native_completed_original_primary()
{
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let original = fixture.set().await.status.unwrap().cohort().unwrap();
    fixture.fm.lose_primary().await;
    fixture.drive().await;
    assert_disabled(&fixture).await;
    let status = fixture.set().await.status.unwrap();
    assert_eq!(status.phase, ControllerPhase::Reconfiguring);
    assert_eq!(
        status.primary_node_id.as_ref(),
        Some(&original.allocation.nodes[1].node_id)
    );
    assert!(status.service_endpoint.is_none());
    let command = fixture.command().await;
    fixture.drive().await;
    assert_disabled(&fixture).await;
    fixture.fm.complete(&command).await;
    fixture.drive().await;
    let status = fixture.set().await.status.unwrap();
    assert_eq!(status.phase, ControllerPhase::Restoring);
    assert_eq!(status.cohort().unwrap(), original);
    assert_eq!(
        status.primary_node_id.as_ref(),
        Some(&original.allocation.nodes[0].node_id)
    );
    assert_eq!(
        selector(&fixture).await.unwrap().get(POD_UID),
        Some(&original.bindings[0].pod_uid)
    );
    assert_eq!(fixture.fm.starts.load(Ordering::SeqCst), 1);
    fixture.restore().await;
    fixture.drive().await;
    assert_eq!(
        fixture.set().await.status.unwrap().phase,
        ControllerPhase::Serving
    );
    fixture.api.check();
}

#[tokio::test]
async fn secondary_application_repair_keeps_exact_primary_routing_until_final_admission() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let original = fixture.set().await.status.unwrap();
    let selected = selector(&fixture).await;
    fixture.fm.lose_application(0).await;
    for _ in 0..4 {
        fixture.drive().await;
        let status = fixture.set().await.status.unwrap();
        assert_eq!(status.phase, ControllerPhase::Restoring);
        assert_eq!(status.cohort(), original.cohort());
        assert_eq!(status.primary_node_id, original.primary_node_id);
        assert_eq!(status.service_endpoint, original.service_endpoint);
        assert_eq!(selector(&fixture).await, selected);
        let command = fixture.command().await;
        fixture.fm.complete(&command).await;
    }
    fixture.drive().await;
    assert_eq!(
        fixture.set().await.status.unwrap().phase,
        ControllerPhase::Serving
    );
    assert_eq!(selector(&fixture).await, selected);
    let service = Api::<Service>::namespaced(fixture.client.clone(), NAMESPACE)
        .get(&resources::write_service_name(NAME))
        .await
        .unwrap();
    let completed = fixture
        .set()
        .await
        .status
        .unwrap()
        .configuration_epoch
        .unwrap();
    assert!(Some(completed) > original.configuration_epoch);
    assert_eq!(
        service.annotations().get(resources::PUBLICATION_EPOCH),
        Some(&completed.to_string())
    );
    fixture.api.check();
}

async fn delete<K>(api: &Api<K>, object: &K)
where
    K: kube::Resource<DynamicType = ()> + Clone + std::fmt::Debug + serde::de::DeserializeOwned,
{
    api.delete(
        &object.name_any(),
        &DeleteParams {
            preconditions: Some(Preconditions {
                uid: object.uid(),
                resource_version: object.resource_version(),
            }),
            ..DeleteParams::default()
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn bootstrap_observes_pods_but_native_replies_alone_authorize_routing() {
    let fixture = Fixture::new().await;
    fixture.drive().await;
    assert_eq!(fixture.pods().await.len(), 3);
    assert_eq!(fixture.fm.starts.load(Ordering::SeqCst), 0);
    let pods = fixture.pods().await;
    for (index, pod) in pods.iter().take(2).enumerate() {
        support::publish_ip(
            &fixture.client,
            pod,
            &format!("127.0.0.{}", index + 2),
            true,
        )
        .await;
    }
    fixture.drive().await;
    assert!(fixture.set().await.status.unwrap().bindings.is_none());
    assert_eq!(fixture.fm.starts.load(Ordering::SeqCst), 0);
    for pod in &pods {
        let map = Api::<ConfigMap>::namespaced(fixture.client.clone(), NAMESPACE)
            .get(&pod.name_any())
            .await
            .unwrap();
        assert!(map.data.unwrap().is_empty());
        assert_eq!(
            pod.spec.as_ref().unwrap().restart_policy.as_deref(),
            Some("Never")
        );
    }
    support::publish_ip(&fixture.client, &pods[2], "127.0.0.4", false).await;
    fixture.drive().await;
    let set = fixture.set().await;
    let cohort = set.status.as_ref().unwrap().cohort().unwrap();
    assert_eq!(fixture.fm.starts.load(Ordering::SeqCst), 1);
    assert_disabled(&fixture).await;
    assert_eq!(set.status.unwrap().phase, ControllerPhase::Starting);
    for (index, node) in cohort.allocation.nodes.iter().enumerate() {
        let map = Api::<ConfigMap>::namespaced(fixture.client.clone(), NAMESPACE)
            .get(&node.config_map_name)
            .await
            .unwrap();
        assert_eq!(map.immutable, Some(true));
        let config: kuberic_node::Config =
            serde_json::from_str(&map.data.unwrap()["node.json"]).unwrap();
        config.validate().unwrap();
        assert_eq!(
            config.node.address.ip().to_string(),
            cohort.bindings[index].ip
        );
        assert_eq!(config.peers.len(), 2);
        assert_eq!(config.node.identity.id, node.node_id);
        assert_eq!(
            config.run_directory.file_name().unwrap(),
            cohort.bindings[index].pod_uid.as_str()
        );
    }
    fixture.fm.bootstrap().await;
    for _ in 0..3 {
        let command = fixture.command().await;
        fixture.fm.complete(&command).await;
        fixture.drive().await;
        assert_disabled(&fixture).await;
    }
    let final_configuration = fixture.command().await;
    fixture.drive().await;
    assert_disabled(&fixture).await;
    fixture.fm.complete(&final_configuration).await;
    fixture.drive().await;
    let set = fixture.set().await;
    assert_eq!(set.status.as_ref().unwrap().phase, ControllerPhase::Serving);
    assert_eq!(
        set.status.unwrap().service_endpoint.as_deref(),
        Some("client://opaque-original-primary")
    );
    assert_eq!(
        selector(&fixture).await.unwrap().get(POD_UID),
        Some(&cohort.bindings[1].pod_uid)
    );
    let recreated = Reconciler::new(
        fixture.client.clone(),
        support::settings(),
        fixture.fm.clone(),
        fixture.processes.clone(),
    )
    .unwrap();
    assert!(!recreated.reconcile(NAME).await.unwrap().changed);
    assert_eq!(fixture.fm.starts.load(Ordering::SeqCst), 1);
    fixture.api.check();
}

#[tokio::test]
async fn publication_rejects_missing_foreign_or_duplicate_exact_native_membership() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let original = fixture.controller.observe(NAME).await.unwrap();
    for fault in 0..4 {
        let mut observation = original.clone();
        let status = &mut observation.fm.as_mut().unwrap().status;
        if fault == 0 {
            status.completed_configuration = None;
        } else {
            let completed = status.completed_configuration.as_mut().unwrap();
            let member = completed
                .members
                .keys()
                .find(|node| *node != &completed.primary_node_id)
                .unwrap()
                .clone();
            match fault {
                1 => {
                    let replica = completed.members.remove(&member).unwrap();
                    completed.members.insert("foreign".into(), replica);
                }
                2 => {
                    completed.members.get_mut(&member).unwrap().replica_id =
                        completed.members[&completed.primary_node_id].replica_id;
                }
                _ => {
                    completed.members.remove(&member);
                }
            }
        }
        assert!(matches!(
            evaluate(&observation, &support::settings()),
            Plan::Blocked(_)
        ));
    }
    assert_eq!(fixture.set().await, original.set);
    fixture.api.check();
}

#[tokio::test]
async fn bootstrap_completion_cas_precedes_routing_through_conflicts_and_lost_replies() {
    let fixture = Fixture::new().await;
    fixture.provision().await;
    fixture.create_native().await;
    let native = fixture.fm.observe().await.unwrap().unwrap().status;
    let observation = fixture.controller.observe(NAME).await.unwrap();
    let plan = evaluate(&observation, &support::settings());
    let Plan::Status(completion) = &plan else {
        panic!("completion must precede routing: {plan:?}");
    };
    assert_eq!(completion.configuration_epoch, native.configuration_epoch);
    assert_eq!(
        completion.primary_node_id.as_ref(),
        Some(&native.primary_node_id)
    );
    assert!(completion.service_endpoint.is_none());
    assert_ne!(completion.phase, ControllerPhase::Serving);

    fixture.api.conflict_next(Kind::Set, true);
    assert!(fixture
        .controller
        .apply(&observation, plan.clone())
        .await
        .is_err());
    let uncommitted = fixture.set().await.status.unwrap();
    assert!(uncommitted.configuration_epoch.is_none());
    assert!(uncommitted.primary_node_id.is_none());
    assert_disabled(&fixture).await;

    fixture.api.lose_next_response(Kind::Set, true);
    assert!(fixture.recreate().reconcile(NAME).await.unwrap().changed);
    assert_eq!(
        fixture.set().await.status.as_ref(),
        Some(completion.as_ref())
    );
    assert_disabled(&fixture).await;
    let committed = fixture.controller.observe(NAME).await.unwrap();
    let acceptance = evaluate(&committed, &support::settings());
    assert!(matches!(acceptance, Plan::Native(_)));
    fixture
        .controller
        .apply(&committed, acceptance)
        .await
        .unwrap();
    let committed = fixture.controller.observe(NAME).await.unwrap();
    let routing = evaluate(&committed, &support::settings());
    assert!(matches!(routing, Plan::Route(_)));
    fixture.controller.apply(&committed, routing).await.unwrap();
    assert_eq!(
        fixture.set().await.status.as_ref(),
        Some(completion.as_ref())
    );
    fixture.drive().await;
    let serving = fixture.set().await.status.unwrap();
    assert_eq!(serving.phase, ControllerPhase::Serving);
    assert_eq!(serving.configuration_epoch, native.configuration_epoch);
    assert_eq!(
        serving.primary_node_id.as_ref(),
        Some(&native.primary_node_id)
    );
    fixture.api.check();
}

#[tokio::test]
async fn loss_and_repair_completion_cas_preserve_valid_routing_and_never_publish_early() {
    for victim in [1, 0] {
        let fixture = Fixture::new().await;
        fixture.serving().await;
        let original = fixture.set().await.status.unwrap();
        let original_selector = selector(&fixture).await;
        fixture.fm.lose_application(victim).await;
        fixture.drive().await;
        let pending = fixture.set().await.status.unwrap();
        let pending_selector = selector(&fixture).await;
        let removal = fixture.command().await;
        fixture.fm.complete(&removal).await;
        let native = fixture.fm.observe().await.unwrap().unwrap().status;
        assert!(native.configuration_epoch > original.configuration_epoch);
        let observation = fixture.controller.observe(NAME).await.unwrap();
        let plan = evaluate(&observation, &support::settings());
        assert!(matches!(plan, Plan::Status(_)));
        fixture.api.conflict_next(Kind::Set, true);
        assert!(fixture.controller.apply(&observation, plan).await.is_err());
        assert_eq!(fixture.set().await.status.as_ref(), Some(&pending));
        assert_eq!(selector(&fixture).await, pending_selector);
        if victim == 1 {
            assert_disabled(&fixture).await;
        } else {
            assert_eq!(pending_selector, original_selector);
        }

        fixture.api.lose_next_response(Kind::Set, true);
        assert!(fixture.controller.reconcile(NAME).await.unwrap().changed);
        let reduced = fixture.set().await.status.unwrap();
        assert_eq!(reduced.configuration_epoch, native.configuration_epoch);
        assert_eq!(
            reduced.primary_node_id.as_ref(),
            Some(&native.primary_node_id)
        );
        assert_eq!(reduced.target_primary_node_id, reduced.primary_node_id);
        assert_eq!(selector(&fixture).await, pending_selector);
        fixture.drive().await;
        let reduced = fixture.set().await.status.unwrap();
        let reduced_selector = selector(&fixture).await;
        assert_eq!(reduced.phase, ControllerPhase::Restoring);
        assert!(reduced.service_endpoint.is_some());

        fixture.restore().await;
        let before_final = fixture.set().await.status.unwrap();
        let repaired = fixture.fm.observe().await.unwrap().unwrap().status;
        assert!(repaired.configuration_epoch > reduced.configuration_epoch);
        let observation = fixture.controller.observe(NAME).await.unwrap();
        let plan = evaluate(&observation, &support::settings());
        assert!(matches!(plan, Plan::Status(_)));
        fixture.api.conflict_next(Kind::Set, true);
        assert!(fixture.controller.apply(&observation, plan).await.is_err());
        assert_eq!(fixture.set().await.status.as_ref(), Some(&before_final));
        assert_eq!(selector(&fixture).await, reduced_selector);
        fixture.api.lose_next_response(Kind::Set, true);
        assert!(fixture.recreate().reconcile(NAME).await.unwrap().changed);
        let committed = fixture.set().await.status.unwrap();
        assert_eq!(committed.configuration_epoch, repaired.configuration_epoch);
        assert_eq!(committed.primary_node_id, reduced.primary_node_id);
        assert_eq!(committed.service_endpoint, reduced.service_endpoint);
        assert_eq!(selector(&fixture).await, reduced_selector);
        fixture.drive().await;
        assert_eq!(
            fixture.set().await.status.unwrap().phase,
            ControllerPhase::Serving
        );
        fixture.api.check();
    }
}

#[tokio::test]
async fn retained_completion_precedes_queued_loss_and_stale_routing_cannot_skip_it() {
    let fixture = Fixture::new().await;
    fixture.provision().await;
    fixture.create_native().await;
    let observation = fixture.controller.observe(NAME).await.unwrap();
    let plan = evaluate(&observation, &support::settings());
    assert!(matches!(plan, Plan::Status(_)));
    fixture.fm.lose_application(0).await;
    let retained = fixture.controller.observe(NAME).await.unwrap();
    assert_eq!(evaluate(&retained, &support::settings()), plan);
    let expected = retained
        .fm
        .as_ref()
        .unwrap()
        .status
        .completed_configuration
        .clone();
    fixture
        .controller
        .apply(&observation, plan.clone())
        .await
        .unwrap();
    assert_disabled(&fixture).await;
    let committed = fixture.set().await.status.unwrap();
    assert_eq!(
        committed.configuration_epoch,
        expected
            .as_ref()
            .map(|completed| completed.configuration_epoch)
    );
    let error = fixture
        .controller
        .apply(&observation, plan)
        .await
        .unwrap_err();
    assert!(error.is::<StaleObservation>());
    let removal = fixture.command().await;
    fixture.fm.complete(&removal).await;
    fixture.restore().await;
    fixture.drive().await;
    let stable = fixture.controller.observe(NAME).await.unwrap();
    let selected = selector(&fixture).await;
    let mut service = stable.service.as_ref().unwrap().clone();
    service.spec.as_mut().unwrap().selector =
        Some(resources::disabled_selector(&stable.set).unwrap());
    Api::<Service>::namespaced(fixture.client.clone(), NAMESPACE)
        .replace(&service.name_any(), &PostParams::default(), &service)
        .await
        .unwrap();
    let observation = fixture.controller.observe(NAME).await.unwrap();
    let routing = evaluate(&observation, &support::settings());
    assert!(matches!(routing, Plan::Route(_)));
    fixture.fm.lose_application(0).await;
    let error = fixture
        .controller
        .apply(&observation, routing)
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<StaleObservation>(),
        Some(&StaleObservation::Premise)
    );
    assert_disabled(&fixture).await;
    let removal = fixture.command().await;
    fixture.fm.complete(&removal).await;
    fixture.restore().await;
    fixture.drive().await;
    assert_eq!(selector(&fixture).await, selected);
    let current = fixture.set().await.status.unwrap();
    assert!(current.configuration_epoch > committed.configuration_epoch);
    fixture.api.check();
}

#[tokio::test]
async fn cohort_uid_ip_loss_and_restart_withdraw_routing_without_replacement() {
    for fault in 0..7 {
        let fixture = Fixture::new().await;
        fixture.serving().await;
        let pod_api: Api<Pod> = Api::namespaced(fixture.client.clone(), NAMESPACE);
        let pod = fixture.pods().await.remove(0);
        match fault {
            0 | 2 => {
                delete(&pod_api, &pod).await;
                fixture
                    .api
                    .lose_object(NAMESPACE, Kind::Pod, &pod.name_any(), &pod.uid().unwrap());
                if fault == 0 {
                    let mut replacement = pod.clone();
                    replacement.metadata.uid = None;
                    replacement.metadata.resource_version = None;
                    replacement.status = None;
                    let replacement = pod_api
                        .create(&PostParams::default(), &replacement)
                        .await
                        .unwrap();
                    support::publish_ip(
                        &fixture.client,
                        &replacement,
                        pod.status.as_ref().unwrap().pod_ip.as_ref().unwrap(),
                        true,
                    )
                    .await;
                }
            }
            1 => {
                support::publish_ip(&fixture.client, &pod, "127.0.0.9", true).await;
            }
            3 => {
                let maps: Api<ConfigMap> = Api::namespaced(fixture.client.clone(), NAMESPACE);
                let mut map = maps.get(&pod.name_any()).await.unwrap();
                delete(&maps, &map).await;
                map.metadata.uid = None;
                map.metadata.resource_version = None;
                maps.create(&PostParams::default(), &map).await.unwrap();
            }
            4 => {
                let mut stopped = pod.clone();
                stopped.status.as_mut().unwrap().phase = Some("Failed".into());
                pod_api
                    .replace_status(&stopped.name_any(), &PostParams::default(), &stopped)
                    .await
                    .unwrap();
            }
            5 => {
                let mut restarted = pod.clone();
                restarted.status.as_mut().unwrap().container_statuses =
                    Some(vec![ContainerStatus {
                        name: "node".into(),
                        restart_count: 1,
                        ..ContainerStatus::default()
                    }]);
                pod_api
                    .replace_status(&restarted.name_any(), &PostParams::default(), &restarted)
                    .await
                    .unwrap();
            }
            6 => {
                let sets: Api<KubericSet> = Api::namespaced(fixture.client.clone(), NAMESPACE);
                let mut set = fixture.set().await;
                set.spec.image = "sample:changed".into();
                sets.replace(NAME, &PostParams::default(), &set)
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let result = fixture.controller.reconcile(NAME).await.unwrap();
        assert!(result.blocked.is_some(), "fault {fault}");
        assert_disabled(&fixture).await;
        assert_eq!(
            fixture.set().await.status.unwrap().phase,
            ControllerPhase::Blocked
        );
        assert_eq!(
            fixture.fm.observe().await.unwrap().unwrap().status.phase,
            kuberic_fm::Phase::ControlUnknown
        );
        assert!(fixture
            .controller
            .reconcile(NAME)
            .await
            .unwrap()
            .blocked
            .is_some());
        assert_eq!(fixture.fm.starts.load(Ordering::SeqCst), 1);
        if fault == 2 {
            assert!(pod_api.get_opt(&pod.name_any()).await.unwrap().is_none());
        }
        fixture.api.check();
    }
}

#[tokio::test]
async fn status_loss_or_new_fm_owner_cannot_adopt_existing_resources() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let fresh_fm = Arc::new(support::ScriptedFm::new());
    let restarted = Reconciler::new(
        fixture.client.clone(),
        support::settings(),
        fresh_fm.clone(),
        fixture.processes.clone(),
    )
    .unwrap();
    assert!(restarted.reconcile(NAME).await.unwrap().blocked.is_some());
    assert_disabled(&fixture).await;
    assert_eq!(fresh_fm.starts.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture.fm.observe().await.unwrap().unwrap().status.phase,
        kuberic_fm::Phase::Serving,
        "withdrawing Kubernetes routing is not proof the old writer stopped"
    );

    let fixture = Fixture::new().await;
    fixture.serving().await;
    let sets: Api<KubericSet> = Api::namespaced(fixture.client.clone(), NAMESPACE);
    let mut set = fixture.set().await;
    set.status = None;
    sets.replace_status(NAME, &PostParams::default(), &set)
        .await
        .unwrap();
    assert!(fixture
        .controller
        .reconcile(NAME)
        .await
        .unwrap()
        .blocked
        .is_some());
    assert_disabled(&fixture).await;
    assert_eq!(fixture.fm.starts.load(Ordering::SeqCst), 1);
    fixture.api.check();
}

#[tokio::test]
async fn foreign_owned_objects_and_namespaces_are_never_mutated_or_adopted() {
    let fixture = Fixture::new().await;
    fixture.controller.reconcile(NAME).await.unwrap();
    let services: Api<Service> = Api::namespaced(fixture.client.clone(), NAMESPACE);
    let foreign = services
        .create(
            &PostParams::default(),
            &Service {
                metadata: ObjectMeta {
                    name: Some(resources::write_service_name(NAME)),
                    ..ObjectMeta::default()
                },
                spec: Some(ServiceSpec {
                    selector: Some(BTreeMap::from([("app".into(), "foreign".into())])),
                    ..ServiceSpec::default()
                }),
                ..Service::default()
            },
        )
        .await
        .unwrap();
    assert!(fixture
        .controller
        .reconcile(NAME)
        .await
        .unwrap()
        .blocked
        .is_some());
    let unchanged = services.get(&foreign.name_any()).await.unwrap();
    assert_eq!(unchanged, foreign);
    assert!(fixture.pods().await.is_empty());
    let other: Api<Pod> = Api::namespaced(fixture.client.clone(), "other-namespace");
    let unrelated = other
        .create(
            &PostParams::default(),
            &Pod {
                metadata: ObjectMeta {
                    name: Some("sample-node-1".into()),
                    ..ObjectMeta::default()
                },
                ..Pod::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(other.get("sample-node-1").await.unwrap(), unrelated);
    fixture.api.check();
}

#[tokio::test]
async fn committed_status_survives_lost_response_and_config_conflict_never_means_completion() {
    let fixture = Fixture::new().await;
    fixture.controller.reconcile(NAME).await.unwrap();
    fixture.api.lose_next_response(Kind::Set, true);
    assert!(fixture.controller.reconcile(NAME).await.is_err());
    let deployment = fixture
        .set()
        .await
        .status
        .unwrap()
        .allocation
        .unwrap()
        .deployment;
    fixture.drive().await;
    for (index, pod) in fixture.pods().await.iter().enumerate() {
        support::publish_ip(
            &fixture.client,
            pod,
            &format!("127.0.0.{}", index + 2),
            true,
        )
        .await;
    }
    for _ in 0..16 {
        let observation = fixture.controller.observe(NAME).await.unwrap();
        if matches!(
            evaluate(&observation, &support::settings()),
            Plan::ConfigureNode(_)
        ) {
            break;
        }
        fixture.controller.reconcile(NAME).await.unwrap();
    }
    fixture.api.conflict_next(Kind::ConfigMap, false);
    assert!(fixture.controller.reconcile(NAME).await.is_err());
    let map = Api::<ConfigMap>::namespaced(fixture.client.clone(), NAMESPACE)
        .get("sample-node-1")
        .await
        .unwrap();
    assert!(map.data.unwrap().is_empty());
    assert_disabled(&fixture).await;
    fixture.drive().await;
    assert_eq!(
        fixture
            .set()
            .await
            .status
            .unwrap()
            .allocation
            .unwrap()
            .deployment,
        deployment
    );
    assert_eq!(fixture.fm.starts.load(Ordering::SeqCst), 1);
    fixture.api.check();
}

#[tokio::test]
async fn stale_pod_snapshot_cannot_start_a_native_fm_session() {
    let fixture = Fixture::new().await;
    fixture.drive().await;
    for (index, pod) in fixture.pods().await.iter().enumerate() {
        support::publish_ip(
            &fixture.client,
            pod,
            &format!("127.0.0.{}", index + 2),
            false,
        )
        .await;
    }
    fixture.controller.reconcile(NAME).await.unwrap();
    let observation = loop {
        let observation = fixture.controller.observe(NAME).await.unwrap();
        let plan = evaluate(&observation, &support::settings());
        if matches!(plan, Plan::StartFm(_)) {
            break observation;
        }
        assert!(matches!(plan, Plan::RetainCleanupReport(_)), "{plan:?}");
        fixture.controller.apply(&observation, plan).await.unwrap();
    };
    let plan = evaluate(&observation, &support::settings());
    assert!(matches!(plan, Plan::StartFm(_)));
    let pod = observation.pods[0].as_ref().unwrap();
    support::publish_ip(&fixture.client, pod, "127.0.0.9", true).await;
    let error = fixture
        .controller
        .apply(&observation, plan)
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<StaleObservation>(),
        Some(&StaleObservation::Resources)
    );
    assert_eq!(fixture.fm.starts.load(Ordering::SeqCst), 0);
    assert!(fixture
        .controller
        .reconcile(NAME)
        .await
        .unwrap()
        .blocked
        .is_some());
    fixture.api.check();
}

#[tokio::test]
async fn native_transition_rejects_stale_routing_as_retryable_without_publishing() {
    let fixture = Fixture::new().await;
    fixture.provision().await;
    fixture.create_native().await;
    fixture.controller.reconcile(NAME).await.unwrap();
    fixture.controller.reconcile(NAME).await.unwrap();
    let observation = fixture.controller.observe(NAME).await.unwrap();
    let plan = evaluate(&observation, &support::settings());
    assert!(matches!(plan, Plan::Route(_)));
    let cohort = observation.set.status.as_ref().unwrap().cohort().unwrap();
    fixture.fm.shutdown(&cohort).await.unwrap();
    let error = fixture
        .controller
        .apply(&observation, plan)
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<StaleObservation>(),
        Some(&StaleObservation::Premise)
    );
    assert_disabled(&fixture).await;
    fixture.api.check();
}

#[tokio::test]
async fn guarded_process_fm_invalidates_and_joins_without_admitting_a_successor() {
    let fixture = Fixture::new().await;
    fixture.provision().await;
    let mut cohort = fixture.set().await.status.unwrap().cohort().unwrap();
    let fm = ProcessFm::new();
    let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    cohort.allocation.fm.address = Some(reserved.local_addr().unwrap().to_string());
    drop(reserved);
    fm.reserve(&cohort.allocation).await.unwrap();
    fm.start(&cohort).await.unwrap();
    fm.invalidate(&cohort, "original Pod UID changed")
        .await
        .unwrap();
    assert_eq!(
        fm.observe().await.unwrap().unwrap().status.phase,
        kuberic_fm::Phase::ControlUnknown
    );
    assert!(fm.start(&cohort).await.is_err());
    assert!(fm.join().await.is_err());
    let listener =
        std::net::TcpListener::bind(cohort.allocation.fm.address.as_ref().unwrap()).unwrap();
    drop(listener);
}

#[tokio::test]
async fn process_fm_retains_forwarded_socket_without_binding_the_discovery_address() {
    let fixture = Fixture::new().await;
    fixture.provision().await;
    let mut cohort = fixture.set().await.status.unwrap().cohort().unwrap();
    let discovery = tokio::net::TcpListener::bind("127.0.0.10:0").await.unwrap();
    let std::net::SocketAddr::V4(advertised) = discovery.local_addr().unwrap() else {
        unreachable!()
    };
    cohort.allocation.fm.address = Some(advertised.to_string());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bound = listener.local_addr().unwrap();
    let fm = ProcessFm::with_listener(kuberic_fm::ListenerBinding::Forwarded {
        listener,
        advertised_address: advertised,
    });
    fm.reserve(&cohort.allocation).await.unwrap();
    fm.start(&cohort).await.unwrap();
    assert!(tokio::net::TcpListener::bind(bound).await.is_err());
    assert_eq!(fm.observe().await.unwrap().unwrap().cohort, cohort);
    fm.invalidate(&cohort, "forwarded listener validation complete")
        .await
        .unwrap();
    assert!(fm.join().await.is_err());
    let listener = tokio::net::TcpListener::bind(bound).await.unwrap();
    drop(listener);
}
