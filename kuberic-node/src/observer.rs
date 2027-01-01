//! Read-only parent authority for logical Nodes and replacement peers.
use crate::replacement::{Events, ParentUpdate, Update};
use anyhow::{ensure, Context, Result};
use futures_util::StreamExt;
use futures_util::{future::BoxFuture, FutureExt};
use kube::{Api, Client};
use kube_runtime::watcher;
use kuberic_api::{validate_authority, FrozenCohort, KubericSet, NativeOwner};
use kuberic_api::{ControllerPhase, KubericSetStatus};
use std::sync::Arc;
use std::{future::Future, time::Duration};

/// One checked parent transition. Each effect needs a new read; a successful
/// read is consumed, not cached across a connection or native capacity wait.
pub(crate) struct Grant {
    sets: Arc<Api<KubericSet>>,
    expected: Arc<KubericSetStatus>,
    reading: Option<BoxFuture<'static, crate::Result<KubericSet>>>,
}

impl Grant {
    pub(crate) fn recovery_scope(
        &self,
        recovery: &kuberic_fm::Recovery,
    ) -> crate::Result<kuberic_fm::RecoveryScope> {
        let owner = &self
            .expected
            .native_authority
            .as_ref()
            .ok_or("missing recovery owner")?
            .owner;
        self.expected
            .cohort()
            .ok_or("missing recovery bindings")?
            .recovery_scope(owner, recovery)
            .map_err(crate::err)
    }

    pub(crate) fn connect_attachment(
        &self,
        recovery: &kuberic_fm::Recovery,
        local: &crate::Placement,
    ) -> BoxFuture<'static, Result<kuberic_fm::Readiness>> {
        let scope = self.recovery_scope(recovery);
        let local = local.clone();
        let grant = Self {
            sets: self.sets.clone(),
            expected: self.expected.clone(),
            reading: None,
        };
        async move {
            let scope = scope.map_err(anyhow::Error::msg)?;
            loop {
                // Attachment precedes the native route, so Service publication
                // can race the listener. Never redial an established channel.
                match scope.connect(&local).await {
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused) =>
                    {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        grant.read().await.map_err(anyhow::Error::msg)?;
                    }
                    result => return result,
                }
            }
        }
        .boxed()
    }

    fn new(sets: &Api<KubericSet>, set: &KubericSet) -> Self {
        Self {
            sets: Arc::new(sets.clone()),
            expected: Arc::new(set.status.clone().expect("checked pair status")),
            reading: None,
        }
    }

    fn fetch(&self) -> BoxFuture<'static, crate::Result<KubericSet>> {
        let sets = self.sets.clone();
        let expected = self.expected.clone();
        async move {
            let name = &expected
                .allocation
                .as_ref()
                .expect("checked allocation")
                .resource_name;
            tokio::time::timeout(Duration::from_secs(2), sets.get(name))
                .await
                .map_err(|_| "pair authority revalidation timed out".to_string())?
                .map_err(crate::err)
        }
        .boxed()
    }

    pub(crate) fn read(&self) -> BoxFuture<'static, crate::Result<()>> {
        let set = self.fetch();
        let expected = self.expected.clone();
        async move { revalidate(&expected, set.await?).map_err(crate::err) }.boxed()
    }

    pub(crate) fn pending_registration(&self) -> bool {
        self.expected.pending_node_up().is_some()
    }

    pub(crate) async fn before_dial(&self) -> crate::Result<bool> {
        let mut expected = (*self.expected).clone();
        expected.phase = ControllerPhase::Restoring;
        loop {
            let set = self.fetch().await?;
            let status = set.status.as_ref().ok_or("missing bootstrap status")?;
            if status.native_authority.as_ref().map(|a| &a.owner)
                != expected.native_authority.as_ref().map(|a| &a.owner)
            {
                // The observer will deliver a fresh Bootstrap grant after both voters recover.
                return Ok(false);
            }
            if status.phase != ControllerPhase::Recovering {
                revalidate(&expected, set).map_err(crate::err)?;
                return Ok(true);
            }
            revalidate(&self.expected, set).map_err(crate::err)?;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub(crate) fn ready(&mut self) -> crate::Result<bool> {
        let Some(set) = self.poll_read()? else {
            return Ok(false);
        };
        revalidate(&self.expected, set).map_err(crate::err)?;
        Ok(true)
    }

    pub(crate) fn peer_ready(&mut self, disconnected: bool) -> crate::Result<bool> {
        let Some(set) = self.poll_read()? else {
            return Ok(false);
        };
        if revalidate_peer(&self.expected, set, disconnected).map_err(crate::err)? {
            return Ok(true);
        }
        let next = self.fetch();
        self.reading = Some(
            async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                next.await
            }
            .boxed(),
        );
        Ok(false)
    }

    fn poll_read(&mut self) -> crate::Result<Option<KubericSet>> {
        if self.reading.is_none() {
            self.reading = Some(self.fetch());
        }
        let Some(result) = self.reading.as_mut().unwrap().now_or_never() else {
            return Ok(None);
        };
        self.reading = None;
        result.map(Some)
    }
}

fn revalidate(expected: &KubericSetStatus, set: KubericSet) -> Result<()> {
    validate_authority(&set)?;
    let allocation = expected
        .allocation
        .as_ref()
        .context("missing pair allocation")?;
    let current = set.status.as_ref().context("missing pair status")?;
    ensure!(
        set.metadata.deletion_timestamp.is_none()
            && set.metadata.generation == Some(allocation.generation)
            && set.spec == allocation.spec
            && current.teardown.is_none()
            && current.allocation == expected.allocation
            && current.bindings == expected.bindings
            && current.native_authority == expected.native_authority
            && current.pair_retirement == expected.pair_retirement
            && current.failed_replacement == expected.failed_replacement
            && current.primary_node_id == expected.primary_node_id
            && current.target_primary_node_id == expected.target_primary_node_id
            && current.configuration_epoch == expected.configuration_epoch
            && current.switchover == expected.switchover,
        "pair authority changed while waiting for native control"
    );
    // Restoring can republish the surviving Primary while a peer connects.
    ensure!(
        current.phase == expected.phase
            && match current.phase {
                ControllerPhase::Recovering => current.service_endpoint.is_none(),
                ControllerPhase::Restoring => true,
                _ => false,
            },
        "pair control no longer permitted: {:?} -> {:?}",
        expected.phase,
        current.phase
    );
    Ok(())
}

fn revalidate_peer(
    original: &KubericSetStatus,
    set: KubericSet,
    disconnected: bool,
) -> Result<bool> {
    let current = set.status.as_ref().context("missing peer status")?;
    let mut expected = original.clone();
    if original.pending_node_up().is_some() && original.phase == ControllerPhase::Restoring {
        // No peer mutation while the new owner is still fencing discovery.
        if current.phase == ControllerPhase::Configuring {
            return Ok(false);
        }
        if current.phase == ControllerPhase::Recovering {
            pending_successor(&mut expected, current)?;
            ensure!(
                kuberic_api::restart_recovery(&set)?.node_up_pending,
                "successor has no pending peer registration"
            );
            expected.phase = ControllerPhase::Recovering;
        } else if disconnected {
            return Ok(false);
        } else if current.pending_node_up().is_none() {
            // The original FM may accept the empty upload before peer registration finishes.
            expected.pair_retirement.as_mut().unwrap().node_up_pending = false;
        }
    }
    revalidate(&expected, set)?;
    Ok(true)
}

fn pending_successor(expected: &mut KubericSetStatus, current: &KubericSetStatus) -> Result<()> {
    let seed = &expected
        .allocation
        .as_ref()
        .context("missing bootstrap allocation")?
        .fm;
    let old = &mut expected
        .native_authority
        .as_mut()
        .context("missing launch authority")?
        .owner;
    let owner = &current
        .native_authority
        .as_ref()
        .context("missing successor authority")?
        .owner;
    ensure!(
        old.holder_id != owner.holder_id
            && old.generation == seed.generation
            && old.instance == seed.instance
            && kuberic_api::successor_of(owner, seed)
            && current.service_endpoint.is_none(),
        "not a fenced bootstrap successor"
    );
    *old = owner.clone();
    Ok(())
}

fn bootstrap_successor(
    original: &KubericSetStatus,
    set: &KubericSet,
    local: usize,
) -> Result<crate::Fm> {
    let current = set.status.as_ref().context("missing bootstrap status")?;
    let retired = current
        .pending_node_up()
        .context("bootstrap already accepted")?;
    let cohort = original.cohort().context("missing bootstrap cohort")?;
    let mut expected = original.clone();
    ensure!(
        original.pending_node_up().is_some()
            && retired.node_id == cohort.allocation.nodes[local].node_id
            && current.phase == ControllerPhase::Restoring,
        "not a released bootstrap successor"
    );
    pending_successor(&mut expected, current)?;
    revalidate(&expected, set.clone())?;
    let owner = &expected.native_authority.as_ref().unwrap().owner;
    let mut fm = cohort.allocation.fm.native()?;
    fm.identity.instance = owner.instance;
    fm.generation = owner.generation;
    Ok(fm)
}

fn checked(
    set: &KubericSet,
    launch: &FrozenCohort,
    local: usize,
) -> Result<(FrozenCohort, NativeOwner)> {
    validate_authority(set)?;
    let status = set.status.as_ref().context("missing pair status")?;
    ensure!(
        status.failed_replacement.as_ref().is_none_or(|failed| {
            (failed.vacated
                && status
                    .bindings
                    .as_ref()
                    .is_some_and(|bindings| !bindings.contains(&failed.binding)))
                || (status.phase == ControllerPhase::Recovering
                    && launch.bindings[local] != failed.binding
                    && kuberic_api::restart_recovery(set)
                        .is_ok_and(|r| r.retiring_idle().is_some()))
        }),
        "failed Idle cannot authorize pair launch or peer replacement"
    );
    let cohort = status.cohort().context("missing pair bindings")?;
    let owner = &status
        .native_authority
        .as_ref()
        .context("missing pair authority")?
        .owner;
    ensure!(
        cohort.allocation == launch.allocation
            && set.spec == launch.allocation.spec
            && cohort.bindings[local] == launch.bindings[local],
        "parent, local Pod or FM changed during pair observation"
    );
    Ok((cohort, owner.clone()))
}

fn peer_update(
    set: &KubericSet,
    previous: &FrozenCohort,
    current: &FrozenCohort,
) -> Result<Update> {
    let retirement = set
        .status
        .as_ref()
        .and_then(|s| s.pair_retirement.as_ref())
        .context("peer changed without retained removal")?;
    let slot = current
        .allocation
        .nodes
        .iter()
        .position(|n| n.node_id == retirement.node_id)
        .context("unknown replaced peer")?;
    ensure!(
        set.status
            .as_ref()
            .and_then(KubericSetStatus::vacated_binding)
            == Some(&previous.bindings[slot])
            && current.bindings[slot] != previous.bindings[slot]
            && (0..3).all(|i| i == slot || current.bindings[i] == previous.bindings[i]),
        "peer update changed the predecessor or a survivor"
    );
    let nodes = current.fm_config()?.nodes;
    Ok(Update {
        previous: previous.fm_config()?.nodes[slot].clone(),
        replacement: nodes[slot].clone(),
        survivors: std::array::from_fn(|i| nodes[if i < slot { i } else { i + 1 }].clone()),
        removal_epoch: retirement
            .removal_epoch
            .context("missing completed removal")?,
    })
}

pub async fn run_host(
    config: crate::Config,
    client: Client,
    stop: impl Future<Output = crate::Result<()>>,
) -> crate::Result<crate::Outcome> {
    config.validate()?;
    run(config, client, stop).await.map_err(crate::err)
}

async fn run(
    config: crate::Config,
    client: Client,
    stop: impl Future<Output = crate::Result<()>>,
) -> Result<crate::Outcome> {
    let binding = config
        .authority
        .as_ref()
        .context("missing pair authority")?;
    let launch = binding.cohort.clone();
    let local = launch
        .bindings
        .iter()
        .position(|b| b.pod_uid == binding.pod_uid)
        .context("unbound local pair")?;
    let sets = Api::<KubericSet>::namespaced(client, &launch.allocation.namespace);
    let name = &launch.allocation.resource_name;
    // The immutable launch map can arrive before the parent releases the
    // binding. Never dial peers or choose an FM from that intermediate state.
    let (first, mut previous, mut owner) = tokio::time::timeout(config.startup_budget(), async {
        loop {
            let set = tokio::time::timeout(Duration::from_secs(5), sets.get(name)).await??;
            let (current, owner) = checked(&set, &launch, local)?;
            ensure!(current == launch, "launch binding changed");
            if set.status.as_ref().is_some_and(|s| {
                s.pending_launch().is_none()
                    && !(s.pending_node_up().is_some() && s.phase == ControllerPhase::Configuring)
            }) {
                return Ok::<_, anyhow::Error>((set, current, owner));
            }
            ensure!(
                set.metadata.deletion_timestamp.is_none(),
                "replacement deleted before launch release"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("replacement launch was not released")??;
    ensure!(
        (owner.instance == launch.allocation.fm.instance
            && owner.generation == launch.allocation.fm.generation)
            || (config.node.identity.instance > 1
                && kuberic_api::successor_of(&owner, &launch.allocation.fm)),
        "launch configuration no longer current"
    );
    if config.node.identity.instance > 1 {
        let retired = first
            .status
            .as_ref()
            .filter(|status| {
                status.phase == ControllerPhase::Restoring
                    || (status.phase == ControllerPhase::Recovering
                        && kuberic_api::successor_of(&owner, &launch.allocation.fm)
                        && kuberic_api::restart_recovery(&first).is_ok_and(|r| r.node_up_pending))
            })
            .and_then(KubericSetStatus::pending_node_up)
            .context("replacement has no pending fresh registration")?;
        ensure!(
            retired.node_id == config.node.identity.id
                && retired.vacated
                && retired.predecessor != launch.bindings[local],
            "replacement not authorized"
        );
    }
    println!(
        "{}",
        serde_json::json!({"event":"node_authority_observation",
        "set_uid": launch.allocation.resource_uid, "pod_uid":binding.pod_uid,
        "message":"native session matches committed owner"})
    );
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let launch_grant = (config.node.identity.instance > 1).then(|| Grant::new(&sets, &first));
    let native = crate::run_inner(
        config,
        stop,
        Some(Events::Parent {
            launch_owner: owner.clone(),
            launch_grant,
            updates: rx,
        }),
    );
    tokio::pin!(native);
    let watch = watcher::Config::default().fields(&format!("metadata.name={name}"));
    let mut events = watcher(sets.clone(), watch.clone()).boxed();
    let mut timer = tokio::time::interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let observe = async {
        loop {
            tokio::select! {
                _ = timer.tick() => {}
                event = events.next() => {
                    if event.is_none() { events = watcher(sets.clone(), watch.clone()).boxed(); }
                }
            }
            let Ok(Ok(set)) = tokio::time::timeout(Duration::from_secs(3), sets.get(name)).await
            else {
                continue;
            };
            let Ok((current, observed)) = checked(&set, &launch, local) else {
                continue;
            };
            let pending = set
                .status
                .as_ref()
                .and_then(KubericSetStatus::pending_launch)
                .is_some();
            if owner != observed {
                if let Some(original) = first.status.as_ref().filter(|s| {
                    set.status
                        .as_ref()
                        .is_some_and(|current| current.pending_node_up().is_some())
                        && s.pending_node_up()
                            .is_some_and(|r| r.node_id == launch.allocation.nodes[local].node_id)
                }) {
                    if let Ok(fm) = bootstrap_successor(original, &set, local) {
                        if tx
                            .send(ParentUpdate::Bootstrap(fm, Grant::new(&sets, &set)))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        owner = observed;
                    }
                    continue;
                }
                if owner.holder_id != observed.holder_id
                    && owner.instance == launch.allocation.fm.instance
                    && owner.generation == launch.allocation.fm.generation
                    && kuberic_api::successor_of(&observed, &launch.allocation.fm)
                    && set.status.as_ref().is_some_and(|s| {
                        s.phase == kuberic_api::ControllerPhase::Recovering
                            && s.service_endpoint.is_none()
                    })
                {
                    let Ok(recovery) = kuberic_api::restart_recovery(&set) else {
                        continue;
                    };
                    if (recovery.needs_bootstrap() || recovery.pending_build.is_none())
                        && !recovery
                            .expected
                            .members
                            .contains_key(&launch.allocation.nodes[local].node_id)
                    {
                        continue;
                    }
                    if current != previous {
                        let Ok(update) = peer_update(&set, &previous, &current) else {
                            continue;
                        };
                        if recovery.node_up_pending {
                            // The launch release and owner change can coalesce into one watch event.
                            if tx
                                .send(ParentUpdate::Peer(update, Grant::new(&sets, &set)))
                                .await
                                .is_err()
                            {
                                return;
                            }
                            previous = current;
                        } else if !pending {
                            continue;
                        }
                    }
                    let mut fm = launch.allocation.fm.native().expect("validated FM");
                    fm.identity.instance = observed.instance;
                    fm.generation = observed.generation;
                    if tx
                        .send(ParentUpdate::Owner(
                            fm,
                            Box::new(recovery),
                            Grant::new(&sets, &set),
                        ))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    owner = observed;
                }
                continue;
            }
            if pending || current == previous {
                continue;
            }
            match peer_update(&set, &previous, &current) {
                Ok(update) => {
                    if tx
                        .send(ParentUpdate::Peer(update, Grant::new(&sets, &set)))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    previous = current;
                }
                Err(error) => eprintln!("peer update refused: {error:#}"),
            }
        }
    };
    tokio::select! {
        result = &mut native => result.map_err(anyhow::Error::msg),
        () = observe => native.await.map_err(anyhow::Error::msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn recovering() -> KubericSet {
        let spec = json!({
            "replicas": 3, "image": "sample", "packagePath": "/app",
            "clientPort": 8080, "service": {
                "application": "fabric:/App", "applicationType": "App", "applicationNumber": 1,
                "package": "Service", "serviceType": "Service", "name": "fabric:/App/Service",
                "packageVersionInstance": 1
            }
        });
        let mut set: KubericSet = serde_json::from_value(json!({
            "metadata": {"name":"sample","namespace":"test","uid":"parent","generation":1,"resourceVersion":"10"},
            "spec": spec,
            "status": {
                "phase":"recovering", "configurationEpoch":0x1_0000_0002_i64,
                "primaryNodeId":"2", "targetPrimaryNodeId":"2",
                "allocation": {
                    "resourceUid":"parent", "resourceName":"sample", "namespace":"test",
                    "generation":1, "spec":spec, "deployment":uuid::Uuid::new_v4().to_string(),
                    "partition":uuid::Uuid::new_v4().to_string(),
                    "fm":{"id":"f","instance":1,"generation":1,"address":"10.0.0.1:19000","serviceUid":"fm"},
                    "nodes": (1..=3).map(|i| json!({
                        "nodeId":i.to_string(), "replicaId":i*10, "podName":format!("node-{i}"),
                        "configMapName":format!("config-{i}")
                    })).collect::<Vec<_>>()
                },
                "bindings": (1..=3).map(|i| json!({
                    "podUid":format!("pod-{i}"), "configMapUid":format!("map-{i}"),
                    "ip":format!("10.0.1.{i}"), "controlPort":19002,
                    "pair":{"nodeInstance":1,"replica":{"replicaId":i*10,"replicaInstance":1}}
                })).collect::<Vec<_>>()
            }
        })).unwrap();
        let status = set.status.as_mut().unwrap();
        let mut authority = kuberic_api::NativeAuthority::initial(
            uuid::Uuid::new_v4().to_string(),
            status.allocation.as_ref().unwrap(),
        );
        authority.owner.instance += 1;
        authority.owner.generation += 1;
        authority.accepted = None;
        for (i, binding) in status.bindings.as_ref().unwrap().iter().enumerate() {
            authority
                .members
                .insert((i + 1).to_string(), binding.pair.replica.clone());
        }
        status.native_authority = Some(authority);
        kuberic_api::restart_recovery(&set).unwrap();
        set
    }

    #[tokio::test]
    async fn logical_redial_requires_a_fresh_matching_parent_and_keeps_the_original_generation() {
        use crate::{handover::Handover, wire};
        use kube::client::Body;
        use tokio::net::TcpSocket;

        for changed in [false, true] {
            // Reserve the port without listening until the first dial has failed.
            let socket = TcpSocket::new_v4().unwrap();
            socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let root = tempfile::tempdir().unwrap();
            let mut set = recovering();
            set.spec.package_path = root.path().join("package").display().to_string();
            let status = set.status.as_mut().unwrap();
            let allocation = status.allocation.as_mut().unwrap();
            allocation.spec = set.spec.clone();
            allocation.fm.address = Some(socket.local_addr().unwrap().to_string());
            let cohort = status.cohort().unwrap();
            let mut config = crate::Config::for_cohort(&cohort, 1).unwrap();
            config.run_directory = root.path().join("pod-2");
            let mut successor = config.fm.clone();
            successor.identity.instance += 1;
            successor.generation += 1;
            let recovery = kuberic_api::restart_recovery(&set).unwrap();
            let mut next = set.clone();
            if changed {
                next.status
                    .as_mut()
                    .unwrap()
                    .native_authority
                    .as_mut()
                    .unwrap()
                    .owner
                    .holder_id = uuid::Uuid::new_v4().to_string();
            }
            let mut replies = [set.clone(), next].into_iter();
            let client = Client::new(
                tower::service_fn(move |_: http::Request<Body>| {
                    let body = serde_json::to_vec(&replies.next().unwrap()).unwrap();
                    async move { Ok::<_, std::io::Error>(http::Response::new(Body::from(body))) }
                }),
                "test",
            );
            let grant = Grant::new(&Api::namespaced(client, "test"), &set);
            let (mut host, remotes) =
                crate::tests::starting_host_with(config, b"#!/bin/sh\nexec sleep 60\n").await;
            host.attach(Default::default()).unwrap();
            host.handover.request(successor, Box::new(recovery), grant);
            tokio::time::timeout(Duration::from_secs(3), async {
                while !matches!(host.handover, Handover::Redial(..)) {
                    host.poll_events().unwrap();
                    host.advance_handover().unwrap();
                    tokio::task::yield_now().await;
                }
                let listener = socket.listen(1).unwrap();
                let drive = async {
                    while !matches!(host.handover, Handover::Blocked) && host.fm_loss.is_some() {
                        host.advance_handover().unwrap();
                        host.poll_events().unwrap();
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                };
                if changed {
                    drive.await;
                    assert!(matches!(host.handover, Handover::Blocked));
                    assert!(host.fm_loss.as_ref().unwrap().contains("authority changed"));
                } else {
                    let (_, session) = tokio::join!(drive, async {
                        wire::accept(
                            listener.accept().await.unwrap().0,
                            wire::Role::Fm,
                            wire::deadline(),
                        )
                        .await
                        .unwrap()
                    });
                    assert!(matches!(host.handover, Handover::Negotiating(_)));
                    assert_eq!(
                        host.node
                            .as_ref()
                            .unwrap()
                            .generation_state()
                            .receive
                            .generation,
                        1
                    );
                    drop(session);
                }
            })
            .await
            .unwrap();
            let outcome = host.shutdown().await;
            assert!(
                outcome.channels_closed && outcome.executor_closed && outcome.application_cleaned,
                "{outcome:?}"
            );
            for link in remotes {
                link.close().await.unwrap();
            }
        }
    }

    fn grant_with_reads(original: &KubericSet, replies: Vec<Option<KubericSet>>) -> Grant {
        use kube::client::Body;
        let mut replies = replies.into_iter();
        let client = Client::new(
            tower::service_fn(move |request: http::Request<Body>| {
                assert_eq!(request.method(), http::Method::GET);
                assert_eq!(
                    request.uri().path(),
                    "/apis/operator.kuberic.io/v1alpha2/namespaces/test/kubericsets/sample"
                );
                let response = replies.next().unwrap();
                async move {
                    let set = response.ok_or(std::io::ErrorKind::ConnectionReset)?;
                    Ok::<_, std::io::Error>(http::Response::new(Body::from(
                        serde_json::to_vec(&set).unwrap(),
                    )))
                }
            }),
            "test",
        );
        Grant::new(&Api::namespaced(client, "test"), original)
    }

    #[tokio::test]
    async fn a_successful_read_cannot_be_reused_after_a_wait_or_api_failure() {
        let original = recovering();
        let mut changed = original.clone();
        changed
            .status
            .as_mut()
            .unwrap()
            .native_authority
            .as_mut()
            .unwrap()
            .owner
            .holder_id = uuid::Uuid::new_v4().to_string();
        let mut grant =
            grant_with_reads(&original, vec![Some(original.clone()), None, Some(changed)]);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !grant.ready().unwrap() {
                tokio::task::yield_now().await;
            }
            while let Ok(ready) = grant.ready() {
                assert!(!ready, "reused the first read");
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(grant
            .read()
            .await
            .unwrap_err()
            .contains("authority changed"));
    }

    #[test]
    fn recheck_requires_the_observed_owner_assignment_and_intent_not_revision() {
        let mut current = recovering();
        let expected = current.status.clone().unwrap();
        current.metadata.resource_version = Some("11".into());
        current.status.as_mut().unwrap().reason = Some("still negotiating".into());
        revalidate(&expected, current.clone()).unwrap();
        for fault in 0..8 {
            let mut changed = current.clone();
            let status = changed.status.as_mut().unwrap();
            match fault {
                0 => {
                    status.native_authority.as_mut().unwrap().owner.holder_id =
                        uuid::Uuid::new_v4().to_string()
                }
                1 => status.bindings.as_mut().unwrap()[0].pod_uid = "new-pod".into(),
                2 => status.bindings.as_mut().unwrap()[2].config_map_uid = "new-map".into(),
                3 => status.configuration_epoch = Some(0x1_0000_0003),
                4 => changed.metadata.generation = Some(2),
                5 => status.phase = ControllerPhase::Blocked,
                6 => status.service_endpoint = Some("published".into()),
                _ => changed.metadata.uid = Some("recreated".into()),
            }
            assert!(revalidate(&expected, changed).is_err(), "fault {fault}");
        }
    }

    fn bound_replacement() -> KubericSet {
        let mut set = recovering();
        let status = set.status.as_mut().unwrap();
        status.phase = ControllerPhase::Restoring;
        status.configuration_epoch = Some(0x1_0000_0003);
        let binding = &mut status.bindings.as_mut().unwrap()[0];
        status.pair_retirement = Some(Box::new(kuberic_api::PairRetirement {
            launch_pending: false,
            node_up_pending: false,
            cleanup_started: false,
            node_id: "1".into(),
            predecessor: binding.clone(),
            removal_epoch: status.configuration_epoch,
            container_id: Some("old-container".into()),
            removal_replay: None,
            vacated: true,
        }));
        let successor = kuberic_api::NativeReplicaIdentity {
            replica_id: 31,
            replica_instance: 31,
        };
        binding.pod_uid = "replacement".into();
        binding.config_map_uid = "replacement-map".into();
        binding.pair = kuberic_api::PairIdentity {
            node_instance: 2,
            replica: successor.clone(),
        };
        let authority = status.native_authority.as_mut().unwrap();
        authority.members.remove("1");
        authority.repair = Some(kuberic_api::NativeRepairIntent {
            idle_removed: None,
            idle_ready_endpoint: None,
            node_id: "1".into(),
            predecessor: kuberic_api::NativePredecessor {
                replica_id: 10,
                replica_instance: 1,
                configuration_epoch: 0x1_0000_0002,
            },
            successor: Some(successor),
        });
        set
    }

    fn interrupted_registration() -> (KubericSetStatus, KubericSet) {
        let mut set = bound_replacement();
        let status = set.status.as_mut().unwrap();
        let retired = status.pair_retirement.as_mut().unwrap();
        retired.node_up_pending = true;
        retired.cleanup_started = true;
        retired.removal_replay = Some(kuberic_api::RemovalReplay {
            host_pid: 21,
            application_pid: 22,
            replication_endpoint: "original".into(),
            service_endpoint: None,
        });
        let mut original = status.clone();
        let old = &mut original.native_authority.as_mut().unwrap().owner;
        old.holder_id = uuid::Uuid::new_v4().to_string();
        old.instance = 1;
        old.generation = 1;
        (original, set)
    }

    #[tokio::test]
    async fn refused_attachment_redials_only_after_rechecking_the_same_owner() {
        use kube::client::Body;
        use tokio::net::TcpSocket;

        for changed in [false, true] {
            let socket = TcpSocket::new_v4().unwrap();
            socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let (_, mut set) = interrupted_registration();
            let status = set.status.as_mut().unwrap();
            status.phase = ControllerPhase::Recovering;
            status.pair_retirement.as_mut().unwrap().node_up_pending = false;
            status.allocation.as_mut().unwrap().fm.address =
                Some(socket.local_addr().unwrap().to_string());
            status.bindings.as_mut().unwrap()[0].ip = "127.0.0.2".into();
            let recovery = kuberic_api::restart_recovery(&set).unwrap();
            let local = recovery.first_build_target().unwrap();
            let mut next = set.clone();
            if changed {
                next.status
                    .as_mut()
                    .unwrap()
                    .native_authority
                    .as_mut()
                    .unwrap()
                    .owner
                    .holder_id = uuid::Uuid::new_v4().to_string();
            }
            // Make the port reachable only when the refused dial triggers a new GET.
            let (tx, rx) = tokio::sync::oneshot::channel();
            let mut start = Some((socket, tx));
            let client = Client::new(
                tower::service_fn(move |_: http::Request<Body>| {
                    let (socket, tx) = start.take().unwrap();
                    tx.send(socket.listen(1).unwrap()).unwrap();
                    let body = serde_json::to_vec(&next).unwrap();
                    async move { Ok::<_, std::io::Error>(http::Response::new(Body::from(body))) }
                }),
                "test",
            );
            let grant = Grant::new(&Api::namespaced(client, "test"), &set);
            tokio::time::timeout(Duration::from_secs(3), async {
                let result = grant.connect_attachment(&recovery, local).await;
                let listener = rx.await.unwrap();
                if changed {
                    assert!(result
                        .err()
                        .unwrap()
                        .to_string()
                        .contains("authority changed"));
                    assert!(listener.accept().now_or_never().is_none());
                } else {
                    let _channel = result.unwrap();
                    assert_eq!(listener.accept().await.unwrap().1.ip(), *local.address.ip());
                }
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn replacement_starting_during_takeover_waits_for_the_exact_release_before_dial() {
        let (original, released) = interrupted_registration();
        let mut recovering = released.clone();
        recovering.status.as_mut().unwrap().phase = ControllerPhase::Recovering;
        let mut launch = released.clone();
        launch.status = Some(original);
        let stale = grant_with_reads(&launch, vec![Some(recovering.clone())]);
        assert!(!stale.before_dial().await.unwrap());

        for changed in [false, true] {
            let mut next = released.clone();
            if changed {
                next.status.as_mut().unwrap().bindings.as_mut().unwrap()[0].pod_uid =
                    "other".into();
            }
            let grant = grant_with_reads(&recovering, vec![Some(recovering.clone()), Some(next)]);
            let result = grant.before_dial().await;
            if changed {
                assert!(result.is_err());
            } else {
                assert!(result.unwrap());
            }
        }
    }

    #[test]
    fn interrupted_peer_requires_the_same_assignment_before_bootstrap_release() {
        let (original, mut set) = interrupted_registration();
        let mut old = set.clone();
        old.status = Some(original.clone());
        assert!(revalidate_peer(&original, old.clone(), false).unwrap());
        assert!(!revalidate_peer(&original, old, true).unwrap());
        set.status.as_mut().unwrap().phase = ControllerPhase::Configuring;
        assert!(!revalidate_peer(&original, set.clone(), true).unwrap());
        set.status.as_mut().unwrap().phase = ControllerPhase::Recovering;
        assert!(revalidate_peer(&original, set.clone(), true).unwrap());
        assert!(bootstrap_successor(&original, &set, 0).is_err());
        for fault in 0..5 {
            let mut changed = set.clone();
            let status = changed.status.as_mut().unwrap();
            match fault {
                0 => status.bindings.as_mut().unwrap()[0].pod_uid = "other".into(),
                1 => status.bindings.as_mut().unwrap()[1].config_map_uid = "other".into(),
                2 => status.pair_retirement.as_mut().unwrap().node_up_pending = false,
                3 => status.native_authority.as_mut().unwrap().owner.instance += 1,
                _ => status.service_endpoint = Some("published".into()),
            }
            assert!(
                revalidate_peer(&original, changed, true).is_err(),
                "fault {fault}"
            );
        }
    }

    #[test]
    fn bootstrap_retry_requires_the_same_pending_slot_and_a_released_successor() {
        let (original, set) = interrupted_registration();
        let successor = bootstrap_successor(&original, &set, 0).unwrap();
        assert_eq!(successor.generation, 2);
        assert!(bootstrap_successor(&original, &set, 1).is_err());
        for fault in 0..7 {
            let mut changed = set.clone();
            let status = changed.status.as_mut().unwrap();
            let owner = &mut status.native_authority.as_mut().unwrap().owner;
            let retired = status.pair_retirement.as_mut().unwrap();
            match fault {
                0 => status.phase = ControllerPhase::Recovering,
                1 => retired.node_up_pending = false,
                2 => retired.launch_pending = true,
                3 => retired.removal_replay.as_mut().unwrap().host_pid += 1,
                4 => owner.generation += 1,
                5 => owner
                    .holder_id
                    .clone_from(&original.native_authority.as_ref().unwrap().owner.holder_id),
                _ => status.bindings.as_mut().unwrap()[0].pod_uid = "foreign".into(),
            }
            assert!(
                bootstrap_successor(&original, &changed, 0).is_err(),
                "fault {fault}"
            );
        }
    }

    #[test]
    fn peer_recheck_allows_routing_but_not_a_different_repair_or_new_intent() {
        let mut set = bound_replacement();
        let status = set.status.as_mut().unwrap();
        let expected = status.clone();
        status.service_endpoint = Some("surviving-primary".into());
        revalidate(&expected, set.clone()).unwrap();

        let mut changed = set.clone();
        changed
            .status
            .as_mut()
            .unwrap()
            .pair_retirement
            .as_mut()
            .unwrap()
            .container_id = Some("another-container".into());
        validate_authority(&changed).unwrap();
        assert!(revalidate(&expected, changed).is_err());

        let mut failed = set.clone();
        let status = failed.status.as_mut().unwrap();
        status.phase = ControllerPhase::Blocked;
        status.service_endpoint = None;
        let cohort = status.cohort().unwrap();
        status.failed_replacement = Some(Box::new(kuberic_api::FailedReplacement {
            cleanup_started: false,
            vacated: false,
            binding: cohort.bindings[0].clone(),
            removal_epoch: status.configuration_epoch.unwrap(),
            container_id: "idle-container".into(),
            host_pid: 18,
            application_pid: 23,
        }));
        validate_authority(&failed).unwrap();
        assert!(checked(&failed, &cohort, 0).is_err());
        assert!(checked(&failed, &cohort, 1).is_err());
        assert!(revalidate(&expected, failed).is_err());

        set.status
            .as_mut()
            .unwrap()
            .native_authority
            .as_mut()
            .unwrap()
            .accepted = Some(kuberic_api::AcceptedNativeIntent::AdmitRepair {
            configuration_epoch: 0x1_0000_0004,
        });
        validate_authority(&set).unwrap();
        assert!(revalidate(&expected, set).is_err());
    }
}
