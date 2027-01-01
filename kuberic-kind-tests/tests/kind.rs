#![cfg(target_os = "linux")]

use kuberic_kind_tests::{host::Cluster, CatchupCut, ConfigurationCut, IdleCut, PeerCut, Scenario};

fn retry_idle(cut: IdleCut) {
    let cluster = Cluster::from_env().unwrap();
    for promoted in [false, true] {
        cluster
            .logical_scenario(Scenario::RetryIdle { cut, promoted })
            .unwrap();
    }
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn retry_failed_idle_during_copy() {
    retry_idle(IdleCut::Copy);
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn retry_failed_idle_with_queued_reply() {
    retry_idle(IdleCut::Queued);
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn retry_failed_idle_before_admission() {
    retry_idle(IdleCut::Ready);
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_promotion_resumes_from_the_original_election_reply() {
    Cluster::from_env()
        .unwrap()
        .logical_scenario(Scenario::PeerPromotionFmRestart(PeerCut::Election))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_promotion_resumes_from_the_original_deactivation_reply() {
    Cluster::from_env()
        .unwrap()
        .logical_scenario(Scenario::PeerPromotionFmRestart(PeerCut::Deactivation))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_promotion_resumes_from_the_original_activation_reply() {
    Cluster::from_env()
        .unwrap()
        .logical_scenario(Scenario::PeerPromotionFmRestart(PeerCut::Activation))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_promotion_finishes_the_original_primary_role_change() {
    Cluster::from_env()
        .unwrap()
        .logical_scenario(Scenario::ActivePromotionFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_promotion_finishes_catchup_installation() {
    Cluster::from_env()
        .unwrap()
        .logical_scenario(Scenario::CatchupFmRestart(CatchupCut::Install))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_promotion_finishes_catchup_quorum_wait() {
    Cluster::from_env()
        .unwrap()
        .logical_scenario(Scenario::CatchupFmRestart(CatchupCut::Quorum))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_healthy_restart_preserves_the_original_replicas() {
    Cluster::from_env()
        .unwrap()
        .logical_scenario(Scenario::HealthyFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_replays_a_drained_build_without_superseding_a_reply() {
    Cluster::from_env()
        .unwrap()
        .logical_scenario(Scenario::BuildFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_negotiates_during_copy_but_waits_for_the_original_result() {
    Cluster::from_env().unwrap().logical_during_copy().unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_recovers_a_held_build_without_copying_twice() {
    Cluster::from_env()
        .unwrap()
        .logical_scenario(Scenario::LostBuildReplyFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_recovers_a_held_removal_after_secondary_exit() {
    Cluster::from_env()
        .unwrap()
        .logical_scenario(Scenario::LostConfigurationReply(ConfigurationCut::Removal))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_recovers_a_held_promotion_after_primary_exit() {
    Cluster::from_env()
        .unwrap()
        .logical_scenario(Scenario::LostConfigurationReply(
            ConfigurationCut::Promotion,
        ))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_recovers_a_held_admission_on_either_primary() {
    let cluster = Cluster::from_env().unwrap();
    for cut in [
        ConfigurationCut::Admission,
        ConfigurationCut::PromotedAdmission,
    ] {
        cluster
            .logical_scenario(Scenario::LostConfigurationReply(cut))
            .unwrap();
    }
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_finishes_activation_before_inventory_on_original_primary() {
    Cluster::from_env()
        .unwrap()
        .logical_scenario(Scenario::ActivationFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_finishes_activation_before_inventory_on_promoted_primary() {
    Cluster::from_env()
        .unwrap()
        .logical_scenario(Scenario::PromotedActivationFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn healthy_fm_restart_retains_original_replicas_and_writes() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::HealthyFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn repaired_fm_restart_retains_promoted_primary_and_allows_another_repair() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RepairedFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn secondary_repaired_fm_restart_preserves_primary_then_promotes_the_replacement() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::SecondaryRepairedFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_replacement_loss_during_copy_fences_the_failed_idle() {
    Cluster::from_env()
        .unwrap()
        .logical_scenario(Scenario::ReplacementLoss)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn replacement_loss_during_copy_blocks_without_a_vote_or_another_allocation() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::ReplacementLoss)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn active_copy_fm_restart_retains_unsent_reply_and_blocks_admission() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::ActiveCopyFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn build_fm_restart_replays_completed_copy_before_admission() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::BuildFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn lost_build_reply_fm_restart_replays_a_written_result_without_another_copy() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::LostBuildReplyFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn lost_removal_reply_fm_restart_commits_the_original_secondary_loss() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::LostConfigurationReply(ConfigurationCut::Removal))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn lost_promotion_reply_fm_restart_preserves_the_original_election() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::LostConfigurationReply(
            ConfigurationCut::Promotion,
        ))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn lost_admission_reply_fm_restart_retains_the_original_primary_and_replacement() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::LostConfigurationReply(
            ConfigurationCut::Admission,
        ))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn lost_promoted_admission_reply_fm_restart_retains_the_winner_and_replacement() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::LostConfigurationReply(
            ConfigurationCut::PromotedAdmission,
        ))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn activation_fm_restart_finishes_the_retained_admission_after_role_change() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::ActivationFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn early_activation_fm_restart_holds_a_reply_received_before_successor_preparation() {
    Cluster::from_env()
        .unwrap()
        .early_activation_reply()
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn promoted_activation_fm_restart_preserves_the_elected_primary_and_finishes_repair() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::PromotedActivationFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn admission_fm_restart_commits_the_replayed_result_without_reallocating() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::AdmissionFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn removed_primary_fm_restart_replays_promotion_before_replacement() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RemovedPrimaryFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn late_admission_fm_restart_retains_the_bound_replacement_and_unsent_reply() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::LateAdmissionFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn promoted_late_admission_fm_restart_retains_the_elected_primary_and_unsent_reply() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::PromotedLateAdmissionFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn late_promotion_fm_restart_retains_the_original_reply_after_peer_activation() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::LatePromotionFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn active_promotion_fm_restart_refuses_an_unfinished_primary_role_change() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::ActivePromotionFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn peer_election_fm_restart_refuses_a_candidate_missing_the_survivor_progress() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::PeerPromotionFmRestart(PeerCut::Election))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn peer_deactivation_fm_restart_refuses_promotion_without_the_survivor_reply() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::PeerPromotionFmRestart(PeerCut::Deactivation))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn peer_activation_fm_restart_refuses_promotion_despite_a_completed_secondary() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::PeerPromotionFmRestart(PeerCut::Activation))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn catchup_install_fm_restart_refuses_promotion_before_replica_set_installation() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::CatchupFmRestart(CatchupCut::Install))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn catchup_quorum_fm_restart_refuses_promotion_while_waiting_for_quorum() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::CatchupFmRestart(CatchupCut::Quorum))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn pending_promotion_fm_restart_commits_the_original_winner_without_another_election() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::PendingPromotionFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn late_removal_fm_restart_retains_the_failed_secondary_and_unsent_reply() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::LateRemovalFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn pending_removal_fm_restart_commits_secondary_loss_before_replacement() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::PendingRemovalFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn removed_secondary_fm_restart_replays_two_survivors_before_replacement() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RemovedSecondaryFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn disposable_pairs_replace_terminated_pods_and_preserve_service_writes() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::DisposablePairs)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn node_authority_uses_projected_parent_scoped_read_only_access_and_cleans_up() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::NodeAuthority)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn repeated_switchover_composes_with_post_handoff_crash_repair_and_deployed_routing() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::Switchover)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn bootstrap_quorum_write_read_and_owned_teardown() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::Bootstrap)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn deleting_during_bootstrap_never_publishes_clients_and_cleans_up() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::DeleteDuringBootstrap)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn original_node_exits_before_remaining_pods_receive_deletion() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::StaggeredShutdown)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn primary_application_crash_preserves_data_and_updates_deployed_operator_routing() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::PrimaryAppFailover)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn secondary_application_crash_restores_redundancy_without_changing_deployed_primary() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::SecondaryAppRepair)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn copy_held_fresh_replica_cannot_restore_serving_or_voting_before_native_completion() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::CopyHeldSecondaryRepair)
        .unwrap();
}
