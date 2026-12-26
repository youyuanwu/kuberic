//! Stable membership or the first completed Secondary removal. Never complete pending
//! work from inventory or run fresh bootstrap on a surviving Node.
use anyhow::{ensure, Context, Result};
use fube_node::control::wire::{self, Link, NodeClient, NodeRequest};
use fube_ra::protocol::*;
use fubst::serde::ObjectArray;
use tokio::net::TcpListener;

use crate::{CompletedConfiguration, Config, Lifetime, PairTermination, State};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovedSecondary {
    pub termination: PairTermination,
    pub replication_endpoint: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovery {
    pub completed: CompletedConfiguration,
    pub names: Vec<String>,
    pub removed: Option<RemovedSecondary>,
}

impl Recovery {
    pub fn validate(&self, config: &Config) -> Result<()> {
        self.layout(config).map(|_| ())
    }

    fn layout(&self, config: &Config) -> Result<(usize, Option<usize>)> {
        config.validate()?;
        ensure!(
            config.schema_version == Lifetime::DisposablePair as u32
                && self.names.len() == 3
                && self.completed.members.len() == 3 - usize::from(self.removed.is_some())
                && config.nodes.iter().all(|node| self
                    .removed
                    .as_ref()
                    .is_some_and(|r| r.termination.placement == *node)
                    || self
                        .completed
                        .members
                        .get(&node.identity.id)
                        .is_some_and(|member| member.replica_id == node.replica_id
                            && member.replica_instance == node.replica_instance)),
            "recovery requires the exact surviving pairs"
        );
        let original = config.primary_index()?;
        let mut primary = original;
        let mut replacement = None;
        let mut epoch = 0x1_0000_0002;
        if let Some(removed) = &self.removed {
            let receipt = &removed.termination;
            ensure!(
                receipt.deployment == config.deployment
                    && receipt.partition == config.partition
                    && receipt.configuration_epoch == epoch
                    && receipt.host_pid > 1
                    && receipt.application_pid > 1
                    && receipt.host_pid != receipt.application_pid
                    && !removed.replication_endpoint.is_empty()
                    && receipt.placement.identity.id != config.primary_node_id
                    && config.nodes.contains(&receipt.placement)
                    && !self
                        .completed
                        .members
                        .contains_key(&receipt.placement.identity.id),
                "invalid completed Secondary removal"
            );
            epoch += 1;
        }
        for (index, node) in config.nodes.iter().enumerate() {
            if node.identity.instance == 1 && node.replica_instance == 1 {
                continue;
            }
            ensure!(
                self.removed.is_none()
                    && replacement.is_none()
                    && node.identity.instance == 2
                    && node.replica_instance == node.replica_id
                    && node.replica_id > 1
                    && config
                        .nodes
                        .iter()
                        .all(|other| other.replica_id <= node.replica_id),
                "recovery supports only the first completed pair replacement"
            );
            replacement = Some(index);
            if index == original {
                primary = if original == 0 { 1 } else { 0 };
                epoch += 0x1_0000_0002;
            } else {
                epoch += 2;
            }
        }
        ensure!(
            self.completed.configuration_epoch == epoch
                && self.completed.primary_node_id == config.nodes[primary].identity.id,
            "unexpected admission epoch or Primary"
        );
        Ok((primary, replacement))
    }

    /// The primary must also compare this request to its retained, completed
    /// RA request before admitting replay. LFUM deliberately omits LSNs.
    pub fn replay(&self, config: &Config, members: &[Replica]) -> Result<DoReconfiguration> {
        let (primary, replacement) = self.layout(config)?;
        let service = config.service.native();
        let partition = config.partition_id()?;
        let unit = FailoverUnit {
            id: partition.clone(),
            consistency: ConsistencyUnit {
                id: partition,
                ..Default::default()
            },
            current: Epoch {
                data_loss: 1,
                configuration: self.completed.configuration_epoch,
            },
            previous: Epoch {
                data_loss: 1,
                configuration: self.completed.configuration_epoch - 1,
            },
            target: 3,
            minimum: 2,
        };
        ensure!(
            members.len() == self.completed.members.len(),
            "incomplete stable inventory"
        );
        let mut replicas = Vec::new();
        for index in std::iter::once(primary)
            .chain((0..3).filter(|i| *i != primary && Some(*i) != replacement))
            .chain(replacement)
        {
            let placement = &config.nodes[index];
            let identity = placement.identity.native().map_err(anyhow::Error::msg)?;
            if let Some(removed) = self
                .removed
                .as_ref()
                .filter(|r| r.termination.placement == *placement)
            {
                // Stable LFUM omits the dropped Secondary. Only the Primary's
                // retained request can authorize replay of this description.
                replicas.push(Replica {
                    node: identity,
                    id: placement.replica_id,
                    instance: placement.replica_instance,
                    previous_role: NativeReplicaRole::Secondary,
                    state: NativeReplicaState::Dropped,
                    up: false,
                    version: service.version.clone(),
                    replication_endpoint: removed.replication_endpoint.clone(),
                    ..Replica::default()
                });
                continue;
            }
            let mut replica = members
                .iter()
                .find(|r| r.node == identity)
                .context("inventory omitted exact Node incarnation")?
                .clone();
            ensure!(
                replica.id == placement.replica_id
                    && replica.instance == placement.replica_instance
                    && replica.up
                    && replica.state == NativeReplicaState::Ready
                    && replica.version == service.version
                    && replica.previous_role == NativeReplicaRole::None
                    && !replica.replication_endpoint.is_empty()
                    && replica.first_lsn == -1
                    && replica.last_lsn == -1
                    && if index == primary {
                        replica.current_role == NativeReplicaRole::Primary
                            && !replica.service_endpoint.is_empty()
                    } else {
                        replica.current_role == NativeReplicaRole::Secondary
                            && replica.service_endpoint.is_empty()
                    },
                "inventory does not describe the exact stable replica at slot {index}"
            );
            replica.previous_role = if index == primary {
                NativeReplicaRole::Primary
            } else if self.removed.is_some()
                || (replacement.is_some() && replacement != Some(index))
            {
                NativeReplicaRole::Secondary
            } else {
                NativeReplicaRole::Idle
            };
            replicas.push(replica);
        }
        Ok(DoReconfiguration {
            configuration: Configuration {
                service,
                unit,
                replicas: ObjectArray(replicas),
            },
            phase0_duration: i64::MAX,
        })
    }

    fn inventory(
        &self,
        config: &Config,
        index: usize,
        body: &LfumUpload,
    ) -> Result<DoReconfiguration> {
        let expected = NodeUp::fresh_stateless(
            self.names[index].clone(),
            Lifetime::DisposablePair.node_type().into(),
            config.nodes[index].address.into(),
            FabricVersionInstance::native_default(),
        )?;
        ensure!(
            body.generation == config.generation()?.number
                && body.node == expected.node
                && body.any_replica_found
                && body.units.0.len() == 1,
            "unexpected recovery Node or generation at slot {index}"
        );
        let info = &body.units.0[0];
        let members: Vec<_> = info
            .replicas
            .0
            .iter()
            .map(|r| r.description.clone())
            .collect();
        let replay = self.replay(config, &members)?;
        let mut stable = replay.configuration.unit.clone();
        stable.previous = Epoch::default();
        ensure!(
            !info.local_deleted
                && info.service == replay.configuration.service
                && info.unit == stable
                && info.intermediate == Epoch::default()
                && info.report_from_primary
                    == (config.nodes[index].identity.id == self.completed.primary_node_id)
                && info
                    .replicas
                    .0
                    .iter()
                    .all(|r| r.intermediate_role == NativeReplicaRole::None),
            "incomplete or conflicting native configuration at slot {index}"
        );
        Ok(replay)
    }

    pub(crate) async fn negotiate(
        &self,
        config: &Config,
        listener: &TcpListener,
        links: &mut [Option<Link>],
        state: &mut State,
    ) -> Result<()> {
        let (primary_index, _) = self.layout(config)?;
        let generation = config.generation()?;
        let mut descriptions = vec![None; 3];
        let mut replay = None;
        for _ in 0..self.completed.members.len() {
            let (stream, source) = listener.accept().await?;
            let index = config
                .nodes
                .iter()
                .position(|p| source.ip() == *p.address.ip())
                .context("foreign recovery source")?;
            ensure!(
                self.completed
                    .members
                    .contains_key(&config.nodes[index].identity.id)
                    && links[index].is_none(),
                "retired or duplicate recovery channel"
            );
            let channel = wire::accept(stream, wire::Role::Fm, wire::deadline())
                .await
                .map_err(anyhow::Error::msg)?;
            let link = links[index].insert(
                Link::new(
                    channel,
                    config.fm.identity.native().map_err(anyhow::Error::msg)?,
                    config.nodes[index]
                        .identity
                        .native()
                        .map_err(anyhow::Error::msg)?,
                    generation.clone(),
                )
                .map_err(anyhow::Error::msg)?,
            );
            confirm_generation(link, &generation).await?;
            let update = NodeRequest::generation_update(&GenerationUpdate::default(), &generation)
                .map_err(anyhow::Error::msg)?;
            NodeClient::new(link)
                .map_err(anyhow::Error::msg)?
                .send(update)
                .await
                .map_err(anyhow::Error::msg)?;
            let upload = link
                .receive(wire::deadline())
                .await
                .map_err(anyhow::Error::msg)?
                .context("LFUM upload deadline")?;
            let (body, reply) = upload
                .reply
                .context("missing correlated LFUM upload")?
                .prepare_lfum_upload(link)
                .await
                .map_err(anyhow::Error::msg)?;
            let request = self.inventory(config, index, &body)?;
            ensure!(
                replay.as_ref().is_none_or(|old| old == &request),
                "survivor LFUM views disagree"
            );
            replay = Some(request);
            descriptions[index] = Some(body.node);
            ensure!(
                reply
                    .send((), generation.clone())
                    .await
                    .map_err(anyhow::Error::msg)?
                    == wire::ReplyOutcome::HandedOff,
                "LFUM upload retired before acknowledgement"
            );
            // The host holds this probe until its RA has consumed the LFUM ACK.
            confirm_generation(link, &generation).await?;
        }
        let request = replay.context("missing recovery inventory")?;
        let primary = links[primary_index].as_ref().context("missing Primary")?;
        primary
            .send(do_reconfiguration_message(&request, &generation)?)
            .await
            .map_err(anyhow::Error::msg)?;
        let incoming = primary
            .receive(wire::deadline())
            .await
            .map_err(anyhow::Error::msg)?
            .context("configuration replay deadline")?;
        ensure!(
            incoming.reply.is_none() && links.iter().flatten().all(Link::is_live),
            "lost a survivor before replay"
        );
        state.restore_configuration(self, descriptions, request, &incoming.message)
    }
}

async fn confirm_generation(link: &Link, header: &GenerationHeader) -> Result<()> {
    let reply = link
        .generation_proposal(header)
        .await
        .map_err(anyhow::Error::msg)?;
    ensure!(
        reply.error == 0 && reply.proposed == header.number && reply.current == header.number,
        "Node refused the exact recovery generation"
    );
    Ok(())
}
