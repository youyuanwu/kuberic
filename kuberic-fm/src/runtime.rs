use std::{future::Future, time::Duration};

use anyhow::{bail, ensure, Context, Result};
use fube_node::control::wire::{self, Link};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    time::Instant,
};

use crate::{
    Config, ListenerBinding, NativeProposal, NativeWork, Phase, State, Status, SwitchoverProposal,
};
use std::sync::Arc;

pub struct NativeControl {
    pub work: mpsc::Sender<NativeWork>,
    pub notify: Arc<dyn Fn() -> Result<()> + Send + Sync>,
}

struct Acceptance {
    control: Option<NativeControl>,
    serial: u64,
}

impl Acceptance {
    fn next(&mut self) -> Result<u64> {
        self.serial = self
            .serial
            .checked_add(1)
            .context("native work sequence exhausted")?;
        Ok(self.serial)
    }

    async fn permit(&self, proposal: NativeProposal) -> Result<oneshot::Sender<Result<()>>> {
        let control = self
            .control
            .as_ref()
            .context("missing external native authority writer")?;
        let (accepted, permission) = oneshot::channel();
        let (completed, result) = oneshot::channel();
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
        permission
            .await
            .context("native work owner dropped before acceptance")?;
        Ok(completed)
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

async fn send_outbound(links: &[Option<Link>], outbound: crate::Outbound) -> Result<()> {
    links[outbound.node]
        .as_ref()
        .context("native command has no original node channel")?
        .send(outbound.message)
        .await
        .map_err(anyhow::Error::msg)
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
        requests,
        None,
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
    control: NativeControl,
    observe: impl FnMut(&Status) -> Result<()>,
) -> Result<()> {
    run_inner(
        config,
        listener.into(),
        shutdown,
        invalidated,
        requests,
        Some(control),
        observe,
    )
    .await
}

async fn run_inner(
    config: Config,
    listener: ListenerBinding,
    shutdown: impl Future<Output = Result<()>>,
    invalidated: impl Future<Output = String>,
    requests: mpsc::Receiver<SwitchoverRequest>,
    control: Option<NativeControl>,
    mut observe: impl FnMut(&Status) -> Result<()>,
) -> Result<()> {
    config.validate()?;
    ensure!(
        control.is_none() || config.schema_version == crate::Lifetime::FixedNode as u32,
        "disposable pairs require a standalone FM without an external authority writer"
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
                (shutdown, requests, control),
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
    control: (
        impl Future<Output = Result<()>>,
        mpsc::Receiver<SwitchoverRequest>,
        Option<NativeControl>,
    ),
    state: &mut State,
    links: &mut [Option<Link>],
    previous: &mut Option<Status>,
    observe: &mut impl FnMut(&Status) -> Result<()>,
) -> Result<()> {
    let started = Instant::now();
    let (shutdown, mut requests, control) = control;
    let mut acceptance = Acceptance { control, serial: 0 };
    let mut stopping = false;
    let mut admitted = [false; 3];
    tokio::pin!(shutdown);
    loop {
        let now = started.elapsed();
        if acceptance.control.is_some() {
            let serial = acceptance.next()?;
            if let Some(proposal) = state.propose_native_operation(serial, now)? {
                let completed = acceptance.permit(proposal.clone()).await?;
                let result = async {
                    let (outbound, response) =
                        state.accept_native_proposal(proposal, started.elapsed())?;
                    ensure!(
                        response.is_none(),
                        "native operation unexpectedly produced a reply"
                    );
                    for outbound in outbound {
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
        for outbound in state.poll_operation(started.elapsed())? {
            if acceptance.control.is_some() {
                let serial = acceptance.next()?;
                let proposal = state.propose_native_retry(serial, outbound, started.elapsed())?;
                let completed = acceptance.permit(proposal.clone()).await?;
                let result = async {
                    let (outbound, response) =
                        state.accept_native_proposal(proposal, started.elapsed())?;
                    ensure!(
                        response.is_none(),
                        "native retry unexpectedly produced a reply"
                    );
                    for outbound in outbound {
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
                let node = config.nodes.iter().position(|node| source.ip() == *node.address.ip());
                if let Some(node) = node.filter(|node| !admitted[*node] && !stopping) {
                    let channel = wire::accept(
                        stream,
                        wire::Role::Fm,
                        wire::deadline(),
                    ).await.map_err(anyhow::Error::msg)?;
                    links[node] = Some(Link::new(
                        channel,
                        config.fm.identity.native().map_err(anyhow::Error::msg)?,
                        config.nodes[node].identity.native().map_err(anyhow::Error::msg)?,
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
            let mut incoming = match link
                .receive(Instant::now() + Duration::from_millis(1))
                .await
            {
                Ok(Some(incoming)) => incoming,
                Ok(None) => continue,
                Err(error) => {
                    state
                        .disconnected(node)
                        .with_context(|| format!("original node {node} receive failed: {error}"))?;
                    link.close().await.map_err(anyhow::Error::msg)?;
                    *slot = None;
                    continue;
                }
            };
            let controlled = if acceptance.control.is_some() {
                let serial = acceptance.next()?;
                let proposal = state.propose_native_observation(
                    serial,
                    node,
                    &incoming.message,
                    started.elapsed(),
                )?;
                let completed = acceptance.permit(proposal.clone()).await?;
                Some((proposal, completed))
            } else {
                None
            };
            let result = async {
                let response = if let Some((proposal, _)) = &controlled {
                    let (outbound, response) =
                        state.accept_native_proposal(proposal.clone(), started.elapsed())?;
                    ensure!(
                        outbound.is_empty(),
                        "native observation unexpectedly dispatched a command"
                    );
                    response
                } else {
                    let proposal = state.propose_observation(node, &incoming.message)?;
                    state.accept_observation(proposal)?
                };
                if let Some(response) = response {
                    if let Some(reply) = incoming.reply.take() {
                        reply
                            .reply(
                                link.seal(response).map_err(anyhow::Error::msg)?,
                                wire::deadline(),
                            )
                            .await?;
                    } else {
                        ensure!(
                            wire::action(&response).map_err(anyhow::Error::msg)? != "NodeUpAck",
                            "NodeUp is missing its original correlated reply context"
                        );
                        link.send(response).await.map_err(anyhow::Error::msg)?;
                    }
                } else {
                    ensure!(
                        incoming.reply.is_none(),
                        "unexpected correlated native request"
                    );
                }
                publish(state, previous, observe)?;
                Ok(())
            }
            .await;
            if let Some((_, completed)) = controlled {
                finish_native(completed, result)?;
            } else {
                result?;
            }
        }
        publish(state, previous, observe)?;
    }
}
