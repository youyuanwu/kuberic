# Experimental namespace operator

`kuberic-operator` deploys the current fube-backed reconciler. It watches
KubericSets and their Pods, ConfigMaps, Services and EndpointSlices in one namespace, and
uses targeted native callbacks to wake the existing reconciliation queue and
periodic requeues for deadlines. The callback path enables `kube-runtime`'s
experimental `unstable-runtime-reconcile-on` feature. Each KubericSet UID has its own original in-memory
FM/process admission and a reserved concrete Pod-IP listener. Name reuse cannot
reuse another UID's authority.

## Disposable pairs

The [sample KubericSet](examples/kubericset.json) and generated Deployment
use disposable RA/application pairs and logical FM routing without extra
flags. Create a fresh set with the current CRD. The operator records
version 3 authority in status; it does not migrate older allocations.

The operator must have seen the exact Pod UID and container ID running
before it can accept an abnormal termination. It requires a private PID
namespace, a single non-restarting Node container, matching kubelet exit
evidence and an incarnation-bound supervisor crash report. A missing Pod,
EOF, signal request or timeout does not suffice. The normal teardown report
is not used as a crash receipt.

After survivor removal, the replacement Pod keeps its slot name but gets
a new UID and may have a different IP. Its immutable ConfigMap gets a
new UID and an incarnation-specific name (for example, `sample-node-1-i2`)
so kubelet cannot project the predecessor's cached `node.json`. Nodes
watch and directly read their named parent to validate assignment changes;
the replacement registers empty and joins through native copy and admission.
See the [authority protocol](../docs/replica-manager/authority.md). This
does not cover machine loss, partitions or simultaneous crashes.

## Logical FM routing

All Pods, including replacements, use `LogicalNode`. Logical routing
does not enable FM takeover by itself. For takeover, enable the healthy
restart flag and the applicable repair restart flag below.

If the first repair Idle exits before admission, the original live
operator can allocate one more fresh pair automatically. The operator
withdraws routing until the new Idle has copied and joined the voters.
It needs both a verified container exit and the Primary's successful
[`RemoveReplicaReply`](../docs/replica-manager/failed-idle-retirement.md).
It cannot adopt a blocked set, undo an accepted admission, or retry a
second failed Idle.

Fube owns the FM connection and keeps eligible peer work running while
the operator is absent. Before changing generation, the successor waits
for every required Node's [inventory readiness](../docs/replica-manager/fm-handover.md#recovery-barrier).
After LFUM confirmation, a completed, unsent result normally requires an
applied exact retry with a matching result. For a [dead repair Idle](../docs/replica-manager/failed-idle-retirement.md#unsent-add-reply),
the successor must remove it instead of replaying Add.
A missing peer requires a verified, committed loss and the exact
closed predecessor binding. A failed write, missing participant or expired
grant never authorizes replay or a new assignment.

`logical_route` reports the current route phase. `logical_replays` counts
successful held-result supersessions, not writes or FM acceptance. All
pending work is volatile. A Pod that exits still needs a fresh replacement.

## Healthy FM restart

`--experimental-healthy-fm-restart` is off by default. Use one operator
replica. The qualified case is **one abrupt
operator process exit** after initial admission or one or more completed
pair repairs, with all three current Pods running, no requested role change,
no outstanding repair and no deletion. This includes a committed A.3
admission after a failed Idle, not a restart during its retirement or retry.

The successor claims the next FM instance and generation by parent status
CAS. It disables routing, fences the existing children, redirects the owned
FM EndpointSlice and negotiates with the live RAs. No Pod is reopened.
Only matching inventories from all three and the Primary's exact admission
replay permit publication. This preserves the replication epoch; later
ordinary pair failures still use native failover and cold rebuild.

This is not HA leader election, a rolling upgrade, repeated restart, or
recovery during a configuration change. See the [recovery cut](../docs/replica-manager/reconfiguration.md#healthy-admitted-membership)
and [KinD journey](../kuberic-kind-tests/README.md#healthy-fm-restart).

## Restart after pair removal

Two independent flags extend `--experimental-healthy-fm-restart`.
Each requires that flag, a fresh set and the current generated CRD:

- `--experimental-removed-secondary-restart` covers the first completed
  Secondary removal with the original Primary still serving the quorum.
- `--experimental-removed-primary-restart` covers the first completed
  Primary failover to the original candidate or the other survivor after
  one committed redirect. It does not resume an interrupted election.

In either case, the two-member configuration must already be committed
and the old binding must still identify the removed voter. The operator
rechecks kubelet and supervisor evidence before committing
`pairRetirement.cleanupStarted`.
Without that checkpoint, takeover requires the original failed Pod and
ConfigMap. With it, the new owner can resume Pod finalization, ConfigMap
deletion or a vacated slot. Worker loss alone is not termination proof.

If the first replacement identity is already reserved, takeover requires
the staged Pod and empty ConfigMap. The FM preserves the reservation while
replaying the two-voter configuration. The Node cannot launch until its
Pod binding commits. A bound replacement uses the build or admission path instead.

Both surviving Nodes must report the same completed two-member configuration.
The current Primary must replay its exact native result before the controller
can resume cleanup or cold replacement.
See the [replay contract](../docs/replica-manager/reconfiguration.md#completed-pair-removal).

## Restart before the Secondary removal status commit

`--experimental-pending-removal-restart` requires healthy FM restart,
not the committed-removal flags. Use it when the original
Primary completed the first Secondary removal but the parent still records
three voters and the accepted loss. The loss must contain the original
container ID, supervisor PIDs and dropped replication endpoint. Older loss
records without these inputs cannot recover.

The successor keeps routing disabled and the failed Pod retained until
both survivors agree and the Primary replays the exact completed request.
Only the [two-voter status commit](../docs/replica-manager/reconfiguration.md#pending-secondary-removal)
permits retirement. This flag does not resume an in-progress removal or election.

If the last removal callback finishes after disconnect, the Primary may
hold one unsent result. The logical route can supersede it only after
an exact applied retry. A disabled Service does not revoke direct access.

## Restart before the promotion status commit

`--experimental-pending-promotion-restart` requires healthy FM restart.
It is independent of the Secondary and committed-removal
flags. The parent must still name the failed Primary, all three original
voters and the exact nominated candidate in the accepted loss. The retained
loss must include both old Primary endpoints and the original crash evidence.

If both survivors still have the original three-member configuration
and neither started the first election, the successor can dispatch the
accepted first nomination. It checks both inventories against the retained
loss before allowing native `GetLSN`.

For a [redirect awaiting dispatch](../docs/replica-manager/reconfiguration.md#undispatched-redirect),
the successor instead requires the first candidate's drained recommendation
and the selected Secondary's matching `GetLSN` exchange. It sends the
accepted request to the selected candidate, which runs a fresh election.

Otherwise the successor requires a [completed native promotion](../docs/replica-manager/reconfiguration.md#pending-primary-promotion)
with matching inventories, election progress and an exact replay from that
candidate. It accepts the first candidate or the other survivor after
one committed redirect at the next Primary epoch. It does not rerun the
completed election or infer an uncommitted redirect.
The failed Pod stays retained and routing stays disabled until the two-voter
configuration and new Primary commit together.

The original survivors can finish their
in-progress [promotion exchanges, role change and catch-up](../kuberic-kind-tests/README.md#logical-promotion-recovery)
while the new FM waits. This also applies after a committed redirect once
the second candidate has started its swap. The nominated candidate must
finish the original swap before either Node can upload inventory. A pending
callback or a queued peer reply is not a vote.

**`Blocked` does not mean the writer stopped.** An
[unfinished role change](../docs/replica-manager/reconfiguration.md#unfinished-primary-role-change)
can expose a direct Pod listener with reads granted and writes pending.
If the [final callback completes after disconnect](../docs/replica-manager/reconfiguration.md#late-promotion-with-an-unsent-reply),
the candidate can commit direct writes even though the Service is disabled
and the successor FM never received the result. Neither state authorizes
another election or replacement.

## Restart after copy, before admission

`--experimental-build-restart` requires `--experimental-healthy-fm-restart`.
Both voters and the bound replacement Pod must still be running. Neither
removal nor admission restart flags are needed.

While `pairRetirement.launchPending` is true, the replacement has not been
authorized to start NodeUp. The new FM can [recover the two voters](../docs/replica-manager/reconfiguration.md#bound-replacement-waiting-for-launch)
on either side of ConfigMap publication and release the same binding.
Launch release sets `pairRetirement.nodeUpPending`. A replacement still
connecting to the voters can finish those connections during recovery.
It must wait for `Restoring` before dialing the successor. If both peer links
are established but the FM connection fails before the final empty
ReplicaUp reply is authorized, the same process can [repeat registration](../docs/replica-manager/reconfiguration.md#interrupted-replacement-registration)
once under the successor. If the [final reply is lost after that checkpoint clears](../docs/replica-manager/reconfiguration.md#final-replicaup-reply-lost-after-commit),
the replacement must confirm it is still waiting for the reply and has
not created its RA. An attached Node uses logical handover instead.

Before the first `AddReplica`, the new FM can [start the build](../docs/replica-manager/reconfiguration.md#before-the-first-build)
if the replacement finished NodeUp, its RA is empty and the Primary has
no record of the new build. For A.3, the Primary must also retain A.2's
successful Open and completed removal.

After native copy, the same flag covers the first replacement or its bound
retry if the operator exited before committing `admitRepair`.

If the bound Idle exits before `admitRepair`, the build flag does not apply.
`status.failedReplacement` records a [verified physical exit](../docs/replica-manager/reconfiguration.md#replacement-loss-during-copy)
separately from `status.pairRetirement`. A disconnect alone leaves this field
absent. Neither a restart nor another allocation is authorized by the record.

For completed copy, the successor disables routing and checks all three inventories. The Primary
must retain the exact successful build and return the same `AddReplicaReply`.
Only then can normal repair commit the admission intent. For A.3, the
successor preserves the original voter loss and A.2's completed removal;
routing stays disabled until A.3 admission. An opened Idle or active copy
is insufficient; see
the [replay contract](../docs/replica-manager/reconfiguration.md#completed-build-before-admission).

If the operator exits **during** copy, the original build can finish with
its reply still queued on the disconnected Primary. A missing Primary connection at the recovery deadline
leaves the set `Blocked` and routing disabled. In the Primary's local
`status.json`, check `fm_instance`, `fm_quiescent` and `remote_builds`:
`result: 0` with `queued_replies: 1` means successful copy, not admission.
These diagnostics are not a recovery store.

## Restart during Idle retirement

Use `--experimental-idle-retirement-restart` with
`--experimental-healthy-fm-restart` and the current generated CRD. The
successor rechecks A.2's recorded physical exit and both live voters.
The Primary must prove one of three cases:

- **Removal not started:** retirement is committed with `idleRemoved: false`.
  The Primary reports the exact opened A.2 as Ready or still copying,
  has no removal record and has drained its FM route or holds one
  unsubmitted successful Add reply for A.2. The successor sends the
  first `RemoveReplica`, never another Add for A.2. If that only cancels copy, the FM retries
  within the recovery deadline. Cancellation never authorizes cleanup.
- **Removal pending:** after cancellation or RAP failure, the Primary
  reports [InDrop](../docs/replica-manager/failed-idle-retirement.md#pending-removal-at-takeover)
  with the original Open endpoint. The successor retries the exact
  Dropped/down FM request and requires successful RAP removal.
- **Removal completed:** the Primary verifies the original FM and RAP
  operations and the opened endpoint. The successor retries the frozen
  request, whether or not `idleRemoved: true` committed. An absent Idle
  [echoes that request](../docs/replica-manager/failed-idle-retirement.md#fube-r26)
  without another application removal. With `idleRemoved: false`, the
  Primary may hold [one unsent Dropped reply](../docs/replica-manager/failed-idle-retirement.md#unsent-removal-reply)
  instead of a drained route. Fube supersedes it only after the exact retry.

Only a matching successful reply in the new generation and a parent status
commit permit cleanup. Routing stays disabled through A.3 admission.

Before requesting Pod deletion, the operator rechecks the exact failed
container and commits `failedReplacement.cleanupStarted: true`. The same
flag then covers a terminating Pod, a remaining ConfigMap, or both objects
gone before the vacancy write. The successor verifies any remaining
resources and replays removal before resuming cleanup. Only a committed
`failedReplacement.vacated: true` allows A.3 allocation.

After vacancy, the successor can recover an empty slot, staged resources,
or an allocated but unbound A.3. It preserves any issued A.3 identity.
Once A.3 is bound, use the build or admission restart flag instead.

Uncertain delivery, a changed removal request or a missing Pod without a
committed cleanup checkpoint still blocks recovery.

## Restart before the admission status commit

`--experimental-admission-restart` requires `--experimental-healthy-fm-restart`. It does
not require either removed-role flag. Use it for one specific crash window:
the first replacement or its retry is bound, `admitRepair` is committed
and native admission finished, but the parent still lists two members.

The successor keeps the allocated replica and all three running Pods. It
requires three matching inventories at the target epoch and exact replay
by the Primary. Routing stays disabled during recovery until the reconciler
commits the three-member result. A running copy, an Idle replica or an
incomplete activation cannot satisfy [this contract](../docs/replica-manager/reconfiguration.md#completed-admission-with-pending-status).

If the operator exits during the [final admission callback](../docs/replica-manager/reconfiguration.md#late-admission-with-an-unsent-reply),
both Secondaries can reconnect while the Primary retains an unsent result.
`queued_configuration_replies` counts successful replies matching the
current native unit and replicas. Even with `Blocked` and a disabled
Service, the Primary may commit direct writes to the rebuilt replica.
Keep the binding and admission intent; do not retry with a fresh replica.

## Restart during Secondary activation

Use `--experimental-admission-restart` with healthy FM restart. This covers
the first replacement under either the original or a promoted Primary.
The parent must already have committed `admitRepair`. While the successor
waits, the Nodes finish the original role callback and peer exchange.
Only completed, consistent inventories qualify for replay. An intermediate
Primary configuration cannot stand in for a completed activation.
See the [activation protocol](../docs/replica-manager/reconfiguration.md#interrupted-secondary-activation).

## Native lifecycle

Before new client publication, the reconciler commits the native-completed
Primary and configuration epoch by KubericSet status CAS. This gate covers
bootstrap, handoff, application-loss reconfiguration and final repair
admission. Conflicts and lost replies reobserve; a stale routing plan cannot
skip a newer configuration's commit even when its selector is unchanged.
Pair replacement disables routing until the survivor configuration is confirmed.
The first allocation CAS initializes versioned `status.nativeAuthority` with
the original owner, empty membership and accepted bootstrap intent. Canonical
C includes exact completed replica IDs/instances; accepted T and repair lineage
retain the outstanding successor and predecessor-deletion evidence. The checked
`AuthorityView` rejects inconsistent combined records. Canonical Primary,
epoch and membership are not erased during reconfiguration, failure or teardown.

The native adapter retains immutable proposals and original correlated RPC
ownership. The reconciler commits changed authority and essential receipts
before granting native commands/ACKs, including loss, repair and individual Node
deletion. Unchanged exact retries do not cause redundant CAS writes. Owner
changes fence old-backend native/failure effects; they do not negotiate takeover.
Standalone FM execution uses local acceptance of the same shared policy.

Original mutable children carry `operator.kuberic.io/writer-holder`,
`writer-instance` and `writer-generation` annotations. Client Services also
carry `publication-epoch`, updated from committed C even when the same Primary
selector remains valid. Normal effects and `Blocked` reject different/newer
child writers or publication newer than the observed parent.

An explicit `FenceProjection` plan can CAS only an exact original child's
writer metadata to its committed newer holder, preserving selectors, immutable
configuration and foreign finalizers. This does not claim ownership or admit a
native session. Already queued old-version writes conflict after that child's
barrier; before the barrier, old projections can remain visible. These are
per-child barriers, not an atomic transaction across Kubernetes objects.

The backend pins the first observed owner per KubericSet UID across reconciler
facade recreation. That local effect-rights pin is not recovery authority.
An unadmitted replacement may still withdraw routing diagnostically under its
initial observed scope, but cannot borrow a later holder or newer child
publication. Only the explicit restart gates above allow a new owner claim.

Each fresh allocation provisions an owned selectorless `<name>-fm` IPv4
ClusterIP Service on TCP port 19000. Its UID/address pair is initially absent
and is committed together before the FM EndpointSlice or any original Node
configuration is published. Bound Service loss/replacement blocks; it does not
allocate a replacement endpoint. The original FM identity and peer topology
remain unchanged.

The EndpointSlice points at the reserved concrete operator listener and carries
the committed Service UID and holder/instance/generation. Reconciliation checks
that exact projection and rejects additional unowned slices. Stale parent/child
revisions cannot publish or withdraw another owner's projection. Discovery
remains until native deletion, positive physical cleanup and FM joining complete,
and is explicitly deleted before the parent finalizer is released.

The native library and `ProcessFm::with_listener` accept an explicit
`ListenerBinding::Forwarded` with a reserved local socket and the exact immutable
advertised address. Direct bindings still require address equality; forwarding
must preserve original Node source IPs/native bytes and does not relax native
identity checks. Production uses `ProcessFm::with_discovery_listener_owner`
to pair the separately reserved Pod-IP socket with the committed Service
advertisement. Stable discovery does not enable native restart or takeover.

The crate's reusable library exports `KubericSet`, `evaluate`, `Reconciler`,
native FM ownership and cleanup contracts. Planning, reconciliation, runtime
and supervision remain separate modules. Its binaries are `kuberic-operator`
for the watch/requeue loop and `kuberic-node` for owned-node supervision.
The separate `kuberic-node` crate supplies the `kuberic-node-host` executable.
Deterministic tests call the library without starting the operator runtime.

This is not a production-ready or highly available operator. Install only one
instance per namespace. The generated Deployment has one replica and uses
`Recreate`, not rolling replacement or leader failover. Control traffic remains
unauthenticated and unencrypted; use a trusted isolated network that permits
FM discovery Service traffic and traffic between workload and operator Pod IPs,
including dynamically allocated backend FM TCP ports.

## Build and install

Requires Linux, Docker, the repository toolchain and initialized submodules.
Build native Linux binaries compatible with Debian trixie:

```sh
git submodule update --init --recursive
cargo build --locked -p kuberic-operator -p kuberic-node --bins
mkdir -p target/operator-image
cp target/debug/kuberic-operator target/debug/kuberic-node \
  target/debug/kuberic-node-host target/operator-image/
docker build -f kuberic-operator/deploy/Dockerfile \
  -t REGISTRY/kuberic-operator:TAG target/operator-image
docker push REGISTRY/kuberic-operator:TAG
```

The runtime image contains the operator, `kuberic-node` owned-child supervisor,
and Kuberic's own native Node host. It does not contain an application package. Build a
workload image derived from it that installs your package at the KubericSet's
`spec.packagePath`. The sample used by KinD is assembled automatically by
`just kind-test`.

Choose an existing namespace and explicit Kubernetes context:

```sh
cargo run --locked -p kuberic-operator --bin kuberic-operator -- crd \
  | kubectl --context CONTEXT apply --server-side -f -
cargo run --locked -p kuberic-operator --bin kuberic-operator -- manifests \
  --namespace NAMESPACE --image REGISTRY/kuberic-operator:TAG \
  | kubectl --context CONTEXT apply --server-side -f -
```

The generated installation contains a ServiceAccount, namespace Role and
RoleBinding, and Deployment. CRD installation is a separate administrator
operation; the operator has no cluster-wide RBAC. Set the example KubericSet's
namespace and workload image before applying it. Pods receive their own UID
from the downward API and run the Node-side authority consumer. Following CNPG,
the operator creates a per-set `<name>-node-reader` ServiceAccount, Role and
RoleBinding before Pods.
The Role permits only `get/list/watch` on that named KubericSet. It grants no
status, child-resource or Lease access. Pods keep automatic token mounting
disabled and explicitly project a rotating token, cluster CA and namespace
into the standard service-account directory. The access objects use the
existing parent ownership/writer CAS barriers and are removed only after
positive original-Node cleanup. There is no optional or legacy token-free path.

`run` reads `POD_NAMESPACE` and `POD_IP` from the generated Deployment. Its
flags also expose the namespace, advertised IPv4 address, node control port,
teardown budget and requeue interval. The image is not published by this
repository.

## Cleanup evidence

The production-path `kuberic-node` supervisor, installed as
`/opt/fube/fube-node`, owns `/opt/kuberic/kuberic-node-host`. It validates its
downward-API Pod UID against the immutable runner configuration, forwards
SIGTERM immediately to the owned PID, and writes a bounded termination
message only after successful node exit, application reaping, owned group
cleanup and native resource/channel joins. Forced or failed cleanup is not a
successful receipt. Reports identify the parent UID, deployment, node and Pod
UID.

Owned-child environment isolation is retained: hosts receive only
the checked original Pod/set UIDs and Kubernetes API host/port. Tokens remain
projected files, not environment values. The host inherits stdout/stderr directly;
the supervisor does not relay or drain logs, so a stalled log sink cannot block
its signal/deadline loop. Child-side logging can still stall, in which case
bounded shutdown must fail rather than manufacture a positive cleanup receipt.

The operator attaches `operator.kuberic.io/cleanup-report` before publishing
node configuration and retains each Pod until its actual container termination
message has been validated and cached by a read-only original-backend observer.
The reconciler commits the Pod UID to `status.teardown.cleanupConfirmed` before
an explicit UID/resourceVersion-fenced effect removes only its own report
finalizer. `status.teardown.nativeDeleted` records the original Node IDs at the
all-native-deletion completion barrier, before requesting Pod deletion.
Both sets are initialized with teardown acceptance and retained through parent
finalization; neither can replace positive original-owner evidence. Missing,
foreign, restarted or failed evidence blocks
the parent, withdraws routing and retains the parent teardown finalizer.
Pod absence, annotations, channel loss and native deletion acknowledgements
cannot manufacture physical cleanup evidence.

Final `lifecycle_complete` JSON events include the final bound cohort,
validated reports, native deletion/FM joining and owned resource absence.
They are diagnostic output, not restart-recoverable authority.

## Restart and shutdown contract

Versioned C/T/repair authority and compact teardown receipts are persisted.
Exact native descriptions, transport/process ownership and full cleanup reports
remain in memory; persisted authority alone cannot reconstruct native progress
or closure. A new
operator process **by default never adopts an existing allocation**, even if its status
and termination messages look complete. Within its pinned initial owner scope,
it attempts to mark that KubericSet blocked and withdraw client publication,
while retaining cleanup finalizers. Missing/incompatible child fences or a
newer owner/publication cause explicit refusal rather than borrowing that
authority. A new process can allocate a fresh set. Taking over a live
set requires the applicable [restart policy](#healthy-fm-restart).

The [Node observer](../kuberic-node/src/observer.rs) validates the launch
binding and consumes owner and peer updates directly from the parent.
No grant files, grant ConfigMaps or persistent RA storage are required.

The deployed host runs the name-filtered watch/requeue
consumer beside its original live Node. It uses `kuberic-api`'s same canonical
validator as the controller and directly reads the parent before each local
authorization. API outages, watch expiration and invalid/stale authority block
new grants without resetting fences or terminating applications. The isolated
KinD authority journey verifies all three live observers, actual projected
credential scope, application write/read and positive cleanup, including removal
of access objects.

SIGTERM/SIGINT stops reconciliation and attempts to invalidate locally owned
FM intent, disable Services and persist blocked status. It does not initiate
deletion of every deployment or claim that remote writers stopped. Abrupt
process/node loss can leave routing enabled until a replacement operator
successfully observes and withdraws it. Neither API reachability nor immediate
withdrawal is guaranteed during failure.

Delete and positively clean all KubericSets before intentionally replacing or
uninstalling a healthy operator. After unsupported owner loss, intervention
must establish actual original-node/application shutdown before removing
retained finalizers or deploying a fresh lifetime. A lost worker or
unreachable Pod is not a confirmed process exit.

## Primary application-crash failover

An application crash terminates its pair. Only after verifying the exact
container exit can the FM authorize reconfiguration by a survivor. It
withdraws routing, commits the loss and requires native quorum and
configuration completion before publishing the new Primary.

Native `ChangeConfiguration` may redirect an issued Primary-crash failover.
The FM accepts only the current candidate's exact membership/epoch report and
one live Ready Secondary recommendation, then retains PC, advances the
configuration epoch and issues new native reconfiguration. During every round
the set stays `reconfiguring` and unrouted; only the selected candidate's final
successful completion authorizes its Primary endpoint and Pod UID. Exact
report replay does not advance another epoch or extend the current deadline.
No new status request, spec field or placement policy is introduced.

Scripted state/controller and native-Channel tests cover duplicate and
invalid reports. The [KinD unequal-progress journey](../kuberic-kind-tests/README.md#unequal-progress-at-getlsn)
also verifies a real RA recommendation, committed redirect before dispatch,
catch-up, repair and subsequent failover to the formerly lagging survivor.
For restart after the redirected swap completes, use the [pending promotion
flag](#restart-before-the-promotion-status-commit) before the two-voter
status commit or the [removed Primary flag](#restart-after-pair-removal)
afterward.

### Restoring redundancy

Both Primary and Secondary loss require a fresh Pod for the failed slot.
Secondary removal keeps the same Primary. Neither a terminated Pod nor a
Ready Idle counts as a voter. The separate repair admission restores
three members, after which the replacement can lead.

## Qualification

Mock-backed runtime tests cover independent original owners, reserved
listeners, stale parent UIDs, restart refusal and cleanup evidence. Real
KinD bootstrap, early-deletion, application-crash failover and Secondary repair
journeys run against the deployed operator;
their driver has only read access to workload resources. The switchover
journey additionally grants patch access to `kubericsets/status` to submit the
same target-Primary request as an administrator. The separate
staggered-shutdown qualification retains explicit deterministic reconciliation
scheduling. See the live inventory with `cargo test --workspace -- --list`.

Real-process safety coverage exercises unavailable progress from a paused,
lagging Secondary, quorum loss at the direct live-Primary endpoint, and fresh
replica failure during held native copy/final admission. Refusal withdraws FM
publication without claiming remote writer fencing or successful native
deletion. Physical cleanup of these failed fixtures is verified separately.
KinD holds real copy and interrupts the replacement before admission,
then requires a fresh build and promotion without losing acknowledged data.

## Planned switchover

The API follows CNPG's target/current status pattern rather than adding a spec
request or annotation. In stable Serving membership, `status.primaryNodeId`
and `status.targetPrimaryNodeId` identify the admitted Primary. Read the
KubericSet and choose another node ID from `status.allocation.nodes`:

```sh
kubectl --context CONTEXT -n NAMESPACE get kubericset NAME -o json
kubectl --context CONTEXT -n NAMESPACE patch kubericset NAME \
  --subresource=status --type=merge \
  -p '{"metadata":{"uid":"CURRENT_UID","resourceVersion":"CURRENT_RESOURCE_VERSION"},"status":{"targetPrimaryNodeId":"TARGET_NODE_ID"}}'
```

Use the UID/resourceVersion from that observation; on conflict, reobserve and
revalidate the intended target. The caller needs patch access to the
`kubericsets/status` subresource. A target already equal to the current Primary
does not start a handoff. Do not edit the allocation, bindings, completion
receipt or current Primary fields.
Wait for `serving`, matching target/current Primary and an observed completed
receipt before submitting another target. `configurationEpoch` is the latest
native-completed membership; the receipt's `previousConfigurationEpoch` and
`configurationEpoch` identify the accepted handoff, not restart authority.

The operator first disables the client Service and clears endpoint publication.
Its original FM prepares an immutable native proposal without accepting or
sending it; the reconciler commits the exact `status.switchover` intent by
UID/resourceVersion CAS before a separate reconciliation accepts native
execution. Conflicts reobserve, and ambiguous acceptance writes directly read
the same parent to confirm the exact committed intent. The original session
retains the exact proposal across these delays; persisted status cannot
reconstruct it after owner loss.

The set reports `switching` with the last native-completed `primaryNodeId`.
Actual final native completion is committed in the handoff receipt and
completed Primary/epoch before changed client routing. Native phase-0 demotion revokes the
old writer; routing withdrawal alone is not writer fencing. Fube owns peer
continuation, actual progress/quorum/history selection, catch-up and every
Secondary activation. Only the exact successful final native completion from
the target authorizes changed Primary routing and `status.switchover.completed`.
Endpoints may change only as required by the new roles; replica and original
Node/Pod/application identities remain unchanged. Exact retries reuse the
accepted operation and do not reset its timeout.

Healthy handoffs can repeat/reverse from completed 3/2 membership, including
after Primary or Secondary application-crash repair. Each new intent freezes
the current completed epoch and replica incarnations. Exact command replay is
keyed to that baseline, not just the target node; stale commands cannot transfer
newer membership. A new accepted receipt replaces the prior completed one.

Application loss after a completed handoff follows the same verified
pair replacement protocol. The completed handoff receipt is historical:
it cannot cause automatic failback. The two survivors retain their
Pod and application identities through repair.

Application loss during handoff/repair and cancellation/retargeting before
accepted completion is observed remain blocked. Handoff completion with
down/dropped members is not admitted by Kuberic; there is no spare-node policy.
There is
no automatic abort, failback, restart recovery or generation-change overlap.
Deletion during an accepted handoff waits for native completion with routing
disabled, then performs normal final-membership deletion and positive cleanup.
Recreating a controller facade over the same live backend can continue; status
cannot admit a new FM/operator owner.

Scripted tests cover exact retries, early endpoint reports, invalid/missing
completions, stale status/effects, refusal and deletion during handoff.
Real-process qualification exercises either Secondary candidate, each lost
application role after completed handoff, positive predecessor cleanup, fresh
repair and successive transfers using current identities. KinD composes
reverse/repeated target-status requests with post-handoff Primary and Secondary
pair replacement, deployed routing, old-writer rejection and finalizer cleanup.
