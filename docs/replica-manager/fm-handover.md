# Logical FM recovery after a disposable pair exits

**KubericSets use logical FM routing.** Coordinate recovery across the surviving Pods without waiting for a
terminated peer or persisting Reconfiguration Agent (RA) state on a Pod.

**Status:** Kuberic pins `06851f3` ([youyuanwu/fube#147](https://github.com/youyuanwu/fube/pull/147),
R27), retaining the R10 [peer-exit contract](#r10-recovery-contract).
Deployed Pods use the [logical owner](../../kuberic-node/src/logical.rs).
FM takeover still requires the [restart flags](../../kuberic-operator/README.md#logical-fm-routing).
Standalone Nodes use [`ControlledNode`](fube-node-api.md).

## Already implemented upstream

| Capability | Boundary for Kuberic |
|---|---|
| [Typed operation tables][contract] generate one-way FM, RA and peer bindings. Bootstrap methods have explicit correlated codecs and handlers. | Both configured lifetimes use [typed FM operations](../../kuberic-fm/src/operations.rs). The standalone byte-facing `State` API still decodes native action names for callers without a `Link`. |
| [Logical FM routing][logical] owns the FM connection, reads, retries and closure. Local execution and eligible peer traffic can progress behind bounded, unsent FM work. | Select the profile at fresh attachment. The host supplies discovery and authority and still owns peer link input. Never run two effect consumers. |
| [Exact replay][replay] can supersede one held successful build or final configuration result. | The host authorizes the held action on the candidate binding. The [core][supersede] requires the applied retry and its matching result. Reconnection, matching bytes or a write alone do not prove completion. |
| [R10 replay after peer exit][exited] admits one fenced loss for a completed volatile 3/2 configuration. | Kuberic verifies physical exit and committed loss. An absent link alone is insufficient. |
| [R10 process tests][cases] cover termination, recovery, replacement and another FM route loss. | The two embedded survivors use a test FM ledger. Kuberic separately exercises [real Pods and operator restart](../../kuberic-kind-tests/README.md#logical-fm-recovery). |
| [R26 distinguishes the first removal from a retry](../../fube/docs/cluster/ExternalRaDispatch.md#r26-idempotent-removal-across-fm-handover). | [Retirement takeover](failed-idle-retirement.md#unsent-removal-reply) can supersede one held Dropped result with the exact retry echo. The FM must accept removal before reassignment. |
| [R27 permits logical handover after a drained redirect](../../fube/docs/cluster/ExternalRaDispatch.md#r27-drained-redirect-handover). | [Undispatched redirect recovery](redirect-handover.md) verifies both first-round histories. Only the selected candidate's new election can complete the promotion. |

Keep these contracts. Do not add a second router, a host queue-discard
operation or a persistent outbox. See [Kuberic integration](#kuberic-integration).

## R10 recovery contract

### Replay after a confirmed exit

Start with volatile voters A.1, B and C. A.1 exits. The operator verifies
termination and commits the loss. B and C complete promotion of B, but
the FM disappears before receiving B's final `DoReconfigurationReply`.
The new FM needs the two survivors and the retained promotion result.
It cannot reconnect to A.1.

R10 keeps `authorize_replay` strict. For a held final configuration
reply after a verified loss, use
[`authorize_replay_after_peer_exit(binding, held, closed, &predecessor)`][exited].
Retain A.1's joined peer binding ID and exact `Placement` until recovery
finishes. Kuberic supplies [physical exit and committed loss evidence](reconfiguration.md#one-decision-regardless-of-event-order).
Fube verifies the retained intent marks that incarnation down and Dropped,
the native transition completed and the stable configuration contains
both Ready survivors. It rechecks the original live survivor binding and
committed evidence at retry admission and activation.

This exception cannot excuse a missing copy target, replacement awaiting
admission or disconnected survivor. It does not supply a vote, authorize
placement reuse or release the held result without an applied exact retry.

### Fenced peer replacement

After the operator commits the two-voter result and assigns A.2, both
survivors must replace A.1 without rebuilding their Nodes. `register_peer`
can bind a link to a known incarnation; it cannot install a new placement.
[`LogicalNode::replace_peer_after_fencing`][replace] requires active
control and returns `Busy` while the final configuration reply is pending.
Only `Busy` is retryable within the original deadline. Neither activation
nor a successful write proves FM acceptance. The [RA checks][ra-replace]
require a newer instance of the same Node ID and completed membership.

The [Kuberic replacement path](../../kuberic-node/src/replacement.rs#L152-L236)
still validates the assignment and removal epoch, updates transport
targets and accepts the new link. The fresh Idle cannot vote until build
and separate admission complete.

### Attach before startup

[`LogicalNode::start`][start] supports [Kuberic's existing order](../../kuberic-node/src/lib.rs#L612-L642):
attach the bootstrapped Node, register peers, then start the application.
Keep one cleanup owner on partial startup, shutdown and failure.

### Upstream process coverage

The [process fixture][process] terminates a standalone Primary or Secondary,
verifies its application exited and joins both lost links. It exercises
late `End` and pending `GetLSNReply`, `DeactivateReply` and `ActivateReply`
with the two survivor arrival orders. It replaces A.1, rejects a stale
reply, checks one copy and separate admission, promotes A.2 and verifies
acknowledged data and a new write.

A second route loss during replacement build or activation requires all
three current Nodes to participate; A.1's old exit proof no longer applies.
This does not extend Kuberic's single-successor authority policy.

## Kuberic integration

### Recovery barrier

The [successor FM](../../kuberic-fm/src/recovery.rs) accepts every required
native session **before** proposing a generation. A completed removal or
[pending launch](reconfiguration.md#bound-replacement-waiting-for-launch)
needs both survivors. During [fresh registration](reconfiguration.md#interrupted-replacement-registration)
each voter must finish registering its exact replacement peer before
negotiation. The replacement waits for both voter confirmations before
dialing the successor. After
registration, build and admission also need the bound replacement.

For a bound build with registration accepted, the replacement's first
connection is a temporary [attachment check](reconfiguration.md#final-replicaup-reply-lost-after-commit)
on the same Service. An attached Node opens its native session only after
confirmation. An unattached host keeps its challenge channel until both
voters finish recovery. No missing session is treated as an empty inventory.
If the Service refuses the initial TCP connection before the successor
listener is ready, either host may retry within its original deadline
after rereading the same parent grant. Once connected, the attachment
exchange is never retried.

Each native participant opens its [inventory readiness connection](../../kuberic-fm/src/readiness.rs)
only after applying the proposal and settling its reply. This ordering
keeps native framing unchanged without opening another port.

1. The FM checks each connection's source IP against a unique participating
   slot. It challenges each Node separately. The Node re-reads the parent
   and returns the challenge with its independently derived grant: parent
   UID, holder, FM identity and generation, deployment, partition, Pod UIDs,
   placements, local slot and exact recovery intent. All must match before
   **any** `GenerationUpdate`. For a redirect, the v2 readiness response
   also carries [bounded, volatile election evidence](../../kuberic-fm/src/redirect.rs).
   Mixed first-round and completed-swap responses cannot release inventory.
2. The FM validates and acknowledges each correlated LFUM. A fresh challenge
   on the same connection requires an [observed upload completion](../../kuberic-node/src/dispatch.rs),
   the matching active source and send/receive generations, no pending
   upload and another successful parent read. A handoff of the ACK alone
   is insufficient. The FM requires every confirmation before exact replay;
   it never sends a second `GenerationProposal`.

The Node polls these exchanges alongside the logical owner, checking
the binding, local recovery evidence and peer inputs.
The temporary channels carry neither replica data nor authority to change
membership. They are scoped to the existing 45-second recovery budget.
No Pod storage or Kubernetes write permission is required. This protocol
requires matching operator and Node versions.

### Connection lifecycle

Keep the [exact successor claim](../../kuberic-operator/src/reconciler.rs#L170-L230),
[parent rechecks](../../kuberic-node/src/observer.rs#L15-L107), fresh RA
generation and local failover unit map (LFUM) upload. A generation is
neither a writer fence nor a partition epoch. The [compact parent record](authority.md#proposed-durable-state)
does not contain the live evidence needed to reconstruct the request.

1. **Resolve and connect.** Fence and join the old FM binding. Give
   `LogicalNode` the exact authorized successor via `grant_fm`; keep polling
   `drive` and `next_event` rather than reading the FM link a second time.
   Continue processing eligible peer traffic and supervision. Revoke stale
   grants by binding ID. If the Service has not converged and a dial fails
   **without installing a binding**, re-read the parent and retry the same
   assignment within the original deadline. Never redial an installed
   session or treat an uncertain write as unsubmitted.
2. **Coordinate before update.** Use the [host barrier](#recovery-barrier).
   Logical participants require [`inventory_ready()`][inventory] on each Node and
   account for host-held and in-transit peer work before **any**
   `GenerationUpdate`. A local empty queue is not distributed readiness.
   Before answering a challenge, wait for any new peer work to settle.
   Keep the voted RA state in memory until activation. A local timer or receipt
   may temporarily make the Node busy: wait for it to drain within the original
   deadline, checking that the committed state and binding are unchanged. Never
   consume a generation update, confirm the upload or read a recovery
   retry while busy. During admission, a
   late, exact `Activate` or `ActivateReply` retry for the completed replacement
   is not a new transition. Keep it in the original peer's receive slot until
   activation, then submit it unchanged for the RA's stale-generation check.
   [Check the original generation, peer and completed request](../../kuberic-node/src/handover.rs);
   reject other input rather than treating it as a duplicate. Keep waiting for copy or
   `End` outside the individual wire receive deadline, within the
   [overall recovery budget](../../kuberic-fm/src/runtime.rs#L315-L347).
3. **Confirm upload consumption.** `LogicalNode` [accepts proposals only while negotiating][admit]. Require a positive
   host readiness signal for the candidate after the [matching upload
   event and transition to `Reconciling`][upload]. The FM handing off an ACK
   does not prove the Node consumed it. Signal readiness for replay only
   after the Primary has prepared the applicable path below.
4. **Reconcile and activate.** Validate all inventories against committed
   membership, pending intent and repair lineage. For one eligible held
   result use `authorize_replay(binding, action)` with all peers live, or
   the [peer-exit path](#replay-after-a-confirmed-exit) for the completed
   voter loss or [Idle removal](failed-idle-retirement.md#unsent-removal-reply).
   Use the closed binding for the specific loss. Signal readiness before the FM retries.
   Require the applied retry and matching fresh result before `activate_fm`
   exposes it for sending. For a [held Add after verified Idle exit](failed-idle-retirement.md#unsent-add-reply),
   only the exact removal may supersede Add. Activation can precede the
   RAP reply, but cleanup cannot. For a drained Node there is no action ID to
   authorize. `LogicalNode` can activate a drained binding directly; the FM must
   still restrict dispatch to the exact recovery request until it validates
   the response. Preserve the [written-but-unprocessed case](reconfiguration.md#configuration-reply-written-but-not-processed).
   In either path the operator must commit the result before publishing routing.

The readiness exchange is a Kuberic host protocol, not a fube network
message. Do not infer readiness from socket
order or poll a diagnostic flag as authority. On timeout or disagreement
preserve the accepted decision and block.

**Addressing:** [the FM currently identifies a slot by source IP](../../kuberic-fm/src/recovery.rs#L572-L585).
The [logical dial][dial] does not select a local IP like Kuberic's
[`Targets` path](../../kuberic-node/src/handover.rs#L1484-L1511).
Logical routing is limited to Kubernetes pairs where the Pod route uses its
assigned IP. The FM retains the original source check and validates the
exact participant on the readiness channel and in LFUM. Standalone
multi-address loopback uses configured links; do not relax source checks.

### Acceptance order

1. **Typed FM operations.** The FM consumes link-bound `FmReport`
   payloads and holds the original `NodeUp` reply through acceptance.
   [FM observation](../../kuberic-fm/src/state.rs#L1441-L1492) checks source,
   generation and bootstrap before decisions. Retries use `NodeClient` with
   the frozen request and generation. [Node handover](../../kuberic-node/src/handover.rs)
   requires the [host barrier](#recovery-barrier).
2. **Logical profile on fresh disposable pairs only.** The [KinD suite](../../kuberic-kind-tests/README.md#logical-fm-recovery)
   exercises healthy and drained replay, [held copy](validation.md#unsent-build-reply-at-handover)
   and [late configuration](validation.md#unsent-configuration-reply-at-handover).
   Require one build, the same assignment and acknowledged writes through
   promotion.
3. **Failover and admission parity.** For [interrupted replacement activation](reconfiguration.md#interrupted-secondary-activation),
   the logical host finishes the original peer exchange before inventory;
   all participants must present stable inventories.
   Retain the separate original and promoted Primary scenarios. The
   [logical promotion journeys](../../kuberic-kind-tests/README.md#logical-promotion-recovery)
   also interrupt the original election, role change, catch-up, deactivation
   and activation. Neither survivor may advance generation until both
   retain the completed swap.

[Replacement loss before admission](reconfiguration.md#replacement-loss-during-copy)
records the verified exit separately from the predecessor's retirement.
Neither this record nor a timeout, connection failure or replay exclusion
authorizes another pair.

## Service Fabric evidence

[Microsoft Learn](https://learn.microsoft.com/en-us/azure/service-fabric/service-fabric-concepts-replica-lifecycle)
equates Down and Dropped for volatile replicas. The detailed evidence
below is from the [historical SF 6.4 snapshot](https://github.com/microsoft/service-fabric/commit/3cccfcae4eac60f990e5fb31152d8aa93930619d),
not a claim of current 11.x implementation parity.

| Native behavior | Consequence for the proposal |
|---|---|
| [3/2 FM tests][sf-loss] reconfigure after Primary or Secondary loss. [Rebuild][sf-down] removes a down Node from pending inventory. | Do not require a dead predecessor's socket. Kuberic must still prove termination, not infer it from EOF. |
| [GetLSN][sf-lsn] checks previous and current configurations. [Deactivation][sf-deactivate] accounts for dropped replicas. [Same-epoch replay][sf-replay] depends on the recorded outcome. | Preserve quorum history and required survivor work. A completed result can be regenerated without repeating the election. |
| [Peer routing][sf-peer] targets a Node instance. [AddReplica][sf-instance] distinguishes newer and stale replica instances. | Fence old identities; a new connection is not a replacement assignment. |
| [Generation updates][sf-update] are broadcast and retried. [Proposal and LFUM ACK][sf-ack] update different generation state. | Kuberic's coordinated readiness barrier is a constraint of this integration, not a universal SF handshake. |

### Two different recovery paths

An ordinary FM can [reload stored state and regenerate pending work](../background/operator-restart-research.md#normal-recovery-reloads-state-and-regenerates-work).
A full rebuild instead merges reports. [Native rebuild tests][sf-idle]
combine a Primary's Ready Idle and that Idle's own InBuild report in
either order. The result is a Ready Idle, not a voter. Those examples use
persisted partitions; the [equal-instance merge][sf-merge] is shared.

Kuberic retains the stricter combination: [both voters must agree and
the Idle views must match](../../kuberic-fm/src/recovery.rs#L496-L550).
The [Primary must retain successful copy](../../kuberic-node/src/handover.rs#L313-L328)
and the FM must [validate exact replay](../../kuberic-fm/src/state.rs#L516-L550)
before proposing admission. Inventory alone is insufficient.

[contract]: ../../fube/crates/libs/fube-node/src/control/wire/contract.rs
[logical]: ../../fube/docs/cluster/ExternalRaDispatch.md#r9-logical-fm-transport
[replay]: ../../fube/crates/libs/fube-node/src/control/controlled/logical/replay.rs#L55-L110
[supersede]: ../../fube/crates/libs/fube-node/src/control/dispatch/core.rs#L153-L218
[exited]: ../../fube/crates/libs/fube-node/src/control/controlled/logical/replay/evidence.rs#L166-L283
[cases]: ../../fube/docs/cluster/ExternalRaDispatch.md#r10d-qualify-physical-loss
[process]: ../../fube/crates/tools/fube-cluster/src/node/report_tests/controlled/logical/process.rs
[replace]: ../../fube/crates/libs/fube-node/src/control/controlled/logical.rs#L503-L544
[ra-replace]: ../../fube/crates/libs/fube-ra/src/peer.rs#L428-L479
[start]: ../../fube/crates/libs/fube-node/src/control/controlled/logical.rs#L86-L93
[inventory]: ../../fube/crates/libs/fube-node/src/control/controlled/logical.rs#L346-L357
[admit]: ../../fube/crates/libs/fube-node/src/control/controlled/logical.rs#L263-L300
[upload]: ../../fube/crates/libs/fube-node/src/control/controlled/logical.rs#L416-L440
[dial]: ../../fube/crates/libs/fube-node/src/control/controlled/logical.rs#L134-L176
[sf-loss]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/StateMachineTask.Test.cpp#L975-L993
[sf-down]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/RebuildContext.cpp#L252-L279
[sf-lsn]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L3013-L3055
[sf-deactivate]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L3125-L3162
[sf-replay]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L1355-L1383
[sf-peer]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/FederationWrapper.cpp#L199-L230
[sf-instance]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/ReconfigurationAgent.cpp#L1977-L2041
[sf-update]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/RebuildContext.cpp#L301-L361
[sf-ack]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/GenerationStateManager.cpp#L293-L330
[sf-idle]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/Rebuild.Test.cpp#L163-L209
[sf-merge]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/InBuildFailoverUnit.cpp#L357-L453
