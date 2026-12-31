# Logical FM recovery after a disposable pair exits

**Proposal:** extend fube's `LogicalNode` to replay a completed configuration
after a peer has exited, replace that peer after fencing, and start the
application after attachment. Prove the sequence with a three-Node test
that actually loses the old Primary's process and connections.

**Baseline:** [youyuanwu/fube#140](https://github.com/youyuanwu/fube/pull/140)
merged as `5a58332` (R9). Kuberic still pins `691f1c3` and uses
[`ControlledNode`](fube-node-api.md) for both Node lifetimes. This document
does not change the pin, enable a recovery path or require any persistent
Pod state. FM means Failover Manager; RA means Reconfiguration Agent.

## Already implemented upstream

| R9 capability | Boundary for Kuberic |
|---|---|
| [Typed operation tables][contract] generate one-way FM, RA and peer bindings. Bootstrap methods have explicit correlated codecs and handlers. | Reuse the native bodies, `furpc` and `fubst`. Migrating Kuberic's remaining string dispatch is downstream work. |
| [Logical FM routing][logical] owns the FM connection, reads, retries and closure. Local execution and eligible peer traffic can progress behind bounded, unsent FM work. | Select the profile at fresh attachment. The host supplies discovery and authority and still owns peer link input. Never run two effect consumers. |
| [Exact replay][replay] can supersede one held successful build or final configuration result. | The host authorizes the held action on the candidate binding. The [core][supersede] requires the applied retry and its matching result. Reconnection, matching bytes or a write alone do not prove completion. |
| [Live loopback tests][cases] cover copy, late `End`, transfer and interrupted failover. | These tests use application children and a test FM ledger. They do not qualify Pod loss, Kubernetes authority or a distributed readiness barrier. |

Keep these contracts. Do not add a second router, a host queue-discard
operation or a persistent outbox. The remaining issue is **which peers
must participate**, not how to send `AddReplicaReply`.

## Requested fube changes

### 1. Make replay depend on required participants

Start with volatile voters A.1, B and C. A.1 exits. The operator verifies
termination and commits the loss. B and C complete promotion of B, but
the FM disappears before receiving B's final `DoReconfigurationReply`.
The new FM needs the two survivors and the retained promotion result.
It cannot reconnect to A.1.

R9 [records live peer binding IDs on FM revocation][capture] and
[`replay_ready`][replay] requires as many IDs as configured peers and
every binding still live. B has one live peer but two configured peers.
The [upstream fixture][drop] drops A.1's replica but [keeps its host and
links until teardown][links]. A dropped replica on a live Node is not
the same failure as a terminated pair.

**Requested rule:** retain the strict default. For a completed volatile
removal or failover, allow the host to identify the exact fenced predecessor
for this recovery. Fube must check the exclusion against native state, not
accept an arbitrary list of reachable peers.

1. Bind the exception to the candidate binding and session, held action,
   partition, epoch and predecessor Node and replica incarnations. Require
   confirmed closure of the predecessor's peer binding, settled attempts
   and no unresolved work needing that peer. EOF alone grants nothing.
2. Check the retained removal or failover intent marks that incarnation
   down and Dropped, and the successful, completed configuration no longer
   requires it. A role label, an intermediate configuration or an earlier
   admission is insufficient. Preserve previous-configuration history and
   native quorum checks; do not synthesize a vote or ACK.
3. Require every remaining participant on its exact live binding. Do not
   exempt the copy target, a replacement awaiting admission or a disconnected
   survivor. Recheck membership, bindings, grant and native evidence at
   authorization, retry admission and activation. On ambiguity preserve
   the held result and refuse recovery.

Kuberic supplies [physical exit and committed loss evidence](reconfiguration.md#one-decision-regardless-of-event-order).
Fube checks the native transition and transport. No Pod UID, Kubernetes
client or deployment policy belongs in fube. Excluding A.1 from this replay
does not authorize reuse of its placement.

### 2. Expose fenced peer replacement

After the operator commits the two-voter result and assigns A.2, both
survivors must replace A.1 without rebuilding their Nodes. `register_peer`
can bind a link to a known incarnation; it cannot install a new placement.
Expose `LogicalNode::replace_peer_after_fencing` by delegating to the
[configured owner's existing operation][replace] and [RA checks][ra-replace].
Do not expose mutable access to the inner owner.

Require active control, no pending recovery grant or replay, confirmed
old-link closure, a completed configuration with the predecessor down or
removed, and a strictly newer instance of the same Node ID. Preserve
retired-incarnation fences and the existing error contract. Only `Busy`
is retryable within the original deadline. Reject stale traffic after
replacement, even at the same address. Never transfer a held frame to A.2.

The [Kuberic replacement path](../../kuberic-node/src/replacement.rs#L152-L236)
still validates the assignment and removal epoch, updates transport
targets and accepts the new link. The fresh Idle cannot vote until build
and separate admission complete.

### 3. Preserve attach-before-start

Expose the equivalent of [`ControlledNode::start`][start] on `LogicalNode`.
The [R9 fixture][startup] starts the application before attachment.
[Kuberic attaches first](../../kuberic-node/src/lib.rs#L579-L604), registers
the peer links, then starts the application. Preserve that order and keep
one cleanup owner on partial startup, shutdown and failure. This is an
embedding API request, not a new Service Fabric (SF) protocol rule.

### Upstream regression test

Extend the three-Node fixture. Commit an application write, terminate
A.1's host and child, close its links to B and C and leave B-C live.
Verify A.1 stays absent throughout FM recovery. Run once with A.1 as the
Primary and once as a Secondary.

- Interrupt the FM before and after the surviving Primary collects its
  unsent final result. For promotion, also delay `GetLSNReply`,
  `DeactivateReply` and `ActivateReply` separately. Vary survivor arrival
  order. Complete the original peer phases before raising any receive floor.
- Require matching survivor inventories, the exact applied retry and one
  final result. No contact with A.1, new election, repeated role change or
  extra allocation. Read the acknowledged value and commit another write.
- Replace A.1 with A.2 through the public API. Reject a late A.1 message,
  prove one copy and no early vote, then admit A.2 and verify data and
  teardown. Include attach-first startup failure and cleanup.
- Refuse a missing or mismatched fence, pending transition, live predecessor
  binding, lost B-C link, changed survivor incarnation, ambiguous write or
  revoked candidate. Keep the existing all-links-live and configured-link
  refusal cases as controls.

## Kuberic integration

### Connection lifecycle

Keep the [exact successor claim](../../kuberic-operator/src/reconciler.rs#L170-L230),
[parent rechecks](../../kuberic-node/src/observer/pairs.rs#L15-L55), fresh RA
generation and local failover unit map (LFUM) upload. A generation is
neither a writer fence nor a partition epoch. The [compact parent record](authority.md#proposed-durable-state)
does not contain the live evidence needed to reconstruct the request.

1. **Resolve and connect.** Fence and join the old FM binding. Give
   `LogicalNode` the exact authorized successor via `grant_fm`; keep polling
   `drive` and `next_event` rather than reading the FM link a second time.
   Continue processing eligible peer traffic and supervision. Revoke stale
   grants by binding ID. Never treat an uncertain write as unsubmitted.
2. **Coordinate before update.** Replace the [serial FM handshake](../../kuberic-fm/src/recovery.rs#L572-L652).
   Connect and propose to all required participants first. Collect
   readiness bound to the same owner, round, intent and participant
   identities. Require [`inventory_ready()`][inventory] on each Node and
   account for host-held and in-transit peer work before **any**
   `GenerationUpdate`. A local empty queue is not distributed readiness.
   Invalidate readiness on changed evidence. Keep waiting for copy or
   `End` outside the individual wire receive deadline, within the
   [overall recovery budget](../../kuberic-fm/src/runtime.rs#L315-L347).
3. **Confirm upload consumption.** Replace the second `GenerationProposal`
   used as a [post-LFUM probe](../../kuberic-node/src/handover.rs#L883-L895).
   R9 [accepts proposals only while negotiating][admit]. Require a positive
   host readiness signal for the candidate after the [matching upload
   event and transition to `Reconciling`][upload]. The FM handing off an ACK
   does not prove the Node consumed it. Signal readiness for replay only
   after the Primary has prepared the applicable path below.
4. **Reconcile and activate.** Validate all inventories against committed
   membership, pending intent and repair lineage. For one eligible held
   result call `authorize_replay(binding, action)` before the FM retries.
   Require the applied retry and matching fresh result before `activate_fm`
   exposes it for sending. For a drained Node there is no action ID to
   authorize. R9 can activate a drained binding directly; the FM must
   still restrict dispatch to the exact recovery request until it validates
   the response. Preserve the [written-but-unprocessed case](reconfiguration.md#configuration-reply-written-but-not-processed).
   In either path the operator must commit the result before publishing routing.

The readiness exchange between separate Pods and the FM is a **downstream
design requirement**, not an existing R9 network message. Qualify it with
delayed, duplicated and stale signals. Do not infer readiness from socket
order or poll a diagnostic flag as authority. On timeout or disagreement
preserve the accepted decision and block.

**Addressing:** [the FM currently identifies a slot by source IP](../../kuberic-fm/src/recovery.rs#L572-L585).
R9's [logical dial][dial] does not select a local IP like Kuberic's
[`Targets` path](../../kuberic-node/src/handover.rs#L1270-L1287).
Verify Pod and multi-address loopback routing or establish the slot
through an independently validated Node identity. Do not weaken source
checks or make source-IP selection a native RA rule.

### Acceptance order

1. **Configured links first.** Review the pin update separately. Adapt
   the [test fixture](../../kuberic-node/src/handover.rs#L618-L636) for
   `RemoteIdle::fm_operation` and `RemoteBuild::refresh_pending`. Migrate
   [FM observation](../../kuberic-fm/src/state.rs#L1420-L1467) and Node
   dispatch to available typed operations without losing source, generation,
   bootstrap or exact-intent checks. Preserve both Node lifetimes.
2. **Logical profile on fresh disposable pairs only.** After the upstream
   changes and readiness coordination, repeat healthy and drained replay,
   [held copy](validation.md#unsent-build-reply-at-handover) and
   [late configuration](validation.md#unsent-configuration-reply-at-handover)
   in isolated KinD. Delay operator discovery independently of copy.
   Require one build, the same assignment and acknowledged writes through
   promotion. Keep fixed Nodes and the configured path unchanged.
3. **Failover and admission parity.** Repeat the physical-loss fixture
   with real Pods, including [interrupted promotion](reconfiguration.md#missing-promotion-peer-replies).
   Requalify [interrupted replacement activation](reconfiguration.md#interrupted-secondary-activation)
   under both Primaries. R9's inventory gate expects no pending activation
   continuation; finish eligible peer work before update or keep the case
   blocked. Never silently replace the configured path's existing guarantee.

[Replacement loss before admission](reconfiguration.md#replacement-loss-during-copy)
still needs a separate Kuberic retirement and allocation decision. No
timeout, connection failure or replay exclusion authorizes another pair.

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

[contract]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/libs/fube-node/src/control/wire/contract.rs
[logical]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/docs/cluster/ExternalRaDispatch.md#r9-logical-fm-transport
[replay]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/libs/fube-node/src/control/controlled/logical/replay.rs#L12-L66
[supersede]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/libs/fube-node/src/control/dispatch/core.rs#L153-L173
[cases]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/tools/fube-cluster/src/tests.rs#L7087-L7140
[capture]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/libs/fube-node/src/control/controlled/logical.rs#L177-L185
[drop]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/tools/fube-cluster/src/node/report_tests/controlled/logical.rs#L860-L875
[links]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/tools/fube-cluster/src/node/report_tests/controlled/logical.rs#L902-L926
[replace]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/libs/fube-node/src/control/controlled/bindings.rs#L228-L281
[ra-replace]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/libs/fube-ra/src/peer.rs#L404-L457
[start]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/libs/fube-node/src/control/controlled.rs#L482-L491
[startup]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/tools/fube-cluster/src/node/report_tests/controlled.rs#L93-L120
[inventory]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/libs/fube-node/src/control/controlled/logical.rs#L320-L332
[admit]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/libs/fube-node/src/control/controlled/logical.rs#L253-L278
[upload]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/libs/fube-node/src/control/controlled/logical.rs#L384-L406
[dial]: https://github.com/youyuanwu/fube/blob/5a58332f7fa25bfd208d8d6f645d200f8e482e7e/crates/libs/fube-node/src/control/controlled/logical.rs#L118-L156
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
