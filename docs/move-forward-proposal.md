# Proposal: move Kuberic forward with its own FM

**Status: Step 1 complete; Step 2's versioned authority/native CAS, stable
discovery and child projection barriers are implemented for the current fresh
volatile 3/2 profile.** Step 3 now has a generic extension trait with
Kuberic-owned admission policy and SF-native RA generation processing.
The external-Node recovery contract, Steps 4-5 and native restart/takeover
remain gated.
This is the
implementation direction for the
[operator restart design](operator-restart-design.md) and
[minimal state contract](operator-restart-state.md), not another authority
schema or a claim of restart support.

## 1. Decision

Kuberic should own FM policy and Kubernetes reconciliation. Evolve the existing
`kuberic-fm` core rather than embedding fube's local FM or rebuilding the
archived reliability stack.

Use fube for native Node/RA/RAP/Hosting execution, protocol types, codecs and
control-session adapters. Kuberic owns accepted membership/configuration
intent, epoch and replica allocation, durable authority and Kubernetes effects.
RA retains native progress/history analysis, candidate recommendations and
separate PC/CC quorum checks.

Follow CNPG's instance-side Kubernetes observation for proposed owner handover:
a Kuberic-owned Node adapter reads/watches the exact KubericSet and supplies
validated authorization through its implementation of a generic fube extension
trait. Keep native SF generation semantics in RA and owner/session admission
policy in Kuberic. Kubernetes remains the authority; TCP carries native
exchanges. Do not add a grant file, grant
ConfigMap, PV/PVC or Node-local durable store, or a Kubernetes dependency in
fube.

The archived controller's useful pattern remains:

```text
observe -> evaluate -> commit authority -> execute justified effects
```

Do not restore its custom agent protocol, broader replacement/recovery
machinery or parallel operation records merely because the operator owns FM
policy again. Owning policy is not a reason to reimplement replication,
copy/build or native reconfiguration.

## 2. Starting point and reuse boundary

Kuberic already implements FM logic in
[`kuberic-fm/src/state.rs`](../kuberic-fm/src/state.rs). Its process
[runtime](../kuberic-fm/src/runtime.rs) initializes fresh state, drives native
commands and publishes observations. The Kubernetes
[`ProcessFm`](../kuberic-operator/src/fm.rs) adapter now retains proposed work
until the [reconciler](../kuberic-operator/src/reconciler.rs) commits authority
and grants execution. Standalone execution still accepts work locally.

Before this refactor, the autonomous process core advanced authority and sent
commands before its status projection became durable. The explicit proposal,
CAS and effect boundary replaces that crash window rather than adding
persistence callbacks to a second decision loop.

Fube's [local FM](../fube/crates/tools/fube-cluster/README.md#fm-process-boundary)
is not a drop-in replacement. It owns an in-memory ledger and autonomous
native progress under private same-host launch metadata and cleanup receipts.
It does not provide a Kubernetes CAS boundary or external-FM restart admission.
Do not make Kuberic emulate that supervisor interface or fork its manager.

Reuse native adapters and genuinely shared pure helpers where useful. Extract
a shared helper only when there is a concrete common invariant; do not delay
Kuberic's controller work to design a general reusable FM framework.

## 3. Target architecture

| Component | Ownership |
|---|---|
| Pure `kuberic-fm` policy | Configuration/placement decisions, epoch and replica allocation, exact native evidence validation; no I/O or private authority advancement |
| Kuberic reconciler | Sole durable authority writer; accepts proposals by KubericSet CAS and dispatches effects only from committed authority |
| Kuberic-owned Node authority adapter (proposed) | Read-only access to the exact parent; validate its UID/bindings/current owner and explicitly authorize the corresponding local fube candidate/round; no status writes or FM policy |
| Read-only observers | Exact Kubernetes and native evidence with UID/incarnation/correlation context; no status or finalizer mutations |
| Native effect/session adapter | Transport, admission, generation negotiation, bounded requests and native event delivery; no independent placement or configuration decisions |
| Kubernetes effect adapter | UID/resourceVersion-fenced provisioning, routing, retention and cleanup |
| Fube Node/RA/RAP/Hosting | Native replica execution, history/quorum work, application ownership and actual completion |

```text
watch / native event / requeue
    -> observe exact resources and native evidence
    -> validate committed AuthorityView
    -> pure policy: proposal / eligible effect / wait / block
    -> reconciler CAS, if new authority or an essential receipt is needed
    -> revalidate ownership and execute committed effects
    -> observe again
```

The result categories above are conceptual, not new public Rust API
declarations. An authority proposal cannot send a command. An eligible retry
of already accepted intent need not create another status write.

Keep one copy of FM policy. Kubernetes planning must not duplicate it, and the
native adapter must not run another autonomous `ProcessFm` decision task.
A standalone process driver may use the same core with in-memory acceptance;
that does not grant the standalone driver durable recovery.

Extend the existing [evaluator](../kuberic-operator/src/plan.rs) and reconciler
dispatch rather than add another orchestration framework. Keep Kubernetes
resource/routing predicates there and invoke shared FM policy for native
authority decisions. These are ownership boundaries, not a requirement for a
new trait or subsystem per table row.

Native events enqueue the same reconciliation path. Preserve request ownership
and backpressure; coalescing wakeups must not discard otherwise unrecoverable
evidence.

The Node adapter has its own narrowly scoped authority watch, not another FM
decision loop. Watches/requeues trigger direct parent validation before local
authorization; they do not carry a durable grant. Derive the predecessor from
the surviving native session and the successor from committed owner fields.
The [restart design](operator-restart-design.md#node-side-authorization-from-kubernetes)
defines the extension boundary, API failure, stale observation and pending
attempt handling; these are not an RA-local successor state machine.

## 4. Authority and lifecycle rules

Use the existing KubericSet as the single durable boundary. Its UID identifies
the lifetime; resourceVersion is an opaque CAS token. Reuse exact allocation
and resource bindings. The selected state contract retains only:

- The current owner fence and native generation.
- Completed configuration C: epoch, Primary and exact active identities.
- One accepted successor T and the outstanding repair identity/anchor.
- Essential native deletion and positive physical-cleanup receipts.

Derive roles, permitted execution modes and progress from that authority and
observations. Do not serialize `State`, socket/task handles, full native
inventories, callback transcripts or RA phase cursors. Retry pacing and attempt
timeouts stay local; uncertainty cannot allocate another epoch or erase T.
Native failures remain action-specific and explicit.

Disposable observations are not necessarily discardable between
reconciliations. Retain bounded session-local frozen descriptions, native
outcomes and correlated request ownership until their obligations resolve.
CAS delays/conflicts must not replace an accepted command's endpoint/LSN
fields with a newer inventory or lose its actual completion. Cached evidence
does not authorize an uncommitted proposal. If evidence is lost before its
native reconstruction/replay cut is qualified, block rather than invent
success. This is neither durable raw-wire history nor recovery authority.

Commit exact intent before its command or destructive report acknowledgement.
Commit proven completion before effects depending on the new C. Resolve an
ambiguous API write by directly reading the same parent, not by assuming failure
and allocating again. Diagnostic writers must preserve canonical authority.

New lifetimes use a stable FM discovery Service, bound by exact
UID/address, with a fenced EndpointSlice for the current operator listener.
Service routing is discovery, not native admission or writer fencing. Original
Node addresses and peer topology remain unchanged.

Separate the immutable advertised discovery address from disposable concrete
listener binding. The native runtime now accepts an explicit session-local
`ListenerBinding::Forwarded` pairing of a reserved socket and the exact advertised
address. Ordinary sockets remain direct bindings and must match
`config.fm.address`; address inequality does not implicitly opt into forwarding.
Forwarding must preserve original Node source IPs and native bytes. Concrete
binding validation does not alter identity/incarnation/generation checks or
original peer topology. Listener IP/port is not another persisted authority
field. The production operator reserves a concrete Pod-IP listener separately
and binds its advertised address from the owned discovery Service's ClusterIP.

Derive provisioning, native-control and cleanup-only modes:

| Mode | Rule |
|---|---|
| Provisioning | Finish permitted original bindings/configuration publication before requiring all Nodes; absence of C does not prove no native command ran |
| Native control | Admit the current FM owner and obtain required native evidence before replica/configuration work |
| Cleanup-only | Complete native deletion receipts with no T/repair permit fenced physical/Kubernetes cleanup without reconstructing an FM or reconnecting retired Nodes |

For cleanup, the original supervisor retains the exact lifetime report.
A read-only observer validates it; the reconciler commits the compact receipt
before an explicit child-fenced effect releases report retention. Pod absence,
socket closure, elapsed time and a lost FM task handle are not cleanup evidence.

The detailed [state contract](operator-restart-state.md) remains canonical;
this roadmap does not introduce a second schema.

## 5. Implementation sequence

### Step 1: refactor the existing FM policy

Start with a handoff proposal/acceptance seam: extract deterministic handoff
validation and native request construction, then have the existing standalone
state/driver accept the result in memory. Retain one policy implementation,
frozen descriptions and the current execution path. Leave CRD, discovery and
recovery admission unchanged.

**First-slice exit:** evaluating without acceptance changes no authority and
produces the same intent. Acceptance allocates one epoch; duplicate requests
remain idempotent and in-flight retargeting is refused. Exact retries and only
the matched final completion preserve their current behavior. Existing fatal
timeouts and restart refusal remain unchanged. No upstream fube contract is
needed.

The preparatory seam is implemented by `State::propose_switchover` and
`State::accept_switchover`. The standalone runtime explicitly plans and accepts
in memory; the existing `request_switchover` entry point remains a compatibility
wrapper. Proposals retain the exact native baseline and reject changed
membership or deployment/FM authority. Matching accepted duplicates do not
advance authority or retry clocks. No CRD or restart capability is added.

Final handoff replies use `State::propose_switchover_completion` and
`State::accept_switchover_completion`. Planning validates exact native evidence
without advancing completed membership or clearing retries. Acceptance
revalidates the original FM authority, completed baseline and frozen handoff
before updating membership and retaining the exact completion for replay.
The standalone observation path accepts in memory; retained duplicates cannot
clear newer pending work.

Verified application-host loss also uses `State::propose_app_host_loss` and
`State::accept_app_host_loss`. Primary failover and Secondary removal are
planned without mutation, revalidated at acceptance and accepted before the
report ACK. Exact retained reports cannot overwrite current intent, including
after candidate redirection. Both seams share original FM-authority fencing.

Final loss-reconfiguration replies use `State::propose_app_host_loss_completion`
and `State::accept_app_host_loss_completion`. Planning validates the exact
survivors/current candidate and computes the fresh repair identity without
advancing completed membership or enabling repair effects. Acceptance
revalidates the original FM authority, completed baseline, frozen intent and
predecessor report before completing the configuration and accepting repair
allocation together. Allocation failure cannot partially change Primary or
clear intent; retained duplicates cannot overwrite later repair work.

Native candidate redirection uses `State::propose_candidate_change` and
`State::accept_candidate_change`. Planning validates an issued failover's
exact original-channel recommendation without allocating another epoch,
consuming its redirection budget or resetting retries. Acceptance revalidates
FM authority and frozen intent, then retains the exact request/acknowledgement
for replay. The native observation path encodes its ACK before acceptance;
acceptance also validates outbound encoding before mutation. RA remains the
candidate/history authority. Genuine unequal-history native qualification
remains deferred; this seam preserves the existing scripted handler coverage.

Bootstrap and repair admission use `State::propose_admission` and
`State::accept_admission`, with the same authority fence. Proposals require
actual native creation/build completions; repair also requires predecessor
deletion. Acceptance freezes the exact request but does not advance completed
membership. Dispatch preserves wire validation and retries; only the final
native configuration reply admits the members.

Their final replies use `State::propose_admission_completion` and
`State::accept_admission_completion`. Planning preserves the completed baseline,
pending retries and predecessor/fresh identities. Acceptance revalidates
authority, exact intent and retained repair evidence before completing
membership, retiring the predecessor report and advancing repair identities.
Exact retained duplicates cannot clear later work.

Create/build/delete replies use `State::propose_lifecycle_completion` and
`State::accept_lifecycle_completion`. `State::propose_observation` validates
bootstrap reports, native evidence and justified ACKs through one typed
decision envelope; `State::accept_observation` revalidates and records/accepts
them before returning a reply. Notifications do not need separate policy
proposal types. Actual outcomes and exact retained replay, not incidental
inventory or endpoint reports, discharge native work.

`State::propose_operation` selects commands without accepting admission,
marking deletion or changing retry clocks. `State::accept_operation` freezes
eligible intent and the exact command; `State::poll_operation` manages only
local retry/timeout bookkeeping. Shutdown uses the same explicit
proposal/acceptance boundary against completed membership. The existing
`State` facade retains accepted authority, native evidence and session-local
execution records; immutable planning, acceptance and execution bookkeeping
are distinct APIs, not a serialized or restorable `State`.

The standalone driver explicitly plans and accepts operations, observations
and shutdown in memory, then executes native effects. Existing `reconcile`,
`observe` and `request_shutdown` entry points remain compatibility wrappers.
Shared validation and policy are independently evaluable without a socket or
Kubernetes client. Current fatal timeouts, original-channel ownership and
fresh-only/restart refusal remain unchanged.

**Exit:** focused core/wire and real-process tests preserve native semantics,
exact retries, final-completion barriers and existing owned shutdown. The core
is independently evaluable without a socket or Kubernetes client.

**Exit verified for the supported fresh profile:** focused
reconciliation/controller/wire/teardown suites, the full real-process suite
with `--test-threads=2`, formatting and workspace Clippy pass. Real-process
validation covers bootstrap, handoff, application-loss repair, interrupted
build/admission refusal, quorum/progress refusal and owned teardown.
Default-parallel process behavior and genuine unequal-history candidate
redirection are not newly qualified. No CRD, discovery, fube protocol or
restart capability is added by Step 1.

### Step 2: make the Kubernetes reconciler the sole FM authority writer

**First slice implemented: fresh-session handoff CAS.** Reuse the existing
`status.switchover` receipt for the exact accepted source, target and epochs.
The operator's scoped `AuthorityView` validates that receipt against its parent
UID/revision, frozen cohort and completed baseline. Native proposal preparation
retains exact session-local descriptions without accepting a handoff. The
reconciler commits the receipt before a separate, revalidated execution plan
can accept it in the original native session. Conflicts reobserve; ambiguous
acceptance writes directly read the same parent and require the exact committed
status before proceeding. Actual final completion updates the receipt and
completed Primary/epoch by CAS before client routing.

This slice also fences `Blocked` against the original observation rather than
borrowing newer resource revisions, retains handoff authority during failure,
and permits deletion to finish a handoff accepted before native execution.
Focused tests cover conflict, committed and uncommitted ambiguous writes,
completion-before-routing, competing pure proposals, stale execution/blocking,
and the deletion window. Existing core/native-wire suites and the full
real-process suite at `--test-threads=2` pass.

**Publication-completion slice implemented.** Bootstrap admission, successful
application-loss reconfiguration and final repair admission now share the
handoff's completed Primary/epoch projection gate. The reconciler commits that
projection before new dependent client routing or endpoint publication.
Same-Primary Secondary repair keeps its already-valid route and endpoint;
configuration-epoch updates still pass through CAS. Conflicts do not publish
uncommitted completion, lost replies reobserve committed status, and an
unchanged selector cannot bypass a newer native configuration's commit.
Focused tests cover those windows and stale completion/routing, and affected
real-process controller journeys pass at `--test-threads=2`.

**Cleanup receipt/retention slice implemented.** `PodProcesses::observe` reads
and caches exact termination evidence without Kubernetes mutations. The
reconciler installs cleanup-report retention before publishing each original
Node's configuration. Teardown initializes compact `nativeDeleted` and
`cleanupConfirmed` sets; native deletion completion is committed before Pod
deletion, and a validated original-Pod cleanup receipt is committed before a
separate UID/resourceVersion-fenced retention-release effect. Foreign
finalizers remain intact. Missing, edited, failed or foreign evidence cannot
release retention. Mock tests cover read-only observation, CAS conflicts/lost
replies, stale child revisions and edited receipts; affected real-process
controller journeys pass at `--test-threads=2`. Effect dispatch is boxed to
bound async-frame stack use, with ordinary test stacks passing.

**Exact native authority projection slice implemented.** The shared FM core
exposes `State::authority_projection`: completed membership with exact replica
IDs/instances, accepted bootstrap/handoff/loss/repair-admission intent, and
retained predecessor/successor/deletion lineage. It reads accepted records, not
phase-based guesses or original allocation identities after repair.
`Status.completed_configuration` exposes the same exact completed membership
to observers. Publication validates its epoch, Primary and original identities;
the handoff `AuthorityView` also requires its exact three-member baseline or
matched final configuration.

Focused tests distinguish Ready Idles from completed members, retain C while T
is accepted, exercise repeated repaired incarnations and RA-selected
redirection, and reject inconsistent native membership. The core/operator/wire
suites and full real-process suite at `--test-threads=2` pass. Native frozen
descriptions and original request ownership still require session-local
retention; semantic projections cannot reconstruct endpoints/LSNs.

**Versioned authority/native acceptance implemented for fresh lifetimes.**
The first allocation CAS initializes `status.nativeAuthority` with version 1,
the original process holder/instance/generation, empty C and bootstrap T.
The expanded `AuthorityView` checks the combined parent, exact completed
membership, accepted intent, repair lineage, handoff and teardown records.
Canonical Primary/epoch/membership survive routing withdrawal, failure and
teardown. Marker-less old allocations are not imported.

Kubernetes `ProcessFm` now retains immutable native proposals and their original
RPC obligations instead of autonomously accepting work. The existing evaluator
and reconciler commit bootstrap/loss/redirection/repair authority, actual
completion and individual native-deletion receipts before granting dependent
commands or ACKs. Unchanged exact retries need no redundant status write.
Ambiguous authority writes require a same-parent read proving the exact status.
Owner changes fence native and failure effects without clearing canonical C.
Standalone FM execution retains local acceptance of the same shared policy.

Targeted native callbacks wake the existing Controller queue using
`kube-runtime`'s `unstable-runtime-reconcile-on` feature; periodic requeues still
cover deadlines. There is no second orchestration framework or durable State
checkpoint. Native evidence, reservation/session ownership and full cleanup
reports remain in memory and are not recovery authority.

Generated structural CRD/CEL rules were accepted by an owned Kubernetes API.
Server-side status dry runs accepted valid intent shapes and rejected
incompatible epoch/candidate fields. This schema check is distinct from the
deployed stable-discovery qualification below.

**Listener separation implemented.** Direct and explicit forwarded bindings
share the same native driver and acceptance barriers. Native-wire tests cover
bootstrap, retries, scripted redirection/repair and owned deletion through
distinct advertised/bound addresses. A real-process controller journey uses a
source-preserving TCP forwarder for bootstrap, handoff, Primary application-loss
repair, further handoffs and positive original-owner cleanup. This qualifies
listener separation independently of Kubernetes and does not qualify native restart.

**Stable discovery implemented for fresh lifetimes.** Allocation begins with
no advertised FM endpoint; the reconciler creates a selectorless IPv4 ClusterIP
Service and atomically commits its UID/address before creating the FM
EndpointSlice or publishing original Node configuration. There is no placeholder
native endpoint or second allocation when that write conflicts or loses its
response. Local original reservations permit this binding, not status adoption.
The EndpointSlice is projected from the reserved listener and committed
holder/instance/generation, with its Service UID attached. Missing/replaced bound
Services, changed owner/listener projections and additional unowned slices
block rather than rebind or silently overwrite authority. UID/resourceVersion
revalidation fences stale projection effects. Discovery resources remain through
native deletion, original physical cleanup and FM joining, then are deleted
before parent finalization.

Conflict/lost-response and changed-discovery regressions pass, together with the
real-process controller journeys at `--test-threads=2`. All seven owned KinD
journeys pass through actual Service/EndpointSlice routing: bootstrap, early
deletion, staggered shutdown, Primary loss, Secondary repair, copy-held repair
and repeated handoff/crash composition. Deployed drivers check committed
Service identity, distinct listener projection and absence of discovery
resources after parent finalization. This qualifies fresh original-owner
execution, not reconnect or restart.

**Child projection barriers implemented.** Original Pods, ConfigMaps, client
and FM Services, and the FM EndpointSlice carry a writer holder/instance/
generation fence in addition to lifetime ownership. Client routing also carries
the native-completed publication epoch, advancing it even when a same-Primary
repair leaves the selector unchanged. Missing/incompatible fences and child
publication newer than the observed parent are rejected, not backfilled.

The existing evaluator can select a metadata-only child CAS barrier for the
committed writer when an older term remains on an exact original child.
It preserves selectors, immutable configurations, finalizers and native state.
Normal effects and `Blocked` require matching child fences first. The FM backend
pins first-observed effect scope across facade recreation; this local safety
pin cannot reconstruct authority or admit a native session. An unadmitted
replacement can still perform owner-preserving diagnostic withdrawal in that
first scope, but cannot borrow a subsequently observed owner or child revision.

Adversarial mock tests pause routing, `Blocked` withdrawal and cleanup-retention
release after their last observation. A simulated parent-owner change and
metadata CAS barriers make those queued writes conflict; successor projections,
positive receipts, foreign finalizers and canonical C remain intact. This is
Kubernetes fencing qualification, not an actual native owner handover. The
real-process controller journeys pass at two threads, and owned KinD repeated
handoff/crash composition and staggered cleanup pass on ordinary stacks.
Public effect dispatch is boxed to bound direct-library callers' async frames.

The current original-owner fence does not negotiate native takeover or fence an
old TCP session at the Node. Backend-local caches cannot become recovery
authority.

Keep fresh-only admission and explicit restart refusal while upstream
cross-session recovery is unavailable. Persisting authority is necessary but
does not make native progress reconstructible.

**Exit:** mock API tests prove CAS conflict/ambiguous-write handling,
commit-before-effect, partial provisioning and receipt-before-retention-release.
Hold native evidence across delayed/conflicting acceptance without changing
exact retries or issuing a premature destructive ACK. Resume a paused old
worker through `Blocked` after takeover and verify no new-owner mutation,
session invalidation or canonical C clearing. Test distinct advertised and
bound listener addresses with unchanged native identities/topology.
Real-process and owned KinD journeys preserve current bootstrap, handoff,
application-crash repair, routing and teardown behavior.

### Step 3: establish the minimum fube recovery capabilities

**Extension refactor implemented; recovery remains gated.** Shared RA/Node
exposes `FmAuthority` and serialized `with_generation_state` integration.
Kuberic implements owner/candidate/round and bounded pending-attempt policy.
RA retains native maximum proposals, matching updates, receive lower-bound,
queued rechecks and LFUM/send processing, without an RA-local successor grant.
The first Kuberic recovery cut requests a fresh generation/LFUM barrier as
profile policy; normal SF FM failover can reload its persisted generation.

Native RA tests separate generation semantics from host-authority decisions.
Kuberic tests own exact grant restrictions and original-upload completion
across source handover. The native-wire empty-Node fixture keeps the old socket
and LFUM request alive while replacing the trusted host source, then rejects
stale traffic and completes requests on their original Links. Frozen uploads
are never retargeted to a different source. This is not a qualified
original-process handover. The standalone runner still has no candidate
listener or recovery opt-in; Kuberic's restart refusal is unchanged.
See the [upstream extension's exact scope](../fube/docs/cluster/MinimalFmCluster.md#fm-authority-extension).

**Selected integration: direct Kubernetes observation, not grant files.** The
`kuberic_node::observer::NodeAuthority` pins the original cohort/Pod UID,
validates canonical authority through shared `kuberic-api`, and re-reads the
parent before each explicit local grant. It retains a bounded owner high-water
mark and exact pending attempt, including an ambiguous local reply. New grants
require stable full 3/2 membership; bootstrap, teardown/cleanup-only, repair,
in-flight intent and same-holder generation-round recovery remain blocked.

Kuberic now owns the `kuberic-node` host crate and its configuration, native
session/process composition and `kuberic_node::authority` delivery boundary.
It uses fube Node/RA/RAP/Hosting, ingress and transport libraries directly, not
the standalone `fube-node-runner`. The node crate also builds
`kuberic-node-host`, retaining the existing supervisor and positive cleanup-report
boundary. No upstream runner-specific owner hook is needed. The generic
extension seam remains in fube, its implementation/pending policy belongs to
Kuberic, and native generation processing remains in fube RA.

The mockable interface, bounded request channel, deadlines and retry policy
belong to Kuberic. `observer::run_host` composes the independent API observer
with its original live Node without API I/O on the native drive loop.
Startup-only authorization does not authorize later operator owners.
Mock-backed adapter tests record effects and inject API failures; host tests
exercise actual native exact-grant checks and channel cancellation.

The deployed observer/access integration is the only KubericSet path. The operator
owns the per-set ServiceAccount/Role/RoleBinding and explicitly projects read-only credentials;
list/watch use the exact parent-name field selector. Access resources participate
in child CAS barriers and positive-cleanup ordering. The supervisor forwards only
the required UID/API environment; the host inherits stdout/stderr without a
supervisor relay. There is no opt-in
or older token-free compatibility mode. Standalone native process tests use the
native driver without a Kubernetes binding; they do not model API observation.
Mock tests cover stale events, watch expiration, API outages, access drift,
frozen bindings and owner barriers. The isolated KinD authority journey verifies
the three actual Node observers, scoped credentials, data use and cleanup.
Candidate sessions/takeover remain unimplemented. No grant file, grant ConfigMap,
PV/PVC or Kubernetes dependency in fube is introduced.

Work against fube's supported external-Node profile, not its local FM manager.
The [R1-R6 contract](operator-restart-state.md#5-reconstruction-contract-required-from-fube)
remains the dependency checklist:

Agree the full contracts upfront, but maintain a per-cut dependency and
qualification matrix. Stable-cohort recovery needs its exact native basis and
subsequent ordinary work/shutdown, not every interrupted-lifecycle replay case.
Interrupted create/build, redirection and teardown recovery can remain separate
gates; never weaken strict descriptions or stale-owner handling to obtain the
smaller milestone.

| Capability | Required for Kuberic |
|---|---|
| R1/R2: admission and observation | Authorized newer FM takeover even with the old socket alive; original owners survive; nonempty exact-incarnation discovery |
| R3/R4: outcomes and descriptions | Actual pending/success/failure and native-approved exact retry/completion descriptions across sessions |
| R5/R6: closure and replay | Exact deletion/cleanup obligations and bounded duplicate/stale handling without historical-success fabrication |

Reuse existing generation, LFUM, logical-target and native replay machinery.
Retain the SF-native RA/extension boundary and extend generic
Node/session integration only where the external profile lacks the required
contract. Existing disconnected local shutdown is a foundation, not
proof that all composed closure cuts are qualified.

The authority-delivery policy is the Node adapter's direct validation of
KubericSet authority, with the reconciler remaining its sole writer. Before
enabling recovery, define its supported profile/version and qualify wrong/reused
parent UIDs, stale watches, API outages, exact local authorization, pending-grant
owner changes and partial handover. Later generation rounds must also match
committed authority. Neither a greater integer, a remote advertisement nor a
Kubernetes Lease alone authorizes a Node to accept the new FM. API credentials
do not authenticate native TCP peers; plain control TCP remains trusted.

No new fube persistence engine, Kubernetes dependency, production FM service or
protected replicator/provider method change is required for this failure model.
Step 3 can proceed alongside Steps 1-2, but its absence must not block the
controller refactor or be concealed by a success-shaped fallback.

**Exit for each advertised cut:** Kuberic's trait implementation establishes the
exact API-to-local-authorization boundary, including deferred source/session
admission, while RA retains SF-native semantics. Real-process tests establish
required handover, exact evidence, stale-owner fencing and transport-drain
contracts on the specified surviving original owners. API/watch failure cannot grant new
authority or reset a native fence. No Node readiness or authorization bitmap
is persisted. Step 4 does not wait for Step 5's full interruption matrix.
Transport reacquisition and LFUM ACKs alone do not
satisfy any gate that requires native outcomes.

### Step 4: enable stable-cohort operator restart

Start with a fully admitted 3/2 partition, no accepted in-flight T/repair, and
all required original owners alive. Load retained authority, claim a new owner,
let the Node adapters validate/authorize it through Kubernetes, establish native
fences, observe exact state and resume eligible work.

Require the relevant R1-R6 behavior for this stable recovery and subsequent
ordinary work/owned shutdown. Matching inventory alone cannot substitute for
required native completion. Unsupported in-flight or missing-owner cuts block.

**Exit:** restart the operator/FM process without replacing Pods, Nodes or
applications. Verify unchanged identities and acknowledged data, new writes,
a later handoff, old-owner rejection and positive owned cleanup. Separately
qualify Kubernetes CAS/routing fences; FM endpoint withdrawal is not evidence
that a writer stopped.

### Step 5: enable interrupted lifecycle cuts incrementally

Add only qualified bootstrap, failover/redirection, repair, handoff and teardown
cuts. Replay the accepted semantic intent without another allocation or weakened
description checks. Keep native GetLSN/quorum and final RAP completion barriers.

Test commands accepted but not observed, locally completed work with lost
replies, held real copy/role callbacks, repeated recovery and stale completions.
For receipt-complete teardown, qualify cleanup-only recovery without fresh
native admission, including report retention across operator loss.

**Exit:** each advertised cut has exact outcome/receipt and crash-window
evidence. Unimplemented cuts remain explicit; there is no blanket restart claim.
Genuine responsive unequal-history RA candidate-redirection qualification
remains separately deferred, not a prerequisite for the controller refactor.

## 6. Delivery and compatibility

Ship small, self-contained increments with targeted tests, preserving the
current supported process and Kubernetes journeys. Schema/driver changes must
keep their directly dependent tests, generated CRD and installation resources
consistent. Extend existing suites rather than create another test framework.

Enable recovery only for newly created, explicitly versioned lifetimes with
the required fube capability and durable contract. Do not reinterpret existing
fresh-only deployments as recoverable. State migration and
automatic operator-image upgrade are separate work.

Use the [feature-parity tracker](feature-parity.md) to record proven capability,
not implementation milestones. Whole-Node/Pod replacement, durable application
storage, resize, rolling upgrades, data-loss policy and lost-authority/etcd
recovery remain out of scope.

**Step 1's handoff, application-loss and admission seams are implemented**, not
the full FM refactor. Continue with the remaining decision boundaries and acceptance
coverage before starting durable reconciler integration. Upstream recovery
remains a separate gate.
