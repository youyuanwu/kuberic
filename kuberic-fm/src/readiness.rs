//! Volatile host coordination on the native listener. A bound build target
//! identifies its attachment state before the ordinary generation barrier.
use anyhow::{ensure, Context, Result};
use std::future::Future;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
};
use uuid::Uuid;

use crate::{redirect::Vote, Config, Placement, Recovery};

const INVENTORY: u8 = 1;
const CONSUMED: u8 = 2;
const ATTACHMENT: u8 = 3;
const ATTACHED: u8 = 1;
const AWAITING_REPLY: u8 = 2;

pub struct RecoveryScope {
    config: Config,
    redirect: Option<Box<Recovery>>,
    grants: Vec<Vec<u8>>,
}

impl RecoveryScope {
    pub fn new(
        config: &Config,
        recovery: &Recovery,
        resource: &str,
        holder: &str,
        pods: &[&str],
    ) -> Result<Self> {
        recovery.validate(config)?;
        ensure!(
            !resource.is_empty()
                && !holder.is_empty()
                && pods.len() == config.nodes.len()
                && pods
                    .iter()
                    .enumerate()
                    .all(|(i, uid)| !uid.is_empty() && !pods[..i].contains(uid)),
            "incomplete recovery grant"
        );
        let mut grants = Vec::new();
        for index in 0..config.nodes.len() {
            // Compare locally derived bytes, never deserialize a remote assignment.
            let grant = serde_json::to_vec(&(
                "kuberic-readiness-v2",
                resource,
                holder,
                pods,
                index,
                &config.deployment,
                &config.partition,
                &config.fm,
                &config.nodes,
                recovery,
            ))?;
            ensure!(grant.len() <= 65536, "oversized recovery grant");
            grants.push(grant);
        }
        Ok(Self {
            config: config.clone(),
            redirect: recovery.redirected().then(|| Box::new(recovery.clone())),
            grants,
        })
    }

    pub async fn connect(&self, local: &Placement) -> Result<Readiness> {
        let index = self
            .config
            .nodes
            .iter()
            .position(|p| p == local)
            .context("foreign readiness placement")?;
        let socket = TcpSocket::new_v4()?;
        socket.bind((*local.address.ip(), 0).into())?;
        let stream = socket.connect(self.config.fm.address.into()).await?;
        Ok(Readiness {
            stream,
            grant: self.grants[index].clone(),
            vote: None,
        })
    }

    pub async fn connect_inventory(
        &self,
        local: &Placement,
        snapshot: &fube_ra::entity::Snapshot,
    ) -> Result<Readiness> {
        let vote = self
            .redirect
            .as_ref()
            .map(|recovery| recovery.redirect_vote(&self.config, local, snapshot))
            .transpose()?;
        let mut channel = self.connect(local).await?;
        channel.vote = vote;
        Ok(channel)
    }

    pub(crate) async fn attachment(
        &self,
        index: usize,
        stream: TcpStream,
    ) -> Result<Option<Barrier>> {
        let mut barrier = Barrier {
            channels: vec![Readiness {
                stream,
                grant: self.grants[index].clone(),
                vote: None,
            }],
        };
        barrier.check(ATTACHMENT).await?;
        let stream = &mut barrier.channels[0].stream;
        match stream.read_u8().await? {
            ATTACHED => {
                stream.write_u8(ATTACHED).await?;
                Ok(None)
            }
            AWAITING_REPLY => Ok(Some(barrier)),
            _ => anyhow::bail!("invalid replacement attachment evidence"),
        }
    }

    pub(crate) async fn collect(
        self,
        listener: &TcpListener,
        links: &[Option<fube_node::control::wire::Link>],
    ) -> Result<Barrier> {
        let mut channels: Vec<Option<TcpStream>> = (0..links.len()).map(|_| None).collect();
        for _ in links.iter().flatten() {
            let (stream, source) = listener.accept().await?;
            let index = self
                .config
                .nodes
                .iter()
                .position(|p| source.ip() == *p.address.ip())
                .context("foreign readiness source")?;
            ensure!(
                links[index].is_some() && channels[index].is_none(),
                "retired or duplicate readiness participant"
            );
            channels[index] = Some(stream);
        }
        let mut barrier = Barrier {
            channels: channels
                .into_iter()
                .zip(self.grants)
                .filter_map(|(stream, grant)| {
                    stream.map(|stream| Readiness {
                        stream,
                        grant,
                        vote: None,
                    })
                })
                .collect(),
        };
        barrier.check(INVENTORY).await?;
        Ok(barrier)
    }
}

pub struct Readiness {
    stream: TcpStream,
    grant: Vec<u8>,
    vote: Option<Vote>,
}

impl Readiness {
    async fn answer(
        &mut self,
        phase: u8,
        check: impl Future<Output = Result<(), String>>,
    ) -> Result<()> {
        let mut challenge = [0; 17];
        self.stream.read_exact(&mut challenge).await?;
        ensure!(challenge[0] == phase, "unexpected recovery readiness phase");
        check.await.map_err(anyhow::Error::msg)?;
        self.stream.write_all(&challenge).await?;
        if phase != CONSUMED {
            self.stream.write_u32(self.grant.len() as u32).await?;
            self.stream.write_all(&self.grant).await?;
            if phase == INVENTORY {
                let vote = serde_json::to_vec(&self.vote)?;
                self.stream.write_u16(vote.len().try_into()?).await?;
                self.stream.write_all(&vote).await?;
            }
        } else {
            self.stream.shutdown().await?;
        }
        Ok(())
    }

    pub async fn attached(mut self, check: impl Future<Output = Result<(), String>>) -> Result<()> {
        self.answer(ATTACHMENT, check).await?;
        self.stream.write_u8(ATTACHED).await?;
        ensure!(
            self.stream.read_u8().await? == ATTACHED,
            "attachment not confirmed"
        );
        Ok(())
    }

    /// Only a still-unattached host may wait here. The FM releases this
    /// connection after both voters have confirmed their inventories.
    pub async fn awaiting_reply(
        mut self,
        check: impl Future<Output = Result<(), String>>,
        release: impl Future<Output = Result<(), String>>,
    ) -> Result<()> {
        self.answer(ATTACHMENT, check).await?;
        self.stream.write_u8(AWAITING_REPLY).await?;
        self.consumed(release).await
    }

    pub async fn inventory(
        &mut self,
        check: impl Future<Output = Result<(), String>>,
    ) -> Result<()> {
        self.answer(INVENTORY, check).await
    }

    pub async fn consumed(mut self, check: impl Future<Output = Result<(), String>>) -> Result<()> {
        self.answer(CONSUMED, check).await
    }
}

pub(crate) struct Barrier {
    channels: Vec<Readiness>,
}

impl Barrier {
    pub(crate) fn votes(&self) -> Vec<Option<Vote>> {
        self.channels.iter().map(|c| c.vote).collect()
    }

    async fn check(&mut self, phase: u8) -> Result<()> {
        let step = match phase {
            INVENTORY => "inventory",
            ATTACHMENT => "replacement attachment",
            _ => "LFUM consumption",
        };
        for channel in &mut self.channels {
            let mut challenge = [phase; 17];
            challenge[1..].copy_from_slice(Uuid::new_v4().as_bytes());
            let stream = &mut channel.stream;
            let peer = stream.peer_addr()?.ip();
            stream
                .write_all(&challenge)
                .await
                .with_context(|| format!("sending {step} challenge to {peer}"))?;
            let mut answer = [0; 17];
            stream
                .read_exact(&mut answer)
                .await
                .with_context(|| format!("missing {step} confirmation from {peer}"))?;
            ensure!(challenge == answer, "stale or duplicate recovery readiness");
            if phase != CONSUMED {
                ensure!(
                    stream
                        .read_u32()
                        .await
                        .with_context(|| format!("missing recovery grant size from {peer}"))?
                        as usize
                        == channel.grant.len(),
                    "wrong recovery grant size"
                );
                let mut received = vec![0; channel.grant.len()];
                stream
                    .read_exact(&mut received)
                    .await
                    .with_context(|| format!("incomplete recovery grant from {peer}"))?;
                ensure!(received == channel.grant, "foreign recovery grant");
                if phase == INVENTORY {
                    let size = stream.read_u16().await? as usize;
                    ensure!(size <= 256, "oversized redirect evidence");
                    let mut vote = vec![0; size];
                    stream.read_exact(&mut vote).await?;
                    channel.vote = serde_json::from_slice(&vote)?;
                }
            } else {
                ensure!(
                    stream.read(&mut [0]).await? == 0,
                    "duplicate LFUM confirmation"
                );
            }
        }
        Ok(())
    }

    pub async fn consumed(mut self) -> Result<()> {
        self.check(CONSUMED).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn channel() -> (Barrier, Readiness) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let grant = b"current".to_vec();
        let server = Readiness {
            stream: listener.accept().await.unwrap().0,
            grant: grant.clone(),
            vote: None,
        };
        (
            Barrier {
                channels: vec![server],
            },
            Readiness {
                stream,
                grant,
                vote: None,
            },
        )
    }

    #[tokio::test]
    async fn changed_grant_or_failed_parent_read_cannot_release_inventory() {
        let (mut fm, mut participant) = channel().await;
        participant.grant = b"retired".to_vec();
        let (result, _) =
            tokio::join!(fm.check(INVENTORY), participant.inventory(async { Ok(()) }));
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("foreign recovery grant"));

        let (mut fm, mut participant) = channel().await;
        let (result, refused) = tokio::join!(fm.check(INVENTORY), async move {
            participant
                .inventory(async { Err("owner changed".into()) })
                .await
        });
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains("missing inventory confirmation from 127.0.0.1"),
            "{error}"
        );
        assert_eq!(refused.unwrap_err().to_string(), "owner changed");
    }

    #[tokio::test]
    async fn unattached_replacement_must_match_the_grant_at_both_checks() {
        let (mut fm, mut replacement) = channel().await;
        replacement.grant[0] ^= 1;
        let (result, _) = tokio::join!(
            async move { fm.check(ATTACHMENT).await },
            replacement.awaiting_reply(async { Ok(()) }, async { Ok(()) })
        );
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("foreign recovery grant"));

        let (mut fm, replacement) = channel().await;
        let (result, refused) = tokio::join!(
            async move {
                fm.check(ATTACHMENT).await?;
                assert_eq!(fm.channels[0].stream.read_u8().await?, AWAITING_REPLY);
                fm.consumed().await
            },
            replacement.awaiting_reply(async { Ok(()) }, async { Err("owner changed".into()) })
        );
        assert!(result.is_err());
        assert_eq!(refused.unwrap_err().to_string(), "owner changed");
    }

    #[tokio::test]
    async fn a_previous_challenge_cannot_confirm_a_new_upload() {
        let (fm, mut participant) = channel().await;
        let (result, _) = tokio::join!(fm.consumed(), async {
            let mut challenge = [0; 17];
            participant.stream.read_exact(&mut challenge).await.unwrap();
            challenge[1] ^= 1;
            participant.stream.write_all(&challenge).await.unwrap();
            participant.stream.shutdown().await.unwrap();
        });
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("stale or duplicate"));
    }

    #[tokio::test]
    async fn duplicate_confirmation_is_not_another_participants_vote() {
        let (fm, mut participant) = channel().await;
        let (result, _) = tokio::join!(fm.consumed(), async {
            let mut challenge = [0; 17];
            participant.stream.read_exact(&mut challenge).await.unwrap();
            participant
                .stream
                .write_all(&challenge.repeat(2))
                .await
                .unwrap();
            participant.stream.shutdown().await.unwrap();
        });
        assert!(result.unwrap_err().to_string().contains("duplicate LFUM"));
    }
}
