//! Kuberic-owned process composition for an original volatile 3/2 Node.
//! Fube supplies native Node/RA/RAP/Hosting, ingress and transport execution.
//! Standalone schema 2 can replace an explicitly fenced peer, never adopt its store.
#![forbid(unsafe_code)]

mod authority;
pub mod config;
mod dispatch;
mod handover;
mod logical;
pub mod observer;
mod owner;
mod replacement;
#[cfg(test)]
mod tests;

pub use config::{AuthorityBinding, Config, Fm, Identity, Lifetime, Placement, RUN_ROOT};
use fube_hosting::local::{Activation, NodeContext, Options};
use fube_local_host::manifest::Package;
use fube_node::{
    control::{
        controlled::{BindingId, ControlledNode},
        dispatch::{ActionId, ActionKind},
        wire::{self, Link, Target, Targets},
        LogicalNode,
    },
    local::Node,
};
use fube_ra::{entity as ra, protocol::*};
use fube_ra_store::{MemoryBackend, Settings, Store};
use owner::Owner;
use serde::Serialize;
use std::{
    fs::{self, OpenOptions},
    future::Future,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{net::TcpListener, time::Instant};

pub type Result<T> = std::result::Result<T, String>;
type Incoming = wire::Incoming;

pub(crate) fn err(error: impl std::fmt::Debug) -> String {
    format!("{error:?}")
}

fn emit(writer: &mut impl Write, value: &serde_json::Value) -> Result<()> {
    serde_json::to_writer(&mut *writer, value).map_err(err)?;
    writer.write_all(b"\n").map_err(err)
}

#[derive(Debug, Serialize)]
pub struct Outcome {
    /// Owned local shutdown succeeded; this is not evidence of healthy control.
    pub clean: bool,
    pub activation_acquired: bool,
    pub application_cleaned: bool,
    pub executor_closed: bool,
    pub store_closed: bool,
    pub channels_closed: bool,
    pub pending_work: usize,
    pub error: Option<String>,
    /// Original-session uncertainty survives successful local cleanup.
    pub control_error: Option<String>,
}

struct Peer {
    placement: Placement,
    link: Option<Link>,
    binding: Binding,
    incoming: Option<Incoming>,
    loss: Option<String>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Binding {
    #[default]
    Unregistered,
    Open(BindingId),
    Closing(BindingId),
    Closed(BindingId),
}

impl Binding {
    fn matches(self, expected: BindingId) -> bool {
        match self {
            Self::Open(id) | Self::Closing(id) | Self::Closed(id) => id == expected,
            Self::Unregistered => false,
        }
    }
}

fn activation(config: &Config) -> Result<Activation> {
    let mut options = Options::new(config.run_directory.join("hosting"));
    options.profile = config.hosting_profile();
    options.node = Some(NodeContext {
        id: config.node.identity.id.clone(),
        instance: config.node.identity.instance,
        name: config.name.clone(),
        ip: (*config.node.address.ip()).into(),
    });
    options.service_package_version_instance = Some(config.package_version_instance);
    Activation::new(options).map_err(err)
}

struct Host {
    config: Config,
    lifetime: Lifetime,
    peers: Vec<Peer>,
    fm: Option<Link>,
    fm_binding: Binding,
    fm_incoming: Option<Incoming>,
    reply_attempt: Option<(ActionId, ActionKind)>,
    #[cfg(feature = "kind-faults")]
    held_peer_reply: Option<ActionId>,
    #[cfg(feature = "kind-faults")]
    delayed_activate: Option<(BindingId, Box<Incoming>)>,
    build_reply_writes: u64,
    configuration_reply_writes: u64,
    activate_submissions: u64,
    last_activate_generation: Option<i64>,
    logical_replays: u64,
    get_lsn_submissions: u64,
    #[cfg(feature = "kind-faults")]
    get_lsn_retries: u64,
    fm_loss: Option<String>,
    unattached: Option<Box<Node>>,
    node: Option<Owner>,
    store: Option<Arc<Store>>,
    next_offer: usize,
    bootstrapped: bool,
    error: Option<String>,
    targets: Targets,
    authority: Option<Arc<authority::Authority>>,
    replacement: replacement::Updates,
    handover: handover::Handover,
    coordination: Option<handover::Coordination>,
}

impl Host {
    fn new(mut config: Config, events: Option<replacement::Events>) -> Result<Self> {
        config.validate()?;
        if let Some(replacement::Events::Parent { launch_owner, .. }) = &events {
            // The immutable ConfigMap pins discovery; a later replacement
            // bootstraps against the owner checked by the direct parent read.
            config.fm.identity.instance = launch_owner.instance;
            config.fm.generation = launch_owner.generation;
        }
        let authority = config
            .authority
            .as_ref()
            .map(|_| {
                config
                    .fm
                    .identity
                    .native()
                    .map(authority::Authority::new)
                    .map(Arc::new)
            })
            .transpose()?;
        config.ingress()?;
        let mut routes = vec![Target::new(
            config.fm.identity.native()?,
            wire::Role::Node,
            Some(config.fm.address.into()),
            config.generation()?,
        )?];
        for peer in &config.peers {
            routes.push(Target::new(
                peer.identity.native()?,
                wire::Role::Peer,
                Some(peer.address.into()),
                config.generation()?,
            )?);
        }
        let targets = Targets::new(config.node.identity.native()?, routes)?
            .source_ip((*config.node.address.ip()).into());
        Package::load_with_profile(
            &config.package,
            &config.application,
            &config.parameters,
            config.hosting_profile(),
        )
        .map_err(err)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&config.run_directory)
            .map_err(err)?;
        fs::create_dir(config.run_directory.join("hosting")).map_err(err)?;
        let peers = config
            .peers
            .iter()
            .cloned()
            .map(|placement| Peer {
                placement,
                link: None,
                binding: Binding::Unregistered,
                incoming: None,
                loss: None,
            })
            .collect();
        let owner = Self {
            lifetime: Lifetime::from_schema(config.schema_version)?,
            config,
            peers,
            fm: None,
            fm_binding: Binding::Unregistered,
            fm_incoming: None,
            reply_attempt: None,
            #[cfg(feature = "kind-faults")]
            held_peer_reply: None,
            #[cfg(feature = "kind-faults")]
            delayed_activate: None,
            build_reply_writes: 0,
            configuration_reply_writes: 0,
            activate_submissions: 0,
            last_activate_generation: None,
            logical_replays: 0,
            get_lsn_submissions: 0,
            #[cfg(feature = "kind-faults")]
            get_lsn_retries: 0,
            fm_loss: None,
            node: None,
            unattached: None,
            store: None,
            next_offer: 0,
            bootstrapped: false,
            error: None,
            targets,
            authority,
            replacement: replacement::Updates::new(events),
            handover: handover::Handover::default(),
            coordination: None,
        };
        owner.status("starting", None)?;
        Ok(owner)
    }

    fn fail(&mut self, error: String) {
        if self.error.is_none() {
            if self.lifetime == Lifetime::DisposablePair {
                if let Some(node) = &mut self.node {
                    node.fence_failure();
                } else if let Some(node) = &self.unattached {
                    node.stop_admission();
                }
            }
            self.error = Some(error);
            if let Err(error) = emit(
                &mut std::io::stderr().lock(),
                &serde_json::json!({"event": "control_unknown", "error": self.error}),
            ) {
                self.error
                    .as_mut()
                    .expect("retained failure")
                    .push_str(&format!("; diagnostic output failed: {error}"));
            }
        }
    }

    fn live(link: &Link) -> bool {
        link.is_live()
    }

    fn control_error(&self) -> Option<&str> {
        self.fm_loss.as_deref().or_else(|| match self.lifetime {
            Lifetime::FixedNode => self.peers.iter().find_map(|peer| peer.loss.as_deref()),
            Lifetime::DisposablePair => None,
        })
    }

    fn status(&self, stage: &str, outcome: Option<&Outcome>) -> Result<()> {
        let snapshot = self.node.as_deref().map(ControlledNode::snapshot);
        let local = self.node.as_deref().map(ControlledNode::local_status);
        let pending = self.node.as_ref().map(Owner::pending);
        let route = self
            .node
            .as_ref()
            .and_then(Owner::logical)
            .map(|n| n.route().1);
        let state = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.committed.as_ref());
        let mut status = serde_json::json!({
            "schema_version": 1, "protocol_profile": match self.lifetime {
                Lifetime::DisposablePair if route.is_some() => "external-fm-volatile-logical-pair-v2",
                Lifetime::FixedNode => "external-fm-volatile-configured-v1",
                Lifetime::DisposablePair => "external-fm-volatile-pair-v2",
            },
            "replica_set": {"target": self.config.target, "minimum": self.config.minimum, "immutable": true},
            "deployment": self.config.deployment, "node": self.config.node.identity,
            "name": self.config.name, "address": self.config.node.address, "stage": stage,
            "control_bootstrapped": self.bootstrapped,
            "control_unknown": self.error.is_some() || self.control_error().is_some(),
            "fm_connected": route.map_or_else(|| self.fm.as_ref().is_some_and(Self::live), logical::connected),
            "fm_instance": self.node.as_ref().map(|node| node.fm_session().source.instance),
            "peers_connected": self.peers.iter().filter(|peer| peer.link.as_ref().is_some_and(Self::live)).count(),
            "application_pid": self.node.as_deref().and_then(ControlledNode::process_status).map(|process| process.pid),
            "runtime_root": local.as_ref().and_then(|s| s.runtime_root),
            "host_replacement": local.as_ref().and_then(|s| s.host_replacements.last()),
            "host_replacement_count": local.as_ref().map_or(0, |s| s.host_replacement_count),
            "retired_applications": local.as_ref().map(|s| s.host_replacements.iter().map(|replacement|
                serde_json::json!({
                    "pid": replacement.old_app_pid, "host_id": replacement.old_host,
                    "reaped": replacement.old_app_reaped, "group_drained": replacement.old_group_drained,
                    "root_removed": replacement.old_root_removed, "forced": replacement.old_cleanup_forced,
                })).collect::<Vec<_>>()).unwrap_or_default(),
            "replica_id": state.map(|state| state.body.replica.id),
            "replica_instance": state.map(|state| state.body.replica.instance),
            "replica_epoch": state.map(|state| state.body.unit.current),
            "registered": local.as_ref().is_some_and(|s| s.package_registered),
            "replica_phase": state.map(|state| format!("{:?}", state.phase)),
            "replica_role": state.map(|state| state.body.replica.current_role),
            "local_configuration_complete": state.is_some_and(|state| state.reconfiguration.as_ref()
                .is_some_and(|configuration| configuration.stage == ra::ConfigurationStage::Complete)),
            "local_configuration_stage": state.and_then(|state| state.reconfiguration.as_ref())
                .map(|configuration| format!("{:?}", configuration.stage)),
            "primary_swap_stage": state.and_then(|state| state.swap.as_ref())
                .map(|swap| format!("{:?}", swap.stage)),
            "failover_progress": state.and_then(|state| state.swap.as_ref())
                .filter(|swap| swap.failover)
                .map(|swap| serde_json::json!({
                    "local": swap.local_progress.as_ref().map(|replica| replica.last_lsn),
                    "remote": swap.remote_progress.iter().map(|reply| reply.replica.replica.last_lsn).collect::<Vec<_>>(),
                })),
            "configuration_members": state.and_then(|state| state.reconfiguration.as_ref())
                .map(|configuration| configuration.request.replicas.0.iter().filter(|replica| replica.current_role.is_active()).count()),
            "generations": self.node.as_ref().map(|node| {
                let state = node.generation_state();
                serde_json::json!({
                    "receive": state.receive.generation,
                    "send": state.send.generation,
                    "upload_pending": state.upload_pending,
                    "pending_uploads": pending.as_ref().map(|p| p.uploads),
                })
            }),
            "service_endpoint": state.map(|state| &state.body.replica.service_endpoint),
            "replication_endpoint": state.map(|state| &state.body.replica.replication_endpoint),
            "pending_commands": local.as_ref().map_or(0, |s| s.pending_commands),
            "adapter_pending": pending.as_ref().map_or(0, |p| p.tracked),
            "semantic_pending": pending.as_ref().map_or(0, |p| p.semantic),
            "adapter_error": self.fm_loss, "peer_error": self.peers.iter().find_map(|p| p.loss.as_ref()),
            "peer_command_error": self.node.as_deref().and_then(ControlledNode::peer_command_error),
            "control_error": self.control_error(),
            "error": self.error.as_deref().or(self.control_error()), "cleanup": outcome,
        });
        if let Some(phase) = route {
            status["logical_route"] = format!("{phase:?}").into();
            status["logical_replays"] = self.logical_replays.into();
            #[cfg(feature = "kind-faults")]
            {
                status["delayed_activate"] = self.delayed_activate.is_some().into();
                status["held_peer_instance"] = self.replacement.held_peer.into();
                status["get_lsn_retries"] = self.get_lsn_retries.into();
                let logs = self
                    .node
                    .as_ref()
                    .expect("logical owner")
                    .application_logs();
                status["primary_callbacks"] = logs
                    .iter()
                    .filter(|line| line.contains("LOCAL_CALLBACK role Primary"))
                    .count()
                    .into();
                if let Some(change) = state
                    .and_then(|s| s.swap.as_ref())
                    .and_then(|s| s.change.as_ref())
                {
                    status["redirect_recommendation"] = change
                        .replicas
                        .0
                        .iter()
                        .filter(|r| r.last_lsn >= 0)
                        .map(|r| {
                            serde_json::json!({
                                "replica_id": r.id, "replica_instance": r.instance,
                                "first_lsn": r.first_lsn, "last_lsn": r.last_lsn,
                            })
                        })
                        .collect();
                }
                status["build_callbacks"] = logs
                    .iter()
                    .filter(|line| line.contains("LOCAL_CALLBACK build_replica"))
                    .count()
                    .into();
            }
        }
        if let (Some(p), Some(node)) = (&pending, &self.node) {
            #[cfg(feature = "kind-faults")]
            if let Some(reply) = p
                .actions
                .iter()
                .find(|a| Some(a.id) == self.held_peer_reply)
            {
                if let fube_node::control::dispatch::Destination::Peer(target) = &reply.destination
                {
                    status["held_peer_reply"] = serde_json::json!({
                        "id": format!("{:?}", reply.id), "operation": reply.operation,
                        "kind": format!("{:?}", reply.kind), "target": target,
                    });
                }
            }
            status["control_pending"] = serde_json::json!({
                "external": p.external, "command_receipts": p.command_receipts,
                "fm_replies": node.pending_fm_replies().count(),
                "effect_receipts": p.effect_receipts, "closing": p.closing,
                "generation_exchanges": p.generation_exchanges, "held_replies": p.held_replies,
                "held_input": self.held_input(), "uncertain": p.uncertain.len(),
                "in_flight": p.in_flight.is_some(), "executing": p.executing,
            });
            status["fm_quiescent"] = (p.drained && self.held_input() == 0).into();
        }
        if let (Some(node), Some(state)) = (&self.node, state) {
            #[cfg(feature = "kind-faults")]
            if let Some(pending) = state.pending_repair_removal() {
                status["pending_idle_removal"] = serde_json::json!({
                    "replica_id": pending.replica.id, "replica_instance": pending.replica.instance,
                    "result": pending.result,
                });
            }
            let queued_replies = |body: &Configuration| {
                let Some(expected) = handover::success(state, body) else {
                    return 0;
                };
                node.pending_fm_replies()
                    .filter(|item| item.matches_reconfiguration(&expected))
                    .count()
            };
            if let Some(configuration) = &state.reconfiguration {
                status["activation_acks"] = configuration.activated.len().into();
                if let Some(current) = &state.configuration {
                    status["queued_configuration_replies"] = queued_replies(current).into();
                }
            }
            if let Some(swap) = state.swap.as_ref().filter(|s| s.failover) {
                status["failover_activation_acks"] = swap.activated.len().into();
                status["queued_failover_replies"] = queued_replies(&swap.body).into();
            }
            status["build_reply_writes"] = self.build_reply_writes.into();
            status["configuration_reply_writes"] = self.configuration_reply_writes.into();
            status["activate_submissions"] = self.activate_submissions.into();
            status["last_activate_generation"] = self.last_activate_generation.into();
            status["get_lsn_submissions"] = self.get_lsn_submissions.into();
            status["remote_builds"] = state.remote_idles.iter().filter_map(|remote| {
                let request = remote.fm_request.as_ref()?;
                if request.unit != state.body.unit {
                    return None;
                }
                let build = remote.build.as_ref()?;
                let reply = remote.add_reply();
                Some(serde_json::json!({
                    "replica_id": request.replica.id, "replica_instance": request.replica.instance,
                    "epoch": request.unit.current, "result": build.result,
                    "ready": remote.ready, "removal_started": remote.removal.is_some(),
                    "queued_replies": node.pending_fm_replies().filter(|item| {
                        reply.as_ref().is_some_and(|body| item.matches_add_replica(body))
                    }).count(),
                }))
            }).collect();
        }
        let bytes = serde_json::to_vec(&status).map_err(err)?;
        if bytes.len() > fube_node::control::MAX_BODY_BYTES {
            return Err("Node status exceeds 64 KiB".into());
        }
        let temporary = self.config.run_directory.join("status.tmp");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(err)?;
        file.write_all(&bytes).map_err(err)?;
        drop(file);
        fs::rename(temporary, self.config.run_directory.join("status.json")).map_err(err)
    }

    async fn startup(&mut self) -> Result<()> {
        let deadline = Instant::now() + self.config.startup_budget();
        let local = self.config.node.identity.native()?;
        let number = u128::from_le_bytes(local.id);
        let listener = TcpListener::bind(self.config.node.address)
            .await
            .map_err(err)?;
        let mut outgoing: Vec<_> = self
            .peers
            .iter()
            .enumerate()
            .filter_map(|(index, peer)| {
                let id = peer.placement.identity.native().expect("validated peer");
                (self.config.replacement.is_some()
                    || (self.lifetime == Lifetime::DisposablePair
                        && self.config.authority.is_some()
                        && local.instance > 1)
                    || number < u128::from_le_bytes(id.id))
                .then_some((u128::from_le_bytes(id.id), index))
            })
            .collect();
        outgoing.sort_unstable();
        for (_, index) in outgoing {
            let link = self
                .targets
                .connect(&self.peers[index].placement.identity.native()?, deadline)
                .await?;
            self.peers[index].link = Some(link);
        }
        while self.peers.iter().any(|peer| peer.link.is_none()) {
            let (stream, source) = tokio::time::timeout_at(deadline, listener.accept())
                .await
                .map_err(err)?
                .map_err(err)?;
            let index = self.peers.iter().position(|peer| {
                source.ip() == *peer.placement.address.ip()
                    && peer.link.is_none()
                    && peer
                        .placement
                        .identity
                        .native()
                        .is_ok_and(|id| u128::from_le_bytes(id.id) < number)
            });
            let Some(index) = index else {
                emit(
                    &mut std::io::stderr().lock(),
                    &serde_json::json!({
                        "event": "peer_rejected", "source": source.to_string(),
                        "reason": "unconfigured, duplicate or wrong-direction peer socket"
                    }),
                )?;
                drop(stream);
                continue;
            };
            self.peers[index].link = Some(
                self.targets
                    .accept(
                        &self.peers[index].placement.identity.native()?,
                        stream,
                        deadline.min(Instant::now() + Duration::from_secs(3)),
                    )
                    .await?,
            );
        }
        drop(listener);
        if let Some(replacement::Events::Parent {
            launch_grant: Some(grant),
            updates,
            ..
        }) = &mut self.replacement.events
        {
            let next = tokio::time::timeout_at(deadline, async {
                if grant.before_dial().await? {
                    return Ok(None);
                }
                let Some(replacement::ParentUpdate::Bootstrap(next, grant)) = updates.recv().await
                else {
                    return Err("missing pre-dial bootstrap successor".to_string());
                };
                grant.read().await?;
                Ok(Some(next))
            })
            .await
            .map_err(|_| "bootstrap authorization timed out")??;
            self.require_bootstrap_peers()?;
            if let Some(next) = next {
                self.replace_bootstrap_target(next, deadline).await?;
            }
        }
        self.fm = Some(
            self.targets
                .connect(&self.config.fm.identity.native()?, deadline)
                .await?,
        );
        let version = FabricVersionInstance::native_default();
        let up = NodeUp::fresh_stateless(
            self.config.name.clone(),
            self.lifetime.node_type().into(),
            self.config.node.address.into(),
            version,
        )
        .map_err(err)?;
        let bootstrap = self
            .targets
            .bootstrap_fresh(&self.config.fm.identity.native()?, &up, deadline)
            .await;
        let (ack, generation) = match bootstrap {
            Ok(result) => result,
            Err(error) => self.retry_bootstrap(&up, deadline, error).await?,
        };
        self.create_node(local).await?;
        self.unattached
            .as_ref()
            .expect("fresh Node")
            .apply_fresh_node_up_ack(&ack, &generation)
            .map_err(err)?;
        self.attach(up.node)?;
        self.bootstrapped = true;
        self.status("running", None)?;
        emit(
            &mut std::io::stdout().lock(),
            &serde_json::json!({"event": "running", "status": self.config.run_directory.join("status.json")}),
        )?;
        Ok(())
    }

    async fn retry_bootstrap(
        &mut self,
        up: &NodeUp,
        deadline: Instant,
        error: String,
    ) -> Result<(NodeUpAck, GenerationHeader)> {
        let Some(replacement::Events::Parent { launch_owner, .. }) = &mut self.replacement.events
        else {
            return Err(error);
        };
        let seed = &self
            .config
            .authority
            .as_ref()
            .ok_or("missing launch authority")?
            .cohort
            .allocation
            .fm;
        if self.config.node.identity.instance <= 1
            || self.config.fm.identity.instance != launch_owner.instance
            || launch_owner.instance != seed.instance
            || launch_owner.generation != seed.generation
            || !self
                .fm
                .as_ref()
                .and_then(Link::terminal_error)
                .is_some_and(|e| transport_loss(&e))
        {
            return Err(error);
        }
        // No RA exists until bootstrap_fresh returns both ACKs.
        self.require_bootstrap_peers()?;
        self.fm
            .as_ref()
            .expect("failed bootstrap link")
            .closed(deadline)
            .await?;
        let Some(replacement::Events::Parent { updates, .. }) = &mut self.replacement.events else {
            unreachable!()
        };
        let next = tokio::time::timeout_at(deadline, async {
            match updates.recv().await {
                Some(replacement::ParentUpdate::Bootstrap(next, grant)) => {
                    grant.read().await?;
                    Ok(next)
                }
                Some(replacement::ParentUpdate::Owner(next, recovery, grant))
                    if recovery.checks_attachment(&self.config.node) =>
                {
                    grant
                        .connect_attachment(&recovery, &self.config.node)
                        .await
                        .map_err(err)?
                        .awaiting_reply(grant.read(), grant.read())
                        .await
                        .map_err(err)?;
                    Ok(next)
                }
                _ => Err("missing fresh bootstrap successor".to_string()),
            }
        })
        .await
        .map_err(|_| format!("bootstrap takeover timed out after {error}"))??;
        self.require_bootstrap_peers()?;
        self.replace_bootstrap_target(next, deadline).await?;
        let successor = self.config.fm.identity.native()?;
        self.fm = Some(self.targets.connect(&successor, deadline).await?);
        self.targets.bootstrap_fresh(&successor, up, deadline).await
    }

    fn require_bootstrap_peers(&self) -> Result<()> {
        for peer in &self.peers {
            let id = peer.placement.identity.native()?;
            if !peer
                .link
                .as_ref()
                .is_some_and(|link| link.is_live() && link.remote() == &id)
            {
                return Err("replacement lost a peer during bootstrap".into());
            }
        }
        Ok(())
    }

    async fn replace_bootstrap_target(&mut self, next: Fm, deadline: Instant) -> Result<()> {
        let previous = self.config.fm.identity.native()?;
        self.config.fm = next;
        let successor = self.config.fm.identity.native()?;
        let target = Target::new(
            successor.clone(),
            wire::Role::Node,
            Some(self.config.fm.address.into()),
            self.config.generation()?,
        )?;
        self.targets
            .replace_after_fencing(&previous, target, deadline)
            .await?;
        self.authority = Some(Arc::new(authority::Authority::new(successor)));
        Ok(())
    }

    async fn create_node(&mut self, local: NodeInstance) -> Result<()> {
        self.store = Some(Arc::new(
            Store::new(Box::new(MemoryBackend::new()), Settings::default())
                .await
                .map_err(err)?,
        ));
        let fm_authority: Arc<dyn ra::FmAuthority> = match &self.authority {
            Some(authority) => authority.clone(),
            None => Arc::new(self.config.fm.identity.native()?),
        };
        let node = Node::new_with_fm_authority(
            activation(&self.config)?,
            self.store.as_ref().expect("original memory store").clone(),
            ra::Admission {
                local_node: local,
                fm_source: self.config.fm.identity.native()?,
                generation: self.config.generation()?.number,
                owner_ready: true,
                node_open: true,
                node_activated: true,
                fabric_upgrading: false,
            },
            ra::Settings {
                max_outstanding: 32,
                remote_replica_progress_query_wait_ms: self
                    .config
                    .remote_replica_progress_query_wait_ms,
                max_service_types: 1,
                ..ra::Settings::default()
            },
            fm_authority,
        )
        .map_err(err)?;
        let node = self.unattached.insert(Box::new(node));
        if !self.config.peers.is_empty() {
            node.bind_peers(
                self.config
                    .peers
                    .iter()
                    .map(|peer| peer.identity.native())
                    .collect::<Result<Vec<_>>>()?,
            )
            .map_err(err)?;
        }
        Ok(())
    }

    fn attach(&mut self, description: NodeDescription) -> Result<()> {
        let ingress = self.config.ingress()?;
        let fresh = *self.unattached.take().expect("fresh Node");
        let fm = self.fm.as_ref().expect("bootstrapped FM");
        let (node, binding) = if self.config.authority.is_some() {
            LogicalNode::new(fresh, ingress, description, fm.clone())
                .map(|(node, id)| (Owner::Logical(Box::new(node)), id))
        } else {
            ControlledNode::new(fresh, ingress, description, fm)
                .map(|(node, id)| (Owner::Configured(Box::new(node)), id))
        }
        .map_err(|error| {
            self.unattached = Some(error.node);
            error.reason
        })?;
        self.fm_binding = Binding::Open(binding);
        let node = self.node.insert(node);
        for peer in &mut self.peers {
            let link = peer.link.as_ref().expect("connected peer");
            peer.binding = Binding::Open(
                node.register_peer(&peer.placement.identity.native()?, link.clone())?,
            );
        }
        node.start(&self.config)
    }

    fn drive_node(&mut self, stopping: bool) -> Result<()> {
        let node = self.node.as_mut().expect("started Node");
        // drive polls the owned child even before registration or after IPC loss.
        let result = node.drive();
        if self.lifetime == Lifetime::DisposablePair {
            if let Some(process) = node.process_status() {
                if process.exit_observed && !(stopping && process.termination_requested) {
                    return Err(format!("paired application exited: pid={}", process.pid));
                }
            }
        }
        result.or_else(|error| self.route_failure(error))
    }

    async fn close_replica(&mut self, deadline: Instant) -> Result<()> {
        let graceful = deadline.min(Instant::now() + Duration::from_secs(8));
        let mut requested = false;
        loop {
            let node = self.node.as_mut().expect("retained Node");
            let pending = node.local_status().pending_commands;
            match node.snapshot().committed {
                Some(state) if state.phase == ra::Phase::Closed && pending == 0 => break,
                Some(state) if !requested && state.phase != ra::Phase::Closing => {
                    node.close(ra::CloseMode::Close)?;
                    requested = true;
                }
                None if pending == 0 => break,
                _ => {}
            }
            if Instant::now() >= graceful {
                break;
            }
            self.step(true).await?;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        Ok(())
    }

    async fn cleanup_node(&mut self, deadline: Instant) -> Result<()> {
        if let Some(node) = &mut self.unattached {
            // No application or ordinary RA work can start before attachment.
            if !node.terminate().map_err(err)? {
                return Err("unattached Node termination incomplete".into());
            }
            return node
                .close_executor(deadline.saturating_duration_since(Instant::now()))
                .await
                .map_err(err);
        }
        // begin_shutdown rejects even an already accepted, unapplied proposal.
        if self.error.is_none() {
            if let Err(error) = self.settle_generation(deadline).await {
                self.fail(error);
            }
        }
        let Some(node) = &mut self.node else {
            return Ok(());
        };
        if node.logical().is_some() {
            self.revoke_fm(deadline)?;
        }
        let node = self.node.as_mut().expect("retained Node");
        node.begin_shutdown(deadline)?;
        let app_pid = node.process_status().map(|process| process.pid);
        let root = node.local_status().runtime_root.map(Path::to_path_buf);
        let failed_pair = self.lifetime == Lifetime::DisposablePair && self.error.is_some();
        if !failed_pair {
            if let Err(error) = self.close_replica(deadline).await {
                self.fail(error);
            }
        }
        loop {
            let node = self.node.as_mut().expect("retained Node");
            if node.terminate()?
                && node
                    .try_close_executor(
                        deadline
                            .saturating_duration_since(Instant::now())
                            .min(Duration::from_secs(3)),
                    )
                    .await?
            {
                break;
            }
            node.drive()?;
            // A failed control exchange must not strand a Hosting release.
            if let Owner::Configured(node) = node {
                if let Err(error) = node.collect(Instant::now()) {
                    self.fail(error);
                }
            }
            if let Err(error) = self.poll_events() {
                self.fail(error);
            }
            if Instant::now() >= deadline {
                return Err("original Node physical cleanup incomplete".into());
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let node = self.node.as_ref().expect("retained Node");
        let cleanup = node.cleanup_status();
        if !cleanup.directory_released
            || !cleanup.logical_retired
            || node
                .process_status()
                .is_some_and(|process| !process.reaped || !process.group_drained)
            || root.is_some_and(|root| root.exists())
            || app_pid.is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists())
        {
            return Err("original application disposal/group/root cleanup is unproved".into());
        }
        Ok(())
    }

    async fn shutdown(&mut self) -> Outcome {
        let deadline = Instant::now() + self.config.shutdown_budget();
        let node_result = self.cleanup_node(deadline).await;
        if let Err(error) = &node_result {
            self.fail(error.clone());
            if let Some(node) = &mut self.node {
                if let Err(error) = node.terminate() {
                    self.fail(format!("physical retirement: {error:?}"));
                }
            }
        }
        let store_closed = if let Some(store) = &self.store {
            match store.close().await {
                Ok(report) if report.is_clean() => true,
                Ok(report) => {
                    self.fail(format!("memory store shutdown is not clean: {report:?}"));
                    false
                }
                Err(error) => {
                    self.fail(format!("memory store close failed: {error:?}"));
                    false
                }
            }
        } else {
            true
        };
        let channels = self.close_channels(deadline).await;
        let channels_closed = channels.is_ok();
        if let Err(error) = channels {
            self.fail(error);
        }
        let pending_work = self.held_input()
            + self.node.as_ref().map_or(0, |node| {
                let p = node.pending();
                p.tracked
                    + p.semantic
                    + p.external
                    + p.uploads
                    + p.command_receipts
                    + p.effect_receipts
                    + p.generation_exchanges
                    + p.held_replies
                    + p.closing
            });
        let acquired = self.node.is_some() || self.unattached.is_some();
        Outcome {
            clean: node_result.is_ok() && store_closed && channels_closed && self.error.is_none(),
            activation_acquired: acquired,
            application_cleaned: acquired && node_result.is_ok(),
            executor_closed: acquired && node_result.is_ok(),
            store_closed,
            channels_closed,
            pending_work,
            error: self.error.clone(),
            control_error: self.control_error().map(str::to_owned),
        }
    }
}

fn transport_loss(error: &wire::Failure) -> bool {
    matches!(
        error,
        wire::Failure::Io(_)
            | wire::Failure::Native(furpc::Error::Transport { .. } | furpc::Error::Closed)
    )
}

fn channel_loss(
    retained: &mut Option<String>,
    name: &str,
    error: wire::Failure,
    stopping: bool,
) -> Result<()> {
    if !transport_loss(&error) {
        return Err(format!("original {name} Channel failed: {error:?}"));
    }
    if retained.is_none() {
        let error = format!("original {name} Channel lost: {error:?}");
        emit(
            &mut std::io::stderr().lock(),
            &serde_json::json!({
                "event": "control_unknown", "stopping": stopping, "error": error
            }),
        )?;
        *retained = Some(error);
    }
    Ok(())
}

/// Run once. Losing an admitted session never reconnects or grants promotion;
/// the fixed owner stays alive until the caller requests local shutdown.
/// Disposable pairs also stop on unexpected application exit or fatal drive error.
/// The standalone native driver supplies no Kubernetes authority consumer.
pub async fn run(config: Config, stop: impl Future<Output = Result<()>>) -> Result<Outcome> {
    if config.authority.is_some() {
        return Err("Kubernetes Nodes require parent observation".into());
    }
    run_inner(config, stop, None).await
}

pub async fn run_with_pair_events(
    config: Config,
    stop: impl Future<Output = Result<()>>,
) -> Result<Outcome> {
    if config.schema_version != Lifetime::DisposablePair as u32 || config.authority.is_some() {
        return Err("pair events require a standalone schema 2 Node".into());
    }
    run_inner(
        config,
        stop,
        Some(replacement::Events::Supervisor(
            kuberic_fm::pair_events().map_err(err)?,
        )),
    )
    .await
}

async fn run_inner(
    config: Config,
    stop: impl Future<Output = Result<()>>,
    events: Option<replacement::Events>,
) -> Result<Outcome> {
    let mut owner = Host::new(config, events)?;
    tokio::pin!(stop);
    let started = tokio::select! {
        result = owner.startup() => result,
        result = &mut stop => result.and_then(|()| Err("stop requested during startup".into())),
    };
    if let Err(error) = started {
        owner.fail(error);
    } else {
        let mut status_at = Instant::now();
        loop {
            tokio::select! {
                result = &mut stop => {
                    if let Err(error) = result { owner.fail(error); }
                    if owner.lifetime == Lifetime::DisposablePair {
                        if let Err(error) = owner.drive_node(true) { owner.fail(error); }
                    }
                    break;
                }
                _ = tokio::time::sleep(Duration::from_millis(2)) => {
                    if let Err(error) = owner.step(false).await { owner.fail(error); }
                    if Instant::now() >= status_at {
                        if let Err(error) = owner.status("running", None) { owner.fail(error); }
                        status_at = Instant::now() + Duration::from_millis(50);
                    }
                    if owner.lifetime == Lifetime::DisposablePair && owner.error.is_some() {
                        break;
                    }
                }
            }
        }
    }
    if let Err(error) = owner.status("stopping", None) {
        owner.fail(error);
    }
    let outcome = owner.shutdown().await;
    owner.status("stopped", Some(&outcome))?;
    emit(
        &mut std::io::stdout().lock(),
        &serde_json::json!({"event": "stopped", "cleanup": outcome}),
    )?;
    Ok(outcome)
}
