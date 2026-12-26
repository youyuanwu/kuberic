use super::*;
use crate::replacement::{Events, ParentUpdate, Update};

fn checked(
    set: &KubericSet,
    launch: &FrozenCohort,
    local: usize,
) -> Result<(FrozenCohort, NativeOwner)> {
    validate_authority(set)?;
    let status = set.status.as_ref().context("missing pair status")?;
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
        retirement.vacated
            && previous.bindings[slot] == retirement.predecessor
            && current.bindings[slot] != retirement.predecessor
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

pub(super) async fn run(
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
    let first = tokio::time::timeout(Duration::from_secs(5), sets.get(name)).await??;
    let (mut previous, mut owner) = checked(&first, &launch, local)?;
    ensure!(
        previous == launch
            && ((owner.instance == launch.allocation.fm.instance
                && owner.generation == launch.allocation.fm.generation)
                || (config.node.identity.instance > 1
                    && kuberic_api::successor_of(&owner, &launch.allocation.fm))),
        "launch configuration no longer current"
    );
    if config.node.identity.instance > 1 {
        let retired = first
            .status
            .as_ref()
            .and_then(|status| status.pair_retirement.as_ref())
            .context("replacement has no accepted predecessor")?;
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
    let native = crate::run_inner(
        config,
        stop,
        None,
        Some(Events::Parent {
            launch_owner: owner.clone(),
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
            if owner != observed {
                if owner.holder_id != observed.holder_id
                    && owner.instance == launch.allocation.fm.instance
                    && owner.generation == launch.allocation.fm.generation
                    && current == previous
                    && kuberic_api::successor_of(&observed, &launch.allocation.fm)
                    && set.status.as_ref().is_some_and(|s| {
                        s.phase == kuberic_api::ControllerPhase::Recovering
                            && s.service_endpoint.is_none()
                    })
                {
                    let Ok(recovery) = kuberic_api::restart_recovery(&set) else {
                        continue;
                    };
                    if !recovery
                        .completed
                        .members
                        .contains_key(&launch.allocation.nodes[local].node_id)
                    {
                        continue;
                    }
                    let mut fm = launch.allocation.fm.native().expect("validated FM");
                    fm.identity.instance = observed.instance;
                    fm.generation = observed.generation;
                    if tx
                        .send(ParentUpdate::Owner(
                            fm,
                            recovery.completed.configuration_epoch,
                            recovery.removed.map(|r| r.termination.placement),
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
            if current == previous {
                continue;
            }
            match peer_update(&set, &previous, &current) {
                Ok(update) => {
                    if tx.send(ParentUpdate::Peer(update)).await.is_err() {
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
