//! Read-only parent authority consumption; no owner claims or FM policy.

use crate::authority::{FmSession, LocalAuthority, NodeInstance};
use anyhow::{ensure, Context, Result};
use futures_util::StreamExt;
use kube::{Api, Client, ResourceExt};
use kube_runtime::watcher;
use std::{future::Future, time::Duration};

use kuberic_api::{validate_authority, FrozenCohort, KubericSet, NativeOwner};
pub(crate) mod pairs;

#[derive(Clone, Debug)]
pub struct Observation {
    cohort: FrozenCohort,
    pod_uid: String,
    owner: NativeOwner,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Authorization {
    /// The live native session already matches; no grant was issued.
    Current,
    /// Negotiation is authorized, not admitted or ready for configuration work.
    Granted,
}

struct Pending {
    owner: NativeOwner,
    expected: FmSession,
    successor: FmSession,
}

pub struct NodeAuthority {
    sets: Api<KubericSet>,
    cohort: FrozenCohort,
    pod_uid: String,
    node: NodeInstance,
    initial: FmSession,
    observed_owner: Option<NativeOwner>,
    pending: Option<Pending>,
}

impl NodeAuthority {
    /// The original supervision owner supplies these immutable bindings, not a
    /// newly discovered object or a replacement Pod's environment.
    pub fn new(client: Client, cohort: FrozenCohort, pod_uid: &str) -> Result<Self> {
        let config = cohort.fm_config()?;
        let mut pods = std::collections::BTreeSet::new();
        let mut maps = std::collections::BTreeSet::new();
        ensure!(
            kuberic_api::component(&cohort.allocation.resource_uid)
                && kuberic_api::component(&cohort.allocation.resource_name)
                && kuberic_api::component(&cohort.allocation.namespace)
                && cohort.bindings.iter().all(|binding| {
                    kuberic_api::component(&binding.pod_uid)
                        && kuberic_api::component(&binding.config_map_uid)
                        && pods.insert(&binding.pod_uid)
                        && maps.insert(&binding.config_map_uid)
                }),
            "Node authority requires exact distinct original resource bindings"
        );
        let index = cohort
            .bindings
            .iter()
            .position(|binding| binding.pod_uid == pod_uid)
            .context("Node authority Pod is not in the original cohort")?;
        let node = config.nodes[index]
            .identity
            .native()
            .map_err(anyhow::Error::msg)?;
        let initial = FmSession {
            source: config.fm.identity.native().map_err(anyhow::Error::msg)?,
            generation: config.generation()?.number,
        };
        Ok(Self {
            sets: Api::namespaced(client, &cohort.allocation.namespace),
            cohort,
            pod_uid: pod_uid.to_owned(),
            node,
            initial,
            observed_owner: None,
            pending: None,
        })
    }

    fn validate(&self, set: &KubericSet) -> Result<NativeOwner> {
        validate_authority(set)?;
        let status = set
            .status
            .as_ref()
            .context("missing Node authority status")?;
        ensure!(
            set.uid().as_deref() == Some(&self.cohort.allocation.resource_uid)
                && status.cohort().as_ref() == Some(&self.cohort)
                && set.spec == self.cohort.allocation.spec,
            "Node authority changed the original parent UID, allocation or Pod bindings"
        );
        let owner = &status
            .native_authority
            .as_ref()
            .context("missing versioned Node authority")?
            .owner;
        if let Some(previous) = &self.observed_owner {
            ensure!(
                (owner.instance == previous.instance
                    && owner.holder_id == previous.holder_id
                    && owner.generation >= previous.generation)
                    || (owner.instance > previous.instance
                        && owner.holder_id != previous.holder_id
                        && owner.generation > previous.generation),
                "Node authority observation regressed or changed holder without a newer fence"
            );
        }
        Ok(owner.clone())
    }

    pub async fn observe(&mut self) -> Result<Observation> {
        let set = self.read_parent().await?;
        let owner = self.validate(&set)?;
        self.observed_owner = Some(owner.clone());
        Ok(Observation {
            cohort: self.cohort.clone(),
            pod_uid: self.pod_uid.clone(),
            owner,
        })
    }

    /// Re-read canonical authority immediately before the explicit local effect.
    /// A watch event or a previously returned observation is never itself a grant.
    pub async fn authorize(
        &mut self,
        observation: &Observation,
        local: &impl LocalAuthority,
    ) -> Result<Authorization> {
        ensure!(
            observation.cohort == self.cohort && observation.pod_uid == self.pod_uid,
            "Node authority observation belongs to another original owner"
        );
        let live = local.snapshot().await.map_err(anyhow::Error::msg)?;
        let set = self.read_parent().await?;
        let owner = self.validate(&set)?;
        self.observed_owner = Some(owner.clone());
        ensure!(
            owner == observation.owner,
            "Node authority owner changed after observation"
        );
        ensure!(
            live.node == self.node
                && live.fm.source.id == self.initial.source.id
                && live.fm.source.instance >= self.initial.source.instance
                && live.fm.generation.owner == self.initial.source.id
                && live.fm.generation.generation >= self.initial.generation.generation,
            "local authority hook changed original Node or native FM identity/floor"
        );
        let mut successor = self.initial.clone();
        successor.source.instance = owner.instance;
        successor.generation.generation = owner.generation;
        if let Some(pending) = &self.pending {
            if live.fm == pending.successor {
                self.pending = None;
            } else {
                ensure!(
                    pending.owner == owner && pending.expected == live.fm,
                    "a pending Node authorization cannot be replaced or retargeted"
                );
            }
        }
        ensure!(
            successor.source.instance >= live.fm.source.instance
                && successor.generation.generation >= live.fm.generation.generation,
            "local Node has unexplained higher native authority"
        );
        let status = set
            .status
            .as_ref()
            .context("missing Node authority status")?;
        ensure!(
            status.teardown.is_none() && set.metadata.deletion_timestamp.is_none(),
            "Node authority does not grant teardown or cleanup-only recovery"
        );
        if successor == live.fm {
            return Ok(Authorization::Current);
        }
        ensure!(
            successor.source.instance > live.fm.source.instance
                && successor.generation.generation > live.fm.generation.generation,
            "later generation rounds for the same FM holder are not supported"
        );
        let authority = status
            .native_authority
            .as_ref()
            .context("missing versioned Node authority")?;
        ensure!(
            authority.members.len() == 3
                && authority.accepted.is_none()
                && authority.repair.is_none(),
            "Node successor authorization requires a stable fully admitted original 3/2 cohort"
        );
        // A lost local reply is ambiguous; retain the exact attempt for retry.
        self.pending = Some(Pending {
            owner,
            expected: live.fm.clone(),
            successor: successor.clone(),
        });
        local
            .authorize(live.fm, successor)
            .await
            .map_err(anyhow::Error::msg)
            .context("applying exact local Node authorization")?;
        Ok(Authorization::Granted)
    }

    async fn read_parent(&self) -> Result<KubericSet> {
        tokio::time::timeout(
            Duration::from_secs(3),
            self.sets.get(&self.cohort.allocation.resource_name),
        )
        .await
        .context("canonical Node authority read timed out")?
        .context("reading canonical Node authority")
    }

    pub async fn reconcile(&mut self, local: &impl LocalAuthority) -> Result<Authorization> {
        let observation = self.observe().await?;
        self.authorize(&observation, local).await
    }

    /// Watch events are wakeups only; every attempted grant directly reads the
    /// canonical parent again. Errors block grants, never terminate applications.
    pub async fn run(
        &mut self,
        local: &impl LocalAuthority,
        stop: impl Future<Output = ()>,
        requeue: Duration,
    ) -> Result<()> {
        ensure!(
            (Duration::from_millis(20)..=Duration::from_secs(60)).contains(&requeue),
            "invalid Node authority requeue interval"
        );
        let config = watcher::Config::default().fields(&format!(
            "metadata.name={}",
            self.cohort.allocation.resource_name
        ));
        let mut events = watcher(self.sets.clone(), config.clone()).boxed();
        let mut timer = tokio::time::interval(requeue);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut previous = None;
        tokio::pin!(stop);
        loop {
            tokio::select! {
                biased;
                () = &mut stop => return Ok(()),
                _ = timer.tick() => {}
                event = events.next() => {
                    let error = match event {
                        Some(Ok(_)) => None,
                        Some(Err(error)) => Some(format!("Node authority watch failed: {error}")),
                        None => {
                            events = watcher(self.sets.clone(), config.clone()).boxed();
                            Some("Node authority watch ended; restarting".into())
                        }
                    };
                    if let Some(error) = error {
                        self.report(&error, &mut previous);
                        tokio::select! {
                            () = &mut stop => return Ok(()),
                            () = tokio::time::sleep(requeue) => {}
                        }
                        continue;
                    }
                }
            }
            let result = tokio::select! {
                biased;
                () = &mut stop => return Ok(()),
                result = self.reconcile(local) => result,
            };
            let message = match result {
                Ok(Authorization::Current) => "native session matches committed owner".into(),
                Ok(Authorization::Granted) => {
                    "exact successor negotiation authorized; native admission still required".into()
                }
                Err(error) => format!("new Node authorization blocked: {error:#}"),
            };
            self.report(&message, &mut previous);
        }
    }

    fn report(&self, message: &str, previous: &mut Option<String>) {
        if previous.as_deref() != Some(message) {
            println!(
                "{}",
                serde_json::json!({
                    "event": "node_authority_observation",
                    "set_uid": self.cohort.allocation.resource_uid,
                    "pod_uid": self.pod_uid,
                    "message": message,
                })
            );
            *previous = Some(message.into());
        }
    }
}

/// Compose the API consumer and native host in the same original process.
pub async fn run_host(
    config: crate::Config,
    client: Client,
    stop: impl Future<Output = crate::Result<()>>,
) -> crate::Result<crate::Outcome> {
    config.validate()?;
    if config.schema_version == crate::Lifetime::DisposablePair as u32 {
        return pairs::run(config, client, stop).await.map_err(crate::err);
    }
    let binding = config
        .authority
        .as_ref()
        .ok_or("missing Kubernetes Node authority binding")?;
    let mut observer =
        NodeAuthority::new(client, binding.cohort.clone(), &binding.pod_uid).map_err(crate::err)?;
    let (local, requests) = crate::authority::channel(Duration::from_secs(3))?;
    let (shutdown, mut stopping) = tokio::sync::watch::channel(false);
    let native_shutdown = shutdown.clone();
    let native = async {
        let stop = async {
            let result = stop.await;
            native_shutdown.send_replace(true);
            result
        };
        let result = crate::run(config, stop, Some(requests)).await;
        shutdown.send_replace(true);
        result
    };
    let observe = observer.run(
        &local,
        async move {
            while !*stopping.borrow_and_update() {
                if stopping.changed().await.is_err() {
                    break;
                }
            }
        },
        Duration::from_secs(1),
    );
    let (native, observed) = tokio::join!(native, observe);
    observed.map_err(crate::err)?;
    native
}
