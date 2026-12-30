# Logical FM transport: design and fube proposal

**Proposal:** define the [typed FM and RA services](#typed-fm-and-ra-services)
once in fube. Put [logical routing](#proposed-logical-fm-transport) below
that interface so a live Node can wait for the operator and Failover
Manager (FM) without tying Reconfiguration Agent (RA) execution to the
lifetime of an FM connection.
Reconnect the route, reconcile pending work, then enable ordinary control.
Do not add a per-reply discard API or a persistent outbox.

**Decision for disposable pairs:** keep the fresh generation and local
failover unit map (LFUM) upload on restart. A different FM owner does not
intrinsically need a new RA generation. Reusing the generation would not
unblock any [failed handover](implementation-plan.md#remaining-recovery-blockers).
The failures happen before the successor can negotiate on the blocked Node.

**Status:** proposal for review against fube `691f1c3`, not an enabled
recovery path. Keep the configured-link defaults, fixed Nodes, wire format
and volatile Pod state unchanged.

## What each check proves today

| Boundary | Evidence | What it cannot prove |
|---|---|---|
| Kubernetes writer | The [reconciler](../../kuberic-operator/src/reconciler.rs#L128-L230) changes holder, advances instance and generation together and withdraws the endpoint by status CAS. The [pair observer](../../kuberic-node/src/observer/pairs.rs#L219-L255) requires `recovering`, unchanged bindings and the [exact seed successor](../../kuberic-api/src/authority.rs#L208-L211). | That every Node has observed the change or an application has stopped writing. |
| Local transport | The [host](../../kuberic-node/src/handover.rs#L991-L1103) checks held input, drain, retained native work and fresh parent reads before and after dialing. The [owner](../../fube/crates/libs/fube-node/src/control/controlled/bindings.rs#L348-L428) checks closure, grant, single-use permit and work again at installation. | That a written reply reached the old FM or that an unfinished election succeeded. |
| Native admission | [Kuberic's grant](../../kuberic-node/src/authority.rs#L34-L123) requires the same logical FM ID, a newer instance and a generation above both proposed and receive. Proposal alone cannot replace the control source. The accepted update switches source and receive generation; a [correlated upload reply](../../fube/crates/libs/fube-ra/src/generation.rs#L607-L641) advances send. | A peer vote, a completed callback or agreement across survivors. |
| FM reconstruction | [Recovery](../../kuberic-fm/src/recovery.rs#L558-L691) validates each expected inventory, acknowledges it and probes that Node before replay. The Primary must answer the exact retained work. | That the [compact parent record](authority.md#proposed-durable-state) alone can restore volatile progress, endpoints or a pending result. |

These are different fences. In particular, the generation number is not a
holder ID, physical binding ID or partition epoch. An FM restart does not
itself allocate a replica, elect a Primary or advance the partition epoch.

### Same-generation experiment

The [RA allows a repeated proposed generation](../../fube/crates/libs/fube-ra/src/generation.rs#L339-L346).
Its tests separate [authority changes](../../fube/crates/libs/fube-ra/tests/entity.rs#L394-L463)
from [fresh uploads at the same generation](../../fube/crates/libs/fube-ra/tests/entity.rs#L779-L836).
An older upload's valid ACK can clear `upload_pending` while another upload
of that generation still exists. Check the actual outstanding exchanges,
not just equal generation numbers or a flag.

In a temporary variant of the [controlled loopback test](../../kuberic-node/src/authority.rs),
we closed and joined the original binding, incremented only the FM instance
and confirmed `Authority::authorize` rejected it. We supplied that exact
pending grant under `with_generation_state` in the test only. With the
proposal, update and upload path unchanged, both this variant and the
normal increment passed: the source changed on update, `activate_fm` failed
before the LFUM ACK and succeeded afterward. This was one drained Node,
not a multi-Node takeover or permission to bypass the production grant.

Changing `successor_of` alone would still fail local authorization. Changing
both checks would still leave the two reply queues, held input and
incomplete swap checks ahead of negotiation. Skipping inventory instead
would remove the live evidence used to reconstruct the request. Keep the
fresh round as an explicit recovery boundary; revisit it only for a
separately specified reconnect or state-reload path.

There is a cost: [the FM negotiates serially](../../kuberic-fm/src/recovery.rs#L572-L652).
One survivor can raise its receive floor while another still sends at the
old generation. A [swap message below that floor](../../fube/crates/libs/fube-ra/src/swap.rs#L1085-L1098)
cannot complete the exchange. This matters for future peer continuation,
but does not explain [the held peer replies](reconfiguration.md#missing-promotion-peer-replies):
both survivors were still at generation one.

## What Service Fabric recovers

**The original FM connection is not part of the native build result.**
The following trace is from the public SF 6.4 snapshot at `3988b45`.
Microsoft [removed that snapshot](https://github.com/microsoft/service-fabric/commit/3cccfcae4eac60f990e5fb31152d8aa93930619d).
The [11.8 notes](https://github.com/microsoft/service-fabric/blob/ab71fbbb16e96541eb8632feaaec1400713d4644/release_notes/Service_Fabric_ReleaseNotes_118.md#L44-L45)
describe changes to FM lookup versions and last-replica retention during
rebuild. Neither the 11.0-11.9 release notes reviewed nor [Microsoft Learn](https://learn.microsoft.com/en-us/azure/service-fabric/service-fabric-concepts-reconfiguration)
establish the 11.x behavior of these interrupted messages.

### A reply is a new one-way send

1. The [local RAP callback][ipc] does not bring back an FM connection.
   The [Primary RA][build] checks its role, the remote instance, Up and
   InBuild. For a new `None -> Idle` replica, [successful copy][ready]
   changes the Primary's view to Ready and requests an FM reply. Other
   roles can require more work. `REReplicaAlreadyExists` suppresses the
   reply for retry; it is not a successful copy receipt.
2. The [action][action] holds a logical manager ID, message type and body.
   The [queue][queue] performs its actions once. [Federation][route] looks
   up the FM Primary **at send time**. With no valid location it starts
   resolution and drops this message. A [failed route][failure] can
   invalidate the cached location, not replay the action. A [higher lookup
   version][location] can change the destination within one generation.
3. The [receiving FM][receive] can reject ordinary one-way messages while
   not ready, even when accepting LFUM requests. Dispatch to a partition
   task is not a durable completion ACK. [Staleness checks][stale] and
   [current build state][accept] decide whether a result still applies.
   Once Ready, a duplicate no longer satisfies InBuild. A failed result
   can instead cause removal.

### Two different recovery paths

**Ordinary FM reload.** If stored state still has an eligible Up, InBuild
Idle, [pending work][pending] can generate `AddReplica` again. The
[Primary's same-instance Ready path][retry] constructs success from its
current description without copying again. InCreate and InBuild can
instead resend peer creation or request RAP work. This is not a generic
promise that repeating `AddReplica` never repeats work.

**Full FM rebuild.** The [native rebuild tests][tests] explicitly combine
an Up Idle reporting itself InBuild with a Primary reporting that same
Idle Ready, in both arrival orders. Both yield a **Ready Idle**, without
an `AddReplicaReply` in the test. Two InBuild reports stay InBuild.
The [merge][merge] takes the higher [state][states] for the same instance,
requires both reports to say Up, takes endpoints from the self-report and
prefers the Primary's roles. During [reconstruction][generate], a missing
Node report means Down, and a down volatile replica becomes Dropped.
The tests use persisted partitions; the equal-instance merge is shared.
This does not authorize counting an absent replica, accepting arbitrary
mismatches or granting a vote.

**Kuberic uses a stricter combination.** It has neither the ordinary FM's
replicated store nor a general rebuild implementation. [The FM](../../kuberic-fm/src/recovery.rs#L496-L550)
requires both voters to agree, a Ready Idle at the Primary and the matching
opened InBuild Idle at its own Node. [The Node](../../kuberic-node/src/handover.rs#L313-L328)
also requires the retained successful build. [Exact replay](../../kuberic-fm/src/state.rs#L516-L550)
then confirms that result without changing the voters. Keep these checks;
SF's rebuild tests explain the asymmetry, not why Kuberic should skip replay.

## Typed FM and RA services

**Today the bodies are typed, but the service contract is duplicated.**
For example, [the FM client of the RA](../../fube/crates/libs/fube-node/src/control/wire/node_client.rs#L46-L62)
and [RA intake](../../fube/crates/libs/fube-node/src/control/wire/fm_intake.rs#L68-L121)
each spell `AddReplica`. The reverse direction repeats `AddReplicaReply`
in the [RA sender](../../fube/crates/libs/fube-node/src/control/wire/fm_client.rs)
and [FM decoder](../../fube/crates/libs/fube-node/src/control/wire/fm_server.rs).
Several operations [share a Rust body type](../../fube/crates/libs/fube-ra/src/protocol.rs#L383-L404);
the body alone cannot distinguish add from remove.

**Proposed:** one declarative Rust operation table in fube, shared by
both transport profiles. Generate typed client methods, distinct operation
variants, server dispatch and envelope checks from the same rows. Declare
direction, receiver actor, native action, body, priority, generation header
policy and invocation kind. For correlated calls also declare the reply
actor, action, body and header policy. For example, in the ordinary FM domain:

| Direction | Native action | Body | Generation on send | Invocation |
|---|---|---|---|---|
| FM to RA | `AddReplica` | `AddReplica` | FM-selected | High-priority one-way command |
| RA to FM | `AddReplicaReply` | `AddReplicaReply` | None | Independent high-priority one-way result |
| RA to FM | `LFUMUpload` | `LfumUpload` | In body | High-priority request with correlated `LFUMUploadReply` to RA (empty body, generation header) |

Keep native action strings at the wire boundary. Reuse the existing
`fube-ra::protocol` structs, `fubst` encoding and [furpc clients and
server adapters](../../fube/crates/libs/furpc/src/lib.rs#L13-L25).
No new serialization format, schema negotiation or second set of body
definitions. A method named `Reply` is not necessarily a response on the
original invocation. Preserve [single-use reply authority](../../fube/crates/libs/fube-node/src/control/wire/bootstrap/server.rs#L167-L200)
only where the native protocol uses it.

The generated interface identifies **what** to send and how to decode it.
The dispatch core owns ordering, eligibility, retries and semantic ACKs;
the transport chooses **where** to attempt delivery. Neither the schema
nor a successful decode authorizes an FM, changes membership or completes
an operation. Keep source, binding and generation evidence available to
admission without requiring callers to parse the envelope again.

Migrate [Kuberic FM observation](../../kuberic-fm/src/state.rs#L1420-L1467)
and [Node handover](../../kuberic-node/src/handover.rs#L870-L911) from
string switches to typed variants. Preserve the current bootstrap,
disconnect, stale-source and exact-replay checks. Keep raw-message
compatibility at the adapter boundary during migration, not as a parallel
dispatch path.

## Proposed logical FM transport

Today the [Node waits for `pending().drained` before dialing](../../kuberic-node/src/handover.rs#L991-L1059).
An unsent FM result prevents that drain, but sending it requires an active
FM. The [successor waits for the Node](../../kuberic-fm/src/runtime.rs#L315-L347).
Extending the 45-second recovery deadline cannot break this cycle.

Implement the [logical routing profile anticipated by fube](../../fube/docs/cluster/ExternalRaDispatch.md#native-dispatch-contract).
Select it at fresh attachment, not during an outage. Keep one Node, one
consumer of RA effects and one dispatch core. The connection manager is
part of the transport, not a second Node, operator or FM service.

```text
    local::Node (RA, Hosting, RAP, leases)
             | committed actions  ^ admitted commands
             v                    |
       fube native dispatch core
             | typed operations
             v
       generated service bindings
          |                    |
    Manager(Fm)          Peer(NodeInstance)
          |                    |
    FM connection manager    peer routes
          ^       |             |
  grant + route   |             +--> exact peer RAs
          |       +--> current FM connection
    Kuberic observer
```

**Kuberic supplies authority, not a send callback.** It discovers the FM,
validates the parent and supplies an exact authorized session and route,
or revokes the current route. It polls progress and failure events without
owning message payloads. Fube owns binding IDs, attempts, incoming frames,
closure, negotiation and native validity checks. No Kubernetes types in
fube. Support only the ordinary FM initially; never substitute it for FMM.

The proposed host interface has three operations, not one per message type:

- **Authorize or revoke a route** against the expected session and binding.
  A candidate grant permits negotiation only. A delayed revoke cannot
  close a newer binding.
- **Poll events and pending work** by route, action and attempt. Expose
  closure, negotiation progress, held work and the reason for refusal.
  Cancelling a poll must not cancel an owned write or join.
- **Authorize recovery and activation** on the exact candidate after
  rechecking the parent. Kuberic selects the permitted replay from
  committed intent; fube independently checks the actual incoming
  command and retained native state. No API marks an action successful.

### Connection lifecycle

| Route state | Allowed work and transition |
|---|---|
| Disconnected | Immediately fence the lost binding against new ingress and sends. Join it and settle attempts by binding ID. Keep logical work in memory. Continue driving local execution, supervision and eligible peer traffic. |
| Resolving | Wait for a fresh authorized route from the host. Discovery alone is not authority. No wait may hold the RA admission lock or stall the drive loop. |
| Connecting | Dial the exact candidate after confirmed predecessor closure. Revalidate the grant after the wait. Reject stale dial completions, frames and events by binding lifetime, even at the same address. |
| Negotiating | Admit only authorized generation and inventory exchanges. Pending logical one-way results need not drain to establish this route. The candidate cannot issue ordinary control. |
| Reconciling | After correlated LFUM completion, allow only the recovery work selected by committed intent and validated by the RA. Reconcile held results before exposing ordinary traffic. |
| Active | Enable ordinary control on this binding only. The FM still validates results and the operator commits membership before publishing routing. |

Loss or revocation in any state fences that binding. Never roll back an
accepted generation update or silently reopen the predecessor. Resolve
again only if authority and the current protocol stage allow it; otherwise
report blocked recovery. A reconnect, an owner change and a generation
update are distinct events. Kuberic still requires its exact successor,
fresh round and [parent rechecks](../../kuberic-node/src/observer/pairs.rs#L15-L55)
for an operator restart. Bound dial, join and negotiation attempts. If
the recovery budget expires, preserve the accepted decision and report
the missing evidence; a timeout grants neither takeover nor replacement.
This does not enable repeated takeovers.

### Pending work across an outage

The core owns the [logical action, attempt and exchange separately](../../fube/docs/cluster/ExternalRaDispatch.md#ordering-and-ownership).
Choose a physical route only when starting an attempt. Waiting is the
default here, unlike SF's permitted loss during resolution. Neither the
host nor the connection manager can pop a queue to make recovery pass.

| Work | Rule |
|---|---|
| Unsubmitted one-way result | Retain its ID, immutable body, scope and order, whether collected before or after disconnect. Recheck native state and current intent before release. Never flush the backlog merely because a socket opened. |
| In-flight or possibly submitted write | Settle only against its original binding. Cancellation is not proof of non-submission. Block affected recovery on unresolved ambiguity; never transfer an attempt or infer an ACK. |
| Written result, FM processing unknown | Do not resend the old attempt. The FM can regenerate eligible work from the committed decision; validate the new result against that decision. |
| Correlated proposal or LFUM exchange | Keep the original response context. A permitted retry needs a new correlation; an old response cannot finish it. Do not advance send generation on a stale ACK. |
| Reports and semantic ACKs | Keep native retry, lifetime and acknowledgement rules. A write, reconnect or replay of unrelated work cannot clear a report. |
| Peer traffic | Preserve exact Node incarnation, epoch, phase and native generation checks. FM route loss alone neither revokes a peer nor authorizes its replacement. |

The [current receipt transfer](../../fube/crates/libs/fube-node/src/control/dispatch/core.rs#L286-L311)
waits for both reply queues to empty. Merely separating the sockets would
still let a held FM result block peer receipts and its own replay. Reserve
bounded capacity for connection control, recovery responses and independent
peer work. Preserve committed sequence order and semantic barriers; do not
skip an earlier dependent action. Apply backpressure before accepting work
that cannot be accounted for. Surface saturation, uncertainty and deadline
expiry separately. Keep leases and shutdown responsive. No unbounded queue,
silent eviction or durable Pod journal. If the pair dies, its volatile
work dies with it; use the [pair recovery contract](lifetime.md).

### First recovery case: completed copy

Use `AddReplica` to qualify the abstraction, not to define its public API.

1. The original FM disappears during copy. The Primary finishes the same
   build and the core holds the successful one-way result. The timing of
   collection relative to link closure does not change its destination.
2. Independently, the operator commits the successor and withdraws routing.
   Once the old binding is closed, the Node can connect with an unsent
   result. If copy is still running, wait for the original completion
   before applying the generation update that captures inventory. Do not
   restart copy or treat the connection as evidence of completion.
3. The FM checks the [three inventory views](#two-different-recovery-paths)
   and issues the exact `AddReplica` retry. The Node checks the retained
   request, successful build, partition, epoch and exact replica lifetime.
   `Retained` is not submission. Do not send the held result ahead of replay.
4. The [RA regenerates success](../../fube/crates/libs/fube-ra/src/peer.rs#L889-L927)
   without another copy. The core may supersede the unsent action only
   when it can associate the new result with that replay and verify the
   same current native obligation. Preserve ordering and emit one response
   with a fresh action ID. Matching bytes alone are insufficient. If the
   association is ambiguous, preserve the work and block.
5. Only the validated response restores the build. The Idle remains
   nonvoting until the separate admission decision and native completion.

### Independent peer progress

Today [revocation hides offers](../../fube/crates/libs/fube-node/src/control/controlled.rs#L272-L291)
and [pauses ordinary peer ingress](../../fube/crates/libs/fube-node/src/control/controlled/incoming.rs#L221-L249).
The proposed profile keeps both available for eligible peer work while
the FM is absent. It must not leave old FM control active to achieve this.

Native SF [broadcasts generation updates and retries pending Nodes][broadcast].
It [retries by phase][phases] and an [in-progress `DoReconfiguration`][ongoing]
can refresh remote state and recheck progress. It does not require a
global peer drain before that broadcast. Nor does it convert an unfinished
swap into a successful [completed-epoch replay](fube-replica-host.md#native-sf-semantics-come-first).

For Kuberic, separate connecting from raising the receive floor. Before
enabling interrupted promotion, coordinate a safe generation boundary
across the participants or prove phase-specific retry under mixed
generations. The current serial handshake alone proves neither. Never
relabel old frames, count a Secondary's local completion as the candidate's
vote or infer a completed swap from a role. Until qualified, block that
recovery even if the transport reconnects.

## Acceptance order

1. **Typed contract:** verify generated clients against existing decoders
   and generated dispatch against existing senders on configured links.
   Check [native codec fixtures](../../fube/tests/ra_protocol/README.md)
   independently of round trips. Reject duplicate operation definitions,
   wrong actors, malformed bodies and invalid generation or correlation
   headers. Distinguish add from remove despite identical body schemas.
2. **Fube transport:** exercise a missing route, delayed discovery, revoked
   grant during dial, late closure, stale LFUM ACK, ambiguous write and
   disconnect during negotiation. Saturate pending FM work and prove
   bounded memory, eligible peer progress, lease renewal and shutdown.
   Keep configured-link behavior unchanged.
3. **Fube replay:** prove negotiation with a held result, no unsolicited
   flush, exact regeneration without `BuildIdle` and one logical completion.
   Inject a hidden receipt, duplicate, changed incarnation, failed build
   and pending removal. Unknown evidence must not authorize supersession.
4. **Kuberic after review:** migrate to typed operations on configured
   links first, then opt fresh disposable pairs into the logical profile.
   Exercise [held copy](../../kuberic-kind-tests/src/host.rs#L895-L909)
   on both sides of the [matching `Closed` event](../../kuberic-node/src/dispatch.rs#L100-L111).
   Delay the operator independently of copy. Require one copy, unchanged
   allocation, one admission and acknowledged data through promotion.
   Retain the existing refusal without opt-in and block on lost replacement,
   stale authority or recovery timeout.
5. **Later:** qualify [late configuration completion](validation.md#unsent-configuration-reply-at-handover)
   with bounded `End` waits and direct writes, then promotion with each
   peer reply delayed and both participant arrival orders. Preserve the
   original election, progress and final result. [Replacement retirement](reconfiguration.md#replacement-loss-during-copy)
   remains a Kuberic decision.

[ipc]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/MessageHandler.cpp#L335-L384
[build]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/ReconfigurationAgent.cpp#L4027-L4092
[ready]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L427-L516
[action]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/Infrastructure.SendMessageActions.h#L14-L50
[queue]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/Infrastructure.StateMachineActionQueue.cpp#L23-L44
[route]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/FederationWrapper.cpp#L31-L106
[failure]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/FederationWrapper.cpp#L233-L278
[location]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/FederationWrapper.cpp#L108-L132
[receive]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverManager.cpp#L873-L921
[stale]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnitMessageTask.cpp#L194-L225
[accept]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnitMessageProcessor.cpp#L64-L142
[pending]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/PendingTask.cpp#L121-L171
[retry]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/ReconfigurationAgent.cpp#L1848-L1949
[tests]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/Rebuild.Test.cpp#L163-L209
[merge]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/InBuildFailoverUnit.cpp#L357-L453
[states]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/common/ReplicaStates.h#L12-L18
[generate]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/InBuildFailoverUnit.cpp#L548-L621
[broadcast]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/RebuildContext.cpp#L301-L361
[phases]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L3667-L3774
[ongoing]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L1355-L1465
