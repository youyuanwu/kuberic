# Proposal: Kuberic dispatches external RA actions

[Questions for fube](#questions-for-fube) | [Proposed Rust API](fube-node-api.md) | [Design guide](README.md)

**Decision proposed for review:** keep the Node drive loop in Kuberic.
Reuse `fube-ra` for Reconfiguration Agent (RA) decisions and
`fube-node::local::Node` for local execution. Let a Kuberic dispatcher
control admission, routing and delivery between the RA, the Failover
Manager (FM) and peer RAs. The dispatcher runs in `kuberic-node-host`,
not in a sidecar or a new service.

**Initial request to fube:** separate native action handling from transport
policy in `fube-node::control`. Keep native validation, protocol timers
and semantic acknowledgements reusable. `fube-node::local` may need to
expose buffered work for backpressure and handover. No change to `fube-ra`,
new crate or Kubernetes dependency is assumed for this extraction.

Using `fube-ra` alone would make Kuberic implement Hosting registration,
leases, application IPC and callback delivery. Embedding a complete Node
would put FM discovery and peer routing behind the wrong boundary. Reusing
local execution lets fube evolve toward native Service Fabric (SF) semantics
while Kuberic supplies the infrastructure that native Federation provides.

## Questions for fube

These choices are open. The [API sketch](fube-node-api.md) illustrates
one implementation, not a requirement to preserve the current adapter.
Please settle the delivery model before freezing the public types.

1. **Dispatch interface:** Should `fube-node` offer typed actions for an
   external dispatcher to claim and complete, or call a transport trait
   supplied by the embedding application? How should the API enforce one
   owner for receipts, timers and acknowledgements?
2. **Logical FM delivery:** When the FM location is unknown, which one-way
   actions may be lost and regenerated as in native SF, and which must be
   retained? Who initiates resolution and retry for each class?
3. **Owner changes:** What makes a not-yet-sent action eligible after the
   FM changes? Is a drain barrier sufficient, or does any action need
   originating-session evidence? If so, where can fube capture it before
   a delayed RAP or peer completion?
4. **Ambiguous sends:** After cancellation or link loss during a write,
   what native event resolves the attempt? Which cases require a terminal
   host error rather than retry, supersession or a bounded wait?
5. **Ordering and backpressure:** Which actions must remain ordered across
   destinations? Should `local::Node` support partial receipt collection,
   separate capacity for local and remote work, or another way to keep
   RAP and cleanup progressing during an FM outage?
6. **Peer replacement:** How should the API fence queued and in-flight
   peer actions when an incarnation is retired? Where should it bind the
   RA's current send generation and reject late completions?
7. **Native retry compatibility:** Is exact `AddReplica` replay sufficient
   for the supported profile? Which differences in a regenerated request
   for the same ready instance should SF accept, and would supporting
   them require a separate `fube-ra` change?

## Native SF semantics come first

The reference here is Microsoft Service Fabric source at
`3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d`, the baseline used by
[fube's protocol notes](../../fube/docs/cluster/NativeRaProtocol.md).
This is a source comparison, not a claim of runtime parity. In particular,
the word *reply* does not imply a response on the original connection.

| Question | Native SF behavior at that revision | Implication for the proposal |
| --- | --- | --- |
| Where does a build reply go? | The [RA queues an action for a logical FM](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/Infrastructure.SendMessageActions.h#L14-L50). [FM transport](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/Communication.FMTransport.h#L121-L134) calls [Federation](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/FederationWrapper.cpp#L31-L105), which uses its known FM Primary location or drops the one-way message and starts resolution. | Do not require a one-way result to remain bound to the request socket. Keep genuinely correlated exchanges, such as LFUM uploads, separate. |
| What recovers a lost `AddReplicaReply`? | [FM pending work](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/PendingTask.cpp#L131-L171) can regenerate an eligible `AddReplica`. After admission checks, the [Primary RA](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/ReconfigurationAgent.cpp#L1848-L1936) can answer from the same ready replica instance. The [FM checks current build state](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnitMessageProcessor.cpp#L64-L90). | Test convergence without repeating a completed copy. Do not require an archive of original requests or byte-identical replies. |
| What does a repeated `DoReconfiguration` mean? | For the same epoch when no longer reconfiguring, the [recorded outcome](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L1355-L1383) selects continuation, completion or a change recommendation. A [success reply](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L3487-L3495) uses the current configuration. | An epoch match alone is not success. Preserve the distinction between recommendation and completion. |
| Does every FM owner change require a new generation and inventory upload? | No. An [ordinary FM can reload stored state](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverManager.cpp#L363-L421) without full rebuild. The [receive floor](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/GenerationStateManager.cpp#L29-L41) and [proposal, update and upload rules](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/GenerationStateManager.cpp#L253-L330) are distinct from FM ownership. | Exact successor grants, a fresh generation and an LFUM barrier are Kuberic policy, not universal RA invariants. |

The receiver matters too. Native FM [filters stale epochs and replica
instances](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnitMessageTask.cpp#L195-L224)
before applying action-specific checks. In contrast to logical FM sends,
[RA peer sends](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/Infrastructure.SendMessageActions.h#L53-L88)
carry the sender's send generation and target a specific Node incarnation.
Neither a sender-side validity check nor a successful write proves that
the receiver still wants the result.

**The active-copy failure is a transport design question.** The pinned
[fube adapter](../../fube/crates/libs/fube-node/src/control/mod.rs#L238-L269)
requires an empty reply queue to resume. The [build path](../../fube/crates/libs/fube-ra/src/peer.rs#L735-L769)
can [regenerate success on an exact retry](../../fube/crates/libs/fube-ra/tests/entity.rs#L14708-L14789)
without another completed copy, but rejects a changed request for the
same lifetime. This proves neither active-copy takeover nor a need to
add session tags to every RA effect. Review one-way loss and retry
separately from extraction.

Kuberic has neither native Federation nor the replicated FM service. It
must still establish [authority and current intent](../background/operator-restart-research.md#service-fabric-fm-state-and-recovery)
before accepting results. Native loss tolerance is not permission to drop
or redirect queued work in the current adapter. Keep the existing refusal
until a replacement path proves safe under loss, duplication and stale
delivery.

## What can be reused today

Kuberic already embeds fube libraries, not `fube-node-runner`. At fube
`667565267f1438e25f47dab834b7d9887159c93b`:

- [Kuberic's drive loop](../../kuberic-node/src/lib.rs#L543-L627) already
  calls `Node::drive`, selects links and advances the control adapter.
  [Local execution](../../fube/crates/libs/fube-node/src/local.rs#L3123-L3163)
  sends `BuildIdle`, open and close to the RA proxy (RAP). Leave that path
  intact.
- [External work](../../fube/crates/libs/fube-node/src/local.rs#L3218-L3265)
  includes both `LocalResponse` receipts (such as `AddReplicaReply` and
  peer messages) and `ExternalPending` work (such as reports and timers).
  `take_external_up_to` alone misses the former. The current
  [adapter](../../fube/crates/libs/fube-node/src/control/mod.rs#L405-L490)
  consumes whole receipt batches and combines native checks with delivery.
  Split that responsibility rather than racing it for receipts.
- [Peer replacement](../../kuberic-node/src/replacement.rs) updates the RA,
  transport targets, queued peer work and ingress in order. A failure partway
  through can leave the host unable to continue safely.
- [FM handover](../../kuberic-node/src/handover.rs) reads `EntityState`,
  `RemoteIdle`, swap and configuration stages. After a promotion, the last
  completed configuration can still describe the *previous* admission.
  Kuberic has to know when to use the retained swap request instead.

The new interface should expose the action and its native constraints,
not mutable queues or RA state. Kuberic decides whether the destination
is authorized. Fube decides whether the action is still valid.

## Deployment and ownership

```text
Operator reconciler ---- writes status ----> KubericSet
       |                                         | get / list / watch
   Kuberic FM                                    v
       |             Replica Pod: kuberic-node-host
       |                Kuberic observer + authority policy
       |                            |
       +-- native control <-> Kuberic dispatcher <--> peer RAs
                                |           ^
                       commands |           | external actions
                                v           |
                         fube-node::local::Node
                           fube-ra + volatile store
                           Hosting / RAP IPC
                                |
                         Application process
                           RAP, service, replicator <--> peer replicators
```

The [Kuberic supervisor](../../kuberic-operator/src/node.rs) owns the host
process and verifies termination of the pair. Fube's local executor activates
and cleans up the application. The host and application form
[one failure unit](lifetime.md). No sidecar or standalone fube executable
is needed.

### Kubernetes access stays in `kuberic-node-host`

Keep the [in-cluster client](../../kuberic-node/src/main.rs) and
[observer](../../kuberic-node/src/observer.rs) in Kuberic. The observer
runs alongside the dispatcher in the same process. The operator provides
[a projected service account token and namespaced RBAC](../../kuberic-operator/src/access.rs)
for `get`, `list` and `watch` on the named parent `KubericSet` only.
The Pod reads that resource, not the CRD definition. Only the operator
writes status.

For a [disposable pair](../../kuberic-node/src/observer/pairs.rs):

1. At startup, Kuberic checks the namespace, parent UID, Pod UID and
   committed assignment against the launch configuration before starting
   native execution.
2. A watch event prompts a fresh parent read. Kuberic validates the owner
   and peer bindings. A stale event or failed read cannot authorize a change.
3. The observer passes validated changes to the dispatcher. It coordinates
   native admission and peer binding with its route table. Fube receives
   no Kubernetes client, credentials, resource versions or `KubericSet`
   objects.

The operator commits intent before FM dispatch. The observer can lag that
commit, so the Node checks the authorized source, generation and local
bindings, not the latest CRD revision for every command. A watch event
never issues a replica command. Neither Kubernetes nor the observer
participates in application writes.

### Who controls each action?

| Boundary | Kuberic | Fube |
| --- | --- | --- |
| Incoming FM command | FM dispatches committed intent; Node checks owner and binding | Validate native message, generation, epoch and entity state |
| One-way FM result or report | Resolve the authorized FM and perform delivery | Produce typed body, reject stale effects and track any required semantic ACK |
| Peer traffic | Bind an exact Node incarnation to a Pod address and link | Choose peer, enforce native generation and validate peer progress |
| Open, close, copy, role change | Observe outcome; do not intercept application calls | Drive Hosting, RAP IPC and completion back into RA |
| Application exit | Stop the disposable pair and obtain termination evidence | Report local loss and cleanup, not permission to replace |
| Reconfiguration | Commit FM intent and validate results before publishing | Execute progress queries, quorum checks, catch-up, demotion and activation |
| RA state | No per-action CRD writes or durable Pod journal | Commit to the in-memory store before releasing effects |

The application uses its own runtime and replicator (`fube-runtime` and
`fube-data` in the current fixture). Neither belongs in the FM. This request
does not require fube's local FM, Federation, placement engine, persistent
RA recovery or a fork of the RA for Kubernetes.

## Example: building a replacement

1. The [FM](../../kuberic-fm/src/state.rs) proposes a replacement. The
   reconciler [commits the assignment](authority.md) before dispatching
   `AddReplica`. The Primary's dispatcher checks the sender and binding
   and submits the command through native ingress.
2. The RA emits `PeerCreateReplica` for the new incarnation. Kuberic
   resolves that exact peer and sends the typed message. The returned
   `CreateReplicaReply` goes back through peer ingress. It proves neither
   successful copy nor active membership.
3. Fube executes `BuildIdle` locally through RAP and feeds the callback
   into the RA. No Kubernetes round trip is needed for the callback.
4. The dispatcher routes `AddReplicaReply` to the authorized FM. A local
   write is not FM acceptance. The FM validates the result against pending
   work before proposing admission. The operator commits that separate
   intent before `DoReconfiguration`. The Idle cannot vote yet.

## Authority changes and recovery

Build on the [existing authority extension](../../kuberic-node/src/authority.rs).
Kuberic validates the parent, owner and assignment and authorizes an exact
predecessor/successor pair. Fube enforces native admission and generation
ordering. Permission to negotiate is not permission to send ordinary control
as the successor. Recheck authority after a wait; refuse stale grants.

For peer replacement, Kuberic verifies predecessor termination, the
committed replacement assignment and the local removal epoch. It stops
old ingress, coordinates fube's native peer fence with route and ingress
changes, and only then permits traffic to the successor. A capacity
refusal before mutation can be retried; a partial rebind is terminal.
Neither a socket close nor disabled Service routing proves writer termination.

After FM loss, distinguish the native build result from the disposition
of its delivery. The RA may have a ready replica while the dispatcher
still has an unresolved send. Kuberic must check both before handover.
Its recovery profile requires generation negotiation, local failover unit
map (LFUM) reconciliation and an exact retry of eligible pending work.
Inventory alone cannot complete the operation.

Apply the same distinction to configuration and promotion: expose the
native outcome, voter identities, roles, endpoints and relevant progress
where available. If Kuberic requires additional history that fube cannot
prove, leave that recovery case unsupported. Do not expose mutable queues or
require callers to infer replayability from internal stage names. Unknown
or unsupported evidence must block recovery, not trigger a fresh bootstrap.

## Migration and acceptance

1. **Resolve the [questions for fube](#questions-for-fube) before fixing the API.**
   Exercise it without Kubernetes. Keep the existing adapter as a caller
   of the shared native machinery, not a second consumer on the same Node.
2. **Migrate Kuberic without changing outcomes.** Keep `Node::drive`,
   ingress, the observer and supervisor. Replace the adapter's routing
   decisions with the Kuberic dispatcher. Verify that a changed parent
   or local Pod binding cannot authorize handover or peer replacement.
   Run the existing [process and KinD journeys](validation.md) for bootstrap,
   failover, replacement, restart and cleanup. Active-copy and late-reply
   cases must still refuse takeover at this stage.
3. **Qualify lost build replies before changing recovery.** Compare the
   native one-way delivery and retry path with the
   [adapter-specific retirement alternative](validation.md#reply-retirement-review).
   Interrupt copy across an FM change, lose or duplicate the result, and
   verify no repeat of a completed copy, no second allocation and no
   admission from stale evidence. An in-progress build may receive retries.
   Qualify configuration replies separately.

The boundary works when Kuberic can change FM discovery without modifying
the RA, and fube can change local execution without Kuberic reimplementing
RAP or interpreting private queues.
