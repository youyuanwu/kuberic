//! Isolated KinD qualification, not a production operator or restart-recovery backend.
#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

mod deployed;
pub mod driver;
pub mod host;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum IdleCut {
    Copy,
    Queued,
    Ready,
}

impl IdleCut {
    fn argument(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Queued => "queued",
            Self::Ready => "ready",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum PeerCut {
    Election,
    Deactivation,
    Activation,
}

impl PeerCut {
    fn argument(self) -> &'static str {
        match self {
            Self::Election => "election",
            Self::Deactivation => "deactivation",
            Self::Activation => "activation",
        }
    }

    fn reply(self) -> &'static str {
        match self {
            Self::Election => "GetLsnReply",
            Self::Deactivation => "DeactivateReply",
            Self::Activation => "ActivateReply",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum CatchupCut {
    Install,
    Quorum,
}

impl CatchupCut {
    fn argument(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Quorum => "quorum",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ConfigurationCut {
    Removal,
    Promotion,
    Admission,
    PromotedAdmission,
}

impl ConfigurationCut {
    fn argument(self) -> &'static str {
        match self {
            Self::Removal => "removal",
            Self::Promotion => "promotion",
            Self::Admission => "admission",
            Self::PromotedAdmission => "promoted-admission",
        }
    }

    fn primary(self) -> usize {
        match self {
            Self::Removal | Self::Admission => 1,
            Self::Promotion | Self::PromotedAdmission => 0,
        }
    }

    fn admission(self) -> bool {
        matches!(self, Self::Admission | Self::PromotedAdmission)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    Bootstrap,
    NodeAuthority,
    DeleteDuringBootstrap,
    StaggeredShutdown,
    PrimaryAppFailover,
    DisposablePairs,
    ReplacementLoss,
    RetryIdle { cut: IdleCut, promoted: bool },
    HealthyFmRestart,
    RepairedFmRestart,
    SecondaryRepairedFmRestart,
    RemovedSecondaryFmRestart,
    PendingRemovalFmRestart,
    LateRemovalFmRestart,
    PendingPromotionFmRestart,
    ActivePromotionFmRestart,
    CatchupFmRestart(CatchupCut),
    PeerPromotionFmRestart(PeerCut),
    LatePromotionFmRestart,
    RemovedPrimaryFmRestart,
    BuildFmRestart,
    LostBuildReplyFmRestart,
    LostConfigurationReply(ConfigurationCut),
    ActiveCopyFmRestart,
    ActivationFmRestart,
    PromotedActivationFmRestart,
    AdmissionFmRestart,
    LateAdmissionFmRestart,
    PromotedLateAdmissionFmRestart,
    SecondaryAppRepair,
    CopyHeldSecondaryRepair,
    Switchover,
}

impl Scenario {
    fn restarts_fm(self) -> bool {
        self == Self::HealthyFmRestart
            || self.active_interruption()
            || self.activation_slots().is_some()
            || self.holds_repair_commit()
            || self == Self::LostBuildReplyFmRestart
            || self.lost_configuration().is_some()
            || self.removed_slot().is_some()
            || self.restart_after_repair()
    }

    fn replays_build(self) -> bool {
        matches!(self, Self::BuildFmRestart | Self::LostBuildReplyFmRestart)
    }

    fn lost_configuration(self) -> Option<ConfigurationCut> {
        match self {
            Self::LostConfigurationReply(cut) => Some(cut),
            _ => None,
        }
    }

    fn holds_repair_commit(self) -> bool {
        matches!(
            self,
            Self::PendingRemovalFmRestart
                | Self::PendingPromotionFmRestart
                | Self::BuildFmRestart
                | Self::AdmissionFmRestart
        )
    }

    fn active_interruption(self) -> bool {
        self == Self::ActiveCopyFmRestart
            || self.promotion_barrier().is_some()
            || self.final_update_primary().is_some()
    }

    fn expects_refusal(self, logical: bool) -> bool {
        self.active_interruption() && !(logical && self.promotion_barrier().is_some())
    }

    fn final_update_primary(self) -> Option<usize> {
        match self {
            Self::LateRemovalFmRestart => Some(1),
            _ => self.late_admission_slots().map(|(_, primary)| primary),
        }
    }

    fn late_admission_slots(self) -> Option<(usize, usize)> {
        match self {
            Self::LateAdmissionFmRestart => Some((0, 1)),
            Self::PromotedLateAdmissionFmRestart => Some((1, 0)),
            _ => None,
        }
    }

    fn held_copy_slots(self) -> Option<(usize, usize)> {
        if let Some(cut) = self.lost_configuration().filter(|cut| cut.admission()) {
            return Some((1 - cut.primary(), cut.primary()));
        }
        self.activation_slots()
            .or_else(|| self.late_admission_slots())
    }

    fn promotion_barrier(self) -> Option<driver::Barrier> {
        match self {
            Self::ActivePromotionFmRestart => Some(driver::Barrier::Promotion),
            Self::CatchupFmRestart(cut) => Some(driver::Barrier::Catchup(cut)),
            Self::PeerPromotionFmRestart(cut) => Some(driver::Barrier::PeerReply(cut)),
            Self::LatePromotionFmRestart => Some(driver::Barrier::CurrentConfiguration),
            _ => None,
        }
    }

    fn pending_removal(self) -> bool {
        self.promotion_barrier().is_some()
            || self
                .lost_configuration()
                .is_some_and(|cut| !cut.admission())
            || matches!(
                self,
                Self::PendingRemovalFmRestart
                    | Self::LateRemovalFmRestart
                    | Self::PendingPromotionFmRestart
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
            Self::LostConfigurationReply(cut) if !cut.admission() => Some(1 - cut.primary()),
            Self::RemovedSecondaryFmRestart
            | Self::PendingRemovalFmRestart
            | Self::LateRemovalFmRestart => Some(0),
            Self::RemovedPrimaryFmRestart
            | Self::PendingPromotionFmRestart
            | Self::ActivePromotionFmRestart
            | Self::CatchupFmRestart(_)
            | Self::PeerPromotionFmRestart(_)
            | Self::LatePromotionFmRestart => Some(1),
            _ => None,
        }
    }

    fn secondary_first(self) -> bool {
        self.lost_configuration()
            .is_some_and(|cut| cut.primary() == 1)
            || matches!(
                self,
                Self::SecondaryRepairedFmRestart
                    | Self::RetryIdle {
                        promoted: false,
                        ..
                    }
                    | Self::ReplacementLoss
                    | Self::RemovedSecondaryFmRestart
                    | Self::PendingRemovalFmRestart
                    | Self::LateRemovalFmRestart
                    | Self::LostBuildReplyFmRestart
                    | Self::ActiveCopyFmRestart
                    | Self::LateAdmissionFmRestart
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
        matches!(
            self,
            Self::DisposablePairs | Self::ReplacementLoss | Self::RetryIdle { .. }
        ) || self.restarts_fm()
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Bootstrap => "bootstrap",
            Self::NodeAuthority => "node-authority",
            Self::DeleteDuringBootstrap => "delete-during-bootstrap",
            Self::StaggeredShutdown => "staggered-shutdown",
            Self::PrimaryAppFailover => "primary-app-failover",
            Self::DisposablePairs => "disposable-pairs",
            Self::ReplacementLoss => "replacement-loss",
            Self::RetryIdle { .. } => "retry-idle",
            Self::HealthyFmRestart => "healthy-fm-restart",
            Self::RepairedFmRestart => "repaired-fm-restart",
            Self::SecondaryRepairedFmRestart => "secondary-repaired-fm-restart",
            Self::RemovedSecondaryFmRestart => "removed-secondary-fm-restart",
            Self::PendingRemovalFmRestart => "pending-removal-fm-restart",
            Self::LateRemovalFmRestart => "late-removal-fm-restart",
            Self::PendingPromotionFmRestart => "pending-promotion-fm-restart",
            Self::ActivePromotionFmRestart => "active-promotion-fm-restart",
            Self::CatchupFmRestart(CatchupCut::Install) => "catchup-install-fm-restart",
            Self::CatchupFmRestart(CatchupCut::Quorum) => "catchup-quorum-fm-restart",
            Self::PeerPromotionFmRestart(PeerCut::Election) => "election-fm-restart",
            Self::PeerPromotionFmRestart(PeerCut::Deactivation) => "deactivation-fm-restart",
            Self::PeerPromotionFmRestart(PeerCut::Activation) => "promotion-activation-fm-restart",
            Self::LatePromotionFmRestart => "late-promotion-fm-restart",
            Self::RemovedPrimaryFmRestart => "removed-primary-fm-restart",
            Self::BuildFmRestart => "build-fm-restart",
            Self::LostBuildReplyFmRestart => "lost-build-reply-fm-restart",
            Self::LostConfigurationReply(cut) => match cut {
                ConfigurationCut::Removal => "lost-removal-reply-fm-restart",
                ConfigurationCut::Promotion => "lost-promotion-reply-fm-restart",
                ConfigurationCut::Admission => "lost-admission-reply-fm-restart",
                ConfigurationCut::PromotedAdmission => "lost-promoted-admission-reply-fm-restart",
            },
            Self::ActiveCopyFmRestart => "active-copy-fm-restart",
            Self::ActivationFmRestart => "activation-fm-restart",
            Self::PromotedActivationFmRestart => "promoted-activation-fm-restart",
            Self::AdmissionFmRestart => "admission-fm-restart",
            Self::LateAdmissionFmRestart => "late-admission-fm-restart",
            Self::PromotedLateAdmissionFmRestart => "promoted-late-admission-fm-restart",
            Self::SecondaryAppRepair => "secondary-app-repair",
            Self::CopyHeldSecondaryRepair => "copy-held-secondary-repair",
            Self::Switchover => "switchover",
        }
    }
}
