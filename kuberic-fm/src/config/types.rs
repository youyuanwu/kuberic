use std::net::SocketAddrV4;

use fube_ra::protocol::NodeInstance;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub id: String,
    pub instance: u64,
}

impl Identity {
    pub fn native(&self) -> Result<NodeInstance, String> {
        if self.id.is_empty()
            || self.id.len() > 32
            || self.instance == 0
            || !self.id.bytes().all(|value| value.is_ascii_hexdigit())
        {
            return Err("invalid exact Node identity".into());
        }
        let id = u128::from_str_radix(&self.id, 16).map_err(|error| format!("{error:?}"))?;
        if id == 0 {
            return Err("Node ID must be nonzero".into());
        }
        Ok(NodeInstance {
            id: id.to_le_bytes(),
            instance: self.instance,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Placement {
    pub identity: Identity,
    pub address: SocketAddrV4,
    pub replica_id: i64,
    pub replica_instance: i64,
}

impl Placement {
    pub fn validate(&self) -> Result<(), String> {
        self.identity.native()?;
        super::address(self.address).map_err(|error| format!("{error:?}"))?;
        if self.replica_id < 0 || self.replica_instance <= 0 {
            return Err("invalid original replica identity".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Fm {
    pub identity: Identity,
    pub address: SocketAddrV4,
    pub generation: i64,
}
