//! Isolated KinD qualification, not a production operator or restart-recovery backend.
#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

mod deployed;
pub mod driver;
pub mod host;

#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum,
)]
pub enum IdleCut {
    Copy,
    Unsent,
    Queued,
    Ready,
}

impl IdleCut {
    fn argument(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Unsent => "unsent",
            Self::Queued => "queued",
            Self::Ready => "ready",
        }
    }
}

#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum,
)]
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

#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum,
)]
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

#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum,
)]
pub enum ConfigurationCut {
    Removal,
    Promotion,
    RedirectedPromotion,
    Admission,
    PromotedAdmission,
}

impl ConfigurationCut {
    fn argument(self) -> &'static str {
        match self {
            Self::Removal => "removal",
            Self::Promotion => "promotion",
            Self::RedirectedPromotion => "redirected-promotion",
            Self::Admission => "admission",
            Self::PromotedAdmission => "promoted-admission",
        }
    }

    fn primary(self) -> usize {
        match self {
            Self::Removal | Self::Admission => 1,
            Self::Promotion | Self::PromotedAdmission => 0,
            Self::RedirectedPromotion => 2,
        }
    }

    fn admission(self) -> bool {
        matches!(self, Self::Admission | Self::PromotedAdmission)
    }

    fn promotion(self) -> bool {
        matches!(self, Self::Promotion | Self::RedirectedPromotion)
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleRestart {
    None,
    BeforeRemove,
    InDrop,
    UnsentRemoval,
    PendingRemoval,
    Removed,
    PodFinalizer,
    ConfigMapDeletion,
    PendingVacancy,
    Vacated,
    Reserved,
    Launch,
    PeerConnection,
    ReplicaUp,
    LostReplicaUpReply,
    FirstBuild,
    Build,
    Admission,
    Admitted,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    Bootstrap,
    NodeAuthority,
    DeleteDuringBootstrap,
    StaggeredShutdown,
    DisposablePairs,
    UnequalProgress,
    UndispatchedRedirectFmRestart,
    RedirectedPromotionFmRestart,
    RedirectedRemovalFmRestart,
    RedirectedRoleFmRestart,
    RedirectedCatchupFmRestart(CatchupCut),
    RedirectedPeerFmRestart(PeerCut),
    RetryIdle {
        cut: IdleCut,
        promoted: bool,
        restart: IdleRestart,
    },
    HealthyFmRestart,
    RepairedFmRestart,
    SecondaryRepairedFmRestart,
    RepeatedRepairFmRestart,
    RemovedSecondaryFmRestart,
    VoterFinalizerFmRestart,
    PendingVoterVacancyFmRestart,
    VacatedVoterFmRestart,
    ReservedReplacementFmRestart {
        promoted: bool,
    },
    PendingRemovalFmRestart,
    PendingPromotionFmRestart,
    FirstPromotionFmRestart,
    ActivePromotionFmRestart,
    CatchupFmRestart(CatchupCut),
    PeerPromotionFmRestart(PeerCut),
    RemovedPrimaryFmRestart,
    BuildFmRestart,
    BeforeLaunchFmRestart,
    PeerConnectionFmRestart,
    NodeUpFmRestart,
    LostReplicaUpReplyFmRestart,
    FirstBuildFmRestart {
        promoted: bool,
    },
    LostBuildReplyFmRestart,
    LostConfigurationReply(ConfigurationCut),
    ActivationFmRestart,
    PromotedActivationFmRestart,
    AdmissionFmRestart,
    Switchover,
}

impl Scenario {
    fn unequal_progress(self) -> bool {
        matches!(
            self,
            Self::UnequalProgress
                | Self::UndispatchedRedirectFmRestart
                | Self::RedirectedPromotionFmRestart
                | Self::RedirectedRemovalFmRestart
                | Self::RedirectedRoleFmRestart
                | Self::RedirectedCatchupFmRestart(_)
                | Self::RedirectedPeerFmRestart(_)
                | Self::LostConfigurationReply(ConfigurationCut::RedirectedPromotion)
        )
    }

    fn promotion_winner(self) -> usize {
        if self.unequal_progress() {
            2
        } else {
            0
        }
    }

    fn promotion_epoch(self) -> i64 {
        if self.unequal_progress() {
            0x3_0000_0004
        } else {
            0x2_0000_0003
        }
    }

    fn copying_at_restart(self) -> bool {
        matches!(
            self,
            Self::RetryIdle {
                cut: IdleCut::Copy,
                restart: IdleRestart::BeforeRemove,
                ..
            }
        )
    }

    fn unsent_add(self) -> bool {
        matches!(
            self,
            Self::RetryIdle {
                cut: IdleCut::Unsent,
                restart: IdleRestart::BeforeRemove,
                ..
            }
        )
    }

    fn retirement_restart(self) -> Option<IdleRestart> {
        match self {
            Self::RetryIdle {
                restart:
                    cut @ (IdleRestart::BeforeRemove
                    | IdleRestart::InDrop
                    | IdleRestart::UnsentRemoval
                    | IdleRestart::PendingRemoval
                    | IdleRestart::Removed
                    | IdleRestart::PodFinalizer
                    | IdleRestart::ConfigMapDeletion
                    | IdleRestart::PendingVacancy
                    | IdleRestart::Vacated
                    | IdleRestart::Reserved),
                ..
            } => Some(cut),
            _ => None,
        }
    }

    fn restarts_fm(self) -> bool {
        self == Self::HealthyFmRestart
            || self.activation_slots().is_some()
            || self.holds_repair_commit()
            || self.first_build()
            || self.needs_bootstrap()
            || self == Self::LostBuildReplyFmRestart
            || self.lost_configuration().is_some()
            || self.removed_slot().is_some()
            || self.repairs_before_restart() > 0
            || self.retirement_restart().is_some()
    }

    fn first_build(self) -> bool {
        matches!(
            self,
            Self::FirstBuildFmRestart { .. }
                | Self::RetryIdle {
                    restart: IdleRestart::FirstBuild,
                    ..
                }
        )
    }

    fn pending_launch(self) -> bool {
        matches!(
            self,
            Self::BeforeLaunchFmRestart
                | Self::RetryIdle {
                    restart: IdleRestart::Launch,
                    ..
                }
        )
    }

    fn bootstrap_cut(self) -> Option<&'static str> {
        match self {
            Self::NodeUpFmRestart => Some("node-up"),
            Self::LostReplicaUpReplyFmRestart => Some("lost-reply"),
            Self::RetryIdle {
                restart: IdleRestart::LostReplicaUpReply,
                ..
            } => Some("lost-retry-reply"),
            Self::RetryIdle {
                restart: IdleRestart::ReplicaUp,
                ..
            } => Some("replica-up"),
            _ => None,
        }
    }

    fn held_peer_instance(self) -> Option<u64> {
        match self {
            Self::PeerConnectionFmRestart => Some(2),
            Self::RetryIdle {
                restart: IdleRestart::PeerConnection,
                ..
            } => Some(3),
            _ => None,
        }
    }

    fn node_up_pending(self) -> bool {
        self.held_peer_instance().is_some()
            || matches!(self.bootstrap_cut(), Some("node-up" | "replica-up"))
    }

    fn needs_bootstrap(self) -> bool {
        self.pending_launch()
            || self.held_peer_instance().is_some()
            || self.bootstrap_cut().is_some()
    }

    fn recovers_build(self) -> bool {
        self.needs_bootstrap()
            || self.first_build()
            || matches!(
                self,
                Self::BuildFmRestart
                    | Self::LostBuildReplyFmRestart
                    | Self::RetryIdle {
                        restart: IdleRestart::Build,
                        ..
                    }
            )
    }

    fn replays_admission(self) -> bool {
        matches!(
            self,
            Self::AdmissionFmRestart
                | Self::RetryIdle {
                    restart: IdleRestart::Admission,
                    ..
                }
        )
    }

    fn lost_configuration(self) -> Option<ConfigurationCut> {
        match self {
            Self::LostConfigurationReply(cut) => Some(cut),
            _ => None,
        }
    }

    fn holds_repair_commit(self) -> bool {
        self.replays_admission()
            || self.pending_launch()
            || self.voter_cleanup()
            || self.retirement_restart().is_some_and(|cut| {
                !matches!(
                    cut,
                    IdleRestart::Removed
                        | IdleRestart::BeforeRemove
                        | IdleRestart::InDrop
                        | IdleRestart::UnsentRemoval
                )
            })
            || matches!(
                self,
                Self::PendingRemovalFmRestart
                    | Self::RetryIdle {
                        restart: IdleRestart::Build,
                        ..
                    }
                    | Self::PendingPromotionFmRestart
                    | Self::RedirectedPromotionFmRestart
                    | Self::BuildFmRestart
            )
    }

    fn voter_cleanup(self) -> bool {
        matches!(
            self,
            Self::VoterFinalizerFmRestart
                | Self::PendingVoterVacancyFmRestart
                | Self::VacatedVoterFmRestart
                | Self::ReservedReplacementFmRestart { .. }
        )
    }

    fn retains_voter_pod(self) -> bool {
        matches!(
            self,
            Self::RemovedPrimaryFmRestart
                | Self::RemovedSecondaryFmRestart
                | Self::RedirectedRemovalFmRestart
        )
    }

    fn held_copy_slots(self) -> Option<(usize, usize)> {
        if let Some(cut) = self.lost_configuration().filter(|cut| cut.admission()) {
            return Some((1 - cut.primary(), cut.primary()));
        }
        self.activation_slots()
    }

    fn promotion_barrier(self) -> Option<driver::Barrier> {
        match self {
            Self::ActivePromotionFmRestart | Self::RedirectedRoleFmRestart => {
                Some(driver::Barrier::Promotion)
            }
            Self::CatchupFmRestart(cut) | Self::RedirectedCatchupFmRestart(cut) => {
                Some(driver::Barrier::Catchup(cut))
            }
            Self::PeerPromotionFmRestart(cut) | Self::RedirectedPeerFmRestart(cut) => {
                Some(driver::Barrier::PeerReply(cut))
            }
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
                    | Self::PendingPromotionFmRestart
                    | Self::FirstPromotionFmRestart
                    | Self::UndispatchedRedirectFmRestart
                    | Self::RedirectedPromotionFmRestart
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
        if self.promotion_barrier().is_some() {
            return Some(1);
        }
        match self {
            Self::LostConfigurationReply(ConfigurationCut::Removal) => Some(0),
            Self::LostConfigurationReply(cut) if cut.promotion() => Some(1),
            Self::ReservedReplacementFmRestart { promoted } => Some(usize::from(promoted)),
            Self::RemovedSecondaryFmRestart
            | Self::PendingRemovalFmRestart
            | Self::VoterFinalizerFmRestart
            | Self::VacatedVoterFmRestart => Some(0),
            Self::RemovedPrimaryFmRestart
            | Self::RedirectedRemovalFmRestart
            | Self::PendingVoterVacancyFmRestart
            | Self::FirstPromotionFmRestart
            | Self::UndispatchedRedirectFmRestart
            | Self::PendingPromotionFmRestart
            | Self::RedirectedPromotionFmRestart => Some(1),
            _ => None,
        }
    }

    fn secondary_first(self) -> bool {
        self.lost_configuration()
            .is_some_and(|cut| cut.primary() == 1)
            || matches!(
                self,
                Self::SecondaryRepairedFmRestart
                    | Self::BeforeLaunchFmRestart
                    | Self::PeerConnectionFmRestart
                    | Self::NodeUpFmRestart
                    | Self::LostReplicaUpReplyFmRestart
                    | Self::FirstBuildFmRestart { promoted: false }
                    | Self::ReservedReplacementFmRestart { promoted: false }
                    | Self::RetryIdle {
                        promoted: false,
                        ..
                    }
                    | Self::RemovedSecondaryFmRestart
                    | Self::VoterFinalizerFmRestart
                    | Self::VacatedVoterFmRestart
                    | Self::PendingRemovalFmRestart
                    | Self::LostBuildReplyFmRestart
                    | Self::ActivationFmRestart
            )
    }

    fn repairs_before_restart(self) -> usize {
        match self {
            Self::RepairedFmRestart
            | Self::SecondaryRepairedFmRestart
            | Self::RetryIdle {
                restart: IdleRestart::Admitted,
                ..
            } => 1,
            Self::RepeatedRepairFmRestart => 2,
            _ => 0,
        }
    }

    fn repairs_pair(self) -> bool {
        matches!(
            self,
            Self::DisposablePairs | Self::UnequalProgress | Self::RetryIdle { .. }
        ) || self.restarts_fm()
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Bootstrap => "bootstrap",
            Self::NodeAuthority => "node-authority",
            Self::DeleteDuringBootstrap => "delete-during-bootstrap",
            Self::StaggeredShutdown => "staggered-shutdown",
            Self::DisposablePairs => "disposable-pairs",
            Self::UnequalProgress => "unequal-progress",
            Self::UndispatchedRedirectFmRestart => "undispatched-redirect-fm-restart",
            Self::RedirectedPromotionFmRestart => "redirected-promotion-fm-restart",
            Self::RedirectedRemovalFmRestart => "redirected-removal-fm-restart",
            Self::RedirectedRoleFmRestart => "redirected-role-fm-restart",
            Self::RedirectedCatchupFmRestart(CatchupCut::Install) => {
                "redirected-catchup-install-fm-restart"
            }
            Self::RedirectedCatchupFmRestart(CatchupCut::Quorum) => {
                "redirected-catchup-quorum-fm-restart"
            }
            Self::RedirectedPeerFmRestart(PeerCut::Election) => "redirected-election-fm-restart",
            Self::RedirectedPeerFmRestart(PeerCut::Deactivation) => {
                "redirected-deactivation-fm-restart"
            }
            Self::RedirectedPeerFmRestart(PeerCut::Activation) => {
                "redirected-activation-fm-restart"
            }
            Self::RetryIdle {
                restart: IdleRestart::Admitted,
                ..
            } => "retry-idle-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::BeforeRemove,
                ..
            } => "before-idle-remove-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::InDrop,
                ..
            } => "in-drop-idle-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::UnsentRemoval,
                ..
            } => "unsent-idle-removal-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::PendingRemoval,
                ..
            } => "pending-idle-removal-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::Removed,
                ..
            } => "removed-idle-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::PodFinalizer,
                ..
            } => "idle-finalizer-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::ConfigMapDeletion,
                ..
            } => "idle-map-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::PendingVacancy,
                ..
            } => "pending-vacancy-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::Vacated,
                ..
            } => "vacated-idle-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::Reserved,
                ..
            } => "reserved-retry-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::Launch,
                ..
            } => "before-retry-launch-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::PeerConnection,
                ..
            } => "retry-peer-connection-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::LostReplicaUpReply,
                ..
            } => "lost-retry-replica-up-reply-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::ReplicaUp,
                ..
            } => "retry-replica-up-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::FirstBuild,
                ..
            } => "first-retry-build-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::Build,
                ..
            } => "retry-build-fm-restart",
            Self::RetryIdle {
                restart: IdleRestart::Admission,
                ..
            } => "retry-admission-fm-restart",
            Self::RetryIdle { .. } => "retry-idle",
            Self::HealthyFmRestart => "healthy-fm-restart",
            Self::RepairedFmRestart => "repaired-fm-restart",
            Self::SecondaryRepairedFmRestart => "secondary-repaired-fm-restart",
            Self::RepeatedRepairFmRestart => "repeated-repair-fm-restart",
            Self::RemovedSecondaryFmRestart => "removed-secondary-fm-restart",
            Self::VoterFinalizerFmRestart => "voter-finalizer-fm-restart",
            Self::PendingVoterVacancyFmRestart => "pending-voter-vacancy-fm-restart",
            Self::VacatedVoterFmRestart => "vacated-voter-fm-restart",
            Self::ReservedReplacementFmRestart { promoted: false } => {
                "reserved-replacement-fm-restart"
            }
            Self::ReservedReplacementFmRestart { promoted: true } => {
                "promoted-reserved-replacement-fm-restart"
            }
            Self::PendingRemovalFmRestart => "pending-removal-fm-restart",
            Self::PendingPromotionFmRestart => "pending-promotion-fm-restart",
            Self::FirstPromotionFmRestart => "first-promotion-fm-restart",
            Self::ActivePromotionFmRestart => "active-promotion-fm-restart",
            Self::CatchupFmRestart(CatchupCut::Install) => "catchup-install-fm-restart",
            Self::CatchupFmRestart(CatchupCut::Quorum) => "catchup-quorum-fm-restart",
            Self::PeerPromotionFmRestart(PeerCut::Election) => "election-fm-restart",
            Self::PeerPromotionFmRestart(PeerCut::Deactivation) => "deactivation-fm-restart",
            Self::PeerPromotionFmRestart(PeerCut::Activation) => "promotion-activation-fm-restart",
            Self::RemovedPrimaryFmRestart => "removed-primary-fm-restart",
            Self::BuildFmRestart => "build-fm-restart",
            Self::BeforeLaunchFmRestart => "before-launch-fm-restart",
            Self::PeerConnectionFmRestart => "peer-connection-fm-restart",
            Self::NodeUpFmRestart => "node-up-fm-restart",
            Self::LostReplicaUpReplyFmRestart => "lost-replica-up-reply-fm-restart",
            Self::FirstBuildFmRestart { promoted: false } => "first-build-fm-restart",
            Self::FirstBuildFmRestart { promoted: true } => "promoted-first-build-fm-restart",
            Self::LostBuildReplyFmRestart => "lost-build-reply-fm-restart",
            Self::LostConfigurationReply(cut) => match cut {
                ConfigurationCut::Removal => "lost-removal-reply-fm-restart",
                ConfigurationCut::Promotion => "lost-promotion-reply-fm-restart",
                ConfigurationCut::RedirectedPromotion => {
                    "lost-redirected-promotion-reply-fm-restart"
                }
                ConfigurationCut::Admission => "lost-admission-reply-fm-restart",
                ConfigurationCut::PromotedAdmission => "lost-promoted-admission-reply-fm-restart",
            },
            Self::ActivationFmRestart => "activation-fm-restart",
            Self::PromotedActivationFmRestart => "promoted-activation-fm-restart",
            Self::AdmissionFmRestart => "admission-fm-restart",
            Self::Switchover => "switchover",
        }
    }
}
