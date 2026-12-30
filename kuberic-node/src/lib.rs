//! Kuberic-owned process composition for an original volatile 3/2 Node.
//! Fube supplies native Node/RA/RAP/Hosting, ingress and transport execution.
//! Standalone schema 2 can replace an explicitly fenced peer, never adopt its store.
#![forbid(unsafe_code)]

pub mod authority;
pub mod config;
mod handover;
pub mod observer;
mod replacement;

pub use config::{AuthorityBinding, Config, Fm, Identity, Lifetime, Placement, RUN_ROOT};
use fube_hosting::local::{Activation, NodeContext, Options};
use fube_local_host::manifest::Package;
use fube_node::{
    control::{
        ingress::{Admission, Ingress},
        peer_target,
        wire::{self, Link, Target, Targets},
        Adapter, LfumUploadState,
    },
    local::Node,
};
use fube_ra::{entity as ra, protocol::*};
use fube_ra_store::{MemoryBackend, Settings, Store};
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
    incoming: Option<Incoming>,
    loss: Option<String>,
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
    fm_incoming: Option<Incoming>,
    offline_reply: Option<handover::OfflineReply>,
    add_replica_submissions: u64,
    activate_submissions: u64,
    last_activate_generation: Option<i64>,
    activation_replays: u64,
    get_lsn_submissions: u64,
    fm_loss: Option<String>,
    node: Option<Node>,
    store: Option<Arc<Store>>,
    adapter: Adapter,
    ingress: Ingress,
    upload: LfumUploadState,
    description: Option<NodeDescription>,
    bootstrapped: bool,
    error: Option<String>,
    targets: Targets,
    authority: Option<Arc<authority::Authority>>,
    replacement: replacement::Updates,
    handover: handover::Handover,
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
        let ingress = config.ingress()?;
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
                incoming: None,
                loss: None,
            })
            .collect();
        let owner = Self {
            lifetime: Lifetime::from_schema(config.schema_version)?,
            config,
            peers,
            fm: None,
            fm_incoming: None,
            offline_reply: None,
            add_replica_submissions: 0,
            activate_submissions: 0,
            last_activate_generation: None,
            activation_replays: 0,
            get_lsn_submissions: 0,
            fm_loss: None,
            node: None,
            store: None,
            adapter: Adapter::default(),
            ingress,
            upload: LfumUploadState::default(),
            description: None,
            bootstrapped: false,
            error: None,
            targets,
            authority,
            replacement: replacement::Updates::new(events),
            handover: handover::Handover::default(),
        };
        owner.status("starting", None)?;
        Ok(owner)
    }

    fn fail(&mut self, error: String) {
        if self.error.is_none() {
            if self.lifetime == Lifetime::DisposablePair {
                if let Some(node) = &self.node {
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

    fn observe_channels(&mut self, stopping: bool) -> Result<()> {
        if let Some(error) = self.fm.as_ref().and_then(|link| link.terminal_error()) {
            channel_loss(&mut self.fm_loss, "FM", error, stopping)?;
        }
        for peer in &mut self.peers {
            if let Some(error) = peer.link.as_ref().and_then(|link| link.terminal_error()) {
                channel_loss(
                    &mut peer.loss,
                    &format!("peer {}", peer.placement.identity.id),
                    error,
                    stopping,
                )?;
            }
        }
        Ok(())
    }

    fn status(&self, stage: &str, outcome: Option<&Outcome>) -> Result<()> {
        let snapshot = self.node.as_ref().map(|node| {
            node.snapshot(
                self.config
                    .partition_id()
                    .expect("validated partition")
                    .guid
                    .0,
            )
        });
        let state = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.committed.as_ref());
        let mut status = serde_json::json!({
            "schema_version": 1, "protocol_profile": match self.lifetime {
                Lifetime::FixedNode => "external-fm-volatile-configured-v1",
                Lifetime::DisposablePair => "external-fm-volatile-pair-v2",
            },
            "replica_set": {"target": self.config.target, "minimum": self.config.minimum, "immutable": true},
            "deployment": self.config.deployment, "node": self.config.node.identity,
            "name": self.config.name, "address": self.config.node.address, "stage": stage,
            "control_bootstrapped": self.bootstrapped,
            "control_unknown": self.error.is_some() || self.control_error().is_some(),
            "fm_connected": self.fm.as_ref().is_some_and(Self::live),
            "fm_instance": self.node.as_ref().map(|node| node.fm_session().source.instance),
            "peers_connected": self.peers.iter().filter(|peer| peer.link.as_ref().is_some_and(Self::live)).count(),
            "application_pid": self.node.as_ref().and_then(|node| node.activation().process_status()).map(|process| process.pid),
            "runtime_root": self.node.as_ref().and_then(|node| node.activation().root()),
            "host_replacement": self.node.as_ref().and_then(|node| node.host_replacements().last()),
            "host_replacement_count": self.node.as_ref().map_or(0, Node::host_replacement_count),
            "retired_applications": self.node.as_ref().map(|node| node.host_replacements().iter().map(|replacement|
                serde_json::json!({
                    "pid": replacement.old_app_pid, "host_id": replacement.old_host,
                    "reaped": replacement.old_app_reaped, "group_drained": replacement.old_group_drained,
                    "root_removed": replacement.old_root_removed, "forced": replacement.old_cleanup_forced,
                })).collect::<Vec<_>>()).unwrap_or_default(),
            "replica_id": state.map(|state| state.body.replica.id),
            "replica_instance": state.map(|state| state.body.replica.instance),
            "replica_epoch": state.map(|state| state.body.unit.current),
            "registered": self.node.as_ref().is_some_and(|node| node.package_registration().registered),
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
                    "pending_uploads": node.pending_lfum_uploads(),
                })
            }),
            "service_endpoint": state.map(|state| &state.body.replica.service_endpoint),
            "replication_endpoint": state.map(|state| &state.body.replica.replication_endpoint),
            "pending_commands": self.node.as_ref().map_or(0, Node::pending_commands),
            "adapter_pending": self.adapter.pending(), "semantic_pending": self.adapter.semantic_pending(),
            "adapter_error": self.adapter.error(), "peer_error": self.adapter.peer_error(),
            "peer_command_error": self.adapter.peer_command_error(),
            "control_error": self.control_error(),
            "error": self.error.as_deref().or(self.control_error()), "cleanup": outcome,
        });
        if let (Some(node), Some(state)) = (&self.node, state) {
            if stage == "running" && snapshot.as_ref().is_some_and(|s| !s.fenced) {
                if let Some(reply) = &self.offline_reply {
                    status["offline_reply"] = reply
                        .evidence(node, &self.config, state, self.adapter.replies())
                        .unwrap_or_default();
                }
            }
            let queued_replies = |body: &Configuration| {
                self.adapter
                    .replies()
                    .iter()
                    .filter(|item| {
                        matches!(&item.effect, ra::Effect::DoReconfigurationReply(reply)
                        if reply.error == 0 && reply.unit == body.unit
                            && reply.replicas == body.replicas)
                    })
                    .count()
            };
            if let Some(configuration) = &state.reconfiguration {
                status["activation_acks"] = configuration.activated.len().into();
                if let Some(current) = &state.configuration {
                    status["queued_configuration_replies"] = queued_replies(current).into();
                }
            }
            status["fm_quiescent"] = self.adapter.fm_quiescent(node).into();
            if let Some(swap) = state.swap.as_ref().filter(|s| s.failover) {
                status["failover_activation_acks"] = swap.activated.len().into();
                status["queued_failover_replies"] = queued_replies(&swap.body).into();
            }
            status["add_replica_submissions"] = self.add_replica_submissions.into();
            status["activate_submissions"] = self.activate_submissions.into();
            status["last_activate_generation"] = self.last_activate_generation.into();
            status["activation_replays"] = self.activation_replays.into();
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
                    "queued_replies": self.adapter.replies().iter().filter(|item| {
                        matches!(&item.effect, ra::Effect::AddReplicaReply(body) if Some(body) == reply.as_ref())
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
            if let Some(error) = self
                .adapter
                .peer_error()
                .or(self.adapter.peer_command_error())
            {
                return Err(format!("original peer work failed: {error}"));
            }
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
        let (ack, generation) = self
            .targets
            .bootstrap_fresh(&self.config.fm.identity.native()?, &up, deadline)
            .await?;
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
        self.node = Some(node);
        let node = self.node.as_mut().expect("original Node owner");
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
        node.apply_fresh_node_up_ack(&ack, &generation)
            .map_err(err)?;
        node.start(
            &self.config.package,
            &self.config.application,
            &self.config.parameters,
        )
        .map_err(err)?;
        self.bootstrapped = true;
        self.description = Some(up.node);
        self.status("running", None)?;
        emit(
            &mut std::io::stdout().lock(),
            &serde_json::json!({"event": "running", "status": self.config.run_directory.join("status.json")}),
        )?;
        Ok(())
    }

    fn drive_node(&mut self, stopping: bool) -> Result<()> {
        let node = self.node.as_mut().expect("started Node");
        // drive polls the owned child even before registration or after IPC loss.
        let result = node.drive();
        if self.lifetime == Lifetime::DisposablePair {
            if let Some(process) = node.activation().process_status() {
                if process.exit_observed && !(stopping && process.termination_requested) {
                    return Err(format!("paired application exited: pid={}", process.pid));
                }
            }
        }
        result.map_err(err)
    }

    async fn step(&mut self, stopping: bool) -> Result<()> {
        let empty_before_drive = self.adapter.replies().is_empty();
        self.drive_node(stopping)?;
        self.observe_channels(stopping)?;
        if !stopping && self.replacement.events.is_some() {
            self.advance_replacement().await?;
            self.advance_handover().await;
        }
        let control_unknown = self.error.is_some() || self.control_error().is_some();
        let node = self.node.as_mut().expect("retained Node");
        if let Some(description) = &self.description {
            tokio::select! {
                biased;
                reply = self.upload.receive() => {
                    self.upload.complete(node, reply, Instant::now())?;
                }
                _ = std::future::ready(()) => {}
            }
            if !stopping && !control_unknown {
                self.upload.advance(
                    node,
                    description,
                    self.fm.as_ref().filter(|link| Self::live(link)),
                    Instant::now(),
                )?;
            }
        }
        self.adapter.capture(node);
        // Retain timer-driven Activate retries and delayed replies until
        // the successor's exact replay has been submitted to the RA.
        let hold_peers = self.handover.waiting_for_activation_replay();
        let target = self
            .adapter
            .peer_replies()
            .front()
            .filter(|_| !hold_peers)
            .and_then(|reply| peer_target(&reply.effect));
        let selected = target.and_then(|target| {
            self.peers.iter().position(|peer| {
                peer.placement
                    .identity
                    .native()
                    .is_ok_and(|identity| &identity == target)
            })
        });
        let fm = self.fm.as_ref().filter(|link| Self::live(link));
        if self.lifetime == Lifetime::DisposablePair {
            handover::OfflineReply::observe(
                &mut self.offline_reply,
                empty_before_drive,
                fm.is_some(),
                self.adapter.replies(),
                || node.fm_session(),
            );
        }
        self.adapter
            .advance_with_peer(
                node,
                fm,
                selected
                    .and_then(|index| self.peers[index].link.as_ref())
                    .filter(|link| Self::live(link)),
                selected
                    .map(|index| self.peers[index].placement.identity.native())
                    .transpose()?
                    .as_ref(),
            )
            .await?;
        let pause_admission = control_unknown && !stopping;
        if pause_admission && self.lifetime == Lifetime::FixedNode {
            return Ok(());
        }
        for peer in &mut self.peers {
            let Some(link) = peer.link.as_ref().filter(|link| Self::live(link)) else {
                continue;
            };
            if self.adapter.peer_commands().len() == 32 {
                break;
            }
            if peer.incoming.is_none() {
                match link
                    .receive_checked(Instant::now() + Duration::from_millis(1))
                    .await
                {
                    Ok(incoming) => peer.incoming = incoming,
                    Err(wire::ReceiveError::Transport(error)) => {
                        channel_loss(
                            &mut peer.loss,
                            &format!("peer {}", peer.placement.identity.id),
                            error,
                            stopping,
                        )?;
                        if !stopping && self.lifetime == Lifetime::FixedNode {
                            return Ok(());
                        }
                        continue;
                    }
                    Err(wire::ReceiveError::Invalid(error))
                        if self.lifetime == Lifetime::DisposablePair
                            && kuberic_fm::closed_one_way(link, &error) =>
                    {
                        continue
                    }
                    Err(wire::ReceiveError::Invalid(error)) => return Err(error),
                }
            }
            // Complete the bounded wire handoff before its handler expires.
            // Keep the original frame on this peer until RA admission resumes.
            if pause_admission || hold_peers {
                continue;
            }
            if let Some(incoming) = peer.incoming.take() {
                match self.ingress.peer_incoming(
                    node,
                    &peer.placement.identity.native()?,
                    &incoming,
                    stopping,
                )? {
                    Some(id) => {
                        match incoming.action()?.as_str() {
                            "Activate" => {
                                self.activate_submissions =
                                    self.activate_submissions.saturating_add(1);
                                self.last_activate_generation = decode_activate(&incoming.message)
                                    .ok()
                                    .map(|(_, header)| header.number.generation);
                            }
                            "GetLSN" => {
                                self.get_lsn_submissions =
                                    self.get_lsn_submissions.saturating_add(1)
                            }
                            _ => {}
                        }
                        self.adapter.track_peer_command(id)?;
                    }
                    None => peer.incoming = Some(incoming),
                }
            }
        }
        if pause_admission || self.adapter.acknowledgements().len() == 32 {
            return Ok(());
        }
        if self.handover.negotiating() && node.generation_state().upload_pending {
            return Ok(());
        }
        if let Some(link) = self.fm.as_ref().filter(|link| Self::live(link)) {
            if self.fm_incoming.is_none() {
                match link
                    .receive_checked(Instant::now() + Duration::from_millis(1))
                    .await
                {
                    Ok(incoming) => self.fm_incoming = incoming,
                    Err(wire::ReceiveError::Transport(error)) => {
                        channel_loss(&mut self.fm_loss, "FM", error, stopping)?;
                        return Ok(());
                    }
                    Err(wire::ReceiveError::Invalid(error)) => return Err(error),
                }
            }
            if let Some(mut incoming) = self.fm_incoming.take() {
                let transition = if self.handover.negotiating() {
                    match self.handover.transition(node, &incoming, &self.config) {
                        Ok(next) => Some(next),
                        Err(reason) => {
                            self.fm_loss = Some(reason);
                            link.retire();
                            return Ok(());
                        }
                    }
                } else {
                    None
                };
                if !stopping {
                    if let Some(admission) = self
                        .handover
                        .generation(&self.ingress, node, link, &mut incoming)
                        .await?
                    {
                        match admission {
                            Admission::Retained => self.fm_incoming = Some(incoming),
                            Admission::Submitted(_) => {
                                if let Some(next) = transition {
                                    self.handover = next;
                                }
                            }
                        }
                        return Ok(());
                    }
                }
                if self.adapter.reject_deprecated(node, &incoming)? {
                    return Ok(());
                }
                match self.ingress.fm_incoming(node, link, &incoming, stopping)? {
                    Admission::Retained => self.fm_incoming = Some(incoming),
                    Admission::Submitted(acknowledgement) => {
                        if matches!(
                            self.handover,
                            handover::Handover::Replay(handover::Replay::Activation)
                        ) {
                            self.activation_replays = self.activation_replays.saturating_add(1);
                        }
                        if let Some(next) = transition {
                            self.handover = next;
                        }
                        if incoming.action()? == "AddReplica" {
                            self.add_replica_submissions =
                                self.add_replica_submissions.saturating_add(1);
                        }
                        if let Some(acknowledgement) = acknowledgement {
                            self.adapter.track_acknowledgement(acknowledgement)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn close_replica(&mut self, deadline: Instant) -> Result<()> {
        let partition = self.config.partition_id()?;
        let graceful = deadline.min(Instant::now() + Duration::from_secs(8));
        let mut requested = false;
        loop {
            let node = self.node.as_mut().expect("retained Node");
            match node.snapshot(partition.guid.0).committed {
                Some(state) if state.phase == ra::Phase::Closed && node.pending_commands() == 0 => {
                    break
                }
                Some(state) if !requested && state.phase != ra::Phase::Closing => {
                    node.close(partition.clone(), ra::CloseMode::Close)
                        .map_err(err)?;
                    requested = true;
                }
                None if node.pending_commands() == 0 => break,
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
        let Some(node) = &self.node else {
            return Ok(());
        };
        let app_pid = node
            .activation()
            .process_status()
            .map(|process| process.pid);
        let root = node.activation().root().map(Path::to_path_buf);
        let failed_pair = self.lifetime == Lifetime::DisposablePair && self.error.is_some();
        if !failed_pair {
            self.close_replica(deadline).await?;
        }
        loop {
            let node = self.node.as_mut().expect("retained Node");
            let terminated = match node.terminate() {
                Ok(terminated) => terminated,
                Err(fube_node::local::Error::Activation(fube_hosting::local::LocalError::Busy)) => {
                    false
                }
                Err(error) => return Err(err(error)),
            };
            if terminated && node.quiescent() {
                break;
            }
            if failed_pair {
                // Drain local Hosting releases without dispatching or admitting repairs.
                node.drive().map_err(err)?;
            } else {
                self.step(true).await?;
            }
            if Instant::now() >= deadline {
                return Err("original Node physical cleanup incomplete".into());
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let node = self.node.as_ref().expect("retained Node");
        node.close_executor(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(3)),
        )
        .await
        .map_err(err)?;
        let cleanup = node.activation().cleanup_status();
        if !cleanup.directory_released
            || !cleanup.logical_retired
            || node
                .activation()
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
                node.stop_admission();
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
        if let Err(error) = self.observe_channels(true) {
            self.fail(error);
        }
        let mut channels_closed = true;
        for link in self
            .fm
            .iter()
            .chain(self.peers.iter().filter_map(|peer| peer.link.as_ref()))
            .chain(self.replacement.candidate.iter())
        {
            link.retire();
            if let Err(error) = link.closed(deadline).await {
                channels_closed = false;
                self.adapter.record_error(format!(
                    "original control Channel cleanup failed: {error:?}"
                ));
            }
        }
        if !channels_closed {
            self.fail("original control Channel cleanup incomplete".into());
        }
        let pending_work = self.adapter.pending()
            + self.adapter.semantic_pending()
            + self.node.as_ref().map_or(0, |node| {
                node.external_pending().len() + node.pending_lfum_uploads()
            });
        Outcome {
            clean: node_result.is_ok() && store_closed && channels_closed && self.error.is_none(),
            activation_acquired: self.node.is_some(),
            application_cleaned: self.node.is_some() && node_result.is_ok(),
            executor_closed: self.node.is_some() && node_result.is_ok(),
            store_closed,
            channels_closed,
            pending_work,
            error: self.error.clone(),
            control_error: self.control_error().map(str::to_owned),
        }
    }
}

fn channel_loss(
    retained: &mut Option<String>,
    name: &str,
    error: wire::Failure,
    stopping: bool,
) -> Result<()> {
    if !matches!(
        error,
        wire::Failure::Io(_)
            | wire::Failure::Native(furpc::Error::Transport { .. } | furpc::Error::Closed)
    ) {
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
pub async fn run(
    config: Config,
    stop: impl Future<Output = Result<()>>,
    authority: Option<authority::Requests>,
) -> Result<Outcome> {
    run_inner(config, stop, authority, None).await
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
        None,
        Some(replacement::Events::Supervisor(
            kuberic_fm::pair_events().map_err(err)?,
        )),
    )
    .await
}

async fn run_inner(
    config: Config,
    stop: impl Future<Output = Result<()>>,
    mut authority: Option<authority::Requests>,
    events: Option<replacement::Events>,
) -> Result<Outcome> {
    if authority.is_some() && config.authority.is_none() {
        return Err(
            "local authority requests require a bound KubericSet authority consumer".into(),
        );
    }
    let mut owner = Host::new(config, events)?;
    let identity = owner.config.node.identity.native()?;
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
                    if let Some(authority) = &mut authority {
                        authority.advance(
                            owner.node.as_ref().expect("started original Node"),
                            &identity,
                            owner.authority.as_ref().expect("validated authority consumer"),
                        );
                    }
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
    drop(authority);
    if let handover::Handover::Connecting(task, _, _) = &mut owner.handover {
        task.abort();
        if let Ok(Ok((link, _))) = task.await {
            link.retire();
            owner.fm = Some(link);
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
