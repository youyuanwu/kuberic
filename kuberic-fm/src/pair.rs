use std::io::{BufRead, Read};

use anyhow::{ensure, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::{next_replica_identity, PairTermination, Placement};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum PairEvent {
    Terminated(PairTermination),
    RetireIdle {
        idle: PairTermination,
    },
    Replace {
        predecessor: PairTermination,
        removal_epoch: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ip: Option<std::net::Ipv4Addr>,
    },
}

/// One FM assignment, relayed unchanged to the replacement and both survivors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairReplacement {
    pub predecessor: PairTermination,
    pub removal_epoch: i64,
    pub survivors: [Placement; 2],
    pub replacement: Placement,
}

impl PairReplacement {
    pub(crate) fn allocate(
        predecessor: PairTermination,
        removal_epoch: i64,
        survivors: [Placement; 2],
        ip: std::net::Ipv4Addr,
    ) -> Result<Self> {
        ensure!(
            removal_epoch > predecessor.configuration_epoch
                || (removal_epoch == predecessor.configuration_epoch
                    && predecessor.placement.identity.instance == 2),
            "missing removal epoch"
        );
        let mut replacement = predecessor.placement.clone();
        replacement.address.set_ip(ip);
        ensure!(
            survivors.iter().all(|node| *node.address.ip() != ip),
            "replacement reused a survivor address"
        );
        replacement.identity.instance = replacement
            .identity
            .instance
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("Node incarnation exhausted"))?;
        let identity = next_replica_identity(
            survivors
                .iter()
                .chain([&predecessor.placement])
                .map(|node| (node.replica_id, node.replica_instance)),
        )?;
        replacement.replica_id = identity.replica_id;
        replacement.replica_instance = identity.replica_instance;
        replacement.validate().map_err(anyhow::Error::msg)?;
        Ok(Self {
            predecessor,
            removal_epoch,
            survivors,
            replacement,
        })
    }

    pub fn validate(&self, deployment: &str, partition: &str) -> Result<()> {
        self.validate_for(deployment, partition, false)
    }

    pub fn validate_for(
        &self,
        deployment: &str,
        partition: &str,
        retry_failed_idle: bool,
    ) -> Result<()> {
        ensure!(
            (retry_failed_idle || self.removal_epoch > self.predecessor.configuration_epoch)
                && self.predecessor.deployment == deployment
                && self.predecessor.partition == partition
                && *self
                    == Self::allocate(
                        self.predecessor.clone(),
                        self.removal_epoch,
                        self.survivors.clone(),
                        *self.replacement.address.ip()
                    )?,
            "foreign or changed pair assignment"
        );
        Ok(())
    }
}

fn read_event<T: DeserializeOwned>(input: &mut impl BufRead) -> Result<Option<T>> {
    let mut bytes = Vec::new();
    if input.take(4097).read_until(b'\n', &mut bytes)? == 0 {
        return Ok(None);
    }
    ensure!(
        bytes.len() <= 4096 && bytes.ends_with(b"\n"),
        "invalid pair event frame"
    );
    Ok(Some(serde_json::from_slice(&bytes)?))
}

/// Dedicated stdin pipe owned by the standalone Linux supervisor.
pub fn pair_events<T: DeserializeOwned + Send + 'static>() -> Result<mpsc::Receiver<Result<T>>> {
    let (sender, events) = mpsc::channel(1);
    std::thread::Builder::new()
        .name("pair-events".into())
        .spawn(move || {
            let mut input = std::io::stdin().lock();
            while let Some(event) = read_event(&mut input).transpose() {
                if sender.blocking_send(event).is_err() {
                    break;
                }
            }
        })?;
    Ok(events)
}
