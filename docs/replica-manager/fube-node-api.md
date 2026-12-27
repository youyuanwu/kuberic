# Proposed Rust API for external RA action dispatch

[Architecture](fube-replica-host.md) | [Questions for fube](fube-replica-host.md#questions-for-fube) | [Recovery cases](validation.md)

**Draft for upstream review.** Keep `fube-node::local::Node` and the
Kuberic drive loop. Split the existing control adapter so Kuberic can
choose **whether, when and where to send** an eligible action without
implementing RA transitions, Hosting or RAP. The signatures below are
illustrative, not available at the current pin. They require neither a
complete host abstraction nor changes to the SF wire format.

**Scope:** this sketch preserves the pinned adapter's behavior during
extraction. It does not settle whether native one-way messages should
be retained or regenerated after FM loss. A logical destination is not
permission to move outstanding work to a successor.

## Reuse versus extraction

| Keep using today | Proposed change |
| --- | --- |
| [`Node::drive`](../../fube/crates/libs/fube-node/src/local.rs#L2629-L2703), Hosting and RAP | Keep local effects and callbacks inside fube. Do not expose a second consumer of `Executor::take_effects`. |
| [Native ingress](../../fube/crates/libs/fube-node/src/control/ingress.rs) and [`FmAuthority`](../../fube/crates/libs/fube-ra/src/admission.rs) | Keep typed admission and generation checks. Kuberic supplies authority and bindings. |
| [`control::Adapter`](../../fube/crates/libs/fube-node/src/control/mod.rs) | Extract reusable action accounting, native validity checks, timers and ACK handling from link selection and I/O. |
| Private [`FmClient`](../../fube/crates/libs/fube-node/src/control/wire/fm_client.rs) and [`PeerClient`](../../fube/crates/libs/fube-node/src/control/wire/peer_client.rs) | Expose typed sends for validated actions. Keep encoding, header rules and action-specific checks in fube. |
| [Kuberic FM](../../kuberic-fm/src/state.rs) and [Node loop](../../kuberic-node/src/lib.rs#L557-L627) | Keep FM policy and Node supervision. Implement the dispatcher in Kuberic, not a Kubernetes adapter in fube. |

## 1. Fube: offer an external action without consuming it

```rust
pub enum Target {
    Fm,                   // Logical ordinary FM, not a socket
    Peer(NodeInstance),   // Exact incarnation chosen by the RA
}

pub enum Attempt {
    Fm(FmAttempt),
    Peer(PeerAttempt),
}

pub struct Offer {
    pub id: ActionId,
    pub target: Target,
    pub kind: ActionKind,
    pub partition: Option<PartitionId>,
    pub epoch: Option<Epoch>,
}

impl ExternalActions {
    pub fn collect(&mut self, node: &mut Node) -> Result<(), ActionError>;
    pub fn advance(&mut self, node: &mut Node, now: Instant, fm_available: bool)
        -> Result<(), ActionError>;
    pub fn track_peer_command(&mut self, id: u64) -> Result<(), ActionError>;
    pub fn track_acknowledgement(&mut self, id: u64, ack: SemanticAck)
        -> Result<(), ActionError>;
    pub fn retire_peer(&mut self, peer: &NodeInstance) -> Result<(), ActionError>;
    pub fn ready(&self) -> impl Iterator<Item = Offer>;
    pub fn begin(&mut self, node: &Node, id: ActionId, link: &Link)
        -> Result<Attempt, ActionError>;
    pub fn finish(&mut self, completion: Completion)
        -> Result<(), ActionError>;
    pub fn pending(&self, node: &Node) -> PendingWork;
}
```

`ExternalActions` is the **only** owner of the Node's external work in
this composition. The original adapter can use the same implementation
with its own routing policy. Never run two independent consumers.

- `collect` accounts for buffered receipts and external work without
  starting timers, submitting commands or sending messages. Use it before
  checking handover or replacement. Reserve capacity before transferring
  a batch. Cover both `LocalResponse` replies and `ExternalPending` work;
  [`take_external_up_to`](../../fube/crates/libs/fube-node/src/local.rs#L716-L731)
  alone misses peer and FM replies. Kuberic must not drain and filter
  `take_effect_receipts()` itself.
- `advance` drives native timers separately. Preserve the adapter's
  [route-dependent status capture](../../fube/crates/libs/fube-node/src/control/mod.rs#L734-L744)
  and [report retry](../../fube/crates/libs/fube-node/src/control/mod.rs#L905-L913).
  A connected but unauthorized FM is not an available route.
- `track_peer_command` and `track_acknowledgement` associate admitted
  command IDs with their expected receipts. Reserve tracking capacity
  before ingress submission. Report peer command failures separately;
  only a matching applied ACK clears a pending notification or report.
- `retire_peer` requires a fenced incarnation. Stop new attempts, account
  for any in-flight send, retire unsent work for that exact peer and reject
  later receipts for it. Never transfer the work to its replacement.
- `ready` returns read-only descriptions, not editable payloads. Offer
  only actions eligible under native ordering. `ActionId` is local to
  this executor lifetime, not a wire ID, durable receipt or replay key.
- `begin` rechecks native state, target and link compatibility, binding
  peer traffic to the RA's current **send** generation, not its receive
  generation or the socket's initial value. Reserve one attempt atomically;
  concurrent claims fail. No route means **do not call `begin`**. A
  rejected claim leaves other work untouched.
- `finish` accepts only the matching attempt's completion, once. Native
  logic determines which obligations remain. A transport write cannot
  acknowledge a `ReplicaUp`, service notification or application operation.
- `pending` includes undrained Node receipts, queued and in-flight work,
  timers and outstanding semantic ACKs. The dispatcher also accounts for
  held ingress, session tasks and inventory uploads it owns. An empty
  `ready()` iterator is not proof of quiescence. Distinguish blocking work
  from the [idle timers allowed today](../../fube/crates/libs/fube-node/src/control/mod.rs#L249-L269).

**Capacity constraint:** the pinned [receipt drain](../../fube/crates/libs/fube-node/src/control/mod.rs#L437-L442)
needs room for a full batch of 32. A stalled FM queue can eventually stop
[local effect processing](../../fube/crates/libs/fube-node/src/local.rs#L2692-L2704).
Do not promise independent progress or discard older results to make room.
Expose undrained command and effect counts, or equivalent evidence, since
[`execution_quiescent`](../../fube/crates/libs/fube-node/src/local.rs#L1322-L1332)
does not include them. Partial drains are an option, not a requirement.

## 2. Kuberic: dispatch through an authorized route

The dispatcher owns link selection, connection lifetimes, backpressure
and transport failure policy. It uses the observer's validated bindings,
not an API request for every packet. Fube supplies a non-cloneable
`Attempt` with an immutable typed payload bound to the selected link.

```rust
// One iteration in kuberic-node-host; error and shutdown paths omitted.
node.drive()?;
actions.collect(&mut node)?;
// Check pending owner or peer changes here, before scheduling new work.
actions.advance(&mut node, Instant::now(), routes.fm_available())?;

let selected = dispatcher.select(actions.ready());
if let Some(offer) = selected {
    if let Some(route) = routes.authorized_link(&offer) {
        let attempt = actions.begin(&node, offer.id, route.link())?;
        let completion = dispatcher.send(attempt).await;
        actions.finish(completion)?;
    }
}
```

Initially preserve the adapter's FIFO order within its peer and FM reply
queues and serialize sends. Do not let a busy queue starve another eligible
queue. Bound each send by a deadline. The dispatcher serializes route
changes with admission and rechecks the binding before I/O without holding
an RA lock across a wait. State can still change in transit: the receiver
must check current authority, epoch, incarnation and pending work as
applicable. `dispatcher.send` can delegate to a Kuberic-local trait:

```rust
trait ReliabilityTransport {
    async fn send_to_fm(&self, action: FmAttempt) -> Completion;
    async fn send_to_peer(&self, action: PeerAttempt) -> Completion;
}
```

This trait is local to Kuberic. The upstream requirement is a typed send
operation on each attempt, not this particular trait. The FM action uses
the authorized logical FM binding. The peer action carries the RA-selected
`NodeInstance`; a replacement at the same IP is not the same destination.
Neither send may substitute a different link after admission.

### Delivery outcomes

| Outcome | Required handling |
| --- | --- |
| No authorized route or no capacity | Defer without consuming the offer. Keep the queue bounded; do not spin. |
| Proven not submitted | Release only the attempt for native revalidation before retry. |
| Written locally | Complete the transport step only. Preserve any protocol-specific reply or ACK requirement. |
| FM write fails or is cancelled after possible submission | Record uncertainty and fail the disposable pair during migration. Do not wait forever for a receipt. |
| Peer write fails | Retire the failed link, report peer uncertainty and retain the peer fence. Link loss is not proof of peer death. |
| Duplicate or obsolete completion | Reject without completing a different action or advancing the new binding. |

Record the attempt before awaiting I/O. A lost waiter cannot make a
possibly submitted attempt eligible again. Distinguish [FM send errors](../../fube/crates/libs/fube-node/src/control/mod.rs#L828-L830)
that [stop the disposable pair](../../kuberic-node/src/lib.rs#L1005-L1015)
from a missing route before dispatch and from [peer send errors](../../fube/crates/libs/fube-node/src/control/mod.rs#L691-L709).
On shutdown stop admission, bound cleanup by the shutdown deadline and
report outstanding work separately from local cleanup. This is a migration
policy, not an SF requirement to terminate on transport loss.

## 3. Inbound commands, authority and correlation

The [observer](../../kuberic-node/src/observer/pairs.rs) rereads the named
parent and checks the launch binding, current owner and assignment before
authorizing a change. The dispatcher validates the incoming link and
routes commands through `Ingress::fm_incoming`, `peer_incoming` and
`generation`. Preserve retained input under backpressure, register the
returned peer command and ACK IDs, and keep the [deprecated reply check](../../kuberic-node/src/lib.rs#L730-L750).
The operator commits intent before dispatch. The Node checks the authorized
source, generation and local binding, not a potentially lagging CRD copy
of every command. Never synthesize an RA command or reply from a watch.

Keep [Kuberic's authority implementation](../../kuberic-node/src/authority.rs)
and `Node::with_generation_state` for installing an exact pending grant.
`FmAuthority::admit` can run repeatedly under the native lock. No Kubernetes
I/O, waiting or executor re-entry there. Revalidate after a wait. Permission
to negotiate a generation is not permission to issue ordinary control.

Keep the following delivery classes distinct:

- **One-way reports** such as `AddReplicaReply` and `DoReconfigurationReply`
  target the logical FM. A receiving link does not prove which request
  attempt generated a report. Never invent a generation or correlation ID.
- **Correlated exchanges** such as local failover unit map (LFUM) uploads
  retain their original request context and generation checks. Keep
  `LfumUploadState` separate from one-way dispatch.
- **Semantic acknowledgements** return through native ingress. Only a
  matching applied command can clear the corresponding pending report.
  Reuse the [adapter's receipt checks](../../fube/crates/libs/fube-node/src/control/mod.rs#L490-L537).

## 4. Recovery is a separate decision

The [native SF comparison](fube-replica-host.md#native-sf-semantics-come-first)
explains why one-way delivery may be lossy. That is not permission to
discard the pinned adapter's queue. During migration preserve the current
[handover refusals](validation.md#reply-retirement-review). Do not expose
`drop_reply`, `retarget` or a fabricated ACK as a recovery API.

Before authorizing a successor, stop old ingress, collect without scheduling,
and require the [existing drain conditions](../../kuberic-node/src/handover.rs#L673-L685)
plus no hidden receipts or unresolved attempts. Revalidate the same grant
after any wait. Refuse takeover if this cannot be established. This prevents
an offer deferred under FM 1 from first being claimed on FM 2's link.
[`Dispatched`](../../fube/crates/libs/fube-ra/src/entity.rs#L891-L895) does
not identify an originating FM. Reading `node.fm_session()` at collection
time cannot supply that evidence. Do not add a universal session field
to `fube-ra` to solve an adapter-specific problem.

For a pending `AddReplica`, the operator has already committed the target.
The Primary may finish copy while its FM route is unavailable. A ready Idle
and an unresolved delivery can coexist. Kuberic checks both the native
state and dispatcher backlog. Only after authorized handover, inventory
reconciliation and a supported retry can the FM use a matching result to
propose admission. If evidence is missing, block rather than allocate again.

## Acceptance cases

Exercise the split first with a fake transport and real local execution,
then run the [process and KinD journeys](validation.md).

1. Route `PeerCreateReplica` to the assigned incarnation, let RAP execute
   `BuildIdle` once, and observe `AddReplicaReply` without handling the
   local effect or writing intermediate state to Kubernetes.
2. Fill the receipt buffer behind a deferred FM reply. Verify bounded
   backpressure, ordering, route-aware timers and no false quiescence.
   Preserve mixed peer work and clear reports only on applied ACKs.
3. Revoke a route before `begin`, cancel during I/O and inject a late
   completion after peer retirement. Verify generation selection, bounded
   shutdown and no delivery to the wrong incarnation.
4. Exercise `ChangeConfiguration` independently of `DoReconfigurationReply`.
   The [pinned check](../../fube/crates/libs/fube-node/src/control/mod.rs#L762-L801)
   for the former is nested under the latter and cannot run. Track the
   correction separately rather than treating it as existing behavior.
5. Reject stale authority and partial peer rebinds. Preserve completed
   build recovery without repeating copy and the current active-copy and
   late-reply refusals. Qualify any change to those outcomes separately.
