# Integrating fube's ControlledNode into Kuberic

[Configured links](#dispatch-decisions) | [Logical FM recovery after pair loss](fm-handover.md) | [Node integration guide](fube-node-api.md) | [Migration](#migration-and-acceptance)

**Default: both Node lifetimes use `ControlledNode`.**
[youyuanwu/fube#135](https://github.com/youyuanwu/fube/pull/135) introduced
`fube_node::control::ControlledNode`. [youyuanwu/fube#138](https://github.com/youyuanwu/fube/pull/138) added the
[lifecycle, reply and failure-fencing APIs](fube-node-compatibility.md#what-the-new-pin-covers).
The [Kuberic dispatch loop](../../kuberic-node/src/dispatch.rs) uses one
owner after fresh NodeUp. This does not enable additional recovery cases.

**Logical routing is opt-in for fresh disposable pairs.** [R10](fm-handover.md#r10-recovery-contract)
includes typed operation tables and `LogicalNode` with replay after
verified peer exit, fenced replacement and attach-before-start. Kuberic
selects one [owner](../../kuberic-node/src/owner.rs) from the immutable
allocation and coordinates [readiness across Pods](fm-handover.md#configured-recovery-barrier).

**Decision:** keep the drive loop in `kuberic-node-host`. Kuberic discovers
the Failover Manager (FM) and peers, validates Kubernetes authority and
selects an authorized route. `ControlledNode` owns the local Node, native
Reconfiguration Agent (RA) execution, ingress, send attempts, timers and
semantic acknowledgements. Kuberic cannot rewrite an action or manufacture
its completion. The host readiness exchange uses the existing FM Service;
it requires no sidecar or persistent Pod store.

Using `fube-ra` alone would make Kuberic implement Hosting registration,
leases, application IPC and callback delivery. Embedding a complete Node
would put FM discovery and peer routing behind the wrong boundary. Reusing
local execution lets fube evolve toward native Service Fabric (SF) semantics
while Kuberic supplies the infrastructure that native Federation provides.

## Dispatch decisions

The [upstream contract](../../fube/docs/cluster/ExternalRaDispatch.md)
answers the seven design questions for **configured links**. This profile
does not implement native Federation routing.

1. **Dispatch interface.** Pull eligible metadata from `offers()` and
   select an `ActionId` and registered `BindingId`. Fube owns the payload
   and completion. There is no host transport trait or public raw drain.
2. **Logical FM delivery.** Kuberic discovers the authorized FM. Without
   a route, fube retains unsent work. Native loss and regeneration are
   not an option the host can enable by dropping a queued reply.
3. **Owner changes.** Fence and join the predecessor, prove the initial
   drain, then negotiate on a new binding. Only matching activation traffic
   can be held across installation. No FM reply may cross the barrier.
4. **Ambiguous sends.** Cancelling an event waiter does not cancel its
   write. A possibly submitted failure retires the link. FM uncertainty
   blocks rebinding and is terminal for the disposable pair; a peer
   failure alone does not authorize replacement.
5. **Ordering and backpressure.** One ordinary send at a time, one FM
   reply FIFO and one shared peer reply FIFO. [Ordered collection](../../fube/docs/cluster/ExternalRaDispatch.md#ordering-and-capacity)
   stops at a full destination, not at the first unsent result.
   Kuberic must bound waits, not skip the head.
6. **Peer replacement.** Fube binds the exact incarnation and RA send
   generation. Kuberic proves termination and assignment, waits for
   confirmed link closure and retries only `PeerReplacementError::Busy`
   within the original deadline.
7. **Native retry compatibility.** Exact `AddReplica` replay suffices for
   a completed build. Widening the accepted request for the same replica
   lifetime would require independent native evidence and `fube-ra` tests.

## Native SF semantics come first

The reference here is Microsoft Service Fabric source at
`3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d`, the baseline used by
[fube's protocol notes](../../fube/docs/cluster/NativeRaProtocol.md).
This is a source comparison, not a claim of runtime parity. In particular,
the word *reply* does not imply a response on the original connection.

| Question | Native SF behavior at that revision | Implication for Kuberic |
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

**A completed copy is not a drained transport.** The configured profile
[requires empty reply queues at initial drain](../../fube/docs/cluster/ExternalRaDispatch.md#initial-drain-and-installation-predicates).
The [build path](../../fube/crates/libs/fube-ra/src/peer.rs#L949-L984)
can [regenerate success on an exact retry](../../fube/crates/libs/fube-ra/tests/entity.rs#L15784-L15865)
without another completed copy, but rejects a changed request for the
same lifetime. This proves neither active-copy takeover nor a need to
add session tags to every RA effect. Review one-way loss and retry
separately from migration.

Kuberic has neither native Federation nor the replicated FM service. It
must still establish [authority and current intent](../background/operator-restart-research.md#service-fabric-fm-state-and-recovery)
before accepting results. Native loss tolerance is not permission to drop
or redirect queued work in the controlled owner. Keep the existing refusal
until a replacement path proves safe under loss, duplication and stale
delivery.

## Target deployment and ownership

The diagram shows the target Kuberic integration with R10. `LogicalNode`
owns the FM connection inside the existing host process. Kuberic supplies
discovery and authorization and drives peer link input. A logical action
can outlive a connection. A physical attempt cannot move to another link.

```text
Operator reconciler ---- writes status ----> KubericSet
       |                                         | get / list / watch
   Kuberic FM                                    v
       |                        Kuberic observer + drive loop
       |                              | grants, routes  ^ events
       |                              v                 |
       +-- native control <--> LogicalNode (FM route) --+
                                      |
                               fube dispatch core <--> peer routes <--> peer RAs
                                      |
                               local::Node + volatile RA store
                                      | Hosting / RAP IPC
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
3. The observer passes validated changes to the drive loop. It coordinates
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
| FM connection | Resolve and authorize the candidate; recheck after waits | Fence the old binding, settle attempts and negotiate the candidate independently of queued logical results |
| One-way FM result or report | Supply the authorized route and current recovery intent | Retain bounded work, revalidate eligibility, settle each attempt and track any required semantic ACK |
| Peer traffic | Bind an exact Node incarnation to a Pod address and link | Choose peer, enforce native generation and validate peer progress |
| Open, close, copy, role change | Observe outcome; do not intercept application calls | Drive Hosting, RAP IPC and completion back into RA |
| Application exit | Stop the disposable pair and obtain termination evidence | Report local loss and cleanup, not permission to replace |
| Reconfiguration | Commit FM intent and validate results before publishing | Execute progress queries, quorum checks, catch-up, demotion and activation |
| RA state | No per-action CRD writes or durable Pod journal | Commit to the in-memory store before releasing effects |

The application uses its own runtime and replicator (`fube-runtime` and
`fube-data` in the current fixture). Neither belongs in the FM. This design
does not require fube's local FM, Federation, placement engine, persistent
RA recovery or a fork of the RA for Kubernetes.

## Example: building a replacement

1. The [FM](../../kuberic-fm/src/state.rs) proposes a replacement. The
   reconciler [commits the assignment](authority.md) before dispatching
   `AddReplica`. The Primary's dispatcher checks the sender and binding
   and submits the command through native ingress.
2. The RA emits `PeerCreateReplica` for the new incarnation. Kuberic
   selects the exact peer binding and calls `start_send`. The returned
   `CreateReplicaReply` goes back through peer ingress. It proves neither
   successful copy nor active membership.
3. Fube executes `BuildIdle` through the local RA proxy (RAP) and feeds
   the callback into the RA. No Kubernetes round trip is needed.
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

After FM loss, distinguish a completed build from delivery of its result.
The configured profile requires a drained owner before reconnecting. In
[the logical profile](fm-handover.md#connection-lifecycle), an unsubmitted
result waits in memory across reconnection. An ambiguous attempt still
blocks affected recovery. Kuberic requires generation negotiation, local
failover unit map (LFUM) reconciliation and exact retry of eligible work.
Neither inventory nor a new route completes a build.

Apply the same distinction to configuration and promotion: expose the
native outcome, voter identities, roles, endpoints and relevant progress
where available. If Kuberic requires additional history that fube cannot
prove, leave that recovery case unsupported. Do not expose mutable queues or
require callers to infer replayability from internal stage names. Unknown
or unsupported evidence must block recovery, not trigger a fresh bootstrap.

## Migration and acceptance

The [upstream two-Node fixture](../../fube/docs/cluster/ExternalRaDispatch.md#implementation-and-acceptance)
exercises real applications, not Kuberic's three-Node topology, Kubernetes
authority, promotion or Pod replacement. These are downstream requirements:

1. **Drive loop.** Attach `ControlledNode` at fresh bootstrap. Replace
   manual receipt handling, `Adapter` and `LfumUploadState` with the
   [owner-driven loop](fube-node-api.md#drive-loop). Never run both owners.
2. **Routing and replacement.** Register exact bindings, preserve retained
   input and test stale identities, capacity refusal and partial rebinds.
3. **FM recovery.** Carry the existing parent rechecks across the new drain
   and rebind boundaries. Preserve Kuberic's readiness barrier, exact replay
   checks and retained-input semantics, and test grant revocation.
4. **Diagnostics and shutdown.** Use the [pinned lifecycle and reply APIs](fube-node-compatibility.md).
   Account for buffered receipts, fence failed pairs against queued host
   replacement and distinguish retryable executor close from failure.
5. **Qualification.** Run the [downstream acceptance gate](fube-node-compatibility.md#downstream-acceptance-gate) for
   bootstrap, Primary and Secondary loss, replacement, restart and teardown.
   Preserve completed build, promotion and admission replay, and activation
   continuation on both original and promoted Primaries. Active copy,
   incomplete promotion and late unsent replies must still block takeover.

For R10, follow the [downstream acceptance order](fm-handover.md#acceptance-order).
Keep the configured-link controls alongside [logical KinD journeys](../../kuberic-kind-tests/README.md#logical-fm-recovery).
Do not add [reply retirement](validation.md#reply-retirement-review)
to the configured profile or switch profiles on a running Node.

The boundary works when Kuberic can change FM discovery without modifying
the RA, and fube can change local execution without Kuberic reimplementing
RAP or interpreting private queues.
