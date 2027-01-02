//! Never complete pending work from inventory or run fresh bootstrap on a survivor.
use anyhow::{ensure, Context, Result};
use fube_node::control::wire::{self, Link, NodeClient, NodeRequest};
use fube_ra::protocol::*;
use fubst::serde::ObjectArray;
use tokio::{
    net::TcpListener,
    time::{Duration, Instant},
};

use crate::{
    operations::{Command, Delivery, Evidence},
    redirect::{apply_range, Redirect},
    AcceptedIntent, AuthorityProjection, CompletedConfiguration, Config, Lifetime, PairReplacement,
    PairTermination, Placement, State,
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct RemovedPair {
    pub termination: PairTermination,
    pub replication_endpoint: String,
    pub service_endpoint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct IdleRetirement {
    pub assignment: PairReplacement,
    pub exit: PairTermination,
    pub before: AuthorityProjection,
    pub vacated: bool,
}

impl IdleRetirement {
    /// LFUM keeps the Idle role even when InDrop is reported Dropped/down.
    /// An accepted Add rules out unfinished copy and fixes the endpoint.
    pub fn unremoved_idle(&self, service: &Service, opened: &Replica) -> bool {
        let Some(repair) = &self.before.repair else {
            return false;
        };
        if self.vacated
            || self.before.accepted.is_some()
            || repair.idle_removed != Some(false)
            || opened.replication_endpoint.is_empty()
            || !matches!(
                opened.state,
                NativeReplicaState::InBuild
                    | NativeReplicaState::Ready
                    | NativeReplicaState::Dropped
            )
            || repair.idle_ready_endpoint.as_ref().is_some_and(|e| {
                opened.state == NativeReplicaState::InBuild || *e != opened.replication_endpoint
            })
        {
            return false;
        }
        let Ok(mut expected) = crate::state::repair_target(&self.assignment.replacement, service)
        else {
            return false;
        };
        expected.state = opened.state;
        expected.up = opened.state != NativeReplicaState::Dropped;
        expected
            .replication_endpoint
            .clone_from(&opened.replication_endpoint);
        *opened == expected
    }

    /// A.3's identity may have committed before its Pod binding.
    pub(crate) fn reservation(&self) -> Option<&crate::ReplicaIdentity> {
        self.before
            .repair
            .as_ref()?
            .successor
            .as_ref()
            .filter(|s| s.replica_id != self.exit.placement.replica_id)
    }

    pub fn request(&self, unit: FailoverUnit, service: Service) -> Result<RemoveReplica> {
        let repair = self
            .before
            .repair
            .as_ref()
            .context("missing Idle retirement")?;
        let mut replica = crate::state::repair_target(&self.assignment.replacement, &service)?;
        if let Some(endpoint) = &repair.idle_ready_endpoint {
            ensure!(!endpoint.is_empty(), "empty Ready Idle endpoint");
            replica.replication_endpoint.clone_from(endpoint);
        }
        Ok(RemoveReplica {
            unit,
            service,
            replica: crate::state::dropped_idle(replica),
        })
    }

    pub fn retry_assignment(&self, replacement: Placement) -> PairReplacement {
        PairReplacement {
            predecessor: self.exit.clone(),
            removal_epoch: self.assignment.removal_epoch,
            survivors: self.assignment.survivors.clone(),
            replacement,
        }
    }

    fn validate(&self, config: &Config, recovery: &Recovery) -> Result<()> {
        let old = &self.assignment.predecessor;
        let idle = &self.assignment.replacement;
        let index = config
            .nodes
            .iter()
            .position(|n| n.identity.id == idle.identity.id)
            .context("missing failed Idle slot")?;
        let bound = &config.nodes[index];
        let repair = self
            .before
            .repair
            .as_ref()
            .context("missing Idle retirement")?;
        let baseline_matches = match &recovery.pending_admission {
            Some(admission) => admission.as_ref() == &self.before,
            None => {
                self.before.completed.as_ref() == Some(&recovery.expected)
                    && self.before.accepted.is_none()
            }
        };
        ensure!(
            baseline_matches
                && repair.idle_removed.is_some()
                && repair
                    .idle_ready_endpoint
                    .as_ref()
                    .is_none_or(|e| !e.is_empty())
                && repair.node_id == idle.identity.id
                && repair.predecessor.configuration_epoch == old.configuration_epoch
                && repair.predecessor.identity.replica_id == old.placement.replica_id
                && repair.predecessor.identity.replica_instance == old.placement.replica_instance
                && !repair.predecessor_deleted
                && (!self.vacated || repair.idle_removed == Some(true))
                && repair.successor.is_some()
                && self.exit.deployment == old.deployment
                && self.exit.partition == old.partition
                && self.exit.configuration_epoch == self.assignment.removal_epoch
                && self.exit.placement == *idle
                && self.exit.host_pid > 1
                && self.exit.application_pid > 1
                && self.exit.host_pid != self.exit.application_pid,
            "changed failed Idle assignment, termination or voters"
        );
        if recovery.retiring_idle().is_some() {
            ensure!(bound == idle, "retirement changed the failed Idle binding");
            if let Some(reserved) = self.reservation() {
                ensure!(
                    self.vacated
                        && *reserved
                            == crate::next_replica_identity(
                                config
                                    .nodes
                                    .iter()
                                    .map(|n| (n.replica_id, n.replica_instance))
                            )?,
                    "invalid unbound retry reservation"
                );
                return Ok(());
            }
        } else {
            let retry = self.retry_assignment(bound.clone());
            retry.validate_for(&config.deployment, &config.partition, true)?;
            ensure!(
                self.vacated
                    && recovery
                        .pending_build
                        .as_deref()
                        .is_none_or(|pair| pair == &retry),
                "retry changed the removed voter or skipped Idle retirement"
            );
        }
        ensure!(
            repair
                .successor
                .as_ref()
                .is_some_and(|s| s.replica_id == bound.replica_id
                    && s.replica_instance == bound.replica_instance),
            "changed repair successor"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Recovery {
    /// Required replay result, not authority to publish it.
    pub expected: CompletedConfiguration,
    pub names: Vec<String>,
    pub removed: Option<RemovedPair>,
    /// The first replacement's identity committed while its predecessor is still bound.
    pub reserved_successor: Option<crate::ReplicaIdentity>,
    pub pending_removal: Option<Box<AuthorityProjection>>,
    /// Only the two voters participate; the bound target still owes a fresh NodeUp.
    pub launch_pending: bool,
    /// Both peer links are required, but the replacement owes a new FM bootstrap.
    pub node_up_pending: bool,
    pub pending_build: Option<Box<PairReplacement>>,
    pub idle_retirement: Option<Box<IdleRetirement>>,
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
    /// Once A.3 is bound, A.2 is history, not an absent participant.
    pub fn retiring_idle(&self) -> Option<&IdleRetirement> {
        self.idle_retirement
            .as_deref()
            .filter(|_| self.pending_build.is_none() && self.pending_admission.is_none())
    }

    pub fn repairing(&self) -> bool {
        self.removed.is_some()
            || self.repair_assignment().is_some()
            || self.pending_admission.is_some()
    }

    pub fn repair_assignment(&self) -> Option<&PairReplacement> {
        self.pending_build
            .as_deref()
            .or_else(|| self.retiring_idle().map(|r| &r.assignment))
    }

    /// Only the bound build target can vote with an empty RA. For a retry
    /// the Primary must independently confirm the previous Idle's removal.
    pub fn first_build_target(&self) -> Option<&Placement> {
        self.pending_build.as_ref().map(|pair| &pair.replacement)
    }

    pub fn build_peer(&self) -> Option<&Placement> {
        self.repair_assignment().map(|pair| {
            if self.launch_pending {
                &pair.predecessor.placement
            } else {
                &pair.replacement
            }
        })
    }

    pub fn needs_bootstrap(&self) -> bool {
        self.launch_pending || self.node_up_pending
    }

    pub fn checks_attachment(&self, node: &Placement) -> bool {
        !self.needs_bootstrap() && self.first_build_target() == Some(node)
    }

    pub(crate) fn participates(&self, node: &Placement) -> bool {
        self.expected.members.contains_key(&node.identity.id) || self.checks_attachment(node)
    }

    fn first_assignment(&self) -> Option<&PairReplacement> {
        self.idle_retirement
            .as_ref()
            .map(|idle| &idle.assignment)
            .or(self.pending_build.as_deref())
    }

    /// A.2 was never a voter. During an A.3 build the retained loss is still A.1.
    pub fn removed_voter(&self) -> Option<&PairTermination> {
        if self.pending_admission.is_some() {
            return None;
        }
        self.removed
            .as_ref()
            .map(|r| &r.termination)
            .or_else(|| self.first_assignment().map(|p| &p.predecessor))
    }

    pub fn exited(&self) -> Option<&PairTermination> {
        self.removed
            .as_ref()
            .map(|r| &r.termination)
            .or_else(|| self.retiring_idle().map(|r| &r.exit))
    }

    pub fn primary_removed(&self) -> bool {
        self.removed
            .as_ref()
            .is_some_and(|r| r.service_endpoint.is_some())
    }

    /// Only the first nomination can still have two untouched Secondaries
    /// at the last committed epoch. A redirect needs first-round evidence.
    pub fn promotion_baseline(&self, epoch: i64) -> Option<&CompletedConfiguration> {
        let before = self.pending_removal.as_ref()?.completed.as_ref()?;
        (self.primary_removed()
            && epoch == before.configuration_epoch
            && epoch.checked_add(0x1_0000_0001) == Some(self.expected.configuration_epoch))
        .then_some(before)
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
            !self.needs_bootstrap()
                || (self.launch_pending != self.node_up_pending && self.pending_build.is_some()),
            "pending bootstrap requires a single stage and a bound build assignment"
        );
        if let Some(reserved) = &self.reserved_successor {
            ensure!(
                self.removed.is_some()
                    && self.pending_removal.is_none()
                    && self.pending_build.is_none()
                    && self.pending_admission.is_none()
                    && *reserved
                        == crate::next_replica_identity(
                            config
                                .nodes
                                .iter()
                                .map(|n| (n.replica_id, n.replica_instance))
                        )?,
                "invalid unbound replacement reservation"
            );
        }
        if let Some(idle) = &self.idle_retirement {
            ensure!(
                config.retry_failed_idle
                    && self.removed.is_none()
                    && !(self.pending_build.is_some() && self.pending_admission.is_some())
                    && self.pending_removal.is_none(),
                "Idle retirement overlaps another recovery"
            );
            idle.validate(config, self)?;
        }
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
                    == 3 - usize::from(
                        self.removed.is_some() || self.repair_assignment().is_some()
                    )
                && config.nodes.iter().all(|node| self
                    .removed
                    .as_ref()
                    .is_some_and(|r| r.termination.placement == *node)
                    || self
                        .repair_assignment()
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
            let retry = self.idle_retirement.is_some() && self.retiring_idle().is_none();
            ensure!(
                self.removed.is_none()
                    && allocations == 1 + i64::from(retry)
                    && config.nodes[latest].identity.instance == 2 + u64::from(retry),
                "interrupted repair replay requires the first repair or its verified retry"
            );
        }
        let (primary, mut epoch) = if self.primary_removed() || replacement == Some(original) {
            let mut survivors = (0..3).filter(|i| *i != original);
            let first = survivors.next().context("missing failover candidate")?;
            let promotion = initial_epoch + 0x1_0000_0001;
            // The parent names the winner in the accepted Loss before the
            // two-voter commit and in the completed configuration after it.
            let redirect = promotion + 0x1_0000_0001;
            if self.primary_removed() && self.expected.configuration_epoch == redirect {
                let redirected = survivors.next().context("missing redirected candidate")?;
                (redirected, redirect)
            } else {
                (first, promotion)
            }
        } else if self.removed.is_some() || replacement.is_some() {
            (original, initial_epoch + 1)
        } else {
            (original, initial_epoch)
        };
        if let Some(first) = self.first_assignment() {
            let index = replacement.context("repair has no bound replacement")?;
            first.validate(&config.deployment, &config.partition)?;
            let old = &first.predecessor;
            ensure!(
                !(self.pending_build.is_some() && self.pending_admission.is_some())
                    && first.replacement.identity.id == config.nodes[index].identity.id
                    && self
                        .repair_assignment()
                        .is_none_or(|pair| pair.replacement == config.nodes[index])
                    && first.survivors
                        == std::array::from_fn(
                            |i| config.nodes[if i < index { i } else { i + 1 }].clone()
                        )
                    && first.removal_epoch == epoch
                    && old.configuration_epoch == initial_epoch
                    && old.placement.replica_instance == 1
                    && old.host_pid > 1
                    && old.application_pid > 1
                    && old.host_pid != old.application_pid,
                "replay changed the first repair assignment"
            );
        }
        if self.pending_admission.is_some() {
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
                    && repair.idle_removed == self.idle_retirement.as_ref().map(|_| true)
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
        ensure!(
            !self.redirected(),
            "redirect replay requires the retained candidate request"
        );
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

    pub(crate) fn unit(&self, config: &Config) -> Result<FailoverUnit> {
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

    pub(crate) fn reconstruct(&self, config: &Config, members: &[Replica]) -> Result<Replay> {
        let (primary, replacement) = self.layout(config)?;
        ensure!(
            self.repair_assignment().is_none(),
            "an unadmitted Idle cannot replay a voter configuration"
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

    fn inventory(
        &self,
        config: &Config,
        index: usize,
        body: &LfumUpload,
        attempt: bool,
    ) -> Result<Vec<Replica>> {
        let expected = NodeUp::fresh_stateless(
            self.names[index].clone(),
            Lifetime::DisposablePair.node_type().into(),
            config.nodes[index].address.into(),
            FabricVersionInstance::native_default(),
        )?;
        ensure!(
            body.generation == config.generation()?.number && body.node == expected.node,
            "unexpected recovery Node or generation at slot {index}"
        );
        if !body.any_replica_found
            && body.units.0.is_empty()
            && self.first_build_target() == Some(&config.nodes[index])
        {
            return Ok(Vec::new());
        }
        ensure!(
            body.any_replica_found && body.units.0.len() == 1,
            "missing recovery unit at slot {index}"
        );
        let info = &body.units.0[0];
        let mut members: Vec<_> = info
            .replicas
            .0
            .iter()
            .map(|r| r.description.clone())
            .collect();
        ensure!(
            !members.is_empty()
                && !info.local_deleted
                && info.service == config.service.native()
                && info.unit
                    == if attempt {
                        self.attempt_unit(config)?
                    } else {
                        self.unit(config)?
                    }
                && info.intermediate == Epoch::default()
                && info.report_from_primary
                    == (!attempt
                        && config.nodes[index].identity.id == self.expected.primary_node_id)
                && info
                    .replicas
                    .0
                    .iter()
                    .all(|r| r.intermediate_role == NativeReplicaRole::None),
            "incomplete or conflicting native configuration at slot {index}"
        );
        if attempt {
            // B reverted the attempted loss. C answered GetLSN without
            // applying that loss. Validate their distinct views before
            // comparing the common committed admission.
            let failed = config.nodes[config.primary_index()?]
                .identity
                .native()
                .map_err(anyhow::Error::msg)?;
            let reverted = config.nodes[index].identity.id != self.expected.primary_node_id;
            for r in &mut members {
                ensure!(
                    r.previous_role == r.current_role,
                    "changed first-round roles"
                );
                r.previous_role = NativeReplicaRole::None;
                if reverted && r.node == failed {
                    ensure!(
                        !r.up && r.state == NativeReplicaState::Dropped,
                        "first candidate did not revert the loss"
                    );
                    r.up = true;
                    r.state = NativeReplicaState::Ready;
                }
            }
        }
        Ok(members)
    }

    fn repair_voters(
        &self,
        config: &Config,
        inventories: &[Vec<Replica>],
        built: bool,
    ) -> Result<(usize, usize, ConfigurationReply)> {
        let (primary, replacement) = self.layout(config)?;
        let node = replacement.context("missing repair slot")?;
        let building = usize::from(built);
        let secondary = (0..3)
            .find(|i| *i != primary && *i != node)
            .context("missing Secondary")?;
        let unremoved = self.retiring_idle().is_some_and(|idle| {
            inventories.get(primary).is_some_and(|view| {
                view.len() == 3
                    && view
                        .iter()
                        .any(|replica| idle.unremoved_idle(&config.service.native(), replica))
            })
        });
        ensure!(
            inventories.len() == 3
                && inventories[primary].len() == 2 + building + usize::from(unremoved)
                && inventories[secondary].len() == 2
                && inventories[node].len() == building,
            "unexpected repair inventories"
        );
        let mut voters = Vec::new();
        for index in [primary, secondary] {
            let voter = self.stable_replica(config, index, &inventories[primary])?;
            ensure!(
                voter == self.stable_replica(config, index, &inventories[secondary])?,
                "repair survivors disagree"
            );
            voters.push(voter);
        }
        Ok((
            primary,
            node,
            ConfigurationReply {
                unit: self.unit(config)?,
                replicas: ObjectArray(voters),
                error: 0,
            },
        ))
    }

    fn build_replay(&self, config: &Config, inventories: &[Vec<Replica>]) -> Result<BuildReplay> {
        ensure!(
            !self.needs_bootstrap(),
            "unregistered replacement cannot replay a build"
        );
        let pair = self
            .pending_build
            .as_ref()
            .context("missing build assignment")?;
        let (primary, node, baseline) = self.repair_voters(config, inventories, true)?;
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
                unit: baseline.unit.clone(),
                service,
                replica: target,
            },
            expected: AddReplicaReply {
                unit: baseline.unit.clone(),
                replica: idle,
                error: 0,
            },
            baseline,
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
        let (primary_index, replacement) = self.layout(config)?;
        let generation = config.generation()?;
        let mut descriptions = vec![None; 3];
        let mut inventories = vec![Vec::new(); 3];
        let mut replay = None;
        let mut remaining = config
            .nodes
            .iter()
            .filter(|node| self.participates(node))
            .count();
        let mut checked_attachment = false;
        let mut awaiting_reply = None;
        while remaining != 0 {
            let (stream, source) = listener.accept().await?;
            let index = config
                .nodes
                .iter()
                .position(|p| source.ip() == *p.address.ip())
                .context("foreign recovery source")?;
            ensure!(
                self.participates(&config.nodes[index]) && links[index].is_none(),
                "retired or duplicate recovery channel"
            );
            if self.checks_attachment(&config.nodes[index]) {
                ensure!(awaiting_reply.is_none(), "duplicate unattached replacement");
                if !checked_attachment {
                    checked_attachment = true;
                    awaiting_reply = scope.attachment(index, stream).await?;
                    if awaiting_reply.is_some() {
                        remaining -= 1;
                    }
                    continue;
                }
            }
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
            remaining -= 1;
        }
        for link in links.iter().flatten() {
            confirm_generation(link, &generation).await?;
        }
        let barrier = scope.collect(listener, links).await?;
        let redirect = self.redirect(&barrier.votes())?;
        let attempt = matches!(redirect, Some(Redirect::Dispatch(_)));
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
            let baseline = body.units.0.first().and_then(|info| {
                let epoch = info.unit.current.configuration;
                if attempt {
                    self.redirect_baseline(epoch)
                } else {
                    self.promotion_baseline(epoch)
                }
                .map(|completed| Self {
                    expected: completed.clone(),
                    removed: None,
                    pending_removal: None,
                    ..self.clone()
                })
            });
            let view = baseline.as_ref().unwrap_or(self);
            inventories[index] = if attempt {
                self.inventory(config, index, &body, true)?
            } else {
                view.inventory(config, index, &body, false)?
            };
            if self.repair_assignment().is_none() {
                let mut request = view.reconstruct(config, &inventories[index])?;
                if let Some(Redirect::Replay(range)) = redirect {
                    apply_range(&mut request.request, range)?;
                }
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
        if let Some(Redirect::Dispatch(range)) = redirect {
            let original = replay.context("missing first-round inventories")?;
            return state.restore_promotion(self, descriptions, original.expected, Some(range));
        }
        if let Some(original) = replay.as_ref().filter(|r| {
            self.promotion_baseline(r.expected.unit.current.configuration)
                .is_some()
        }) {
            return state.restore_promotion(self, descriptions, original.expected.clone(), None);
        }
        if self.first_build_target().is_some()
            && replacement.is_some_and(|index| inventories[index].is_empty())
        {
            // Both voters have confirmed the old configuration. Let the normal
            // native proposal barrier dispatch AddReplica, not the replay path.
            let (_, node, voters) = self.repair_voters(config, &inventories, false)?;
            if let Some(release) = awaiting_reply {
                // The parent and grants still record acceptance. Only this
                // round's checked, unattached host owes a new empty bootstrap.
                let mut registration = self.clone();
                registration.node_up_pending = true;
                let restored =
                    state.restore_build_assignment(&registration, descriptions, node, voters)?;
                release.consumed().await?;
                return Ok(restored);
            }
            return state.restore_build_assignment(self, descriptions, node, voters);
        }
        let build = self
            .pending_build
            .as_ref()
            .map(|_| self.build_replay(config, &inventories))
            .transpose()?;
        let mut retiring = None;
        let mut opened_idle = None;
        let delivery = if self.retiring_idle().is_some() {
            let (_, node, voters) = self.repair_voters(config, &inventories, false)?;
            opened_idle = inventories[primary_index]
                .iter()
                .find(|r| r.current_role == NativeReplicaRole::Idle);
            let completed = opened_idle.is_none();
            let (restored, request) =
                state.restore_retiring_idle(self, descriptions.clone(), node, voters, completed)?;
            retiring = Some(restored);
            request
        } else if let Some(build) = &build {
            Delivery::new(
                primary_index,
                generation,
                Command::AddReplica(build.request.clone()),
            )?
        } else {
            let request = &replay
                .as_ref()
                .context("missing recovery inventory")?
                .request;
            Delivery::new(
                primary_index,
                generation,
                Command::DoReconfiguration(request.clone()),
            )?
        };
        // Cancellation and failed RAP removal leave InDrop without an ACK.
        // Only a fresh RAP success can complete these unfinished operations.
        let unfinished = opened_idle.is_some();
        let deadline = Instant::now() + Duration::from_millis(config.operation_timeout_ms);
        let incoming = loop {
            ensure!(
                links.iter().flatten().all(Link::is_live),
                "lost a survivor before dispatch"
            );
            delivery.clone().send(primary, None).await?;
            let until = if unfinished {
                deadline.min(Instant::now() + Duration::from_millis(config.retry_interval_ms))
            } else {
                wire::deadline()
            };
            if let Some(incoming) = primary.receive(until).await.map_err(anyhow::Error::msg)? {
                break incoming;
            }
            ensure!(
                unfinished && Instant::now() < deadline,
                "native replay deadline"
            );
        };
        ensure!(
            incoming.reply.is_none() && links.iter().flatten().all(Link::is_live),
            "lost a survivor before replay"
        );
        let (evidence, _) = Evidence::receive(primary_index, primary, incoming).await?;
        if let Some(mut restored) = retiring {
            if let Some(opened) = opened_idle {
                ensure!(
                    matches!(evidence.report.as_ref(), crate::operations::Report::RemoveReplicaReply(reply)
                    if crate::matches_idle_removal(&self.unit(config)?, opened, reply)),
                    "removal reply changed the opened Idle reported by the Primary"
                );
            }
            restored.accept_idle_replay(&evidence)?;
            Ok(restored)
        } else if let Some(build) = build {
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
