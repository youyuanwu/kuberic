use std::net::{SocketAddr, SocketAddrV4};

use anyhow::{ensure, Result};
use tokio::net::TcpListener;

/// Session-local socket ownership, separate from immutable native discovery.
pub enum ListenerBinding {
    Direct(TcpListener),
    /// Forwarding must preserve original Node source IPs as well as native bytes.
    Forwarded {
        listener: TcpListener,
        advertised_address: SocketAddrV4,
    },
}

impl From<TcpListener> for ListenerBinding {
    fn from(listener: TcpListener) -> Self {
        Self::Direct(listener)
    }
}

impl ListenerBinding {
    pub fn local_addr(&self) -> Result<SocketAddrV4> {
        let listener = match self {
            Self::Direct(listener) | Self::Forwarded { listener, .. } => listener,
        };
        let SocketAddr::V4(bound) = listener.local_addr()? else {
            anyhow::bail!("FM listener must bind concrete unicast IPv4");
        };
        crate::config::address(bound)?;
        Ok(bound)
    }

    pub fn validate(&self, advertised_address: SocketAddrV4) -> Result<()> {
        crate::config::address(advertised_address)?;
        let expected = match self {
            Self::Direct(_) => None,
            Self::Forwarded {
                advertised_address, ..
            } => Some(*advertised_address),
        };
        let bound = self.local_addr()?;
        ensure!(
            expected.unwrap_or(bound) == advertised_address,
            "FM listener binding does not match the configured advertised address"
        );
        Ok(())
    }

    pub(crate) fn into_listener(self, advertised_address: SocketAddrV4) -> Result<TcpListener> {
        self.validate(advertised_address)?;
        Ok(match self {
            Self::Direct(listener) | Self::Forwarded { listener, .. } => listener,
        })
    }
}
