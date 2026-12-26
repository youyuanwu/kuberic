//! Never complete pending work from inventory or run fresh bootstrap on a survivor.
use anyhow::{ensure, Context, Result};
use fube_node::control::wire::{self, Link, NodeClient, NodeRequest};
use fube_ra::protocol::*;
use fubst::serde::ObjectArray;
use tokio::net::TcpListener;

use crate::{
    AcceptedIntent, AuthorityProjection, CompletedConfiguration, Config, Lifetime, PairTermination,
    State,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovedPair {
    pub termination: PairTermination,
    pub replication_endpoint: String,
    pub service_endpoint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovery {
    /// Required replay result, not authority to publish it.
    pub expected: CompletedConfiguration,
    pub names: Vec<String>,
    pub removed: Option<RemovedPair>,
    pub pending_admission: Option<Box<AuthorityProjection>>,
}

#[derive(PartialEq)]
pub(crate) struct Replay {
    pub request: DoReconfiguration,
    pub expected: ConfigurationReply,
}

impl Recovery {
    pub fn primary_removed(&self) -> bool {
        self.removed
            .as_ref()
            .is_some_and(|r| r.service_endpoint.is_some())
    }

    pub fn validate(&self, config: &Config) -> Result<()> {
        self.layout(config).map(|_| ())
    }

    fn layout(&self, config: &Config) -> Result<(usize, Option<usize>)> {
        config.validate()?;
        ensure!(
            config.schema_version == Lifetime::DisposablePair as u32
                && self.names.len() == 3
                && self.expected.members.len() == 3 - usize::from(self.removed.is_some())
                && config.nodes.iter().all(|node| self
                    .removed
                    .as_ref()
                    .is_some_and(|r| r.termination.placement == *node)
                    || self
                        .expected
                        .members
                        .get(&node.identity.id)
                        .is_some_and(|member| member.replica_id == node.replica_id
                            && member.replica_instance == node.replica_instance)),
            "recovery requires the exact surviving pairs"
        );
        let original = config.primary_index()?;
        let mut replacement = None;
        let initial_epoch = 0x1_0000_0002;
        if let Some(removed) = &self.removed {
            let receipt = &removed.termination;
            let failover = receipt.placement == config.nodes[original];
            ensure!(
                receipt.deployment == config.deployment
                    && receipt.partition == config.partition
                    && receipt.configuration_epoch == initial_epoch
                    && receipt.host_pid > 1
                    && receipt.application_pid > 1
                    && receipt.host_pid != receipt.application_pid
                    && !removed.replication_endpoint.is_empty()
                    && removed.service_endpoint.is_some() == failover
                    && removed
                        .service_endpoint
                        .as_ref()
                        .is_none_or(|e| !e.is_empty())
                    && config.nodes.contains(&receipt.placement)
                    && !self
                        .expected
                        .members
                        .contains_key(&receipt.placement.identity.id),
                "invalid completed pair removal"
            );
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
        }
        let (primary, mut epoch) = if self.primary_removed() || replacement == Some(original) {
            // Only the first candidate is replayable; never infer a redirection.
            let candidate = (0..3)
                .find(|i| *i != original)
                .context("missing failover candidate")?;
            (candidate, initial_epoch + 0x1_0000_0001)
        } else if self.removed.is_some() || replacement.is_some() {
            (original, initial_epoch + 1)
        } else {
            (original, initial_epoch)
        };
        if replacement.is_some() {
            epoch += 1;
        }
        ensure!(
            self.expected.configuration_epoch == epoch
                && self.expected.primary_node_id == config.nodes[primary].identity.id,
            "unexpected completed epoch or Primary"
        );
        if let Some(before) = &self.pending_admission {
            let index = replacement.context("pending admission has no bound replacement")?;
            let repair = before.repair.as_ref().context("missing repair intent")?;
            let mut baseline = self.expected.clone();
            baseline.configuration_epoch -= 1;
            let fresh = baseline
                .members
                .remove(&repair.node_id)
                .context("missing successor")?;
            ensure!(
                before.completed.as_ref() == Some(&baseline)
                    && before.accepted
                        == Some(AcceptedIntent::AdmitRepair {
                            configuration_epoch: epoch
                        })
                    && repair.node_id == config.nodes[index].identity.id
                    && repair.successor.as_ref() == Some(&fresh)
                    && repair.predecessor.configuration_epoch == initial_epoch
                    && repair.predecessor.identity.replica_instance == 1
                    && !repair.predecessor_deleted,
                "replay changed the committed baseline, admission or successor"
            );
        }
        Ok((primary, replacement))
    }

    /// The primary must also compare this request to its retained, completed
    /// RA request before admitting replay. LFUM deliberately omits LSNs.
    pub fn replay(&self, config: &Config, members: &[Replica]) -> Result<DoReconfiguration> {
        Ok(self.reconstruct(config, members)?.request)
    }

    fn reconstruct(&self, config: &Config, members: &[Replica]) -> Result<Replay> {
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
                configuration: self.expected.configuration_epoch,
            },
            previous: Epoch {
                data_loss: 1,
                configuration: self
                    .removed
                    .as_ref()
                    .map_or(self.expected.configuration_epoch - 1, |removed| {
                        removed.termination.configuration_epoch
                    }),
            },
            target: 3,
            minimum: 2,
        };
        ensure!(
            members.len() == self.expected.members.len(),
            "incomplete stable inventory"
        );
        let mut replicas = Vec::new();
        let mut stable = Vec::new();
        // Loss intent retains the old admission order, even after promotion.
        let first = if self.primary_removed() {
            config.primary_index()?
        } else {
            primary
        };
        for index in std::iter::once(first)
            .chain((0..3).filter(|i| *i != first && Some(*i) != replacement))
            .chain(replacement)
        {
            let placement = &config.nodes[index];
            let identity = placement.identity.native().map_err(anyhow::Error::msg)?;
            if let Some(removed) = self
                .removed
                .as_ref()
                .filter(|r| r.termination.placement == *placement)
            {
                // Stable LFUM omits the dropped replica. Only the Primary's
                // retained request can authorize replay of this description.
                replicas.push(Replica {
                    node: identity,
                    id: placement.replica_id,
                    instance: placement.replica_instance,
                    previous_role: if self.primary_removed() {
                        NativeReplicaRole::Primary
                    } else {
                        NativeReplicaRole::Secondary
                    },
                    state: NativeReplicaState::Dropped,
                    up: false,
                    version: service.version.clone(),
                    replication_endpoint: removed.replication_endpoint.clone(),
                    service_endpoint: removed.service_endpoint.clone().unwrap_or_default(),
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
            stable.push(replica.clone());
            replica.previous_role = if self.primary_removed() {
                // The promoted endpoint was an election result, not an input.
                replica.service_endpoint.clear();
                NativeReplicaRole::Secondary
            } else if index == primary {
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
        let mut expected_unit = unit.clone();
        expected_unit.previous = Epoch::default();
        Ok(Replay {
            expected: ConfigurationReply {
                unit: expected_unit,
                replicas: ObjectArray(stable),
                error: 0,
            },
            request: DoReconfiguration {
                configuration: Configuration {
                    service,
                    unit,
                    replicas: ObjectArray(replicas),
                },
                phase0_duration: i64::MAX,
            },
        })
    }

    fn inventory(&self, config: &Config, index: usize, body: &LfumUpload) -> Result<Replay> {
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
        let replay = self.reconstruct(config, &members)?;
        ensure!(
            !info.local_deleted
                && info.service == replay.request.configuration.service
                && info.unit == replay.expected.unit
                && info.intermediate == Epoch::default()
                && info.report_from_primary
                    == (config.nodes[index].identity.id == self.expected.primary_node_id)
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
        state: &State,
    ) -> Result<State> {
        let (primary_index, _) = self.layout(config)?;
        let generation = config.generation()?;
        let mut descriptions = vec![None; 3];
        let mut replay = None;
        for _ in 0..self.expected.members.len() {
            let (stream, source) = listener.accept().await?;
            let index = config
                .nodes
                .iter()
                .position(|p| source.ip() == *p.address.ip())
                .context("foreign recovery source")?;
            ensure!(
                self.expected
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
        let replay = replay.context("missing recovery inventory")?;
        let primary = links[primary_index].as_ref().context("missing Primary")?;
        primary
            .send(do_reconfiguration_message(&replay.request, &generation)?)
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
        state.restored_configuration(self, descriptions, replay, &incoming.message)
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
