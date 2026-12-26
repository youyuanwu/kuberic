use super::*;
use crate::replacement::{Events, Update};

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
            && cohort.bindings[local] == launch.bindings[local]
            && owner.instance == launch.allocation.fm.instance
            && owner.generation == launch.allocation.fm.generation,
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
    let (mut previous, owner) = checked(&first, &launch, local)?;
    ensure!(previous == launch, "launch configuration no longer current");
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
    let native = crate::run_inner(config, stop, None, Some(Events::Parent(rx)));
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
            if owner != observed || current == previous {
                continue;
            }
            match peer_update(&set, &previous, &current) {
                Ok(update) => {
                    if tx.send(update).await.is_err() {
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
