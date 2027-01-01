# Restart-safe operator and FM ownership

**Status: general restart recovery remains proposed.** The [schema 2 healthy
restart cut](replica-manager/reconfiguration.md#healthy-admitted-membership)
is a separately gated exception. Fresh lifetimes now persist
versioned C/T/repair authority and use reconciler-controlled native acceptance.
Stable FM discovery and explicit advertised/bound listener separation are
implemented for fresh lifetimes, together with mutable child writer barriers.
All KubericSet lifetimes run the read-only Node authority observer with
operator-managed scoped credentials.
Cross-session recovery for the fixed-Node profile remains unimplemented. This addresses GAP-01 in the
[feature-parity tracker](feature-parity.md). Current deployments remain subject
to the [existing restart contract](../kuberic-operator/README.md#restart-and-shutdown-contract).
This document adds no recovery capability and requests no immediate runtime
qualification work.

## Decision summary

Persist the minimum non-reconstructible FM authority on the existing
KubericSet. Drive progress through Kubernetes watches, native observation events
and requeues. Re-observe resources and native owners on every reconciliation;
do not checkpoint the FM process or introduce a general operation/event journal.

Use CNPG's target/current intent and observation-driven controller pattern,
including instance-side observation of Kubernetes authority. A Kuberic-owned
Node adapter reads/watches its exact KubericSet and supplies local authorization
through a Kubernetes-independent fube extension trait; it does not trust a
replacement operator because its TCP connection arrived. Fube RA must preserve
native SF semantics. Kuberic owns the trait implementation and its authority
policy, not a second RA generation algorithm. No grant file, grant ConfigMap or
Node PV is part of this design. The extension boundary is implemented;
candidate-session recovery remains gated.

Retain SF's exact configuration epochs, membership and native completion
barriers. A separate FM-state CRD is not the default design. Persist new
authority before issuing its effects, not every intermediate observation or
callback. Node-side API observation/local authorization is implemented;
cross-session native admission remains gated.

Follow ordinary SF FM's persisted-partition-state and retry model. Do not copy
its storage engine, implement a second replicated database, or treat every
operator restart as an empty-store FM rebuild.

Use one pure FM decision core behind the Kubernetes reconciler, with separate
native and Kubernetes effect adapters. The fresh Kubernetes `ProcessFm` now
retains exact proposals/RPC obligations until the reconciler grants execution;
it is not an autonomous FM wrapped in persistence callbacks.

The target remains one volatile partition, fixed target/minimum 3/2, and the
same original Pods and Node/RA/RAP/Hosting/application owners. Operator-only
restart does not inherently require persistent application storage: surviving
applications retain their volatile data. Losing those owners is a different
failure.

## 1. Design basis

The chosen approach combines CNPG-style target/current convergence with SF's
native configuration authority and completion barriers. Kubernetes provides
metadata durability; native replica quorum remains independent.

Detailed evidence and approaches not selected are maintained separately:

- [Service Fabric FM storage and recovery](background/operator-restart-research.md#service-fabric-fm-state-and-recovery).
- [CNPG intent and observation-driven reconciliation](background/operator-restart-research.md#cnpg-compact-intent-and-reconstructed-progress).
- [Current Kuberic implementation evidence](background/operator-restart-research.md#current-kuberic-implementation-evidence)
  and [alternatives not selected](background/operator-restart-research.md#alternatives-not-selected).

## 2. Recovery problem

The existing KubericSet is the place for minimum authority, but current
observed status, backend ownership and native transport do not yet provide a
restart contract. Recovery needs accepted intent before effects and repeatable
native observation/completion, not a checkpoint of controller memory.

Example: native handoff A-to-B completes, but the operator crashes before its
status projection records B. A replacement must neither republish A nor
bootstrap a new partition. It needs the accepted A-to-B configuration and
native completion reconciliation.

The answer is a small explicit authority contract plus repeatable observation
and native recovery, not a larger dump of diagnostic status.

## 3. Minimum durable authority

### 3.1 Storage placement

Keep canonical authority on the namespace-scoped KubericSet, reusing its
accepted allocation/bindings and adding a small versioned native-authority
section where needed. The object's UID is the lifetime/store identity;
`resourceVersion` is the CAS token. Do not add a separate `KubericFmState`,
event log or generic operation-resource family by default.

Existing phase, endpoint, `primaryNodeId`, target request and handoff receipt
fields remain the user-facing interface. A request is not an accepted native
configuration: the controller validates it against current authority and
atomically accepts a configuration intent before issuing native work.

All authoritative updates use the same parent-object CAS boundary. Diagnostic
status refresh must preserve canonical authority and pending intent; it must
not overwrite them from a stale observation. Only write status when the
meaningful value changes, not for each poll or native retry.

Status remains controller-owned. Direct administrator target patches are
trusted administrative operations, as with the existing API. Kubernetes RBAC
cannot protect individual status fields: do not claim that granting status
write permission grants access only to the target field. If untrusted
delegated promotion access is later required, design field validation or a
separate request interface then; do not introduce a second authority store
preemptively.

The Node adapter consumes this same authority through the Kubernetes API; it
does not persist another grant record. No PV/PVC, Node-local durable store or
projected grant file is needed for operator-only restart. Standard projected
ServiceAccount credentials authenticate API access; they are not an FM grant.
Original Node/RA/RAP/Hosting/application state and native admission fences
remain in memory on the surviving owners. Restarting those owners is not
covered by this storage model.

### 3.2 Retain a fact only if it cannot be safely reconstructed

The [persisted-state contract](operator-restart-state.md) defines
field names/types, ownership, commit points, reconstruction/removal rules and
a complete disposition of the current FM `State` fields. Its versioned
authority/CAS boundary is implemented for fresh original-owner lifetimes;
its cross-session discovery, takeover and reconstruction contract is not.
The table below summarizes its semantic minimum; avoid duplicating fields
already retained by allocation or exact-UID-bound immutable configuration.

| Group | Minimum durable facts and reason |
|---|---|
| Lifetime | Existing accepted deployment/partition, logical FM identity, original Node/Pod bindings and schema version; names alone cannot authorize adoption |
| Control-owner fence and native round | The committed Kuberic owner token/term and native generation candidate/floor; the extension adapter maps them to session admission without treating a generation as a native leadership lease |
| Completed configuration C | Exact native-completed epoch and current membership/incarnations; a Primary name is not a membership proof |
| Accepted configuration/replica intent T, when different | One frozen semantic successor: kind, PC/CC epochs, target membership or fresh replica allocation, and its baseline; needed because native effects may outlive the controller |
| Non-derivable fences/bounds | Incarnation-allocation high-water or per-transition redirection budget only when not implied by retained C/T; restart must not permit identity reuse or reset a safety bound |
| Irrecoverable boundary evidence | Compact native/physical-cleanup receipts only where acknowledgement or resource deletion would remove the last reconstructible evidence |

The concrete contract reuses the existing epoch/Primary fields as part of C
for version-1 lifetimes. It derives roles, PC membership, replica allocation
high-water and redirection counts instead of adding independent copies.
Following native FM pending-action behavior, retry clocks and per-attempt
timeouts remain local. There is no persisted command deadline or timer-created
terminal hold. A late Kubernetes write does not invalidate a still-current,
proven native completion; see the
[source-grounded retry policy](operator-restart-state.md#31-match-native-fm-pending-action-behavior).

`C == T` (or no T) describes an admitted stable configuration. `C != T`
describes accepted work still requiring observation/native completion. Repair
can also retain a fresh replica intent before it becomes voting membership.
This is the SF equivalent of CNPG's target/current separation, not a reduction
of an SF failover unit to two node names.

Once T is accepted, a later target request cannot abandon it or cause a second
epoch allocation. Finish or explicitly block that native transition first,
then evaluate any subsequent request against the newly completed C. Retain the
existing epoch-fenced handoff semantics rather than copying CNPG's ability to
reset an absent target.

T stores normalized semantic fields, not a serialized outbound message. Derive
the native body from C/T plus exact immutable configuration and allowed fresh
native observations. Freeze any protocol-significant field that cannot be
re-derived unchanged. Refreshing an endpoint must not silently alter an
already accepted command.

Keep the following out of authoritative persisted state:

- Full native reports/inventories, LSN samples and copied RA phase state.
- Every callback result, per-Node upload ACK, retry count, send timestamp or
  "next workflow step" cursor.
- Wire envelopes, raw message bodies and durable copies of in-memory
  completion/candidate-report replay deques.
- Resource counters, Pod readiness/IP snapshots, conditions and derived phase
  used as substitutes for live observations. Diagnostic copies may exist,
  but they are not recovery authority.
- Sockets, task/child handles, PIDs, local admission caches and relative clocks.

This minimization depends on an explicit fube observation/replay contract.
If a needed fact cannot be re-queried/replayed after a new session, it is not
reconstructible. Either add that native capability or retain the smallest
semantic receipt before acknowledging/discarding the fact. Never omit required
evidence merely to claim a smaller schema.

Existing exact-replay caches may remain bounded in memory. Across a restart,
derive outcomes or stale rejection from C/T and native replay; persist a
dedicated replay key/result only if a concrete protocol obligation cannot be
met that way. No unbounded historical-operation or inventory collection is
part of this design.

### 3.3 Initialization, deletion and missing authority

Install the existing parent finalizer, then CAS accepted lifetime intent before
native effects. Reconcile deterministically named support resources from the
parent UID. Observe and freeze the FM discovery Service/Pod bindings before
publishing native configuration. An incomplete allocation may converge support
resources but cannot start native replicas.

A lost status-write response is resolved by reading the same KubericSet UID;
it must not create a second deployment, partition or replica allocation.
Changed accepted spec or inconsistent bindings block.

Keep the parent and its authority through native and physical cleanup.
Persist a compact receipt before releasing any child retention that would
erase its last evidence. Remove the parent finalizer only after the existing
positive lifecycle contract is satisfied; no second store-object finalizer
is needed.

If established authority is missing, corrupt or incompatible, block. Do not
rebuild it from `primaryNodeId`, endpoint strings, Pod readiness or resource
names. Parent recreation, etcd data loss/rollback and recovery from backup
require a separate lost-authority design; restarting a process is not
authorization to run SF-style empty-store rebuild.
The supported failure model assumes Kubernetes has retained committed writes.
It does not promise detection of every coordinated metadata rollback.

## 4. Watch-driven reconciliation and commit-before-effect

### 4.1 The control loop owns progress

Use the existing Kubernetes reconciler as the high-level FM driver. Watches
enqueue a KubericSet key; they do not carry indispensable workflow state.
After restart, initial list/watch synchronization queues existing sets even
when no new user edit occurs.

Observe the KubericSet, exact owned resources and original native owners, then
evaluate the next bounded convergence action:

```text
KubericSet/child watch, native event, initial list, or timer
    -> enqueue exact set UID/key
    -> observe desired intent + Kubernetes resources + native reality
    -> validate AuthorityView and derive the permitted execution mode
    -> evaluate FM policy and resource/lifecycle predicates
    -> CAS new authority only if a decision/completion must be retained
    -> ensure the already-accepted native/resource effect
    -> wait for observation change or requeue deadline
```

In addition to KubericSet, Pod, ConfigMap and Service watches, bridge native
report/completion/control-loss notifications into the same queue. Kubernetes
watches cannot observe an RA transition that does not change an API object.
Use bounded requeues for native retries, quiet in-flight work and deadlines.
Watch delivery is a latency optimization, not the sole correctness mechanism.

The transport adapter can own sockets and native retry/receive plumbing.
Fube RA/RAP/Hosting continue their own native work. Neither adapter becomes a
second autonomous high-level controller that selects new FM authority outside
the KubericSet reconcile/CAS path.

Coalesce queue notifications only when their facts remain re-observable or
replayable. Preserve correlated native request ownership/backpressure; do not
drop an unrecoverable report because another queue notification already exists.
No native callback requires a status patch unless it changes C/T, an essential
fence, or irrecoverable boundary evidence.

### 4.2 Commit decisions, not a workflow transcript

For a new authority decision, use an explicit commit gate:

```text
observation + committed C/T
    -> validated next C/T or essential receipt
    -> compare-and-swap KubericSet status
    -> issue effects dependent on that accepted decision
```

Effects already justified by committed intent need no new "sent" write before
every retry. This applies to bootstrap, loss handling, candidate redirection,
repair allocation, handoff and deletion, not just a restart method.

Rules:

1. Persist exact intent before sending a command that depends on it.
2. A prepared command means "may have been sent". A successful TCP write is
   not a native completion and does not resolve a crash window.
3. Validate native evidence against committed intent. Commit a completed
   configuration, changed accepted intent or essential receipt before effects
   depending on it. Re-queryable progress stays in memory. An ACK that would
   destroy the last needed evidence requires the compact durable consequence
   first; this is not a requirement to journal every ACK.
4. On an ambiguous Kubernetes write, stop dependent effects and read the
   canonical object directly. Determine whether the exact transition committed;
   never allocate a new epoch/operation simply because the reply was lost.
5. On conflict, discard the uncommitted proposal and re-evaluate. Never merge
   two conflicting authority proposals field by field.
6. Retry or regenerate an already committed operation only while its native
   state/result policy permits it, without changing semantic identity. Fresh
   owner terms/generations are committed control-owner fences, not authority
   created by transport or reasons to mutate PC/CC or restart application Open.

An accepted C/T pair is a compact semantic plan, not an ordered queue of
messages or a general saga. Derive which native step is needed from current
observations. If a distinction genuinely cannot be reconstructed, name that
specific semantic boundary in the schema rather than adding a generic
per-step checkpoint.

Persist accepted intent and required outcome facts, not a controller retry
transcript. Use local retry pacing and bounded I/O/reconcile attempts; stalled
health does not revoke T. A proven successful completion can be folded after
an API outage without proving it happened before a controller deadline.
Native failures/timeouts retain their action-specific handling. Clock changes,
expiry and unavailable API access cannot manufacture completion, declare a
replica dead or authorize data loss.

### 4.3 One decision core, explicit effect adapters

The fresh Kubernetes path now replaces autonomous `ProcessFm` acceptance
with the following ownership boundaries. Recovery extends them with supported
native handover and observation:

| Component | Responsibility and restriction |
|---|---|
| Read-only observers | Return exact Kubernetes/native evidence with UID, incarnation and correlation context; no status writes, finalizer changes or hidden resource effects |
| Validated `AuthorityView` | One in-memory interpretation of the committed allocation/bindings, owner, C/T, handoff, repair and teardown; reject contradictions before planning |
| Pure FM decision core | Own native FM configuration policy, epoch/replica allocation and evidence validation; propose decisions without I/O or internal authority advancement |
| Kubernetes reconciler | Derive resource/lifecycle work, invoke FM policy, perform the sole authority CAS and dispatch only effects justified by committed state |
| Kuberic-owned Node authority adapter | Implement fube's generic authority/admission extension trait from read-only exact-parent observations; own Kuberic owner/session policy and pending attempts, not RA generation state; observer and extension integration are implemented, candidate-session recovery is not |
| Effect adapters | Execute fenced Kubernetes mutations or native transport/negotiation/retry work; never independently select a target, allocate an epoch/replica or advance C |

The FM core returns an authority proposal, an eligible effect justified by
existing authority, or an explicit wait/block result. A proposal is not
accepted state: the reconciler must commit it and revalidate ownership before
dependent execution. Lost/conflicting CAS results follow section 4.2.
This applies to native report ACKs and candidate redirection as well as
outbound configuration commands.

Keep FM policy in the FM core, not a second copy in Kubernetes-specific
planning or inside RA. RA still owns history/quorum analysis; RA/RAP/Hosting
retain their native execution. A standalone process driver may wrap the same
core, but the Kubernetes adapter must not start another autonomous policy task.

`AuthorityView` is validated once per observed parent revision and rebuilt
after a changed/ambiguous write; it is neither stored nor a new cache of
authority. It validates cross-field invariants and distinguishes permitted
incomplete provisioning from corrupt established state. It does not certify
current native readiness. Diagnostic code receives a derived projection,
not an unrestricted authority-mutating interface.

Resource effects include installing report retention, releasing it after a
committed receipt, publishing configuration and updating routing. Observation
and pre-effect revalidation cannot mutate these resources. Backend-local
`reserve`/allocation/cohort caches are not recovery authorization; validate
against the committed view and exact live resources instead. Those admission
caches are disposable and must not require the old process to have admitted
the set. Session-local frozen descriptions, outcomes and correlated request
ownership still need retention until their obligations resolve; losing them
requires qualified native reconstruction/replay or an explicit blocked cut,
not success reconstructed from arbitrary new inventory.

## 5. Control ownership and stable native transport

### 5.1 Elect a controller, then establish native authority

A namespace Lease can coordinate operator leadership. Claiming ownership of
each set must additionally CAS a new owner token/term into its canonical
KubericSet status. All later authority writes require the exact parent UID,
resourceVersion and owner token. Lease acquisition alone grants no native
configuration authority.

Derive and persist the Kuberic owner term and any native generation advancement
through the
[explicit mapping in the state contract](operator-restart-state.md#23-field-meanings-commit-points-and-lifetime),
which maps the owner term to a control-source instance for this external-FM
profile. This mapping belongs to Kuberic, not native RA. Owner term, native
generation, configuration epoch and data-loss epoch remain separate domains;
their integer encodings are not implicitly interchangeable.

#### Preserve native SF semantics

Native SF opens the ordinary FM on its replicated system-service Primary and
closes it on role loss. FMM/service resolution supplies its location. A normal
Primary failover can reload the persisted FM state and generation; it is not
necessarily an empty-store rebuild or a new generation round. Generation
negotiation does not elect or authorize the FM. See the
[native source evidence](background/operator-restart-research.md#generation-fencing-is-not-application-writer-fencing).

Fube must preserve these native rules within its supported profile:

| Native rule | Required behavior |
|---|---|
| Generation identity | Order the counter/owner-Node-ID pair; do not equate it with a controller term or require its owner to identify the current FM process |
| Proposal | Retain the highest proposed generation, including preprocessing before RA readiness, and return the native readiness/error result; no exact-successor grant is part of this state machine |
| Update and LFUM | Require the update to match the highest proposal, advance receive generation and obtain LFUM; an LFUM reply advances send generation only when it matches current receive generation |
| Message fencing | Reject ordinary messages below receive generation, not all unequal generations; preserve the queued entity-message recheck under the entity lock |
| Startup and system service | Preserve the separate NodeUpAck generation initialization and FM/FMM generation domains; keep unsupported FM-service epoch/abort handling explicitly gated |

Neither a fixed logical FM ID with a strictly newer sender instance nor a
requirement to finish every previous LFUM upload is a native RA successor
rule. Preserve outstanding native request/snapshot ownership, but do not add
a global prior-upload drain condition to the native generation algorithm.

For the first bounded Kuberic native-control handover, deliberately require a
fresh committed generation and its LFUM barrier on all three original Nodes.
This is conservative Kuberic recovery policy, not an SF requirement for every
FM ownership change. Generation-preserving native-control reconnect is not
enabled by this design; cleanup-only ownership still leaves generation alone.

#### Node-side authorization from Kubernetes

Follow CNPG's instance-manager pattern for authority delivery: a Kuberic-owned
adapter alongside the original Node owner observes the canonical API object,
not the operator process's socket identity. This belongs in the Kuberic Node
supervision/integration layer, not a Kubernetes client inside fube. The owned
Node host implements fube's generic authority/admission extension trait;
neither a remote native message nor an opaque file can grant authority.

```text
read-only KubericSet observation and direct validation
    -> Kuberic-owned extension implementation and local admission state
    -> generic fube Node/control-session integration
    -> unchanged SF-native RA generation and entity processing
```

The trait carries native identity/session/generation context, not Kubernetes
objects or owner records. Kuberic owns parent/cohort bindings, owner high-water
marks, exact candidate/round restrictions, pending authorization and retry
policy. The observer performs asynchronous API I/O outside native processing;
admission uses its explicitly validated local state, not blocking API calls
inside RA or its locks.

Apply the extension at control ingress and deferred source/session admission,
not only when accepting TCP. Candidate traffic remains negotiation-only until
the native fence is established. Source/session activation and receive
fencing must leave no unauthorized-admission window; preserve native queued
generation rechecks and already-running commits. The extension cannot alter
proposal ordering, quorum/history analysis, replica epochs or native completion.
Fube owns the generic integration and native lifecycle/protocol, not a built-in
Kuberic successor state machine.

Preserve explicit FM-versus-peer provenance through queued reconfiguration
and dispatch, even when both roles share a Node identity. Peer membership
cannot exempt FM-origin work from the deferred policy check. Common ordinary
FM source/domain/receive-floor and host-policy checks share one locked RA
helper; transport/header shape and profile/lifecycle checks remain outside it.
Keep native stale outcomes and equal-or-higher generation semantics.

The unextended native path must not require Kuberic grants. Its host still
supplies the native authority/provenance boundary; removing RA-local grant
policy is not a permissive fallback for arbitrary remote FM adoption.

Give that adapter Kubernetes credentials with `get`, `list` and `watch` scoped
to its namespace and parent name, using the matching name-field selector for
list/watch. Validate the configured parent UID and exact original Node/Pod
bindings: RBAC name scoping does not prevent parent name reuse. The adapter has
no status, child-resource or Lease write permission. Unlike CNPG's broader
instance controller, it is not another status writer or PostgreSQL-style
primary-election actor.

Node authority observation is required, with no opt-in flag or compatibility
mode. Following CNPG, the
operator creates the per-set ServiceAccount, exact-parent Role and RoleBinding
before Pods. Automatic token mounting stays disabled; the Pod explicitly
projects the rotating token, namespace and cluster CA. Access children carry the
same owner/writer CAS fences as other mutable projections and are deleted after
positive original-Node cleanup.

Use initial list/watch and requeues to wake the adapter; directly read and
validate the parent before applying a new local authorization. Observations
and authorization effects are separate steps. Match the schema, lifetime,
logical FM ID and original bindings, and require the current committed
`owner.holderId`/`instance`/`generation`. Obtain the exact predecessor from the
adapter's live admitted session and actual native generation state, not by
inventing a prior owner from a counter. The Kuberic trait implementation
authorizes only the corresponding candidate/round.
Any later generation round for the same holder must also be authorized by
its committed generation; a former owner cannot privately negotiate upward.
Derive the permitted mode from the same validated authority: receipt-complete
cleanup-only ownership does not authorize a new native FM session merely
because its Kubernetes owner term changed.

For disposable pairs, the [observer](../kuberic-node/src/observer/pairs.rs)
captures the validated assignment, retirement evidence and native authority
with each update. The Node checks a fresh parent read before connecting to a
successor FM and again after connection, before granting negotiation. It
also rechecks the local recovery state. A retained native frame does not
advance negotiation or complete replay. Peer replacement checks the parent
before fencing the predecessor and again before routing the new link.
Revision and diagnostic text alone do not invalidate the assignment. During
`Restoring`, the operator can republish the surviving Primary without
changing the peer assignment. `Recovering` still requires the endpoint to
be withdrawn. These reads are not on the ordinary replica or application
write path.

API failure, ambiguous authority, a different UID, regressive observations or
unexplained higher native authority prevents new authorization. Keep retries
bounded and surface the wait/failure. Do not reset the native fence, erase C/T
or infer application shutdown from API unavailability. This does not introduce
an automatic Node-termination policy.

An ambiguous pending authorization is Kuberic adapter state, not an RA-local
`fm_successor` field. Handling an owner change while that attempt is pending,
or safely retrying after partial handover, requires qualified adapter
supersession/replay together with real native observations; a watch update
must not silently replace it. Unsupported cuts block until qualified.
Retain only bounded local admission/readiness state, not grant files, a
per-Node journal or a persisted upload-ACK bitmap.

Kubernetes observation is not native admission: it neither atomically revokes
old in-flight work nor proves the successor has fenced a Node. The native
handshake and actual inventory/completion gates below remain mandatory.
Kubernetes credentials authenticate authority reads, not native TCP peers;
the current control network remains trusted, unencrypted and unauthenticated.

The new owner must establish the native generation/instance fence on the
required original Nodes before issuing replica/configuration effects. First
bounded support requires all three original Nodes to participate. This is a
conservative controller-recovery admission condition, not a new RA quorum rule. It applies
to serving/unfinished native work, not the receipt-complete
[cleanup-only path](#cleanup-only-recovery). During incomplete bootstrap,
finish permitted resource/configuration provisioning before requiring every
original Node to be reachable; see the derived modes in section 6.

An old controller can have commands already in flight. They refer only to
previously committed intent; reconcile their real results. After handover,
stale generations are rejected by native RA; the extension rejects stale or
wrong-owner control sessions, even if they present a greater header. A former
owner must not negotiate higher generations from private memory or reuse a
new owner's connection. This requires the extension's explicit session
ownership plus native generation fencing, not merely a Lease check followed
by an unguarded send.

Takeover must also work while the old FM TCP connection remains open. The
new owner needs an admitted handover path to the known original Node control
addresses, or another explicit native discovery/handover mechanism. It must
not wait solely for the old connection to fail or for a Node to happen to
reconnect. Repointing an EndpointSlice affects new connection routing, not
established sockets, native generation or FM ownership. R1 remains gated until
this path and old-session disposal are qualified over fube's native session contracts.

The required live-owner handover sequence is:

1. Claim the KubericSet owner instance and commit the proposed native
   generation before any message depending on it.
2. Each original Node's Kuberic adapter validates the committed owner directly
   through Kubernetes and authorizes only its exact native candidate/round.
   A lagging watch or missing authorization makes the new FM wait/retry, not
   bypass the local gate or publish a grant file.
3. Reach each required original Node at its frozen control address over a
   candidate connection even while the old session is live. The Kuberic
   extension admits only native negotiation for its authorized candidate/round;
   ordinary configuration traffic is not yet allowed. These source/round
   restrictions must not be encoded as native RA proposal rules.
4. Use native generation proposal/update semantics. Validate exact Node
   identities and generation responses; re-read canonical ownership before
   any further proposal or generation increase. Unexplained higher authority
   blocks rather than rewinding a Node or reconstructing a lost FM store.
5. Activate the new session through the extension only after the native fence.
   Reject old source/session traffic independently of its claimed generation,
   without waiting for TCP closure. Drain/cancel old transport contexts without
   discarding native work or abandoning its completion ownership.
6. Process each required Node's nonempty generation/configuration inventory
   on the new session, committing any essential consequences before ACK.
   Keep the per-round readiness set in memory and repeat discovery if this
   process dies. Upload ACK advances its native generation obligation, not
   replica admission or writer authority.
7. Only after the required fences and observations succeed may the new owner
   resume eligible effects for committed C/T. Obtain real final completion
   separately; do not reopen applications to make the new socket usable.

This specifies R1/R2 obligations plus Kuberic's Kubernetes authority consumer,
not a new private reliability RPC or an implemented runner recovery path.
The shared `fube_ra::entity::FmAuthority` trait now supplies source/admission
decisions at ingress and deferred work. `kuberic_node::authority::Authority`
implements the exact candidate/round and pending policy. Its local updates use
`Node::with_generation_state`; the generation-update callback publishes the
source under the same native admission lock. RA's generation view no longer
contains `fm_successor` or current-source policy. Native and Kuberic policy
regressions are separate; neither enables the missing candidate transport.

The implemented `kuberic_node::observer::NodeAuthority` provides
separate observation and explicit authorization. It pins the original cohort
and Pod UID, reuses `kuberic-api`'s canonical validation, and directly re-reads the parent
at the effect boundary. It retains an owner high-water mark and freezes the exact
local attempt before awaiting its response; an ambiguous response permits only
an exact retry until actual native admission is observed. Its initial grant
scope is stable full 3/2 membership, with no accepted intent, repair or teardown.
Same-holder generation rounds also remain unsupported.

Kuberic's `kuberic-node` crate now owns Node configuration, native transport/process
composition and positive local cleanup over fube's shared native libraries.
The node crate's `kuberic-node-host` executable replaces the standalone
fube runner while preserving the original supervisor/report boundary. There is
no fube runner dependency or upstream runner-specific owner hook; the generic
extension integration described above supplies the shared admission seam.

Kuberic owns the mockable interface, bounded channel, deadlines and retry
semantics in `kuberic_node::authority`. Its `observer::run_host` library entry
point composes the independent observer with the live original Node without
Kubernetes I/O on the native drive loop. Configuring the consumer before startup
does not preauthorize unknown future owners.

The host runs that name-filtered watch/requeue loop with scoped
projected credentials; the supervisor explicitly forwards the checked UID/API
environment; the host inherits stdout/stderr without blocking supervisor log
forwarding. Backpressure tests qualify signal forwarding and bounded failure when
a child cannot stop. Mock tests qualify read/effect boundaries and
watch/API failures. The isolated KinD authority journey qualifies all three actual
Node consumers, credential restrictions, normal data use and positive cleanup.
There is still no candidate listener or negotiated takeover. This is an
adaptation for the external-FM profile, not SF empty-store rebuild: C/T remains
authoritative throughout.

Persist the negotiated round before relying on its effects. If Nodes report a
higher admitted generation, re-read the canonical record and reconcile it with
retained negotiations before proposing another round; never rewind a Node.
Unexplained authority or configuration history blocks rather than overwriting
accepted C/T from a report. Generation upload completion remains separate from
final replica reconfiguration.

### 5.2 Give the lifetime a stable FM endpoint

Fresh lifetimes now advertise a per-KubericSet selectorless
ClusterIP Service rather than the operator Pod IP. Retain its
UID/address for that lifetime. Its single TCP port has the name `fm`;
all per-set Services may use the same Service port because their IPs differ.

Use one deterministically named, controller-managed EndpointSlice per Service.
Bind it to the exact Service UID and mark its owning KubericSet UID/term. Its
single endpoint is the active operator Pod IP, and its `fm` port is
that owner's reserved concrete listener port. Different sets can therefore
use different local ports without changing their advertised Service addresses.
The deployment/RBAC must permit namespace-scoped EndpointSlice management and
traffic to those concrete listener ports.

After committing ownership, bind and initialize the listener for negotiation,
then CAS the EndpointSlice to that owner/endpoint. Apply the projection fencing
rules below; never append a second ready slice during takeover or assume that
closing an old listener alone fences native traffic. Foreign or conflicting
slice ownership blocks rather than publishing mixed backends.

Listener readiness means it can perform recovery negotiation, not that the
partition can serve clients. The Service routes connections; Kubernetes-backed
authorization and native identity/generation negotiation establish the session
fence. A TCP connection is not authority. This does not depend on
rebinding a previous Pod's IP, changing original Node addresses or restarting
their peer mesh.

Fube must treat the configured endpoint as a discovery/bootstrap location and
support admission of the authorized new FM instance. It cannot keep requiring
the first configured remote process incarnation forever.

### 5.3 Reconnect without replacing native owners

On FM disconnection, the Node must retain its Node/RA/RAP/Hosting and application
owners while it attempts the supported control reconnection. A new connection
replaces only transport/session ownership after validation.

Handle multiple connection attempts, old queued traffic and cancellation with
bounded ownership. Do not start a second Node, re-run application Open, reset
native epoch history or grant a role to make the new socket usable. Peer-channel
replacement and whole-Node restart remain separate work.

Existing replicas may still serve according to native partition authority and
actual quorum. Neither FM disconnect nor Service withdrawal proves writer
shutdown. This design makes no zero-downtime guarantee during recovery.

## 6. Recovery is normal reconciliation after ownership handover

Derive the permitted execution mode from validated authority, receipts and
current prerequisite observations. Do not persist a mode/stage field:

| Mode | Selection and permitted work |
|---|---|
| Provisioning prerequisites | Accepted initial allocation still needs permitted original resource creation, binding or configuration publication; converge those prerequisites under Kubernetes ownership without requiring all native owners first |
| Native control required | Native work remains, including bootstrap with no C; establish the required native admission before replica/configuration effects |
| Cleanup-only | Accepted teardown has no T/repair and native deletion receipts cover frozen C; perform only fenced physical/Kubernetes cleanup, without native construction or admission |

Cleanup-only takes precedence over resource convergence: never recreate its
retired resources. Provisioning is a prerequisite path, not proof that no
native work has happened. In particular, absent C with bootstrap T may mean
commands were already executed. Re-enter native observation/replay after
prerequisites converge rather than constructing fresh replica state.

1. **Load.** Directly read and validate KubericSet authority and UID,
   original bindings, schema and pending lifecycle obligations into
   `AuthorityView`. Watch caches are notifications, not takeover authority.
   Classify the mode before constructing a native adapter/listener.
2. **Claim.** Acquire leadership, CAS a new owner term and establish the
   required Kubernetes child-mutation fences. Cleanup-only continues through
   section 7 instead of the native path below.
3. **Converge prerequisites.** Complete permitted initial support resources
   and freeze exact bindings, including the discovery Service UID/address.
   Once required bindings are complete, initialize the negotiation listener
   and fenced EndpointSlice, then ensure each original Node's immutable
   configuration is published. Recovery-enabled lifetimes also provision the
   Kuberic Node adapter's read-only API access and expected parent UID/bindings;
   this is not a mutable owner/grant file. A crash between publications must
   not require every Node to exist before finishing the missing publications.
   Do not replace a missing already-bound Pod/Node, rewrite a published
   configuration for the new owner, or infer fresh replica state from absence.
   Deletion retains its existing bounded acceptance/teardown rules.
4. **Admit and observe original owners.** Each Kuberic Node adapter directly
   validates the current parent owner and supplies its local native
   authorization. Complete the required per-Node ownership/generation
   handshake; an API observation alone cannot satisfy it. Nodes may negotiate
   as they become reachable; replica/configuration effects still require all three.
   Collect incarnation-bound inventory and native pending/completed-operation
   evidence from the surviving Nodes.
   Keep re-queryable inventory in memory; persist only required changes to
   C/T, ownership fences or otherwise irrecoverable evidence.
   Startup `NodeUp`/`ReplicaUp`, reconnection and LFUM generation upload are
   distinct paths; do not manufacture one by replaying fresh empty bootstrap.
5. **Reconcile.** Match inventory to the committed FT/configuration and
   accepted operation. A matching completed configuration can restore stable
   knowledge. An interrupted operation resumes its exact intent using native
   retry/completion replay. Changed identities, contradictory epochs, missing
   required owners or unsupported interruption stages block.
6. **Confirm completion.** Obtain the actual final native completion required
   by the operation. Inventory/upload success alone cannot finish copy,
   catch-up, RAP work, deletion or a role change. Where completion was lost,
   retry the same supported command to recover its native receipt.
7. **Commit only changed authority.** If the accepted configuration completed,
   fold T into C and clear its pending intent atomically. Otherwise retain T
   unchanged and keep converging. Refresh derived status as needed. Activate
   the reconstructed adapter for that committed owner, not a fresh allocation.
8. **Project and continue.** Reconcile public status and client routing from
   the committed, currently validated result, then accept subsequent work.
   Deletion intent takes precedence over publishing a recovered endpoint.

Do not promote during recovery merely because status or one Node names a
Primary. RA still performs GetLSN, PC/CC quorum and history analysis whenever
native reconfiguration requires them. FM authorizes configuration/epoch
changes; recovery does not transfer RA's algorithm into the operator.

### Kubernetes projection fencing

Canonical authority and public status share a KubericSet CAS boundary; writes
to Services/EndpointSlices are still separate. Stamp mutable child projections
with parent UID, owner term and configuration/publication identity. Reuse an
accepted configuration epoch as that identity where sufficient instead of
adding another progress counter. Treat resourceVersions as opaque CAS tokens.

Takeover must establish a new-term CAS barrier on mutable projection objects.
A stale worker may only use observations bound to its own term and expected
UID/resourceVersion; it cannot re-read a newer object and stamp old intent
with the newer term. After the new-term barrier, queued old-version writes
must conflict and old-term workers must refuse further mutation.

Before that barrier, the old projection can remain visible; API outages can
also delay withdrawal. Therefore stale routing must never be treated as
native writer authority. A successful old intent or lagging public status is
reconciled, not interpreted as permission to undo a completed handoff.

Updating an FM-discovery Service and publishing the client Primary are separate
effects with separate readiness predicates.

The fresh implementation now stamps original mutable children with
`writer-holder`, `writer-instance` and `writer-generation` annotations under
`operator.kuberic.io`. A client Service's `publication-epoch` is a projection of
C, not another authority field; it advances even when its selector is unchanged.
Generic writer fences are distinct from the FM EndpointSlice's target/native
FM fields: a metadata barrier alone cannot repoint or admit that native target.

`Plan::FenceProjection` performs only the exact existing child's metadata CAS,
preserving routing, configuration data and retention. It requires the committed
holder and a strictly older compatible writer term. Missing, foreign or newer
fences are not imported. Other effects, including `Blocked`, first require
matching writer fences and cannot roll back a newer publication epoch.
Original child UID/resourceVersion checks remain mandatory.

Each FM backend pins its first observed owner per parent UID, including when
it has no native admission. That pin survives reconciler-facade recreation and
prevents a diagnostic worker from borrowing a later owner's fresh revisions.
It is a local effect-rights fence, not durable recovery authority. Unsupported
restart still permits bounded diagnostic withdrawal under the initial observed
scope; it never installs a different holder or constructs a native session.
Native owner claiming/negotiation remains future work and cannot advance this
scope merely by re-reading status.

Paused-write mock regressions establish child barriers after the old worker's
last observation and require queued routing, failure-withdrawal and retention
release writes to conflict. They simulate only Kubernetes ownership changes;
the real-process and selected deployed journeys continue using the original
native owner. The pre-barrier visibility and native-session limitations above
still apply.

## 7. Restart during teardown

Keep the existing distinction between native deletion and physical cleanup.
The Node supervisor still owns/reaps the actual child and produces the
incarnation-bound termination report; the replacement operator does not adopt
a PID or infer a receipt from Pod absence.

The fresh-only operator now uses a read-only `PodProcesses::observe` evidence
observer and explicit reconciler-owned retention effects:

```text
read-only observer validates original Pod termination report
    -> reconciler commits compact exact-UID receipt by parent CAS
    -> Kubernetes effect adapter removes report finalizer with child UID/RV fence
    -> later tolerate Pod absence using the durable receipt
```

The validated full report remains cached in the original backend, while
`status.teardown.cleanupConfirmed` is committed before releasing the Pod report
finalizer. `nativeDeleted` is committed at the all-native-deletion barrier
before Pod deletion. Both receipt sets are initialized with teardown acceptance
and checked against exact original scope and positive backend evidence.
This closes the fresh-session receipt ordering gap, not cross-session recovery:
the complete versioned authority, native closure reconstruction and owner-term
fences below remain proposed.

Installing report retention is also an explicit fenced resource effect,
required before permitting Pod deletion. An observer cannot add a finalizer
as a side effect of a read or recreate missing retention after deletion has
begun. Missing required retention follows the existing visible failure path.
Neither observer nor effect adapter writes parent authority; this avoids
introducing a second status writer to repair the receipt ordering.

Native deletion acknowledgements and lifecycle targets must also survive
restart. The parent finalizer is removable only after durable exact native
deletion, positive physical cleanup and owned-resource absence. Losing the old
FM task handle is not an unjoinable eternal requirement: the new recovery
contract must reconstruct protocol closure obligations, while retaining the
same positive remote-cleanup requirement. It must not pretend it joined a
vanished local task.

Foreign, failed, forced or missing reports retain the existing failure
semantics. No annotation or administrator-edited public status can substitute
for an accepted supervisor report.

### Cleanup-only recovery

When accepted teardown has no T/repair and durable `nativeDeleted` covers
every member of frozen C, do not require those Nodes to reconnect. Some or
all original Pods may already have been correctly destroyed.

Claim/revalidate Kubernetes ownership through the parent CAS and retain the
exact child UID/resourceVersion and stale-owner projection guards. Then:

1. Keep client publication disabled and ensure original Pod shutdown/deletion.
2. Observe any remaining supervisor termination reports, commit each exact
   `cleanupConfirmed` receipt, then release that Pod's report retention.
   Pod absence without the matching receipt still blocks.
3. After all physical-cleanup receipts and Pod absence, delete the remaining
   exact owned support resources and finish parent finalization.

This branch does not start an FM, recreate discovery resources, negotiate a
generation, issue new native configuration or join the vanished FM task.
The stored native-generation floor can remain unchanged; a fresh Kubernetes
owner term is not a claim that a native FM session was admitted. Close/drain
only local adapters actually acquired by this process.

Complete native deletion authorizes Pod shutdown, not physical-cleanup
success. R5 must establish that explicit original Node/supervisor shutdown
can drain safely after FM transport loss without reconnecting or obtaining
new FM acknowledgements, including safe cancellation/drainage of transport
ownership. The exact positive supervisor report is still required. If that
composed closure cut is unsupported, leave it blocked rather than inventing
cleanup evidence.

Bound each cleanup attempt and surface actual failure, but elapsed controller
time cannot supply, expire or invalidate a real receipt. If native deletion is
incomplete, use the ordinary live-owner handover gate and retain the current
conservative refusal for unsupported missing-owner cuts. The branch is derived
from existing receipts; it adds no persisted cleanup stage.

## 8. Crash-window behavior

| Failure point | Required result |
|---|---|
| Initial authority/allocation write reply lost | Read the exact parent UID; reuse committed allocation or wait; no second lifetime |
| Initial allocation committed, discovery Service or resource binding unfinished | Resume permitted provisioning; atomically bind the observed Service UID/address before publishing original native configuration |
| Only some original Node configurations published; C still absent | Finish missing exact publications without requiring all Nodes first; then admit/observe native owners and reconcile retained bootstrap T, not reset native state |
| Intent committed, command not sent | Regenerate the same semantic command |
| Command completed, completion write absent | Reconcile/retry for native completion; do not allocate another epoch or republish the old Primary |
| Exact current-T completion arrives after a controller/API timeout | Validate and fold it under current ownership; no time-created terminal hold |
| Completion committed, public status/Service stale | Repair projections from canonical state |
| Authority-store write result unknown | Resolve by direct read before dependent effects |
| Node adapter has a stale watch, API failure or a recreated same-name parent | Do not grant new native authority; directly validate the original UID/current owner, without resetting original native state |
| New owner committed; only some Nodes authorized or negotiated | Re-observe the same authority and repeat the supported native handover; no new epoch, persistent grant file or inferred all-Node readiness |
| Owner changes while a Kuberic authorization attempt is pending | Require qualified extension supersession/replay and actual native evidence; otherwise block rather than overwrite the attempt or reuse the old candidate |
| Old operator resumes after takeover | Store CAS and native session fences reject stale authority; projection barriers reject stale writes |
| API server unavailable or Lease renewal lost | Stop new authority/effects as ownership becomes uncertain; no claim that surviving writers stopped |
| Required live native-control owner missing before deletion completes | Block bounded operator-only recovery; do not turn it into Pod-loss failover |
| Native deletion complete; original Nodes/Pods already retired | Resume cleanup-only from durable receipts; do not require native handover or recreate FM discovery |
| Cleanup receipt committed, Pod already gone | Continue using that exact durable receipt |
| Pod gone without a committed cleanup receipt | Block finalization |
| Parent/established authority absent, recreated or known/suspected rollback | Fail closed; lost-store rebuild and rollback recovery are outside this design |

## 9. Required upstream fube contracts

The [move-forward proposal](move-forward-proposal.md) sequences Kuberic-owned
FM policy and durable reconciliation, treating these upstream contracts as
explicit recovery gates rather than adopting fube's local FM manager.

The [current fube pin](replica-manager/fube-node-compatibility.md) includes
[failed repair Idle retirement](replica-manager/failed-idle-retirement.md)
with a second allocation only under `retryFailedIdle` and the original live FM.
It includes [logical FM recovery after peer exit](replica-manager/fm-handover.md)
as a separate, opt-in profile. Kuberic still uses the configured profile,
which retains the authority extension in section 5.1 and provides
[local supervision](../fube/docs/cluster/ExternalRaDispatch.md#local-supervision-after-attachment)
and [exact FM reply matching](../fube/docs/cluster/ExternalRaDispatch.md#recovery-evidence)
to `ControlledNode`. The [Kuberic host](replica-manager/fube-replica-host.md#migration-and-acceptance)
uses this owner after fresh NodeUp and separates native generation/LFUM machinery
from Kuberic's admission policy.
The standalone runner's [documented scope](../fube/docs/cluster/ExternalFmContainerNode.md#ordinary-fm-lfum-status)
explicitly does not make that startup recovery or production FM rebuild.
Its [limits](../fube/docs/cluster/ExternalFmContainerNode.md#failure-behavior-and-limits)
still reject reconnect and FM restart.

This baseline includes the local cluster's extracted
[`fube-fm` process](../fube/crates/tools/fube-cluster/README.md#fm-process-boundary).
Its private management IPC separates FM intent/native Channels from Node
process supervision. The local manager now has native-shaped FM records,
transactional memory/SQLite stores and an explicit
[planned FM-only restart](../fube/crates/tools/fube-cluster/README.md#planned-fm-only-restart)
after quiescence, reconciling original Nodes at the persisted generation.
That same-host, receipt-bound manager is not the externally listening FM used
by Kuberic. Kuberic does not adopt its FM store or enable its restart controls
by updating this dependency; its pure decision core, Kubernetes CAS boundary
and cross-session contracts below remain unchanged.

Native control now uses the shared `furpc` session adapter; the former
`fube-transport` crate is retired. This baseline also provides typed FM/Node
intake, outbound clients and startup-inventory exchanges. The new
[executor startup and restart APIs](replica-manager/fube-node-compatibility.md#what-the-new-pin-covers)
are opt-in. Kuberic still uses `bootstrap_fresh` with an empty inventory
and a volatile store. It does not load a previous Pod's RA state or run a
second manager. [Live successor negotiation](replica-manager/fube-node-compatibility.md#successor-generation-negotiation)
remains distinct from startup reporting.

The shared logical-target layer now supports connection reacquisition and
explicit incarnation replacement, and the local cluster has manual NodeDown,
Node restart/rebuild and explicit cold quorum-loss recovery controls. These
are not external-FM restart admission. The standalone runner still retains
control uncertainty after original-session loss; Kuberic does not enable those
local controls or import their data-loss policy by updating this dependency.
R1-R6 remain contracts to establish for the recovery-enabled external profile,
not a claim that fube lacks every underlying primitive.

The Kubernetes watcher, read-only RBAC and authority policy belong to Kuberic.
Fube exposes a Kubernetes-independent extension trait and the generic
session integration needed by that implementation, without acquiring a
Kubernetes dependency or requiring a filesystem grant protocol. This
boundary replaces RA-local successor policy and preserves LFUM
ownership using each original source/generation and transport request.
An unsupported ownership/replay cut still blocks instead of being discarded.

Before Kuberic may enable recovery:

- Support FM control disconnect/reconnect while retaining original native
  owners, including safe disposal of old Channel contexts.
- Preserve native SF generation semantics and expose the generic extension
  trait/session boundary. Kuberic's implementation must enforce its exact
  candidate/round and stale-source policy, including changed-owner/pending
  attempts and subsequent rounds, without an RA-local successor grant.
- Define control-session replacement and stable endpoint discovery while
  preserving original owners; neither transport arrival nor a greater
  generation is FM leadership authority.
- Qualify native generation conformance separately from Kuberic extension
  policy: maximum proposals, matching updates, equal/higher receive admission,
  queued stale-message checks and current-versus-stale LFUM replies. Test
  candidate/source restrictions and ambiguous attempts in the extension,
  not as native RA successor invariants.
- Provide nonempty discovery/reconciliation for supported live replicas and
  interrupted work. Preserve SF's distinction between initial replica upload
  and LFUM generation upload, including their separate acknowledgements.
- Preserve or reconstruct exact pending native work and replay final
  completions across the new control session. Inventory snapshots alone are
  insufficient for effects whose completion is still pending.
- Establish explicit post-deletion Node/supervisor closure after FM transport
  loss, without new FM handshakes or fabricated completion/cleanup evidence.
- Expose enough authoritative lifecycle/configuration observations or
  completion replay to derive progress from C/T. Do not require the operator
  to save RA phase cursors, full inventory snapshots or every callback. Name
  any non-replayable boundary that still needs a compact durable receipt.
- Preserve semantic message identities while resealing transport/session
  headers; reject old-generation and wrong-incarnation control traffic.
- Make unsupported recovery states explicit without changing native quorum,
  promoting from upload ACKs, restarting application owners or granting
  persisted Reopen to volatile replicas.

These are protocol/lifecycle capabilities, not changes to the protected
`Replicator`, `PrimaryReplicator` or `StateProvider` method sets. A Kubernetes
store adapter cannot supply them on fube's behalf.

## 10. Delivery boundaries

Recommended increments:

The [Step 1 fresh-session FM refactor](move-forward-proposal.md#step-1-refactor-the-existing-fm-policy)
is complete for the existing volatile 3/2 profile: shared immutable planning,
explicit in-memory acceptance and separate native effects preserve current
refusal behavior. This does not complete durable authority or restart recovery.

The [Step 2 authority integration](move-forward-proposal.md#step-2-make-the-kubernetes-reconciler-the-sole-fm-authority-writer)
now initializes versioned authority at allocation and commits exact C/T/repair
and essential receipts before dependent native commands/ACKs and publication.
The expanded `AuthorityView` checks the combined original scope, owner,
membership and lifecycle records. The native adapter retains exact proposals
and original channels until the reconciler grants execution; targeted callbacks
wake that same Controller queue. Same-Primary Secondary repair retains valid
routing, while withdrawal/failure/teardown preserve canonical C.

Original-session descriptions, ownership and full cleanup evidence remain
required. No native State is serialized or reconstructed. The generated
structural schema and intent CEL conditions were checked against an owned
Kubernetes API. The stable-discovery slice passed all seven owned KinD journeys.
The child-writer slice revalidated deployed repeated handoff/crash composition
and staggered cleanup, plus the real-process controller journeys at two threads.
These qualify original-owner execution, not cross-session recovery.
Operator restart and native takeover remain unsupported.

1. **Finish minimal authority and convergence:** retain the implemented
   single-object CAS/proposal boundary, stable discovery and implemented child
   writer CAS barriers. The owned FM Service UID
   and assigned address are committed together before its owner-fenced
   EndpointSlice and original native configurations. Native `ListenerBinding`
   separates that advertisement from the original reserved Pod-IP socket.
   Do not turn local session caches into recovery authority or add a separate
   FM-state CRD/general journal. Keep current restart refusal until native
   recovery exists.
2. **Node-side authority and native handover:** retain the implemented
   observer/read-only RBAC, owned-host and generic extension integration,
   preserving SF-native generation processing. Qualify candidate
   sessions and fenced FM-only reconnect with all original
   Nodes alive. Include stale/API-unavailable observations, wrong parent UID,
   owner changes during a pending grant, partial handover and old live sockets.
   Do not add a grant file/PV or enable recovery ahead of the native contract.
3. **Stable-cohort restart:** recover an idle, fully admitted 3/2 set with no
   accepted in-flight operation; preserve identities/data and permit later
   ordinary work. An accepted transition or changed owner still blocks.
4. **Interrupted lifecycle recovery:** enable explicitly supported cuts during
   bootstrap, failover/redirection, handoff, repair and teardown, retaining exact
   intent and completion barriers. The receipt-derived cleanup-only branch
   does not need native handover, but still requires safe post-deletion closure
   and positive supervisor receipts. Only then claim full restart parity for
   those journeys.

Future qualification should cover the crash windows above, stale former
owners, lost store/native replies, data continuity and positive cleanup.
These are acceptance criteria for later implementation, not instructions to
run new suites now. Genuine unequal-history candidate-selection qualification
remains separately deferred and is not a dependency of this design.

New recovery-enabled lifetimes must start with the durable schema and native
protocol. Existing lifetimes created under the current fresh-only
contract are not retroactively adopted. No old-state conversion, automatic
operator image upgrade, whole-Pod/Node restart, membership resize, application
spare pool, destructive data-loss policy or etcd disaster recovery is included.
