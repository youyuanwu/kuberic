use kuberic_tests::fm as support;

use std::time::Duration;

use anyhow::Result;
use fube_node::control::wire::{self, Link};
use fube_ra::protocol::*;
use furpc::Message;
use kuberic_fm::{Config, ListenerBinding, Phase, State, Status};
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch},
    time::Instant,
};

async fn connect(config: &Config, node: usize, instance: u64) -> Link {
    let deadline = Instant::now() + Duration::from_secs(3);
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket
        .bind((*config.nodes[node].address.ip(), 0).into())
        .unwrap();
    let stream = tokio::time::timeout_at(deadline, socket.connect(config.fm.address.into()))
        .await
        .unwrap()
        .unwrap();
    let channel = wire::initiate(stream, wire::Role::Node, deadline)
        .await
        .unwrap();
    let mut identity = config.nodes[node].identity.native().unwrap();
    identity.instance = instance;
    Link::new(
        channel,
        identity,
        config.fm.identity.native().unwrap(),
        config.generation().unwrap(),
    )
    .unwrap()
}

async fn receive(link: &Link) -> Message {
    let incoming = link
        .receive(Instant::now() + Duration::from_secs(3))
        .await
        .unwrap()
        .expect("native command deadline");
    incoming.message
}

async fn no_command(link: &Link) {
    assert!(link
        .receive(Instant::now() + Duration::from_millis(40))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn recovery_waits_for_every_grant_then_every_lfum_confirmation() {
    recovery_round(RecoveryCase::Stable).await;
}

#[tokio::test]
async fn a_stale_holder_on_the_last_source_cannot_release_inventory() {
    recovery_round(RecoveryCase::StaleHolder).await;
}

#[tokio::test]
async fn empty_replacement_needs_matching_voters_and_permission_for_its_first_add() {
    recovery_round(RecoveryCase::EmptyReplacement).await;
    recovery_round(RecoveryCase::ConflictingPrimary).await;
}

#[tokio::test]
async fn first_promotion_requires_unchanged_voter_inventories_and_dispatch_permission() {
    recovery_round(RecoveryCase::FirstPromotion).await;
    recovery_round(RecoveryCase::ChangedFailedEndpoint).await;
    recovery_round(RecoveryCase::MixedPromotion).await;
}

#[tokio::test]
async fn pending_launch_requires_two_voter_uploads_then_fresh_node_up_before_add() {
    recovery_round(RecoveryCase::PendingLaunch).await;
    recovery_round(RecoveryCase::PendingNodeUp).await;
}

#[tokio::test]
async fn lost_final_reply_requires_the_unattached_host_and_both_voter_confirmations() {
    tokio::time::timeout(
        Duration::from_secs(5),
        recovery_round(RecoveryCase::LostReply),
    )
    .await
    .unwrap();
}

#[derive(Clone, Copy, PartialEq)]
enum RecoveryCase {
    Stable,
    StaleHolder,
    EmptyReplacement,
    ConflictingPrimary,
    FirstPromotion,
    ChangedFailedEndpoint,
    MixedPromotion,
    PendingLaunch,
    PendingNodeUp,
    LostReply,
}

async fn recovery_round(case: RecoveryCase) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = support::config();
    let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
        unreachable!()
    };
    config.fm.address = address;
    config.schema_version = kuberic_fm::Lifetime::DisposablePair as u32;
    let promoting = matches!(
        case,
        RecoveryCase::FirstPromotion
            | RecoveryCase::ChangedFailedEndpoint
            | RecoveryCase::MixedPromotion
    );
    if promoting {
        config
            .primary_node_id
            .clone_from(&config.nodes[0].identity.id);
    }
    let mut original = State::new(config.clone()).unwrap();
    support::bootstrap(&mut original, &config);
    let replies = support::serving(&mut original);
    let initial = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    let repairing = matches!(
        case,
        RecoveryCase::EmptyReplacement
            | RecoveryCase::ConflictingPrimary
            | RecoveryCase::PendingLaunch
            | RecoveryCase::PendingNodeUp
            | RecoveryCase::LostReply
    );
    let committed = if repairing {
        let exit = support::pair_termination(&config, &initial, 0);
        original.confirm_pair_termination(exit.clone()).unwrap();
        let remove = original.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let reply = support::completion(&remove.message);
        original.observe(remove.node, &reply).unwrap();
        let voters = decode_do_reconfiguration_reply(&reply).unwrap().0;
        original
            .begin_pair_repair(exit, voters.unit.current.configuration)
            .unwrap();
        config.nodes[0] = original.status().pair_replacement.unwrap().replacement;
        voters
    } else {
        initial
    };
    let mut recovery = kuberic_fm::Recovery {
        launch_pending: case == RecoveryCase::PendingLaunch,
        node_up_pending: case == RecoveryCase::PendingNodeUp,
        reserved_successor: None,
        idle_retirement: None,
        expected: original.status().completed_configuration.unwrap(),
        names: (1..=3).map(|i| format!("node{i}")).collect(),
        removed: None,
        pending_removal: None,
        pending_build: original.status().pair_replacement.map(Box::new),
        pending_admission: None,
    };
    let first_request = if promoting {
        let exit = support::pair_termination(&config, &committed, 0);
        original.confirm_pair_termination(exit).unwrap();
        let request = original.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let result = original
            .propose_native_observation(
                1,
                request.node,
                &support::completion(&request.message),
                Duration::ZERO,
            )
            .unwrap();
        recovery.pending_removal = Some(Box::new(result.before().clone()));
        recovery.removed = result.removed_pair();
        recovery.expected = result.after().completed.clone().unwrap();
        Some(decode_do_reconfiguration(&request.message).unwrap().0)
    } else {
        None
    };
    config.fm.generation += 1;
    config.fm.identity.instance += 1;
    let scope = |holder: &str| {
        kuberic_fm::RecoveryScope::new(&config, &recovery, "parent", holder, &["a", "b", "c"])
            .unwrap()
    };
    let (invalidate, invalidated) = oneshot::channel();
    let (work, mut proposals) = tokio::sync::mpsc::channel(1);
    let (status, mut observed) = watch::channel(State::new(config.clone()).unwrap().status());
    let fm = tokio::spawn(kuberic_fm::run_controlled(
        config.clone(),
        listener,
        std::future::pending(),
        async { invalidated.await.unwrap() },
        tokio::sync::mpsc::channel(1).1,
        kuberic_fm::NativeControl {
            recovery: Some((recovery.clone(), scope("holder"))),
            pair_events: Some(tokio::sync::mpsc::channel(1).1),
            work,
            notify: std::sync::Arc::new(|| Ok(())),
        },
        move |value| {
            status.send_replace(value.clone());
            Ok(())
        },
    ));
    let mut unattached = None;
    if recovery.checks_attachment(&config.nodes[0]) {
        let channel = scope("holder").connect(&config.nodes[0]).await.unwrap();
        if case == RecoveryCase::LostReply {
            unattached = Some(tokio::spawn(
                channel.awaiting_reply(async { Ok(()) }, async { Ok(()) }),
            ));
        } else {
            channel.attached(async { Ok(()) }).await.unwrap();
        }
    }
    let needs_bootstrap = recovery.needs_bootstrap() || unattached.is_some();
    let start = usize::from(needs_bootstrap || promoting);
    let mut peers = Vec::new();
    for index in start..2 {
        peers.push(connect(&config, index, config.nodes[index].identity.instance).await);
    }
    no_command(&peers[0]).await;
    peers.push(connect(&config, 2, 1).await);
    let generation = config.generation().unwrap();
    for peer in &peers {
        let incoming = peer.receive(wire::deadline()).await.unwrap().unwrap();
        incoming
            .reply
            .unwrap()
            .generation_proposal(peer, |header| {
                assert_eq!(header, generation);
                Ok(GenerationProposalReply {
                    proposed: header.number.clone(),
                    current: header.number,
                    error: 0,
                })
            })
            .await
            .unwrap();
    }
    let last_holder = if case == RecoveryCase::StaleHolder {
        "former"
    } else {
        "holder"
    };
    let mut last = scope(last_holder).connect(&config.nodes[2]).await.unwrap();
    let mut first = if start != 0 {
        None
    } else {
        Some(scope("holder").connect(&config.nodes[0]).await.unwrap())
    };
    let mut primary = scope("holder").connect(&config.nodes[1]).await.unwrap();
    if let Some(first) = &mut first {
        first.inventory(async { Ok(()) }).await.unwrap();
    }
    primary.inventory(async { Ok(()) }).await.unwrap();
    no_command(&peers[0]).await;
    last.inventory(async { Ok(()) }).await.unwrap();
    if last_holder != "holder" {
        let error = tokio::time::timeout(Duration::from_secs(3), fm)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("foreign recovery grant"),
            "{error:#}"
        );
        assert_eq!(observed.borrow().phase, Phase::ControlUnknown);
        for peer in peers {
            assert!(!matches!(peer.receive(wire::deadline()).await, Ok(Some(_))));
            peer.close().await.unwrap();
        }
        return;
    }
    for (index, peer) in (start..3).zip(&peers) {
        assert_eq!(
            decode_generation_update(&receive(peer).await).unwrap().1,
            generation
        );
        let mixed = case == RecoveryCase::MixedPromotion && index == 2;
        let committed = if mixed {
            &support::completed_configuration(first_request.as_ref().unwrap())
        } else {
            &committed
        };
        let mut upload = LfumUpload {
            generation: generation.number.clone(),
            node: decode_node_up(&support::node_up(&config, index))
                .unwrap()
                .node,
            any_replica_found: true,
            units: fubst::serde::ObjectArray(vec![FailoverUnitInfo {
                unit: committed.unit.clone(),
                service: config.service.native(),
                report_from_primary: index == config.primary_index().unwrap(),
                replicas: fubst::serde::ObjectArray(
                    committed
                        .replicas
                        .0
                        .iter()
                        .map(|replica| ReplicaInfo {
                            description: replica.clone(),
                            intermediate_role: NativeReplicaRole::None,
                        })
                        .collect(),
                ),
                ..Default::default()
            }]),
        };
        if repairing && index == 0 {
            upload.any_replica_found = false;
            upload.units.0.clear();
        }
        if case == RecoveryCase::ChangedFailedEndpoint {
            // Both survivors agree, but contradict the retained termination.
            upload.units.0[0].replicas.0[0]
                .description
                .service_endpoint
                .push('x');
        }
        if case == RecoveryCase::ConflictingPrimary && index == 1 {
            let mut idle = upload.units.0[0].replicas.0[0].clone();
            idle.description.current_role = NativeReplicaRole::Idle;
            idle.description.node = config.nodes[0].identity.native().unwrap();
            idle.description.id = config.nodes[0].replica_id;
            idle.description.instance = config.nodes[0].replica_instance;
            upload.units.0[0].replicas.0.push(idle);
        }
        let ack = peer
            .lfum_upload(wire::LfumUploadRequest::new(&upload).unwrap())
            .await;
        if mixed {
            assert!(ack.is_err());
            let error = fm.await.unwrap().unwrap_err();
            assert!(
                format!("{error:#}").contains("survivor LFUM views disagree"),
                "{error:#}"
            );
            assert!(proposals.try_recv().is_err());
            for peer in peers {
                peer.close().await.unwrap();
            }
            return;
        }
        assert_eq!(ack.unwrap(), Some(generation.clone()));
    }
    if let Some(first) = first {
        first.consumed(async { Ok(()) }).await.unwrap();
    }
    primary.consumed(async { Ok(()) }).await.unwrap();
    no_command(&peers[1 - start]).await;
    assert!(unattached.as_ref().is_none_or(|task| !task.is_finished()));
    last.consumed(async { Ok(()) }).await.unwrap();
    if let Some(task) = unattached {
        task.await.unwrap().unwrap();
    }
    if matches!(
        case,
        RecoveryCase::ConflictingPrimary | RecoveryCase::ChangedFailedEndpoint
    ) {
        let error = tokio::time::timeout(Duration::from_secs(3), fm)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        let expected = if promoting {
            "original inventory changed the failed Primary endpoints"
        } else {
            "unexpected repair inventories"
        };
        assert!(format!("{error:#}").contains(expected), "{error:#}");
        assert!(proposals.try_recv().is_err());
        for peer in peers {
            peer.close().await.unwrap();
        }
        return;
    }
    if needs_bootstrap {
        wait_status(&mut observed, |s| {
            s.phase == Phase::Restoring && s.bootstrapped_nodes == 2
        })
        .await;
        assert!(proposals.try_recv().is_err());
        let fresh = connect(&config, 0, config.nodes[0].identity.instance).await;
        let up = decode_node_up(&support::node_up(&config, 0)).unwrap();
        let (ack, ()) = tokio::join!(fresh.node_up(&up), async {
            let work = proposals.recv().await.unwrap();
            assert!(work.proposal.is_replacement_node_up());
            assert!(!work.proposal.completes_replacement_bootstrap());
            work.accept().await.unwrap();
        });
        assert_eq!(ack.unwrap().1, generation);
        no_command(&peers[0]).await;
        let empty = ReplicaUp {
            last: true,
            ..Default::default()
        };
        fresh
            .send(replica_up_message(&empty, Owner::Fm).unwrap())
            .await
            .unwrap();
        let work = proposals.recv().await.unwrap();
        assert!(work.proposal.completes_replacement_bootstrap());
        no_command(&fresh).await;
        work.accept().await.unwrap();
        assert_eq!(
            decode_replica_up_reply(&receive(&fresh).await).unwrap().0,
            empty
        );
        peers.insert(0, fresh);
    }
    if let Some(expected) = first_request {
        let work = tokio::time::timeout(Duration::from_secs(3), proposals.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(work.proposal.before(), &original.authority_projection());
        assert_eq!(work.proposal.after(), work.proposal.before());
        assert_eq!(work.proposal.status().phase, Phase::Reconfiguring);
        assert!(work.proposal.status().service_endpoint.is_none());
        no_command(&peers[0]).await;
        work.accept().await.unwrap();
        let request = decode_do_reconfiguration(&receive(&peers[0]).await)
            .unwrap()
            .0;
        assert_eq!(request, expected);
    } else if repairing {
        let work = tokio::time::timeout(Duration::from_secs(3), proposals.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(work.proposal.starts_repair_build());
        assert_eq!(work.proposal.before(), &original.authority_projection());
        assert_eq!(work.proposal.after(), work.proposal.before());
        no_command(&peers[1]).await;
        work.accept().await.unwrap();
        let add = decode_add_replica(&receive(&peers[1]).await).unwrap().0;
        assert_eq!(add.replica.id, config.nodes[0].replica_id);
        assert_eq!(add.replica.state, NativeReplicaState::InBuild);
        assert_eq!(add.unit, committed.unit);
    } else {
        let replay = receive(&peers[1]).await;
        assert_eq!(
            decode_do_reconfiguration(&replay).unwrap().0,
            recovery.replay(&config, &committed.replicas.0).unwrap()
        );
        peers[1].send(replies[3].1.clone()).await.unwrap();
        wait_status(&mut observed, |s| s.phase == Phase::Serving).await;
    }
    invalidate.send("test complete".into()).unwrap();
    assert!(fm
        .await
        .unwrap()
        .unwrap_err()
        .to_string()
        .contains("test complete"));
    for peer in peers {
        peer.close().await.unwrap();
    }
}

async fn wait_status(receiver: &mut watch::Receiver<Status>, predicate: impl Fn(&Status) -> bool) {
    let observed = tokio::time::timeout(Duration::from_secs(3), receiver.wait_for(predicate))
        .await
        .map(|result| result.is_ok());
    assert!(
        matches!(observed, Ok(true)),
        "FM did not reach expected state: {:?}",
        *receiver.borrow()
    );
}

async fn receive_action(link: &Link, action: &str, superseded: &[&Message]) -> Message {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let message = receive(link).await;
            let stale = superseded.iter().any(|old| {
                old.body()
                    .segments()
                    .flatten()
                    .eq(message.body().segments().flatten())
                    && wire::action(old).unwrap() == wire::action(&message).unwrap()
            });
            if !stale && wire::action(&message).unwrap() == action {
                return message;
            }
            assert!(
                stale,
                "unexpected native action: {:?}",
                wire::action(&message).unwrap()
            );
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn native_channels_drive_scripted_bootstrap_retry_create_and_owned_teardown() {
    scripted_lifecycle(Scenario::Bootstrap, false).await;
}

#[tokio::test]
async fn native_channels_route_scripted_candidate_changes_then_repair_and_delete_final_membership()
{
    scripted_lifecycle(Scenario::Redirect, false).await;
}

#[tokio::test]
async fn forwarded_native_discovery_preserves_original_identities_topology_and_lifecycle() {
    scripted_lifecycle(Scenario::Redirect, true).await;
}

#[tokio::test]
async fn disposable_pair_lost_final_reply_preserves_survivor_channels_and_candidate_redirection() {
    scripted_lifecycle(Scenario::PairLoss, false).await;
}

#[derive(PartialEq, Eq)]
enum Scenario {
    Bootstrap,
    Redirect,
    PairLoss,
}

async fn bootstrap(config: &Config) -> Vec<Link> {
    let mut peers = Vec::new();
    for node in 0..3 {
        let link = connect(config, node, 1).await;
        let (ack, generation) = link
            .node_up(&decode_node_up(&support::node_up(config, node)).unwrap())
            .await
            .unwrap();
        ack.validate_fresh_activated(&FabricVersionInstance::native_default())
            .unwrap();
        assert_eq!(generation, config.generation().unwrap());
        let report = ReplicaUp {
            last: true,
            ..ReplicaUp::default()
        };
        link.send(replica_up_message(&report, Owner::Fm).unwrap())
            .await
            .unwrap();
        assert_eq!(
            decode_replica_up_reply(&receive(&link).await).unwrap().0,
            report
        );
        peers.push(link);
    }
    peers
}

#[tokio::test]
async fn shared_payloads_do_not_make_distinct_native_operations_interchangeable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = support::config();
    let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
        unreachable!()
    };
    config.fm.address = address;
    let (status, observed) = watch::channel(State::new(config.clone()).unwrap().status());
    let fm = tokio::spawn(kuberic_fm::run(
        config.clone(),
        listener,
        std::future::pending::<Result<()>>(),
        move |value| {
            status.send_replace(value.clone());
            Ok(())
        },
    ));
    let peers = bootstrap(&config).await;
    let update = ServiceTypeUpdate {
        types: fubst::serde::ObjectArray(vec![config.service.native().service_type]),
        sequence: 17,
    };
    let expected = (
        ServiceTypeUpdateReply { sequence: 17 },
        config.generation().unwrap(),
    );
    peers[0]
        .send(service_type_enabled_message(&update).unwrap())
        .await
        .unwrap();
    assert_eq!(
        decode_service_type_enabled_reply(&receive(&peers[0]).await).unwrap(),
        expected
    );
    peers[0]
        .send(service_type_disabled_message(&update).unwrap())
        .await
        .unwrap();
    assert_eq!(
        decode_service_type_disabled_reply(&receive(&peers[0]).await).unwrap(),
        expected
    );

    let primary = &peers[config.primary_index().unwrap()];
    let (request, _) = decode_add_primary(&receive(primary).await).unwrap();
    primary
        .send(add_instance_reply_message(&support::ready_reply(&request), Owner::Fm).unwrap())
        .await
        .unwrap();
    let error = tokio::time::timeout(Duration::from_secs(4), fm)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("unsupported external-FM report"),
        "{error:#}"
    );
    assert_eq!(observed.borrow().phase, Phase::ControlUnknown);
    assert!(observed.borrow().service_endpoint.is_none());
    for peer in peers {
        peer.close().await.unwrap();
    }
}

async fn scripted_lifecycle(scenario: Scenario, forwarded: bool) {
    let mut config = support::config();
    let pairs = scenario == Scenario::PairLoss;
    if pairs {
        config.schema_version = kuberic_fm::Lifetime::DisposablePair as u32;
    }
    let (listener, proxy) = if forwarded {
        let (listener, advertised, proxy) = support::forwarded_listener().await;
        config.fm.address = advertised;
        (listener, Some(proxy))
    } else {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        config.fm.address = match listener.local_addr().unwrap() {
            std::net::SocketAddr::V4(address) => address,
            _ => unreachable!(),
        };
        (ListenerBinding::Direct(listener), None)
    };
    let (stop, stopped) = oneshot::channel();
    let (status, mut observed) = watch::channel(State::new(config.clone()).unwrap().status());
    let (owner, events) = tokio::sync::mpsc::channel(1);
    let shutdown = async {
        stopped.await?;
        Ok(())
    };
    let publish = move |value: &Status| {
        status.send_replace(value.clone());
        Ok(())
    };
    let fm = if pairs {
        tokio::spawn(kuberic_fm::run_with_pair_events(
            config.clone(),
            listener,
            shutdown,
            events,
            publish,
        ))
    } else {
        tokio::spawn(kuberic_fm::run(config.clone(), listener, shutdown, publish))
    };
    let peers = bootstrap(&config).await;
    let mut committed = None;
    let mut initial_configuration = None;
    let mut completed_requests = vec![Vec::<Message>::new(); 3];
    for step in 0..4 {
        let request = receive(&peers[1]).await;
        if step == 1 || step == 3 {
            let retry = receive(&peers[1]).await;
            assert!(retry
                .body()
                .segments()
                .flatten()
                .eq(request.body().segments().flatten()));
            assert_eq!(
                wire::action(&retry).unwrap(),
                wire::action(&request).unwrap()
            );
        }
        assert!(observed.borrow().service_endpoint.is_none());
        let reply = support::completion(&request);
        completed_requests[1].push(request.clone());
        if step == 3 {
            committed = Some(decode_do_reconfiguration_reply(&reply).unwrap().0);
            initial_configuration = Some(request.clone());
        }
        peers[1].send(reply).await.unwrap();
    }
    wait_status(&mut observed, |status| status.phase == Phase::Serving).await;
    assert_eq!(
        observed.borrow().service_endpoint.as_deref(),
        Some("client://node-20/opaque")
    );
    if scenario != Scenario::Bootstrap {
        let committed = committed.unwrap();
        let loss = support::current_app_host_loss(&config, &committed, 1);
        peers[1]
            .send(replica_up_message(&loss, Owner::Fm).unwrap())
            .await
            .unwrap();
        if pairs {
            // Retire the channel without receiving the last ReplicaUpReply.
            peers[1].close().await.unwrap();
            wait_status(&mut observed, |status| {
                status.phase == Phase::AwaitingTermination
            })
            .await;
            assert!(observed.borrow().service_endpoint.is_none());
            owner
                .send(Ok(kuberic_fm::PairEvent::Terminated(
                    support::pair_termination(&config, &committed, 1),
                )))
                .await
                .unwrap();
        } else {
            let ack = receive_action(
                &peers[1],
                "ReplicaUpReply",
                &[initial_configuration.as_ref().unwrap()],
            )
            .await;
            assert_eq!(decode_replica_up_reply(&ack).unwrap().0, loss);
        }
        let original = receive(&peers[0]).await;
        completed_requests[0].push(original.clone());
        let request = decode_do_reconfiguration(&original).unwrap().0;
        let report = change_configuration_message(
            &support::candidate_change(&request, &config.nodes[2].identity.native().unwrap()),
            Owner::Fm,
        )
        .unwrap();
        peers[0].send(report.clone()).await.unwrap();
        let ack = receive_action(&peers[0], "ChangeConfigurationReply", &[&original]).await;
        let (receipt, generation) = decode_change_configuration_reply(&ack).unwrap();
        assert_eq!(generation, config.generation().unwrap());
        let redirected = receive(&peers[2]).await;
        completed_requests[2].push(redirected.clone());
        let next = decode_do_reconfiguration(&redirected).unwrap().0;
        assert_eq!(next.configuration.unit, receipt.unit);
        assert_eq!(
            next.configuration.unit.previous,
            request.configuration.unit.previous
        );
        assert_eq!(
            next.configuration.unit.current.configuration,
            request.configuration.unit.current.configuration + 0x1_0000_0001
        );
        peers[0].send(support::completion(&original)).await.unwrap();
        peers[0].send(report).await.unwrap();
        let replay = receive_action(&peers[0], "ChangeConfigurationReply", &[&original]).await;
        assert_eq!(
            decode_change_configuration_reply(&replay).unwrap().0,
            receipt
        );
        assert_eq!(observed.borrow().phase, Phase::Reconfiguring);
        assert_eq!(observed.borrow().primary_node_id, "2");
        assert!(observed.borrow().service_endpoint.is_none());
        peers[2]
            .send(support::completion(&redirected))
            .await
            .unwrap();
        if pairs {
            wait_status(&mut observed, |status| status.phase == Phase::Degraded).await;
        } else {
            wait_status(&mut observed, |status| status.phase == Phase::Restoring).await;
            assert_eq!(observed.borrow().primary_node_id, "3");
            let deletion = receive(&peers[1]).await;
            completed_requests[1].push(deletion.clone());
            assert_eq!(wire::action(&deletion).unwrap(), "DeleteReplica");
            peers[1].send(support::completion(&deletion)).await.unwrap();
            let build = receive_action(&peers[2], "AddReplica", &[&redirected]).await;
            completed_requests[2].push(build.clone());
            peers[2].send(support::completion(&build)).await.unwrap();
            let admission =
                receive_action(&peers[2], "DoReconfiguration", &[&redirected, &build]).await;
            completed_requests[2].push(admission.clone());
            peers[2]
                .send(support::completion(&admission))
                .await
                .unwrap();
            wait_status(&mut observed, |status| status.phase == Phase::Serving).await;
        }
        assert_eq!(observed.borrow().primary_node_id, "3");
    }
    stop.send(()).unwrap();
    let order: &[usize] = match scenario {
        Scenario::Bootstrap => &[0, 2, 1],
        Scenario::Redirect => &[0, 1, 2],
        Scenario::PairLoss => &[0, 2],
    };
    for (count, &node) in order.iter().enumerate() {
        let superseded = completed_requests[node].iter().collect::<Vec<_>>();
        let request = receive_action(&peers[node], "DeleteReplica", &superseded).await;
        assert_eq!(wire::action(&request).unwrap(), "DeleteReplica");
        assert!(observed.borrow().service_endpoint.is_none());
        peers[node]
            .send(support::completion(&request))
            .await
            .unwrap();
        wait_status(&mut observed, |status| status.deleted_nodes > count).await;
        peers[node].close().await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(3), fm)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(observed.borrow().phase, Phase::Stopped);
    if let Some(proxy) = proxy {
        tokio::time::timeout(Duration::from_secs(3), proxy)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn implicit_or_mismatched_forwarding_cannot_start_a_native_session() {
    for mode in ["direct", "wrong advertisement", "wildcard binding"] {
        let advertised = TcpListener::bind("127.0.0.10:0").await.unwrap();
        let mut config = support::config();
        config.fm.address = match advertised.local_addr().unwrap() {
            std::net::SocketAddr::V4(address) => address,
            _ => unreachable!(),
        };
        let listener = TcpListener::bind(if mode == "wildcard binding" {
            "0.0.0.0:0"
        } else {
            "127.0.0.1:0"
        })
        .await
        .unwrap();
        let binding = if mode == "direct" {
            ListenerBinding::Direct(listener)
        } else {
            ListenerBinding::Forwarded {
                advertised_address: if mode == "wrong advertisement" {
                    "127.0.0.11:19001".parse().unwrap()
                } else {
                    config.fm.address
                },
                listener,
            }
        };
        let error = kuberic_fm::run(
            config,
            binding,
            std::future::pending::<Result<()>>(),
            |_| panic!("invalid binding must fail before native state publication"),
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains(if mode == "wildcard binding" {
                "concrete unicast IPv4"
            } else {
                "configured advertised address"
            }),
            "{mode}: {error:#}"
        );
    }
}

#[tokio::test]
async fn native_source_incarnation_mismatch_fails_without_placement_or_reconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = support::config();
    config.fm.address = match listener.local_addr().unwrap() {
        std::net::SocketAddr::V4(address) => address,
        _ => unreachable!(),
    };
    let (status, observed) = watch::channel(State::new(config.clone()).unwrap().status());
    let fm = tokio::spawn(kuberic_fm::run(
        config.clone(),
        listener,
        std::future::pending::<Result<()>>(),
        move |value| {
            status.send_replace(value.clone());
            Ok(())
        },
    ));
    let peer = connect(&config, 0, 2).await;
    assert!(peer
        .node_up(&decode_node_up(&support::node_up(&config, 0)).unwrap())
        .await
        .is_err());
    let error = tokio::time::timeout(Duration::from_secs(4), fm)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(format!("{error:#}").contains("incarnation"));
    assert_eq!(observed.borrow().phase, Phase::ControlUnknown);
    assert!(observed.borrow().service_endpoint.is_none());
    peer.close().await.unwrap();
}
