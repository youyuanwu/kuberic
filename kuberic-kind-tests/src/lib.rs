//! Isolated KinD qualification, not a production operator or restart-recovery backend.
#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

mod deployed;
pub mod driver;
pub mod host;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    Bootstrap,
    NodeAuthority,
    DeleteDuringBootstrap,
    StaggeredShutdown,
    PrimaryAppFailover,
    DisposablePairs,
    HealthyFmRestart,
    RepairedFmRestart,
    SecondaryRepairedFmRestart,
    RemovedSecondaryFmRestart,
    PendingRemovalFmRestart,
    PendingPromotionFmRestart,
    ActivePromotionFmRestart,
    RemovedPrimaryFmRestart,
    BuildFmRestart,
    ActiveCopyFmRestart,
    ActivationFmRestart,
    PromotedActivationFmRestart,
    AdmissionFmRestart,
    SecondaryAppRepair,
    CopyHeldSecondaryRepair,
    Switchover,
}

impl Scenario {
    fn restarts_fm(self) -> bool {
        self == Self::HealthyFmRestart
            || self == Self::ActiveCopyFmRestart
            || self.activation_slots().is_some()
            || self.interrupts_repair()
            || self.removed_slot().is_some()
            || self.restart_after_repair()
    }

    fn interrupts_repair(self) -> bool {
        matches!(
            self,
            Self::PendingRemovalFmRestart
                | Self::PendingPromotionFmRestart
                | Self::BuildFmRestart
                | Self::AdmissionFmRestart
        )
    }

    fn expects_refusal(self) -> bool {
        matches!(
            self,
            Self::ActiveCopyFmRestart | Self::ActivePromotionFmRestart
        )
    }

    fn pending_removal(self) -> bool {
        matches!(
            self,
            Self::PendingRemovalFmRestart
                | Self::PendingPromotionFmRestart
                | Self::ActivePromotionFmRestart
        )
    }

    /// Replacement and committed Primary after the first loss.
    fn activation_slots(self) -> Option<(usize, usize)> {
        match self {
            Self::ActivationFmRestart => Some((0, 1)),
            Self::PromotedActivationFmRestart => Some((1, 0)),
            _ => None,
        }
    }

    fn removed_slot(self) -> Option<usize> {
        match self {
            Self::RemovedSecondaryFmRestart | Self::PendingRemovalFmRestart => Some(0),
            Self::RemovedPrimaryFmRestart
            | Self::PendingPromotionFmRestart
            | Self::ActivePromotionFmRestart => Some(1),
            _ => None,
        }
    }

    fn secondary_first(self) -> bool {
        matches!(
            self,
            Self::SecondaryRepairedFmRestart
                | Self::RemovedSecondaryFmRestart
                | Self::PendingRemovalFmRestart
                | Self::ActiveCopyFmRestart
                | Self::ActivationFmRestart
        )
    }

    fn restart_after_repair(self) -> bool {
        matches!(
            self,
            Self::RepairedFmRestart | Self::SecondaryRepairedFmRestart
        )
    }

    fn disposable_pairs(self) -> bool {
        self == Self::DisposablePairs || self.restarts_fm()
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Bootstrap => "bootstrap",
            Self::NodeAuthority => "node-authority",
            Self::DeleteDuringBootstrap => "delete-during-bootstrap",
            Self::StaggeredShutdown => "staggered-shutdown",
            Self::PrimaryAppFailover => "primary-app-failover",
            Self::DisposablePairs => "disposable-pairs",
            Self::HealthyFmRestart => "healthy-fm-restart",
            Self::RepairedFmRestart => "repaired-fm-restart",
            Self::SecondaryRepairedFmRestart => "secondary-repaired-fm-restart",
            Self::RemovedSecondaryFmRestart => "removed-secondary-fm-restart",
            Self::PendingRemovalFmRestart => "pending-removal-fm-restart",
            Self::PendingPromotionFmRestart => "pending-promotion-fm-restart",
            Self::ActivePromotionFmRestart => "active-promotion-fm-restart",
            Self::RemovedPrimaryFmRestart => "removed-primary-fm-restart",
            Self::BuildFmRestart => "build-fm-restart",
            Self::ActiveCopyFmRestart => "active-copy-fm-restart",
            Self::ActivationFmRestart => "activation-fm-restart",
            Self::PromotedActivationFmRestart => "promoted-activation-fm-restart",
            Self::AdmissionFmRestart => "admission-fm-restart",
            Self::SecondaryAppRepair => "secondary-app-repair",
            Self::CopyHeldSecondaryRepair => "copy-held-secondary-repair",
            Self::Switchover => "switchover",
        }
    }
}
