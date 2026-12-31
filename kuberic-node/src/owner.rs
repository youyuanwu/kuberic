//! Exactly one dispatch owner per fresh Node. Only read-only observations
//! are shared through `control`; the logical owner keeps exclusive FM I/O.
use std::{ops::Deref, time::Duration};

use fube_node::control::{
    controlled::{Admission, BindingId, PeerReplacementError, PendingWork, RouteEvent},
    dispatch::ActionId,
    ingress::Placement,
    ControlledNode, LogicalNode,
};
use fube_ra::protocol::NodeInstance;
use tokio::time::Instant;

use crate::{ra, Config, Incoming, Link, Result};

pub(super) enum Owner {
    Configured(Box<ControlledNode>),
    Logical(Box<LogicalNode>),
}

impl Deref for Owner {
    type Target = ControlledNode;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Configured(node) => node,
            Self::Logical(node) => node.control(),
        }
    }
}

macro_rules! delegate {
    ($($name:ident($($arg:ident: $type:ty),*) -> $result:ty;)*) => {
        $(pub fn $name(&mut self, $($arg: $type),*) -> $result {
            match self {
                Self::Configured(node) => node.$name($($arg),*),
                Self::Logical(node) => node.$name($($arg),*),
            }
        })*
    };
}

impl Owner {
    delegate! {
        register_peer(peer: &NodeInstance, link: Link) -> Result<BindingId>;
        retire_peer_link(id: BindingId, until: Instant) -> Result<()>;
        replace_peer_after_fencing(old: &NodeInstance, new: Placement) -> std::result::Result<(), PeerReplacementError>;
        admit_peer(id: BindingId, frame: Incoming) -> Result<Admission>;
        start_send(id: ActionId, binding: BindingId, until: Instant) -> Result<()>;
        revoke_fm(id: BindingId, until: Instant) -> Result<()>;
        activate_fm(id: BindingId) -> Result<()>;
        fence_failure() -> ();
        close(mode: ra::CloseMode) -> Result<u64>;
        terminate() -> Result<bool>;
    }

    pub fn configured(&mut self) -> Result<&mut ControlledNode> {
        match self {
            Self::Configured(node) => Ok(node),
            Self::Logical(_) => Err("configured FM operation on logical owner".into()),
        }
    }

    pub fn logical(&self) -> Option<&LogicalNode> {
        match self {
            Self::Configured(_) => None,
            Self::Logical(node) => Some(node),
        }
    }

    pub fn pending(&self) -> PendingWork {
        match self {
            Self::Configured(node) => node.pending(),
            Self::Logical(node) => node.pending(),
        }
    }

    pub fn start(&mut self, config: &Config) -> Result<()> {
        match self {
            Self::Configured(node) => {
                node.start(&config.package, &config.application, &config.parameters)
            }
            Self::Logical(node) => {
                node.start(&config.package, &config.application, &config.parameters)
            }
        }
    }

    pub fn drive(&mut self) -> Result<()> {
        match self {
            Self::Configured(node) => node.drive(),
            Self::Logical(node) => node.drive(Instant::now()),
        }
    }

    pub async fn next_event(&mut self) -> Result<RouteEvent> {
        match self {
            Self::Configured(node) => node.next_event().await.map(RouteEvent::Control),
            Self::Logical(node) => node.next_event().await,
        }
    }

    pub fn begin_shutdown(&mut self, until: Instant) -> Result<()> {
        match self {
            Self::Configured(node) => {
                node.begin_shutdown(until);
                Ok(())
            }
            Self::Logical(node) => node.begin_shutdown(until),
        }
    }

    pub async fn try_close_executor(&mut self, budget: Duration) -> Result<bool> {
        match self {
            Self::Configured(node) => node.try_close_executor(budget).await,
            Self::Logical(node) => node.try_close_executor(budget).await,
        }
    }
}
