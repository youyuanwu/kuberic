//! Read-only parent authority consumption; no owner claims or FM policy.

use anyhow::{ensure, Context, Result};
use kube::{Api, Client, ResourceExt};
use kuberic_node::authority::{FmSession, LocalAuthority, NodeInstance};

use crate::{authority::AuthorityView, FrozenCohort, KubericSet, NativeOwner};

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
            crate::plan::component(&cohort.allocation.resource_uid)
                && crate::plan::component(&cohort.allocation.resource_name)
                && crate::plan::component(&cohort.allocation.namespace)
                && cohort.bindings.iter().all(|binding| {
                    crate::plan::component(&binding.pod_uid)
                        && crate::plan::component(&binding.config_map_uid)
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
        AuthorityView::new(set)?;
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
        let set = self
            .sets
            .get(&self.cohort.allocation.resource_name)
            .await
            .context("reading canonical Node authority")?;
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
        let set = self
            .sets
            .get(&self.cohort.allocation.resource_name)
            .await
            .context("revalidating canonical Node authority before authorization")?;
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
}
