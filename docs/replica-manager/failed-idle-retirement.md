# R11 proposal: replace a failed repair Idle without losing the two voters

**Proposed, not enabled.** Change the Primary RA's [FM Add path][fm-add],
not the admission quorum check. On a fenced, higher Node instance, replace
the exact retired repair Idle instead of appending a second record. This
was sufficient in [six local process experiments](#process-results).
Kuberic still [blocks on replacement loss](reconfiguration.md#replacement-loss-during-copy);
it needs a separate allocation policy before enabling recovery.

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
   [FM][ack] clears a pending removal on success for the matching Node ID
   and replica instance. [RAP's dropped entry][tombstone] suppresses a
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

The [pin][r10] already has typed [RemoveReplica and reply][wire], [RAP
cancellation and tombstones][runtime], [RA removal and replay][removal],
and [late build suppression][late]. The [RA replacement test][same-peer]
advances replica identity on an unchanged peer. The [SQLite restart
journeys][sqlite] even lose a rebuild Idle during copy, with its reply
held, or after FM acceptance, then remove and rebuild. Their [restart
inventory and catalog proof][sqlite-proof] is not available to an empty
disposable Node. Do not port SQLite or the cluster ledger into Kuberic.

## Process results

Temporary probes compared R10 production code with one experimental change to
`fube-ra/src/peer.rs`. They are not checked-in tests or a new fube pin.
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

The [full-instance lookup][lookup] misses A.2 when [creating A.3][create].
Removal has cleared A.2 from the configuration, but its `RemoteIdle`
remains for reply replay. The [two admission paths][selection] see two
entries for the same unit: the unchanged Primary selects the single Ready,
unremoved FM Idle, whereas the promoted Primary counts both entries.
Changing only Add left one entry for that unit. All six runs then returned
a successful three-member configuration, with one new build and one A.3
Secondary role callback. B still read `committed=3` and committed write 4.
This did not test promotion of A.3, FM failure or Kubernetes.

### Reproduction recipe

1. Extend [the process case][process] for both `SecondaryExit` and
   `PrimaryExit`. Complete the A.1 loss normally, without injecting FM loss.
   Reuse [standalone spawn, kill and exit verification][original] for A.2.
   The [standalone launcher][slot] treats placement one as the initial
   Primary. For the promoted case the probe used a non-Primary launch slot
   for A.2, preserving its Node identity, replica identity and peer bindings.
   A permanent fixture should select the Idle startup role explicitly.
2. At each cut, verify A.2 exit and join its links. Try the premature
   rebind, then remove A.2 on B, repeat the request before rebinding,
   and assign A.3 on the same Node ID with higher instance and replica
   identifiers. Build A.3 and send the same-Primary E+1 admission. Inspect
   `remote_idles` **for E**, not the total vector length: entries from
   older units can legitimately survive.
3. Independently drive the in-memory RA using the [same-Primary][unchanged]
   and [promoted-Primary][promoted] fixtures. For each, use the three cuts
   above, a normal A.2-only control, and the four premature Add cases below.
   Supply peer and RAP completions explicitly and check both the first
   catch-up effect and the final reply. These are RA tests, not exit proofs.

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

## Proposed fube change

**One production change in `fube-ra`, plus permanent regression tests.**
Keep the [existing exact-instance Add and retry path][fm-add]. Only when
that lookup misses, before creating a new remote, apply this rule:

1. For volatile 3/2 after completed Secondary removal or Primary failover,
   look for an older `RemoteIdle` for this logical Node ID and the current
   unit at E. With no match, use normal creation. Reject ambiguous matches.
   Do not touch unrelated entries, older units or active members.
2. Require the new peer binding, same service and unit, strictly higher
   Node instance, replica ID and replica instance. The old remote must
   have an FM-owned Add, successful peer Open, [successful FM-owned
   removal][result] with a Dropped descriptor, and no remaining configuration
   entry for that Node. Reject an unopened echo, missing or failed removal,
   or changed membership. Never select a replacement just because the old
   build is not Ready or `removal.is_some()`.
3. In the tentative RA state, remove only that old record, then run normal
   `create_remote` validation and install the new FM request and operation.
   Publish both changes together. A rejected or deferred Add must preserve
   A.2's terminal record; after success A.2 must no longer consume a live
   slot or satisfy an A.3 operation. Keep exact stale-message checks.

Do not weaken `remote_idles.len() == 1`, globally change lookup to Node ID,
or delete the old result on RAP completion. The FM may still need to retry
Remove. No new `fube-node` API, wire action, RAP operation, queue discard or
durable state was needed. A `Busy` guard for a queued removal reply would
be separate defensive work and could not prove FM acceptance after a write.
FM restart, partitions, persisted services, forced cleanup and unbounded
replacement chains are outside R11.

## Kuberic follow-up after upstream qualification

This needs a new opt-in for fresh allocations, not adoption of an existing
`Blocked` set. [Blocking invalidates the FM][block] today. For the eligible
case, withdraw routing and suspend admission **before** invalidation while
preserving both survivor sessions. [Kuberic FM][stop] currently refuses
this loss. Disabled routing is not a writer fence.

- Commit a pending retirement against the original parent revision, owner,
  two voters, E and exact A.2 assignment. Serialize it against `admitRepair`;
  on conflict reread, never infer the winner from delivery order. Require
  the existing [physical proof][proof] and record native acceptance
  separately. Extend [typed FM dispatch][dispatch] for Remove and its reply.
- Stop Add retries and ignore late Add results. Join A.2's failed links
  but keep its placement configured. On B's live FM link retry the same
  Remove at E using the original InBuild descriptor if FM did not accept
  the build, otherwise the accepted Ready descriptor and endpoint. Require
  success from the exact Primary and generation for the right unit and A.2
  incarnation, with Dropped state and matching known endpoint. Do not require
  a reply from A.2. Do not rebind on queued, in-flight or uncertain delivery.
- Only after both proofs may cleanup release A.2's exact Pod finalizer
  and ConfigMap. Retain A.1's voter-loss history and A.2's failed binding.
  Replace the [single-successor check][authority] with a versioned, bounded
  second allocation by resource-version compare-and-swap. Advance past all
  issued identities, bind fresh Pod and ConfigMap UIDs before launch, and
  revalidate on both survivors. Reuse [fenced peer replacement][binding]
  on B and C. Only `Busy` is retryable within the original deadline. C
  needs no local RAP receipt for B's removal. Do not model A.2 as a removed voter.
- A lost status response requires an exact reread. Missing proof, changed
  owner or survivor, unknown delivery, deletion, deadline expiry or another
  failure blocks further allocation. Restore routing only after admission
  commits. No RPC queue, RA snapshot or copy progress belongs in status.

## Acceptance gates

| Layer | Required result |
|---|---|
| fube RA and dispatch | Reject premature Add, failed removal, wrong binding, same/lower identity and a second live Idle. Verify removal replay before rebind and no mutation on rejected Add. After rebind, late A.2 Open, build, removal and FM replies cannot affect A.3 or satisfy its admission. |
| fube processes | For both Primary histories, interrupt copy, hold a successful build reply, and lose an accepted Ready Idle before admission. Exercise cancellation then retry, and a lost Remove reply. Require unchanged B/C processes and E, one successful A.3 copy and one E+1 admission. Keep the existing [link-loss refusal][refusal]. |
| Kuberic local and KinD | Race EOF, verified exit, admission and conflicting/lost status writes. No exit proof or no native removal means no A.3. Verify fresh UIDs, retained survivor identities, acknowledged data and continuing writes after promoting A.3, then finalizer-driven teardown. Keep [today's refusal tests][kind] with the opt-in off. |

[lifecycle]: https://learn.microsoft.com/en-us/azure/service-fabric/service-fabric-concepts-replica-lifecycle#replicas-of-stateful-services
[snapshot]: https://github.com/microsoft/service-fabric/commit/3cccfcae4eac60f990e5fb31152d8aa93930619d
[down]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnit.cpp#L1274-L1346
[add-failure]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnitMessageProcessor.cpp#L64-L89
[pending]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/PendingTask.cpp#L121-L171
[remove]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/ReconfigurationAgent.cpp#L2044-L2140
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
[fm-add]: ../../fube/crates/libs/fube-ra/src/peer.rs#L909-L1029
[result]: ../../fube/crates/libs/fube-ra/src/peer.rs#L313-L322
[executor]: ../../fube/crates/libs/fube-ra/src/peer.rs#L406-L458
[logical]: ../../fube/crates/libs/fube-node/src/control/controlled/logical.rs#L473-L514
[unchanged]: ../../fube/crates/libs/fube-ra/tests/entity.rs#L9219-L9280
[promoted]: ../../fube/crates/libs/fube-ra/tests/entity.rs#L7866-L8225
[original]: ../../fube/crates/tools/fube-cluster/src/node/report_tests/controlled/logical/process.rs#L16-L98
[slot]: ../../fube/crates/tools/fube-cluster/src/node.rs#L182-L241
[wire]: ../../fube/crates/libs/fube-node/src/control/wire/contract.rs#L119-L167
[runtime]: ../../fube/crates/libs/fube-runtime/src/remote_replicas.rs#L149-L253
[removal]: ../../fube/crates/libs/fube-ra/src/peer.rs#L1386-L1566
[late]: ../../fube/crates/libs/fube-ra/src/peer.rs#L1238-L1253
[same-peer]: ../../fube/crates/libs/fube-ra/tests/entity.rs#L15308-L15406
[sqlite]: ../../fube/crates/tools/fube-cluster/src/tests/restart.rs#L1681-L1970
[sqlite-proof]: ../../fube/crates/tools/fube-cluster/src/fm/node_lifecycle.rs#L794-L839
[lookup]: ../../fube/crates/libs/fube-ra/src/peer.rs#L542-L552
[create]: ../../fube/crates/libs/fube-ra/src/peer.rs#L852-L899
[selection]: ../../fube/crates/libs/fube-ra/src/reconfiguration.rs#L1194-L1274
[process]: ../../fube/crates/tools/fube-cluster/src/node/report_tests/controlled/logical/process.rs#L301-L466
[binding]: ../../fube/crates/libs/fube-node/src/control/controlled/bindings.rs#L229-L278
[refusal]: ../../fube/crates/tools/fube-cluster/src/tests.rs#L7113-L7116
[stop]: ../../kuberic-fm/src/state.rs#L3088-L3099
[block]: ../../kuberic-operator/src/reconciler.rs#L947-L966
[proof]: authority.md#local-version-2-records
[dispatch]: ../../kuberic-fm/src/operations.rs
[authority]: ../../kuberic-api/src/authority.rs#L479-L505
[kind]: ../../kuberic-kind-tests/README.md#replacement-loss-during-copy
