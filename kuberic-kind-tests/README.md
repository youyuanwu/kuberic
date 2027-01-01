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
are deleted. The [replacement loss](#replacement-loss-during-copy),
[late removal](#restart-during-the-final-secondary-removal-callback),
[active-copy](#restart-during-active-copy),
[promotion peer exchanges](#restart-during-promotion-peer-exchanges),
[role change](#restart-during-primary-role-change),
[promotion catch-up](#restart-during-promotion-catch-up),
[late promotion](#restart-during-the-final-promotion-callback) and
[late admission](#restart-during-the-final-admission-callback) refusal tests
retain their blocked sets until the owned cluster is deleted.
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

The test explicitly enables the experimental operator flag and the set's
`disposablePairs` field. It checks scoped Node credentials, kills the Primary
application, waits for replacement and full native membership, then kills
the next Primary's RA host. Each cycle requires a different Pod UID,
ConfigMap UID and IP, unchanged survivors and operator, and preserved reads
and continuing writes through the client ClusterIP. The rebuilt replica
becomes Primary on the second cycle. Final cleanup is matched to the last
cohort, not the original Pod names. Only the host injects faults; the driver
has no workload mutation privileges.

## Replacement loss during copy

Run `replacement_loss_during_copy` to select both configured and logical
FM profiles. Each journey crashes a Secondary application, then
holds the original Primary's copy stream for the newly bound Idle. With
the build still pending, the host kills that Idle's RA host. Release the
copy stream after FM disconnect unless it was already cancelled, then
check both survivors beyond the eight-second callback deadline. The
operator stays up. The parent must enter `Blocked`, disable the
client Service and retain the same two voters, removal epoch, retirement
record and replacement binding without accepting `admitRepair`.

The host compares `status.failedReplacement` with the terminated container,
supervisor PIDs, removal epoch and original Idle binding after the callback
deadline. The failed Pod, its finalizer and its mounted ConfigMap must be
retained. This is a refusal, not a second repair or a normal
teardown. The owned cluster's deletion removes the blocked namespace.

## Retry a failed Idle

Run `retry_failed_idle` to exercise the opt-in with the original Primary
and after Primary failover. Each test starts with a fresh logical set
using `retryFailedIdle: true`. Kill the first replacement during provider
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

Only these journeys enable the additional experimental healthy restart flag.
After an acknowledged write the host verifies the sole operator's executable
and kills its process. The Deployment container restarts in the same Pod.
The driver requires a new holder, FM instance and control generation, with
the pre-restart membership, Primary, replica epoch and endpoint unchanged.
The host checks all three Node sessions, application PIDs and runtime roots,
including completion of the new generation uploads. The driver reads and
writes through the Service and verifies final cleanup. The host requires
exactly one operator restart. `healthy_fm_restart` restarts before both
fault cycles. The two repaired cases first crash a Primary or Secondary
application and wait for a replacement at a new IP. They restart the
operator, then crash the current Primary's RA host and require a second
repair. In the Secondary case the rebuilt member must become Primary.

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

## Restart during the Secondary removal status commit

`pending_removal_fm_restart` leaves Pod deletion enabled. A scoped admission
policy rejects the original operator's two-voter status write. The host
waits for that rejection and checks the native removal epoch on both
survivors before killing the operator. The driver requires the original
three-voter loss intent until the successor commits the two voters with
the same retained predecessor and no replacement. Normal repair must then
preserve the Primary endpoint and writes, and the rebuilt member must
take over after a subsequent Primary crash.

## Configuration reply written before FM exit

The `lost_removal_reply_fm_restart`, `lost_promotion_reply_fm_restart`,
`lost_admission_reply_fm_restart` and `lost_promoted_admission_reply_fm_restart`
cases hold the final current-configuration callback at `End`. The host
stops the operator, checks that it is stopped, then releases the callback
with generation one's socket still connected. Before killing the operator,
require native completion at the same epoch, a new `DoReconfigurationReply`
write and no outstanding work. The old FM cannot process the result.
No admission policy rejects a status write in these cases.

The successor must replay the retained configuration exactly once on the
Primary and commit the accepted intent. Compare survivor processes, endpoints
and `GetLSN` counts across restart. A promoted Primary must retain its original
election progress. Neither admission case may repeat build or activation.
After removal or promotion the normal repair must still replace the failed
pair. All four cases exercise another Primary loss, writes and teardown.

```sh
cargo test --locked -p kuberic-kind-tests --test kind lost_ -- --ignored --test-threads=2
```

## Offline reply checks

The active-copy, late-removal, late-promotion and both late-admission
journeys require one exact collected result on the original Primary session
after the callback returns, with no in-flight or uncertain write. When both
receipt counts have stayed zero, require the [offline reply observation](../docs/replica-manager/validation.md#reply-retirement-review)
with the kind, old FM instance and generation, replica epoch and operation.
When receipts are buffered behind that head or `offline_reply_suppressed`
records a previous backlog for it, require the observation to be absent;
the typed result and refusal checks still apply. No other Node may
report one. The unfinished Primary role change is the
negative control: no successful result exists even after callback release.
All of these journeys still require refusal, not a new delivery.

## Restart during the final Secondary removal callback

`late_removal_fm_restart` holds the original Primary's current-configuration
update at `End` after the surviving Secondary has acknowledged activation.
Unlike the status-commit case, neither status writes nor Pod deletion are
restricted. Kill the operator before the native reply. Verify direct writes
at the two-voter epoch while the callback is held and after recovery blocks.
The surviving Secondary must apply both writes. Neither survivor may advance
generation without a ready Primary.

The Primary completes with one matching successful reply still queued on
generation one. Require disabled routing, the original three-voter parent
and accepted loss, the failed Pod and ConfigMap with their original UIDs,
and no replacement, new election or repeated activation.

## Restart during the promotion status commit

`pending_promotion_fm_restart` rejects the original operator's first
two-voter status write after Primary loss. Both survivors must have
completed the native swap while the parent still names the failed Primary.
The driver checks the original loss, old endpoint and disabled Service,
then requires the successor to commit the nominated Primary and removal
epoch before replacement. The host compares the promoted endpoint, both
progress samples and `GetLSN` counts across restart and repair. A second
Primary crash must promote the rebuilt member and preserve writes.

## Restart during promotion peer exchanges

The following three sections describe the configured-link refusal controls.
For the same interruption points with `spec.logicalFm: true`, see
[logical promotion recovery](#logical-promotion-recovery).

`peer_election_fm_restart` holds the surviving Secondary's `GetLSNReply`.
The candidate has only its own progress sample, so its Primary role in
the RA does not imply an elected winner. Require a refused connection
to its Pod, not a timeout. `peer_deactivation_fm_restart` holds
`DeactivateReply` after both samples and catch-up. The candidate is at
`Deactivate` and the survivor at `Deactivated`. A direct read must return
the acknowledged value, but a write must fail.

`peer_activation_fm_restart` holds the surviving Secondary's `ActivateReply`.
The Secondary has completed the swap locally, but the candidate is still at
`Activate` with no activation acknowledgement. Require the same read-only
access as at `Deactivate`, not the write access of a finished promotion.
This is not activation of a freshly built Idle during repair admission.

The KinD image enables the Node's off-by-default `kind-faults` feature.
The host arms a temporary file in the surviving Node's run directory
before crashing the Primary. It delays the selected offer before the
controlled owner starts a send; neither process nor lease renewal is
paused. After the original FM disconnects, remove the gate and require
the same action ID, operation and peer destination to remain pending.
All three cases retain the original voters, accepted loss and failed Pod with
the Service disabled. The gate is not a recovery record or a production
Node option.

```sh
cargo test --locked -p kuberic-kind-tests --test kind peer_ -- --ignored --test-threads=2
```

## Restart during Primary role change

`active_promotion_fm_restart` enables pending-promotion recovery without
rejecting any status writes. Before crashing the Primary, the host arms
the original candidate's application role barrier. The RA already reports
Primary at `Catchup`. The host restarts the operator there and releases
the callback only after the original FM disconnects and the successor
enters `Recovering` with client routing disabled.

Both survivors must remain at generation one. Check the retained election
progress, process identities and counts of `GetLSN`, `Activate` and
`AddReplica` submissions. Require `Blocked` with the missing candidate
identified, the three original voters, pending loss and failed Pod still
retained. Once the candidate reaches `Deactivate`, a direct Pod read must
return the acknowledged value with `write=ReconfigurationPending`. A
direct write must return `ERR NotPrimary` and leave the next read unchanged.
Do not remove finalizers to simulate successful teardown.

## Restart during promotion catch-up

`catchup_install_fm_restart` holds the candidate's replicator just before
installing its catch-up configuration. `catchup_quorum_fm_restart` lets
installation finish and holds the subsequent wait for write quorum.
Both callbacks are inside the RA's `Catchup` stage, after the application
has opened its Primary listener. Neither is a completed promotion.

The driver probes that listener directly while the callback is held.
Both reads and writes must return `ERR NotPrimary`. Release only after
the original FM disconnects and the candidate refuses handover. At
`Deactivate` the last acknowledged value must be readable, but a write
must still fail. Check the original election progress, survivor processes,
failed Pod and pending loss as in the Primary role-change case.

```sh
cargo test --locked -p kuberic-kind-tests --test kind catchup_ -- --ignored --test-threads=2
```

## Restart during the final promotion callback

`late_promotion_fm_restart` holds the candidate's actual current-configuration
update at `End`. The other survivor must have completed activation, and the
candidate must have received its acknowledgement. After takeover starts,
the candidate still permits direct reads but must reject a write while the
callback is held.

After release, require both native swaps to be `Complete`, one matching
successful `DoReconfigurationReply` queued at the generation-one candidate,
and generation one on the Secondary. Check that `Blocked` retains the
original loss and failed Pod with routing disabled. A direct write to the
new Primary must now commit, read back and reach the surviving Secondary.
This qualifies a **control-plane refusal with a live writer**, not recovery.

## Logical FM recovery

Use the isolated cluster above and run:

```sh
cargo test --locked -p kuberic-kind-tests --test kind logical_fm_ -- --ignored --test-threads=2
```

These journeys set `spec.logicalFm` on fresh disposable pairs. The same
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

The configured-link refusal journeys below remain separate negative controls.

### Logical promotion recovery

```sh
cargo test --locked -p kuberic-kind-tests --test kind logical_promotion_ -- --ignored --test-threads=2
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

## Restart during active copy

`active_copy_fm_restart` uses the build-restart flag but expects a safe
refusal. The host holds the sample Primary's copy-state stream, crashes a
Secondary and waits for the new Idle's actual build. It kills the operator
and releases the stream only after the original FM disconnects and the
successor withdraws routing. The original copy must finish with exactly one
unsent reply. The host compares process identities, roles, epochs and
`AddReplica` submission counts, and checks that the missing Primary prevents
both the Idle and surviving Secondary from advancing generation.

This journey waits for the recovery deadline. The driver requires `Blocked`
with the missing Primary identified and the original two-member authority
intact. It does not remove finalizers or claim normal teardown. Run
`just delete-kind-cluster` after qualification to dispose of the namespace
and its processes.

## Restart after build completion

`lost_build_reply_fm_restart` holds the original Primary's copy stream
after Secondary loss. The host stops the operator process and verifies
its stopped state before releasing copy. With the old socket still open,
the Primary must finish the build, write one `AddReplicaReply` and drain.
The host re-arms the copy barrier, then kills the stopped operator. The
successor must replay the request and admit the same Idle without touching
the barrier. No admission policy or change to the operator is needed.

`build_fm_restart` rejects only the original operator's `admitRepair`
status write with a temporary policy scoped to the sample set. The host
waits for that rejection, proving the old FM received the native build
reply, then kills the operator. The new FM has no copy of that reply.
The host checks the same processes, endpoints and replica identities
before and after restart, with just one epoch increment and the bound
Idle becoming Secondary. The driver verifies promotion and further writes
after another Primary crash. This does not simulate loss during active copy
or a reply still queued at the Node. Both restart cases require exactly
one additional `AddReplica` submission and one additional completed reply
write on the Primary, with no build traffic on either other Node.

## Restart during Secondary activation

`activation_fm_restart` holds the Primary's copy-state stream just long
enough to arm the new Idle's `local-secondary-role` barrier. After copy
finishes, the host requires `admitRepair`, a held application callback
with matching Node status, one acknowledgement at the quiescent Primary
and a completed surviving Secondary.
It kills the operator, waits for the Primary's successor connection and
disabled client routing, verifies generation one, then releases the callback.

`early_activation_fm_restart` releases the callback after the disconnected
Primary drains, while it still has generation one. It requires the Primary
to transfer the delayed reply into fube's hold before dialing the successor.

`promoted_activation_fm_restart` arms the first candidate's copy-state
barrier before crashing the original Primary. After promotion it holds
the replacement's role callback as above. The host requires the same
promoted endpoint, completed swap and election progress across restart.

All three journeys require the same three processes, one accepted FM activation
replay on the Primary and no new `GetLSN` or `AddReplica` submissions.
Only the replacement may receive another `Activate`, and it must receive
one in the successor generation. The native retry timer can produce more
than one peer delivery. The Primary must finish with both acknowledgements
at the original admission epoch. The driver verifies promotion of the
replacement after the next Primary crash, data continuity, writes and teardown.

## Restart during the final admission callback

`late_admission_fm_restart` and `promoted_late_admission_fm_restart`
interrupt the original and promoted Primary respectively. Hold copy until
the replacement is bound, then arm the Primary's current-configuration
barrier and release copy. Kill the operator only at `End` with both
activation acknowledgements and two completed Secondaries.

Require direct writes to commit both while the callback is held and
after recovery blocks. Check the applied LSN for **both** the original
Secondary and bound replacement. All three Nodes stay on generation
one. One matching `DoReconfigurationReply` remains queued on the original
Primary session. The disabled Service, two-voter parent, `admitRepair`
and bindings must survive without another build, activation or election.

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

The host test process prepares and observes the isolated cluster. Ordinary
bootstrap, early-deletion and application-crash journeys install the generated namespace-scoped
operator Deployment/RBAC. Their Job only creates/deletes KubericSets, sends
application requests and observes results; its Role cannot mutate workload
resources or parent status, except for the switchover scenario's explicit
`kubericsets/status` patch permission. The operator owns reconciliation and native FM
listeners. The deployed driver checks the committed discovery Service UID/IP,
its selectorless routing and the owner-tagged EndpointSlice's distinct concrete
listener, and requires discovery resources absent after parent finalization.
For admitted bootstrap it also checks the client Service's writer
holder/instance/generation and native-completed publication epoch.
The host independently matches its final native-join/cleanup events
to the exact cohort observed by the driver.

The deterministic staggered-shutdown journey instead runs the library
`Reconciler` and original reconciler-controlled `ProcessFm` inside its Job, so it can pause
effects at a precise teardown boundary without production scheduling hooks.
Workload Pods run
Kuberic's own Node host over fube libraries and the `hosting-local-app` stateful/data-replicator package.
Original Node/RA and replica links use concrete Pod IPs, not translated host
ports. Node-to-FM discovery uses the owned stable ClusterIP Service and
owner-fenced EndpointSlice to the operator's separately bound Pod-IP listener.
Application traffic uses the primary ClusterIP Service.
The archived control-plane/worker layout is retained; the shorter kubelet sync
period keeps initial ConfigMap projection skew within the runner startup budget.

The `node-authority` journey checks the standard access path. Each original Node must
report a checked API observation while alive. A read-only probe inside each Pod
uses its actual projected credentials to get/list/watch only the named parent
and verifies denial of another parent, dry-run status writes, child reads and
Lease access. The ordinary driver still cannot mutate workload resources.
The journey performs the sample write/read and normal teardown; the host checks
that owned ServiceAccount/Role/RoleBinding objects disappear as well. This does
not qualify FM reconnect, takeover or operator restart.

The healthy journey checks native final-configuration publication, exact primary
selection, a quorum-acknowledged write and readback through the Service, then
controller-owned deletion. The early-deletion journey requests deletion after
the original cohort is frozen but before bootstrap completes,
requires client routing to remain disabled, finishes the accepted bootstrap and
reuses the same teardown.

The staggered-shutdown journey also checks application write/read, then pauses
reconciliation after the first original Pod deletion. It requires that node's
validated physical-cleanup receipt while the other original Pods remain running
with their exact UIDs and no deletion requests. Only then does reconciliation
resume and delete the remaining Pods. This proves an original node can finish
before the others receive kubelet termination, rather than relying on signal
timing or simultaneous shutdown.

The application-crash journey first writes and waits for the original peers to
apply. The host then validates the accepted cohort and exact Primary Pod UID,
and executes a test-only fault injector in that Pod. The injector verifies its
downward-API identity, frozen configuration and original application PID before
SIGKILL; it does not signal the Node or supervisor. Driver RBAC remains read-only
for workload resources. The driver requires a changed native-completed Primary,
updated Service selection, preserved data and continuing writes, with every
original Pod UID and container lifetime unchanged. The host checks that the
original operator Pod did not restart and correlates final native/physical
cleanup with the same cohort and promoted Primary.

The journey now restores the failed original Node, then crashes the new Primary
and verifies another failover/restoration with a distinct acknowledged write.
At each restoration boundary the host inspects every UID-validated live runner,
requires native full membership and fresh replica IDs/instances, and checks the
retired application's actual reaping/group/root evidence. Forced predecessor
cleanup remains observable but is not a veto once all physical cleanup succeeds.
Test-only host ConfigMap acknowledgements gate the next fault; they are not
operator cleanup authority or a production shutdown barrier.

The Secondary application-crash journey faults each original Secondary in turn,
retains the same Primary endpoint and Service Pod UID selector, verifies
acknowledged data and continuing writes, and requires fresh replica identities
and native full membership before the next fault. Host inspection gates progress
with the same test-only acknowledgement; ordinary driver workload RBAC remains
read-only.

The planned-switchover journey optimistically patches `status.targetPrimaryNodeId`
to an original Secondary, without changing spec, Pods or node configurations.
It waits for the operator's native-completed Primary and exact original Pod UID
selector, verifies acknowledged data and continued writes through the ClusterIP,
and verifies that a direct write to the old Primary is rejected as `NotPrimary`.
Every original Pod UID/container lifetime is retained. The host correlates
final native deletion and positive cleanup with that same cohort and new
Primary. It performs repeated/reverse handoffs with a distinct acknowledged
write after each operation, then crashes the admitted Primary and a later
former-Primary Secondary after completed handoffs. The host positively verifies
same-Pod fresh replica restoration and predecessor cleanup before each later
handoff to the rebuilt member. Completed epoch receipts must advance, passive
targets must follow native failover without automatic failback, and final
native/physical cleanup must reflect the last admitted Primary. Failure during
an unfinished handoff or repair remains outside this deployed journey.

The copy-held Secondary repair variant uses a separate qualification package:
a startup wrapper enables the sample's existing copy barrier before the fresh
host opens, then execs the unchanged sample binary. The host matches exact
cohort/Pod UIDs, verifies the actual unacknowledged-copy marker, fresh Idle role,
incomplete native configuration and `restoring` status with unchanged Primary
routing. Only then does it release copy and require full native restoration.
The control marker is test-owned scheduling, not FM admission authority; the
ordinary application package, driver RBAC and production operator are unchanged.

The fixture derives from the operator runtime image and installs its shared
owned-node supervisor at `/opt/fube/fube-node`, with the
Kuberic-owned host at `/opt/kuberic/kuberic-node-host`. The wrapper owns the actual node child,
forwards kubelet SIGTERM, checks successful exit, reaping, no surviving original
application PID, final runner cleanup and resource joins, and rejects forced
cleanup. It writes that exact deployment/node/Pod-UID report to the container
termination message. The operator's `operator.kuberic.io/cleanup-report` Pod finalizer retains the message until the
backend validates and caches it and the reconciler commits its compact receipt;
only a subsequent UID/resourceVersion-fenced effect releases that finalizer.
Missing reports, replacement UIDs, killed containers or incomplete cleanup
fail explicitly. Pod absence and native deletion replies never fabricate receipts.
Each wrapper forwards kubelet SIGTERM immediately to its own original runner;
there is no cross-node shutdown barrier. The pinned fube runner keeps lost-peer
control uncertainty separate from successful owned local shutdown. Neither
successful local cleanup nor connection loss substitutes for native deletion.
The lifecycle owner separately requires native deletion and FM joining; the
driver and host independently check that owned resources disappeared.

This is qualification of the experimental operator, not production readiness.
Paused former-owner/child-CAS races are exercised against the mock API;
deployed journeys do not claim native owner takeover or cross-session recovery.
Versioned C/T/repair authority and compact receipts are persisted, but original
native descriptions, full evidence and execution ownership still require the
lifecycle owner's process. The retained authority
does not add Node/Pod-loss failover, persistence, reconnect, restart adoption or upgrades.
Control traffic remains unauthenticated and unencrypted; use only the isolated,
trusted test cluster.
