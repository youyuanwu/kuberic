# KinD lifecycle tests

This crate runs the current fube-backed operator and controller against real Kubernetes,
following the archived setup's dedicated cluster, explicit kubeconfig/context
and ownership-receipt contract. It does not deploy the archived operator.

## Run

Requires Linux, the repository Rust toolchain, initialized fube submodule,
Docker, KinD v0.30.0, kubectl and just. The native host binaries are packaged
into a Debian runtime image; use a native Linux Rust target.

```sh
git submodule update --init --recursive
export KIND_CLUSTER_NAME="kuberic-fube-$(date +%s)"
export KUBE_CONTEXT="kind-$KIND_CLUSTER_NAME"
export KUBECONFIG="$PWD/target/kind/$KIND_CLUSTER_NAME.kubeconfig"
just create-kind-cluster
just kind-test
just delete-kind-cluster
```

`kind-test` installs the generated current CRD, builds fresh binaries and loads
the image once per test executable. No manual application prebuild is required.
It runs at most two journeys at a time. All namespaces share one control
plane. During active copy the host must inspect Pods, restart the operator
and release the stream within the data engine's eight-second callback
budget, even though the fixture's outer guard allows 30 seconds. Inspect
the original Pods and verify the operator process concurrently. The
negotiating-copy case uses one in-Pod command to wait for the successor
route and release the original stream while both generations are still one.
Nested Cargo builds use `target/kind-fixtures`, or `$CARGO_TARGET_DIR/kind-fixtures`
when an explicit target directory is set, separate from the outer test
runner's lock. Image staging uses that same target root. Only staged executables and sample manifests enter Docker's
build context. Each scenario gets its own namespace, service account, Role,
RoleBinding and non-restarting driver Job. Successful lifecycle namespaces
are deleted. Failed journeys retain their namespaces for diagnostics.
The default kubeconfig, existing clusters and mismatched ownership receipts
are rejected; Kubernetes commands always specify kubeconfig and context.

Real-cluster tests are explicitly ignored in ordinary workspace runs because
they require that owned cluster and Docker. They fail rather than skip if
explicitly selected without prerequisites. Unit checks still run normally.
See the live inventory with:

```sh
cargo test --locked -p kuberic-kind-tests -- --list
```

For failures, namespaces are retained and diagnostics include workload state,
events and logs. Inspect before deleting the cluster:

```sh
just kind-diagnostics
```

`just kind-images` and `just kind-install` expose image preparation and CRD
installation separately for debugging.

## CI shards

[CI](../.github/workflows/CI.yml) builds the `kind` integration test archive
with cargo-nextest and runs `kuberic-kind build-image` without a cluster.
It uploads the archive, the host CLI and the exported Docker image together.
Three parallel jobs each create a dedicated cluster, load that image, install
the CRD and run one `slice:N/3` partition with two test workers. Nextest
distributes the ignored journeys round-robin; no scenario list is needed.
Each job collects diagnostics on failure and deletes its own cluster.

Nextest launches a separate process per test. CI sets `KUBERIC_KIND_IMAGE`
to the tag emitted by `build-image` so these processes skip local Cargo builds,
image loading and CRD installation. Cluster ownership checks still run for
each journey. Leave this variable unset for the normal `just kind-test` flow.

## Disposable pair qualification

With the owned cluster and environment above, run just this journey with:

```sh
cargo test --locked -p kuberic-kind-tests --test kind disposable_pairs -- --ignored --nocapture
```

The test uses the sample spec and standard operator arguments. It checks
scoped Node credentials, kills the Primary
application, waits for replacement and full native membership, then kills
the next Primary's RA host. Each cycle requires a different Pod UID,
ConfigMap UID and IP, unchanged survivors and operator, and preserved reads
and continuing writes through the client ClusterIP. The rebuilt replica
becomes Primary on the second cycle. Final cleanup is matched to the last
cohort, not the original Pod names. Only the host injects faults; the driver
has no workload mutation privileges.

## Unequal progress at GetLSN

```sh
cargo test --locked -p kuberic-kind-tests --test kind unequal_progress -- --ignored --nocapture
```

The [host](src/host/progress.rs) uses the owned KinD worker's `crictl`,
`nsenter` and `iptables` to drop only A's outbound TCP traffic to B's
replication listener. It checks the original Pod UID, sandbox and IP
before installing the rule in A's private CNI network namespace. The
rule disappears with A. Neither survivor is paused, and the driver and
workload Pods need no extra privileges.

A and C acknowledge the first write while B remains at 0. Kill A and
let the FM nominate B. A `kind-faults` barrier holds dispatch **after**
the operator commits C as the redirected candidate. Check B's native
`ChangeConfiguration` and GetLSN samples, C's retained range `[1, 1]`,
no Primary callback on either survivor and disabled client routing.
Release dispatch, read the write through C and write again. Require B
to apply through LSN 2 before killing C's host. B must then serve the
continuing value, accept a third write, repair and tear down normally.

`undispatched_redirect_fm_restart` keeps the dispatch barrier closed and
kills the operator instead. B must still hold the recommendation and C
must not have started a swap. C's count of `GetLSN` requests from B must
stay unchanged. B must receive C's new query after takeover. Require one
Primary callback at C, no logical replay and the same readback, repair
and later failover to B.

## Retry a failed Idle

Run `retry_failed_idle` to exercise automatic retry with the original Primary
and after Primary failover. Each test starts with a fresh ordinary set.
Kill the first replacement during provider
copy, with its successful build reply awaiting FM acceptance, or after
the build was accepted but before the `admitRepair` write. The latter
two barriers are compiled only into the `kind-faults` operator image.

The driver checks that the two voters and removal epoch stay fixed, the
client Service stays disabled during retirement, and a different Pod and
ConfigMap are bound to instance 3. After admission, read the acknowledged
value and write through the Service. Crash the Primary to promote the new
replica, verify another write, and require normal finalizer-driven cleanup.

## Healthy FM restart

```sh
cargo test --locked -p kuberic-kind-tests --test kind fm_restart -- --ignored --nocapture --test-threads=1
```

Restart journeys explicitly enable healthy FM restart.
After an acknowledged write the host verifies the sole operator's executable
and kills its process. The Deployment container restarts in the same Pod.
The driver requires a new holder, FM instance and control generation, with
the pre-restart membership, Primary, replica epoch and endpoint unchanged.
The host checks all three Node sessions, application PIDs and runtime roots,
including completion of the new generation uploads. The driver reads and
writes through the Service and verifies final cleanup. The host requires
exactly one operator restart. `logical_fm_healthy_restart` restarts before both
fault cycles. The two repaired cases first crash a Primary or Secondary
application and wait for a replacement at a new IP. They restart the
operator, then crash the current Primary's RA host and require a second
repair. In the Secondary case the rebuilt member must become Primary.
`healthy_fm_restart_after_failed_idle_readmission` waits for A.3 admission
under a promoted Primary, restarts the operator, then forces A.3 to take
over. `healthy_fm_restart_after_two_primary_repairs` waits for both repairs
before restarting, with an earlier replacement now serving as Primary.

## Restart during Idle retirement

### Unsent Add reply

`unsent_idle_add_fm_restart` holds the successful A.2 `AddReplicaReply`
on the Primary **before** transport claims it. Kill A.2, commit retirement
and restart before the first Remove. With the original Primary, hold RAP
until the successor route is active in InDrop with the Add gone and no
removal reply yet. After promotion, let RAP finish normally. Both cases
require [removal instead of Add replay](../docs/replica-manager/failed-idle-retirement.md#unsent-add-reply).
Only A.3 may add a build callback and a written Add reply. Verify promotion,
continued writes and normal teardown.

### Unsent removal reply

With the [owned cluster](#run), run both Primary histories:

```sh
cargo test --locked -p kuberic-kind-tests --test kind unsent_idle_removal_fm_restart -- --ignored --nocapture
```

Kill A.2 before admission, either with its Add result waiting at the
original FM or after the promoted Primary's Ready build was accepted.
Hold the Primary's `local-idle-removal` callback for that replica ID.
Restart the operator and finish the callback only after the Primary's
original FM route disconnects. Block any second application removal.
Require [one held-result replay](../docs/replica-manager/failed-idle-retirement.md#unsent-removal-reply)
on the Primary only, an empty reply queue and a successor removal commit
before cleanup. Admit A.3, promote it on the next failure, verify reads
and writes, and require normal teardown.

### Pending RAP removal

`in_drop_idle_fm_restart` kills the operator after the first `RemoveReplica`
has cancelled copy under the original Primary or failed in the application
under a promoted Primary. Verify the exact pending A.2 removal, no queued
reply and `idleRemoved: false`. The new FM must retry after activation,
not supersede a held reply. Require the removal commit before cleanup,
then verify A.3 admission, promotion, continuing writes and teardown.

### Recoverable retirement boundaries

`before_idle_remove_fm_restart` interrupts the original operator after the
retirement commit but before dispatch. Require a drained FM route and no
removal on the Primary. For a Ready build, test both an Add reply queued
at the original FM and one it already accepted.

The `during_copy` cases hold the provider stream across restart. Capture
the survivor processes before crashing A.2. The fault-enabled operator
exits at the retirement commit so host polling and a second round of
`kubectl exec` calls do not consume the eight-second callback budget.
Check the previous container's exit marker and require cancellation on
the active successor generation under both Primary histories, followed
by successful removal, A.3 admission and promotion.

`idle_retirement_fm_restart` exercises two restart points. After promotion,
reject the status write accepting removal of a Ready Idle. With the original
Primary, lose the Idle while its build reply is queued, then withhold Pod
deletion after native removal commits. Both cases restart the operator with
the failed Pod retained, require the same two survivor processes, admit A.3
and then promote it after another Primary failure.

`idle_cleanup_fm_restart` waits for committed cleanup intent and rejects
the first operator's Pod finalizer release, ConfigMap deletion or vacancy
status write. The successor must recover with a terminating Pod, only the
ConfigMap, or neither resource, respectively.

`vacant_idle_fm_restart` blocks either creation of A.3's ConfigMap after
committed cleanup or publication of its binding after allocation. Recovery
must preserve both voters and any staged Pod UID, ConfigMap UID and replica
identity. The failed A.2 Pod is no longer available in either case.

`first_retry_build_fm_restart` stops the operator after A.3 completes
NodeUp but before its first Add. Exercise a Ready A.2 under the original
Primary and an interrupted A.2 copy under a promoted Primary. Require one
fresh A.3 build and admission on the same binding.

`retried_idle_fm_restart` interrupts the next stage with A.3 bound. With the
original Primary, withhold the admission intent after copy. With a promoted
Primary, withhold the three-voter status write after native admission.
Both cases keep A.3 and both survivors across the restart and then promote A.3.

## Restart with two survivors

`removed_secondary_fm_restart` and `removed_primary_fm_restart` enable
only the corresponding removal flag in addition to healthy restart. The
host temporarily withholds deletion permission for the operator's Pod rule
in the test namespace. Once the removal commits, it checks both surviving
processes and, for Primary loss, native failover completion. It kills the
operator and restores the normal Role. The driver checks the retirement,
two-member configuration, successor term and single admission epoch. The
host compares survivor PIDs, runtime roots, roles and endpoints. A subsequent
Primary host crash must promote the rebuilt member without losing writes.

`voter_cleanup_fm_restart` leaves deletion enabled. Namespace-scoped
admission policies hold the failed Secondary's Pod finalizer, the failed
Primary's vacancy write, or creation of the new Secondary's ConfigMap
after vacancy. The same two survivors must complete replay before repair.

`reserved_replacement_fm_restart` rejects the first operator's A.2 binding
write after Secondary removal or Primary failover. The driver checks the
staged Pod and ConfigMap before restart and requires the same UIDs and
reserved replica identity at admission.

## Restart during the Secondary removal status commit

`pending_removal_fm_restart` leaves Pod deletion enabled. A scoped admission
policy rejects the original operator's two-voter status write. The host
waits for that rejection and checks the native removal epoch on both
survivors before killing the operator. The driver requires the original
three-voter loss intent until the successor commits the two voters with
the same retained predecessor and no replacement. Normal repair must then
preserve the Primary endpoint and writes, and the rebuilt member must
take over after a subsequent Primary crash.

## Restart during the promotion status commit

`first_promotion_fm_restart` holds the initial loss after the candidate
and epoch commit, before `DoReconfiguration`. Both survivors must still
be Secondaries with no `GetLSN`, swap or Primary callback. The successor
must dispatch the accepted nomination, not replay a result. Require a
native election, one Primary callback, one replacement copy, subsequent
promotion of the rebuilt member and continued writes.

`pending_promotion_fm_restart` rejects the original operator's first
two-voter status write after Primary loss. Both survivors must have
completed the native swap while the parent still names the failed Primary.
The driver checks the original loss, old endpoint and disabled Service,
then requires the successor to commit the nominated Primary and removal
epoch before replacement. The host compares the promoted endpoint, both
progress samples and `GetLSN` counts across restart and repair. A second
Primary crash must promote the rebuilt member and preserve writes.

`redirected_promotion_fm_restart` first forces [unequal progress](#unequal-progress-at-getlsn).
After the committed redirect to C and its completed swap, either reject
the original owner's two-voter write at `0x3_0000_0004` or let it commit
and withhold Pod deletion. Restart the operator with the failed Primary
still bound. Require unchanged survivor processes, election samples,
`GetLSN` counts and Primary callback counts. C must be committed before
cleanup and admission at `0x3_0000_0005`. B catches up and becomes
Primary after C's host exits.

## Logical FM recovery

`pending_launch_fm_restart` blocks publication of A.2's ConfigMap or the
release of A.3 after its ConfigMap is immutable. The two survivors must
recover before the bound Node bootstraps under the new FM. Require the
same binding, one build, admission and subsequent promotion.

`peer_connection_fm_restart` holds the second voter's peer listener while
A.2 or A.3 connects to the first voter. Release it on local FM loss,
before waiting for the new owner. Require the same binding, both voter processes, one
build and subsequent promotion.

`replacement_bootstrap_fm_restart` holds A.2's NodeUp before acknowledgment
or A.3's final empty ReplicaUp before acceptance. Both survivors must have
two peer links before FM loss. The replacement must register under the
new owner on its existing binding, build once and later take over as Primary.

`lost_replica_up_reply_fm_restart` holds the final empty ReplicaUp reply
**after** its status commit on A.2 or A.3. Both voters must stay live and
the same replacement must register and build once without restoring the
cleared checkpoint.

`first_build_fm_restart` holds the first repair `AddReplica` before
dispatch, after A.2 has connected to both voters and bootstrapped with
an empty RA. Under both the original and promoted Primary, require one
new build callback, one written reply, no supersession and admission of
that same bound replacement before a subsequent failover.

Use the isolated cluster above and run:

```sh
cargo test --locked -p kuberic-kind-tests --test kind logical_fm_ -- --ignored --test-threads=2
```

These journeys use ordinary KubericSets. The same
operator restart flags, Pod termination proof, parent decisions and routing
checks apply. For held results the host kills the operator **before**
releasing the original callback, rather than stopping it with its socket
open. Require the logical owner to supersede exactly one matching result
at the Primary and none on the other Nodes. Copy is released separately
while disconnected and while negotiating the successor, with both
generations still at one. Compare the application's `build_replica` count
before and after takeover. A separate drained-build journey expects no
supersession. Hold the final callback during removal, promotion and
admission, and the replacement's role callback during activation. For
admission and activation repeat under both the original and promoted Primary.

The `logical_fm_finishes_activation` tests delay one real generation-one
`Activate` retry without pausing its peer link. Require another `Activate`
to reach the RA while the retry is held. Deliver the held frame just after the
replacement's inventory vote with the original Primary, or after LFUM
upload but before consumption confirmation with the promoted Primary.
Both cases require the retry to drain without a new activation, election
or copy, then exercise another failover and teardown.

### Logical promotion recovery

```sh
cargo test --locked -p kuberic-kind-tests --test kind logical_promotion_ -- --ignored --test-threads=2
cargo test --locked -p kuberic-kind-tests --test kind redirected_swap_ -- --ignored --test-threads=2
```

Crash the original Primary, then restart the operator with the surviving
Secondary's `GetLSNReply`, `DeactivateReply` or `ActivateReply` held before
send, or the candidate's role callback, catch-up installation or quorum
wait held inside the application. The original loss and failed Pod stay
committed, and the client Service stays disabled. Probe the candidate
directly: no listener at election or role change, neither reads nor writes
during catch-up, and read-only access during deactivation and activation.

Release only when both survivors are negotiating with generation one still
in effect. A held peer reply must retain its action ID, operation and
destination. During the election cut, wait for another `GetLSN` delivery.
Only a generation-one request matching the RA's retained query, source and
successful reply counts as a retry. Require unchanged counts of distinct
queries, the same survivor processes, replica identities and replication
endpoints, the original election progress, one superseded promotion result
and a separately admitted replacement.
The driver checks acknowledged data and subsequent writes through another
Primary loss and verifies normal teardown.

`redirected_swap_` repeats the six interruptions after [unequal progress](#unequal-progress-at-getlsn)
redirects the promotion from B to C. Confirm the redirect at `0x3_0000_0004`
before dispatch. Hold peer replies on B, but role and catch-up callbacks
on C. Probe C's actual listener, not the rejected candidate's. Require C's
original GetLSN results (local 1, remote 0), one Primary callback on C and
none on B through admission. A seventh case interrupts C's final configuration
callback and finishes it after disconnect. The successor must replay the
held result before committing the two voters. After B catches up, kill C's
host and require B to lead and accept another write.

## Restart during the admission status commit

`admission_fm_restart` uses a temporary `ValidatingAdmissionPolicy` and
binding restricted to the test namespace and sample set. They reject the
first operator's final repair status update, not its `admitRepair` intent
or the next owner's writes. The host waits for the rejection before killing
the operator. The driver requires unchanged bindings and two-member
authority with the original intent until the successor commits the exact
target. The host compares all three processes, roles, endpoints and epochs
across restart. The rebuilt member must then survive another Primary crash,
become Primary and serve further writes. The host removes the policy and
binding after the scenario.

## What is exercised

The host runs the generated operator Deployment and sends one serialized
`Scenario` to the driver Job. Scenarios control the fault and its timing,
not the lifetime of the workload. All KubericSets use the same logical
Node, pair replacement, and versioned authority protocol.

The driver requests a set and exercises the application through the client
Service. Only the host injects process failures. For planned switchovers
the driver may also patch the target Primary in status. After each fault,
compare the failed binding and its replacement, require unchanged survivors,
and check the routing selector and native membership. A later handoff to
the replacement must preserve acknowledged writes and reject the old writer.

The staggered shutdown case drives the reconciler inside its Job so it can
pause between Pod deletions. The remaining cases use the deployed operator.
Teardown must collect physical cleanup receipts and remove owned resources
before releasing the parent finalizer.
