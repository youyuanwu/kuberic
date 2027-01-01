# Reconfiguration and recovery

[Design guide](README.md) | [FM authority](authority.md) | [Validation](validation.md)

The **FM** decides what transition may run. The **RAs** determine how far it
has progressed and execute the SF protocol. The **replicator** enforces the
data path. None can replace the other two. In particular, writing a target
Primary to Kubernetes cannot fence a writer.

## One confirmed failure from stable membership

The [fixed-Node FM loss path](../../kuberic-fm/src/state.rs) expects a connected
original Node to report application loss. A disconnected Node blocks it.
With shared fate that reporter may be dead. Accept a distinct
[pair termination observation](lifetime.md#what-the-fm-can-conclude)
instead of synthesizing `ReplicaUp` or waiting for deletion ACKs from the
dead RA. Preserve the predecessor identity, including when the Pod is gone.

### One decision regardless of event order

For this profile, correlate observations by parent UID, partition and exact
pair binding, not by connection or Pod name. Validate reports against the
membership in which the pair participated. The three inputs are not three
independent ways to start failover:

| First observation | FM action |
|---|---|
| RA reports its dropped application before exiting | Record the report as evidence, not authority to replace the pair. Do not require delivery of a reply to continue. |
| EOF or failed send to that pair | Mark that link unavailable, preserve the FM and survivor links, and seek termination evidence. Do not promote on transport failure. |
| Verified termination of the bound pair | Propose loss against the exact C without waiting for a report or EOF. |

Only the operator's CAS accepting that loss starts the transition. A late
report, failed ACK or duplicate termination observation cannot start a
second loss, reset a deadline or cancel accepted work. Reject stale evidence
after rebinding. This exception is local to the failed link; conflicting
identity or uncertain survivor authority still blocks progress.

### Survivor reconfiguration

1. The operator commits the loss transition against C. For Primary loss,
   nominate a surviving candidate. For Secondary loss, retain the Primary
   and remove the lost member without an unnecessary role change.
2. The surviving RAs drive native reconfiguration. In a failover they
   collect actual GetLSN results, validate deactivation history and check
   previous and current configuration quorums separately. If the candidate
   changes, the FM commits the new decision before retrying. A maximum LSN
   alone is not an election algorithm.
3. Wait for the required catch-up, deactivation, activation and final RAP
   completion. Validate the exact final configuration before advancing C.
   Do not use a service endpoint, generation ACK or inventory as a substitute.
4. Complete [abnormal retirement](lifetime.md#abnormal-retirement) before
   reusing the Pod name. [Build a fresh pair](reconstruction.md#cold-start-and-admission).
   The old incarnation never rejoins the control or replication mesh.

**Survivors must remain operable.** The schema 2 [Node host](../../kuberic-node/src/lib.rs)
isolates a lost peer while retaining the FM and healthy links. Schema 1
still treats peer loss as control uncertainty. The [replacement path](../../kuberic-node/src/replacement.rs)
opens a one-peer listener only for a supervisor-relayed assignment or a
[directly validated parent update](../../kuberic-node/src/observer/pairs.rs).
Drain outstanding work before
[replacing the peer](../../fube/crates/libs/fube-ra/src/peer.rs). Update RA,
transport targets and connection state consistently; a partial rebind must
not admit either identity twice. Follow the ordering in
[fube-cluster's peer replacement](../../fube/crates/tools/fube-cluster/src/node/peers.rs),
not its private local files or supervisor protocol.

## Unreachable is not terminated

The first profile blocks takeover without confirmed termination. A later
partition-tolerant profile must separate **permission to establish a fence**
from **permission to promote**. Requiring the fence before sending any
epoch-raising work would prevent the protocol from establishing it.

For a stable A/B/C configuration with A isolated:

1. Suspicion can justify committing a proposed transition, not declaring A
   physically dead. Permit only operations that establish the successor
   epoch and obtain progress. Today's [failover validation](../../fube/crates/libs/fube-ra/src/swap.rs)
   expects a dropped predecessor. Define a valid native path for suspected
   loss and a barrier before promotion; do not falsify that field.
2. B and C must each install the epoch before reporting progress. The
   [RAP update-and-query path](../../fube/crates/libs/fube-runtime/src/stateful_reconfiguration.rs)
   and [rejection of old replication epochs](../../fube/crates/libs/fube-data/src/secondary_replicator.rs)
   are building blocks. Fencing only B leaves A+C able to commit. Fencing
   both intersects every old two-member write quorum. Account for in-flight
   acknowledgments and preserve the committed prefix before granting access.
3. Require the actual SF history and quorum checks for both configurations,
   not a generic count of reachable Pods. No new writer if either check
   fails. A protocol fence does not prove the old container exited.

**Read safety is separate.** A [stable Primary can retain read access](../../fube/crates/libs/fube-runtime/src/read_write_status.rs)
without write quorum. Its local Hosting lease can remain healthy during
isolation. For this proposal, do not advertise safe failover while a reachable
former Primary can return stale data as current. Until a read barrier or
distributed serving lease is qualified, require confirmed termination or
verified read-access revocation on the old Primary before the successor
accepts writes. Test direct clients, not just the Kubernetes Service.

## FM restart with surviving RAs

The cases below describe the pinned configured-link implementation.
[R10's opt-in logical profile](fm-handover.md#r10-recovery-contract) instead
allows eligible peer work to finish before inventory and can replay a single
held result without the terminated Node's links. See [logical KinD journeys](../../kuberic-kind-tests/README.md#logical-fm-recovery).

### Healthy admitted membership

The [opt-in implementation](../../kuberic-operator/README.md#healthy-fm-restart)
accepts the original fully admitted schema 2 configuration or the first
completed pair repair. The parent must have three exact bindings and the
corresponding completed epoch, with no T, outstanding repair,
switchover, teardown or requested role change. The [claim](../../kuberic-operator/src/reconciler.rs)
re-reads the parent and changes the holder, instance and generation together
without changing C. `configuring` covers the child writer barriers; only
after the Service is disabled and discovery points to the successor does
`recovering` allow the Nodes to negotiate.

1. Each [Node](../../kuberic-node/src/handover.rs) retires its old FM link,
   requires a drained owner and a completed local configuration, authorizes
   the exact successor under RA's generation lock and dials the same FM
   Service. The application and RA stay alive.
2. The [new FM](../../kuberic-fm/src/recovery.rs) proposes a generation to
   all participants and waits for [host readiness](fm-handover.md#configured-recovery-barrier)
   before any update. It checks each correlated LFUM upload against the
   expected Node, service, partition, roles, endpoints and identities.
   Each host confirms that the RA consumed the ACK, its send and receive
   generations both advanced and no LFUM upload remains.
3. All three inventories must agree. The FM reconstructs the admission
   request for the committed Primary, not necessarily the bootstrap
   Primary. The host compares the entire request with the completed
   request retained by its RA before
   dispatch. Fube's duplicate path returns its native final reply. Only that
   exact successful reply matching C restores FM membership and permits
   publication. No fresh bootstrap or new replica epoch is used.

For the first repair, exactly one Node instance advances to 2 with the
next replica identity from the original allocation. Secondary loss advances
the configuration epoch by two. Primary loss advances it by `0x1_0000_0001` for
the first candidate, then by one for admission. A redirected candidate or
another replacement is outside this cut. Survivors must have observed the
peer update before handover; a completed failover may remain in RA history
only behind the current completed admission.

LFUM omits LSNs. New disposable-pair repair requests order the Primary,
surviving Secondary and built Idle as P/P, S/S, I/S and omit historical
election samples. This changes neither GetLSN nor the election. It lets
the FM reproduce the exact request without storing sampled progress.
A differently encoded retained request fails the Primary's equality check.

### Completed pair removal

The [role-specific opt-ins](../../kuberic-operator/README.md#restart-after-pair-removal)
cover **one** failed pair from the initial configuration. The parent must
already contain the two-member C, the exact predecessor at `0x1_0000_0002`
and its [retirement record](authority.md#local-version-2-records). No pending
T, vacated slot, successor allocation, handoff or deletion is allowed.

| Failed role | Required C | Replayed roles in initial admission order |
|---|---|---|
| Secondary | `0x1_0000_0003`, original Primary | P/P, S/S for the survivor, S/None for the failed Secondary |
| Primary | `0x2_0000_0003`, first nominated survivor | P/None, S/P, S/S |

1. Before the owner CAS and again before FM launch, check the retained
   failed Pod, container ID, kubelet termination and supervisor report.
   The successor inherits the old owner's committed observation of the
   running container ID, not a presumption that a missing process is dead.
2. Fence the children and negotiate the new generation with exactly the
   two survivors. Each requires the other peer live and the removed peer
   disconnected and marked Dropped in its completed request. Reject a
   connection from the removed slot. Both LFUM uploads must agree on C.
3. Recreate the original role transition, including the dropped replica's
   endpoints. The current Primary checks the full request against its
   retained intent. Its native duplicate reply must match both inventories,
   including the two active replicas, roles, endpoints and committed epoch.
4. Restore `Degraded`, not `Serving`. Keep the removed slot closed until
   normal replacement allocation. After binding, the committed Primary
   may serve with the surviving quorum during copy. Only final admission
   advances C again, by one.

**Primary failover is not an admission replay.** Both RAs must retain a
completed failover and deactivation history at C. Their ordinary admission
record still describes the earlier configuration. The promoted RA instead
checks the [original swap intent](../../fube/crates/libs/fube-ra/src/swap.rs).
That request contains the **failed** Primary's old service endpoint and no
service endpoint for the candidate. The promoted endpoint belongs to the
**result** and must agree across both inventories and the native reply.
Only the reply supplies progress omitted by LFUM. No progress is persisted,
no GetLSN round is repeated, and a redirected candidate or incomplete
failover cannot use this path.

### Configuration reply written but not processed

For removal, promotion and repair admission, the original Primary or
candidate can complete `End` and write `DoReconfigurationReply` before
the FM exits without processing it. The parent still holds C and the
accepted T, just as when the FM processes the reply but loses the status
write. Both cases use the same recovery path: require a drained owner,
negotiate a successor generation, validate the participating inventories
and replay the exact retained request. The successor needs the **new**
native reply before committing T.

The [KinD cases](../../kuberic-kind-tests/README.md#configuration-reply-written-before-fm-exit)
use `configuration_reply_writes` to observe local transport completion
and `configuration_replays` to count accepted completed-configuration
replays. Neither counter grants authority. If the callback returns after
disconnect and leaves a queued reply, the owner cannot drain; do not
discard or retarget the result.

### Pending Secondary removal

If the first Secondary removal finished natively but the parent write
did not commit, C still has three voters at `0x1_0000_0002`. The accepted loss
names the exact predecessor and T is `0x1_0000_0003` with no candidate.
The [separate opt-in](../../kuberic-operator/README.md#restart-before-the-secondary-removal-status-commit)
requires the dropped endpoint retained with that loss, the original failed
Pod and supervisor evidence, and no `removalEpoch` or successor.

Derive the only acceptable result by subtracting that Secondary from C.
Run the same two-survivor checks as for a completed removal, **against T**.
Neither two matching inventories nor a disconnected peer substitutes for
the original Primary's retained successful `DoReconfiguration` replay.
An unfinished RA cannot hand over at this cut.

Keep the FM in `Recovering` and routing disabled. The ordinary native
proposal barrier compares C, the accepted loss and retirement evidence,
then commits the two voters, clears the loss and sets `removalEpoch`
together. A retry can accept the identical committed result. Only after
acceptance does the FM publish `Degraded` and allow predecessor deletion.

### Late Secondary removal with an unsent reply

Before the original FM receives the result, the surviving Secondary
can already be `Complete` at `0x1_0000_0003`. The Primary has its one
activation acknowledgement but is at `End`, waiting for the final
current-configuration update. FM 2 can obtain the Secondary's inventory,
but the Primary cannot hand over an incomplete configuration.

When the callback returns after disconnect, the Primary finishes the
two-voter configuration. Its controlled owner retains one collected successful
`DoReconfigurationReply` matching that unit and both active replicas.
The old session is not quiescent. This is not the lost status write
above: the successor has neither the Primary's inventory nor its replay.

The original Primary can commit direct writes both **before release**
and **after the recovery deadline**. The surviving Secondary applies
them. Keep routing disabled, C at the three original voters and T at
the accepted loss. Retain the failed Pod, finalizer and ConfigMap. Do
not allocate a replacement based on data-plane progress.

### Pending Primary promotion

The [promotion opt-in](../../kuberic-operator/README.md#restart-before-the-promotion-status-commit)
uses the same commit barrier for the first failed Primary. C still names
the original Primary at `0x1_0000_0002`. T nominates the first surviving
slot at `0x2_0000_0003`. A different candidate or another epoch, even one
that redirects back to that slot, cannot use this path.

The candidate is a constraint on the result, not proof of election. Both
survivors must retain a completed native failover and deactivation at T.
The candidate must also retain successful local and remote progress for
those exact voter incarnations. The FM does not compare LSNs to select a
winner or send `GetLSN`. Both inventories must agree on the promoted
endpoint. Reconstruct the request with the **failed** Primary's endpoints
and no service endpoint on the candidate. Only an exact replay of that
swap returning the two voters, new endpoint and initialized native progress
allows the successor to commit T. The old Primary, three voters and pending
intent remain unchanged until that single status write.

### Missing promotion peer replies

**Logical links.** The [logical promotion tests](../../kuberic-kind-tests/README.md#logical-promotion-recovery)
release each held reply while both survivors are negotiating. Eligible
peer traffic continues on the original generation. `GetLSN` can install
the new epoch on the Secondary before `Deactivate` creates its local
swap. During that gap the Secondary can be idle with only the previous
completed configuration. The [host](../../kuberic-node/src/handover.rs)
waits within the original recovery deadline rather than reporting that
view or rejecting the pending promotion. It still requires the exact
completed failover, both progress samples at the candidate, agreement of
the two inventories and replay of the candidate's final result.

**Configured links.**
The [peer interruption cases](../../kuberic-kind-tests/README.md#restart-during-promotion-peer-exchanges)
delay a real reply on the surviving Secondary before FM loss. Both Nodes
remain on generation one after the successor claims the parent. Releasing
the delay does not authorize a send on the fenced session. Neither a live
peer link nor a queued reply proves that the candidate applied the result.

| Reply withheld | Candidate evidence | Direct access during and after refusal |
|---|---|---|
| `GetLSNReply` | `GetLsn`, local progress only, no endpoint | Connection refused despite the RA's Primary role |
| `DeactivateReply` | `Deactivate`, both progress samples and an endpoint; the other voter is `Deactivated` | Acknowledged value readable, writes refused |
| `ActivateReply` | `Activate`, zero activation acknowledgements; the other voter is `Complete` but still owns the reply | Acknowledged value readable, writes refused |

The successor must retain the accepted loss, original three voters and
failed Pod. It cannot rerun the election, advance activation or allocate
a replacement. These cases do not qualify a network partition
or a lost reply that has already been submitted to transport.

**Promotion and repair admission use different `Activate` exchanges.**
In a promotion, the outstanding acknowledgement belongs to an original
voter in a two-survivor swap. The [controlled owner](../../fube/crates/libs/fube-node/src/control/controlled/bindings.rs)
rejects an incomplete swap before considering activation continuation.
The [repair exception](#interrupted-secondary-activation) requires a
committed Primary, an `admitRepair` intent and the exact built replacement.
It cannot supply the missing acknowledgement for a new Primary.

### Unfinished Primary role change

An interrupted swap is **not** the pending status commit above. With
the candidate's application callback held, its RA reports Primary at
`Catchup` with both progress samples but no service endpoint. The other
survivor has installed the requested epoch for `GetLSN` and still retains
the previous completed configuration. Neither can prove a completed swap.
The configured [Node handover checks](../../kuberic-node/src/handover.rs)
reject both views. The logical profile can negotiate while waiting for
the role callback and the remaining peer exchanges to complete.

On configured links, releasing the callback after refusal opens a listener and advances the
candidate to `Deactivate`, not `Complete`. The old FM is disconnected;
the new one cannot replay the result. Keep the loss, three voters and
failed Pod. Do not retry the election, advertise the endpoint or allocate
a replacement.

**Disabled routing does not fence direct reads.** At this cut the
[native access policy](../../fube/crates/libs/fube-runtime/src/read_write_status.rs)
grants reads but reports `ReconfigurationPending` for writes. The old
Primary is verifiably dead. Reading the last acknowledged value here
does not establish read safety during a partition or after supersession.

### Interrupted promotion catch-up

The RA still reports `Catchup` after the application has opened the
Primary listener. The [runtime](../../fube/crates/libs/fube-runtime/src/stateful_reconfiguration.rs)
must install the catch-up replica set and wait for write quorum before
returning the result to the RA. An endpoint and two election samples
are not evidence that either step finished.

The [two configured catch-up cases](../../kuberic-kind-tests/README.md#restart-during-promotion-catch-up)
stop the FM separately during installation and during the quorum wait.
The listener rejects both direct reads and writes while the callback is
held. After release, the candidate reaches `Deactivate` and serves the
last acknowledged value, but writes still fail. Neither survivor has a
completed swap to replay. Keep both on the old generation, with routing
disabled and the original pending loss intact. An FM exit that starts
during `Deactivate` is a [separate case](#missing-promotion-peer-replies).

With logical routing, release the original callback after the successor
connects. The candidate must finish catch-up, deactivation and activation
on generation one before the successor can reconcile the completed swap.

### Late promotion with an unsent reply

At `End` the surviving Secondary has finished activation. The candidate
has its acknowledgement but is still waiting for the replicator's
current-configuration update. On takeover the Secondary can connect to
FM 2, but cannot advance generation. The candidate rejects handover because its
swap is not complete. While the callback is held, a direct read succeeds
and a write is refused.

Returning from the callback completes the swap and grants native write
access. The [controlled owner](../../fube/crates/libs/fube-node/src/control/controlled.rs)
holds one successful `DoReconfigurationReply` matching the completed
swap's unit and replicas on the disconnected generation-one session.
The candidate is no longer quiescent. This differs from a
[lost status write](#pending-primary-promotion), where the original FM
received the reply before exiting.

FM 2 cannot start the inventory round. It times out and leaves
the original three voters, accepted loss and failed Pod intact. **A direct
client can still commit writes** on the native two-voter configuration.
Neither the disabled Service nor the missing reply proves that the writer
stopped. Do not start a second election, retire the result or discard
either survivor's state on that basis.

### Replacement loss during copy

After the original Secondary is removed, its bound replacement is an
Idle, not a third voter. If its control link fails during copy, the FM
cannot treat that as another loss from a stable three-member configuration.
It retains the two-member result and the assignment and reports control
uncertainty. A disconnect is not proof of physical exit.

The operator blocks and withdraws routing without waiting for the kubelet.
When the retained Failed Pod confirms the observed running container and
exact supervisor report, [record the physical exit](../../kuberic-operator/src/pairs.rs)
in `status.failedReplacement` by parent resource-version CAS. The record
binds the failed successor's Pod, immutable ConfigMap, placement, container
and two PIDs to the removal epoch. It can arrive after `Blocked`. Keep the
original `pairRetirement`, two voters, assignment, failed Pod and finalizer.
An accepted `admitRepair` is a different cut and cannot acquire this record.
The [KinD cases](../../kuberic-kind-tests/README.md#replacement-loss-during-copy)
keep the original FM owner and interrupt copy before `admitRepair`.

**No further allocation.** Physical exit is not proof that the Primary
retired the remote Idle. In R10 even successful [native removal](../../fube/crates/libs/fube-ra/src/peer.rs#L1535-L1566)
retains the old `RemoteIdle` result. A [different Node instance](../../fube/crates/libs/fube-ra/src/peer.rs#L542-L552)
does not overwrite that entry. [Repair admission](../../fube/crates/libs/fube-ra/src/reconfiguration.rs#L1244-L1257)
requires exactly one remote Idle for the current unit. Changing just the
peer link or allocating another Pod cannot satisfy that contract.

Continuation requires a successful native retirement that fences late
build results and excludes the retired Idle from the next admission.
Then a separate parent CAS would have to preserve both failed identities,
advance the Node instance and replica identifiers past both, and bind a
fresh Pod and ConfigMap without changing the two voters or their epoch.
Only a new build and separate admission could give that replica a vote.

The narrow upstream regression case is A.1 removed, A.2 lost during copy,
then A.3 built on the same Node ID. After the Primary completes the exact
`RemoveReplica` for A.2 and the host fences and replaces its peer, fube
must distinguish that retired entry from a live build. Require A.3 admission
with a single fresh copy, ignore late A.2 completions, and still refuse
admission with an unresolved A.2 removal. Do not relax the one-live-Idle
check or change same-instance retry semantics.

### Completed build before admission

The [build opt-in](../../kuberic-operator/README.md#restart-after-copy-before-admission)
covers the first bound replacement when C contains two voters and there is
no `admitRepair` intent yet. Losing the FM loses any in-memory build reply.
The parent retains the predecessor, removal epoch and exact successor, not
the reply or an RA snapshot.

1. Withdraw routing and negotiate a new generation on all three current
   Nodes. The [controlled owner](../../fube/crates/libs/fube-node/src/control/controlled.rs)
   must be quiescent. The survivors must retain the completed removal, and
   the replacement must still own its original opened Idle.
2. Check LFUM at C's epoch with no intermediate configuration. Both voters
   must agree on C. Only the Primary also reports a Ready Idle; the replacement
   reports just itself as InBuild Idle at the same replication endpoint.
   [Historical SF rebuild tests](fm-handover.md#two-different-recovery-paths)
   reconcile those views to a Ready Idle, not a voter. Kuberic uses them
   as a consistency check and requires separate proof of build completion.
3. Reconstruct `AddReplica` with the original empty endpoint, InBuild state
   and bound identity. Before dispatch, the Primary checks its retained
   request, successful build result and replayable reply. This guard matters:
   the [RA](../../fube/crates/libs/fube-ra/src/peer.rs) can issue `BuildIdle`
   again for an opened Idle with no retained result. Never retry that case.
4. Require the exact successful `AddReplicaReply` matching both Idle views.
   Restore the completed build, not a third vote. The normal reconciler must
   commit `admitRepair` before dispatching admission at C's next epoch.
   The surviving Primary can serve during normal repair; only the final
   native result and status CAS admit the replacement.

### Copy in progress at FM disconnect

This is a **qualified refusal**, not another successful restart case. The
parent record is identical to the completed-build case: two voters, one
bound replacement and no admission intent. The difference is who still
owns the reply.

The Primary must retain a successful, replayable build before it can
negotiate the successor session. The [Node](../../kuberic-node/src/handover.rs)
collects receipts produced by the latest drive before testing owner
quiescence. Otherwise a just-completed reply could be invisible to the
check and subsequently enter the wrong session. The normal local drive
continues while disconnected.

If copy finishes after disconnect, the Primary's RA records success but
the [controlled owner](../../fube/crates/libs/fube-node/src/control/controlled.rs) queues
`AddReplicaReply`. Without an active FM route it cannot send the reply.
`fm_quiescent` rejects the nonempty queue. The other two Nodes
cannot advance to the successor generation or authorize the
missing Primary's replay. The FM times out and the operator keeps routing
disabled, the Idle nonvoting and C and repair unchanged. Do not clear the
queue, recreate the owner, forward the reply to a new FM or retry
`AddReplica` while the original build is unresolved.

See the [reproduction](validation.md#unsent-build-reply-at-handover) and
[Kuberic integration of logical replay](fm-handover.md#connection-lifecycle).

### Late admission with an unsent reply

At `End` both Secondaries have completed activation, but the Primary is
still applying the current configuration. The parent retains the two
voters, the bound successor and `admitRepair`. The Primary has **two**
activation acknowledgements, so it cannot use the single-missing-reply
activation path. A restart at this point is not a lost status write.

Both Secondaries can connect to FM 2 but stay on generation one. The Primary
rejects handover before the final callback returns. When it returns, the
Primary reaches `Complete` with a successful `DoReconfigurationReply`
queued on generation one. That delivery is still outstanding. Two stable
Secondary views cannot authorize the three-voter status commit, another build or
another allocation. FM 2 times out with the original intent intact.

Unlike a [change of Primary](#late-promotion-with-an-unsent-reply), this
admission keeps the same Primary. Direct writes can commit **while the
callback is held**. The replacement can apply those writes even though
it is not in the parent's completed membership. An applied LSN proves
neither which acknowledgements formed the write quorum nor that the FM
received the admission result.

### Completed admission with pending status

The [admission opt-in](../../kuberic-operator/README.md#restart-before-the-admission-status-commit)
handles the gap between successful native repair admission and the parent
CAS. C still lists two members. T is `admitRepair` at C's next same-Primary
epoch. The retired slot is vacated and its exact allocated successor is
already bound. The new owner must not infer that T ran from the binding.

1. Claim the successor term without changing C, T, the predecessor or the
   allocation. Disable routing and fence the current children. All three
   **current** Nodes, including the replacement, must negotiate the new
   generation. The terminated predecessor is not a participant.
2. Derive the expected result by adding only the allocated successor to C
   at T's epoch. Require three matching, completed native inventories and
   replay the canonical P/P, S/S, I/S request against the Primary's retained
   request. An Idle, partial activation, mismatched result or missing
   participant blocks recovery. Never send `AddReplica` on this path.
3. Stage the verified result privately and submit it to the normal native
   work channel. The reconciler checks the original authority and commits
   the new C, clearing T and retirement in the same status CAS. An exact
   committed result can discharge the same proposal after a lost response.
   The FM remains `Recovering` until acceptance; publication follows the
   normal current-owner and epoch checks.

### Interrupted Secondary activation

The [activation opt-ins](../../kuberic-operator/README.md#restart-during-secondary-activation)
extend pending admission for the first replacement. C names the two
surviving voters. T is the same-Primary `admitRepair`
for the bound replacement. No additional epoch, replica ID, checkpoint or
Kubernetes record is allocated.

1. The committed Primary must retain the exact P/P, S/S, I/S request at
   `Activate`, with the same intermediate configuration, no error,
   and only the surviving Secondary in both its deactivated and activated
   sets. The replacement's `ActivateReply` is the only missing reply.
   Its local role can already say Secondary while its application callback
   is pending. Neither that label nor transport quiescence proves completion.
2. Keep client routing disabled. The [Node](../../kuberic-node/src/handover.rs)
   waits for the replacement's original callback and peer obligations to
   [drain before handover](fube-node-api.md#fm-handover). The Primary can
   connect while still at `Activate`, but no generation update is sent
   before all three participants are ready. After preparing the
   successor it holds incoming activation replies and outgoing retries
   until submission of the exact successor replay. Delayed traffic remains
   subject to native generation checks; old replies are not relabelled
   for the successor.
3. Both Secondaries must upload matching **completed** configurations at
   T's epoch. The [FM](../../kuberic-fm/src/recovery.rs) reconstructs the
   canonical request from each. Compare the Primary's intermediate LFUM
   directly to that request, including previous and current epochs, roles,
   identities, endpoints and service. Intermediate roles must equal the
   target roles. Never treat this upload as a completed configuration.
4. Recheck the Primary's retained request and stage before delivering the
   identical `DoReconfiguration`. The [RA](../../fube/crates/libs/fube-ra/src/reconfiguration.rs)
   sends `Activate` only to the missing participant. Its completed RA
   returns the retained reply. Require the Primary's final successful
   `DoReconfigurationReply` and the normal admission status CAS before
   publishing the result. No new `AddReplica` or election is involved.

The original-Primary flag still requires Secondary loss and no swap. The
promoted-Primary flag instead requires a **completed** failover to the
first candidate and a separate, later repair. The launch allocation and
retained predecessor must identify the same dropped Primary. The promoted
RA checks its pre-failover admission, the swap intent and stable two-voter
result against the repair:

- The swap advances the original epoch by `0x1_0000_0001`. It removes
  the prior Primary and promotes the committed candidate. No redirection,
  pending swap, down survivor or substitute incarnation is accepted.
- The completed swap must retain both voters, their identities, endpoints
  and initialized progress. The admission preserves those voters and the
  promoted service endpoint but omits historical LSNs. Its previous epoch
  is the completed failover epoch; its current epoch is exactly one higher.
- The repair catch-up must have recorded deactivation information at the
  admission epoch. The surviving Secondary already acknowledged both the
  failover and the pending admission. The FM neither reruns GetLSN nor
  replays the swap.

One FM replay may coexist with native `RetryConfiguration` timer effects.
Those effects target only the unacknowledged replacement. Missing participants,
callback failure or timeout and other incomplete stages remain unsupported.

### Remaining recovery cuts

The [existing handover proposal](../operator-restart-design.md#6-recovery-is-normal-reconciliation-after-ownership-handover)
requires all three original Nodes. The completed removals above are narrow
exceptions. Two active descriptions alone do not prove an interrupted
operation completed. For further cases:

1. Claim a new FM owner by CAS without changing C, T or a pending allocation.
   Fence the old control session on each participating survivor, even if
   the old TCP connection is still open. Reject stale control generations
   independently of replication epochs.
2. Account for every absent binding. For the initial combined-failure case,
   require confirmed termination of the missing pair and admission of both
   exact survivors. A majority of connections alone does not authorize a
   takeover. A returning predecessor must revalidate ownership before doing
   work and cannot join as its replacement.
3. Obtain configuration-bound evidence, then reconcile T. If the exact result
   is replayable, commit it once. If still running, continue or retry only
   native-approved work. If uncertain, preserve C/T and block. Do not issue
   a new epoch merely because the operator restarted.

This needs a **read-only observation or replay contract** from fube, not a
new FM implementation of peer GetLSN. Require exact identity and generation,
installed previous/intermediate/current configurations, local role and access,
deactivation history, role-correct progress, pending operation and any
retained terminal result. Reject stale or incoherent snapshots. A query
must not advance the epoch. Peer GetLSN can mutate state and is restricted
to admitted peers. The [existing reconstruction requirements](../operator-restart-state.md#5-reconstruction-contract-required-from-fube)
also explain why current inventory alone cannot recreate a frozen request.

## Losing the coordinator during a planned swap

Suppose the completed configuration names A.1 as Primary and T targets B.1.
A.1 demotes, B.1 catches up, C.1 deactivates, then B.1 dies. Neither the old
configuration nor B.2's empty inventory proves A.1 can resume serving.
Preserve T. Query A.1 and C.1 for their intermediate epochs and deactivation
information.

| Evidence | Decision |
|---|---|
| Exact final completion survived | Commit that result once, then handle any subsequent loss against the completed configuration. Do not publish a dead Primary. |
| Original coordinator survives with matching work | Resume or replay the same native operation. |
| Coordinator lost and outcome unresolved | Block unless a qualified supersession rule accounts for every configuration that could have become effective. |

Such a rule would have to fence the old operation, preserve history across
each required quorum, commit a higher successor epoch and reject late
completions without losing predecessor obligations. Fube currently rejects
incompatible [in-flight swap supersession](../../fube/crates/libs/fube-ra/src/swap.rs).
A higher number alone is not a proof. This is **not** a supported recovery path.

Also distinguish losing the coordinator from an RA force-closing a lagging
Secondary. Today's [FM switchover validator](../../kuberic-fm/src/state.rs)
expects the frozen all-up membership. A future rule must validate the exact
native down-member result, retire that pair and initiate repair. Until then
block the unexpected result rather than relax identity or completion checks.
