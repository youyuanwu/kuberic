# FM authority and commit points

[Design guide](README.md) | [RA reconstruction](reconstruction.md)

**Only the operator reconciler writes KubericSet status.** The FM proposes
decisions; it does not privately advance configuration authority. RAs read
their named parent and report observations over the control channel. They
cannot patch status, issue a grant or elect an FM. A separate per-replica CRD
would not make a lost RA's evidence more trustworthy.

## Pair authority records

The operator assigns `nativeAuthority.schemaVersion: 3` to new sets.
This is distinct from the native disposable-pair wire profile (schema 2).
`bindings[i].pair` carries the current Node instance and
replica identity alongside the Pod UID, ConfigMap UID, IP and control port.
`allocation.nodes[i]` remains the stable slot and initial seed.

1. The process owner verifies physical exit for the bound UID. The loss
   status CAS retains `pairRetirement.predecessor` and the Node ID alongside
   the accepted transition. The local process backend keeps PIDs in memory.
2. Exact two-survivor completion commits `removalEpoch`. For a deployed
   repair, the operator rechecks the terminated container and supervisor
   report and commits `pairRetirement.cleanupStarted` before deleting the
   old Pod. It then releases the Pod's cleanup finalizer and removes
   its immutable ConfigMap. `vacated` records observation of both names
   absent. Neither normal receipt set credits the terminated pair.
3. New resources carry the retired UID in the `operator.kuberic.io/replaces`
   annotation. The operator commits the successor identity in `repair.successor`,
   then the exact new binding, before publishing a launch configuration.
   Between those writes the old binding still identifies the removed voter.
   A restart must preserve the reservation, not treat it as a built Idle.
   The local supervisor relays the committed assignment to both survivors.
   For deployed pairs the binding write sets `pairRetirement.launchPending`.
   The new Node and both survivors wait for the operator to clear it after
   checking the immutable launch map and the FM assignment. They read this
   grant directly from the named parent. Launch release sets
   `pairRetirement.nodeUpPending`. Only acceptance of the exact replacement's
   final empty ReplicaUp clears it, before the FM may acknowledge that
   inventory. A cleared checkpoint does not prove delivery. The
   [attachment check](reconfiguration.md#final-replicaup-reply-lost-after-commit)
   distinguishes a lost reply from an attached Node without another status
   write. Neither checkpoint is evidence of copy or admission.
   The final three-member completion clears the outstanding retirement.

The deployed backend additionally checks the
running and terminated container IDs and retains `pairRetirement.containerId`
in the loss CAS. The same write records the dropped replica's replication
endpoint and the two supervisor-reported PIDs in `removalReplay`. Primary
loss also retains the **old** service endpoint. Both endpoints come from
the frozen request, not from the candidate's result. Only `removalEpoch`
records completion; replay inputs alone do not. The old endpoints are absent
from stable survivor inventory and never authorize routing. The PIDs are only
cross-checks against the retained crash report, never proof of termination.
The local supervisor does not write this record. Older records without it
cannot authorize [two-survivor replay](reconfiguration.md#completed-pair-removal).

If the [bound Idle fails before admission](reconfiguration.md#replacement-loss-during-copy),
`failedReplacement` records its verified container exit without overwriting
`pairRetirement`. Physical exit alone cannot authorize slot reuse.
The original owner commits it together with `repair.idleRemoved: false`,
excluding `admitRepair` for A.2. If it already accepted the Ready Idle,
`repair.idleReadyEndpoint` freezes the endpoint for exact removal replay.
The FM marks the non-member Dropped/down and clears its role. Without
an accepted Add, the request carries no endpoint even if the Primary
reports one during handover. Native removal
acceptance changes `idleRemoved` to `true`. After rechecking A.2's exit,
the operator commits `failedReplacement.cleanupStarted` before requesting
deletion. Only observing both resources absent permits the separate
`failedReplacement.vacated` commit.
Only then can the FM allocate the next identity and bind new resource
UIDs. A.1 and A.2 evidence stays until A.3 admission commits. The
[retirement takeover](failed-idle-retirement.md#fm-restart-during-retirement)
requires the retained A.2 Pod for an opened Idle (copying or Ready) or
[pending removal](failed-idle-retirement.md#pending-removal-at-takeover).
A deleting or missing Pod also requires
committed exit, removal and cleanup intent. A missing Pod
alone never proves cleanup. A.3's replica identity may already be reserved
while the binding still describes A.2.

## Proposed durable state

Start with the [existing authority contract](../operator-restart-state.md).
Its `nativeAuthority` version 1 assumes immutable original Node and Pod
bindings. Replacing those bindings requires a new version, not a different
interpretation of an existing object. The following is the target logical
layout, including the remaining deployment requirements.

| Record | Minimum meaning |
|---|---|
| Lifetime and owner | Parent UID, partition, service and sizing, admitted FM holder, instance and generation. A recreated parent is a new lifetime. |
| Pair binding | Logical placement, Node ID and instance, replica ID and instance, exact Pod UID and the admitted launch identity. Track the container identity used for termination evidence. |
| Completed configuration **C** | Last native-completed epoch, Primary and exact members referencing immutable pair bindings. Not evidence that any member is currently live. |
| Accepted transition **T** | At most one outstanding decision: kind, baseline C, target epoch, exact participants and intended role changes. Retain the selected candidate and old membership obligations while unresolved. |
| Repair | Exact predecessor, reason and evidence for retirement, plus at most one allocated successor for this profile. Retain the predecessor binding while any operation can still refer to it. |
| Allocation fences | Never reuse an issued Node instance, replica identity or transition epoch. Retain a high-water mark if retirement or supersession would discard the last record of an issued value. |
| Essential receipts | Only facts needed after their last source is released, such as verified termination of a predecessor. Bind each to the lifetime, exact incarnation and applicable transition. |

Use existing allocation and status fields where they already supply a fact.
Do not copy each RA's previous, intermediate and current views into status.
An accepted target is not evidence that a particular RA installed it.
Do not persist RPC retries, swap stages, timers, callback tokens or sampled
log sequence numbers (LSNs) as a substitute for actual execution.

## Write and observation protocol

1. Read one coherent parent revision and validate its UID, owner, C, T and
   repair lineage. Reobserve exact Kubernetes children and native participants.
2. The FM proposes a change against that baseline. The reconciler validates
   the proposal and commits related fields atomically with a `resourceVersion`
   compare-and-swap (CAS). On conflict recompute; on a lost response reread
   and establish whether the exact decision committed.
3. Dispatch only work justified by committed authority. The Kuberic Node
   checks the parent, owner and local binding; fube enforces native admission.
   Watches trigger validation; an event or a TCP connection is not a grant.
   In the [ControlledNode design](fube-replica-host.md), Kuberic selects
   authorized bindings without a CRD round trip per RA action. Fence old
   sessions and late effects at execution and completion, not only on send.
4. Validate replies against the exact command, epoch, incarnation and session.
   A status poll, successful send or membership listing is not completion.
   Repeat unchanged work only where the native operation supports exact retry.

This extends the [reconciler's existing commit-before-dispatch pattern](../../kuberic-operator/src/reconciler.rs).
Kubernetes cannot atomically commit a native effect and its result.

| Commit before | What must be durable | What this does not authorize |
|---|---|---|
| Bootstrap or new pair admission | Allocation, immutable assignment and exact workload binding before native use | Treating an empty C as permission to bootstrap again |
| First reconfiguration effect | T against C, including candidate, epoch and any predecessor evidence | Voting, promotion or client publication on intent alone |
| Candidate redirection | A validated replacement decision with a higher epoch and retained obligations | Forgetting work already executed under the prior decision |
| Failed Pod finalizer release | Completed survivor configuration and [abnormal retirement](lifetime.md#abnormal-retirement) of the exact terminated predecessor | Claiming normal deletion or releasing a different Pod |
| Repair build | Completed survivor configuration, predecessor fence and fresh successor allocation | Counting an Idle as a voter |
| Repair admission | T for the exact successfully built successor | Inferring successful copy from a new Pod or endpoint |
| Publishing a changed Primary | Exact final result folded into C, corresponding T cleared, repair lineage retained as needed | Granting access solely by changing routing |
| Discarding the last source of a necessary receipt | Its checked consequence or compact receipt | Converting crash evidence into a normal deletion |

If a source can die **before** the receipt commits, delaying its ACK is not
enough. Recover the fact from another source, prove a safe successor operation
or block. Do not invent a positive reply. A status CAS also does not replace
the [existing child projection fences](../operator-restart-design.md#kubernetes-projection-fencing).

## Example: replace A.1 with A.2

`A.1` denotes an exact pair, not a Pod name. Epoch labels below indicate
ordering, not SF epoch arithmetic.

```text
C0 = {A.1 Primary, B.1, C.1}     T = none
C0 unchanged                     T = loss(A.1), candidate B.1
C1 = {B.1 Primary, C.1}          T = none, repair A.1 -> A.2 allocated
C1 unchanged                     T = admit(A.2) after successful build
C2 = {B.1 Primary, C.1, A.2}     T = none, repair complete
```

The RA may recommend a different candidate. The operator commits that change
before dispatching it. If the operator exits after allocating A.2, it must
find the same allocation on restart, not allocate A.3 on a timeout. Delayed
traffic from A.1 cannot satisfy any operation for A.2.

If native copy completed before the operator committed `admit(A.2)`,
the [build restart](reconfiguration.md#completed-build-before-admission)
keeps C1 and the allocation. Only a verified replay of the Primary's
retained success allows the operator to propose that intent.

If the operator exits between native completion of `admit(A.2)` and the
C2 write, the [admission restart](reconfiguration.md#completed-admission-with-pending-status)
keeps C1 and T through takeover. The three-member target is a condition
to verify, not a second source of membership authority. The replay result
passes through the same status CAS as a live completion.

For a first replacement, [interrupted activation](reconfiguration.md#interrupted-secondary-activation)
can also retain C and the original admission T while the replacement
finishes its application role callback. Neither the local role nor a
partially acknowledged configuration counts as the final result. When
replacing the old Primary, C names the committed winner. Its retained
failover history verifies that decision; it cannot select a new winner.
