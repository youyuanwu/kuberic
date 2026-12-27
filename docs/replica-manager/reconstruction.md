# RA reconstruction from an empty Pod

[Design guide](README.md) | [FM authority](authority.md) | [Recovery protocol](reconfiguration.md)

**The CRD can reconstruct an assignment, not a running RA.** A new RA can
learn who owns the partition, what was accepted and which new identity it may
use. It cannot infer which side effects happened. For a lost volatile pair,
the FM recovers the partition using survivors, then builds another replica.
It does not ask the replacement to replay the predecessor's local history.

## Account for every persisted field

Native SF [serializes eleven failover-unit fields](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.h#L566-L577).
The [load fixup](https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L3962-L3997)
marks a previously open persistent replica down and a volatile one dropped.
It does not resume a saved Primary as a live writer. This is a useful
precedent, not a claim that SF works without its local store.

| Native field(s) | What an empty RA can use instead | Limit |
|---|---|---|
| `failoverUnitDesc_`, `serviceDesc_` | Accepted partition, service revision, sizes and epoch context from allocation and C/T | Validate exact native descriptions; desired spec is not the installed revision. |
| `localReplicaId_`, `localReplicaInstanceId_` | Fresh FM-issued identity in the successor binding | The predecessor remains a historical participant, not the new local identity. |
| `state_`, `localReplicaDeleted_` | Start unopened with access denied; reject old assignments via retirement and incarnation fences | An empty store proves neither a clean close nor successful deletion. |
| `lastUpdated_` | Start new local retry clocks; retain any policy deadline that must survive restart in FM authority | A timer is not proof of failure. |
| `replicas_` | Derive intended membership from C/T; obtain actual configuration, roles, endpoints and progress from participants | Never fabricate a peer reply from status. |
| `icEpoch_` | Observe surviving RAs' intermediate configurations during interrupted work | Which participants installed an intermediate epoch cannot be inferred from T. |
| `lastStableEpoch_` | Validate retained history against survivor evidence and the accepted baseline | C is the FM's last completed configuration, not necessarily each RA's last stable epoch. |
| `deactivationInfo_` | Preserve live survivors' deactivation epoch and catch-up LSN; establish new history through native build and activation | Do not substitute a CRD epoch, zero or a sampled tail for missing history. |

Fube's [entity executor](../../fube/crates/libs/fube-ra/src/entity.rs)
distinguishes `EntityState` from `Stored`. The latter contains the version,
creation body, phase, open/close tokens, deletion and cleanup flags, close mode
and FM stage. It does not checkpoint a running swap, peer observations or
runtime registration. [Kuberic already uses a memory backend](../../kuberic-node/src/lib.rs).
Preserve its commit-before-effect ordering for the live incarnation. Discard
callbacks, registrations, queues and tokens with that incarnation. Never turn
their absence into evidence of completion.

The difficult rows are history and intermediate configuration. Fube's
[GetLSN selection](../../fube/crates/libs/fube-ra/src/swap.rs) uses both
progress and deactivation information. For a missing voter, the answer is
not to recreate its history in a new RA. Exclude its vote and establish
whether the remaining exact participants satisfy **each** required quorum.

## Cold start and admission

```text
Empty RA -> bound to fresh assignment -> registered, no local replica
         -> Open(New) as Idle -> copy/build complete -> active Secondary
```

1. **Start closed.** Validate the exact parent UID, assignment and Pod
   binding. Establish a fresh launch/session identity. A stale ConfigMap,
   reused IP or retained directory cannot authorize registration. Missing,
   conflicting or unavailable authority leaves the process unadmitted.
2. **Register empty.** Report the new Node instance and empty local inventory
   to the admitted FM. Empty means "this incarnation has no replicas", not
   "the partition is new". The FM matches an existing allocation; a restart
   never chooses a new identity for itself from a counter on disk.
3. **Bind peers.** For replacement, first complete the survivor configuration
   marking the fenced predecessor down or removed. Survivors then replace
   the exact peer binding, rejecting old connections, replies and delayed
   work. A new connection is not a membership change.
4. **Build.** The surviving Primary drives peer creation and real
   `Open(New)`/Idle build through Hosting and RAP. Require native copy and
   application acknowledgment, not just a listening endpoint or end of the
   copy stream. Failed or ambiguous attempts cannot count as successful.
5. **Admit.** The FM commits admission intent for that exact build. RA
   performs catch-up and configuration change. Only native admission can
   make the replacement a voter. Commit the resulting C before publishing
   changed routing. A later promotion is a separate reconfiguration.

Fresh cluster creation is the only exception to the replacement path. It
requires explicit bootstrap intent for a new lifetime and the original
allocation. If C is absent but effects may have run, recover the original
attempt or block; never create a second initial Primary.

## Why the replacement cannot vote immediately

A.1 and B.1 acknowledge X before C.1 receives it. B.1 dies; B.2 starts
empty. Then A.1 becomes unreachable. B.2 and C.1 are two live processes but
only C.1 is an original voter with retained history. Counting B.2 could
discard X. Refuse promotion even if the CRD still lists three placements.

## Persistent applications are a separate contract

A future pair may perform `Open(Existing)` under closed access after proving
exclusive storage ownership and matching the volume to the partition and
replica lineage. Recover the [V2 progress vector](../../fube/docs/runtime/FubeTxn.md),
[KTL log](../../fube/docs/runtime/FubeLog.md) and provider checkpoint/copy
state. Establish which epochs and acknowledged history they actually prove.
Received, applied, committed and durable progress are not interchangeable.

Do not assume a V2 progress vector supplies RA deactivation information or
that a recovered store is already a voter. Require a fresh build from a
qualified source or block when evidence is insufficient. Never silently
initialize missing or inconsistent storage. No persistent recovery claim is
made until the field inventory above has a proven source for this profile.
