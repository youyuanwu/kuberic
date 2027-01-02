# Replace a failed repair Idle without losing the two voters

**Automatic for KubericSets under the original live operator.** See
[logical FM routing](../../kuberic-operator/README.md#logical-fm-routing).
The original Kuberic proposal called this work R11. Upstream used R11 for
persisted Node restart and delivered the volatile RA change in
[youyuanwu/fube#143](https://github.com/youyuanwu/fube/pull/143) (`6e258b7`).

After voter A.1 exits, B and C complete removal or failover at epoch E.
B is the Primary. A.2 starts empty on the same Node ID and dies during
copy, or after copy but before the FM commits `admitRepair`. The goal is
to build A.3 on another fresh Node instance **without another election,
another voter removal, or a durable RA store on any Pod**.

| Decision | Required evidence | Committed voters |
|---|---|---|
| Stop building A.2 | Fence its exact assignment against admission; verify its physical exit independently of link loss. | B, C at E |
| Retire A.2 on B | FM accepts the matching successful `RemoveReplicaReply` from B for the opened Idle. | B, C at E |
| Allocate and build A.3 | New placement fence, higher identities, fresh Open and successful copy. | B, C at E |
| Admit A.3 | Separate `DoReconfiguration`, completed native result and membership commit. | B, C, A.3 at E+1 |

If admission already won the race, this protocol does not apply. A.2
may have become a voter even if the FM did not receive the final reply.
Do not erase that intent or fall back to the two-member view.

## Service Fabric evidence

[Microsoft Learn][lifecycle] says an InBuild replica goes Down on host or
Node failure, Down and Dropped are equivalent for volatile services, and
an Idle must be built and promoted to participate in quorum. The source
and test cases reviewed below are from the [historical SF 6.4
snapshot][snapshot]. They establish what that version did, not current
SF implementation details.

1. **Dropping an Idle leaves work on the Primary.** [FM `OnReplicaDown`][down]
   can set `IsPendingRemove` while the reconfiguration Primary is available,
   then clear the nonmember's roles. A [failed Add reply][add-failure] can
   also create this obligation. [PendingTask][pending] sends `RemoveReplica`
   to the Primary. `DeleteReplica` targets the destination independently.
   Neither deletion nor observing process exit completes the other operation.
2. **Cancellation is not removal.** [RA][remove] can reply locally for an
   unknown, InCreate or already-down remote. For a known up Idle it enters
   `InDrop` and asks the local Reconfiguration Agent Proxy (RAP) to remove
   it. [RAP][rap] cancels an outstanding build and waits for a retry; it
   does not report that cancellation as success. A subsequent removal can
   succeed even if the replicator reports the replica already absent.
   Kubernetes observing a dead Pod does not select the RA's local-down branch.
3. **Stale work cannot restore the Idle.** [RA reply handling][replies]
   checks the remote instance and build state, ignores failed removals,
   and distinguishes a configured member from an Idle. On success it
   [removes the Idle from the replica store][store] and replies to FM.
   A retry can now hit the [unknown-replica branch][absent]: RA returns
   success with the **incoming** replica description, not the first
   RAP reply. After [stale-message checks][stale], [FM][ack] clears a
   pending removal on success for the matching Node ID and replica
   instance. [RAP's dropped entry][tombstone] suppresses a
   delayed build for that instance but permits a newer one.
4. **Same Node ID does not mean same replica.** FM [reuses a dropped
   slot][reuse] with [new replica and instance IDs][ids]. The [Primary RA][add]
   can use a higher-instance Add to clean up an old Idle and depend on an
   FM retry for creation. Adding the Idle does not itself advance the
   current configuration epoch.
5. **Do not infer a global placement barrier.** The [FM tests][tests]
   distinguish Ready Idle from promotion, show destination deletion and
   Primary removal together, and issue Add for a *different* Node alongside
   removal. [Ordinary Secondary reconfiguration][reconfigure] checks for
   pending Idle removal. Serializing the **same-slot** replacement behind
   explicit removal acceptance is our narrower policy, not a universal SF rule.

## What R10 already does

The [R10 baseline][r10] already had typed [RemoveReplica and reply][wire], [RAP
cancellation and tombstones][runtime], [RA removal and replay][removal],
and [late build suppression][late]. The [RA replacement test][same-peer]
advances replica identity on an unchanged peer. The [SQLite restart
journeys][sqlite] even lose a rebuild Idle during copy, with its reply
held, or after FM acceptance, then remove and rebuild. Their [restart
inventory and catalog proof][sqlite-proof] is not available to an empty
disposable Node. Do not port SQLite or the cluster ledger into Kuberic.

## Process results

Before R12, temporary probes compared R10 production code with one
experimental change to `fube-ra/src/peer.rs`. The [permanent upstream
tests](#fube-r12) now cover these cases and transfer the Primary role to A.3.
The [logical process fixture][process] kept one FM generation and both
survivors alive. A.1 and A.2 ran as separate standalone Nodes in succession;
B, C and fresh A.3 used embedded `LogicalNode` owners with real applications
and peer links. The test driver issued A.3's assignment and admission
directly, **not** through Kuberic or a production FM allocation policy.

| A.2 exit point | R10: B unchanged | R10: B promoted | Experimental Add change |
|---|---|---|---|
| Provider copy held after Open | Admitted A.3 | Rejected admission | Both admitted |
| Successful Add reply received but not applied by FM | Admitted A.3 | Rejected admission | Both admitted |
| Ready Idle accepted by FM, before `admitRepair` | Admitted A.3 | Rejected admission | Both admitted |

In all six R10 runs, removal and its exact retry produced successful
replies, both survivor rebinds succeeded and A.3 built once. During copy,
the first Remove cancelled the stream with **zero** removal replies; the
next Remove completed it. After promotion, `DoReconfiguration` then failed
before catch-up with `repair requires exactly one freshly built Idle and
every surviving peer`. Both peers were present.

In R10 the [full-instance lookup][lookup] missed A.2 when [creating A.3][create].
Removal cleared A.2 from the configuration, but its `RemoteIdle`
remained for reply replay. The [two admission paths][selection] saw two
entries for the same unit: the unchanged Primary selected the single Ready,
unremoved FM Idle, whereas the promoted Primary counted both entries.
Changing only Add left one entry for that unit. All six runs then returned
a successful three-member configuration, with one new build and one A.3
Secondary role callback. B still read `committed=3` and committed write 4.
The temporary experiments did not test promotion of A.3, FM failure or Kubernetes.

### Which layer enforces retirement?

The [bare executor][executor] accepted a higher peer binding with A.2
still building, Ready but unremoved, removal pending, or removal failed.
With simulated completions the unchanged Primary finished A.3 admission
in three of those cases; it rejected admission only when both Idles were Ready. The
experimental Add check rejected all eight premature Adds across the two
histories, and all eight positive RA cases completed.

This is **not** a demonstrated `LogicalNode` bypass. Its [additional
guard][logical] rejected the early rebind on B in every process run.
Conversely, in two separate negative controls, after local removal
completed but while `RemoveReplicaReply` was still queued, B accepted
rebind in both histories. The probe intentionally skipped the documented
host precondition. Local completion is not FM acceptance; a caller must
not use a successful rebind to establish that acceptance.

## fube R12

The [FM Add path][fm-add] still handles exact-instance retries first. On a
miss, [supersede_repair_idle][supersede] checks the volatile 3/2 repair at
E. It requires a single matching old Idle, a successful Open and FM-owned
Dropped removal, two Ready surviving voters, and strictly higher Node and
replica identities. Only the tentative state loses A.2. Normal creation
must accept A.3 on its new binding before publishing the change. The
one-fresh-Idle admission check is unchanged.

The [RA tests][ra-tests] cover rejected Adds without mutation, manual
creation, unopened cleanup, failed or pending removal, replay and stale
A.2 traffic. The [six process cases][process-cuts] kill the standalone
replacement at each cut above, lose and replay the first successful
removal reply, then [rebuild, admit and transfer to A.3][process].
They check one fresh build, two voters at E until admission at E+1,
acknowledged data and a new write through A.3.

**Boundary:** the fixture [scripts FM cancellation and acceptance][process-cuts].
It does not grant Kuberic permission to rebind on EOF, a local write or a
queued reply. FM restart, partitions and further replacement failures are
outside this recovery path.

## Kuberic follow-up after upstream qualification

This section and the restart procedure below describe the **current R12
integration**. Its requirement for a Dropped reply on duplicate removal
changes under the [SF-compatible proposal](#proposed-upstream-change).

The operator freezes version 3 of the parent authority at allocation. It does
not adopt an existing `Blocked` set. [Blocking invalidates the FM][block].
For the eligible case [Kuberic FM][stop] suspends the original build
without invalidating the survivor sessions. Disabled routing is not a writer fence.

- Commit a pending retirement against the original parent revision, owner,
  two voters, E and exact A.2 assignment. Serialize it against `admitRepair`;
  on conflict reread, never infer the winner from delivery order. Require
  the existing [physical proof][proof] and record native acceptance
  separately. `nativeAuthority.repair.idleRemoved` is absent before retirement,
  `false` while pending and `true` only after the successful matching reply
  passes [typed FM dispatch][dispatch] and its parent write commits.
- Stop Add retries and ignore late Add results. Join A.2's failed links
  but keep its placement configured. On B's live FM link retry the same
  Remove at E using the original InBuild descriptor if FM did not accept
  the build, otherwise the accepted Ready descriptor and endpoint. Require
  success from the exact Primary and generation for the right unit and A.2
  incarnation, with Dropped state and matching known endpoint. Do not require
  a reply from A.2. Do not rebind on queued, in-flight or uncertain delivery.
- Only after both proofs may cleanup start. Recheck the failed Pod and
  commit `failedReplacement.cleanupStarted` before requesting its deletion.
  Release A.2's exact Pod finalizer, wait for the Pod to disappear, then
  delete its ConfigMap. Retain A.1's voter-loss history and A.2's failed binding.
  `failedReplacement.vacated` records cleanup, not native success. The
  [authority check][authority] allows one more allocation by resource-version
  compare-and-swap. Advance past all issued identities, bind fresh Pod
  and ConfigMap UIDs before launch, and
  revalidate on both survivors. Reuse [fenced peer replacement][binding]
  on B and C. Only `Busy` is retryable within the original deadline. C
  needs no local RAP receipt for B's removal. Do not model A.2 as a removed voter.
- A lost status response requires an exact reread. Missing proof, changed
  owner or survivor, unknown delivery, deletion, deadline expiry or another
  failure blocks further allocation. Restore routing only after admission
  commits. No RPC queue, RA snapshot or copy progress belongs in status.

## FM restart during retirement

The [retirement restart flag](../../kuberic-operator/README.md#restart-during-idle-retirement)
allows one successor while the binding still names A.2.
`idleRemoved: false` is not proof of native completion. Conversely, `true`
does not let the successor skip replay.

1. Recheck the kubelet termination and supervisor PIDs against A.2, not
   A.1. A deleting or missing Pod requires the retained physical receipt,
   `idleRemoved: true` and `failedReplacement.cleanupStarted: true`.
   Until vacancy commits, require the original UID and configuration of
   any remaining ConfigMap. It cannot disappear before the Pod.
   Retain A.1's removal epoch and placement separately. Fence the old
   owner and disable routing before negotiating with B and C only.
2. Both survivors must retain the removal of A.1 and the binding of A.2.
   Both inventories must agree on B and C at E. B's FM route must be drained.
   If B retains a successful removal, require the exact original request
   and no Idle in either inventory. If removal never started, require
   `idleRemoved: false`, the exact completed build, no native removal record
   and A.2 as a Ready Idle only in B's inventory. It is not a third voter.
3. Send the frozen InBuild or Ready request at B. This is a first dispatch
   or an exact duplicate, never a retry of a pending or failed RAP call.
   Match the Dropped reply against the Ready endpoint if reported, even
   if the old FM had not accepted the Add reply. Validate the new
   generation's reply through the normal Idle removal completion checks.
   Commit `idleRemoved: true` and return to `Restoring` before releasing
   A.2 or resuming interrupted cleanup. Commit vacancy only after both
   names are absent. No voter removal or second election is involved.

After vacancy, validate any staged Pod and empty ConfigMap against the
parent and the `replaces` annotation for A.2. Neither participates in
replay. If the A.3 allocation already committed, keep that identity in
the repair record through replay and require the same allocation when
binding the staged resources. Never roll the record back to A.2 or issue
A.4. The launch configuration still waits for the binding commit.

### Remaining fube boundary

The [KinD refusal probe](../../kuberic-kind-tests/README.md#unsent-removal-reply-negative-probe)
reproduced this on `6e258b745d6f74857f53cac8fbafcf1a81bfda3f`. Kill A.2
after its build, hold the application's removal callback for replica 31,
and kill the original operator. Release the callback only after the
Primary observes its FM route disconnected at generation 1. This leaves
a successful local removal and one unsubmitted `RemoveReplicaReply`.

| Primary | Original FM removal descriptor | Voter configuration epoch | Native grant at generation 2 |
|---|---|---|---|
| Original | InBuild, Add result not accepted | `0x1_0000_0003` | Refused, same action retained |
| Promoted | Ready, Add result accepted | `0x2_0000_0003` | Refused, same action retained |

After the inventory upload, the explicitly armed `kind-faults` Node
called `authorize_replay_after_peer_exit` with the closed A.2 binding and
the sole queued action. Both calls returned `expected one committed
successful RAP result`. The Node withheld its consumption confirmation;
the FM reported that missing confirmation and the parent blocked with
`idleRemoved: false`. The two voters, epoch and A.2 binding stayed fixed.
No A.3 was reserved. Normal builds refuse the queued reply without probing
the grant. In contrast, a [lost status write after delivery](../../kuberic-kind-tests/README.md#restart-during-idle-retirement)
leaves the original route drained and can recover.

An in-flight removal must settle before [inventory readiness](../../fube/crates/libs/fube-node/src/control/controlled/bindings.rs#L333).
If its successful reply remains queued after disconnect, R12 cannot
supersede it. [Logical replay](../../fube/crates/libs/fube-node/src/control/controlled/logical/replay.rs)
only allows a configuration result after peer exit, and the
[exact retry check](../../fube/crates/libs/fube-node/src/control/controlled/incoming.rs#L162)
does not match `RemoveReplica`.

The [Node](../../fube/crates/libs/fube-node/src/local.rs#L2937) records
applied FM commands and RAP completions for builds and reconfigurations,
not removals. The [supersession check](../../fube/crates/libs/fube-node/src/control/dispatch/core.rs#L153)
needs both identities. A matching RA snapshot cannot supply them. Do not
discard a queued result in Kuberic or retry uncertain delivery.

### Proposed upstream change

**Fube should follow SF's idempotent removal semantics, not reproduce
the first reply.** Keep the wire format. Change R12's [duplicate
handling][removal] for ordinary retries as well as FM handover.

#### Native removal

The FM [regenerates RemoveReplica][send-remove] from the [current replica
record][descriptor] while removal is pending. A new FM generation does
not change the partition epoch or make the Idle a voter.

| Primary RA view of the target | Expected behavior |
|---|---|
| Known, up, opened Idle | Enter InDrop and ask RAP to remove it. On success, remove it from the replica store and reply with RAP's remote description (Dropped). |
| Build cancellation or failed removal | Do not report success. Leave removal pending for the FM to retry. RAP treats an already absent replicator entry as success. |
| Unknown, including after successful removal | Reply successfully with the incoming replica description. Do not call RAP again or recreate the Idle. |
| InCreate or already down | Clean up locally and echo the incoming replica description on success. |
| Newer incarnation already present | Ignore the stale request. Never remove the newer replica. |

Apply the normal authority, epoch and incarnation checks first. Keep
RAP tombstones and any volatile completion evidence separate from live
membership. A retained R12 removal record must not cause the RA to send
the old Dropped description for an absent Idle. After [stale checks][stale],
the FM [clears pending removal][ack] on success for the matching Node ID
and replica instance. It must not require a Dropped state, nonempty
endpoint or equality with a previous reply.
Destination deletion and removal of a configured voter remain separate.

#### Fube logical handover

These are local delivery safeguards, not additional SF wire rules:

1. Admit one **unsubmitted** successful `RemoveReplicaReply` only through
   `authorize_replay_after_peer_exit`. Require the closed A.2 binding,
   the same Primary and two Ready voters at E, a live link to the other
   voter, and no unrelated work or uncertain delivery. Neither ordinary
   `authorize_replay` nor configured negotiation with `held = None`
   gains this permission. A.1's voter-loss proof cannot stand in for A.2.
2. Record the original successful RAP removal operation and the applied
   successor `RemoveReplica` command and operation separately. Match the
   held effect to the completed removal of the opened A.2. An absent-Idle
   echo alone does not prove that completion. Recheck the successor FM
   binding and generation, peer bindings and membership before admitting
   the retry and again before activation.
3. For removal only, replace [whole-effect equality][supersede-reply]
   with a typed check of both successful `RemoveReplicaReply` effects
   against their respective operations. Require the same partition, E,
   service, Node instance and replica ID/instance in the requests. The
   original result must match RAP; the fresh result must echo the admitted
   retry's replica description. For example, Dropped with the Open endpoint
   followed by InBuild with an empty endpoint is valid. Check [send
   eligibility][eligibility] against the fresh result too. Preserve the
   existing action, ordering and two-result checks, and exact equality for
   Add and reconfiguration. On mismatch retire neither result.
4. Supersede only the unsent head; send only the fresh reply on the new
   route. Make [peer replacement][logical] return `Busy` while the
   removal reply is queued or in flight. Uncertain delivery fences the
   route. A successful local write is not FM acceptance.

#### Kuberic integration

Kuberic still freezes its own Ready or InBuild request and verifies
physical exit, the two voter inventories and the unchanged repair intent.
Use [A.2's exit](../../kuberic-fm/src/recovery.rs#L277) for the held
reply grant. An already drained route needs no supersession. In both
cases the successor must accept the fresh reply for the outstanding
removal before committing `idleRemoved: true`.

Update the [FM matcher](../../kuberic-fm/src/state.rs#L34) to distinguish
the first RAP result from a successful echo of Kuberic's frozen request.
Keep the [Primary's completion check](../../kuberic-node/src/handover.rs#L94)
separate from that wire check: require the original successful removal
before authorizing replay of a held reply. Verify the opened
Idle's endpoint against the Primary's retained Open and removal evidence,
not an endpoint invented for an InBuild echo. Never use an echo, EOF or
local completion alone as authority to reuse the slot. Only the parent
commit and verified cleanup permit allocation of A.3. No Kubernetes types,
durable RA state or persistent reply queue are needed in fube.

## Acceptance gates

| Layer | Required result |
|---|---|
| fube RA | Verify Dropped on original RAP success, then success echoing the retry descriptor (Ready with endpoint or InBuild without one) without a second application removal. Reject premature Add, failed removal, wrong binding, same/lower identity and a second live Idle. No mutation on rejected Add or late A.2 traffic after A.3 binds. |
| fube logical dispatch | Exercise completion before and after FM disconnect. Reject wrong action, binding, generation, epoch, identity, conflicting endpoint, mixed backlog and uncertain delivery without retiring the held result. Verify one fresh reply and no rebind while it is pending. |
| fube processes | For both Primary histories, interrupt copy, hold a successful build reply, and lose an accepted Ready Idle before admission. Exercise cancellation then retry, and a lost Remove reply. Require unchanged B/C processes and E, one successful A.3 copy and one E+1 admission. Keep the existing [link-loss refusal][refusal]. |
| Kuberic local and KinD | Race EOF, verified exit, admission and conflicting/lost status writes. No exit proof or no native removal means no A.3. Verify fresh UIDs, retained survivor identities, acknowledged data and continuing writes after promoting A.3, then finalizer-driven teardown. Keep [refusal cases][kind] as test-only controls. |

[lifecycle]: https://learn.microsoft.com/en-us/azure/service-fabric/service-fabric-concepts-replica-lifecycle#replicas-of-stateful-services
[snapshot]: https://github.com/microsoft/service-fabric/commit/3cccfcae4eac60f990e5fb31152d8aa93930619d
[down]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnit.cpp#L1274-L1346
[add-failure]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnitMessageProcessor.cpp#L64-L89
[pending]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/PendingTask.cpp#L121-L171
[remove]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/ReconfigurationAgent.cpp#L2044-L2140
[absent]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/ReconfigurationAgent.cpp#L2061-L2081
[send-remove]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/SendMessageAction.cpp#L184-L190
[descriptor]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/Replica.cpp#L632-L649
[stale]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnitMessageTask.cpp#L195-L224
[rap]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnitProxy.cpp#L975-L1063
[replies]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/ReconfigurationAgent.cpp#L4027-L4149
[store]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L354-L364
[ack]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnitMessageProcessor.cpp#L201-L214
[tombstone]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnitProxy.ReplicatorBuildIdleReplicaAsyncOperation.cpp#L150-L182
[reuse]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnit.cpp#L718-L739
[ids]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/Replica.cpp#L555-L580
[add]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/ReconfigurationAgent.cpp#L1977-L2041
[tests]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/StateMachineTask.Test.cpp#L715-L823
[reconfigure]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/ReconfigurationTask.cpp#L37-L64
[r10]: https://github.com/youyuanwu/fube/commit/7098c33e1ab79c9a24f1bc47e78aed062518346f
[fm-add]: ../../fube/crates/libs/fube-ra/src/peer.rs#L973-L1095
[supersede]: ../../fube/crates/libs/fube-ra/src/peer.rs#L916-L971
[ra-tests]: ../../fube/crates/libs/fube-ra/tests/entity/repair_idle.rs
[process-cuts]: ../../fube/crates/tools/fube-cluster/src/node/report_tests/controlled/logical/process/retirement.rs
[executor]: ../../fube/crates/libs/fube-ra/src/peer.rs#L406-L458
[logical]: ../../fube/crates/libs/fube-node/src/control/controlled/logical.rs#L473-L514
[supersede-reply]: ../../fube/crates/libs/fube-node/src/control/dispatch/core.rs#L153-L173
[eligibility]: ../../fube/crates/libs/fube-node/src/control/dispatch/eligibility.rs#L315-L346
[wire]: ../../fube/crates/libs/fube-node/src/control/wire/contract.rs#L119-L167
[runtime]: ../../fube/crates/libs/fube-runtime/src/remote_replicas.rs#L149-L253
[removal]: ../../fube/crates/libs/fube-ra/src/peer.rs#L1452-L1632
[late]: ../../fube/crates/libs/fube-ra/src/peer.rs#L1304-L1319
[same-peer]: ../../fube/crates/libs/fube-ra/tests/entity.rs#L15320-L15418
[sqlite]: ../../fube/crates/tools/fube-cluster/src/tests/restart.rs#L1681-L1970
[sqlite-proof]: ../../fube/crates/tools/fube-cluster/src/fm/node_lifecycle.rs#L794-L839
[lookup]: ../../fube/crates/libs/fube-ra/src/peer.rs#L543-L553
[create]: ../../fube/crates/libs/fube-ra/src/peer.rs#L859-L906
[selection]: ../../fube/crates/libs/fube-ra/src/reconfiguration.rs#L1194-L1274
[process]: ../../fube/crates/tools/fube-cluster/src/node/report_tests/controlled/logical/process.rs#L405-L591
[binding]: ../../fube/crates/libs/fube-node/src/control/controlled/bindings.rs#L229-L278
[refusal]: ../../fube/crates/tools/fube-cluster/src/tests.rs#L7113-L7116
[stop]: ../../kuberic-fm/src/state.rs
[block]: ../../kuberic-operator/src/reconciler.rs
[proof]: authority.md#pair-authority-records
[dispatch]: ../../kuberic-fm/src/operations.rs
[authority]: ../../kuberic-api/src/authority.rs
[kind]: ../../kuberic-kind-tests/README.md#retry-a-failed-idle
