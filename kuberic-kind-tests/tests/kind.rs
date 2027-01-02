#![cfg(target_os = "linux")]

use kuberic_kind_tests::{
    host::Cluster, CatchupCut, ConfigurationCut, IdleCut, IdleRestart, PeerCut, Scenario,
};

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn unequal_progress_redirects_to_the_survivor_with_the_acknowledged_write() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::UnequalProgress)
        .unwrap();
}

fn retry_idle(cut: IdleCut) {
    let cluster = Cluster::from_env().unwrap();
    for promoted in [false, true] {
        cluster
            .scenario(Scenario::RetryIdle {
                cut,
                promoted,
                restart: IdleRestart::None,
            })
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
fn healthy_fm_restart_after_failed_idle_readmission() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Ready,
            promoted: true,
            restart: IdleRestart::Admitted,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn before_idle_remove_fm_restart_during_copy_under_original_primary() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Copy,
            promoted: false,
            restart: IdleRestart::BeforeRemove,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn before_idle_remove_fm_restart_during_copy_after_promotion() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Copy,
            promoted: true,
            restart: IdleRestart::BeforeRemove,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn before_idle_remove_fm_restart_after_ready_build() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Ready,
            promoted: true,
            restart: IdleRestart::BeforeRemove,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn before_idle_remove_fm_restart_after_queued_build() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Queued,
            promoted: false,
            restart: IdleRestart::BeforeRemove,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn unsent_idle_add_fm_restart_activates_during_removal() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Unsent,
            promoted: false,
            restart: IdleRestart::BeforeRemove,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn unsent_idle_add_fm_restart_after_promotion() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Unsent,
            promoted: true,
            restart: IdleRestart::BeforeRemove,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn in_drop_idle_fm_restart_after_copy_cancellation() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Copy,
            promoted: false,
            restart: IdleRestart::InDrop,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn in_drop_idle_fm_restart_after_failed_rap_removal() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Ready,
            promoted: true,
            restart: IdleRestart::InDrop,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn unsent_idle_removal_fm_restart_after_promotion() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Ready,
            promoted: true,
            restart: IdleRestart::UnsentRemoval,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn unsent_idle_removal_fm_restart_under_original_primary() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Queued,
            promoted: false,
            restart: IdleRestart::UnsentRemoval,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn idle_retirement_fm_restart_before_removal_commit() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Ready,
            promoted: true,
            restart: IdleRestart::PendingRemoval,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn idle_retirement_fm_restart_after_removal_commit() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Queued,
            promoted: false,
            restart: IdleRestart::Removed,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn idle_cleanup_fm_restart_during_pod_finalization() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Ready,
            promoted: true,
            restart: IdleRestart::PodFinalizer,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn idle_cleanup_fm_restart_before_config_map_deletion() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Queued,
            promoted: false,
            restart: IdleRestart::ConfigMapDeletion,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn idle_cleanup_fm_restart_before_vacancy_commit() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Queued,
            promoted: true,
            restart: IdleRestart::PendingVacancy,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn vacant_idle_fm_restart_before_creating_retry_resources() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Ready,
            promoted: false,
            restart: IdleRestart::Vacated,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn vacant_idle_fm_restart_after_reserving_retry_before_binding() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Queued,
            promoted: true,
            restart: IdleRestart::Reserved,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn lost_replica_up_reply_fm_restart_after_replacement_status_commit() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::LostReplicaUpReplyFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn lost_replica_up_reply_fm_restart_after_retry_status_commit() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Ready,
            promoted: true,
            restart: IdleRestart::LostReplicaUpReply,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn peer_connection_fm_restart_with_one_replacement_link() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::PeerConnectionFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn peer_connection_fm_restart_with_one_retry_link() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Ready,
            promoted: true,
            restart: IdleRestart::PeerConnection,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn replacement_bootstrap_fm_restart_before_node_up_ack() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::NodeUpFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn replacement_bootstrap_fm_restart_before_retry_replica_up_ack() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Ready,
            promoted: true,
            restart: IdleRestart::ReplicaUp,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn pending_launch_fm_restart_before_publishing_replacement_configuration() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::BeforeLaunchFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn pending_launch_fm_restart_after_publishing_retry_configuration() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Queued,
            promoted: true,
            restart: IdleRestart::Launch,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn first_retry_build_fm_restart_after_ready_idle_removal() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Ready,
            promoted: false,
            restart: IdleRestart::FirstBuild,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn first_retry_build_fm_restart_after_interrupted_copy_under_promoted_primary() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Copy,
            promoted: true,
            restart: IdleRestart::FirstBuild,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn retried_idle_fm_restart_replays_build_without_recopying() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Ready,
            promoted: false,
            restart: IdleRestart::Build,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn retried_idle_fm_restart_commits_admission_under_promoted_primary() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut: IdleCut::Queued,
            promoted: true,
            restart: IdleRestart::Admission,
        })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn healthy_fm_restart_after_two_primary_repairs() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RepeatedRepairFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_promotion_resumes_from_the_original_election_reply() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::PeerPromotionFmRestart(PeerCut::Election))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_promotion_resumes_from_the_original_deactivation_reply() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::PeerPromotionFmRestart(PeerCut::Deactivation))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_promotion_resumes_from_the_original_activation_reply() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::PeerPromotionFmRestart(PeerCut::Activation))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn redirected_swap_recovers_the_unsent_final_reply() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::LostConfigurationReply(
            ConfigurationCut::RedirectedPromotion,
        ))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn redirected_swap_finishes_the_original_role_change() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RedirectedRoleFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn redirected_swap_finishes_catchup_installation() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RedirectedCatchupFmRestart(CatchupCut::Install))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn redirected_swap_finishes_catchup_quorum_wait() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RedirectedCatchupFmRestart(CatchupCut::Quorum))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn redirected_swap_resumes_the_original_election_reply() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RedirectedPeerFmRestart(PeerCut::Election))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn redirected_swap_resumes_the_original_deactivation_reply() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RedirectedPeerFmRestart(PeerCut::Deactivation))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn redirected_swap_resumes_the_original_activation_reply() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RedirectedPeerFmRestart(PeerCut::Activation))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_promotion_finishes_the_original_primary_role_change() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::ActivePromotionFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_promotion_finishes_catchup_installation() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::CatchupFmRestart(CatchupCut::Install))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_promotion_finishes_catchup_quorum_wait() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::CatchupFmRestart(CatchupCut::Quorum))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_healthy_restart_preserves_the_original_replicas() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::HealthyFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_replays_a_drained_build_without_superseding_a_reply() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::BuildFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_negotiates_during_copy_but_waits_for_the_original_result() {
    Cluster::from_env().unwrap().logical_during_copy().unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn first_build_fm_restart_after_secondary_removal() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::FirstBuildFmRestart { promoted: false })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn first_build_fm_restart_after_primary_failover() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::FirstBuildFmRestart { promoted: true })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_recovers_a_held_build_without_copying_twice() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::LostBuildReplyFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_recovers_a_held_removal_after_secondary_exit() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::LostConfigurationReply(ConfigurationCut::Removal))
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_recovers_a_held_promotion_after_primary_exit() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::LostConfigurationReply(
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
            .scenario(Scenario::LostConfigurationReply(cut))
            .unwrap();
    }
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_finishes_activation_before_inventory_on_original_primary() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::ActivationFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn logical_fm_finishes_activation_before_inventory_on_promoted_primary() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::PromotedActivationFmRestart)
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
fn redirected_promotion_fm_restart_after_the_two_voter_commit() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RedirectedRemovalFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn redirected_promotion_fm_restart_replays_the_selected_winner_without_another_election() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RedirectedPromotionFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn undispatched_redirect_fm_restart_dispatches_only_the_selected_candidate() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::UndispatchedRedirectFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn first_promotion_fm_restart_dispatches_the_committed_nomination() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::FirstPromotionFmRestart)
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
fn voter_cleanup_fm_restart_during_secondary_pod_finalization() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::VoterFinalizerFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn voter_cleanup_fm_restart_before_primary_vacancy_commit() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::PendingVoterVacancyFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn voter_cleanup_fm_restart_after_secondary_vacancy_commit() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::VacatedVoterFmRestart)
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn reserved_replacement_fm_restart_after_secondary_removal() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::ReservedReplacementFmRestart { promoted: false })
        .unwrap();
}

#[test]
#[ignore = "requires an explicitly owned KinD cluster; run just kind-test"]
fn reserved_replacement_fm_restart_after_primary_failover() {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::ReservedReplacementFmRestart { promoted: true })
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
