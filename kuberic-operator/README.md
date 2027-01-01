# Experimental namespace operator

`kuberic-operator` deploys the current fube-backed reconciler. It watches
KubericSets and their Pods, ConfigMaps, Services and EndpointSlices in one namespace, and
uses targeted native callbacks to wake the existing reconciliation queue and
periodic requeues for deadlines. The callback path enables `kube-runtime`'s
experimental `unstable-runtime-reconcile-on` feature. Each KubericSet UID has its own original in-memory
FM/process admission and a reserved concrete Pod-IP listener. Name reuse cannot
reuse another UID's authority.

## Experimental disposable pairs

The default is still fixed Nodes (schema 1). For a **fresh** volatile 3/2
set, both `kuberic-operator run --experimental-disposable-pairs` and
`spec.disposablePairs: true` are required. The generated Deployment does
not set the flag. The [KinD journey](../kuberic-kind-tests/README.md#disposable-pair-qualification)
enables it only in its own namespace.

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

With the current CRD and `--experimental-disposable-pairs`, select the
profile on a **fresh** set:

```yaml
spec:
  disposablePairs: true
  logicalFm: true
```

Omitting `logicalFm` keeps configured links. The choice is frozen with
the allocation, including for replacement Pods. It cannot be changed on
a running set. It does not enable takeover by itself: also enable the
healthy restart flag and the applicable repair restart flag below.

To allow one more fresh allocation when the first repair Idle exits before
admission, also set `spec.retryFailedIdle: true` at creation. This requires
both fields above and the original live operator. It selects version 3 of
the parent authority, not a different Pod storage mode. The operator
withdraws routing until the new Idle has copied and joined the voters.
It needs both a verified container exit and the Primary's successful
[`RemoveReplicaReply`](../docs/replica-manager/failed-idle-retirement.md).
It cannot adopt a blocked set, undo an accepted admission, or retry a
second failed Idle.

Fube owns the FM connection and keeps eligible peer work running while
the operator is absent. Before changing generation, the successor waits
for every required Node's [inventory readiness](../docs/replica-manager/fm-handover.md#configured-recovery-barrier).
After LFUM confirmation, one completed, unsent build or configuration
reply can be superseded **only** by an applied exact retry with a matching
result. A missing peer requires a verified, committed loss and the exact
closed predecessor binding. A failed write, missing participant or expired
grant never authorizes replay or a new assignment.

`logical_route` reports the current route phase. `logical_replays` counts
successful held-result supersessions, not writes or FM acceptance. All
pending work is volatile. A Pod that exits still needs a fresh replacement.

## Healthy FM restart

`--experimental-healthy-fm-restart` additionally requires
`--experimental-disposable-pairs` and `spec.disposablePairs: true`. It is
off by default. Use one operator replica. The qualified case is **one abrupt
operator process exit** after initial admission or the first completed
pair repair, with all three current Pods running, no requested role change,
no outstanding repair and no deletion.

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

Two independent flags extend healthy restart. Each requires both flags
above, a fresh disposable-pair set and the current generated CRD:

- `--experimental-removed-secondary-restart` covers the first completed
  Secondary removal with the original Primary still serving the quorum.
- `--experimental-removed-primary-restart` covers the first completed
  Primary failover to the original candidate. It does not resume an
  interrupted election or a redirected promotion.

In either case, the two-member configuration must already be committed,
the failed Pod and ConfigMap retained and no replacement allocated.
Neither flag covers an absent Pod or worker loss.

The new owner rechecks kubelet and supervisor evidence before claiming the
next term. Both surviving Nodes must report the same completed two-member
configuration. The current Primary must replay its exact native result before
the controller can release the failed Pod and resume cold replacement.
See the [replay contract](../docs/replica-manager/reconfiguration.md#completed-pair-removal).

## Restart before the Secondary removal status commit

`--experimental-pending-removal-restart` requires healthy FM restart and
disposable pairs, not the committed-removal flags. Use it when the original
Primary completed the first Secondary removal but the parent still records
three voters and the accepted loss. The loss must contain the original
container ID, supervisor PIDs and dropped replication endpoint. Older loss
records without these inputs cannot recover.

The successor keeps routing disabled and the failed Pod retained until
both survivors agree and the Primary replays the exact completed request.
Only the [two-voter status commit](../docs/replica-manager/reconfiguration.md#pending-secondary-removal)
permits retirement. This flag does not resume an in-progress removal or election.

If the [last removal callback](../docs/replica-manager/reconfiguration.md#late-secondary-removal-with-an-unsent-reply)
finishes after disconnect, the original Primary can retain a successful
reply and remain writable. The successor reports `Blocked` without
releasing the failed Pod or allocating a replacement. A disabled Service
does not revoke direct access to that Primary.

## Restart before the promotion status commit

`--experimental-pending-promotion-restart` requires healthy FM restart and
disposable pairs. It is independent of the Secondary and committed-removal
flags. The parent must still name the failed Primary, all three original
voters and the first nominated candidate in the accepted loss. The retained
loss must include both old Primary endpoints and the original crash evidence.

The successor requires a [completed native promotion](../docs/replica-manager/reconfiguration.md#pending-primary-promotion)
with matching inventories, election progress and an exact replay from that
candidate. It does not rerun the election or accept a redirected winner.
The failed Pod stays retained and routing stays disabled until the two-voter
configuration and new Primary commit together.

With `spec.logicalFm: true`, the original survivors can finish their
in-progress [promotion exchanges, role change and catch-up](../kuberic-kind-tests/README.md#logical-promotion-recovery)
while the new FM waits. The first candidate must still finish the original
swap before either Node can upload inventory. A pending callback or a
queued peer reply is not a vote. Configured links still block at these cuts.

**`Blocked` does not mean the writer stopped.** An
[unfinished role change](../docs/replica-manager/reconfiguration.md#unfinished-primary-role-change)
can expose a direct Pod listener with reads granted and writes pending.
If the [final callback completes after disconnect](../docs/replica-manager/reconfiguration.md#late-promotion-with-an-unsent-reply),
the candidate can commit direct writes even though the Service is disabled
and the successor FM never received the result. Neither state authorizes
another election or replacement.

## Restart after copy, before admission

`--experimental-build-restart` requires `--experimental-healthy-fm-restart`,
`--experimental-disposable-pairs` and `spec.disposablePairs: true`. Use it
when the first replacement has completed native copy but the operator
exited before committing `admitRepair`. The two voters and the bound Idle
must still be running. Neither removal nor admission restart flags are needed.

If the bound Idle exits before `admitRepair`, both FM profiles block by default.
`status.failedReplacement` records a [verified physical exit](../docs/replica-manager/reconfiguration.md#replacement-loss-during-copy)
separately from `status.pairRetirement`. A disconnect alone leaves this field
absent. Neither a restart nor another allocation is authorized by the record.

The successor disables routing and checks all three inventories. The Primary
must retain the exact successful build and return the same `AddReplicaReply`.
Only then can normal repair commit the admission intent and serve through
the two-member quorum. An opened Idle or active copy is insufficient; see
the [replay contract](../docs/replica-manager/reconfiguration.md#completed-build-before-admission).

On configured links, if the operator exits **during** copy, the original build can finish with
its reply still queued on the disconnected Primary. The successor cannot
adopt that reply. A missing Primary connection at the recovery deadline
leaves the set `Blocked` and routing disabled. In the Primary's local
`status.json`, check `fm_instance`, `fm_quiescent` and `remote_builds`:
`result: 0` with `queued_replies: 1` means successful copy, not admission.
These diagnostics are not a recovery store.

`offline_reply` is a [read-only delivery observation](../docs/replica-manager/validation.md#reply-retirement-review)
for configured disposable pairs. It identifies a single matching success first seen
without an FM link to send on, with its operation, observed FM instance,
generation and replica epoch. A matching queue count alone is weaker: a
failed send can leave the reply queued. Neither signal proves which link
originally accepted the request or permits removing or resending the reply.

## Restart before the admission status commit

`--experimental-admission-restart` requires `--experimental-healthy-fm-restart`,
`--experimental-disposable-pairs` and `spec.disposablePairs: true`. It does
not require either removed-role flag. Use it for one specific crash window:
the first replacement is bound, `admitRepair` is committed and native
admission finished, but the parent still lists two members.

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

Two independent flags extend `--experimental-admission-restart` and
require that flag and its prerequisites. In both cases the first replacement
has finished copy, `admitRepair` is committed and the current Primary is
waiting only for the replacement's activation acknowledgement.

- `--experimental-activation-restart` covers Secondary loss with the
  original Primary still in charge.
- `--experimental-promoted-activation-restart` covers Primary loss **after**
  the first candidate's promotion is complete and committed. The promoted
  RA must retain the exact failover and the newer repair. It cannot
  restart or redirect an election.

The replacement must finish its existing application role callback before
uploading its configuration. The successor checks both completed Secondary
views and the Primary's intermediate view, then replays the same admission.
Routing stays disabled until the final native reply and parent status commit.
Missing, failed or conflicting evidence blocks recovery. See the
[activation protocol](../docs/replica-manager/reconfiguration.md#interrupted-secondary-activation).

## Fixed-Node lifecycle

Before new client publication, the reconciler commits the native-completed
Primary and configuration epoch by KubericSet status CAS. This gate covers
bootstrap, handoff, application-loss reconfiguration and final repair
admission. Conflicts and lost replies reobserve; a stale routing plan cannot
skip a newer configuration's commit even when its selector is unchanged.
Same-Primary Secondary repair retains its already-valid route and endpoint.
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
publication. There is no automatic owner claim or native takeover path.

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

Final `lifecycle_complete` JSON events include the exact original cohort,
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
authority; routing can remain visible. A new process may
allocate a genuinely fresh KubericSet; it cannot recover an old one.

The [proposed restart design](../docs/operator-restart-design.md#node-side-authorization-from-kubernetes)
uses a Kuberic-owned Node adapter to read/watch its exact KubericSet and supply
validated owner authorization through fube's local Node API, following CNPG's
instance-side API observation. It adds no grant file, grant ConfigMap or PV/PVC
and keeps fube Kubernetes-independent. The `kuberic_node::observer::NodeAuthority`
library now validates the exact original cohort and canonical owner, directly
re-reads before an explicit local grant, and retains bounded owner/pending-attempt
fences. It accepts new grants only for stable full 3/2 membership; unsupported
recovery cuts return errors. Tests use the existing mock API and a recording
local-authority boundary rather than a second validation implementation.

The `kuberic-node` crate owns Node configuration, transport/process composition
and the mockable interface/bounded delivery channel in `kuberic_node::authority`,
including deadlines and ambiguous-reply handling. `observer::run_host` composes
the observer with the original live Node; no fube runner hook or
standalone-runner dependency is needed. Its `kuberic-node-host` binary runs that
library, preserving the existing supervisor/report boundary.
Startup-only authorization cannot admit future operator owners.

The deployed host runs the name-filtered watch/requeue
consumer beside its original live Node. It uses `kuberic-api`'s same canonical
validator as the controller and directly reads the parent before each local
authorization. API outages, watch expiration and invalid/stale authority block
new grants without resetting fences or terminating applications. The isolated
KinD authority journey verifies all three live observers, actual projected
credential scope, application write/read and positive cleanup, including removal
of access objects. Candidate sessions and operator/FM restart remain unsupported.

SIGTERM/SIGINT stops reconciliation and attempts to invalidate locally owned
FM intent, disable Services and persist blocked status. It does not initiate
deletion of every deployment or claim that remote writers stopped. Abrupt
process/node loss can leave routing enabled until a replacement operator
successfully observes and withdraws it. Neither API reachability nor immediate
withdrawal is guaranteed during failure.

Delete and positively clean all KubericSets before intentionally replacing or
uninstalling a healthy operator. After unsupported owner loss, intervention
must establish actual original-node/application shutdown before removing
retained finalizers or deploying a fresh lifetime. There is no automatic
restart recovery, reconnect, Node/Pod-loss failover, Node replacement, persistence or upgrade
workflow.

## Primary application-crash failover

With the original operator and Node/control sessions alive, the FM can react to
matched native loss of a fully admitted Primary application. It drives shared
native reconfiguration with committed history and a fresh configuration epoch,
and waits for final quorum/configuration completion before publishing the new
Primary. During `reconfiguring`, the operator withdraws Service routing; on
completion it first commits `status.primaryNodeId` and `configurationEpoch`,
then selects the new Primary's exact original Pod UID. It never rewrites the
frozen allocation or restarts Pods.

This is unplanned application-process failover, not the planned handoff below or
Node/Pod/network-partition recovery. Further loss in the reduced cohort remains
blocked until native restoration finishes. The failed application can remain an
owned zombie until original-host retirement;
normal native deletion and validated physical cleanup are still required for
every original Node before finalizer release.

Native `ChangeConfiguration` may redirect an issued Primary-crash failover.
The FM accepts only the current candidate's exact membership/epoch report and
one live Ready Secondary recommendation, then retains PC, advances the
configuration epoch and issues new native reconfiguration. During every round
the set stays `reconfiguring` and unrouted; only the selected candidate's final
successful completion authorizes its Primary endpoint and Pod UID. Exact
report replay does not advance another epoch or extend the current deadline.
No new status request, spec field or placement policy is introduced.

This handler is qualified with scripted state/controller and native-Channel
tests, including fresh repair and later handoff/teardown. Genuine responsive
unequal-progress RA-triggered redirection is not yet qualified. Existing
real-process failover coverage is not evidence for that separate branch.

## Restoring redundancy

After failover the FM normally deletes the exact predecessor, then builds a
fresh replica on that same original Node. Shared fube Node/Hosting activates a
successor through the committed fresh Open's registration lookup after native
creation admission and positive old-host reaping/group/root cleanup. It retains
the original Node/RA, Pod UID and control channels and uses a fresh host/IPC gate.
Successful forced predecessor cleanup is recorded but does not veto restoration;
failed or incomplete cleanup still blocks acquisition.

The set reports `restoring` while the admitted Primary stays routed. Native
copy/build produces a Ready Idle; a subsequent same-Primary configuration
change restores the fixed 3/2 membership before `serving` resumes. Another
application failure is supported only after this completion. Deletion during
repair disables publication, finishes the accepted native restore and then
tears down the current replica incarnations and every owned application.

This follows SF's volatile drop/rebuild semantics, not persisted Reopen. Native
repair lineage and retired-host receipts remain in the original in-memory owner;
restarting the operator still cannot recover or adopt them.

## Secondary application-crash repair

A matched current Secondary loss in fully admitted Serving membership first
drives a same-Primary native configuration removing that exact failed replica.
The operator reports `restoring` and retains the same Primary endpoint and
original Pod UID selector. Native reduced-membership completion precedes normal
predecessor deletion, fresh copy/build and full 3/2 re-admission. Both membership
changes increment the configuration epoch without changing its Primary lineage
or data-loss epoch. Further loss during repair blocks instead of granting
promotion. Bounded replay history does not impose a lifetime repair limit;
out-of-window messages fail exact admission rather than enabling adoption.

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
KinD additionally holds actual fresh-host copy and verifies non-voting Idle
state and unchanged Primary routing before releasing normal repair.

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

Application loss after completed handoff uses normal native failover or
same-Primary Secondary removal, then fresh copy/build and 3/2 readmission on the
same original Pod. The latest handoff receipt remains historical while passive
target/current fields follow the admitted Primary; it cannot cause automatic
failback. All original Node/RA/Pod owners and surviving applications are retained.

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
crash repair, deployed routing, old-writer rejection, original Pod lifetimes and
finalizer cleanup.
