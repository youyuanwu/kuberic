use std::{future::Future, time::Duration};

use anyhow::{bail, ensure, Context, Result};
use fube_node::control::wire::{self, Link};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    time::Instant,
};

use crate::{
    operations::{Delivery, Evidence},
    Config, Lifetime, ListenerBinding, NativeProposal, NativeWork, PairEvent, Phase, State, Status,
    SwitchoverProposal,
};
use std::sync::Arc;

pub struct NativeControl {
    pub work: mpsc::Sender<NativeWork>,
    pub notify: Arc<dyn Fn() -> Result<()> + Send + Sync>,
    pub pair_events: Option<mpsc::Receiver<Result<PairEvent>>>,
    pub recovery: Option<(crate::Recovery, crate::RecoveryScope)>,
}

struct Acceptance {
    control: Option<NativeControl>,
    serial: u64,
}

struct Controls {
    requests: mpsc::Receiver<SwitchoverRequest>,
    native: Option<NativeControl>,
    events: mpsc::Receiver<Result<PairEvent>>,
}

impl Acceptance {
    fn next(&mut self) -> Result<u64> {
        self.serial = self
            .serial
            .checked_add(1)
            .context("native work sequence exhausted")?;
        Ok(self.serial)
    }

    async fn permit(
        &self,
        proposal: NativeProposal,
        state: &mut State,
    ) -> Result<Option<oneshot::Sender<Result<()>>>> {
        let control = self
            .control
            .as_ref()
            .context("missing external native authority writer")?;
        let (accepted, permission) = oneshot::channel();
        let (completed, result) = oneshot::channel();
        let supersedable = proposal.supersedable_idle_work();
        control
            .work
            .send(NativeWork {
                proposal,
                accepted,
                completed: result,
            })
            .await
            .context("native authority observer closed")?;
        (control.notify)()?;
        let accepted = match state.idle_permit_budget() {
            Some(budget) => tokio::time::timeout(budget, permission)
                .await
                .context("Idle authority acceptance timed out")?,
            None => permission.await,
        }
        .context("native work owner dropped before acceptance")?;
        if !accepted {
            ensure!(supersedable, "cannot suspend unrelated native work");
            finish_native(completed, state.suspend_idle())?;
            return Ok(None);
        }
        Ok(Some(completed))
    }
}

fn finish_native(completed: oneshot::Sender<Result<()>>, result: Result<()>) -> Result<()> {
    match result {
        Ok(()) => completed
            .send(Ok(()))
            .map_err(|_| anyhow::anyhow!("native result owner dropped after execution")),
        Err(error) => {
            if completed.send(Err(anyhow::anyhow!("{error:#}"))).is_err() {
                bail!("{error:#}; native result owner dropped");
            }
            Err(error)
        }
    }
}

async fn send_outbound(links: &[Option<Link>], outbound: Delivery) -> Result<()> {
    let link = links[outbound.node]
        .as_ref()
        .context("native command has no original node channel")?;
    outbound.send(link, None).await
}

fn transport_loss(error: &wire::Failure) -> bool {
    matches!(
        error,
        wire::Failure::Io(_)
            | wire::Failure::Native(furpc::Error::Transport { .. } | furpc::Error::Closed)
    )
}

/// Pinned fube can report a retired one-way response slot as Invalid("Closed")
/// after validating the source. Never treat other validation errors as EOF.
pub fn closed_one_way(link: &Link, error: &str) -> bool {
    error == "Closed" && link.terminal_error().as_ref().is_some_and(transport_loss)
}

pub enum SwitchoverRequest {
    Propose {
        target_node_id: String,
        previous_configuration_epoch: i64,
        proposed: oneshot::Sender<Result<SwitchoverProposal>>,
    },
    Accept {
        proposal: Box<SwitchoverProposal>,
        accepted: oneshot::Sender<Result<()>>,
    },
}

fn publish(
    state: &State,
    previous: &mut Option<Status>,
    observe: &mut impl FnMut(&Status) -> Result<()>,
) -> Result<()> {
    let status = state.status();
    if previous.as_ref() != Some(&status) {
        observe(&status)?;
        *previous = Some(status);
    }
    Ok(())
}

/// Serve the original three connections until requested native deletion and
/// subsequent node disconnects. The caller, not the FM, owns the node processes.
pub async fn run(
    config: Config,
    listener: impl Into<ListenerBinding>,
    shutdown: impl Future<Output = Result<()>>,
    observe: impl FnMut(&Status) -> Result<()>,
) -> Result<()> {
    let (_, requests) = mpsc::channel(1);
    run_guarded(
        config,
        listener,
        shutdown,
        std::future::pending(),
        requests,
        observe,
    )
    .await
}

/// Standalone, trusted local process owner only. The native channels cannot
/// supply physical termination evidence.
pub async fn run_with_pair_events(
    config: Config,
    listener: impl Into<ListenerBinding>,
    shutdown: impl Future<Output = Result<()>>,
    events: mpsc::Receiver<Result<PairEvent>>,
    observe: impl FnMut(&Status) -> Result<()>,
) -> Result<()> {
    ensure!(
        config.schema_version == Lifetime::DisposablePair as u32,
        "pair events require standalone schema 2"
    );
    run_inner(
        config,
        listener.into(),
        shutdown,
        std::future::pending(),
        Controls {
            requests: mpsc::channel(1).1,
            native: None,
            events,
        },
        observe,
    )
    .await
}

/// Invalidation stops new FM intent and withdraws publication. It does not
/// certify that a remote application writer has stopped.
pub async fn run_guarded(
    config: Config,
    listener: impl Into<ListenerBinding>,
    shutdown: impl Future<Output = Result<()>>,
    invalidated: impl Future<Output = String>,
    requests: mpsc::Receiver<SwitchoverRequest>,
    observe: impl FnMut(&Status) -> Result<()>,
) -> Result<()> {
    run_inner(
        config,
        listener.into(),
        shutdown,
        invalidated,
        Controls {
            requests,
            native: None,
            events: mpsc::channel(1).1,
        },
        observe,
    )
    .await
}

pub async fn run_controlled(
    config: Config,
    listener: impl Into<ListenerBinding>,
    shutdown: impl Future<Output = Result<()>>,
    invalidated: impl Future<Output = String>,
    requests: mpsc::Receiver<SwitchoverRequest>,
    mut control: NativeControl,
    observe: impl FnMut(&Status) -> Result<()>,
) -> Result<()> {
    ensure!(
        (config.schema_version == Lifetime::DisposablePair as u32) == control.pair_events.is_some(),
        "pair owner channel must match the FM lifetime"
    );
    let events = control
        .pair_events
        .take()
        .unwrap_or_else(|| mpsc::channel(1).1);
    run_inner(
        config,
        listener.into(),
        shutdown,
        invalidated,
        Controls {
            requests,
            native: Some(control),
            events,
        },
        observe,
    )
    .await
}

async fn run_inner(
    config: Config,
    listener: ListenerBinding,
    shutdown: impl Future<Output = Result<()>>,
    invalidated: impl Future<Output = String>,
    controls: Controls,
    mut observe: impl FnMut(&Status) -> Result<()>,
) -> Result<()> {
    config.validate()?;
    ensure!(
        !config.retry_failed_idle || controls.native.is_some(),
        "Idle retirement requires an external authority writer"
    );
    let listener = listener.into_listener(config.fm.address)?;
    let mut state = State::new(config.clone())?;
    let mut links = vec![None; 3];
    let mut previous = None;
    let result = {
        tokio::pin!(invalidated);
        tokio::select! {
            biased;
            reason = &mut invalidated => Err(anyhow::anyhow!("FM authority invalidated: {reason}")),
            result = drive(
                &config,
                listener,
                (shutdown, controls),
                &mut state,
                &mut links,
                &mut previous,
                &mut observe,
            ) => result,
        }
    };
    let mut failures = Vec::new();
    if let Err(error) = result {
        state.fail(format!("{error:#}"));
        failures.push(format!("{error:#}"));
        if let Err(error) = publish(&state, &mut previous, &mut observe) {
            failures.push(format!("reporting control uncertainty: {error:#}"));
        }
    }
    for (node, link) in links.into_iter().enumerate() {
        if let Some(link) = link {
            if let Err(error) = link.close().await {
                failures.push(format!("closing original node {node} channel: {error}"));
            }
        }
    }
    if !failures.is_empty() {
        bail!("{}", failures.join("; "));
    }
    Ok(())
}

async fn drive(
    config: &Config,
    listener: TcpListener,
    control: (impl Future<Output = Result<()>>, Controls),
    state: &mut State,
    links: &mut [Option<Link>],
    previous: &mut Option<Status>,
    observe: &mut impl FnMut(&Status) -> Result<()>,
) -> Result<()> {
    let started = Instant::now();
    let pairs = config.schema_version == Lifetime::DisposablePair as u32;
    let (shutdown, controls) = control;
    let Controls {
        mut requests,
        native,
        mut events,
    } = controls;
    let mut acceptance = Acceptance {
        control: native,
        serial: 0,
    };
    let mut stopping = false;
    let mut admitted = [false; 3];
    if let Some((recovery, scope)) = acceptance
        .control
        .as_mut()
        .and_then(|control| control.recovery.take())
    {
        let recovered = tokio::time::timeout(
            Duration::from_secs(45),
            recovery.negotiate(config, &listener, links, state, scope),
        )
        .await
        .with_context(|| {
            let missing_primary = config.nodes.iter().zip(links.iter()).any(|(node, link)| {
                node.identity.id == recovery.expected.primary_node_id && link.is_none()
            });
            if missing_primary && recovery.pending_removal.is_some() && recovery.primary_removed() {
                format!(
                    "FM recovery deadline: candidate {} did not connect for promotion replay; native write access may still be granted",
                    recovery.expected.primary_node_id
                )
            } else if missing_primary && recovery.pending_removal.is_some() {
                format!(
                    "FM recovery deadline: Primary {} did not connect for removal replay; native write access may still be granted",
                    recovery.expected.primary_node_id
                )
            } else if missing_primary && recovery.pending_admission.is_some() {
                format!(
                    "FM recovery deadline: Primary {} did not connect for admission replay; native write access may still be granted",
                    recovery.expected.primary_node_id
                )
            } else if missing_primary && recovery.pending_build.is_some() {
                format!(
                    "FM recovery deadline: Primary {} did not connect for build replay",
                    recovery.expected.primary_node_id
                )
            } else {
                "FM recovery deadline".to_string()
            }
        })??;
        let needs_bootstrap =
            recovery.pending_build.is_some() && recovered.status().bootstrapped_nodes == 2;
        let replayed = if recovered.phase() == Phase::Reconfiguring {
            // Both survivors still have the original membership. Dispatch
            // through the ordinary proposal barrier, not as a replayed result.
            publish(&recovered, previous, observe)?;
            None
        } else if let Some(idle) = recovery.retiring_idle() {
            Some((
                idle.before.clone(),
                crate::native::NativeDecision::ReplayedIdle(Box::new(idle.exit.clone())),
            ))
        } else {
            recovery
                .pending_admission
                .or(recovery.pending_removal)
                .map(|before| {
                    let decision = match recovery.removed {
                        Some(removed) => {
                            crate::native::NativeDecision::ReplayedRemoval(Box::new(removed))
                        }
                        None => crate::native::NativeDecision::ReplayedAdmission,
                    };
                    (*before, decision)
                })
        };
        if let Some((before, decision)) = replayed {
            // Replay proved execution. The parent still holds C and T until
            // the reconciler commits the result and releases this barrier.
            let proposal = NativeProposal::new(
                acceptance.next()?,
                config,
                before,
                recovered.authority_projection(),
                recovered.status(),
                None,
                decision,
            );
            let permit = acceptance
                .permit(proposal, state)
                .await?
                .context("replay suspended")?;
            let result = if links.iter().zip(&config.nodes).all(|(link, node)| {
                if recovery.expected.members.contains_key(&node.identity.id) {
                    link.as_ref().is_some_and(Link::is_live)
                } else {
                    link.is_none()
                }
            }) {
                publish(&recovered, previous, observe)
            } else {
                Err(anyhow::anyhow!(
                    "lost a survivor before configuration acceptance"
                ))
            };
            finish_native(permit, result)?;
        }
        *state = recovered;
        // A bound but unregistered successor still has to bootstrap. A removed
        // slot stays closed until an accepted replacement event.
        admitted = std::array::from_fn(|i| !needs_bootstrap || links[i].is_some());
    }
    tokio::pin!(shutdown);
    loop {
        let now = started.elapsed();
        if acceptance.control.is_some() {
            let serial = acceptance.next()?;
            if let Some(proposal) = state.propose_native_operation(serial, now)? {
                let Some(completed) = acceptance.permit(proposal.clone(), state).await? else {
                    continue;
                };
                let result = async {
                    let outcome = state.accept_native_work(proposal, started.elapsed())?;
                    ensure!(
                        outcome.response.is_none(),
                        "native operation unexpectedly produced a reply"
                    );
                    for outbound in outcome.outbound {
                        send_outbound(links, outbound).await?;
                    }
                    publish(state, previous, observe)?;
                    Ok(())
                }
                .await;
                finish_native(completed, result)?;
            }
        } else if let Some(proposal) = state.propose_operation()? {
            state.accept_operation(proposal, now)?;
        }
        for outbound in state.poll_delivery(started.elapsed())? {
            if acceptance.control.is_some() {
                let serial = acceptance.next()?;
                let proposal = state.propose_native_retry(serial, outbound, started.elapsed())?;
                let Some(completed) = acceptance.permit(proposal.clone(), state).await? else {
                    continue;
                };
                let result = async {
                    let outcome = state.accept_native_work(proposal, started.elapsed())?;
                    ensure!(
                        outcome.response.is_none(),
                        "native retry unexpectedly produced a reply"
                    );
                    for outbound in outcome.outbound {
                        send_outbound(links, outbound).await?;
                    }
                    Ok(())
                }
                .await;
                finish_native(completed, result)?;
            } else {
                send_outbound(links, outbound).await?;
            }
        }
        publish(state, previous, observe)?;
        if state.phase() == Phase::Stopped {
            return Ok(());
        }
        tokio::select! {
            Some(event) = events.recv(), if !stopping => {
                let event = event?;
                let (receipt, replacing) = match &event {
                    PairEvent::Terminated(receipt) => (receipt, false),
                    PairEvent::RetireIdle { idle } => (idle, false),
                    PairEvent::Replace { predecessor, .. } => (predecessor, true),
                };
                if state.superseded(receipt) {
                    continue;
                }
                let node = config.nodes.iter().position(|node| node.identity.id == receipt.placement.identity.id)
                    .context("foreign pair event")?;
                let proposal = state.propose_native_pair(acceptance.next()?, event, started.elapsed())?;
                let permit = if acceptance.control.is_some() {
                    acceptance.permit(proposal.clone(), state).await?
                } else { None };
                let result = async {
                    state.accept_native_work(proposal, started.elapsed())?;
                    if replacing {
                        ensure!(links[node].is_none(), "predecessor link still retained");
                        admitted[node] = false;
                    } else {
                        if let Some(link) = links[node].take() {
                            link.close().await.map_err(anyhow::Error::msg)?;
                        }
                    }
                    publish(state, previous, observe)
                }.await;
                if let Some(permit) = permit {
                    finish_native(permit, result)?;
                } else {
                    result?;
                }
            }
            Some(request) = requests.recv(), if !stopping => {
                match request {
                    SwitchoverRequest::Propose {
                        target_node_id,
                        previous_configuration_epoch,
                        proposed,
                    } => {
                        if proposed.is_closed() {
                            eprintln!("{}", serde_json::json!({
                                "event": "handoff_proposal_cancelled",
                                "reason": "request owner requeued before native proposal evaluation"
                            }));
                            continue;
                        }
                        let result = state.propose_switchover(
                            &target_node_id,
                            previous_configuration_epoch,
                        ).and_then(|proposal| {
                            proposal.context("handoff is already accepted by the native session")
                        });
                        if proposed.send(result).is_err() {
                            eprintln!("{}", serde_json::json!({
                                "event": "handoff_proposal_cancelled",
                                "reason": "request owner requeued during native proposal evaluation"
                            }));
                        }
                    }
                    SwitchoverRequest::Accept { proposal, accepted } => {
                        let result = state.accept_switchover(*proposal, started.elapsed());
                        publish(state, previous, observe)?;
                        accepted.send(result)
                            .map_err(|_| anyhow::anyhow!("switchover request owner dropped before acceptance"))?;
                    }
                }
            }
            result = &mut shutdown, if !stopping => {
                result?;
                let proposal = state.propose_shutdown()?;
                state.accept_shutdown(proposal, started.elapsed())?;
                stopping = true;
            }
            accepted = listener.accept() => {
                let (stream, source) = accepted?;
                let node = (0..config.nodes.len()).find(|index| source.ip() == *state.placement(*index).address.ip());
                if let Some(node) = node.filter(|node| !admitted[*node] && !stopping) {
                    let channel = wire::accept(
                        stream,
                        wire::Role::Fm,
                        wire::deadline(),
                    ).await.map_err(anyhow::Error::msg)?;
                    links[node] = Some(Link::new(
                        channel,
                        config.fm.identity.native().map_err(anyhow::Error::msg)?,
                        state.placement(node).identity.native().map_err(anyhow::Error::msg)?,
                        config.generation()?,
                    ).map_err(anyhow::Error::msg)?);
                    admitted[node] = true;
                } else {
                    eprintln!("{}", serde_json::json!({
                        "event": "connection_rejected",
                        "source": source.to_string(),
                        "reason": "unconfigured, duplicate or shutdown connection; reconnect is unsupported"
                    }));
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(5)) => {}
        }
        for (node, slot) in links.iter_mut().enumerate() {
            let Some(link) = slot.clone() else {
                continue;
            };
            let incoming = match link
                .receive_checked(Instant::now() + Duration::from_millis(1))
                .await
            {
                Ok(Some(incoming)) => incoming,
                Ok(None) => continue,
                Err(error) => {
                    let lost = match &error {
                        wire::ReceiveError::Invalid(reason) => {
                            pairs && closed_one_way(&link, reason)
                        }
                        wire::ReceiveError::Transport(cause) => transport_loss(cause),
                    };
                    ensure!(lost, "node {node} native channel failed: {error}");
                    state
                        .disconnected(node)
                        .with_context(|| format!("original node {node} receive failed: {error}"))?;
                    link.close().await.map_err(anyhow::Error::msg)?;
                    *slot = None;
                    continue;
                }
            };
            let (evidence, reply) = Evidence::receive(node, &link, incoming).await?;
            let observation = state.propose_report(&evidence)?;
            let (response, completed) = if acceptance.control.is_some() {
                let serial = acceptance.next()?;
                let proposal =
                    state.propose_native_report(serial, observation, started.elapsed())?;
                let Some(completed) = acceptance.permit(proposal.clone(), state).await? else {
                    continue;
                };
                let response = state
                    .accept_native_work(proposal, started.elapsed())
                    .and_then(|outcome| {
                        ensure!(
                            outcome.outbound.is_empty(),
                            "native observation unexpectedly dispatched a command"
                        );
                        Ok(outcome.response)
                    });
                (response, Some(completed))
            } else {
                (state.accept_report(observation), None)
            };
            let result = async {
                if let Some(response) = response? {
                    if let Err(error) = response.send(&link, reply).await {
                        if !pairs
                            || !link.terminal_error().as_ref().is_some_and(transport_loss)
                                && !state.is_lost_pair(node)
                        {
                            return Err(error);
                        }
                        state
                            .disconnected(node)
                            .with_context(|| format!("node {node} reply failed: {error}"))?;
                        link.close().await.map_err(anyhow::Error::msg)?;
                        *slot = None;
                    }
                } else {
                    ensure!(reply.is_none(), "unexpected correlated native request");
                }
                publish(state, previous, observe)?;
                Ok(())
            }
            .await;
            if let Some(completed) = completed {
                finish_native(completed, result)?;
            } else {
                result?;
            }
        }
        publish(state, previous, observe)?;
    }
}
