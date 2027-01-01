use std::{net::SocketAddrV4, time::Duration};

use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use kuberic_fm::{ListenerBinding, Phase, State, Status};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot, watch, Mutex},
    task::JoinHandle,
};

use crate::{Allocation, BackendAdmission, CommittedSwitchover, FrozenCohort, SwitchoverStatus};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FmObservation {
    pub cohort: FrozenCohort,
    pub status: Status,
    pub joined: bool,
    pub native_work: Option<kuberic_fm::NativeProposal>,
}

impl FmObservation {
    pub(crate) fn primary_index(&self) -> Result<usize> {
        ensure!(
            self.status.deployment == self.cohort.allocation.deployment,
            "native status changed the original deployment"
        );
        if let Some(completed) = &self.status.completed_configuration {
            let mut identities = std::collections::BTreeSet::new();
            ensure!(
                self.status.configuration_epoch == Some(completed.configuration_epoch)
                    && self.status.primary_node_id == completed.primary_node_id
                    && completed.configuration_epoch > 0
                    && (2..=3).contains(&completed.members.len())
                    && (self.status.phase != Phase::Serving || completed.members.len() == 3)
                    && completed.members.contains_key(&completed.primary_node_id)
                    && completed.members.iter().all(|(node, replica)| {
                        self.cohort.allocation.nodes.iter().any(|original| &original.node_id == node)
                            && replica.replica_id >= 0
                            && replica.replica_instance > 0
                            && identities.insert(replica.replica_id)
                    }),
                "native completed membership contradicts its epoch, Primary or original replica identities"
            );
        } else {
            ensure!(
                self.status.configuration_epoch.is_none()
                    && !matches!(
                        self.status.phase,
                        Phase::Serving | Phase::Restoring | Phase::Switching
                    ),
                "native publication has no exact completed membership"
            );
        }
        self.cohort
            .allocation
            .nodes
            .iter()
            .position(|node| node.node_id == self.status.primary_node_id)
            .context("native status selected a foreign primary")
    }
}

#[async_trait]
pub trait FmApi: Send + Sync {
    async fn pair_event(
        &self,
        _cohort: &FrozenCohort,
        _event: kuberic_fm::PairEvent,
    ) -> Result<()> {
        bail!("FM does not support pair events")
    }
    async fn bind_pair(
        &self,
        _cohort: &FrozenCohort,
        _assignment: &kuberic_fm::PairReplacement,
    ) -> Result<()> {
        bail!("FM does not support replacement bindings")
    }
    fn holder_id(&self) -> String;
    /// Pin the first observed owner per UID; re-reading cannot adopt a newer term.
    async fn owner_scope(
        &self,
        uid: &str,
        observed: Option<&crate::NativeOwner>,
    ) -> Option<crate::NativeOwner>;
    async fn listener_address(&self) -> Result<Option<SocketAddrV4>>;
    /// Reserve only before first allocation persistence and resource creation.
    async fn reserve(&self, allocation: &Allocation) -> Result<()>;
    async fn allocation(&self) -> Result<Option<Allocation>>;
    async fn observe(&self) -> Result<Option<FmObservation>>;
    async fn start(&self, cohort: &FrozenCohort) -> Result<()>;
    async fn recover(
        &self,
        _cohort: &FrozenCohort,
        _owner: &crate::NativeOwner,
        _recovery: kuberic_fm::Recovery,
    ) -> Result<()> {
        bail!("native recovery is not enabled for this backend")
    }
    async fn propose_switchover(
        &self,
        cohort: &FrozenCohort,
        target_node_id: &str,
        previous_configuration_epoch: i64,
    ) -> Result<kuberic_fm::Switchover>;
    async fn accept_switchover(&self, accepted: &CommittedSwitchover) -> Result<()>;
    async fn shutdown(&self, cohort: &FrozenCohort) -> Result<()>;
    async fn join(&self, cohort: &FrozenCohort) -> Result<()>;
    async fn invalidate(&self, cohort: &FrozenCohort, reason: &str) -> Result<()>;
    async fn accept_native(&self, proposal: &kuberic_fm::NativeProposal) -> Result<()>;
}

struct Session {
    events: mpsc::Sender<Result<kuberic_fm::PairEvent>>,
    queued: Option<kuberic_fm::PairEvent>,
    listener_address: SocketAddrV4,
    cohort: FrozenCohort,
    status: watch::Receiver<Status>,
    task: Option<JoinHandle<Result<()>>>,
    shutdown: Option<oneshot::Sender<()>>,
    invalidation: Option<oneshot::Sender<String>>,
    switchover: mpsc::Sender<kuberic_fm::SwitchoverRequest>,
    prepared_switchovers: Vec<kuberic_fm::SwitchoverProposal>,
    failure: Option<String>,
    native_work: mpsc::Receiver<kuberic_fm::NativeWork>,
    pending_native: Option<kuberic_fm::NativeWork>,
    pending_switchover_result: Option<oneshot::Receiver<Result<()>>>,
}

enum ReservedListener {
    Native(ListenerBinding),
    Discovery(TcpListener),
}

impl ReservedListener {
    fn local_addr(&self) -> Result<SocketAddrV4> {
        match self {
            Self::Native(listener) => listener.local_addr(),
            Self::Discovery(listener) => match listener.local_addr()? {
                std::net::SocketAddr::V4(address) => Ok(address),
                _ => bail!("FM discovery requires an IPv4 listener"),
            },
        }
    }
}

/// One original FM session. The caller must shut down its nodes and explicitly
/// join this owner; dropping an observer is not a physical cleanup receipt.
#[must_use]
pub struct ProcessFm {
    resume_activation: kuberic_fm::ActivationRecovery,
    admission: BackendAdmission,
    session: Mutex<Option<Session>>,
    listener: Mutex<Option<ReservedListener>>,
    holder_id: uuid::Uuid,
    notify: std::sync::Arc<dyn Fn() -> Result<()> + Send + Sync>,
}

impl Default for ProcessFm {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessFm {
    pub fn new() -> Self {
        Self {
            resume_activation: Default::default(),
            admission: BackendAdmission::default(),
            session: Mutex::new(None),
            listener: Mutex::new(None),
            holder_id: uuid::Uuid::new_v4(),
            notify: std::sync::Arc::new(|| Ok(())),
        }
    }

    pub(crate) fn with_activation_restart(
        mut self,
        policy: kuberic_fm::ActivationRecovery,
    ) -> Self {
        self.resume_activation = policy;
        self
    }

    pub fn with_listener(listener: impl Into<ListenerBinding>) -> Self {
        Self {
            listener: Mutex::new(Some(ReservedListener::Native(listener.into()))),
            ..Self::new()
        }
    }

    pub fn with_discovery_listener(listener: TcpListener) -> Self {
        Self {
            listener: Mutex::new(Some(ReservedListener::Discovery(listener))),
            ..Self::new()
        }
    }

    pub fn with_discovery_listener_owner(
        listener: TcpListener,
        holder_id: uuid::Uuid,
        notify: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            holder_id,
            notify: std::sync::Arc::new(notify),
            ..Self::with_discovery_listener(listener)
        }
    }

    pub fn with_listener_owner(
        listener: impl Into<ListenerBinding>,
        holder_id: uuid::Uuid,
        notify: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            holder_id,
            notify: std::sync::Arc::new(notify),
            ..Self::with_listener(listener)
        }
    }

    pub async fn shutdown(&self, cohort: &FrozenCohort) -> Result<()> {
        let mut session = self.session.lock().await;
        let session = session.as_mut().context("FM has not started")?;
        ensure!(
            session.cohort == *cohort,
            "shutdown targets a different cohort"
        );
        ensure!(
            session.failure.is_none(),
            "FM authority is already invalidated"
        );
        if let Some(shutdown) = session.shutdown.take() {
            if shutdown.send(()).is_err() {
                let error = "native FM shutdown receiver closed";
                session.failure = Some(error.into());
                bail!("{error}");
            }
        }
        Ok(())
    }

    pub async fn join(&self) -> Result<()> {
        let mut session = self.session.lock().await;
        let Some(session) = session.as_mut() else {
            return Ok(());
        };
        if let Some(task) = &mut session.task {
            let result = tokio::time::timeout(Duration::from_secs(45), task)
                .await
                .context("FM join timed out; original task ownership is retained")?;
            session.task = None;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => session.failure = Some(format!("{error:#}")),
                Err(error) => session.failure = Some(format!("FM task join failed: {error}")),
            }
        }
        if let Some(error) = &session.failure {
            bail!("{error}");
        }
        ensure!(
            session.status.borrow().phase == Phase::Stopped,
            "FM exited without native shutdown completion"
        );
        Ok(())
    }
}

#[async_trait]
impl FmApi for ProcessFm {
    async fn pair_event(&self, cohort: &FrozenCohort, event: kuberic_fm::PairEvent) -> Result<()> {
        let mut guard = self.session.lock().await;
        let session = guard.as_mut().context("missing pair session")?;
        ensure!(
            cohort.allocation.spec.disposable_pairs
                && &session.cohort == cohort
                && session.failure.is_none(),
            "foreign pair session"
        );
        // Work can reach the permit barrier after the event was queued but
        // before the FM reads it. Release that barrier even on a requeue.
        if matches!(event, kuberic_fm::PairEvent::RetireIdle { .. })
            && session
                .pending_native
                .as_ref()
                .is_some_and(|work| work.proposal.supersedable_idle_work())
        {
            session
                .pending_native
                .take()
                .unwrap()
                .suspend_idle()
                .await?;
        }
        if session.queued.as_ref() == Some(&event) {
            return Ok(());
        }
        ensure!(
            session.pending_native.is_none(),
            crate::StaleObservation::Premise
        );
        session
            .events
            .try_send(Ok(event.clone()))
            .map_err(|_| crate::StaleObservation::Premise)?;
        session.queued = Some(event);
        Ok(())
    }

    async fn bind_pair(
        &self,
        cohort: &FrozenCohort,
        assignment: &kuberic_fm::PairReplacement,
    ) -> Result<()> {
        let mut guard = self.session.lock().await;
        let session = guard.as_mut().context("missing pair session")?;
        ensure!(
            session.status.borrow().pair_replacement.as_ref() == Some(assignment)
                && session.failure.is_none(),
            "FM assignment is no longer current"
        );
        crate::pairs::validate_rebind(&session.cohort, cohort, assignment)?;
        session.cohort = cohort.clone();
        Ok(())
    }

    async fn owner_scope(
        &self,
        uid: &str,
        observed: Option<&crate::NativeOwner>,
    ) -> Option<crate::NativeOwner> {
        self.admission.owner_scope(uid, observed).await
    }

    fn holder_id(&self) -> String {
        self.holder_id.to_string()
    }

    async fn listener_address(&self) -> Result<Option<SocketAddrV4>> {
        if let Some(session) = self.session.lock().await.as_ref() {
            return Ok(Some(session.listener_address));
        }
        self.listener
            .lock()
            .await
            .as_ref()
            .map(ReservedListener::local_addr)
            .transpose()
    }

    async fn reserve(&self, allocation: &Allocation) -> Result<()> {
        self.admission.reserve(allocation).await
    }

    async fn allocation(&self) -> Result<Option<Allocation>> {
        Ok(self.admission.allocation().await)
    }

    async fn observe(&self) -> Result<Option<FmObservation>> {
        let mut session = self.session.lock().await;
        let Some(session) = session.as_mut() else {
            return Ok(None);
        };
        if session.pending_native.is_none() {
            match session.native_work.try_recv() {
                Ok(work) => session.pending_native = Some(work),
                Err(mpsc::error::TryRecvError::Empty) => {}
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    if !matches!(
                        session.status.borrow().phase,
                        Phase::Stopped | Phase::ControlUnknown
                    ) {
                        session.failure = Some(
                            "native authority event owner closed before certified shutdown".into(),
                        );
                    }
                }
            }
        }
        if let Some(result) = &mut session.pending_switchover_result {
            match result.try_recv() {
                Ok(result) => {
                    session.pending_switchover_result = None;
                    if let Err(error) = result {
                        session.failure =
                            Some(format!("native handoff acceptance failed: {error:#}"));
                    }
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
                Err(oneshot::error::TryRecvError::Closed) => {
                    session.pending_switchover_result = None;
                    session.failure = Some("native handoff acceptance owner closed".into());
                }
            }
        }
        if session.task.as_ref().is_some_and(JoinHandle::is_finished) {
            let task = session.task.take().context("missing finished FM task")?;
            match task.await {
                Ok(Ok(())) if session.status.borrow().phase == Phase::Stopped => {}
                Ok(Ok(())) => {
                    session.failure = Some("native FM exited without shutdown completion".into())
                }
                Ok(Err(error)) => session.failure = Some(format!("{error:#}")),
                Err(error) => session.failure = Some(format!("FM task failed: {error}")),
            }
        }
        let mut status = session
            .pending_native
            .as_ref()
            // Do not expose a replayed result until its parent CAS is accepted.
            .filter(|work| {
                !work.proposal.is_replayed_admission() && work.proposal.replayed_removal().is_none()
            })
            .map(|work| work.proposal.status().clone())
            .unwrap_or_else(|| session.status.borrow().clone());
        if let Some(error) = &session.failure {
            status.phase = Phase::ControlUnknown;
            status.service_endpoint = None;
            status.replication_endpoint = None;
            status.error = Some(error.clone());
        }
        Ok(Some(FmObservation {
            cohort: session.cohort.clone(),
            status,
            joined: session.task.is_none(),
            native_work: session
                .pending_native
                .as_ref()
                .map(|work| work.proposal.clone()),
        }))
    }

    async fn accept_native(&self, proposal: &kuberic_fm::NativeProposal) -> Result<()> {
        let mut session = self.session.lock().await;
        let session = session
            .as_mut()
            .context("original native session is unavailable")?;
        ensure!(
            session.failure.is_none(),
            "native work owner is already invalidated"
        );
        ensure!(
            session
                .pending_native
                .as_ref()
                .is_some_and(|work| &work.proposal == proposal),
            crate::StaleObservation::Premise
        );
        let work = session
            .pending_native
            .take()
            .context("missing retained native work")?;
        if let Err(error) = work.accept().await {
            session.failure = Some(format!("native acceptance failed: {error:#}"));
            return Err(error);
        }
        Ok(())
    }

    async fn shutdown(&self, cohort: &FrozenCohort) -> Result<()> {
        ProcessFm::shutdown(self, cohort).await
    }

    async fn propose_switchover(
        &self,
        cohort: &FrozenCohort,
        target_node_id: &str,
        previous_configuration_epoch: i64,
    ) -> Result<kuberic_fm::Switchover> {
        let mut session = self.session.lock().await;
        let session = session.as_mut().context("FM has not started")?;
        ensure!(
            session.cohort == *cohort
                && session.failure.is_none()
                && session.shutdown.is_some()
                && session
                    .task
                    .as_ref()
                    .is_some_and(|task| !task.is_finished()),
            "switchover requires the live original FM owner"
        );
        let (proposed, result) = oneshot::channel();
        ensure!(
            session.pending_native.is_none(),
            crate::StaleObservation::Premise
        );
        session
            .switchover
            .send(kuberic_fm::SwitchoverRequest::Propose {
                target_node_id: target_node_id.into(),
                previous_configuration_epoch,
                proposed,
            })
            .await
            .context("native switchover proposal receiver closed")?;
        tokio::pin!(result);
        let proposal = tokio::select! {
            biased;
            result = &mut result => result.context("native switchover proposal owner closed")??,
            work = session.native_work.recv() => {
                session.pending_native = Some(work.context("native authority event owner closed")?);
                return Err(crate::StaleObservation::Premise.into());
            }
        };
        if let Some(previous) = session.prepared_switchovers.iter().find(|previous| {
            previous.intent().target_node_id == target_node_id
                && previous.intent().previous_configuration_epoch == previous_configuration_epoch
        }) {
            ensure!(
                previous == &proposal,
                "native handoff evidence changed after proposal preparation"
            );
            return Ok(previous.intent().clone());
        }
        let intent = proposal.intent().clone();
        session.prepared_switchovers.retain(|previous| {
            previous.intent().previous_configuration_epoch == previous_configuration_epoch
        });
        session.prepared_switchovers.push(proposal);
        Ok(intent)
    }

    async fn accept_switchover(&self, committed: &CommittedSwitchover) -> Result<()> {
        let mut session = self.session.lock().await;
        let session = session.as_mut().context("FM has not started")?;
        ensure!(
            &session.cohort == committed.cohort()
                && session.failure.is_none()
                && session.shutdown.is_some()
                && session
                    .task
                    .as_ref()
                    .is_some_and(|task| !task.is_finished()),
            "handoff execution requires the live original FM owner"
        );
        let proposal = session
            .prepared_switchovers
            .iter()
            .find(|proposal| SwitchoverStatus::from(proposal.intent()) == *committed.intent())
            .context(
                "exact native handoff proposal is unavailable; reconstruction is unsupported",
            )?;
        ensure!(
            session.pending_native.is_none(),
            crate::StaleObservation::Premise
        );
        let mut result = if let Some(result) = session.pending_switchover_result.take() {
            result
        } else {
            let (accepted, result) = oneshot::channel();
            session
                .switchover
                .send(kuberic_fm::SwitchoverRequest::Accept {
                    proposal: Box::new(proposal.clone()),
                    accepted,
                })
                .await
                .context("native switchover acceptance receiver closed")?;
            result
        };
        tokio::select! {
            biased;
            accepted = &mut result => accepted.context("native switchover acceptance owner closed")?,
            work = session.native_work.recv() => {
                session.pending_native = Some(work.context("native authority event owner closed")?);
                session.pending_switchover_result = Some(result);
                Err(crate::StaleObservation::Premise.into())
            }
        }
    }

    async fn join(&self, cohort: &FrozenCohort) -> Result<()> {
        {
            let session = self.session.lock().await;
            ensure!(
                session
                    .as_ref()
                    .is_some_and(|session| session.cohort == *cohort),
                "FM join targets a different or absent original cohort"
            );
        }
        ProcessFm::join(self).await
    }

    async fn start(&self, cohort: &FrozenCohort) -> Result<()> {
        self.launch(cohort, None).await
    }

    async fn recover(
        &self,
        cohort: &FrozenCohort,
        owner: &crate::NativeOwner,
        recovery: kuberic_fm::Recovery,
    ) -> Result<()> {
        ensure!(
            owner.holder_id == self.holder_id()
                && kuberic_api::successor_of(owner, &cohort.allocation.fm),
            "recovery requires this holder's exact successor term"
        );
        self.launch(cohort, Some((owner, recovery))).await
    }

    async fn invalidate(&self, cohort: &FrozenCohort, reason: &str) -> Result<()> {
        self.invalidate_session(cohort, reason).await
    }
}

impl ProcessFm {
    async fn launch(
        &self,
        cohort: &FrozenCohort,
        takeover: Option<(&crate::NativeOwner, kuberic_fm::Recovery)>,
    ) -> Result<()> {
        self.admission.require(&cohort.allocation).await?;
        let mut session = self.session.lock().await;
        if let Some(existing) = session.as_ref() {
            ensure!(
                existing.cohort == *cohort,
                "one FM owner cannot adopt another cohort"
            );
            ensure!(
                existing.failure.is_none()
                    && existing
                        .task
                        .as_ref()
                        .is_some_and(|task| !task.is_finished())
                    && !matches!(
                        existing.status.borrow().phase,
                        Phase::ControlUnknown | Phase::Stopped
                    ),
                "original FM session is terminal; restart is unsupported"
            );
            return Ok(());
        }
        let mut config = cohort.fm_config()?;
        let recovery = if let Some((owner, recovery)) = takeover {
            config.fm.identity.instance = owner.instance;
            config.fm.generation = owner.generation;
            let scope = cohort.recovery_scope(owner, &recovery)?;
            Some((recovery, scope))
        } else {
            None
        };
        let mut reserved = self.listener.lock().await;
        let listener = match reserved.as_ref() {
            Some(ReservedListener::Native(listener)) => {
                listener.validate(config.fm.address)?;
                match reserved.take().context("missing reserved FM listener")? {
                    ReservedListener::Native(listener) => listener,
                    ReservedListener::Discovery(_) => unreachable!(),
                }
            }
            Some(ReservedListener::Discovery(_)) => {
                match reserved.take().context("missing discovery listener")? {
                    ReservedListener::Discovery(listener) => ListenerBinding::Forwarded {
                        listener,
                        advertised_address: config.fm.address,
                    },
                    ReservedListener::Native(_) => unreachable!(),
                }
            }
            None => TcpListener::bind(config.fm.address)
                .await
                .context("binding accepted FM listener")?
                .into(),
        };
        drop(reserved);
        let listener_address = listener.local_addr()?;
        let mut initial = State::new(config.clone())?.status();
        if recovery.is_some() {
            initial.phase = Phase::Recovering;
        }
        let (status, observed) = watch::channel(initial);
        let (shutdown, stopped) = oneshot::channel();
        let (invalidation, invalidated) = oneshot::channel();
        let (switchover, requests) = mpsc::channel(1);
        let (work, native_work) = mpsc::channel(1);
        let (events, pair_events) = mpsc::channel(1);
        let notify = self.notify.clone();
        let task = tokio::spawn(kuberic_fm::run_controlled(
            config,
            listener,
            async {
                stopped.await.context("FM shutdown owner dropped")?;
                Ok(())
            },
            async {
                match invalidated.await {
                    Ok(reason) => reason,
                    Err(_) => "live FM owner dropped".into(),
                }
            },
            requests,
            kuberic_fm::NativeControl {
                resume_activation: self.resume_activation,
                recovery,
                pair_events: cohort
                    .allocation
                    .spec
                    .disposable_pairs
                    .then_some(pair_events),
                work,
                notify: notify.clone(),
            },
            move |value| {
                status.send_replace(value.clone());
                (notify)()
            },
        ));
        *session = Some(Session {
            events,
            queued: None,
            listener_address,
            cohort: cohort.clone(),
            status: observed,
            task: Some(task),
            shutdown: Some(shutdown),
            invalidation: Some(invalidation),
            switchover,
            prepared_switchovers: Vec::new(),
            failure: None,
            native_work,
            pending_native: None,
            pending_switchover_result: None,
        });
        Ok(())
    }

    async fn invalidate_session(&self, cohort: &FrozenCohort, reason: &str) -> Result<()> {
        let mut session = self.session.lock().await;
        let Some(session) = session.as_mut() else {
            return Ok(());
        };
        ensure!(
            session.cohort == *cohort,
            "invalidation targets a different cohort"
        );
        if session.failure.is_none() {
            session.failure = Some(reason.into());
        }
        if let Some(invalidation) = session.invalidation.take() {
            invalidation.send(reason.into()).map_err(|_| {
                anyhow::anyhow!("native FM invalidation receiver is already closed")
            })?;
        }
        Ok(())
    }
}
