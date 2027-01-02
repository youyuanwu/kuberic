# Kuberic

Kuberic is being rebuilt on top of [fube](fube/). The initial implementation is
`kuberic-fm`, a process-only external FM for fube's experimental
`external-fm-volatile-three-v1` profile.

`kuberic-node` is Kuberic's own Node-host library. It owns volatile 3/2
configuration, native-session driving and positive process/resource cleanup,
using fube's Node/RA/RAP/Hosting, ingress and transport libraries directly.
The node crate also supplies the `kuberic-node-host` executable; the operator
package supplies the existing `kuberic-node` process supervisor.
Kuberic does not depend on fube's standalone
`fube-node-runner`; its native reliability engine remains shared, not reimplemented.

`kuberic-api` shares the KubericSet schema and canonical authority validation
between controller and Node consumers. Every KubericSet gets parent-scoped
read-only API access and its Node hosts observe Kubernetes directly. There is
no token-free compatibility mode. API access alone does **not** enable
operator restart or native session takeover.

## Current scope

The FM owns fresh bootstrap, initial primary placement, sequential replica
builds, native 3/2 admission, endpoint publication, exact retries and normal
replica deletion. Each KubericSet runs one volatile partition with three
[disposable pairs](kuberic-operator/README.md#disposable-pairs). The RA
host and application share a Pod lifetime. After verified container exit,
the two survivors reconfigure, electing a Primary only if needed. A fresh
Pod starts with an empty RA, copies the data and joins through native
admission. If this first Idle exits before admission, the original FM can
[replace it once](docs/replica-manager/failed-idle-retirement.md) after
verified exit and successful Primary-side removal.

The Kubernetes-facing library and experimental
[`kuberic-operator`](kuberic-operator/README.md) are qualified against a mock
API, local processes and an isolated KinD cluster. The operator provides a
namespace-scoped watch/requeue loop, image build and installation manifests;
it is not production-ready. Recovery assumes healthy workers and an intact
supervisor. A missing Pod or disconnected channel does **not** prove that
a writer stopped. There is no persistent RA store, resize or rolling upgrade.
FM restart recovery is experimental and disabled by default.
Control TCP is unauthenticated and unencrypted; use a trusted, isolated network.

See the [archived feature-parity tracker](docs/feature-parity.md) for missing
recovery, application and operational capabilities relative to the old stack.
The [operator restart design](docs/operator-restart-design.md) proposes minimal
FM authority on KubericSet, watch-driven reconciliation and native recovery;
it does not change current restart support.
The [move-forward proposal](docs/move-forward-proposal.md) sequences Kuberic's
own FM-core and durable-reconciler work, with explicit fube recovery gates.
KubericSets use [logical FM routing](kuberic-operator/README.md#logical-fm-routing)
to finish eligible peer work and replay a completed, unsent result after FM loss.
An additional [healthy FM restart](kuberic-operator/README.md#healthy-fm-restart)
opt-in supports a single takeover after initial admission or completed pair
repairs, including admission after a failed Idle.
A separate [Idle retirement opt-in](kuberic-operator/README.md#restart-during-idle-retirement)
can start removal of a verified failed Ready Idle if the old FM never
started it, or replay completed removal up to the retry's Pod binding.
With [role-specific restart flags](kuberic-operator/README.md#restart-after-pair-removal),
two survivors can also resume repair after committed Secondary removal or
Primary failover, including interrupted cleanup and a reserved but unbound
first replacement.
Separate opt-ins cover a lost status write after the first native
[Secondary removal](kuberic-operator/README.md#restart-before-the-secondary-removal-status-commit)
or [Primary promotion](kuberic-operator/README.md#restart-before-the-promotion-status-commit).
A [build restart](kuberic-operator/README.md#restart-after-copy-before-admission)
can release a bound replacement still waiting for launch, resume interrupted
registration with both peer links intact, start the first copy on an empty
replacement, or replay a completed copy before admission. This includes
A.3 after verified A.2 removal. Logical routing
lets an active copy finish; it does not start another copy.
An [admission restart](kuberic-operator/README.md#restart-before-the-admission-status-commit)
can recover the replacement's completed native result if the parent
status write was interrupted. Both apply to the first repair and its
bound retry after a failed Idle.
The same gate covers [interrupted activation](kuberic-operator/README.md#restart-during-secondary-activation):
the original or newly promoted Primary must finish the peer exchange
before the Nodes upload their inventories.

## Build and basic tests

```sh
git submodule update --init --recursive
cargo build -p kuberic-fm
cargo test --workspace
cargo clippy --workspace --all-targets --no-deps -- -D warnings
```

The `kuberic-tests` crate owns the integration suites and their shared support:
FM decisions with scripted native replies, real loopback channels, and Kubernetes
reconciliation through a mock-backed `kube::Client`.
Shared helpers live in `kuberic-tests/src` and are imported through the crate.
On Linux, it also builds and launches the real FM, node and sample
application binaries automatically. Its process journeys verify application
write/readback, application-crash failover/restoration and lifecycle cleanup.
The [standalone schema 2 prototype](docs/replica-manager/implementation-plan.md#standalone-prototype)
also exercises confirmed pair loss, two-survivor writes, cold replacement
and later promotion of a rebuilt replica. The [local controller prototype](docs/replica-manager/implementation-plan.md#local-controller-prototype)
also drives replacement through mock Pod and ConfigMap UIDs. The [KinD journey](kuberic-kind-tests/README.md#disposable-pair-qualification)
uses real kubelet termination and changed Pod IPs. A separate journey restarts
the operator before either fault and verifies both later repairs.
Use `cargo test --workspace -- --list` for the live inventory.

Real-process safety journeys also pause an owned Secondary before a
quorum-acknowledged write, verify its lag from actual peer progress, and require
explicit refusal when Primary loss cannot obtain native progress. This covers
an unresponsive lagging survivor. A [separate KinD journey](kuberic-kind-tests/README.md#unequal-progress-at-getlsn)
keeps both survivors responsive and checks native redirection at unequal
LSNs. Losing both Secondary applications cannot successfully complete a new client
write, even through the live Primary's direct endpoint. Crashing a fresh
replica while real copy or final native admission is held never restores
Serving publication.

These refusal journeys distinguish physical process/group/root cleanup from
normal native deletion: failed-session reports can remain unacknowledged, and
blocked native shutdown is not certified as successful lifecycle completion.
They do not make a blocked deployment restart-recoverable.

The separate [`kuberic-kind-tests`](kuberic-kind-tests/README.md) crate qualifies
real Kubernetes bootstrap, a quorum-acknowledged sample write/read through the
primary Service, and finalizer-driven physical cleanup. It also deletes during
bootstrap without publishing client access and qualifies a node completing
cleanup before the remaining Pods receive deletion requests, without a shutdown
barrier. Pod replacement after a confirmed crash must preserve the two
survivors, the acknowledged data and the ability to write again.
The switchover journey composes both kinds of loss with later handoffs.
These tests require an explicitly owned KinD cluster and run with
`just kind-test`, not ordinary workspace tests.

## Kubernetes bootstrap controller

The `kuberic-operator` library provides a namespace-bound `Reconciler`, a pure evaluator,
the `operator.kuberic.io/v1alpha2` `KubericSet`, and a `ProcessFm` adapter around
the existing native FM. Its `kuberic-operator` binary supplies deployed watches
and timed requeues; `kuberic-node` supplies owned-node supervision. Other callers must
reconcile repeatedly, including stable/waiting states; each call applies a
bounded effect or returns an explicit blocked/waiting outcome. The example
[KubericSet](kuberic-operator/examples/kubericset.json) describes the sample
package, not a published application image.

Bootstrap proceeds through separately observed facts:

- Install the owned-teardown finalizer and persist fresh allocation authority
  before creating owned objects.
- Create empty per-node ConfigMaps, a disabled client Service and all original
  Pods. Pods use `restartPolicy: Never`; their startup gate waits for `node.json`.
- Observe all Pod IPs and bind exact Pod/ConfigMap UIDs before freezing topology.
  Pod Running/Ready is not native replica readiness.
- Start the original native FM listener, then publish immutable node
  configurations. `{node_ip}` in parameter values expands to that node's frozen
  IP; target/minimum sizes remain 3/2.
- Publish the opaque native endpoint and select the exact original primary Pod
  only after final native configuration completion.

### Primary application-crash failover

A process failure ends the RA/application pair. The operator withdraws
routing and checks the running container identity against the kubelet
termination and supervisor report. A failed TCP connection, missing Pod,
or change in readiness alone cannot authorize a new writer.

The FM commits the loss intent before asking a surviving Secondary to
reconfigure. The RA drives GetLSN, quorum checks and Deactivate/Activate.
Only the successful final native result can change the committed Primary
and membership. See [pair recovery](docs/replica-manager/reconfiguration.md).

### Failover candidate redirection

The FM handles native `ChangeConfiguration` from the exact nominated candidate
during an issued Primary-crash failover. Shared RA owns GetLSN, separate PC/CC
quorum checks and history-sensitive candidate selection; FM validates the frozen
epoch, service, full membership, current incarnations, roles and endpoints.
Only one live Ready Secondary may have initialized LSNs in that report.

FM retains PC and the data-loss epoch, advances the Primary configuration epoch
and sends a fresh `DoReconfiguration` to the recommended Secondary with unknown
LSNs. That candidate must perform its own native progress/reconfiguration work.
Neither the recommendation nor its legacy `ChangeConfigurationReply` publishes
a Primary or completes the operation. The pinned fube adapter explicitly
rejects/logs the deprecated reply; it is not a progress barrier.

Exact accepted reports replay their retained reply without advancing epoch or
resetting the current timeout. Superseded successful completions and endpoint
notifications cannot finish a newer round. Redirection is bounded by the fixed
original node count per failover, with separately bounded exact history; neither
bound limits the number of completed repair/failover cycles. Changed/foreign
reports, unavailable control and further application loss still fail closed.

State, mock-controller and native-wire tests qualify report validation, retries,
stale completion fencing, final-selected-candidate publication, fresh Pod
repair, later handoff and deletion. They use scripted recommendations.
In [KinD](kuberic-kind-tests/README.md#unequal-progress-at-getlsn), the first
candidate's RA instead observes LSNs 0 and 1 and recommends the survivor
with the acknowledged write. The operator commits the redirect before
dispatch; the first candidate catches up and can lead after another failure.
The [promotion restart options](kuberic-operator/README.md#restart-before-the-promotion-status-commit)
cover dispatch of an untouched first nomination and completion of an
in-progress redirected swap, including replay before or after the two-voter
status write. An [undispatched redirect](docs/replica-manager/reconfiguration.md#undispatched-redirect)
still blocks recovery.

### Replica restoration

After removal commits, the operator releases only the terminated pair's
resources and binds a fresh Pod and ConfigMap. The replacement joins as
a non-voting Idle. Only a successful copy and a separate committed
admission restore three voters. [Failed Idle retirement](docs/replica-manager/failed-idle-retirement.md)
allows one further replacement without another election.

### Secondary application-crash repair

Secondary loss removes the exact failed pair while preserving the Primary.
The removal and later admission advance the configuration epoch separately.
The two survivors can serve during rebuild, but disabled routing alone
does not prove that a writer has stopped.

### Planned switchover

Following CNPG's target/current status pattern, an administrator requests
promotion by optimistically patching `status.targetPrimaryNodeId` to an original
Secondary's native node ID. This is not a Pod name or replica ID. The operator
withdraws Service routing before sending native `DoReconfiguration` to the old
Primary. During `switching`, `primaryNodeId` retains the last native-completed
Primary and the published endpoint is absent.

Shared fube RA/RAP owns old-writer demotion, peer continuation, real GetLSN
quorum/history selection, catch-up, Secondary activation and final completion.
Only the selected candidate's exact successful `DoReconfigurationReply` can
publish its endpoint and original Pod UID. Endpoint notifications are ACKed but
never authorize publication. Original Node/application owners and replica
identities remain unchanged. Exact requests and native retries are idempotent.
`status.configurationEpoch` identifies the latest native-completed membership.
`status.switchover` records the latest accepted source, target, previous/new
configuration epochs and native completion; like other status, these diagnostic
fields cannot recover a lost backend. Requests carry the observed completed
epoch to the original FM, so a delayed command cannot start another operation
against repaired or newer membership.

Healthy handoffs can repeat or reverse from current fully admitted 3/2
membership, including freshly repaired replica incarnations. After completed
handoff, loss of the new Primary runs native failover; loss of the former
Primary or unchanged Secondary runs same-Primary removal. Both restore a fresh
replica on a new Pod after verified predecessor cleanup and real copy/build,
then permit another handoff. No application spare pool or
persisted Reopen is involved. After failover, the desired target follows the
admitted Primary; a historical handoff receipt does not request automatic failback.

Application loss during handoff or repair, and cancellation/retargeting before
accepted completion is observed, still block. Kuberic rejects handoff completion
with missing/down members rather than inventing progress or spare placement.
Deletion during an accepted handoff keeps
routing disabled, waits for its native completion and deletes the final
membership. See [request instructions](kuberic-operator/README.md#planned-switchover).

### Bootstrap authority

Owned-resource writes retain UID/resourceVersion checks and effects revalidate
their observation. A `StaleObservation` error means the planned effect was
refused; callers reobserve and retry. Lost API replies do not roll back
persisted authority.
Changed or missing original Pods/configurations, container restarts, unsupported
spec changes, lost allocation status or unavailable original backend admission
block the cohort. Blocking invalidates further locally owned FM intent and restores a
nonmatching Service selector; it does not prove a remote writer stopped.
Foreign-owned resources are not mutated.

The initial volatile profile creates no PVCs. The desired client port is an
application contract and must match its listener; opaque native endpoint
strings are preserved, not reinterpreted as a universal Kubernetes port format.
The Pod template requires an image containing `tini`, a POSIX shell, `sleep`,
the owned-node supervisor, real fube runner and declared application package.
The operator crate provides a runtime Dockerfile and generated namespace-scoped
RBAC/Deployment; applications supply their own package image. The KinD test
crate builds a compatible sample image and installs the same operator resources.

Tests use a narrow in-memory HTTP API behind a real `kube::Client`, including
namespaces, ownership, UID/resourceVersion fencing, immutable ConfigMaps and
explicit conflict/lost-response injection. A mock-Pod supervisor supplies only
infrastructure facts and launches local fube processes from the published
configurations. Native bootstrap/build/configuration still uses the real FM.
Controller-facade recreation can reuse retained backend admission; a fresh
backend cannot adopt API status, reconnect or reconstruct process cleanup.

### Persisted authority versus backend state

The CRD stores Kubernetes/native intent, not local supervisor internals:

| Persisted fields | Purpose |
|---|---|
| Parent namespace/name/UID, accepted generation and spec | Exact Kubernetes ownership and frozen desired intent |
| Deployment/partition, native FM identity/instance/generation/address, node/replica IDs | Original native protocol authority |
| Pod/ConfigMap names and UIDs, Pod IPs and control ports | Exact object incarnations and native listener bindings |
| Phase, native endpoint, reason, bootstrap-wait start/deadline, teardown cohort/Service UID/stage/start/deadline | Observed progress and retained operation scope |

`fmOwner`, `processOwner`, runtime `Settings`, host run directories and raw
process-reaping receipts are not CRD fields. `Settings` is a controller input;
native FM authority and concrete control ports are captured explicitly rather
than persisting the whole runtime configuration.
Older experimental status shapes are rejected, not converted into backend
admission or cleanup evidence.

FM/process backends privately reserve a fresh allocation before its first
status write. No resources or native effects start until that write is observed.
Failed or lost writes reuse the same retained draft. For an existing allocation,
the controller requires original backend admission; it never calls `reserve`
to import API status. Admission permits acquiring that fresh cohort, but is not
itself evidence that any process was joined.

`packagePath` is the package's in-container path, and node configurations use
the Pod's `/run/fube` volume. The local process supervisor translates these to
host fixture paths only in its private launch configuration; those paths are not
written into Kubernetes objects.

### Controller-owned deletion

The controller retains `operator.kuberic.io/owned-teardown` until the original
cohort is positively cleaned up. Deletion before allocation removes the finalizer
without starting anything, provided no owned resources or native session exist.
After allocation, deletion finishes the accepted bootstrap before normal teardown.
The controller continues provisioning and native creation for the original
allocation, keeps client routing disabled, and never publishes Serving status or
a client endpoint while deletion is pending. Later spec edits cannot retarget
this bootstrap. It does not cancel individual native build steps.

Once native creation completes, deletion drives these separately observed stages:

- Persist teardown intent for the exact frozen cohort and original Service UID,
  with a bounded deadline. Later spec edits cannot retarget that accepted intent.
- Restore the nonmatching client Service selector, then request native FM
  shutdown. Wait for actual deletion replies for every original replica.
- Request normal UID/resourceVersion-fenced Pod deletion with a positive grace
  period. The mock supervisor forwards SIGTERM to its owned node processes.
- Wait independently for original node/application reaping and resource joins,
  Pod disappearance, and actual FM task joining. A Pod deletion, native reply,
  signal or closed channel is not a physical-cleanup receipt.
- Delete the exact original ConfigMaps and Service, persist completion, then
  remove only this controller's finalizer. Foreign finalizers are preserved.

`Reconciler::new` requires an `FmApi` and a separate `ProcessApi`. The process
backend must retain exact cohort/Pod-UID receipts from actual owned child
handles, including successful node exit, application reaping, resource joins
and whether cleanup was forced. The local process tests publish those facts
only after checking the real fube exits, final cleanup status and owned joins.
Kubernetes annotations and object absence cannot substitute for that backend.
The deployed operator collects exact container termination messages produced by
its supervisor owning the original node handle. Its
`operator.kuberic.io/cleanup-report` Pod finalizer retains the message until
validated cleanup evidence has been cached by the original backend. KinD uses
the same supervisor and backend.

Reconciliation may resume after lost API replies or controller-facade recreation
with the same retained backend admission. Creating fresh backends is not recovery.
Cleanup receipts remain backend observations, not CRD data; persisted teardown
progress cannot substitute for them. Every resource-release/finalizer step still
requires live original cleanup evidence. API conflicts do not advance cleanup.
Missing, failed, forced, partial or changed evidence retains the finalizer and
surfaces uncertainty instead of successful teardown.

`Settings::teardown_timeout_ms` separately bounds the bootstrap-completion wait
(when needed) and subsequent teardown. Each operation persists its start/deadline
before effects; retries, controller-facade recreation and later runtime policy
changes cannot extend an accepted deadline. Bootstrap failure or timeout retains
the finalizer and requires intervention rather than attempting an unsafe abort.
Unhealthy cohorts, premature Pod loss, changed original resource UIDs, or an
expired cleanup deadline also remain explicitly blocked. There is no
forced-deletion or automatic adoption path. The finalizer workflow is qualified
against the mock API, local processes and the isolated KinD backend. The latter
qualifies kubelet termination and real API garbage collection through the
experimental deployed supervisor, not restart-recoverable cleanup authority.
The operator refuses existing allocations after restart, withdraws routing and
retains finalizers; it never infers that an old writer stopped. Only one
operator instance per namespace is supported.

## Process mode

```sh
cargo run -p kuberic-fm -- --config kuberic-fm/examples/fm.json
```

Start the FM first, then all three `fube-node` processes without waiting for one
to become service-ready. Prepare their packages/configurations according to
[fube's process guide](fube/docs/cluster/ExternalFmContainerNode.md). Match the
FM identity/generation, deployment, partition, original placements and package
description in the FM configuration. The example uses the `hosting-local-app`
package, selects node 2 as primary, and requires node parameters overriding
target/minimum sizes to 3/2.

Follow fube's concrete, immutable IPv4 address rules. Application listeners may
use dynamic ports when the application supports them; preserve the complete
endpoints returned by native replies. The FM emits JSON status events on stdout
and publishes the primary endpoints only after matched final native completion.
Status is diagnostic, not an application access grant or a health probe.

For healthy shutdown, stop client traffic and send SIGTERM/SIGINT to the FM.
It withdraws publication and drives normal, non-force deletion. Wait for
`awaiting_node_shutdown`, then signal all original node runners. Keep the FM
running until their original channels close. Its `stopped` status means native
deletion was acknowledged and original channels were joined, **not** proof of
physical node/application cleanup; inspect node exits and final cleanup status
separately. Early shutdown before create completes fails explicitly and requires
external node teardown. Before a fresh deployment, verify every old node and
application stopped and use fresh lifetime identities/run directories.

### Real-process tests

On Linux, the process tier runs as part of normal workspace tests. To run it alone:

```sh
cargo test --locked -p kuberic-tests --test processes
```

The binary-dependent journeys share one test executable, separate from the mock
and native-channel suites. A shared `OnceLock` builds `kuberic-node-host`,
`hosting-local-app` and `kuberic-fm` before their first use. Cargo checks freshness
on each test run;
build failures fail the tests rather than skipping them. Nested builds use the
separate `target/process-fixtures` directory to avoid the outer test build's lock.

The process tests exercise the standalone FM binary and the mock-backed
controller/native-FM bridge with real node binaries and sample application
children. They check write/readback, native-controlled client routing and
controller-driven finalizer teardown with independent process-cleanup receipts.
Primary application-crash journeys drive actual native reconfiguration, preserve
an acknowledged value, continue writes through the new Primary, and clean up
every original Node.
Deletion during node startup also qualifies bootstrap completion without client
publication, followed by the same native deletion and physical cleanup.
They need no Docker, Kubernetes or native Service Fabric.
`KUBERIC_NODE_EXE`, `FUBE_NODE_APP` and `KUBERIC_FM_EXE` override individual
executables; overridden binaries are validated and are not built by the helper.

The fixture follows fube's temporary bind-to-port-zero allocation for node
control addresses. Releasing those sockets before child startup leaves a port
allocation race; inherited/pre-bound listeners are not supported yet.

## Previous implementation

The previous implementation is preserved in [`archive/`](archive/), including
its source, documentation, deployment assets, build configuration, and CI.
Archived workflows are outside `.github/workflows/` and are inactive.
