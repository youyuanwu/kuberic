//! A volatile, fixed-topology external FM with native repair and planned handoff.

mod authority;
mod config;
mod listener;
mod native;
mod operations;
mod pair;
mod readiness;
mod recovery;
mod redirect;
mod runtime;
mod state;

pub use authority::{
    next_replica_identity, AcceptedIntent, AuthorityProjection, CompletedConfiguration,
    PredecessorReplica, RepairIntent, ReplicaIdentity,
};
pub use config::{Config, Lifetime, ServiceConfig};
pub use config::{Fm, Identity, Placement};
pub use listener::ListenerBinding;
pub use native::{NativeProposal, NativeWork};
pub use pair::{pair_events, PairEvent, PairReplacement};
pub use readiness::{Readiness, RecoveryScope};
pub use recovery::{IdleRetirement, Recovery, RemovedPair};
pub use runtime::{
    closed_one_way, run, run_controlled, run_guarded, run_with_pair_events, NativeControl,
    SwitchoverRequest,
};
pub use state::{
    matches_idle_removal, AdmissionCompletionProposal, AdmissionProposal,
    AppHostLossCompletionProposal, AppHostLossProposal, CandidateChangeProposal,
    LifecycleCompletionProposal, ObservationProposal, OperationProposal, Outbound, PairTermination,
    Phase, ShutdownProposal, State, Status, Switchover, SwitchoverCompletionProposal,
    SwitchoverProposal,
};
