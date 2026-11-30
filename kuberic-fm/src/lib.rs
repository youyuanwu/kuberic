//! A volatile, fixed-topology external FM with native repair and planned handoff.

mod authority;
mod config;
mod listener;
mod native;
mod runtime;
mod state;

pub use authority::{
    next_replica_identity, AcceptedIntent, AuthorityProjection, CompletedConfiguration,
    PredecessorReplica, RepairIntent, ReplicaIdentity,
};
pub use config::{Config, ServiceConfig};
pub use fube_node_runner::{Fm, Identity, Placement};
pub use listener::ListenerBinding;
pub use native::{NativeProposal, NativeWork};
pub use runtime::{run, run_controlled, run_guarded, NativeControl, SwitchoverRequest};
pub use state::{
    AdmissionCompletionProposal, AdmissionProposal, AppHostLossCompletionProposal,
    AppHostLossProposal, CandidateChangeProposal, LifecycleCompletionProposal, ObservationProposal,
    OperationProposal, Outbound, Phase, ShutdownProposal, State, Status, Switchover,
    SwitchoverCompletionProposal, SwitchoverProposal,
};
