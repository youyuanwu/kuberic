//! Reusable reconciliation and an experimental single-instance namespace operator.
//! Versioned C/T/repair authority and cleanup receipts gate native effects by CAS.
//! Native ownership and full reports remain in memory; restart adoption is unsupported.

mod admission;
mod authority;
mod crd;
pub mod deploy;
pub mod discovery;
mod fm;
pub mod node;
pub mod node_authority;
mod plan;
mod process;
pub mod processes;
mod projection;
mod reconciler;
pub mod resources;
mod runtime;
mod settings;
mod teardown;

pub use admission::BackendAdmission;
pub use authority::CommittedSwitchover;
pub use crd::{
    AcceptedNativeIntent, Allocation, Binding, BootstrapWait, ControllerPhase, FmAuthority,
    FrozenCohort, KubericSet, KubericSetSpec, KubericSetStatus, NativeAuthorityV1, NativeOwner,
    NativePredecessor, NativeRepairIntent, NativeReplicaIdentity, NodeAllocation, ServiceTemplate,
    SwitchoverStatus, Teardown, TeardownStage,
};
pub use fm::{FmApi, FmObservation, ProcessFm};
pub use plan::{evaluate, Observation, Plan};
pub use process::{CleanupReceipt, CleanupState, NodeCleanup, ProcessApi, ProcessObservation};
pub use projection::ProjectionTarget;
pub use reconciler::{ReconcileOutcome, Reconciler, StaleObservation};
pub use runtime::{Config, Operator};
pub use settings::Settings;
