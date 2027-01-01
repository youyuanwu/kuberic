//! Never complete pending work from inventory or run fresh bootstrap on a survivor.
use anyhow::{ensure, Context, Result};
use fube_node::control::wire::{self, Link, NodeClient, NodeRequest};
use fube_ra::protocol::*;
use fubst::serde::ObjectArray;
use tokio::net::TcpListener;

use crate::{
    operations::{Command, Delivery, Evidence},
    AcceptedIntent, AuthorityProjection, CompletedConfiguration, Config, Lifetime, PairReplacement,
    PairTermination, State,
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct RemovedPair {
    pub termination: PairTermination,
    pub replication_endpoint: String,
    pub service_endpoint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Recovery {
    /// Required replay result, not authority to publish it.
    pub expected: CompletedConfiguration,
    pub names: Vec<String>,
    pub removed: Option<RemovedPair>,
    pub pending_removal: Option<Box<AuthorityProjection>>,
    pub pending_build: Option<Box<PairReplacement>>,
    pub pending_admission: Option<Box<AuthorityProjection>>,
}

#[derive(PartialEq)]
pub(crate) struct Replay {
    pub request: DoReconfiguration,
    pub expected: ConfigurationReply,
}

pub(crate) struct BuildReplay {
    pub request: AddReplica,
    pub expected: AddReplicaReply,
    pub baseline: ConfigurationReply,
    pub node: usize,
}

impl Recovery {
    pub fn repairing(&self) -> bool {
        self.removed.is_some() || self.pending_build.is_some() || self.pending_admission.is_some()
    }

    pub fn primary_removed(&self) -> bool {
        self.removed
            .as_ref()
            .is_some_and(|r| r.service_endpoint.is_some())
    }

    pub fn validate(&self, config: &Config) -> Result<()> {
        self.layout(config).map(|_| ())
    }

    fn admitted_primary(
        &self,
        config: &Config,
        original: usize,
        latest: usize,
        allocations: i64,
    ) -> Result<usize> {
        let primary = config
            .nodes
            .iter()
            .position(|node| node.identity.id == self.expected.primary_node_id)
            .context("missing committed Primary")?;
        // Removal and admission each advance the low word. Only the first
        // repair of a slot can consume an extra identity without an epoch.
        let epoch = self.expected.configuration_epoch;
        let changes = (epoch & 0xffff_ffff) - 2;
        let repairs = changes / 2;
        let promotions = (epoch >> 32) - 1;
        let retry_slots = config
            .nodes
            .iter()
            .filter(|node| config.retry_failed_idle && node.identity.instance >= 3)
            .count();
        ensure!(
            changes > 0
                && changes % 2 == 0
                && repairs <= allocations
                && allocations - repairs <= i64::try_from(retry_slots)?
                && (0..=repairs).contains(&promotions),
            "completed epoch contradicts replacement history"
        );
        // Without redirection the first surviving slot wins. Subsequent
        // Primary losses alternate between slots zero and one.
        let first = usize::from(original == 0);
        let candidate = match promotions {
            0 => original,
            n if n % 2 == 1 => first,
            _ => 1 - first,
        };
        ensure!(
            primary != latest
                && primary == candidate
                && (promotions == 0) == (config.nodes[original].identity.instance == 1),
            "completed Primary contradicts replacement history"
        );
        Ok(primary)
    }

    fn layout(&self, config: &Config) -> Result<(usize, Option<usize>)> {
        config.validate()?;
        ensure!(
            self.pending_removal.is_none()
                || (self.removed.is_some()
                    && self.pending_build.is_none()
                    && self.pending_admission.is_none()),
            "a pending loss requires a retained predecessor and no replacement"
        );
        ensure!(
            config.schema_version == Lifetime::DisposablePair as u32
                && self.names.len() == 3
                && self.expected.members.len()
                    == 3 - usize::from(self.removed.is_some() || self.pending_build.is_some())
                && config.nodes.iter().all(|node| self
                    .removed
                    .as_ref()
                    .is_some_and(|r| r.termination.placement == *node)
                    || self
                        .pending_build
                        .as_ref()
                        .is_some_and(|p| p.replacement == *node)
                    || self
                        .expected
                        .members
                        .get(&node.identity.id)
                        .is_some_and(|member| member.replica_id == node.replica_id
                            && member.replica_instance == node.replica_instance)),
            "recovery requires the exact surviving pairs"
        );
        let original = config.primary_index()?;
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
                "invalid pair removal"
            );
            if let Some(before) = &self.pending_removal {
                let repair = before.repair.as_ref().context("missing loss predecessor")?;
                let mut baseline = self.expected.clone();
                baseline.configuration_epoch = initial_epoch;
                baseline
                    .primary_node_id
                    .clone_from(&config.nodes[original].identity.id);
                baseline
                    .members
                    .insert(repair.node_id.clone(), repair.predecessor.identity.clone());
                ensure!(
                    before.completed.as_ref() == Some(&baseline)
                        && before.accepted
                            == Some(AcceptedIntent::Loss {
                                configuration_epoch: self.expected.configuration_epoch,
                                candidate_node_id: failover
                                    .then(|| self.expected.primary_node_id.clone()),
                            })
                        && repair.node_id == receipt.placement.identity.id
                        && repair.predecessor.configuration_epoch == initial_epoch
                        && repair.predecessor.identity.replica_id == receipt.placement.replica_id
                        && repair.predecessor.identity.replica_instance
                            == receipt.placement.replica_instance
                        && !repair.predecessor_deleted
                        && repair.successor.is_none(),
                    "replay changed the original membership, candidate or loss intent"
                );
            }
        }
        let mut replacement = None;
        let mut allocations = 0_i64;
        for (index, node) in config.nodes.iter().enumerate() {
            if node.identity.instance == 1 {
                ensure!(
                    node.replica_instance == 1,
                    "changed original replica instance"
                );
                continue;
            }
            ensure!(
                node.identity.instance > 1
                    && node.replica_instance == node.replica_id
                    && node.replica_id > 1,
                "invalid replacement identity"
            );
            allocations = allocations
                .checked_add(i64::try_from(node.identity.instance - 1)?)
                .context("replacement count overflow")?;
            if replacement.is_none_or(|i: usize| node.replica_id > config.nodes[i].replica_id) {
                replacement = Some(index);
            }
        }
        if let Some(latest) = replacement {
            ensure!(
                config
                    .nodes
                    .iter()
                    .all(|node| node.replica_id <= config.nodes[latest].replica_id),
                "replacement is not the newest replica"
            );
            if !self.repairing() {
                // Earlier replacements are now ordinary voters. Only the
                // highest issued ID was an Idle in the last admission.
                let primary = self.admitted_primary(config, original, latest, allocations)?;
                return Ok((primary, replacement));
            }
            ensure!(
                self.removed.is_none() && allocations == 1,
                "interrupted repair replay requires the first replacement"
            );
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
        if let Some(pair) = &self.pending_build {
            let index = replacement.context("build has no bound replacement")?;
            pair.validate(&config.deployment, &config.partition)?;
            let old = &pair.predecessor;
            ensure!(
                self.pending_admission.is_none()
                    && pair.replacement == config.nodes[index]
                    && pair.survivors
                        == std::array::from_fn(
                            |i| config.nodes[if i < index { i } else { i + 1 }].clone()
                        )
                    && pair.removal_epoch == epoch
                    && old.configuration_epoch == initial_epoch
                    && old.placement.replica_instance == 1
                    && old.host_pid > 1
                    && old.application_pid > 1
                    && old.host_pid != old.application_pid,
                "build changed the first repair assignment"
            );
        } else if replacement.is_some() {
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

    /// Reconstruct only the candidate request. The Primary must independently
    /// verify the retained successful build before dispatch to the RA.
    pub fn replay_build(
        &self,
        config: &Config,
        inventories: &[Vec<Replica>],
    ) -> Result<AddReplica> {
        Ok(self.build_replay(config, inventories)?.request)
    }

    fn unit(&self, config: &Config) -> Result<FailoverUnit> {
        let partition = config.partition_id()?;
        Ok(FailoverUnit {
            id: partition.clone(),
            consistency: ConsistencyUnit {
                id: partition,
                ..Default::default()
            },
            current: Epoch {
                data_loss: 1,
                configuration: self.expected.configuration_epoch,
            },
            previous: Epoch::default(),
            target: 3,
            minimum: 2,
        })
    }

    fn stable_replica(
        &self,
        config: &Config,
        index: usize,
        members: &[Replica],
    ) -> Result<Replica> {
        let placement = &config.nodes[index];
        let identity = placement.identity.native().map_err(anyhow::Error::msg)?;
        let replica = members
            .iter()
            .find(|r| r.node == identity)
            .context("inventory omitted exact Node incarnation")?;
        ensure!(
            replica.id == placement.replica_id
                && replica.instance == placement.replica_instance
                && replica.up
                && replica.state == NativeReplicaState::Ready
                && replica.version == config.service.native().version
                && replica.previous_role == NativeReplicaRole::None
                && !replica.replication_endpoint.is_empty()
                && replica.first_lsn == -1
                && replica.last_lsn == -1
                && if placement.identity.id == self.expected.primary_node_id {
                    replica.current_role == NativeReplicaRole::Primary
                        && !replica.service_endpoint.is_empty()
                } else {
                    replica.current_role == NativeReplicaRole::Secondary
                        && replica.service_endpoint.is_empty()
                },
            "inventory does not describe the exact stable replica at slot {index}"
        );
        Ok(replica.clone())
    }

    fn reconstruct(&self, config: &Config, members: &[Replica]) -> Result<Replay> {
        let (primary, replacement) = self.layout(config)?;
        ensure!(
            self.pending_build.is_none(),
            "build requires AddReplica replay"
        );
        let service = config.service.native();
        let mut unit = self.unit(config)?;
        unit.previous = Epoch {
            data_loss: 1,
            configuration: self
                .removed
                .as_ref()
                .map_or(self.expected.configuration_epoch - 1, |removed| {
                    removed.termination.configuration_epoch
                }),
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
            let mut replica = self.stable_replica(config, index, members)?;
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

    fn inventory<'a>(
        &self,
        config: &Config,
        index: usize,
        body: &'a LfumUpload,
    ) -> Result<&'a FailoverUnitInfo> {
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
        Ok(&body.units.0[0])
    }

    fn stable_inventory(
        &self,
        config: &Config,
        index: usize,
        info: &FailoverUnitInfo,
    ) -> Result<Vec<Replica>> {
        let members: Vec<_> = info
            .replicas
            .0
            .iter()
            .map(|r| r.description.clone())
            .collect();
        ensure!(
            !info.local_deleted
                && info.service == config.service.native()
                && info.unit == self.unit(config)?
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
        Ok(members)
    }

    fn build_replay(&self, config: &Config, inventories: &[Vec<Replica>]) -> Result<BuildReplay> {
        let (primary, replacement) = self.layout(config)?;
        let node = replacement.context("missing build slot")?;
        let pair = self
            .pending_build
            .as_ref()
            .context("missing build assignment")?;
        let secondary = (0..3)
            .find(|i| *i != primary && *i != node)
            .context("missing Secondary")?;
        ensure!(
            inventories.len() == 3
                && inventories[primary].len() == 3
                && inventories[secondary].len() == 2
                && inventories[node].len() == 1,
            "unexpected build inventories"
        );
        let mut voters = Vec::new();
        for index in [primary, secondary] {
            let voter = self.stable_replica(config, index, &inventories[primary])?;
            ensure!(
                voter == self.stable_replica(config, index, &inventories[secondary])?,
                "build survivors disagree"
            );
            voters.push(voter);
        }
        let unit = self.unit(config)?;
        let service = config.service.native();
        let target = crate::state::repair_target(&pair.replacement, &service)?;
        // Copy completion changes the Primary's view, not the local Idle's.
        let mut idle = target.clone();
        idle.replication_endpoint
            .clone_from(&inventories[node][0].replication_endpoint);
        ensure!(
            !idle.replication_endpoint.is_empty() && inventories[node][0] == idle,
            "replacement is not the exact opened Idle"
        );
        idle.state = NativeReplicaState::Ready;
        ensure!(
            inventories[primary].contains(&idle),
            "Primary lacks matching Ready Idle"
        );
        Ok(BuildReplay {
            request: AddReplica {
                unit: unit.clone(),
                service,
                replica: target,
            },
            expected: AddReplicaReply {
                unit: unit.clone(),
                replica: idle,
                error: 0,
            },
            baseline: ConfigurationReply {
                unit,
                replicas: ObjectArray(voters),
                error: 0,
            },
            node,
        })
    }

    pub(crate) async fn negotiate(
        &self,
        config: &Config,
        listener: &TcpListener,
        links: &mut [Option<Link>],
        state: &State,
        scope: crate::RecoveryScope,
    ) -> Result<State> {
        let (primary_index, _) = self.layout(config)?;
        let generation = config.generation()?;
        let mut descriptions = vec![None; 3];
        let mut inventories = vec![Vec::new(); 3];
        let mut replay = None;
        for _ in 0..3 - usize::from(self.removed.is_some()) {
            let (stream, source) = listener.accept().await?;
            let index = config
                .nodes
                .iter()
                .position(|p| source.ip() == *p.address.ip())
                .context("foreign recovery source")?;
            ensure!(
                (self.pending_build.is_some()
                    || self
                        .expected
                        .members
                        .contains_key(&config.nodes[index].identity.id))
                    && links[index].is_none(),
                "retired or duplicate recovery channel"
            );
            let channel = wire::accept(stream, wire::Role::Fm, wire::deadline())
                .await
                .map_err(anyhow::Error::msg)?;
            links[index] = Some(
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
        }
        for link in links.iter().flatten() {
            confirm_generation(link, &generation).await?;
        }
        let barrier = scope.collect(listener, links).await?;
        ensure!(
            links.iter().flatten().all(Link::is_live),
            "lost a participant before inventory"
        );
        for (index, link) in links.iter().enumerate() {
            let Some(link) = link else { continue };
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
            let info = self.inventory(config, index, &body)?;
            inventories[index] = self.stable_inventory(config, index, info)?;
            if self.pending_build.is_none() {
                let request = self.reconstruct(config, &inventories[index])?;
                ensure!(
                    replay.as_ref().is_none_or(|old| old == &request),
                    "survivor LFUM views disagree"
                );
                replay = Some(request);
            }
            descriptions[index] = Some(body.node);
            ensure!(
                reply
                    .send((), generation.clone())
                    .await
                    .map_err(anyhow::Error::msg)?
                    == wire::ReplyOutcome::HandedOff,
                "LFUM upload retired before acknowledgement"
            );
        }
        barrier.consumed().await?;
        ensure!(
            links.iter().flatten().all(Link::is_live),
            "lost a participant before replay"
        );
        let primary = links[primary_index].as_ref().context("missing Primary")?;
        let build = self
            .pending_build
            .as_ref()
            .map(|_| self.build_replay(config, &inventories))
            .transpose()?;
        let request = if let Some(build) = &build {
            Command::AddReplica(build.request.clone())
        } else {
            let request = &replay
                .as_ref()
                .context("missing recovery inventory")?
                .request;
            Command::DoReconfiguration(request.clone())
        };
        Delivery::new(primary_index, generation, request)?
            .send(primary, None)
            .await?;
        let incoming = primary
            .receive(wire::deadline())
            .await
            .map_err(anyhow::Error::msg)?
            .context("native replay deadline")?;
        ensure!(
            incoming.reply.is_none() && links.iter().flatten().all(Link::is_live),
            "lost a survivor before replay"
        );
        let (evidence, _) = Evidence::receive(primary_index, primary, incoming).await?;
        if let Some(build) = build {
            state.restored_build(self, descriptions, build, evidence)
        } else {
            state.restored_configuration(
                self,
                descriptions,
                replay.context("missing configuration")?,
                evidence,
            )
        }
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
