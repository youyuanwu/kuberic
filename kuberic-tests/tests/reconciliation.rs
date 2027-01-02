use kuberic_tests::fm as support;

use std::time::Duration;

use fube_node::control::wire;
use fube_ra::protocol::*;
use fubst::serde::ObjectArray;
use kuberic_fm::{AcceptedIntent, Phase, State};

use support::*;

fn stable_recovery(state: &State) -> kuberic_fm::Recovery {
    kuberic_fm::Recovery {
        launch_pending: false,
        node_up_pending: false,
        reserved_successor: None,
        idle_retirement: None,
        pending_removal: None,
        pending_build: None,
        pending_admission: None,
        removed: None,
        expected: state.status().completed_configuration.unwrap(),
        names: (1..=3).map(|i| format!("node{i}")).collect(),
    }
}

#[test]
fn healthy_replay_recovers_only_the_exact_original_admission() {
    let mut config = config();
    config.schema_version = kuberic_fm::Lifetime::DisposablePair as u32;
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    for _ in 0..3 {
        let work = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        state
            .observe(work.node, &completion(&work.message))
            .unwrap();
    }
    let admission = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    let original = decode_do_reconfiguration(&admission.message).unwrap().0;
    let reply = completion(&admission.message);
    state.observe(admission.node, &reply).unwrap();
    let recovery = stable_recovery(&state);
    let mut members = decode_do_reconfiguration_reply(&reply)
        .unwrap()
        .0
        .replicas
        .0;
    members.reverse();
    assert_eq!(recovery.replay(&config, &members).unwrap(), original);
    for fault in 0..7 {
        let mut changed = members.clone();
        match fault {
            0 => {
                changed.pop();
            }
            1 => changed[0].node.instance += 1,
            2 => changed[0].instance += 1,
            3 => changed[0].current_role = NativeReplicaRole::Idle,
            4 => changed[0].state = NativeReplicaState::InBuild,
            5 => changed[0].replication_endpoint.clear(),
            _ => changed[0].last_lsn = 100,
        }
        assert!(recovery.replay(&config, &changed).is_err());
    }
    let mut later = recovery;
    later.expected.configuration_epoch += 1;
    assert!(later.replay(&config, &members).is_err());
}

#[test]
fn healthy_replay_tracks_the_latest_admission_across_repeated_pair_losses() {
    let mut config = config();
    config.schema_version = kuberic_fm::Lifetime::DisposablePair as u32;
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let mut committed = decode_do_reconfiguration_reply(&serving(&mut state)[3].1)
        .unwrap()
        .0;
    let inventory = replica_up_message(
        &ReplicaUp {
            last: true,
            ..Default::default()
        },
        Owner::Fm,
    )
    .unwrap();
    for victim in [2, 2, 1, 0, 2, 1] {
        let receipt = pair_termination(&config, &committed, victim);
        state.confirm_pair_termination(receipt.clone()).unwrap();
        let removal = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        state
            .observe(removal.node, &completion(&removal.message))
            .unwrap();
        let epoch = state.status().configuration_epoch.unwrap();
        state.begin_pair_repair(receipt, epoch).unwrap();
        config.nodes[victim] = state.status().pair_replacement.unwrap().replacement;
        state.observe(victim, &node_up(&config, victim)).unwrap();
        state.observe(victim, &inventory).unwrap();
        let build = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        state
            .observe(build.node, &completion(&build.message))
            .unwrap();
        let admission = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let original = decode_do_reconfiguration(&admission.message).unwrap().0;
        let pending = state.authority_projection();
        let reply = completion(&admission.message);
        state.observe(admission.node, &reply).unwrap();
        let mut recovery = stable_recovery(&state);
        assert!(recovery.replay(&config, &committed.replicas.0).is_err());
        committed = decode_do_reconfiguration_reply(&reply).unwrap().0;
        committed.replicas.0.reverse();
        assert_eq!(
            recovery.replay(&config, &committed.replicas.0).unwrap(),
            original
        );
        if config.nodes.iter().any(|n| n.identity.instance > 2) {
            recovery.pending_admission = Some(Box::new(pending));
            assert!(recovery.validate(&config).is_err());
        }
    }
}

#[test]
fn healthy_replay_reproduces_first_pair_readmission_after_either_role_is_lost() {
    for victim in [0, 1] {
        let mut config = config();
        config.schema_version = kuberic_fm::Lifetime::DisposablePair as u32;
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let replies = serving(&mut state);
        let initial = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
        let receipt = pair_termination(&config, &initial, victim);
        state.confirm_pair_termination(receipt.clone()).unwrap();
        let removal = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let request = decode_do_reconfiguration(&removal.message).unwrap().0;
        let mut survivors = completed_configuration(&request);
        survivors.replicas.0.reverse();
        if victim == config.primary_index().unwrap() {
            for replica in &mut survivors.replicas.0 {
                replica.first_lsn = 1;
                replica.last_lsn = 17;
            }
        }
        let reply = do_reconfiguration_reply_message(&survivors, Owner::Fm).unwrap();
        state.observe(removal.node, &reply).unwrap();
        state
            .begin_pair_repair(receipt, survivors.unit.current.configuration)
            .unwrap();
        config.nodes[victim] = state.status().pair_replacement.unwrap().replacement;
        state.observe(victim, &node_up(&config, victim)).unwrap();
        let inventory = replica_up_message(
            &ReplicaUp {
                last: true,
                ..Default::default()
            },
            Owner::Fm,
        )
        .unwrap();
        state.observe(victim, &inventory).unwrap();
        let build = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        state
            .observe(build.node, &completion(&build.message))
            .unwrap();
        let admission = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let pending = state.authority_projection();
        let original = decode_do_reconfiguration(&admission.message).unwrap().0;
        let reply = completion(&admission.message);
        state.observe(admission.node, &reply).unwrap();
        let mut recovery = stable_recovery(&state);
        let mut members = decode_do_reconfiguration_reply(&reply)
            .unwrap()
            .0
            .replicas
            .0;
        members.reverse();
        for member in &mut members {
            member.first_lsn = -1;
            member.last_lsn = -1;
        }
        assert_eq!(recovery.replay(&config, &members).unwrap(), original);
        let mut interrupted = recovery.clone();
        interrupted.pending_admission = Some(Box::new(pending));
        assert_eq!(interrupted.replay(&config, &members).unwrap(), original);
        assert!(interrupted.replay(&config, &survivors.replicas.0).is_err());
        let mut idle = members.clone();
        idle.iter_mut()
            .find(|r| r.id == config.nodes[victim].replica_id)
            .unwrap()
            .current_role = NativeReplicaRole::Idle;
        assert!(interrupted.replay(&config, &idle).is_err());
        for fault in 0..5 {
            let mut changed = interrupted.clone();
            let before = changed.pending_admission.as_mut().unwrap();
            match fault {
                0 => before.completed.as_mut().unwrap().configuration_epoch += 1,
                1 => before.accepted = None,
                2 => {
                    before
                        .repair
                        .as_mut()
                        .unwrap()
                        .successor
                        .as_mut()
                        .unwrap()
                        .replica_id += 1
                }
                3 => {
                    before
                        .repair
                        .as_mut()
                        .unwrap()
                        .predecessor
                        .configuration_epoch += 1
                }
                _ => before.repair.as_mut().unwrap().node_id = config.nodes[2].identity.id.clone(),
            }
            assert!(changed.replay(&config, &members).is_err());
        }
        let mut stale = config.clone();
        stale.nodes[victim].identity.instance = 1;
        assert!(recovery.replay(&stale, &members).is_err());
        recovery.expected.configuration_epoch += 0x1_0000_0001;
        assert!(recovery.replay(&config, &members).is_err());
        recovery.expected.configuration_epoch -= 0x1_0000_0001;
        recovery.expected.primary_node_id = config.nodes[victim].identity.id.clone();
        assert!(recovery.replay(&config, &members).is_err());
    }
}

#[test]
fn build_replay_matches_the_original_request_only_for_consistent_idle_views() {
    for victim in [0, 1] {
        let mut config = config();
        config.schema_version = kuberic_fm::Lifetime::DisposablePair as u32;
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let replies = serving(&mut state);
        let initial = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
        let receipt = pair_termination(&config, &initial, victim);
        state.confirm_pair_termination(receipt.clone()).unwrap();
        let removal = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let reply = completion(&removal.message);
        state.observe(removal.node, &reply).unwrap();
        let survivors = decode_do_reconfiguration_reply(&reply).unwrap().0;
        state
            .begin_pair_repair(receipt, survivors.unit.current.configuration)
            .unwrap();
        let pair = state.status().pair_replacement.unwrap();
        config.nodes[victim] = pair.replacement.clone();
        let recovery = kuberic_fm::Recovery {
            launch_pending: false,
            node_up_pending: false,
            reserved_successor: None,
            idle_retirement: None,
            pending_removal: None,
            pending_build: Some(Box::new(pair)),
            pending_admission: None,
            removed: None,
            expected: state.status().completed_configuration.unwrap(),
            names: (1..=3).map(|i| format!("node{i}")).collect(),
        };
        state.observe(victim, &node_up(&config, victim)).unwrap();
        let empty = replica_up_message(
            &ReplicaUp {
                last: true,
                ..Default::default()
            },
            Owner::Fm,
        )
        .unwrap();
        state.observe(victim, &empty).unwrap();
        let build = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let original = decode_add_replica(&build.message).unwrap().0;
        let mut idle = decode_add_replica_reply(&completion(&build.message))
            .unwrap()
            .0
            .replica;
        let primary = build.node;
        let secondary = 3 - primary - victim;
        let mut views = vec![survivors.replicas.0.clone(); 3];
        views[primary].push(idle.clone());
        views[secondary].reverse();
        idle.state = NativeReplicaState::InBuild;
        views[victim] = vec![idle];
        assert_eq!(recovery.replay_build(&config, &views).unwrap(), original);
        assert!(recovery.replay(&config, &views[primary]).is_err());
        for fault in 0..7 {
            let mut bad = views.clone();
            match fault {
                0 => bad[primary][2].state = NativeReplicaState::InBuild,
                1 => bad[victim][0].state = NativeReplicaState::Ready,
                2 => bad[victim][0].replication_endpoint.push('x'),
                3 => bad[primary][2].node.instance -= 1,
                4 => bad[secondary][0].replication_endpoint.push('x'),
                5 => bad[victim].clear(),
                _ => bad[primary][2].instance += 1,
            }
            assert!(recovery.replay_build(&config, &bad).is_err());
        }
    }
}

#[test]
fn removed_pair_replay_requires_the_committed_exit_and_both_survivors() {
    let mut config = config();
    config.schema_version = kuberic_fm::Lifetime::DisposablePair as u32;
    let mut initial = State::new(config.clone()).unwrap();
    bootstrap(&mut initial, &config);
    let replies = serving(&mut initial);
    let baseline = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    for victim in [0, 1, 2] {
        let mut state = initial.clone();
        let receipt = pair_termination(&config, &baseline, victim);
        let loss = state
            .propose_native_pair(
                1,
                kuberic_fm::PairEvent::Terminated(receipt.clone()),
                Duration::ZERO,
            )
            .unwrap();
        state
            .accept_native_proposal(loss.clone(), Duration::ZERO)
            .unwrap();
        let removal = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let original = decode_do_reconfiguration(&removal.message).unwrap().0;
        let reply = completion(&removal.message);
        let proposal = state
            .propose_native_observation(1, removal.node, &reply, Duration::ZERO)
            .unwrap();
        let removed = proposal.removed_pair();
        let recovery = kuberic_fm::Recovery {
            launch_pending: false,
            node_up_pending: false,
            reserved_successor: None,
            idle_retirement: None,
            pending_removal: None,
            pending_build: None,
            pending_admission: None,
            expected: proposal.after().completed.clone().unwrap(),
            names: (1..=3).map(|i| format!("node{i}")).collect(),
            removed,
        };
        assert_eq!(recovery.removed.as_ref().unwrap().termination, receipt);
        assert_eq!(
            recovery.primary_removed(),
            victim == config.primary_index().unwrap()
        );
        let mut members = decode_do_reconfiguration_reply(&reply)
            .unwrap()
            .0
            .replicas
            .0;
        members.reverse();
        assert_eq!(recovery.replay(&config, &members).unwrap(), original);
        let mut pending = recovery.clone();
        pending.pending_removal = Some(Box::new(loss.after().clone()));
        assert_eq!(loss.loss_replay(), recovery.removed.as_ref());
        assert_eq!(pending.replay(&config, &members).unwrap(), original);
        let mut reserved = recovery.clone();
        reserved.reserved_successor = Some(
            kuberic_fm::next_replica_identity(
                config
                    .nodes
                    .iter()
                    .map(|n| (n.replica_id, n.replica_instance)),
            )
            .unwrap(),
        );
        assert_eq!(reserved.replay(&config, &members).unwrap(), original);
        reserved
            .pending_removal
            .clone_from(&pending.pending_removal);
        assert!(reserved.replay(&config, &members).is_err());
        reserved.pending_removal = None;
        reserved
            .reserved_successor
            .as_mut()
            .unwrap()
            .replica_instance += 1;
        assert!(reserved.replay(&config, &members).is_err());
        for fault in 0..7 {
            let mut changed = pending.clone();
            let before = changed.pending_removal.as_mut().unwrap();
            match fault {
                0 => before.accepted = None,
                1 => before.completed.as_mut().unwrap().configuration_epoch += 1,
                2 => {
                    before
                        .repair
                        .as_mut()
                        .unwrap()
                        .predecessor
                        .identity
                        .replica_instance += 1
                }
                3 => before.repair.as_mut().unwrap().predecessor_deleted = true,
                4 => before.completed.as_mut().unwrap().members.clear(),
                5 => {
                    before.completed.as_mut().unwrap().primary_node_id =
                        config.nodes[2].identity.id.clone()
                }
                _ => {
                    before.accepted = Some(kuberic_fm::AcceptedIntent::Loss {
                        configuration_epoch: recovery.expected.configuration_epoch,
                        candidate_node_id: Some(config.nodes[2].identity.id.clone()),
                    })
                }
            }
            assert!(changed.replay(&config, &members).is_err());
        }
        assert!(recovery.replay(&config, &members[..1]).is_err());
        assert!(recovery.replay(&config, &baseline.replicas.0).is_err());
        for fault in 0..9 {
            let mut changed = recovery.clone();
            let record = changed.removed.as_mut().unwrap();
            match fault {
                0 => record.termination.configuration_epoch += 1,
                1 => record.termination.placement.identity.instance += 1,
                2 => record.termination.placement = config.nodes[(victim + 1) % 3].clone(),
                3 => record.replication_endpoint.clear(),
                4 => changed.expected.configuration_epoch += 1,
                5 => {
                    record.service_endpoint = if record.service_endpoint.is_some() {
                        None
                    } else {
                        Some("foreign".into())
                    }
                }
                6 => changed.expected.primary_node_id = config.nodes[2].identity.id.clone(),
                7 => changed.expected.configuration_epoch += 0x1_0000_0001,
                _ => changed.removed = None,
            }
            assert!(changed.replay(&config, &members).is_err());
        }
    }
}

#[test]
fn redirected_promotion_replays_the_committed_second_round_only() {
    let mut config = config();
    config.schema_version = kuberic_fm::Lifetime::DisposablePair as u32;
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let replies = serving(&mut state);
    let baseline = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    let lost = pair_termination(&config, &baseline, 1);
    state.confirm_pair_termination(lost).unwrap();
    let first = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    let original = decode_do_reconfiguration(&first.message).unwrap().0;
    let recommendation = candidate_change(&original, &config.nodes[2].identity.native().unwrap());
    state
        .observe(
            first.node,
            &change_configuration_message(&recommendation, Owner::Fm).unwrap(),
        )
        .unwrap();
    let redirected = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    let request = decode_do_reconfiguration(&redirected.message).unwrap().0;
    let reply = completion(&redirected.message);
    let proposal = state
        .propose_native_observation(1, redirected.node, &reply, Duration::ZERO)
        .unwrap();
    let mut recovery = stable_recovery(&state);
    recovery.pending_removal = Some(Box::new(proposal.before().clone()));
    recovery.removed = proposal.removed_pair();
    recovery.expected = proposal.after().completed.clone().unwrap();
    let mut members = decode_do_reconfiguration_reply(&reply)
        .unwrap()
        .0
        .replicas
        .0;
    members.reverse();
    assert!(recovery.replay(&config, &members).is_err());
    assert_eq!(
        recovery
            .replay_redirect(&config, &members, &request.configuration)
            .unwrap(),
        request
    );
    let mut missing = request.configuration.clone();
    for replica in &mut missing.replicas.0 {
        (replica.first_lsn, replica.last_lsn) = (-1, -1);
    }
    assert!(recovery
        .replay_redirect(&config, &members, &missing)
        .is_err());
    let mut changed_exit = recovery.clone();
    changed_exit.removed.as_mut().unwrap().service_endpoint = Some("another-primary".into());
    assert!(changed_exit
        .replay_redirect(&config, &members, &request.configuration)
        .is_err());
    let mut extra_sample = request.configuration.clone();
    let secondary = extra_sample
        .replicas
        .0
        .iter_mut()
        .find(|r| r.current_role == NativeReplicaRole::Secondary)
        .unwrap();
    (secondary.first_lsn, secondary.last_lsn) = (0, 0);
    assert!(recovery
        .replay_redirect(&config, &members, &extra_sample)
        .is_err());
    let stale = decode_do_reconfiguration_reply(&completion(&first.message))
        .unwrap()
        .0;
    assert!(recovery
        .replay_redirect(&config, &stale.replicas.0, &request.configuration)
        .is_err());
    let mut skipped = recovery.clone();
    skipped.expected.configuration_epoch += 0x1_0000_0001;
    skipped.pending_removal.as_mut().unwrap().accepted = Some(kuberic_fm::AcceptedIntent::Loss {
        configuration_epoch: skipped.expected.configuration_epoch,
        candidate_node_id: Some(skipped.expected.primary_node_id.clone()),
    });
    assert!(skipped.validate(&config).is_err());
    recovery.pending_removal = None;
    assert_eq!(
        recovery
            .replay_redirect(&config, &members, &request.configuration)
            .unwrap(),
        request
    );
    recovery
        .expected
        .primary_node_id
        .clone_from(&config.nodes[0].identity.id);
    assert!(recovery.validate(&config).is_err());
}

#[test]
fn disposable_pair_loss_is_one_decision_across_report_eof_and_termination_orderings() {
    let mut config = config();
    config.schema_version = kuberic_fm::Lifetime::DisposablePair as u32;
    let mut initial = State::new(config.clone()).unwrap();
    bootstrap(&mut initial, &config);
    let replies = serving(&mut initial);
    let completed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    for victim in [0, 1] {
        let receipt = pair_termination(&config, &completed, victim);
        let report = replica_up_message(
            &current_app_host_loss(&config, &completed, victim),
            Owner::Fm,
        )
        .unwrap();
        for order in ["RET", "ERT", "RTE", "ETR", "TRE", "TER"] {
            let mut state = initial.clone();
            let mut command = None;
            for event in order.chars() {
                match event {
                    'R' => {
                        state.observe(victim, &report).unwrap();
                    }
                    'E' => state.disconnected(victim).unwrap(),
                    'T' => {
                        state.confirm_pair_termination(receipt.clone()).unwrap();
                        command = Some(state.reconcile(Duration::ZERO).unwrap().pop().unwrap());
                    }
                    _ => unreachable!(),
                }
                assert!(state.status().service_endpoint.is_none());
                if command.is_none() {
                    assert_eq!(state.phase(), Phase::AwaitingTermination);
                    assert_eq!(state.authority_projection(), initial.authority_projection());
                }
                assert!(state.reconcile(Duration::ZERO).unwrap().is_empty());
            }
            let command = command.unwrap();
            assert_ne!(command.node, victim);
            let accepted = state.authority_projection();
            state.confirm_pair_termination(receipt.clone()).unwrap();
            assert_eq!(state.authority_projection(), accepted);
            assert!(state
                .reconcile(Duration::from_millis(1))
                .unwrap()
                .is_empty());
            let reply = completion(&command.message);
            state.observe(command.node, &reply).unwrap();
            assert_eq!(state.phase(), Phase::Degraded);
            let after = state.authority_projection();
            assert_eq!(after.completed.as_ref().unwrap().members.len(), 2);
            assert!(after.accepted.is_none());
            let repair = after.repair.as_ref().unwrap();
            assert!(repair.successor.is_none() && !repair.predecessor_deleted);
            state.disconnected(victim).unwrap();
            state.observe(victim, &report).unwrap();
            state.confirm_pair_termination(receipt.clone()).unwrap();
            state.observe(command.node, &reply).unwrap();
            assert_eq!(state.authority_projection(), after);
            assert!(state.reconcile(Duration::from_secs(10)).unwrap().is_empty());
        }
    }
}

#[test]
fn disposable_pair_never_promotes_on_timeout_stale_evidence_or_a_second_disconnect() {
    let mut config = config();
    config.schema_version = kuberic_fm::Lifetime::DisposablePair as u32;
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let replies = serving(&mut state);
    let completed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    let receipt = pair_termination(&config, &completed, 1);
    state.disconnected(1).unwrap();
    let before = state.authority_projection();
    for field in 0..6 {
        let mut stale = receipt.clone();
        match field {
            0 => stale.deployment.push('x'),
            1 => stale.partition.push('x'),
            2 => stale.placement.identity.instance += 1,
            3 => stale.placement.replica_id += 1,
            4 => stale.placement.replica_instance += 1,
            _ => stale.configuration_epoch -= 1,
        }
        assert!(state.confirm_pair_termination(stale).is_err());
    }
    assert!(state.reconcile(Duration::from_secs(60)).unwrap().is_empty());
    assert_eq!(state.authority_projection(), before);
    state.confirm_pair_termination(receipt.clone()).unwrap();
    let accepted = state.authority_projection();
    let mut changed = receipt;
    changed.host_pid += 10;
    assert!(state.confirm_pair_termination(changed).is_err());
    assert!(state.disconnected(0).is_err());
    assert_eq!(state.phase(), Phase::ControlUnknown);
    assert_eq!(state.authority_projection(), accepted);
    assert!(state.status().service_endpoint.is_none());
}

#[test]
fn failed_idle_requires_exit_and_exact_primary_removal_before_one_new_assignment() {
    for victim in [0, 1] {
        for cut in ["copy", "queued", "ready"] {
            let mut config = config();
            config.schema_version = kuberic_fm::Lifetime::DisposablePair as u32;
            config.retry_failed_idle = true;
            let mut state = State::new(config.clone()).unwrap();
            bootstrap(&mut state, &config);
            let initial = decode_do_reconfiguration_reply(&serving(&mut state)[3].1)
                .unwrap()
                .0;
            let original = pair_termination(&config, &initial, victim);
            state.confirm_pair_termination(original.clone()).unwrap();
            let removal = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            let survivors = completion(&removal.message);
            state.observe(removal.node, &survivors).unwrap();
            let survivors = decode_do_reconfiguration_reply(&survivors).unwrap().0;
            let epoch = survivors.unit.current.configuration;
            state.begin_pair_repair(original.clone(), epoch).unwrap();
            let inventory = replica_up_message(
                &ReplicaUp {
                    last: true,
                    ..Default::default()
                },
                Owner::Fm,
            )
            .unwrap();
            config.nodes[victim] = state.status().pair_replacement.unwrap().replacement;
            state.observe(victim, &node_up(&config, victim)).unwrap();
            state.observe(victim, &inventory).unwrap();
            let build = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            let add = completion(&build.message);
            let pending =
                (cut != "copy").then(|| state.propose_observation(build.node, &add).unwrap());
            let idle = pair_termination(&config, &survivors, victim);
            let event = kuberic_fm::PairEvent::RetireIdle { idle: idle.clone() };
            if cut == "ready" {
                state.accept_observation(pending.clone().unwrap()).unwrap();
                let mut admitted = state.clone();
                admitted.reconcile(Duration::ZERO).unwrap();
                assert!(admitted
                    .propose_native_pair(1, event.clone(), Duration::ZERO)
                    .is_err());
                assert!(admitted.disconnected(victim).is_err());
            }
            let before = state.authority_projection();
            state.disconnected(victim).unwrap();
            assert_eq!(state.phase(), Phase::AwaitingTermination);
            assert!(state.reconcile(Duration::ZERO).unwrap().is_empty());
            assert!(state
                .clone()
                .reconcile(Duration::from_millis(config.operation_timeout_ms))
                .is_err());
            assert!(state.begin_pair_repair(idle.clone(), epoch).is_err());
            assert_eq!(state.authority_projection(), before);
            if cut == "queued" {
                state.accept_observation(pending.unwrap()).unwrap();
                assert!(state.propose_admission().unwrap().is_none());
            }
            let retire = state.propose_native_pair(2, event, Duration::ZERO).unwrap();
            state
                .accept_native_proposal(retire, Duration::ZERO)
                .unwrap();
            state.observe(build.node, &add).unwrap();
            let remove = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            let request = decode_remove_replica(&remove.message).unwrap().0;
            let mut recovery = stable_recovery(&state);
            let retirement = kuberic_fm::IdleRetirement {
                vacated: false,
                assignment: state.status().pair_replacement.unwrap(),
                exit: idle.clone(),
                before: state.authority_projection(),
            };
            assert_eq!(
                retirement
                    .request(survivors.unit.clone(), config.service.native())
                    .unwrap(),
                request
            );
            recovery.idle_retirement = Some(Box::new(retirement));
            recovery.validate(&config).unwrap();
            assert!(recovery.replay(&config, &survivors.replicas.0).is_err());
            let mut changed = recovery.clone();
            changed
                .idle_retirement
                .as_mut()
                .unwrap()
                .exit
                .placement
                .identity
                .instance += 1;
            assert!(changed.validate(&config).is_err());
            let mut reply = decode_add_replica_reply(&add).unwrap().0;
            let retirement = recovery.retiring_idle().unwrap();
            let service = config.service.native();
            assert!(retirement.unremoved_idle(&service, &reply.replica));
            let mut copying = reply.replica.clone();
            copying.state = NativeReplicaState::InBuild;
            assert_eq!(
                retirement.unremoved_idle(&service, &copying),
                cut != "ready"
            );
            copying.replication_endpoint.clear();
            assert!(!retirement.unremoved_idle(&service, &copying));
            let mut stale = reply.replica.clone();
            stale.node.instance -= 1;
            assert!(!retirement.unremoved_idle(&service, &stale));
            let mut wrong_endpoint = reply.replica.clone();
            wrong_endpoint.replication_endpoint.clear();
            assert!(!retirement.unremoved_idle(&service, &wrong_endpoint));
            if cut == "ready" {
                wrong_endpoint.replication_endpoint = "changed".into();
                assert!(!retirement.unremoved_idle(&service, &wrong_endpoint));
            }
            let mut already_removed = retirement.clone();
            already_removed.before.repair.as_mut().unwrap().idle_removed = Some(true);
            assert!(!already_removed.unremoved_idle(&service, &reply.replica));
            let mut expected = decode_add_replica(&build.message).unwrap().0.replica;
            expected.current_role = NativeReplicaRole::None;
            expected.state = NativeReplicaState::Dropped;
            expected.up = false;
            if cut == "ready" {
                expected
                    .replication_endpoint
                    .clone_from(&reply.replica.replication_endpoint);
            }
            assert_eq!(request.replica, expected);
            reply.replica.state = NativeReplicaState::Dropped;
            let mut in_drop = reply.replica.clone();
            assert!(!retirement.unremoved_idle(&service, &in_drop));
            in_drop.up = false;
            assert!(retirement.unremoved_idle(&service, &in_drop));
            assert!(!already_removed.unremoved_idle(&service, &in_drop));
            assert!(!retirement.unremoved_idle(&service, &request.replica));
            let mut report = reply.clone();
            report.replica = in_drop;
            assert!(state
                .propose_observation(
                    build.node,
                    &remove_replica_reply_message(&report, Owner::Fm).unwrap()
                )
                .is_err());
            let result = remove_replica_reply_message(&reply, Owner::Fm).unwrap();
            assert!(state.propose_observation(2, &result).is_err());
            for change in 0..5 {
                let mut wrong = reply.clone();
                match change {
                    0 => wrong.error = -1,
                    1 => wrong.unit.current.configuration += 1,
                    2 => wrong.replica.instance += 1,
                    3 => wrong.replica.state = NativeReplicaState::Ready,
                    _ if cut == "ready" => wrong.replica.replication_endpoint.push_str("-changed"),
                    _ => wrong.replica.replication_endpoint.clear(),
                }
                assert!(state
                    .propose_observation(
                        build.node,
                        &remove_replica_reply_message(&wrong, Owner::Fm).unwrap()
                    )
                    .is_err());
            }
            let mut echo = reply.clone();
            echo.replica = request.replica.clone();
            let echoed = remove_replica_reply_message(&echo, Owner::Fm).unwrap();
            assert!(state.propose_observation(build.node, &echoed).is_err());
            let now = Duration::from_millis(config.retry_interval_ms);
            let retry = state.reconcile(now).unwrap().pop().unwrap();
            assert_eq!(remove, retry);
            assert!(state.propose_observation(build.node, &result).is_ok());
            echo.replica.instance += 1;
            assert!(state
                .propose_observation(
                    build.node,
                    &remove_replica_reply_message(&echo, Owner::Fm).unwrap()
                )
                .is_err());
            let accepted = state
                .propose_native_observation(
                    3,
                    build.node,
                    if victim == 0 { &echoed } else { &result },
                    now,
                )
                .unwrap();
            assert_eq!(
                accepted.before().repair.as_ref().unwrap().idle_removed,
                Some(false)
            );
            assert_eq!(
                accepted.after().repair.as_ref().unwrap().idle_removed,
                Some(true)
            );
            assert!(state.begin_pair_repair(idle.clone(), epoch).is_err());
            assert!(state
                .clone()
                .accept_native_proposal(
                    accepted.clone(),
                    Duration::from_millis(config.operation_timeout_ms)
                )
                .is_err());
            state.accept_native_proposal(accepted, now).unwrap();
            let history = recovery.idle_retirement.as_mut().unwrap();
            history.before = state.authority_projection();
            history.vacated = true;
            recovery.validate(&config).unwrap();
            state.begin_pair_repair(idle.clone(), epoch).unwrap();
            let assignment = state.status().pair_replacement.unwrap();
            assert!(assignment
                .validate(&config.deployment, &config.partition)
                .is_err());
            assignment
                .validate_for(&config.deployment, &config.partition, true)
                .unwrap();
            recovery.idle_retirement.as_mut().unwrap().before = state.authority_projection();
            // A.3 is reserved but the current binding and peer evidence still name A.2.
            recovery.validate(&config).unwrap();
            assert_eq!(recovery.exited(), Some(&idle));
            let mut skipped = recovery.clone();
            let reservation = skipped.idle_retirement.as_mut().unwrap();
            reservation.vacated = false;
            assert!(skipped.validate(&config).is_err());
            let mut skipped = recovery.clone();
            let reservation = skipped
                .idle_retirement
                .as_mut()
                .unwrap()
                .before
                .repair
                .as_mut()
                .unwrap()
                .successor
                .as_mut()
                .unwrap();
            reservation.replica_id += 1;
            reservation.replica_instance += 1;
            assert!(skipped.validate(&config).is_err());
            recovery.pending_build = Some(Box::new(assignment.clone()));
            assert_eq!(recovery.removed_voter(), Some(&original));
            assert_eq!(recovery.exited(), None);
            config.nodes[victim] = assignment.replacement;
            assert_eq!(config.nodes[victim].identity.instance, 3);
            assert!(config.nodes[victim].replica_id > idle.placement.replica_id);
            state.observe(victim, &node_up(&config, victim)).unwrap();
            state.observe(victim, &inventory).unwrap();
            let fresh = state.reconcile(now).unwrap().pop().unwrap();
            let fresh_reply = completion(&fresh.message);
            let mut views = vec![survivors.replicas.0.clone(); 3];
            let mut ready = decode_add_replica_reply(&fresh_reply).unwrap().0.replica;
            views[fresh.node].push(ready.clone());
            ready.state = NativeReplicaState::InBuild;
            views[victim] = vec![ready];
            assert_eq!(
                recovery.replay_build(&config, &views).unwrap(),
                decode_add_replica(&fresh.message).unwrap().0
            );
            let mut stale = views.clone();
            stale[victim][0].node = idle.placement.identity.native().unwrap();
            assert!(recovery.replay_build(&config, &stale).is_err());
            for fault in 0..4 {
                let mut changed = recovery.clone();
                let history = changed.idle_retirement.as_mut().unwrap();
                match fault {
                    0 => history.before.repair.as_mut().unwrap().idle_removed = Some(false),
                    1 => history.exit.configuration_epoch += 1,
                    2 => history.assignment.predecessor.placement.replica_instance += 1,
                    _ => changed.idle_retirement = None,
                }
                assert!(changed.validate(&config).is_err(), "fault {fault}");
            }
            state.observe(build.node, &result).unwrap();
            state.observe(build.node, &echoed).unwrap();
            state.observe(build.node, &add).unwrap();
            assert!(state.clone().disconnected(victim).is_err());
            assert!(state.propose_admission().unwrap().is_none());
            state.observe(fresh.node, &fresh_reply).unwrap();
            let admission = state.reconcile(now).unwrap().pop().unwrap();
            assert_eq!(state.authority_projection().completed, before.completed);
            let pending = state.authority_projection();
            recovery.pending_build = None;
            recovery.pending_admission = Some(Box::new(pending.clone()));
            recovery.idle_retirement.as_mut().unwrap().before = pending;
            assert_eq!(recovery.removed_voter(), None);
            let reply = completion(&admission.message);
            state.observe(admission.node, &reply).unwrap();
            assert_eq!(state.phase(), Phase::Serving);
            assert_eq!(state.status().configuration_epoch, Some(epoch + 1));
            let stable = stable_recovery(&state);
            recovery.expected = stable.expected.clone();
            let members = decode_do_reconfiguration_reply(&reply).unwrap().0.replicas;
            assert_eq!(
                recovery.replay(&config, &members.0).unwrap(),
                decode_do_reconfiguration(&admission.message).unwrap().0
            );
            assert_eq!(
                stable.replay(&config, &members.0).unwrap(),
                recovery.replay(&config, &members.0).unwrap()
            );
        }
    }
}

#[test]
fn disposable_pair_repair_requires_exact_removal_fresh_inventory_and_final_admission() {
    let mut config = config();
    config.schema_version = kuberic_fm::Lifetime::DisposablePair as u32;
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let replies = serving(&mut state);
    let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    let receipt = pair_termination(&config, &committed, 0);
    let inventory = replica_up_message(
        &ReplicaUp {
            last: true,
            ..Default::default()
        },
        Owner::Fm,
    )
    .unwrap();
    let delayed = state.propose_observation(0, &inventory).unwrap();
    state.confirm_pair_termination(receipt.clone()).unwrap();
    assert!(state
        .begin_pair_repair(receipt.clone(), receipt.configuration_epoch + 1)
        .is_err());
    let removal = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    state
        .observe(removal.node, &completion(&removal.message))
        .unwrap();
    let survivors = state.status().completed_configuration.unwrap();
    let epoch = survivors.configuration_epoch;
    let mut wrong = receipt.clone();
    wrong.host_pid += 10;
    assert!(state.begin_pair_repair(wrong, epoch).is_err());
    assert!(state.begin_pair_repair(receipt.clone(), epoch + 1).is_err());
    assert_eq!(
        state.begin_pair_repair(receipt.clone(), epoch).unwrap(),
        Some(0)
    );
    let assignment = state.status().pair_replacement.unwrap();
    assert_eq!(
        state.begin_pair_repair(receipt.clone(), epoch).unwrap(),
        None
    );
    assert_eq!(state.status().pair_replacement.as_ref(), Some(&assignment));
    assert!(state.confirm_pair_termination(receipt).is_err());
    let intent = state.authority_projection().repair.unwrap();
    assert!(!intent.predecessor_deleted);
    assert_eq!(
        intent.successor.unwrap().replica_id,
        assignment.replacement.replica_id
    );
    assert!(state.reconcile(Duration::ZERO).unwrap().is_empty());
    assert!(state.propose_observation(0, &inventory).is_err());
    let mut expired = state.clone();
    assert!(expired
        .reconcile(Duration::from_millis(config.operation_timeout_ms))
        .is_err());
    assert_eq!(expired.phase(), Phase::ControlUnknown);

    config.nodes[0] = assignment.replacement;
    state.observe(0, &node_up(&config, 0)).unwrap();
    assert!(state.accept_observation(delayed).is_err());
    assert!(state.reconcile(Duration::ZERO).unwrap().is_empty());
    state.observe(0, &inventory).unwrap();
    // A valid reply from the surviving Primary can already be staged when
    // the replacement disconnects. It must not discharge the repair later.
    let lose_replacement = |state: &State, work: &kuberic_fm::Outbound| {
        let mut failed = state.clone();
        let reply = failed
            .propose_observation(work.node, &completion(&work.message))
            .unwrap();
        let error = failed.disconnected(0).unwrap_err();
        assert!(error
            .to_string()
            .contains("unavailable before admission was confirmed"));
        assert!(failed.accept_observation(reply).is_err());
        assert!(failed.reconcile(Duration::ZERO).is_err());
        assert_eq!(failed.phase(), Phase::ControlUnknown);
        assert_eq!(failed.authority_projection(), state.authority_projection());
        assert_eq!(
            failed.status().pair_replacement,
            state.status().pair_replacement
        );
    };
    let build = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    assert_eq!(wire::action(&build.message).unwrap(), "AddReplica");
    let replica = decode_add_replica(&build.message).unwrap().0.replica;
    assert_eq!(replica.node, config.nodes[0].identity.native().unwrap());
    assert_eq!(replica.current_role, NativeReplicaRole::Idle);
    lose_replacement(&state, &build);
    state
        .observe(build.node, &completion(&build.message))
        .unwrap();
    let admission = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    lose_replacement(&state, &admission);
    assert_eq!(state.status().completed_configuration, Some(survivors));
    assert_eq!(state.phase(), Phase::Restoring);
    state
        .observe(admission.node, &completion(&admission.message))
        .unwrap();
    assert_eq!(state.phase(), Phase::Serving);
    assert!(state.status().pair_replacement.is_none());
    assert_eq!(
        state.status().completed_configuration.unwrap().members["1"].replica_id,
        replica.id
    );
}

#[test]
fn disposable_pair_rejects_queued_predecessor_inventory_at_the_same_placement() {
    let mut original = config();
    original.schema_version = kuberic_fm::Lifetime::DisposablePair as u32;
    let mut successor = original.clone();
    successor.nodes[0].identity.instance += 1;
    successor.nodes[0].replica_id += 1;
    successor.nodes[0].replica_instance += 1;

    // Empty bootstrap inventory has no replica body to identify its sender.
    let inventory = replica_up_message(
        &ReplicaUp {
            last: true,
            ..Default::default()
        },
        Owner::Fm,
    )
    .unwrap();
    let mut old = State::new(original.clone()).unwrap();
    old.observe(0, &node_up(&original, 0)).unwrap();
    let delayed = old.propose_observation(0, &inventory).unwrap();
    let mut current = State::new(successor.clone()).unwrap();
    current.observe(0, &node_up(&successor, 0)).unwrap();
    assert!(current
        .accept_observation(delayed)
        .unwrap_err()
        .to_string()
        .contains("incarnation"));
    assert!(current.observe(0, &inventory).unwrap().is_some());
}

#[test]
fn disposable_pairs_cannot_mix_with_fixed_nodes_or_repair_only_the_application() {
    let fixed = config();
    let mut pairs = fixed.clone();
    pairs.schema_version = kuberic_fm::Lifetime::DisposablePair as u32;
    let mut state = State::new(pairs.clone()).unwrap();
    assert!(state.propose_observation(0, &node_up(&fixed, 0)).is_err());
    assert!(State::new(fixed)
        .unwrap()
        .propose_observation(0, &node_up(&pairs, 0))
        .is_err());
    bootstrap(&mut state, &pairs);
    let replies = serving(&mut state);
    let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    let report = current_app_host_loss(&pairs, &committed, 1);
    let error = state.propose_app_host_loss(1, &report).unwrap_err();
    assert!(error.to_string().contains("verified termination"));
    assert!(state.authority_projection().repair.is_none());
}

#[test]
fn authority_projection_does_not_admit_created_or_ready_idle_replicas() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    let initial = state.authority_projection();
    assert!(initial.completed.is_none());
    assert_eq!(initial.accepted, Some(AcceptedIntent::Bootstrap));
    bootstrap(&mut state, &config);
    for action in ["AddPrimary", "AddReplica", "AddReplica"] {
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        assert_eq!(wire::action(&command.message).unwrap(), action);
        state
            .observe(command.node, &completion(&command.message))
            .unwrap();
        assert_eq!(state.authority_projection(), initial);
        assert!(state.status().completed_configuration.is_none());
    }
    let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    let reply = completion(&command.message);
    let proposal = state
        .propose_admission_completion(command.node, &reply)
        .unwrap()
        .unwrap();
    assert_eq!(state.authority_projection(), initial);
    state.accept_admission_completion(proposal).unwrap();
    let admitted = state.authority_projection();
    let completed = admitted.completed.as_ref().unwrap();
    assert_eq!(completed.primary_node_id, config.primary_node_id);
    for placement in &config.nodes {
        let replica = &completed.members[&placement.identity.id];
        assert_eq!(replica.replica_id, placement.replica_id);
        assert_eq!(replica.replica_instance, placement.replica_instance);
    }
    assert_eq!(
        state.status().completed_configuration.as_ref(),
        Some(completed)
    );
    assert!(admitted.accepted.is_none());
    assert!(admitted.repair.is_none());
}

#[test]
fn authority_projection_changes_handoff_intent_before_completed_membership() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    serving(&mut state);
    let baseline = state.authority_projection();
    let completed = baseline.completed.as_ref().unwrap();
    let target = &config.nodes[0].identity.id;
    let proposal = state
        .propose_switchover(target, completed.configuration_epoch)
        .unwrap()
        .unwrap();
    let intent = proposal.intent().clone();
    assert_eq!(state.authority_projection(), baseline);
    state.accept_switchover(proposal, Duration::ZERO).unwrap();
    let accepted = state.authority_projection();
    assert_eq!(accepted.completed, baseline.completed);
    assert_eq!(
        accepted.accepted,
        Some(AcceptedIntent::Switchover {
            source_node_id: completed.primary_node_id.clone(),
            target_node_id: target.clone(),
            previous_configuration_epoch: completed.configuration_epoch,
            configuration_epoch: intent.configuration_epoch,
        })
    );
    let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    let reply = completion(&command.message);
    let proposal = state
        .propose_switchover_completion(0, &reply)
        .unwrap()
        .unwrap();
    assert_eq!(state.authority_projection(), accepted);
    state.accept_switchover_completion(proposal).unwrap();
    let admitted = state.authority_projection();
    let final_configuration = admitted.completed.as_ref().unwrap();
    assert_eq!(final_configuration.primary_node_id, *target);
    assert_eq!(
        final_configuration.configuration_epoch,
        intent.configuration_epoch
    );
    assert_eq!(final_configuration.members, completed.members);
    assert!(admitted.accepted.is_none());
}

#[test]
fn authority_projection_retains_loss_predecessor_until_actual_fresh_admission() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let replies = serving(&mut state);
    let mut native = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    for victim in [0, 1, 0] {
        let node_id = &config.nodes[victim].identity.id;
        let baseline = state.authority_projection();
        let completed = baseline.completed.as_ref().unwrap();
        let predecessor = completed.members[node_id].clone();
        let report = current_app_host_loss(&config, &native, victim);
        let proposal = state
            .propose_app_host_loss(victim, &report)
            .unwrap()
            .unwrap();
        assert_eq!(state.authority_projection(), baseline);
        state.accept_app_host_loss(proposal).unwrap();
        let lost = state.authority_projection();
        assert_eq!(lost.completed, baseline.completed);
        let repair = lost.repair.as_ref().unwrap();
        assert_eq!(repair.node_id, *node_id);
        assert_eq!(repair.predecessor.identity, predecessor);
        assert_eq!(
            repair.predecessor.configuration_epoch,
            completed.configuration_epoch
        );
        assert!(repair.successor.is_none());
        assert!(!repair.predecessor_deleted);
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let request = decode_do_reconfiguration(&command.message).unwrap().0;
        assert_eq!(
            lost.accepted,
            Some(AcceptedIntent::Loss {
                configuration_epoch: request.configuration.unit.current.configuration,
                candidate_node_id: (completed.primary_node_id == *node_id).then(|| config.nodes
                    [command.node]
                    .identity
                    .id
                    .clone()),
            })
        );
        let reply = completion(&command.message);
        let proposal = state
            .propose_app_host_loss_completion(command.node, &reply)
            .unwrap()
            .unwrap();
        assert_eq!(state.authority_projection(), lost);
        state.accept_app_host_loss_completion(proposal).unwrap();
        let allocated = state.authority_projection();
        let reduced = allocated.completed.as_ref().unwrap();
        assert!(!reduced.members.contains_key(node_id));
        assert!(allocated.accepted.is_none());
        let repair = allocated.repair.as_ref().unwrap();
        let successor = repair.successor.as_ref().unwrap().clone();
        assert!(completed.members.values().all(|replica| {
            successor.replica_id > replica.replica_id
                && successor.replica_instance > replica.replica_instance
        }));
        assert_eq!(repair.predecessor.identity, predecessor);
        let deletion = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        state
            .observe(deletion.node, &completion(&deletion.message))
            .unwrap();
        let deleted = state.authority_projection();
        assert_eq!(deleted.completed, allocated.completed);
        assert!(deleted.repair.as_ref().unwrap().predecessor_deleted);
        let build = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        state
            .observe(build.node, &completion(&build.message))
            .unwrap();
        assert_eq!(state.authority_projection(), deleted);
        let admission = state.propose_admission().unwrap().unwrap();
        assert_eq!(state.authority_projection(), deleted);
        state.accept_admission(admission).unwrap();
        let admitting = state.authority_projection();
        assert_eq!(admitting.completed, deleted.completed);
        assert_eq!(admitting.repair, deleted.repair);
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let request = decode_do_reconfiguration(&command.message).unwrap().0;
        assert_eq!(
            admitting.accepted,
            Some(AcceptedIntent::AdmitRepair {
                configuration_epoch: request.configuration.unit.current.configuration,
            })
        );
        let reply = completion(&command.message);
        let proposal = state
            .propose_admission_completion(command.node, &reply)
            .unwrap()
            .unwrap();
        assert_eq!(state.authority_projection(), admitting);
        state.accept_admission_completion(proposal).unwrap();
        let admitted = state.authority_projection();
        assert_eq!(
            admitted.completed.as_ref().unwrap().members[node_id],
            successor
        );
        assert!(admitted.accepted.is_none());
        assert!(admitted.repair.is_none());
        native = decode_do_reconfiguration_reply(&reply).unwrap().0;
    }
}

#[test]
fn authority_projection_retains_native_redirection_and_intent_during_uncertainty() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let replies = serving(&mut state);
    let native = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    let baseline = state.authority_projection();
    state
        .observe(
            1,
            &replica_up_message(&current_app_host_loss(&config, &native, 1), Owner::Fm).unwrap(),
        )
        .unwrap();
    let original = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    let request = decode_do_reconfiguration(&original.message).unwrap().0;
    let report = candidate_change(&request, &config.nodes[2].identity.native().unwrap());
    let original_authority = state.authority_projection();
    let proposal = state
        .propose_candidate_change(original.node, &report)
        .unwrap()
        .unwrap();
    assert_eq!(state.authority_projection(), original_authority);
    state.accept_candidate_change(proposal).unwrap();
    let redirected = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    let request = decode_do_reconfiguration(&redirected.message).unwrap().0;
    let accepted = state.authority_projection();
    assert_eq!(accepted.completed, baseline.completed);
    assert_eq!(accepted.repair, original_authority.repair);
    assert_eq!(
        accepted.accepted,
        Some(AcceptedIntent::Loss {
            configuration_epoch: request.configuration.unit.current.configuration,
            candidate_node_id: Some(config.nodes[redirected.node].identity.id.clone()),
        })
    );
    state.fail("lost native control");
    assert_eq!(state.authority_projection(), accepted);
}

fn accept_planned_observation(
    state: &mut State,
    node: usize,
    message: &furpc::Message,
) -> Option<furpc::Message> {
    let unchanged = state.status();
    let proposal = state.propose_observation(node, message).unwrap();
    assert_eq!(state.propose_observation(node, message).unwrap(), proposal);
    assert_eq!(state.status(), unchanged);
    let response = state.accept_observation(proposal.clone()).unwrap();
    let accepted = state.status();
    let duplicate = state.accept_observation(proposal).unwrap();
    match (&response, &duplicate) {
        (Some(response), Some(duplicate)) => assert_message_eq(response, duplicate),
        (None, None) => {}
        _ => panic!("duplicate native observation changed its reply"),
    }
    assert_eq!(state.status(), accepted);
    response
}

#[test]
fn explicit_standalone_acceptance_preserves_fresh_lifecycle_and_owned_shutdown() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    assert!(state.propose_operation().unwrap().is_none());
    assert!(state.poll_operation(Duration::ZERO).unwrap().is_empty());
    for node in 0..3 {
        assert!(accept_planned_observation(&mut state, node, &node_up(&config, node)).is_some());
        assert!(state.propose_operation().unwrap().is_none());
        let report = ReplicaUp {
            last: true,
            ..ReplicaUp::default()
        };
        assert!(accept_planned_observation(
            &mut state,
            node,
            &replica_up_message(&report, Owner::Fm).unwrap(),
        )
        .is_some());
    }
    let mut completed = None;
    for stage in 0..4 {
        let now = Duration::from_millis(stage * 200);
        let unchanged = state.status();
        let proposal = state.propose_operation().unwrap().unwrap();
        assert_eq!(state.propose_operation().unwrap(), Some(proposal.clone()));
        assert_eq!(state.status(), unchanged);
        assert!(state.poll_operation(now).unwrap().is_empty());
        state.accept_operation(proposal.clone(), now).unwrap();
        state
            .accept_operation(
                proposal,
                now + Duration::from_millis(config.operation_timeout_ms - 1),
            )
            .unwrap();
        let command = state.poll_operation(now).unwrap().pop().unwrap();
        assert!(state
            .poll_operation(now + Duration::from_millis(99))
            .unwrap()
            .is_empty());
        assert_eq!(
            state
                .poll_operation(now + Duration::from_millis(100))
                .unwrap(),
            vec![command.clone()]
        );
        let reply = completion(&command.message);
        assert!(state.status().service_endpoint.is_none());
        if wire::action(&reply).unwrap() == "DoReconfigurationReply" {
            completed = Some(decode_do_reconfiguration_reply(&reply).unwrap().0);
        } else {
            assert!(state
                .propose_lifecycle_completion(command.node, &reply)
                .unwrap()
                .is_some());
        }
        assert!(accept_planned_observation(&mut state, command.node, &reply).is_none());
    }
    assert_eq!(state.phase(), Phase::Serving);
    let unchanged = state.status();
    let shutdown = state.propose_shutdown().unwrap();
    assert_eq!(state.propose_shutdown().unwrap(), shutdown);
    assert_eq!(state.status(), unchanged);
    state
        .accept_shutdown(shutdown.clone(), Duration::from_millis(800))
        .unwrap();
    state
        .accept_shutdown(
            shutdown,
            Duration::from_millis(800 + config.shutdown_timeout_ms - 1),
        )
        .unwrap();
    for stage in 0..3 {
        let now = Duration::from_millis(800 + stage * 200);
        let unchanged = state.status();
        let proposal = state.propose_operation().unwrap().unwrap();
        assert_eq!(state.propose_operation().unwrap(), Some(proposal.clone()));
        assert_eq!(state.status(), unchanged);
        let report = if stage == 0 {
            let report = replica_up_message(
                &current_app_host_loss(&config, completed.as_ref().unwrap(), 0),
                Owner::Fm,
            )
            .unwrap();
            assert!(state.propose_observation(0, &report).is_err());
            assert_eq!(state.status(), unchanged);
            Some(report)
        } else {
            None
        };
        assert!(state.poll_operation(now).unwrap().is_empty());
        state.accept_operation(proposal.clone(), now).unwrap();
        state.accept_operation(proposal, now).unwrap();
        if let Some(report) = report {
            assert!(state.propose_observation(0, &report).is_ok());
        }
        let command = state.poll_operation(now).unwrap().pop().unwrap();
        let reply = completion(&command.message);
        let unchanged = state.status();
        let completion = state
            .propose_lifecycle_completion(command.node, &reply)
            .unwrap()
            .unwrap();
        assert_eq!(state.status(), unchanged);
        state
            .accept_lifecycle_completion(completion.clone())
            .unwrap();
        state.accept_lifecycle_completion(completion).unwrap();
        assert!(accept_planned_observation(&mut state, command.node, &reply).is_none());
    }
    assert_eq!(state.phase(), Phase::AwaitingNodeShutdown);
    for node in 0..3 {
        state.disconnected(node).unwrap();
    }
    assert_eq!(state.phase(), Phase::Stopped);
}

#[test]
fn standalone_proposals_reject_foreign_scope_and_stale_native_operations() {
    for changed in ["deployment", "fm_instance", "replica_instance"] {
        let config = config();
        let mut foreign = config.clone();
        match changed {
            "deployment" => foreign.deployment = "33333333-3333-4333-8333-333333333333".into(),
            "fm_instance" => foreign.fm.identity.instance += 1,
            "replica_instance" => foreign.nodes[1].replica_instance += 1,
            _ => unreachable!(),
        }
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let operation = state.propose_operation().unwrap().unwrap();
        state
            .accept_operation(operation.clone(), Duration::ZERO)
            .unwrap();
        let pending = state.poll_operation(Duration::ZERO).unwrap().pop().unwrap();
        let mut other = State::new(foreign.clone()).unwrap();
        bootstrap(&mut other, &foreign);
        let foreign_operation = other.propose_operation().unwrap().unwrap();
        other
            .accept_operation(foreign_operation.clone(), Duration::ZERO)
            .unwrap();
        let command = other.poll_operation(Duration::ZERO).unwrap().pop().unwrap();
        let reply = completion(&command.message);
        let lifecycle = other
            .propose_lifecycle_completion(command.node, &reply)
            .unwrap()
            .unwrap();
        let observation = other.propose_observation(command.node, &reply).unwrap();
        let unchanged = state.status();
        assert!(
            state
                .accept_operation(foreign_operation, Duration::ZERO)
                .is_err(),
            "{changed}"
        );
        assert!(
            state.accept_lifecycle_completion(lifecycle).is_err(),
            "{changed}"
        );
        assert!(state.accept_observation(observation).is_err(), "{changed}");
        assert_eq!(state.status(), unchanged);
        assert_eq!(
            state.poll_operation(Duration::from_millis(100)).unwrap(),
            vec![pending.clone()]
        );
        assert!(accept_planned_observation(
            &mut state,
            pending.node,
            &completion(&pending.message)
        )
        .is_none());
        let next = state.propose_operation().unwrap().unwrap();
        state
            .accept_operation(next, Duration::from_millis(100))
            .unwrap();
        let building = state.status();
        assert!(state
            .accept_operation(operation, Duration::from_millis(100))
            .is_err());
        assert_eq!(state.status(), building);
        assert_eq!(
            wire::action(&state.poll_operation(Duration::from_millis(100)).unwrap()[0].message)
                .unwrap(),
            "AddReplica"
        );
    }
}

#[test]
fn shutdown_proposal_cannot_replace_an_accepted_handoff() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    serving(&mut state);
    let shutdown = state.propose_shutdown().unwrap();
    let epoch = state.status().configuration_epoch.unwrap();
    state
        .request_switchover("1", epoch, Duration::ZERO)
        .unwrap();
    let switching = state.status();
    assert!(state.accept_shutdown(shutdown, Duration::ZERO).is_err());
    assert_eq!(state.status(), switching);
    let proposal = state.propose_operation().unwrap().unwrap();
    assert_eq!(state.status(), switching);
    state.accept_operation(proposal, Duration::ZERO).unwrap();
    let command = state.poll_operation(Duration::ZERO).unwrap().pop().unwrap();
    assert_eq!(wire::action(&command.message).unwrap(), "DoReconfiguration");
}

fn start_failover(state: &mut State, config: &kuberic_fm::Config) -> kuberic_fm::Outbound {
    start_app_host_loss(state, config, 1)
}

fn start_app_host_loss(
    state: &mut State,
    config: &kuberic_fm::Config,
    victim: usize,
) -> kuberic_fm::Outbound {
    let replies = serving(state);
    let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    state
        .observe(
            victim,
            &replica_up_message(
                &current_app_host_loss(config, &committed, victim),
                Owner::Fm,
            )
            .unwrap(),
        )
        .unwrap();
    state.reconcile(Duration::ZERO).unwrap().pop().unwrap()
}

#[test]
fn application_loss_completion_plans_repair_without_advancing_authority_or_pending_work() {
    for victim in 0..3 {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let command = start_app_host_loss(&mut state, &config, victim);
        let reply = completion(&command.message);
        let unchanged = state.status();
        assert!(state
            .propose_app_host_loss_completion((command.node + 1) % 3, &reply)
            .is_err());
        let proposal = state
            .propose_app_host_loss_completion(command.node, &reply)
            .unwrap()
            .unwrap();
        assert_eq!(
            state
                .propose_app_host_loss_completion(command.node, &reply)
                .unwrap(),
            Some(proposal.clone())
        );
        assert_eq!(state.status(), unchanged);
        assert_eq!(
            state.reconcile(Duration::from_millis(100)).unwrap(),
            vec![command.clone()]
        );
        state
            .accept_app_host_loss_completion(proposal.clone())
            .unwrap();
        let completed = state.status();
        assert_eq!(state.phase(), Phase::Restoring);
        assert_eq!(
            completed.primary_node_id,
            config.nodes[command.node].identity.id
        );
        let final_reply = decode_do_reconfiguration_reply(&reply).unwrap().0;
        assert_eq!(
            completed.configuration_epoch,
            Some(final_reply.unit.current.configuration)
        );
        let deletion = state
            .reconcile(Duration::from_millis(100))
            .unwrap()
            .pop()
            .unwrap();
        let predecessor = decode_delete_replica(&deletion.message)
            .unwrap()
            .0
            .replica
            .0;
        assert_eq!(deletion.node, victim);
        assert_eq!(
            predecessor.unit.current.configuration,
            unchanged.configuration_epoch.unwrap()
        );
        assert_eq!(
            (predecessor.replica.id, predecessor.replica.instance),
            (
                config.nodes[victim].replica_id,
                config.nodes[victim].replica_instance
            )
        );
        state
            .accept_app_host_loss_completion(proposal.clone())
            .unwrap();
        state.observe(command.node, &reply).unwrap();
        assert!(state
            .propose_app_host_loss_completion(command.node, &reply)
            .unwrap()
            .is_none());
        assert_eq!(state.status(), completed);
        assert_eq!(
            state.reconcile(Duration::from_millis(200)).unwrap(),
            vec![deletion.clone()]
        );
        state
            .observe(deletion.node, &completion(&deletion.message))
            .unwrap();
        let build = state
            .reconcile(Duration::from_millis(200))
            .unwrap()
            .pop()
            .unwrap();
        let fresh = decode_add_replica(&build.message).unwrap().0.replica;
        let maximum = config
            .nodes
            .iter()
            .flat_map(|node| [node.replica_id, node.replica_instance])
            .max()
            .unwrap();
        assert_eq!((fresh.id, fresh.instance), (maximum + 1, maximum + 1));
        state.accept_app_host_loss_completion(proposal).unwrap();
        assert_eq!(
            state.reconcile(Duration::from_millis(300)).unwrap(),
            vec![build]
        );
    }
}

#[test]
fn application_loss_completion_revalidates_fm_authority_and_original_predecessor() {
    for changed in [
        "deployment",
        "fm_instance",
        "fm_generation",
        "replica_instance",
    ] {
        let config = config();
        let mut foreign = config.clone();
        match changed {
            "deployment" => foreign.deployment = "33333333-3333-4333-8333-333333333333".into(),
            "fm_instance" => foreign.fm.identity.instance += 1,
            "fm_generation" => foreign.fm.generation += 1,
            "replica_instance" => foreign.nodes[1].replica_instance += 1,
            _ => unreachable!(),
        }
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let pending = start_failover(&mut state, &config);
        let mut other = State::new(foreign.clone()).unwrap();
        bootstrap(&mut other, &foreign);
        let command = start_failover(&mut other, &foreign);
        let reply = completion(&command.message);
        if changed == "replica_instance" {
            assert_message_eq(&reply, &completion(&pending.message));
        }
        let proposal = other
            .propose_app_host_loss_completion(command.node, &reply)
            .unwrap()
            .unwrap();
        let unchanged = state.status();
        assert!(
            state.accept_app_host_loss_completion(proposal).is_err(),
            "{changed}"
        );
        assert_eq!(state.status(), unchanged);
        assert_eq!(
            state.reconcile(Duration::from_millis(100)).unwrap(),
            vec![pending]
        );
    }
}

#[test]
fn exhausted_repair_identity_never_partially_accepts_a_loss_completion() {
    for victim in [0, 1] {
        let mut config = config();
        config.nodes[2].replica_instance = i64::MAX;
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let command = start_app_host_loss(&mut state, &config, victim);
        let reply = completion(&command.message);
        let unchanged = state.status();
        let error = state
            .propose_app_host_loss_completion(command.node, &reply)
            .unwrap_err();
        assert!(error.to_string().contains("repair identity overflow"));
        assert_eq!(state.status(), unchanged);
        assert_eq!(
            state.reconcile(Duration::from_millis(100)).unwrap(),
            vec![command.clone()]
        );
        let error = state.observe(command.node, &reply).unwrap_err();
        assert!(error.to_string().contains("repair identity overflow"));
        let blocked = state.status();
        assert_eq!(blocked.phase, Phase::ControlUnknown);
        assert_eq!(blocked.primary_node_id, unchanged.primary_node_id);
        assert_eq!(blocked.configuration_epoch, unchanged.configuration_epoch);
        assert_eq!(blocked.restoring_node_id, unchanged.restoring_node_id);
        assert!(blocked.service_endpoint.is_none());
    }
}

fn pending_admission(
    state: &mut State,
    config: &kuberic_fm::Config,
    repair: bool,
) -> kuberic_fm::Outbound {
    bootstrap(state, config);
    if repair {
        let replies = serving(state);
        let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
        state
            .observe(
                0,
                &replica_up_message(&current_app_host_loss(config, &committed, 0), Owner::Fm)
                    .unwrap(),
            )
            .unwrap();
    }
    for _ in 0..3 {
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        state
            .observe(command.node, &completion(&command.message))
            .unwrap();
    }
    state.reconcile(Duration::ZERO).unwrap().pop().unwrap()
}

#[test]
fn application_loss_proposals_are_pure_and_duplicates_preserve_current_intent() {
    for victim in 0..3 {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let replies = serving(&mut state);
        let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
        let report = current_app_host_loss(&config, &committed, victim);
        let unchanged = state.status();
        assert!(state.propose_app_host_loss(3, &report).is_err());
        let mut invalid = report.clone();
        invalid.from_fmm = true;
        assert!(state.propose_app_host_loss(victim, &invalid).is_err());
        let proposal = state
            .propose_app_host_loss(victim, &report)
            .unwrap()
            .unwrap();
        assert_eq!(
            state.propose_app_host_loss(victim, &report).unwrap(),
            Some(proposal.clone())
        );
        assert_eq!(state.status(), unchanged);
        assert!(state.reconcile(Duration::ZERO).unwrap().is_empty());

        let other = (victim + 1) % 3;
        let competing = state
            .propose_app_host_loss(other, &current_app_host_loss(&config, &committed, other))
            .unwrap()
            .unwrap();
        state.accept_app_host_loss(proposal.clone()).unwrap();
        let accepted = state.status();
        assert!(state.accept_app_host_loss(competing).is_err());
        assert_eq!(state.status(), accepted);
        assert!(state
            .propose_app_host_loss(victim, &report)
            .unwrap()
            .is_none());
        state.accept_app_host_loss(proposal.clone()).unwrap();
        let ack = state
            .observe(victim, &replica_up_message(&report, Owner::Fm).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(decode_replica_up_reply(&ack).unwrap().0, report);
        assert_eq!(state.status(), accepted);

        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        state.accept_app_host_loss(proposal.clone()).unwrap();
        assert_eq!(
            state.reconcile(Duration::from_millis(100)).unwrap(),
            vec![command.clone()]
        );
        if config.nodes[victim].identity.id == config.primary_node_id {
            let request = decode_do_reconfiguration(&command.message).unwrap().0;
            let selected = (0..3)
                .find(|node| *node != victim && *node != command.node)
                .unwrap();
            state
                .observe(
                    command.node,
                    &change_configuration_message(
                        &candidate_change(
                            &request,
                            &config.nodes[selected].identity.native().unwrap(),
                        ),
                        Owner::Fm,
                    )
                    .unwrap(),
                )
                .unwrap();
            let redirected = state
                .reconcile(Duration::from_millis(100))
                .unwrap()
                .pop()
                .unwrap();
            state.accept_app_host_loss(proposal).unwrap();
            assert_eq!(
                state.reconcile(Duration::from_millis(200)).unwrap(),
                vec![redirected]
            );
        }
    }
}

#[test]
fn application_loss_acceptance_revalidates_authority_and_native_membership() {
    for changed in [
        "deployment",
        "fm_instance",
        "fm_generation",
        "replica_instance",
    ] {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let replies = serving(&mut state);
        let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
        let report = current_app_host_loss(&config, &committed, 1);

        let mut foreign = config.clone();
        match changed {
            "deployment" => foreign.deployment = "33333333-3333-4333-8333-333333333333".into(),
            "fm_instance" => foreign.fm.identity.instance += 1,
            "fm_generation" => foreign.fm.generation += 1,
            "replica_instance" => foreign.nodes[0].replica_instance += 1,
            _ => unreachable!(),
        }
        let mut other = State::new(foreign.clone()).unwrap();
        bootstrap(&mut other, &foreign);
        serving(&mut other);
        let proposal = other.propose_app_host_loss(1, &report).unwrap().unwrap();
        let unchanged = state.status();
        assert!(
            state.accept_app_host_loss(proposal.clone()).is_err(),
            "{changed}"
        );
        assert_eq!(state.status(), unchanged);
        assert!(state.reconcile(Duration::ZERO).unwrap().is_empty());

        let local = state.propose_app_host_loss(1, &report).unwrap().unwrap();
        state.accept_app_host_loss(local).unwrap();
        let accepted = state.status();
        if changed != "replica_instance" {
            assert!(state.accept_app_host_loss(proposal).is_err(), "{changed}");
            assert_eq!(state.status(), accepted);
        }
    }
}

#[test]
fn candidate_change_planning_and_competing_reports_preserve_exact_issued_work() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let original = start_failover(&mut state, &config);
    let request = decode_do_reconfiguration(&original.message).unwrap().0;
    let report = candidate_change(&request, &config.nodes[2].identity.native().unwrap());
    let unchanged = state.status();
    let proposal = state
        .propose_candidate_change(original.node, &report)
        .unwrap()
        .unwrap();
    assert_eq!(
        state
            .propose_candidate_change(original.node, &report)
            .unwrap(),
        Some(proposal.clone())
    );
    let mut competing = report.clone();
    competing
        .replicas
        .0
        .iter_mut()
        .find(|replica| replica.last_lsn >= 0)
        .unwrap()
        .last_lsn += 1;
    let competing = state
        .propose_candidate_change(original.node, &competing)
        .unwrap()
        .unwrap();
    assert_eq!(state.status(), unchanged);
    assert_eq!(
        state.reconcile(Duration::from_millis(100)).unwrap(),
        vec![original.clone()]
    );
    state.accept_candidate_change(proposal.clone()).unwrap();
    assert!(state.accept_candidate_change(competing).is_err());
    assert_eq!(state.status(), unchanged);
    let redirected = state
        .reconcile(Duration::from_millis(100))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(redirected.node, 2);
    let next = decode_do_reconfiguration(&redirected.message).unwrap().0;
    assert_eq!(
        next.configuration.unit.current.configuration,
        request.configuration.unit.current.configuration + 0x1_0000_0001
    );
    assert_eq!(
        next.configuration.unit.previous,
        request.configuration.unit.previous
    );
    state.accept_candidate_change(proposal.clone()).unwrap();
    assert!(state
        .propose_candidate_change(original.node, &report)
        .unwrap()
        .is_none());
    let message = change_configuration_message(&report, Owner::Fm).unwrap();
    assert!(state.observe(original.node, &message).unwrap().is_none());
    assert_eq!(
        state.reconcile(Duration::from_millis(200)).unwrap(),
        vec![redirected.clone()]
    );
    state
        .observe(redirected.node, &completion(&redirected.message))
        .unwrap();
    let deletion = state
        .reconcile(Duration::from_millis(200))
        .unwrap()
        .pop()
        .unwrap();
    let restoring = state.status();
    state.accept_candidate_change(proposal).unwrap();
    assert!(state.observe(original.node, &message).unwrap().is_none());
    assert_eq!(state.status(), restoring);
    assert_eq!(
        state.reconcile(Duration::from_millis(300)).unwrap(),
        vec![deletion]
    );
}

#[test]
fn candidate_change_acceptance_revalidates_authority_and_frozen_native_intent() {
    for changed in [
        "deployment",
        "fm_instance",
        "fm_generation",
        "replica_instance",
    ] {
        let config = config();
        let mut foreign = config.clone();
        match changed {
            "deployment" => foreign.deployment = "33333333-3333-4333-8333-333333333333".into(),
            "fm_instance" => foreign.fm.identity.instance += 1,
            "fm_generation" => foreign.fm.generation += 1,
            "replica_instance" => foreign.nodes[1].replica_instance += 1,
            _ => unreachable!(),
        }
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let pending = start_failover(&mut state, &config);
        let mut other = State::new(foreign.clone()).unwrap();
        bootstrap(&mut other, &foreign);
        let command = start_failover(&mut other, &foreign);
        let request = decode_do_reconfiguration(&command.message).unwrap().0;
        let report = candidate_change(&request, &foreign.nodes[2].identity.native().unwrap());
        let proposal = other
            .propose_candidate_change(command.node, &report)
            .unwrap()
            .unwrap();
        let unchanged = state.status();
        assert!(
            state.accept_candidate_change(proposal.clone()).is_err(),
            "{changed}"
        );
        assert_eq!(state.status(), unchanged);
        assert_eq!(
            state.reconcile(Duration::from_millis(100)).unwrap(),
            vec![pending.clone()]
        );

        let request = decode_do_reconfiguration(&pending.message).unwrap().0;
        let report = candidate_change(&request, &config.nodes[2].identity.native().unwrap());
        let local = state
            .propose_candidate_change(pending.node, &report)
            .unwrap()
            .unwrap();
        state.accept_candidate_change(local).unwrap();
        assert!(
            state.accept_candidate_change(proposal).is_err(),
            "{changed}"
        );
        assert_eq!(state.status(), unchanged);
        assert_eq!(
            state
                .reconcile(Duration::from_millis(100))
                .unwrap()
                .pop()
                .unwrap()
                .node,
            2
        );
    }
}

#[test]
fn candidate_redirection_retains_pc_and_requires_new_candidate_completion_before_repair_and_handoff(
) {
    for handoff in [false, true] {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let replies = serving(&mut state);
        let mut committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
        if handoff {
            state
                .request_switchover("1", committed.unit.current.configuration, Duration::ZERO)
                .unwrap();
            let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            let reply = completion(&command.message);
            state.observe(0, &reply).unwrap();
            committed = decode_do_reconfiguration_reply(&reply).unwrap().0;
        }
        let lost = if handoff { 0 } else { 1 };
        state
            .observe(
                lost,
                &replica_up_message(&current_app_host_loss(&config, &committed, lost), Owner::Fm)
                    .unwrap(),
            )
            .unwrap();
        let initial = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let intent = decode_do_reconfiguration(&initial.message).unwrap().0;
        let stale_completion = state
            .propose_app_host_loss_completion(initial.node, &completion(&initial.message))
            .unwrap()
            .unwrap();
        let selected = 2;
        let recommendation =
            candidate_change(&intent, &config.nodes[selected].identity.native().unwrap());
        let unchanged = state.status();
        let proposal = state
            .propose_candidate_change(initial.node, &recommendation)
            .unwrap()
            .unwrap();
        assert_eq!(state.status(), unchanged);
        assert!(state.reconcile(Duration::ZERO).unwrap().is_empty());
        let report = change_configuration_message(&recommendation, Owner::Fm).unwrap();
        let ack = state.observe(initial.node, &report).unwrap().unwrap();
        let (ack_body, generation) = decode_change_configuration_reply(&ack).unwrap();
        assert_eq!(generation, config.generation().unwrap());
        assert_eq!(ack_body.unit.previous, intent.configuration.unit.previous);
        assert_eq!(
            ack_body.unit.current.configuration,
            intent.configuration.unit.current.configuration + 0x1_0000_0001
        );
        assert_eq!(state.phase(), Phase::Reconfiguring);
        assert_eq!(
            state.status().configuration_epoch,
            Some(committed.unit.current.configuration)
        );
        assert_eq!(
            state.status().primary_node_id,
            config.nodes[lost].identity.id
        );
        assert!(state.status().service_endpoint.is_none());
        let redirected = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        assert_eq!(redirected.node, selected);
        let next = decode_do_reconfiguration(&redirected.message).unwrap().0;
        assert_eq!(next.configuration.unit, ack_body.unit);
        assert_eq!(
            next.configuration.unit.current.data_loss,
            committed.unit.current.data_loss
        );
        for replica in &next.configuration.replicas.0 {
            let before = intent
                .configuration
                .replicas
                .0
                .iter()
                .find(|r| r.node == replica.node)
                .unwrap();
            let mut expected = before.clone();
            if expected.current_role == NativeReplicaRole::Primary {
                expected.current_role = NativeReplicaRole::Secondary;
            }
            if expected.node == config.nodes[selected].identity.native().unwrap() {
                expected.current_role = NativeReplicaRole::Primary;
                (expected.first_lsn, expected.last_lsn) = (1, 9);
            }
            assert_eq!(replica, &expected);
        }
        assert!(state.observe(initial.node, &report).unwrap().is_none());
        let unchanged = state.status();
        assert!(state
            .accept_app_host_loss_completion(stale_completion)
            .is_err());
        assert_eq!(state.status(), unchanged);
        state
            .observe(initial.node, &completion(&initial.message))
            .unwrap();
        let old_reply = completed_configuration(&intent);
        let endpoint = AddInstance {
            unit: intent.configuration.unit.clone(),
            service: intent.configuration.service.clone(),
            replica: old_reply
                .replicas
                .0
                .iter()
                .find(|r| r.current_role == NativeReplicaRole::Primary)
                .unwrap()
                .clone(),
        };
        assert!(state
            .observe(
                initial.node,
                &replica_endpoint_updated_message(&endpoint, Owner::Fm).unwrap()
            )
            .unwrap()
            .is_some());
        assert!(state.status().service_endpoint.is_none());
        assert_eq!(
            state.reconcile(Duration::from_millis(100)).unwrap(),
            vec![redirected.clone()]
        );
        let reply = completion(&redirected.message);
        let unchanged = state.status();
        let completion_proposal = state
            .propose_app_host_loss_completion(selected, &reply)
            .unwrap()
            .unwrap();
        assert_eq!(state.status(), unchanged);
        state
            .accept_app_host_loss_completion(completion_proposal)
            .unwrap();
        state.observe(selected, &reply).unwrap();
        assert_eq!(state.phase(), Phase::Restoring);
        assert_eq!(
            state.status().primary_node_id,
            config.nodes[selected].identity.id
        );
        let replies = restore(&mut state, Duration::from_millis(100));
        let repaired = decode_do_reconfiguration_reply(&replies[2].1).unwrap().0;
        state.observe(initial.node, &report).unwrap();
        state
            .observe(initial.node, &completion(&initial.message))
            .unwrap();
        assert_eq!(state.phase(), Phase::Serving);
        let fresh = repaired
            .replicas
            .0
            .iter()
            .find(|r| r.node == config.nodes[lost].identity.native().unwrap())
            .unwrap();
        assert!(fresh.id > config.nodes[lost].replica_id);
        state
            .request_switchover(
                &config.nodes[lost].identity.id,
                repaired.unit.current.configuration,
                Duration::from_millis(100),
            )
            .unwrap();
        let command = state
            .reconcile(Duration::from_millis(100))
            .unwrap()
            .pop()
            .unwrap();
        let switching = state.status();
        state.accept_candidate_change(proposal).unwrap();
        assert_eq!(state.status(), switching);
        state.observe(lost, &completion(&command.message)).unwrap();
        state.request_shutdown(Duration::from_millis(100)).unwrap();
        let mut deleted = Vec::new();
        for _ in 0..3 {
            let command = state
                .reconcile(Duration::from_millis(100))
                .unwrap()
                .pop()
                .unwrap();
            state
                .observe(command.node, &completion(&command.message))
                .unwrap();
            deleted.push(command.node);
        }
        assert_eq!(deleted.last(), Some(&lost));
        for node in 0..3 {
            state.disconnected(node).unwrap();
        }
        assert_eq!(state.phase(), Phase::Stopped);
    }
}

#[test]
fn candidate_change_rejects_changed_authority_and_ambiguous_or_ineligible_progress() {
    let config = config();
    for fault in 0..19 {
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let command = start_failover(&mut state, &config);
        let intent = decode_do_reconfiguration(&command.message).unwrap().0;
        let mut report = candidate_change(&intent, &config.nodes[2].identity.native().unwrap());
        let selected = report
            .replicas
            .0
            .iter()
            .position(|r| r.last_lsn >= 0)
            .unwrap();
        let mut source = command.node;
        let mut owner = Owner::Fm;
        match fault {
            0 => source = 2,
            1 => report.unit.current.configuration += 1,
            2 => report.unit.previous.configuration += 1,
            3 => report.unit.current.data_loss += 1,
            4 => report.unit.minimum = 1,
            5 => report.service.update_version += 1,
            6 => report.replicas.0[selected].instance += 1,
            7 => report.replicas.0[0] = report.replicas.0[selected].clone(),
            8 => report.replicas.0[selected]
                .replication_endpoint
                .push_str("/changed"),
            9 => report.replicas.0[selected].service_endpoint = "unconfirmed-writer".into(),
            10 => report.replicas.0[selected].current_role = NativeReplicaRole::Primary,
            11 => report.replicas.0[selected].up = false,
            12 => report.replicas.0[selected].state = NativeReplicaState::InBuild,
            13 => report.replicas.0[selected].first_lsn = -1,
            14 => {
                for r in &mut report.replicas.0 {
                    r.first_lsn = -1;
                    r.last_lsn = -1;
                }
            }
            15 => {
                report.replicas.0[0].first_lsn = 1;
                report.replicas.0[0].last_lsn = 99;
            }
            16 => report.replicas.0[0].first_lsn = 1,
            17 => report.replicas.0[selected].previous_role = NativeReplicaRole::Secondary,
            _ => owner = Owner::Fmm,
        }
        let unchanged = state.status();
        if owner == Owner::Fm {
            assert!(
                state.propose_candidate_change(source, &report).is_err(),
                "fault {fault}"
            );
            assert_eq!(state.status(), unchanged);
        }
        assert!(
            state
                .observe(
                    source,
                    &change_configuration_message(&report, owner).unwrap()
                )
                .is_err(),
            "fault {fault}"
        );
        assert_eq!(state.phase(), Phase::ControlUnknown);
        assert!(state.status().service_endpoint.is_none());
    }
}

#[test]
fn redirected_completion_never_accepts_a_new_epoch_reply_from_the_old_candidate() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let original = start_failover(&mut state, &config);
    let request = decode_do_reconfiguration(&original.message).unwrap().0;
    state
        .observe(
            original.node,
            &change_configuration_message(
                &candidate_change(&request, &config.nodes[2].identity.native().unwrap()),
                Owner::Fm,
            )
            .unwrap(),
        )
        .unwrap();
    let redirected = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    assert!(state
        .observe(original.node, &completion(&redirected.message))
        .is_err());
    assert_eq!(state.phase(), Phase::ControlUnknown);
    assert!(state.status().service_endpoint.is_none());
}

#[test]
fn redirection_budget_and_replica_admission_follow_each_new_repaired_failover() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let replies = serving(&mut state);
    let mut committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    for _ in 0..35 {
        let lost = config
            .nodes
            .iter()
            .position(|node| node.identity.id == state.status().primary_node_id)
            .unwrap();
        state
            .observe(
                lost,
                &replica_up_message(&current_app_host_loss(&config, &committed, lost), Owner::Fm)
                    .unwrap(),
            )
            .unwrap();
        let original = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let selected = (0..3)
            .find(|node| *node != lost && *node != original.node)
            .unwrap();
        let request = decode_do_reconfiguration(&original.message).unwrap().0;
        state
            .observe(
                original.node,
                &change_configuration_message(
                    &candidate_change(&request, &config.nodes[selected].identity.native().unwrap()),
                    Owner::Fm,
                )
                .unwrap(),
            )
            .unwrap();
        let redirected = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        assert_eq!(redirected.node, selected);
        state
            .observe(selected, &completion(&redirected.message))
            .unwrap();
        let restored = restore(&mut state, Duration::ZERO);
        committed = decode_do_reconfiguration_reply(&restored[2].1).unwrap().0;
        assert_eq!(
            state.status().primary_node_id,
            config.nodes[selected].identity.id
        );
    }
}

#[test]
fn candidate_redirection_duplicates_preserve_deadlines_and_new_rounds_are_bounded() {
    let config = config();
    for exhaust in [false, true] {
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let mut command = start_failover(&mut state, &config);
        let mut retained = None;
        for round in 0..=config.nodes.len() {
            let intent = decode_do_reconfiguration(&command.message).unwrap().0;
            let selected = if command.node == 0 { 2 } else { 0 };
            let recommendation =
                candidate_change(&intent, &config.nodes[selected].identity.native().unwrap());
            let unchanged = state.status();
            let proposal = state.propose_candidate_change(command.node, &recommendation);
            assert_eq!(state.status(), unchanged);
            let report = change_configuration_message(&recommendation, Owner::Fm).unwrap();
            let source = command.node;
            let result = state.observe(source, &report);
            if exhaust && round == config.nodes.len() {
                assert!(proposal
                    .unwrap_err()
                    .to_string()
                    .contains("budget exhausted"));
                assert!(result.unwrap_err().to_string().contains("budget exhausted"));
                break;
            }
            let proposal = proposal.unwrap().unwrap();
            state.accept_candidate_change(proposal.clone()).unwrap();
            let next = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            assert!(result.unwrap().is_some());
            assert!(state.observe(source, &report).unwrap().is_none());
            command = next;
            if !exhaust {
                retained = Some((source, report, proposal));
                break;
            }
        }
        if let Some((source, report, proposal)) = retained {
            for now in (100..config.operation_timeout_ms).step_by(100) {
                state.accept_candidate_change(proposal.clone()).unwrap();
                state.observe(source, &report).unwrap();
                assert_eq!(
                    state.reconcile(Duration::from_millis(now)).unwrap(),
                    vec![command.clone()]
                );
            }
            assert!(state
                .reconcile(Duration::from_millis(config.operation_timeout_ms))
                .is_err());
        }
        assert_eq!(state.phase(), Phase::ControlUnknown);
        assert!(state.status().service_endpoint.is_none());
    }
}

#[test]
fn candidate_change_is_not_admitted_outside_an_issued_primary_failover() {
    for phase in 0..4 {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let replies = serving(&mut state);
        let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
        let mut request = DoReconfiguration {
            configuration: Configuration {
                unit: committed.unit.clone(),
                service: config.service.native(),
                replicas: committed.replicas.clone(),
            },
            phase0_duration: i64::MAX,
        };
        let mut source = 0;
        if phase == 1 {
            state
                .request_switchover("1", committed.unit.current.configuration, Duration::ZERO)
                .unwrap();
            let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            source = command.node;
            request = decode_do_reconfiguration(&command.message).unwrap().0;
        } else if phase >= 2 {
            let lost = if phase == 2 { 0 } else { 1 };
            state
                .observe(
                    lost,
                    &replica_up_message(
                        &current_app_host_loss(&config, &committed, lost),
                        Owner::Fm,
                    )
                    .unwrap(),
                )
                .unwrap();
            if phase == 2 {
                let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
                source = command.node;
                request = decode_do_reconfiguration(&command.message).unwrap().0;
            }
        }
        let recommendation =
            candidate_change(&request, &config.nodes[2].identity.native().unwrap());
        let unchanged = state.status();
        assert!(
            state
                .propose_candidate_change(source, &recommendation)
                .is_err(),
            "phase {phase}"
        );
        assert_eq!(state.status(), unchanged);
        let report = change_configuration_message(&recommendation, Owner::Fm).unwrap();
        assert!(state.observe(source, &report).is_err(), "phase {phase}");
        assert_eq!(state.phase(), Phase::ControlUnknown);
        assert!(state.status().service_endpoint.is_none());
    }
}

#[test]
fn planned_switchover_retries_old_primary_and_only_accepts_final_candidate_completion() {
    for candidate in [0, 2] {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let original = serving(&mut state);
        let committed = decode_do_reconfiguration_reply(&original[3].1).unwrap().0;
        let epoch = committed.unit.current.configuration;
        let target = &config.nodes[candidate].identity.id;
        let unchanged = state.status();
        let proposal = state.propose_switchover(target, epoch).unwrap().unwrap();
        assert_eq!(
            state.propose_switchover(target, epoch).unwrap(),
            Some(proposal.clone())
        );
        assert_eq!(state.status(), unchanged);
        assert!(state.reconcile(Duration::ZERO).unwrap().is_empty());
        let competing_target = &config.nodes[if candidate == 0 { 2 } else { 0 }].identity.id;
        let competing = state
            .propose_switchover(competing_target, epoch)
            .unwrap()
            .unwrap();
        state
            .accept_switchover(proposal.clone(), Duration::ZERO)
            .unwrap();
        let accepted = state.status();
        assert!(state.accept_switchover(competing, Duration::ZERO).is_err());
        assert_eq!(state.status(), accepted);
        assert_eq!(state.phase(), Phase::Switching);
        assert!(state.status().service_endpoint.is_none());
        assert_eq!(state.status().primary_node_id, config.primary_node_id);
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        assert_eq!(command.node, 1);
        let request = decode_do_reconfiguration(&command.message).unwrap().0;
        assert_eq!(request.configuration.unit.previous, committed.unit.current);
        assert_eq!(
            request.configuration.unit.current.data_loss,
            committed.unit.current.data_loss
        );
        assert_eq!(
            request.configuration.unit.current.configuration,
            committed.unit.current.configuration + 0x1_0000_0001
        );
        assert_eq!(request.configuration.replicas.0.len(), 3);
        let candidate_node = config.nodes[candidate].identity.native().unwrap();
        assert!(request.configuration.replicas.0.iter().all(|replica| {
            replica.current_role
                == if replica.node == candidate_node {
                    NativeReplicaRole::Primary
                } else {
                    NativeReplicaRole::Secondary
                }
                && replica.up
                && replica.state == NativeReplicaState::Ready
        }));
        state
            .request_switchover(target, epoch, Duration::ZERO)
            .unwrap();
        assert!(state.propose_switchover(target, epoch).unwrap().is_none());
        state
            .accept_switchover(
                proposal.clone(),
                Duration::from_millis(config.operation_timeout_ms - 1),
            )
            .unwrap();
        assert_eq!(
            state.reconcile(Duration::from_millis(100)).unwrap(),
            vec![command.clone()]
        );
        let final_reply = completed_configuration(&request);
        let endpoint = AddInstance {
            unit: request.configuration.unit.clone(),
            service: request.configuration.service.clone(),
            replica: final_reply
                .replicas
                .0
                .iter()
                .find(|r| r.node == candidate_node)
                .unwrap()
                .clone(),
        };
        assert!(state
            .observe(
                candidate,
                &replica_endpoint_updated_message(&endpoint, Owner::Fm).unwrap()
            )
            .unwrap()
            .is_some());
        assert_eq!(state.phase(), Phase::Switching);
        assert!(state.status().service_endpoint.is_none());
        state.observe(1, &original[3].1).unwrap();
        let reply = do_reconfiguration_reply_message(&final_reply, Owner::Fm).unwrap();
        let switching = state.status();
        let completion_proposal = state
            .propose_switchover_completion(candidate, &reply)
            .unwrap()
            .unwrap();
        assert_eq!(
            state
                .propose_switchover_completion(candidate, &reply)
                .unwrap(),
            Some(completion_proposal.clone())
        );
        assert_eq!(state.status(), switching);
        assert_eq!(
            state.reconcile(Duration::from_millis(200)).unwrap(),
            vec![command.clone()]
        );
        state
            .accept_switchover_completion(completion_proposal.clone())
            .unwrap();
        let completed = state.status();
        state
            .accept_switchover_completion(completion_proposal)
            .unwrap();
        assert!(state
            .propose_switchover_completion(candidate, &reply)
            .unwrap()
            .is_none());
        state.observe(candidate, &reply).unwrap();
        assert_eq!(state.status(), completed);
        assert_eq!(state.phase(), Phase::Serving);
        assert_eq!(&state.status().primary_node_id, target);
        assert!(state.status().switchover.unwrap().completed);
        state
            .accept_switchover(proposal, Duration::from_millis(200))
            .unwrap();
        state
            .request_switchover(target, epoch, Duration::from_millis(200))
            .unwrap();
        assert!(state
            .reconcile(Duration::from_millis(200))
            .unwrap()
            .is_empty());
        assert!(state
            .request_switchover(&config.primary_node_id, epoch, Duration::from_millis(200))
            .is_err());
        state.request_shutdown(Duration::from_millis(200)).unwrap();
        let mut deleted = Vec::new();
        for _ in 0..3 {
            let deletion = state
                .reconcile(Duration::from_millis(200))
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(
                decode_delete_replica(&deletion.message)
                    .unwrap()
                    .0
                    .replica
                    .0
                    .unit,
                final_reply.unit
            );
            deleted.push(deletion.node);
            state
                .observe(deletion.node, &completion(&deletion.message))
                .unwrap();
        }
        assert_eq!(deleted.last(), Some(&candidate));
    }
}

#[test]
fn switchover_completion_acceptance_revalidates_authority_and_completed_baseline() {
    for changed in [
        "deployment",
        "fm_instance",
        "fm_generation",
        "replica_instance",
        "completed_endpoint",
    ] {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        serving(&mut state);
        let epoch = state.status().configuration_epoch.unwrap();

        let mut foreign = config.clone();
        match changed {
            "deployment" => foreign.deployment = "33333333-3333-4333-8333-333333333333".into(),
            "fm_instance" => foreign.fm.identity.instance += 1,
            "fm_generation" => foreign.fm.generation += 1,
            "replica_instance" => foreign.nodes[0].replica_instance += 1,
            "completed_endpoint" => {}
            _ => unreachable!(),
        }
        let mut other = State::new(foreign.clone()).unwrap();
        bootstrap(&mut other, &foreign);
        for step in 0..4 {
            let command = other.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            let mut reply = completion(&command.message);
            if changed == "completed_endpoint" && step == 0 {
                let mut body = decode_add_primary_reply(&reply).unwrap().0;
                body.replica.service_endpoint.push_str("/changed");
                reply = add_primary_reply_message(&body, Owner::Fm).unwrap();
            }
            other.observe(command.node, &reply).unwrap();
        }
        other
            .request_switchover("1", epoch, Duration::ZERO)
            .unwrap();
        let command = other.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let proposal = other
            .propose_switchover_completion(0, &completion(&command.message))
            .unwrap()
            .unwrap();

        let unchanged = state.status();
        assert!(
            state
                .accept_switchover_completion(proposal.clone())
                .is_err(),
            "{changed}"
        );
        assert_eq!(state.status(), unchanged);
        assert!(state.reconcile(Duration::ZERO).unwrap().is_empty());

        state
            .request_switchover("1", epoch, Duration::ZERO)
            .unwrap();
        let pending = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let switching = state.status();
        assert!(
            state.accept_switchover_completion(proposal).is_err(),
            "{changed}"
        );
        assert_eq!(state.status(), switching);
        assert_eq!(
            state.reconcile(Duration::from_millis(100)).unwrap(),
            vec![pending]
        );
    }
}

#[test]
fn switchover_completion_replay_cannot_replace_evidence_or_clear_a_later_handoff() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    serving(&mut state);
    let epoch = state.status().configuration_epoch.unwrap();
    state
        .request_switchover("1", epoch, Duration::ZERO)
        .unwrap();
    let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    let reply = completion(&command.message);
    let stale = state
        .propose_switchover_completion(0, &reply)
        .unwrap()
        .unwrap();
    let mut actual = decode_do_reconfiguration_reply(&reply).unwrap().0;
    let primary = actual
        .replicas
        .0
        .iter_mut()
        .find(|replica| replica.current_role == NativeReplicaRole::Primary)
        .unwrap();
    primary.service_endpoint.push_str("/native-final");
    primary.first_lsn = 3;
    primary.last_lsn = 9;
    let actual = do_reconfiguration_reply_message(&actual, Owner::Fm).unwrap();
    let accepted = state
        .propose_switchover_completion(0, &actual)
        .unwrap()
        .unwrap();
    state.observe(0, &actual).unwrap();
    let completed = state.status();
    assert!(state.accept_switchover_completion(stale.clone()).is_err());
    assert_eq!(state.status(), completed);

    state
        .request_switchover(
            &config.primary_node_id,
            completed.configuration_epoch.unwrap(),
            Duration::from_millis(100),
        )
        .unwrap();
    let next = state
        .reconcile(Duration::from_millis(100))
        .unwrap()
        .pop()
        .unwrap();
    let switching = state.status();
    state.accept_switchover_completion(accepted).unwrap();
    state.observe(0, &actual).unwrap();
    assert!(state
        .propose_switchover_completion(0, &actual)
        .unwrap()
        .is_none());
    assert!(state.accept_switchover_completion(stale).is_err());
    assert_eq!(state.status(), switching);
    assert_eq!(
        state.reconcile(Duration::from_millis(200)).unwrap(),
        vec![next]
    );
    assert!(state
        .reconcile(Duration::from_millis(100 + config.operation_timeout_ms))
        .is_err());
    assert_eq!(state.phase(), Phase::ControlUnknown);
}

#[test]
fn switchover_proposals_reject_foreign_authority_and_changed_native_membership() {
    for changed in [
        "deployment",
        "fm_instance",
        "fm_generation",
        "replica_instance",
    ] {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        serving(&mut state);
        let epoch = state.status().configuration_epoch.unwrap();

        let mut foreign = config.clone();
        match changed {
            "deployment" => foreign.deployment = "33333333-3333-4333-8333-333333333333".into(),
            "fm_instance" => foreign.fm.identity.instance += 1,
            "fm_generation" => foreign.fm.generation += 1,
            "replica_instance" => foreign.nodes[0].replica_instance += 1,
            _ => unreachable!(),
        }
        let mut other = State::new(foreign.clone()).unwrap();
        bootstrap(&mut other, &foreign);
        serving(&mut other);
        let proposal = other.propose_switchover("1", epoch).unwrap().unwrap();

        let unchanged = state.status();
        assert!(
            state
                .accept_switchover(proposal.clone(), Duration::ZERO)
                .is_err(),
            "{changed}"
        );
        assert_eq!(state.status(), unchanged);
        assert!(state.reconcile(Duration::ZERO).unwrap().is_empty());

        let local = state.propose_switchover("1", epoch).unwrap().unwrap();
        state.accept_switchover(local, Duration::ZERO).unwrap();
        let accepted = state.status();
        assert!(
            state
                .accept_switchover(proposal.clone(), Duration::ZERO)
                .is_err(),
            "{changed}"
        );
        assert_eq!(state.status(), accepted);

        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        state.observe(0, &completion(&command.message)).unwrap();
        let completed = state.status();
        assert!(
            state.accept_switchover(proposal, Duration::ZERO).is_err(),
            "{changed}"
        );
        assert_eq!(state.status(), completed);
    }
}

#[test]
fn switchover_rejects_unqualified_starts_and_invalid_or_missing_native_completion() {
    let config = config();
    let mut fresh = State::new(config.clone()).unwrap();
    assert!(fresh.request_switchover("1", 0, Duration::ZERO).is_err());
    bootstrap(&mut fresh, &config);
    let replies = serving(&mut fresh);
    let epoch = fresh.status().configuration_epoch.unwrap();
    for target in ["2", "foreign"] {
        assert!(fresh
            .request_switchover(target, epoch, Duration::ZERO)
            .is_err());
        assert_eq!(fresh.phase(), Phase::Serving);
    }
    let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    let before_repair = fresh.propose_switchover("3", epoch).unwrap().unwrap();
    fresh
        .observe(
            0,
            &replica_up_message(&app_host_loss(&config, &committed.unit, 0), Owner::Fm).unwrap(),
        )
        .unwrap();
    assert!(fresh
        .request_switchover("3", epoch, Duration::ZERO)
        .is_err());
    let removal = fresh.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    fresh
        .observe(removal.node, &completion(&removal.message))
        .unwrap();
    restore(&mut fresh, Duration::ZERO);
    let repaired = fresh.status();
    assert!(fresh
        .accept_switchover(before_repair, Duration::ZERO)
        .is_err());
    assert_eq!(fresh.status(), repaired);
    assert!(fresh
        .request_switchover("3", epoch, Duration::ZERO)
        .is_err());
    let repaired_epoch = fresh.status().configuration_epoch.unwrap();
    fresh
        .request_switchover("3", repaired_epoch, Duration::ZERO)
        .unwrap();

    for fault in 0..11 {
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        serving(&mut state);
        let proposal = state.propose_switchover("1", epoch).unwrap().unwrap();
        state
            .accept_switchover(proposal.clone(), Duration::ZERO)
            .unwrap();
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let request = decode_do_reconfiguration(&command.message).unwrap().0;
        let mut reply = completed_configuration(&request);
        let mut source = 0;
        match fault {
            0 => source = 1,
            1 => reply.error = -1,
            2 => reply.unit.current.configuration += 1,
            3 => reply.replicas.0[0].instance += 1,
            4 => reply.replicas.0[0] = reply.replicas.0[1].clone(),
            5 => reply.replicas.0[0]
                .replication_endpoint
                .push_str("/changed"),
            6 => reply
                .replicas
                .0
                .iter_mut()
                .find(|r| r.current_role == NativeReplicaRole::Primary)
                .unwrap()
                .service_endpoint
                .clear(),
            7 => {
                reply
                    .replicas
                    .0
                    .iter_mut()
                    .find(|r| r.current_role == NativeReplicaRole::Secondary)
                    .unwrap()
                    .service_endpoint = "stale-writer".into()
            }
            8 => {
                state
                    .accept_switchover(
                        proposal,
                        Duration::from_millis(config.operation_timeout_ms - 1),
                    )
                    .unwrap();
                assert!(state
                    .reconcile(Duration::from_millis(config.operation_timeout_ms))
                    .is_err());
                assert_eq!(state.phase(), Phase::ControlUnknown);
                continue;
            }
            _ => {
                if fault == 10 {
                    state
                        .observe(
                            0,
                            &do_reconfiguration_reply_message(&reply, Owner::Fm).unwrap(),
                        )
                        .unwrap();
                }
                assert!(state
                    .observe(
                        2,
                        &replica_up_message(&app_host_loss(&config, &committed.unit, 2), Owner::Fm)
                            .unwrap()
                    )
                    .is_err());
                assert_eq!(state.phase(), Phase::ControlUnknown);
                continue;
            }
        }
        let message = do_reconfiguration_reply_message(&reply, Owner::Fm).unwrap();
        let unchanged = state.status();
        assert!(
            state
                .propose_switchover_completion(source, &message)
                .is_err(),
            "fault {fault}"
        );
        assert_eq!(state.status(), unchanged);
        assert!(state.observe(source, &message).is_err(), "fault {fault}");
        assert_eq!(state.phase(), Phase::ControlUnknown);
        assert!(state.status().service_endpoint.is_none());
    }
}

#[test]
fn completed_handoff_recovers_each_lost_role_then_transfers_to_the_fresh_replica() {
    for candidate in [0, 2] {
        for victim in 0..3 {
            let config = config();
            let mut state = State::new(config.clone()).unwrap();
            bootstrap(&mut state, &config);
            serving(&mut state);
            let first_epoch = state.status().configuration_epoch.unwrap();
            state
                .request_switchover(
                    &config.nodes[candidate].identity.id,
                    first_epoch,
                    Duration::ZERO,
                )
                .unwrap();
            let handoff = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            let reply = completion(&handoff.message);
            state.observe(candidate, &reply).unwrap();
            let membership = decode_do_reconfiguration_reply(&reply).unwrap().0;
            let predecessor = membership
                .replicas
                .0
                .iter()
                .find(|replica| replica.node == config.nodes[victim].identity.native().unwrap())
                .unwrap();
            state
                .observe(
                    victim,
                    &replica_up_message(
                        &current_app_host_loss(&config, &membership, victim),
                        Owner::Fm,
                    )
                    .unwrap(),
                )
                .unwrap();
            assert_eq!(
                state.phase(),
                if victim == candidate {
                    Phase::Reconfiguring
                } else {
                    Phase::Restoring
                }
            );
            let removal = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            state.observe(candidate, &reply).unwrap();
            let removed = completion(&removal.message);
            state.observe(removal.node, &removed).unwrap();
            let restored = restore(&mut state, Duration::ZERO);
            let repaired = decode_do_reconfiguration_reply(&restored[2].1).unwrap().0;
            let fresh = repaired
                .replicas
                .0
                .iter()
                .find(|replica| replica.node == predecessor.node)
                .unwrap();
            assert!(fresh.id > predecessor.id && fresh.instance > predecessor.instance);
            let epoch = repaired.unit.current.configuration;
            state
                .request_switchover(&config.nodes[victim].identity.id, epoch, Duration::ZERO)
                .unwrap();
            let next = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            let intent = decode_do_reconfiguration(&next.message).unwrap().0;
            assert!(intent.configuration.replicas.0.iter().any(|replica| {
                replica.node == fresh.node
                    && replica.id == fresh.id
                    && replica.instance == fresh.instance
                    && replica.current_role == NativeReplicaRole::Primary
            }));
            for (source, old) in [
                (candidate, &reply),
                (removal.node, &removed),
                (restored[2].0, &restored[2].1),
            ] {
                state.observe(source, old).unwrap();
                assert_eq!(state.phase(), Phase::Switching);
                assert!(state.status().service_endpoint.is_none());
            }
            assert!(state
                .request_switchover(
                    &config.nodes[candidate].identity.id,
                    first_epoch,
                    Duration::ZERO
                )
                .is_err());
            state.observe(victim, &completion(&next.message)).unwrap();
            assert_eq!(state.phase(), Phase::Serving);
            assert_eq!(
                state.status().primary_node_id,
                config.nodes[victim].identity.id
            );
            assert_eq!(
                state
                    .status()
                    .switchover
                    .unwrap()
                    .previous_configuration_epoch,
                epoch
            );
        }
    }
}

#[test]
fn repeated_reverse_handoffs_use_current_epochs_without_a_replay_history_lifetime_limit() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    serving(&mut state);
    let mut primary = 1;
    for candidate in [0, 1, 2, 0].into_iter().cycle().take(40) {
        if candidate == primary {
            continue;
        }
        let epoch = state.status().configuration_epoch.unwrap();
        state
            .request_switchover(&config.nodes[candidate].identity.id, epoch, Duration::ZERO)
            .unwrap();
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        assert_eq!(command.node, primary);
        let intent = decode_do_reconfiguration(&command.message).unwrap().0;
        assert_eq!(intent.configuration.unit.previous.configuration, epoch);
        assert!(state
            .request_switchover(&config.nodes[primary].identity.id, epoch, Duration::ZERO)
            .is_err());
        let reply = completion(&command.message);
        state.observe(candidate, &reply).unwrap();
        state.observe(candidate, &reply).unwrap();
        state
            .request_switchover(&config.nodes[candidate].identity.id, epoch, Duration::ZERO)
            .unwrap();
        assert!(state.reconcile(Duration::ZERO).unwrap().is_empty());
        assert_eq!(
            state.status().configuration_epoch,
            Some(epoch + 0x1_0000_0001)
        );
        primary = candidate;
    }
}

#[test]
fn create_waits_for_semantic_replies_and_publishes_only_final_native_configuration() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    assert!(state.reconcile(Duration::ZERO).unwrap().is_empty());
    bootstrap(&mut state, &config);

    let mut actions = Vec::new();
    for step in 0..4 {
        let now = Duration::from_millis(step * 2);
        if step == 3 {
            let unchanged = state.status();
            let proposal = state.propose_admission().unwrap().unwrap();
            assert_eq!(state.propose_admission().unwrap(), Some(proposal.clone()));
            assert_eq!(state.status(), unchanged);
            state.accept_admission(proposal.clone()).unwrap();
            state.accept_admission(proposal).unwrap();
            assert_eq!(state.status(), unchanged);
        } else {
            assert!(state.propose_admission().unwrap().is_none());
        }
        let outgoing = state.reconcile(now).unwrap().pop().unwrap();
        actions.push(wire::action(&outgoing.message).unwrap());
        assert_eq!(
            outgoing.node, 1,
            "all create/build/configuration work targets the selected primary"
        );
        assert!(state.status().service_endpoint.is_none());
        assert!(state.propose_admission().unwrap().is_none());
        assert!(state
            .reconcile(now + Duration::from_millis(1))
            .unwrap()
            .is_empty());
        let reply = completion(&outgoing.message);
        let unchanged = state.status();
        if step == 3 {
            let proposal = state
                .propose_admission_completion(outgoing.node, &reply)
                .unwrap()
                .unwrap();
            assert_eq!(
                state
                    .propose_admission_completion(outgoing.node, &reply)
                    .unwrap(),
                Some(proposal.clone())
            );
            assert_eq!(state.status(), unchanged);
            assert_eq!(
                state.reconcile(now + Duration::from_millis(100)).unwrap(),
                vec![outgoing.clone()]
            );
            state.accept_admission_completion(proposal.clone()).unwrap();
            state.accept_admission_completion(proposal).unwrap();
            assert!(state
                .propose_admission_completion(outgoing.node, &reply)
                .unwrap()
                .is_none());
        } else {
            assert!(state
                .propose_admission_completion(outgoing.node, &reply)
                .is_err());
            assert_eq!(state.status(), unchanged);
        }
        state.observe(outgoing.node, &reply).unwrap();
    }
    assert_eq!(
        actions,
        [
            "AddPrimary",
            "AddReplica",
            "AddReplica",
            "DoReconfiguration"
        ]
    );
    assert_eq!(state.phase(), Phase::Serving);
    assert_eq!(
        state.status().service_endpoint.as_deref(),
        Some("client://node-20/opaque")
    );
    assert_eq!(
        state.status().replication_endpoint.as_deref(),
        Some("opaque/replica=20/incarnation=original")
    );
}

#[test]
fn admission_requires_own_native_creation_and_build_evidence() {
    let config = config();
    let mut ready = State::new(config.clone()).unwrap();
    bootstrap(&mut ready, &config);
    for _ in 0..3 {
        let command = ready.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        ready
            .observe(command.node, &completion(&command.message))
            .unwrap();
    }
    let proposal = ready.propose_admission().unwrap().unwrap();
    let final_command = ready.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    let completion_proposal = ready
        .propose_admission_completion(final_command.node, &completion(&final_command.message))
        .unwrap()
        .unwrap();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    for _ in 0..3 {
        let unchanged = state.status();
        assert!(state.propose_admission().unwrap().is_none());
        assert!(state.accept_admission(proposal.clone()).is_err());
        assert!(state
            .accept_admission_completion(completion_proposal.clone())
            .is_err());
        assert_eq!(state.status(), unchanged);
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        state
            .observe(command.node, &completion(&command.message))
            .unwrap();
    }
    assert_eq!(state.propose_admission().unwrap(), Some(proposal.clone()));
    state.accept_admission(proposal).unwrap();
    assert!(state.status().configuration_epoch.is_none());
    assert!(state.status().service_endpoint.is_none());
    let unchanged = state.status();
    assert!(state
        .accept_admission_completion(completion_proposal.clone())
        .is_err());
    assert_eq!(state.status(), unchanged);
    state.reconcile(Duration::ZERO).unwrap();
    state
        .accept_admission_completion(completion_proposal)
        .unwrap();
    assert_eq!(state.phase(), Phase::Serving);
}

#[test]
fn admission_completion_revalidates_authority_membership_and_predecessor_receipts() {
    for repair in [false, true] {
        for changed in [
            "deployment",
            "fm_instance",
            "fm_generation",
            "replica_instance",
        ] {
            let config = config();
            let mut foreign = config.clone();
            match changed {
                "deployment" => foreign.deployment = "33333333-3333-4333-8333-333333333333".into(),
                "fm_instance" => foreign.fm.identity.instance += 1,
                "fm_generation" => foreign.fm.generation += 1,
                "replica_instance" => foreign.nodes[0].replica_instance += 1,
                _ => unreachable!(),
            }
            let mut state = State::new(config.clone()).unwrap();
            let pending = pending_admission(&mut state, &config, repair);
            let mut other = State::new(foreign.clone()).unwrap();
            let command = pending_admission(&mut other, &foreign, repair);
            let reply = completion(&command.message);
            if repair && changed == "replica_instance" {
                assert_message_eq(&pending.message, &command.message);
            }
            let proposal = other
                .propose_admission_completion(command.node, &reply)
                .unwrap()
                .unwrap();
            let unchanged = state.status();
            assert!(
                state.accept_admission_completion(proposal).is_err(),
                "{repair}/{changed}"
            );
            assert_eq!(state.status(), unchanged);
            assert_eq!(
                state.reconcile(Duration::from_millis(100)).unwrap(),
                vec![pending]
            );
        }
    }
}

#[test]
fn admission_completion_replay_preserves_later_work_and_requires_retained_exact_evidence() {
    for repair in [false, true] {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        let command = pending_admission(&mut state, &config, repair);
        let reply = completion(&command.message);
        let stale = state
            .propose_admission_completion(command.node, &reply)
            .unwrap()
            .unwrap();
        let mut reordered = decode_do_reconfiguration_reply(&reply).unwrap().0;
        reordered.replicas.0.reverse();
        let actual = do_reconfiguration_reply_message(&reordered, Owner::Fm).unwrap();
        let accepted = state
            .propose_admission_completion(command.node, &actual)
            .unwrap()
            .unwrap();
        state.observe(command.node, &actual).unwrap();
        let completed = state.status();
        assert!(state.accept_admission_completion(stale.clone()).is_err());
        assert_eq!(state.status(), completed);
        state.request_shutdown(Duration::from_millis(100)).unwrap();
        let deletion = state
            .reconcile(Duration::from_millis(100))
            .unwrap()
            .pop()
            .unwrap();
        let deleting = state.status();
        state.accept_admission_completion(accepted).unwrap();
        state.observe(command.node, &actual).unwrap();
        assert!(state
            .propose_admission_completion(command.node, &actual)
            .unwrap()
            .is_none());
        assert!(state.accept_admission_completion(stale).is_err());
        assert_eq!(state.status(), deleting);
        assert_eq!(
            state.reconcile(Duration::from_millis(200)).unwrap(),
            vec![deletion]
        );
        assert!(state
            .reconcile(Duration::from_millis(100 + config.operation_timeout_ms))
            .is_err());
        assert_eq!(state.phase(), Phase::ControlUnknown);
    }
}

#[test]
fn admission_rejects_foreign_authority_and_changed_ready_membership() {
    for changed in [
        "deployment",
        "fm_instance",
        "fm_generation",
        "replica_instance",
    ] {
        let config = config();
        let mut foreign = config.clone();
        match changed {
            "deployment" => foreign.deployment = "33333333-3333-4333-8333-333333333333".into(),
            "fm_instance" => foreign.fm.identity.instance += 1,
            "fm_generation" => foreign.fm.generation += 1,
            "replica_instance" => foreign.nodes[0].replica_instance += 1,
            _ => unreachable!(),
        }
        let mut state = State::new(config.clone()).unwrap();
        let mut other = State::new(foreign.clone()).unwrap();
        for (state, config) in [(&mut state, &config), (&mut other, &foreign)] {
            bootstrap(state, config);
            for _ in 0..3 {
                let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
                state
                    .observe(command.node, &completion(&command.message))
                    .unwrap();
            }
        }
        let proposal = other.propose_admission().unwrap().unwrap();
        let unchanged = state.status();
        assert!(
            state.accept_admission(proposal.clone()).is_err(),
            "{changed}"
        );
        assert_eq!(state.status(), unchanged);
        let local = state.propose_admission().unwrap().unwrap();
        state.accept_admission(local).unwrap();
        assert!(state.accept_admission(proposal).is_err(), "{changed}");
        assert_eq!(state.status(), unchanged);
    }
}

#[test]
fn retry_is_exact_and_completed_duplicates_do_not_advance_the_next_operation() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let original = state.reconcile(Duration::ZERO).unwrap();
    assert!(state
        .reconcile(Duration::from_millis(99))
        .unwrap()
        .is_empty());
    assert_eq!(
        state.reconcile(Duration::from_millis(100)).unwrap(),
        original
    );
    let reply = completion(&original[0].message);
    state.observe(original[0].node, &reply).unwrap();
    let build = state.reconcile(Duration::from_millis(100)).unwrap();
    let split = reply.body().len() / 2;
    let body = furpc::Body::from_segments(vec![
        reply.body().slice(0..split).unwrap(),
        reply.body().slice(split..reply.body().len()).unwrap(),
    ])
    .unwrap();
    let mut duplicate = furpc::Message::builder().body(body);
    for header in reply.headers().records() {
        duplicate = duplicate.append_header(header.to_owned());
    }
    state
        .observe(original[0].node, &duplicate.build().unwrap())
        .unwrap();
    assert_eq!(state.phase(), Phase::Building);
    assert_eq!(state.reconcile(Duration::from_millis(200)).unwrap(), build);
    let (body, _) = decode_add_primary_reply(&reply).unwrap();
    assert!(state
        .observe(
            original[0].node,
            &add_primary_reply_message(&body, Owner::Fmm).unwrap()
        )
        .is_err());
    assert_eq!(state.phase(), Phase::ControlUnknown);
}

#[test]
fn invalid_or_failed_completion_is_sticky_and_never_grants_serving() {
    for invalid in 0..5 {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let outgoing = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let request = decode_add_primary(&outgoing.message).unwrap().0;
        let mut reply = ready_reply(&request);
        let mut source = outgoing.node;
        match invalid {
            0 => source = 0,
            1 => reply.replica.instance += 1,
            2 => reply.unit.current.configuration += 1,
            3 => reply.error = -1,
            4 => reply.replica.state = NativeReplicaState::InBuild,
            _ => unreachable!(),
        }
        assert!(state
            .observe(
                source,
                &add_primary_reply_message(&reply, Owner::Fm).unwrap()
            )
            .is_err());
        assert_eq!(state.phase(), Phase::ControlUnknown);
        assert!(state.reconcile(Duration::from_millis(100)).is_err());
        assert!(state.status().service_endpoint.is_none());
        assert!(state
            .observe(outgoing.node, &completion(&outgoing.message))
            .is_err());
    }
}

#[test]
fn changed_generation_and_nonempty_bootstrap_inventory_are_not_recovery() {
    let config = config();
    for generation_change in [false, true] {
        let mut state = State::new(config.clone()).unwrap();
        let mut message = node_up(&config, 0);
        if generation_change {
            let mut generation = config.generation().unwrap();
            generation.number.generation += 1;
            let mut builder = furpc::Message::builder().body(message.body().clone());
            for header in message.headers().records() {
                builder = builder.append_header(header.to_owned());
            }
            message = builder
                .append_header(generation.header().unwrap())
                .build()
                .unwrap();
        } else {
            state.observe(0, &message).unwrap();
            let report = ReplicaUp {
                replicas: ObjectArray(vec![FailoverUnitInfo::default()]),
                last: true,
                ..ReplicaUp::default()
            };
            message = replica_up_message(&report, Owner::Fm).unwrap();
        }
        assert!(state.observe(0, &message).is_err());
        assert_eq!(state.phase(), Phase::ControlUnknown);
    }
}

#[test]
fn final_completion_must_preserve_exact_membership_and_endpoints() {
    for changed_member in [false, true] {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        for _ in 0..3 {
            let outgoing = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            state
                .observe(outgoing.node, &completion(&outgoing.message))
                .unwrap();
        }
        let outgoing = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let mut reply =
            completed_configuration(&decode_do_reconfiguration(&outgoing.message).unwrap().0);
        if changed_member {
            reply.replicas.0[1] = reply.replicas.0[0].clone();
        } else {
            reply.replicas.0[0].service_endpoint.push_str("/changed");
        }
        let message = do_reconfiguration_reply_message(&reply, Owner::Fm).unwrap();
        let unchanged = state.status();
        assert!(state
            .propose_admission_completion(outgoing.node, &message)
            .is_err());
        assert_eq!(state.status(), unchanged);
        assert!(state.observe(outgoing.node, &message).is_err());
        assert!(state.status().service_endpoint.is_none());
    }
}

#[test]
fn type_notifications_are_acknowledged_but_are_not_a_placement_prerequisite() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let request = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    assert_eq!(wire::action(&request.message).unwrap(), "AddPrimary");
    let service = config.service.native();
    let body = ServiceTypeNotification {
        infos: ObjectArray(vec![ServiceTypeInfo {
            versioned: VersionedServiceType {
                id: service.service_type,
                version: service.version,
            },
            code_package: "Code".into(),
        }]),
    };
    let response = state
        .observe(1, &service_type_notification_message(&body).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(
        decode_service_type_notification_reply(&response).unwrap().0,
        body
    );
    assert_eq!(state.phase(), Phase::Creating);
    assert!(state.status().service_endpoint.is_none());
}

#[test]
fn shutdown_requires_delete_replies_then_original_channel_disconnects() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    serving(&mut state);
    state.request_shutdown(Duration::ZERO).unwrap();
    assert!(state.status().service_endpoint.is_none());
    let mut targets = Vec::new();
    for _ in 0..3 {
        let outgoing = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let request = decode_delete_replica(&outgoing.message).unwrap().0;
        assert!(!request.deletion.0.force);
        targets.push(outgoing.node);
        state
            .observe(outgoing.node, &completion(&outgoing.message))
            .unwrap();
    }
    assert_eq!(targets, [0, 2, 1]);
    assert_eq!(state.phase(), Phase::AwaitingNodeShutdown);
    for node in targets {
        state.disconnected(node).unwrap();
    }
    assert_eq!(state.phase(), Phase::Stopped);
}

#[test]
fn lost_original_channel_withdraws_publication_without_promotion() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    serving(&mut state);
    assert!(state.disconnected(1).is_err());
    assert_eq!(state.phase(), Phase::ControlUnknown);
    assert!(state.status().service_endpoint.is_none());
    assert!(state.reconcile(Duration::from_millis(100)).is_err());
}

#[test]
fn verified_primary_loss_reconfigures_original_quorum_and_deletes_each_retained_epoch() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let replies = serving(&mut state);
    let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    let report = app_host_loss(&config, &committed.unit, 1);
    let loss = replica_up_message(&report, Owner::Fm).unwrap();
    assert!(state.observe(1, &loss).unwrap().is_some());
    assert_eq!(state.phase(), Phase::Reconfiguring);
    assert!(state.status().service_endpoint.is_none());
    let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    assert_eq!(command.node, 0);
    let request = decode_do_reconfiguration(&command.message).unwrap().0;
    assert_eq!(request.configuration.unit.previous, committed.unit.current);
    assert_eq!(
        request.configuration.unit.current.data_loss,
        committed.unit.current.data_loss
    );
    assert_eq!(
        request.configuration.unit.current.configuration,
        committed.unit.current.configuration + 0x1_0000_0001
    );
    assert!(request
        .configuration
        .replicas
        .0
        .iter()
        .all(|replica| replica.first_lsn == -1 && replica.last_lsn == -1));
    state.observe(1, &loss).unwrap();
    assert_eq!(
        state.reconcile(Duration::from_millis(100)).unwrap(),
        vec![command.clone()]
    );
    state.observe(0, &completion(&command.message)).unwrap();
    assert_eq!(state.phase(), Phase::Restoring);
    assert_eq!(state.status().primary_node_id, config.nodes[0].identity.id);
    assert_eq!(
        state.status().service_endpoint.as_deref(),
        Some("client://node-10/opaque")
    );
    state.observe(1, &loss).unwrap();
    let replies = restore(&mut state, Duration::from_millis(100));
    let retired = decode_delete_replica_reply(&replies[0].1).unwrap().0;
    assert_eq!(retired.unit, committed.unit);
    let fresh = decode_add_replica_reply(&replies[1].1).unwrap().0;
    assert!(
        fresh.replica.id
            > config
                .nodes
                .iter()
                .map(|node| node.replica_id)
                .max()
                .unwrap()
    );
    assert!(fresh.replica.instance > config.nodes[1].replica_instance);
    let restored = decode_do_reconfiguration_reply(&replies[2].1).unwrap().0;
    assert_eq!(restored.replicas.0.len(), config.nodes.len());
    assert_eq!(
        restored.unit.current.configuration,
        request.configuration.unit.current.configuration + 1
    );
    state.observe(1, &loss).unwrap();
    assert!(state
        .reconcile(Duration::from_millis(100))
        .unwrap()
        .is_empty());
    state.request_shutdown(Duration::from_millis(100)).unwrap();
    for target in [1, 2, 0] {
        let deletion = state
            .reconcile(Duration::from_millis(100))
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(deletion.node, target);
        let body = decode_delete_replica(&deletion.message).unwrap().0;
        assert!(!body.deletion.0.force);
        assert_eq!(body.replica.0.unit.current, restored.unit.current);
        state
            .observe(target, &completion(&deletion.message))
            .unwrap();
    }
    for node in 0..3 {
        state.disconnected(node).unwrap();
    }
    assert_eq!(state.phase(), Phase::Stopped);
}

#[test]
fn restored_original_node_can_fail_over_again_without_reusing_a_retired_replica() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let replies = serving(&mut state);
    let mut committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    for node in [1, 0, 1] {
        let mut report = app_host_loss(&config, &committed.unit, node);
        let replica = committed
            .replicas
            .0
            .iter()
            .find(|replica| replica.node == config.nodes[node].identity.native().unwrap())
            .unwrap()
            .clone();
        report.dropped.0[0].replicas.0[0].description.id = replica.id;
        report.dropped.0[0].replicas.0[0].description.instance = replica.instance;
        state
            .observe(node, &replica_up_message(&report, Owner::Fm).unwrap())
            .unwrap();
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        state
            .observe(command.node, &completion(&command.message))
            .unwrap();
        let replies = restore(&mut state, Duration::ZERO);
        committed = decode_do_reconfiguration_reply(&replies[2].1).unwrap().0;
        let fresh = committed
            .replicas
            .0
            .iter()
            .find(|replica| replica.node == config.nodes[node].identity.native().unwrap())
            .unwrap();
        assert!(fresh.id > replica.id && fresh.instance > replica.instance);
        assert_eq!(
            committed.unit.current.data_loss,
            report.dropped.0[0].unit.current.data_loss
        );
    }
}

#[test]
fn repair_requires_old_deletion_fresh_build_and_exact_final_configuration() {
    for (node, invalid) in (0..3).flat_map(|invalid| [0, 1].map(|node| (node, invalid))) {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let replies = serving(&mut state);
        let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
        state
            .observe(
                node,
                &replica_up_message(&app_host_loss(&config, &committed.unit, node), Owner::Fm)
                    .unwrap(),
            )
            .unwrap();
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        state
            .observe(command.node, &completion(&command.message))
            .unwrap();
        for stage in 0..=invalid {
            let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            let mut reply = completion(&command.message);
            if stage == invalid {
                reply = match stage {
                    0 => {
                        let mut body = decode_delete_replica_reply(&reply).unwrap().0;
                        body.error = -1;
                        delete_replica_reply_message(&body, Owner::Fm).unwrap()
                    }
                    1 => {
                        let mut body = decode_add_replica_reply(&reply).unwrap().0;
                        body.replica.id = config.nodes[node].replica_id;
                        add_replica_reply_message(&body, Owner::Fm).unwrap()
                    }
                    _ => {
                        let mut body = decode_do_reconfiguration_reply(&reply).unwrap().0;
                        body.unit.current.configuration += 1;
                        do_reconfiguration_reply_message(&body, Owner::Fm).unwrap()
                    }
                };
                assert!(state.observe(command.node, &reply).is_err());
            } else {
                state.observe(command.node, &reply).unwrap();
            }
        }
        assert_eq!(state.phase(), Phase::ControlUnknown);
        assert!(state.status().service_endpoint.is_none());
    }
}

#[test]
fn repair_admission_waits_for_ready_build_and_only_final_completion_updates_membership() {
    for victim in [0, 1] {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let replies = serving(&mut state);
        let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
        state
            .observe(
                victim,
                &replica_up_message(
                    &current_app_host_loss(&config, &committed, victim),
                    Owner::Fm,
                )
                .unwrap(),
            )
            .unwrap();
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        state
            .observe(command.node, &completion(&command.message))
            .unwrap();
        let mut built = None;
        for stage in 0..2 {
            assert!(state.propose_admission().unwrap().is_none());
            let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            assert!(state.propose_admission().unwrap().is_none());
            let reply = completion(&command.message);
            if stage == 1 {
                built = Some(decode_add_replica_reply(&reply).unwrap().0.replica);
            }
            state.observe(command.node, &reply).unwrap();
        }
        let unchanged = state.status();
        let proposal = state.propose_admission().unwrap().unwrap();
        assert_eq!(state.propose_admission().unwrap(), Some(proposal.clone()));
        assert_eq!(state.status(), unchanged);
        state.accept_admission(proposal.clone()).unwrap();
        assert_eq!(state.status(), unchanged);
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let request = decode_do_reconfiguration(&command.message).unwrap().0;
        let mut expected = built.unwrap();
        expected.previous_role = NativeReplicaRole::Idle;
        expected.current_role = NativeReplicaRole::Secondary;
        assert_eq!(request.configuration.replicas.0.last(), Some(&expected));
        state.accept_admission(proposal.clone()).unwrap();
        assert_eq!(
            state.reconcile(Duration::from_millis(100)).unwrap(),
            vec![command.clone()]
        );
        assert_eq!(state.status(), unchanged);
        let reply = completion(&command.message);
        let completion_proposal = state
            .propose_admission_completion(command.node, &reply)
            .unwrap()
            .unwrap();
        assert_eq!(
            state
                .propose_admission_completion(command.node, &reply)
                .unwrap(),
            Some(completion_proposal.clone())
        );
        assert_eq!(state.status(), unchanged);
        assert_eq!(
            state.reconcile(Duration::from_millis(200)).unwrap(),
            vec![command.clone()]
        );
        state
            .accept_admission_completion(completion_proposal.clone())
            .unwrap();
        let completed = state.status();
        assert_eq!(state.phase(), Phase::Serving);
        assert_eq!(
            completed.configuration_epoch,
            unchanged.configuration_epoch.map(|epoch| epoch + 1)
        );
        state
            .accept_admission_completion(completion_proposal)
            .unwrap();
        state.observe(command.node, &reply).unwrap();
        state.accept_admission(proposal).unwrap();
        assert_eq!(state.status(), completed);
        assert!(state
            .reconcile(Duration::from_millis(200))
            .unwrap()
            .is_empty());
    }
}

#[test]
fn invalid_loss_history_and_lost_survivor_never_grant_promotion() {
    for (node, invalid) in (1..6).flat_map(|invalid| [0, 1].map(|node| (node, invalid))) {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let replies = serving(&mut state);
        let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
        let mut report = app_host_loss(&config, &committed.unit, node);
        match invalid {
            1 => report.dropped.0[0].unit.current.configuration += 1,
            2 => report.dropped.0[0].replicas.0[0].description.instance += 1,
            3 => report.dropped.0[0].replicas.0[0].description.up = true,
            _ => {}
        }
        let result = state.observe(node, &replica_up_message(&report, Owner::Fm).unwrap());
        if invalid == 4 {
            result.unwrap();
            assert!(state.disconnected(2).is_err());
        } else if invalid == 5 {
            result.unwrap();
            let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            let reply = completion(&command.message);
            state.observe(command.node, &reply).unwrap();
            let committed = decode_do_reconfiguration_reply(&reply).unwrap().0;
            let report = app_host_loss(&config, &committed.unit, command.node);
            assert!(state
                .observe(
                    command.node,
                    &replica_up_message(&report, Owner::Fm).unwrap()
                )
                .is_err());
        } else {
            assert!(result.is_err());
        }
        assert_eq!(state.phase(), Phase::ControlUnknown);
        assert!(state.status().service_endpoint.is_none());
        assert!(state.reconcile(Duration::ZERO).is_err());
    }
}

#[test]
fn repeated_secondary_loss_reports_do_not_extend_any_repair_stage_deadline() {
    for stage in 0..4 {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let replies = serving(&mut state);
        let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
        let report =
            replica_up_message(&current_app_host_loss(&config, &committed, 0), Owner::Fm).unwrap();
        state.observe(0, &report).unwrap();
        for _ in 0..stage {
            let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
            state
                .observe(command.node, &completion(&command.message))
                .unwrap();
        }
        state.reconcile(Duration::ZERO).unwrap();
        state.observe(0, &report).unwrap();
        assert!(state
            .reconcile(Duration::from_millis(config.operation_timeout_ms))
            .is_err());
        assert_eq!(state.phase(), Phase::ControlUnknown);
        assert!(state.status().service_endpoint.is_none());
    }
}

#[test]
fn secondary_loss_removes_exact_predecessor_and_repairs_without_changing_primary() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let replies = serving(&mut state);
    let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    let endpoint = state.status().service_endpoint;
    let report = current_app_host_loss(&config, &committed, 0);
    let loss = replica_up_message(&report, Owner::Fm).unwrap();
    state.observe(0, &loss).unwrap();
    assert_eq!(state.phase(), Phase::Restoring);
    assert_eq!(state.status().restoring_node_id.as_deref(), Some("1"));
    assert_eq!(state.status().service_endpoint, endpoint);
    let removal = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    assert_eq!(removal.node, 1);
    let request = decode_do_reconfiguration(&removal.message).unwrap().0;
    assert_eq!(request.configuration.unit.previous, committed.unit.current);
    assert_eq!(
        request.configuration.unit.current.configuration,
        committed.unit.current.configuration + 1
    );
    assert_eq!(
        request.configuration.unit.current.data_loss,
        committed.unit.current.data_loss
    );
    for replica in &request.configuration.replicas.0 {
        let previous = committed
            .replicas
            .0
            .iter()
            .find(|old| old.node == replica.node)
            .unwrap();
        assert_eq!(replica.previous_role, previous.current_role);
        if replica.node == config.nodes[0].identity.native().unwrap() {
            assert_eq!(replica.current_role, NativeReplicaRole::None);
            assert!(!replica.up);
            assert_eq!(replica.state, NativeReplicaState::Dropped);
        } else {
            assert_eq!(replica.current_role, previous.current_role);
            assert_eq!(replica.service_endpoint, previous.service_endpoint);
        }
    }
    state.observe(0, &loss).unwrap();
    assert_eq!(
        state.reconcile(Duration::from_millis(100)).unwrap(),
        vec![removal.clone()]
    );
    let reduced = completion(&removal.message);
    state.observe(1, &reduced).unwrap();
    let deletion = state
        .reconcile(Duration::from_millis(100))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(deletion.node, 0);
    assert_eq!(
        decode_delete_replica(&deletion.message)
            .unwrap()
            .0
            .replica
            .0
            .unit,
        committed.unit
    );
    state.observe(1, &reduced).unwrap();
    state.observe(0, &loss).unwrap();
    assert_eq!(state.status().service_endpoint, endpoint);
    state.observe(0, &completion(&deletion.message)).unwrap();
    let build = state
        .reconcile(Duration::from_millis(100))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(build.node, 1);
    let fresh = decode_add_replica(&build.message).unwrap().0;
    assert!(
        fresh.replica.id
            > config
                .nodes
                .iter()
                .map(|node| node.replica_id)
                .max()
                .unwrap()
    );
    state.observe(1, &completion(&build.message)).unwrap();
    assert_eq!(state.phase(), Phase::Restoring);
    assert_eq!(state.status().service_endpoint, endpoint);
    let admission = state
        .reconcile(Duration::from_millis(100))
        .unwrap()
        .pop()
        .unwrap();
    let reply = completion(&admission.message);
    state.observe(1, &reply).unwrap();
    assert_eq!(state.phase(), Phase::Serving);
    assert_eq!(state.status().primary_node_id, "2");
    assert_eq!(state.status().service_endpoint, endpoint);
    let restored = decode_do_reconfiguration_reply(&reply).unwrap().0;
    assert_eq!(restored.replicas.0.len(), 3);
    assert_eq!(
        restored.unit.current.configuration,
        committed.unit.current.configuration + 2
    );
    state.observe(0, &loss).unwrap();
    assert!(state
        .reconcile(Duration::from_millis(100))
        .unwrap()
        .is_empty());
    state.request_shutdown(Duration::from_millis(100)).unwrap();
    let deletion = state
        .reconcile(Duration::from_millis(100))
        .unwrap()
        .pop()
        .unwrap();
    let target = decode_delete_replica(&deletion.message)
        .unwrap()
        .0
        .replica
        .0;
    assert_eq!(target.unit, restored.unit);
    assert_eq!(target.replica.id, fresh.replica.id);
    assert_eq!(target.replica.instance, fresh.replica.instance);
}

#[test]
fn secondary_removal_requires_exact_survivors_and_preserved_primary_endpoint() {
    for invalid in 0..4 {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let replies = serving(&mut state);
        let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
        state
            .observe(
                0,
                &replica_up_message(&current_app_host_loss(&config, &committed, 0), Owner::Fm)
                    .unwrap(),
            )
            .unwrap();
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let mut reply =
            completed_configuration(&decode_do_reconfiguration(&command.message).unwrap().0);
        match invalid {
            0 => reply.replicas.0[0].service_endpoint.push_str("/changed"),
            1 => reply.replicas.0[1] = reply.replicas.0[0].clone(),
            2 => reply.unit.current.configuration += 1,
            3 => reply.error = -1,
            _ => unreachable!(),
        }
        let message = do_reconfiguration_reply_message(&reply, Owner::Fm).unwrap();
        let unchanged = state.status();
        assert!(state
            .propose_app_host_loss_completion(command.node, &message)
            .is_err());
        assert_eq!(state.status(), unchanged);
        assert!(state.observe(command.node, &message).is_err());
        assert_eq!(state.phase(), Phase::ControlUnknown);
        assert!(state.status().service_endpoint.is_none());
    }
}

#[test]
fn another_application_loss_during_each_secondary_repair_stage_blocks() {
    for stage in 0..4 {
        for other in [1, 2] {
            let config = config();
            let mut state = State::new(config.clone()).unwrap();
            bootstrap(&mut state, &config);
            let replies = serving(&mut state);
            let mut committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
            state
                .observe(
                    0,
                    &replica_up_message(&current_app_host_loss(&config, &committed, 0), Owner::Fm)
                        .unwrap(),
                )
                .unwrap();
            for _ in 0..stage {
                let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
                let reply = completion(&command.message);
                if wire::action(&command.message).unwrap() == "DoReconfiguration" {
                    committed = decode_do_reconfiguration_reply(&reply).unwrap().0;
                }
                state.observe(command.node, &reply).unwrap();
            }
            assert!(state
                .observe(
                    other,
                    &replica_up_message(
                        &current_app_host_loss(&config, &committed, other),
                        Owner::Fm
                    )
                    .unwrap()
                )
                .is_err());
            assert_eq!(state.phase(), Phase::ControlUnknown);
            assert!(state.status().service_endpoint.is_none());
        }
    }
}

#[test]
fn secondary_repair_outlives_replay_history_and_can_be_followed_by_primary_failover() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let replies = serving(&mut state);
    let mut committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    let original = current_app_host_loss(&config, &committed, 0);
    for cycle in 0..35 {
        let node = if cycle == 34 { 1 } else { cycle % 2 * 2 };
        let report = current_app_host_loss(&config, &committed, node);
        let message = replica_up_message(&report, Owner::Fm).unwrap();
        state.observe(node, &message).unwrap();
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        state
            .observe(command.node, &completion(&command.message))
            .unwrap();
        let replies = restore(&mut state, Duration::ZERO);
        committed = decode_do_reconfiguration_reply(&replies[2].1).unwrap().0;
        let fresh = committed
            .replicas
            .0
            .iter()
            .find(|replica| replica.node == config.nodes[node].identity.native().unwrap())
            .unwrap();
        assert!(fresh.id > report.dropped.0[0].replicas.0[0].description.id);
        state.observe(node, &message).unwrap();
        assert!(state.reconcile(Duration::ZERO).unwrap().is_empty());
        assert_eq!(
            state.status().primary_node_id,
            if cycle == 34 { "1" } else { "2" }
        );
    }
    assert!(state
        .observe(0, &replica_up_message(&original, Owner::Fm).unwrap())
        .is_err());
    assert_eq!(state.phase(), Phase::ControlUnknown);
}

#[test]
fn repeated_loss_reports_do_not_extend_a_missing_failover_completion_deadline() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    let replies = serving(&mut state);
    let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
    let report =
        replica_up_message(&app_host_loss(&config, &committed.unit, 1), Owner::Fm).unwrap();
    state.observe(1, &report).unwrap();
    let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
    let reply = completion(&command.message);
    let proposal = state
        .propose_app_host_loss_completion(command.node, &reply)
        .unwrap()
        .unwrap();
    state.observe(1, &report).unwrap();
    assert_eq!(
        state
            .propose_app_host_loss_completion(command.node, &reply)
            .unwrap(),
        Some(proposal)
    );
    assert!(state
        .reconcile(Duration::from_millis(config.operation_timeout_ms))
        .is_err());
    assert_eq!(state.phase(), Phase::ControlUnknown);
    assert!(state.status().service_endpoint.is_none());
}

#[test]
fn failover_completion_requires_exact_epoch_membership_quorum_and_success() {
    for invalid in 0..5 {
        let config = config();
        let mut state = State::new(config.clone()).unwrap();
        bootstrap(&mut state, &config);
        let replies = serving(&mut state);
        let committed = decode_do_reconfiguration_reply(&replies[3].1).unwrap().0;
        state
            .observe(
                1,
                &replica_up_message(&app_host_loss(&config, &committed.unit, 1), Owner::Fm)
                    .unwrap(),
            )
            .unwrap();
        let command = state.reconcile(Duration::ZERO).unwrap().pop().unwrap();
        let mut reply =
            completed_configuration(&decode_do_reconfiguration(&command.message).unwrap().0);
        match invalid {
            0 => reply.unit.current.configuration += 1,
            1 => {
                reply.replicas.0.pop();
            }
            2 => reply.replicas.0[1] = reply.replicas.0[0].clone(),
            3 => reply.replicas.0[0].instance += 1,
            4 => reply.error = -1,
            _ => unreachable!(),
        }
        let message = do_reconfiguration_reply_message(&reply, Owner::Fm).unwrap();
        let unchanged = state.status();
        assert!(state
            .propose_app_host_loss_completion(command.node, &message)
            .is_err());
        assert_eq!(state.status(), unchanged);
        assert!(state.observe(command.node, &message).is_err());
        assert_eq!(state.phase(), Phase::ControlUnknown);
        assert!(state.status().service_endpoint.is_none());
    }
}

#[test]
fn missing_reply_and_early_shutdown_fail_explicitly() {
    let config = config();
    let mut state = State::new(config.clone()).unwrap();
    bootstrap(&mut state, &config);
    state.reconcile(Duration::ZERO).unwrap();
    assert!(state
        .reconcile(Duration::from_millis(config.operation_timeout_ms))
        .is_err());
    assert_eq!(state.phase(), Phase::ControlUnknown);

    let mut state = State::new(config).unwrap();
    assert!(state.request_shutdown(Duration::ZERO).is_err());
    assert_eq!(state.phase(), Phase::ControlUnknown);
}

#[test]
fn configuration_rejects_unsupported_or_ambiguous_control_topology() {
    let base = config();
    let mut cases = Vec::new();
    let mut invalid = base.clone();
    invalid.nodes[0].address.set_port(0);
    cases.push(invalid);
    let mut invalid = base.clone();
    invalid.nodes[0].address.set_ip(*base.nodes[1].address.ip());
    cases.push(invalid);
    let mut invalid = base.clone();
    invalid.nodes[0].identity.id = "f".into();
    cases.push(invalid);
    let mut invalid = base.clone();
    invalid.nodes[0].replica_id = base.nodes[1].replica_id;
    cases.push(invalid);
    let mut invalid = base.clone();
    invalid.nodes.pop();
    cases.push(invalid);
    let mut invalid = base;
    invalid.primary_node_id = "4".into();
    cases.push(invalid);
    for invalid in cases {
        assert!(State::new(invalid).is_err());
    }
}
