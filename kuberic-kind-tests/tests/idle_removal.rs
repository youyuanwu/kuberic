//! Negative qualification: the blocked set keeps its finalizers until cluster deletion.
use kuberic_kind_tests::{host::Cluster, IdleCut, IdleRestart, Scenario};

#[test]
#[ignore = "requires a dedicated disposable KinD cluster; leaves a blocked set"]
fn unsent_ready_idle_removal_blocks_reassignment_after_promotion() {
    interrupt_removal(IdleCut::Ready, true);
}

#[test]
#[ignore = "requires a dedicated disposable KinD cluster; leaves a blocked set"]
fn unsent_inbuild_idle_removal_blocks_reassignment_under_original_primary() {
    interrupt_removal(IdleCut::Queued, false);
}

fn interrupt_removal(cut: IdleCut, promoted: bool) {
    Cluster::from_env()
        .unwrap()
        .scenario(Scenario::RetryIdle {
            cut,
            promoted,
            restart: IdleRestart::UnsentRemoval,
        })
        .unwrap();
}
