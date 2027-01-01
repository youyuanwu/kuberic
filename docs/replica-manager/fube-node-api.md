# Kuberic Node integration with `ControlledNode`

[Architecture and decisions](fube-replica-host.md) | [Upstream contract](../../fube/docs/cluster/ExternalRaDispatch.md) | [Recovery cases](validation.md)

At the [current fube pin](fube-node-compatibility.md),
[`ControlledNode`](../../fube/crates/libs/fube-node/src/control/controlled.rs)
owns configured-link dispatch for both Kuberic Node lifetimes. The FM,
application runtime, Kubernetes observer and supervisor remain separate.
This guide describes the configured API. The pin also provides
[`LogicalNode`](fm-handover.md#r10-recovery-contract) as a separate
attachment profile, not a mode of `rebind_fm`. Fresh disposable pairs can
[opt in](../../kuberic-operator/README.md#logical-fm-routing). In that profile
only `LogicalNode` reads FM frames; Kuberic still owns peer link input.

## Bootstrap and ownership

Keep `Targets::bootstrap_fresh` for Kuberic's empty, in-memory Node.
The [executor-driven startup path](fube-node-compatibility.md#what-the-new-pin-covers)
is an alternative, not a second handshake. Do not attach an FMM session
or import restart inventory for a replacement Pod.

[Host startup](../../kuberic-node/src/lib.rs) attaches after
`NodeUp`, `Node::new_with_fm_authority`, `bind_peers` and
`apply_fresh_node_up_ack`, before starting the application or admitting
ordinary work. Use the existing in-memory store and validated placements.
The host retains the raw Node only until attachment succeeds:

```rust
use fube_node::control::{dispatch::{Destination, ManagerId}, ControlledNode};

// The caller retains the link handles for reading incoming frames.
let (owner, fm_id) = match ControlledNode::new(node, ingress, description, &fm_link) {
    Ok(attached) => attached,
    Err(error) => {
        // Restore the host's cleanup owner before propagating failure.
        self.unattached = Some(error.node);
        return Err(error.reason);
    }
};
let owner = self.node.insert(owner);
let peer_id = owner.register_peer(&peer_identity, peer_link.clone())?;
owner.start(&config.package, &config.application, &config.parameters)?;
```

This excerpt shows the call order for one peer; register every configured
peer. After attachment the owner cannot be detached. Retain it for cleanup
even if registration or startup fails. Keep the store handle, process
supervision, addresses, link readers and host-held input in Kuberic.
Do not also run `Adapter`, process raw receipts or create a second
`LfumUploadState`. `Adapter` and `ControlledNode` share fube's dispatch core.

## Drive loop

The [drive loop](../../kuberic-node/src/dispatch.rs) runs in one task
owning the mutable `ControlledNode`. Each turn:

1. Call `drive()` for local Hosting, RAP and RA execution. Preserve the
   disposable-pair exit check using `process_status()`. Call `collect(now)`
   to process receipts without scheduling new work or starting writes.
2. Process validated authority and peer changes before issuing new work.
   On FM loss or revocation, call `revoke_fm` before the next `advance`.
   Withholding the route alone still allows an active owner to retire an
   obsolete FM head. Check `pending()` **and** host-held frames, connection
   tasks and grants. An empty `offers()` list is not a drain.
3. Call `advance(now)` for eligible timers and inventory uploads. Admit
   bounded input and select an authorized offer. The owner checks native
   eligibility and binding validity again before submission.
4. Poll `next_event()` alongside link reads, observer updates, shutdown
   and the next drive deadline. Release that mutable borrow before calling
   another owner method. Keep polling during drain and closure, even with
   no offers. Cancelling the waiter does not cancel owned work.

The following excerpt illustrates route selection. `authorized_peers` is
Kuberic's set of validated `(NodeInstance, BindingId)` pairs. The host
chooses fairly among eligible queues and supplies an absolute deadline.

```rust
for offer in owner.offers() {
    let route = match &offer.destination {
        Destination::Manager(ManagerId::Fm) => authorized_fm,
        Destination::Manager(ManagerId::Fmm) => None,
        Destination::Peer(target) => authorized_peers.iter()
            .find(|(peer, _)| peer == target)
            .map(|(_, id)| *id),
    };
    if let Some(binding) = route {
        owner.start_send(offer.id, binding, until)?;
        break;
    }
}
```

`PendingAction` describes the operation, destination, kind and scope.
Its `ActionId` is local to one owner. `BindingId` identifies one physical
link lifetime, not just an address or incarnation. The caller never takes
the payload or supplies a completion. There is one ordinary send in flight,
one FM reply FIFO and one shared peer reply FIFO. Do not bypass a blocked
head. A full destination FIFO can stall later receipts; record occupancy and
the blocked route and enforce drain and shutdown deadlines.

### Input and events

Pass original frames to [`admit_fm` or `admit_peer`](../../fube/crates/libs/fube-node/src/control/controlled/incoming.rs)
with the binding on which they arrived. `Admission::Accepted` transfers
ownership, not proof of application. On `Admission::Retained(frame)`,
retain the exact frame and retry it on that binding before reading the
next one. Never submit it on a replacement link. Fube tracks admitted
peer commands, semantic ACKs and generation exchanges internally.

| `ControlEvent` | Kuberic response |
| --- | --- |
| `NotSubmitted(id)` | Only the reservation was released. Recheck the route and wait for an eligible offer. |
| `Written(id)` | Local write only. Do not complete FM intent, count a vote or clear semantic ACKs. |
| `WriteFailed { action, binding, error }` | Record uncertainty. An ambiguous FM send blocks rebind and fails the disposable pair. For a peer, fence the link; do not infer death or retry on another route. |
| `Closed(id)` | The owner joined that exact link. This does not settle an ambiguous write or prove process termination. |
| `ProposalApplied`, `GenerationReply`, `Upload(id)` | Advance negotiation using `fm_session()`, `generation_state()` and pending exchanges. None alone proves takeover. |

Handle `next_event()` errors separately from events. Encoding and other
pre-submission errors can leave the action pending. Do not busy-loop on
a permanent error. Observe `peer_command_error()` separately from link
loss. A matching applied ACK, not `Written`, clears a pending report.

## Peer replacement

Keep [Kuberic's assignment checks](../../kuberic-node/src/replacement.rs):
verified predecessor termination, exact survivors, committed assignment
and matching local removal epoch. Freeze the old route, account for
host-held input, call `retire_peer_link(old_id, until)` and wait for
`Closed(old_id)`. A same-incarnation reconnect needs a fresh binding;
changing the incarnation additionally requires the native fence.

Call [`replace_peer_after_fencing(&old, placement)`](../../fube/crates/libs/fube-node/src/control/controlled/bindings.rs#L228-L282).
Match `PeerReplacementError`, not a diagnostic string:

- `Busy`: drive outstanding work and retry within the original deadline.
  This includes transient RA capacity refusal.
- `RetiredPeerLimit`, `InvalidPlacement(_)`, `NotActive` or `Rejected(_)`:
  stop this replacement attempt. Do not prune the 64-entry fence history.

On success fube has updated RA and ingress and retired the old peer's
queued work. Kuberic must still replace the transport target, revalidate
the assignment and `register_peer` on the new link. Failure or cancellation
after native mutation is terminal. Never resume with mixed bindings.

## FM handover

Keep [Kuberic's recovery policy](../../kuberic-node/src/handover.rs) and
[authority implementation](../../kuberic-node/src/authority.rs). The
[pair observer](../../kuberic-node/src/observer/pairs.rs) attaches a scoped
parent check to each owner and replacement update. The host reads the
parent after the initial drain before authorizing negotiation, then again
after connecting before binding the successor. Peer replacement checks
before native mutation and before routing the accepted link. Preserve these checks:
neither a cached notification nor a `RebindPermit` renews the grant.
Never perform Kubernetes I/O inside `with_generation_state` or
`FmAuthority::admit`.

The host submits the original [successor proposal and update](fube-node-compatibility.md#successor-generation-negotiation)
to `admit_fm` on the new binding. `Retained` may carry a pending native
check; never reconstruct the frame or move it to a different executor.

1. **Fence the predecessor.** On loss or a checked parent owner change,
   stop FM traffic immediately. Normally call `revoke_fm` at once. The
   [interrupted activation](reconfiguration.md#interrupted-secondary-activation)
   exception below drains existing peer work first. In either case,
   require an initial drain with no host-held input, `Closed(old_id)` and
   evidence for a supported recovery case before preparing a permit.
2. **Prepare.** Install the exact pending grant via `with_generation_state`.
   `prepare_fm_rebind(old_id, target_session)` checks native state and
   returns a single-use permit. If the connection attempt is abandoned,
   call `cancel_fm_rebind(old_id)`. The old FM stays fenced.
3. **Install.** Revalidate authority and recovery evidence after connecting.
   `rebind_fm(permit, link)` rechecks the permit, drain and candidate and
   returns a new binding ID. A failed installation requires fresh preparation.
4. **Negotiate.** Admit only the approved generation exchanges and recovery
   traffic. Keep polling the owner's correlated local failover unit map
   (LFUM) upload. Withhold [host confirmation](fm-handover.md#configured-recovery-barrier)
   until the RA consumes the LFUM acknowledgement and the send and receive
   generations match the grant. Validate replay against committed intent. A Primary
   recovering a build must match the original ready Idle; for a promotion
   use the completed swap at that epoch, not an older admission.
5. **Activate.** Call `activate_fm(new_id)` only after local LFUM confirmation,
   inventory checks and any required exact replay submission. `Retained`
   is not submission. Session activation does not commit membership or
   authorize Service routing.

**Before preparation**, `revoke_fm` would also stop peer sends. A Primary
waiting for the replacement's role change can regenerate `Activate`
on a local retry timer, and the replacement must send its original
`ActivateReply` before uploading a completed configuration. This includes
the interval when the Secondary is already `Complete` but its reply has
not yet been collected or written. For this case
only, [Kuberic](../../kuberic-node/src/dispatch.rs) retires the FM socket,
calls `begin_fm_drain` and keeps driving and collecting without `advance`.
It permits only that peer's activation retry or completion at the retained
epoch. No FM input, FM sends or other peer work are admitted. On drain or
expiry of the startup budget, revoke the binding. A timeout does not clear
unresolved work or authorize a successor.

The Primary records the empty drain before reading more peer input. If
the replacement's reply arrives after that cut but before preparation,
it must be the only held frame and match the original binding, generation,
stable replica and unit. Recheck the full native drain and retained request,
prepare the permit and transfer that frame to fube's hold in the same turn.
Do not dial until the owner accepts it. Other held input blocks preparation.

**After preparation**, the [activation continuation](../../fube/docs/cluster/ExternalRaDispatch.md#initial-drain-and-installation-predicates)
allows matching `PeerActivate` retries and `ActivateReply` frames to be
held **after** the initial drain. Keep them held through negotiation and
exact `DoReconfiguration` replay. Do not require the ordinary `drained`
flag again in place of fube's continuation check. Wait for local execution
and receipt collection before rebind and replay: a still-executing retry
is not a collected retry, and a refused installation consumes the permit.
No FM result is exempt.
Active copy, incomplete promotion, unfinished final configuration and
late unsent replies remain refusals.

## Diagnostics and shutdown

Use `snapshot()` for local native state and `pending()` for outstanding
actions, buffered receipts, exchanges, uploads, held replies, active writes
and uncertainty. `pending().actions` includes deferred actions, not just
eligible offers. It does **not** expose full reply bodies or originating
FM sessions. [Node status](../../kuberic-node/src/lib.rs) retains the
`adapter_pending` field for the tracked count. `fm_quiescent` now requires
the owner's full `pending().drained` and no host-held FM or peer input.
It does not grant authority to a candidate. `control_pending` reports
receipt, exchange, closure, held input and uncertainty counts separately.
Do not replace exact equality with a kind/epoch
count. The [pinned APIs](fube-node-compatibility.md#what-the-new-pin-covers)
provide the following checks without exposing the underlying Node:

- **Reply evidence.** `pending_fm_replies()` covers collected replies only.
  Use `matches_add_replica` and `matches_reconfiguration` for exact typed
  comparisons. Use `action()` and `entity()` to track the original entry.
  Record `offline_reply` only on an empty-to-single transition with no
  live route and an exact, unattempted result. Require both
  `pending().effect_receipts == 0` and `pending().command_receipts == 0`
  at capture and publication. Invalidate on any backlog, attempted send,
  ambiguity, route restoration or changed identity. For that same reply,
  `control_pending.offline_reply_suppressed` stays true after a receipt
  backlog clears. Never use this
  observation to authorize recovery or retire a reply.
- **Fatal pair failure.** Call `fence_failure()` before diagnostics or
  cleanup waits. This prevents even a previously accepted replacement
  from launching a successor. Stop new ingress and dispatch, but continue
  local releases and settlement. Do not apply this permanent fence to
  ordinary fixed-host replacement, FM loss alone or graceful shutdown.
- **Local cleanup.** Preserve the [normal and failed-pair paths](../../kuberic-node/src/lib.rs).
  On a graceful stop, settle already admitted generation exchanges within
  the shutdown budget before `begin_shutdown` and admit no new exchanges.
  Copy the actual runtime root from `local_status()` before termination.
  `begin_shutdown(until)` is not a lease fence, FM drain or cleanup receipt.
  Request `close` when appropriate on the graceful path. Drive and collect
  until `terminate()` returns `true`, then call `try_close_executor` with
  the remaining budget. Only `Ok(false)` means drive and retry within the
  same deadline; require `Ok(true)` for success. Never infer readiness from
  `!pending().executing` or retry an error by parsing its text.

Close the host-owned store and join registered links. Use `process_status()`
and `cleanup_status()` plus the supervisor's independent process and
directory checks. Report unproved cleanup and unresolved deliveries
separately; neither a timeout nor link closure is a successful cleanup receipt.
