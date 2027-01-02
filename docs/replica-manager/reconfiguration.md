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
[directly validated parent update](../../kuberic-node/src/observer.rs).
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

The deployed operator uses a single logical FM route per Node.
[Logical routing](fm-handover.md#r10-recovery-contract) on deployed Nodes
allows eligible peer work to finish before inventory and can replay a single
held result without the terminated Node's links. See [logical KinD journeys](../../kuberic-kind-tests/README.md#logical-fm-recovery).

### Healthy admitted membership

The [opt-in implementation](../../kuberic-operator/README.md#healthy-fm-restart)
accepts the original fully admitted schema 2 configuration or a stable
configuration after one or more pair repairs. The parent must have three
exact bindings and the corresponding completed epoch, with no T, outstanding repair,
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
   all participants and waits for [host readiness](fm-handover.md#recovery-barrier)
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

Every new binding increments its slot's Node instance and consumes the
next global replica ID, including an Idle that never became a voter.
The latest admitted replacement therefore has the highest ID. Its ID must
equal the original maximum plus the sum of all Node instance increments.
Earlier replacements replay as ordinary voters, even when one is now Primary.

Each removal and admission advances the epoch's low word once. Primary loss
also advances the high word once for the first candidate. An A.2 retirement
and A.3 rebuild consume an extra identity but no extra epoch. Takeover requires
the final admission commit, not just a Ready Idle. Candidate redirection is
outside this cut. Survivors must have observed the peer updates before
handover; a completed failover may remain in RA history only behind the
current completed admission.

LFUM omits LSNs. New disposable-pair repair requests order the Primary,
surviving Secondary and built Idle as P/P, S/S, I/S and omit historical
election samples. This changes neither GetLSN nor the election. It lets
the FM reproduce the exact request without storing sampled progress.
A differently encoded retained request fails the Primary's equality check.

### Completed pair removal

The [role-specific opt-ins](../../kuberic-operator/README.md#restart-after-pair-removal)
cover **one** failed pair from the initial configuration. The parent must
already contain the two-member C, the exact predecessor at `0x1_0000_0002`
and its [retirement record](authority.md#pair-authority-records). No pending
T, successor binding, handoff or set deletion is allowed.

| Failed role | Required C | Replayed roles in initial admission order |
|---|---|---|
| Secondary | `0x1_0000_0003`, original Primary | P/P, S/S for the survivor, S/None for the failed Secondary |
| Primary | `0x2_0000_0003`, first nominated survivor | P/None, S/P, S/S |
| Primary after one redirect | `0x3_0000_0004`, other survivor | P/None, S/S, S/P |

1. Before the owner CAS and again before FM launch, check the original
   container ID, kubelet termination and supervisor report against any
   retained failed Pod. A deleting or absent Pod requires committed
   `pairRetirement.cleanupStarted` and the original removal receipt.
   The immutable ConfigMap cannot disappear before the Pod. After
   `vacated`, require the predecessor ConfigMap absent and any staged
   resources to identify the predecessor UID with no launch configuration.
2. Fence the children and negotiate the new generation with exactly the
   two survivors. Each requires the other peer live and the removed peer
   disconnected and marked Dropped in its completed request. Reject a
   connection from the removed slot. Both LFUM uploads must agree on C.
3. Recreate the original role transition, including the dropped replica's
   endpoints. The current Primary checks the full request against its
   retained intent. Its native duplicate reply must match both inventories,
   including the two active replicas, roles, endpoints and committed epoch.
4. Restore `Degraded`, not `Serving`. If `repair.successor` is already
   reserved, require committed vacancy, the next replica ID and instance,
   a staged Pod with its UID label and IP, and an empty ConfigMap. Preserve
   that reservation through replay. Do not create missing resources or
   include the unbound Pod in either inventory. Otherwise resume cleanup
   and normal allocation.
5. Bind the exact replacement before launch. The committed Primary may
   then serve with the surviving quorum during copy. Only final admission
   advances C again, by one.

**Primary failover is not an admission replay.** Both RAs must retain a
completed failover and deactivation history at C. Their ordinary admission
record still describes the earlier configuration. The promoted RA instead
checks the [original swap intent](../../fube/crates/libs/fube-ra/src/swap.rs).
That request contains the **failed** Primary's old service endpoint and no
service endpoint for the candidate. The promoted endpoint belongs to the
**result** and must agree across both inventories and the native reply.
Only the reply supplies progress omitted by LFUM. No progress is persisted
and no GetLSN round is repeated. The same candidate and epoch must match
the [accepted loss](#pending-primary-promotion) before the status write
and the two-voter configuration after it. The latter check also applies
when the successor rereads its own commit before releasing the FM.

### Configuration reply written but not processed

For removal, promotion and repair admission, the original Primary or
candidate can complete `End` and write `DoReconfigurationReply` before
the FM exits without processing it. The parent still holds C and the
accepted T, just as when the FM processes the reply but loses the status
write. Both cases use the same recovery path: require a drained owner,
negotiate a successor generation, validate the participating inventories
and replay the exact retained request. The successor needs the **new**
native reply before committing T.

A successful socket write does not prove FM acceptance. The
[KinD journeys](../../kuberic-kind-tests/README.md#logical-fm-recovery)
also interrupt the callback before the write, leaving an unsubmitted
result on the logical route. Only exact replay can supersede it.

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
current-configuration update. Both survivors must finish the original
operation before generation update. The logical owner retains the
successful result through reconnection; replay of the completed request
does not create a new removal. Keep the failed Pod and its ConfigMap
until the two-member configuration commits. A direct write on the old
route is not evidence of FM acceptance.


### Pending Primary promotion

The [promotion opt-in](../../kuberic-operator/README.md#restart-before-the-promotion-status-commit)
uses the same commit barrier for the first failed Primary. C still names
the original Primary at `0x1_0000_0002`. T must name the first surviving
slot at `0x2_0000_0003` or, after one committed `ChangeConfiguration`,
the other survivor at `0x3_0000_0004`. Both rounds retain the same previous
configuration. Reject an epoch/candidate mismatch or another redirect.
Never infer a redirect from LFUM or reconstruct it from LSNs.

**Before first dispatch**, both survivors can still be Ready Secondaries
at C. Each must retain the completed three-member admission, no swap or
progress query, no pending FM result and the joined failed peer binding.
Require both LFUMs to agree on C, including the old Primary's endpoints,
and compare those endpoints with the retained exit record. A mixed vote
at C and T cannot authorize dispatch. Rebuild the original loss request
and require its projection to equal the accepted loss. Resume
`Reconfiguring` through the normal native proposal barrier. This starts
the first `GetLSN` exchange; neither inventory is a promotion result.
This path cannot dispatch an [undispatched redirect](#undispatched-redirect).

The candidate is a constraint on the result, not proof of election. For
**completed swap replay**, both survivors must retain a completed native
failover and deactivation at T.
The candidate must also retain successful local and remote progress for
those exact voter incarnations. The FM does not compare LSNs to select a
winner or send `GetLSN`. Both inventories must agree on the promoted
endpoint. Reconstruct the request with the **failed** Primary's endpoints
and no service endpoint on the candidate. Only an exact replay of that
swap returning the two voters, new endpoint and initialized native progress
allows the successor to commit T. The old Primary, three voters and pending
intent remain unchanged until that single status write.

The [redirected journey](../../kuberic-kind-tests/README.md#restart-during-the-promotion-status-commit)
interrupts the status write after the second candidate completed its own
election. Replay that candidate's final swap, not the first nomination or
the recommendation.

If the redirected request was dispatched but has not finished, the same
[logical promotion recovery](../../kuberic-kind-tests/README.md#logical-promotion-recovery)
applies to the second round. The first candidate is now the responding
Secondary. Its earlier recommendation cannot stand in for the second
candidate's progress exchange. The survivors may finish the original
exchange while negotiating, but cannot upload until the redirected swap
completes.

### Undispatched redirect

**Blocked on fube R26.** In a KinD probe, keep the
[redirect barrier](../../kuberic-kind-tests/src/host/progress.rs) closed
and kill the operator after the parent accepts replica 30 at `0x3_0000_0004`.
Replica 10 has already issued `ChangeConfiguration` after observing local
LSN 0 and remote LSN 1. Replica 30 has answered `GetLSN` but has no swap.
Both are Secondaries at `0x2_0000_0003` with zero Primary callbacks, no
queued FM replies and the original three-member admission in history.
Replica 30 rejected takeover with `stale completed configuration`; the
other route closed and the parent blocked without committing a winner.

This is not a stable inventory. The [RA](../../fube/crates/libs/fube-ra/src/swap.rs)
reverts current roles to previous roles on the recommending Node. The
queried Node still has the previous roster, including the old Primary.
Even if Kuberic recognized both views, fube's [logical inventory gate](../../fube/crates/libs/fube-node/src/control/controlled/logical.rs)
uses [continuation checks](../../fube/crates/libs/fube-node/src/control/controlled/bindings.rs)
that reject `ChangeConfiguration`. `GenerationUpdate` and activation both
require that gate. Do not bypass it or turn either view into a completed swap.

**Proposed upstream boundary:** permit a drained, terminal failover
recommendation in logical inventory and activation only. Retain the exact
intent, recommendation and progress. Keep unfinished exchanges, held or
uncertain results, ordinary rebind and replacement gates unchanged. Test
both survivor arrival orders, stale grants, pending replies and a changed
peer, then deliver the higher-epoch request to the selected survivor.
Kuberic must separately verify the original exit, accepted candidate,
recommendation, matching peer query and both first-round inventories.
Only the new candidate's native election and final reply can complete the
promotion. No new wire action, Kubernetes dependency or Pod storage is needed.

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
The [peer interruption cases](../../kuberic-kind-tests/README.md#logical-promotion-recovery)
delay a real reply on the surviving Secondary before FM loss. Holding
`GetLSNReply`, `DeactivateReply` or `ActivateReply` must not lead to a
second election. Neither a live link nor a queued reply proves completion.

### Unfinished Primary role change

An interrupted swap is **not** the pending status commit above. With
the candidate's application callback held, its RA reports Primary at
`Catchup` with both progress samples but no service endpoint. The other
survivor has installed the requested epoch for `GetLSN` and still retains
the previous completed configuration. Neither can prove a completed swap.
The logical route can negotiate while waiting for the role callback
and remaining peer exchanges to complete. A missing callback or deadline
expiry blocks recovery; the Service is not a direct-client fence.

### Interrupted promotion catch-up

The RA still reports `Catchup` after the application has opened the
Primary listener. The [runtime](../../fube/crates/libs/fube-runtime/src/stateful_reconfiguration.rs)
must install the catch-up replica set and wait for write quorum before
returning the result to the RA. An endpoint and two election samples
are not evidence that either step finished.

The [catch-up journeys](../../kuberic-kind-tests/README.md#logical-promotion-recovery)
restart the FM during installation or the quorum wait. The candidate
rejects direct reads and writes while held. Release the callback only
after both survivors are negotiating in the original generation.

### Late promotion with an unsent reply

At `End`, the candidate may already have a listener and a successful
peer acknowledgement. Finish the original swap, then require the retained
progress, matching survivor inventories and exact successful replay.
Do not infer completion from access status or start a new election.

### Replacement loss during copy

After the original Secondary is removed, its bound replacement is an
Idle, not a third voter. If its control link fails during copy, the FM
cannot treat that as another loss from a stable three-member configuration.
It retains the two-member result and the assignment, suspends admission
and withdraws routing. A disconnect is not proof of physical exit.
When the retained Failed Pod confirms the observed running container and
exact supervisor report, [record the physical exit](../../kuberic-operator/src/pairs.rs)
in `status.failedReplacement` by parent resource-version CAS. The record
binds the failed successor's Pod, immutable ConfigMap, placement, container
and two PIDs to the removal epoch. Retain the original `pairRetirement`,
two voters, assignment, failed Pod and finalizer until native removal.
An accepted `admitRepair` is a different cut and cannot acquire this record.
The [KinD cases](../../kuberic-kind-tests/README.md#retry-a-failed-idle)
keep the original FM owner and interrupt repair before `admitRepair`.

**Automatic retry.** Physical exit does not prove that the Primary retired
its remote Idle. The [logical FM](failed-idle-retirement.md)
must accept native removal and separately authorize A.3. A successor can
[start or replay removal](failed-idle-retirement.md#fm-restart-during-retirement)
while A.2 is retained. Only completed removal can be replayed during
checkpointed cleanup or after vacancy commits, before A.3 is bound.
Neither A.2's loss nor A.3's build changes the two voters or their epoch.

### Bound replacement waiting for launch

For a deployed repair, the binding commit sets `pairRetirement.launchPending`
for A.2 or A.3. Publishing `node.json` does not release the binding. The
replacement waits before dialing, and both survivors keep the previous peer
placement until the operator clears the checkpoint.

The [build opt-in](../../kuberic-operator/README.md#restart-after-copy-before-admission)
allows takeover with either the empty bound ConfigMap or its exact immutable
launch configuration. Check both resource UIDs, the Pod IP, predecessor
annotations and disabled routing. Only the two voters negotiate. They must
agree on the removal epoch and keep the old peer disconnected; the Primary
must also prove A.2's removal before an A.3 launch.

Restore the assignment without marking the target bootstrapped. Once the
FM and immutable map match the binding, clear `launchPending` by parent
compare-and-swap. The survivors can now rebind, and the same Pod must
complete fresh NodeUp and empty ReplicaUp under the current generation
before the first Add. A missing connection alone never permits another
bootstrap or allocation.

### Interrupted replacement registration

Launch release atomically switches `pairRetirement.launchPending` to
`nodeUpPending`. This second checkpoint ends when the FM accepts the
bound replacement's final empty ReplicaUp by parent compare-and-swap,
**before** sending its reply. NodeUpAck alone cannot clear the checkpoint.

If the FM fails while the replacement is connecting to the voters, keep
each live link and finish the missing connection within the original
startup deadline. A voter that missed launch release must verify the
exact predecessor, unchanged survivor and replacement binding before
rebinding. An interrupted registration can continue under the fenced
`Recovering` owner only for the same pending assignment. Both voters must
have live replacement links before they confirm inventory. The replacement
rereads the parent after connecting and waits for `Restoring` before its
first FM dial. It never votes or starts an RA while waiting.

If the original FM transport fails during `bootstrap_fresh`, the replacement
has not created an RA or started the application. The [build opt-in](../../kuberic-operator/README.md#restart-after-copy-before-admission)
allows one retry within the original startup deadline. While
`nodeUpPending` is still set:

1. Keep the same replacement Pod and both live peer links. Only the voters
   negotiate the successor generation. They must retain the replacement
   placement, agree on membership and prove the build has not started.
   For A.3 the Primary also checks the completed removal of A.2.
2. The operator returns to `Restoring` with disabled routing and the
   checkpoint still set. The replacement checks the exact successor,
   unchanged bindings and retirement, then rereads the parent, joins the
   failed FM transport and replaces only that target.
3. Repeat fresh NodeUp and empty ReplicaUp on the new FM link. Apply only
   the new generation's acknowledgments. A separate FM decision still
   authorizes the first Add.

### Final ReplicaUp reply lost after commit

The status commit permits sending the reply but does not prove the
replacement received it. For a bound build with both startup checkpoints
clear, the FM challenges the replacement on the [readiness channel](fm-handover.md#recovery-barrier)
before proposing a generation. The host checks the current parent and
answers with the exact recovery grant and its local attachment state.

- An attached Node must negotiate and upload its own LFUM, even when it
  has no replica yet. It never repeats fresh registration.
- Only the original host still inside `bootstrap_fresh`, after transport
  loss and before RA creation, can report that it is awaiting the reply.
  It joins the failed FM link and retains both peer connections. The FM
  requires both voters' inventories, confirmation of the unstarted build,
  and a second successful parent check on the same channel before releasing
  the replacement to repeat NodeUp and empty ReplicaUp. The committed
  checkpoint stays clear throughout.

No response, a stale grant, conflicting Idle evidence or a missing peer
does not authorize a retry. This exchange does not extend the original
startup deadline or apply to initial cluster bootstrap.

### Before the first build

After A.2 or A.3 binds and finishes fresh NodeUp, all three live Nodes can change
FM generation before the first `AddReplica`. The [build opt-in](../../kuberic-operator/README.md#restart-after-copy-before-admission)
requires the same assignment, two committed voters and no admission intent.

1. Both voters retain the completed removal or promotion of A.1 and live
   links to the bound replacement. Their inventories must agree on exactly
   the two voters at the removal epoch. The Primary must have no undelivered
   FM result and no remote Idle record for the new Node instance.
2. For A.2, the Primary must have no remote Idle for that Node ID. For
   A.3, require exactly one: A.2 with its original Add, successful Open,
   and matching completed removal. Verify the Dropped endpoint against
   Open even when the original FM requested removal with an empty endpoint.
   A.2's removal must also be committed and its resources vacated. Do not
   send another Remove on the A.3 binding.
3. Only the bound replacement may report no local entity. Require an unfenced,
   bootstrapped Node and a correlated LFUM with `anyReplicaFound` false
   and no units. Freeze that empty snapshot through the same inventory and
   consumption barrier as the two voters. A missing Node is not an empty vote.
4. Restore the assignment without a build result. The normal native
   proposal barrier must approve the first `AddReplica`. Only its matching
   successful reply permits a separate admission intent.

An opened Idle is not empty. An unattached Pod cannot vote here. Routing
for A.3 remains disabled until admission commits.

### Completed build before admission

The [build opt-in](../../kuberic-operator/README.md#restart-after-copy-before-admission)
covers the first bound replacement or its verified retry when C contains
two voters and there is no `admitRepair` intent yet. Losing the FM loses
any in-memory build reply.
The parent retains the predecessor, removal epoch and exact successor, not
the reply or an RA snapshot. For A.3, verify both A.1 to A.2 and A.2 to
A.3 assignments, committed A.2 removal and cleanup. The survivors retain
the voter removal of A.1 but their live peer is A.3. A.2 is neither a
participant nor an absent voter. Never replay its removal after rebind.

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
   The surviving Primary can serve during normal repair, but A.3 recovery
   keeps routing disabled until admission. Only the final native result
   and status CAS admit the replacement.

### Copy in progress at FM disconnect

The two voters and bound Idle retain the original build. A new FM may
negotiate while the copy finishes, but inventory waits for the native
result. The Primary must prove the same opened and successfully built Idle.
An exact replay can supersede its one matching unsubmitted reply without
starting another copy. An incomplete build or uncertain delivery cannot.
See [logical FM recovery](../../kuberic-kind-tests/README.md#logical-fm-recovery).

### Late admission with an unsent reply

Both Secondaries may finish before the Primary's final callback.
Keep the two-member configuration and the accepted admission intent.
Wait for all three participants to present the completed target. A
matching unsent success requires exact replay, not another allocation.

### Completed admission with pending status

The [admission opt-in](../../kuberic-operator/README.md#restart-before-the-admission-status-commit)
handles the gap between successful native repair admission and the parent
CAS. C still lists two members. T is `admitRepair` at C's next same-Primary
epoch. The retired slot is vacated and its exact allocated successor is
already bound. The new owner must not infer that T ran from the binding.
If this is the retry, keep both retirement records until A.3 admission
commits. Do not allocate another replica or rerun copy.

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

The [admission restart gate](../../kuberic-operator/README.md#restart-during-secondary-activation)
covers the first replacement under either Primary history. Keep the two
voters and the same `admitRepair` intent. The replacement's role alone
does not prove its application callback finished.

Finish the callback and the original peer exchange before allowing any
generation update. Every participant must upload a stable configuration;
the FM rejects intermediate configurations. A delayed, exact `Activate`
or `ActivateReply` after the readiness vote stays on its original peer
slot until the RA can apply the stale-generation check. Reject other
unexpected input. The operator commits the target only after successful
native replay; it issues neither a new build nor another election.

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
