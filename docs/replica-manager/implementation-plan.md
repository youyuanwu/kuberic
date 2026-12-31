# Implementation plan: disposable replica pairs

[Design guide](README.md) | [Validation and backlog](validation.md)

**Build on today's Kuberic. Keep fube unchanged for the initial work.**
Use the existing FM, Node host, operator and test harness. The first question
to answer is whether two surviving RA/application pairs can preserve an
acknowledged write, reconfigure and admit a fresh third pair without any
local RA recovery data. Prove this with Linux processes before extending
the Kubernetes API.

This is a proposed sequence. Keep the
completed FM proposal/acceptance, status CAS, discovery and observer work
from the [earlier plan](../move-forward-proposal.md). Defer its remaining
all-original-Node takeover work: a dead pair cannot participate in handover.
Do not revive the archived runtime or introduce a second FM.

## Standalone prototype

For a **fresh local deployment only**, set `schema_version: 2` on the FM
and all three Node configurations. A distinct `NodeUp` type prevents mixed
lifetimes. Version 1 keeps the fixed-Node behavior. Standalone runs do not
require a CRD or Pod binding.

The FM checks the source Node incarnation when accepting a queued report.
The Node stops admission on observed child exit, drains the owned process
group and exits unsuccessfully instead of restarting the application. Linux
parent-death signaling covers the reverse direction for the direct child.
The [process tests](../../kuberic-tests/tests/processes/fm.rs) cover both
directions during registration and on serving partitions, unexpected zero
exit before attach, and normal native deletion.

From stable membership, a dropped report or disconnect withdraws the FM
endpoint (`awaiting_termination`) but does not authorize reconfiguration.
Only the local process owner can confirm loss. The [Linux harness](../../kuberic-tests/src/process/fm.rs)
launches the FM and Nodes with `--pair-events-stdin` and owns their private input pipes.
After reaping the exact host and checking both process groups, it sends a
newline-delimited [PairTermination](../../kuberic-fm/src/state.rs) for the
deployment, partition, completed epoch and exact placement. This is a
trusted attestation, not a request for the FM to infer death from PIDs.
Without that input, the FM waits; a timeout is not a fence.

The same FM drives native reconfiguration and publishes `degraded` only
after exact two-member completion. Both survivors must participate in new
writes. Shutdown at this point requires two normal deletion replies, not a
synthetic third one. Another loss before repair blocks progress.

For repair, the owner sends the FM `{"predecessor": <termination>, "removal_epoch": <completed epoch>}`.
The FM allocates a [pair assignment](../../kuberic-fm/src/pair.rs) once
and publishes it as `pair_replacement` in `restoring` status. The owner
relays it to the two survivor input pipes and starts the replacement in a
new directory with the assignment as `replacement` in its Node config.
The [survivors](../../kuberic-node/src/replacement.rs) check the exact
predecessor and removal epoch, replace RA and transport bindings, refresh
ingress and accept one new peer. The replacement dials both survivors and
registers empty with the FM. Membership stays at two through Idle build;
only the final native configuration reply returns the FM to `serving`.

**Phase 3 is partial.** The local journey covers two successive rebuilds
and promotion of a rebuilt member. [Unequal progress at GetLSN](validation.md#required-variant-responsive-survivors-with-unequal-progress)
remains unqualified, as does a stalled RA with healthy IPC.

```sh
cargo test --locked -p kuberic-tests --test reconciliation --test wire --test processes disposable_pair
```

## Local controller prototype

The [Phase 4a journeys](../../kuberic-tests/tests/processes/controller.rs)
opt fresh sets into `spec.disposablePairs: true`. The production reconciler
requires a process backend capable of verifying pair exit and delivering
replacement assignments. In this harness the [local supervisor](../../kuberic-tests/src/process/controller.rs)
provides this evidence. `PodProcesses` requires a separate operator opt-in;
the spec field alone cannot authorize replacement on a cluster.

The FM submits loss and allocation decisions through the same retained
native-work channel as configuration completions. The reconciler commits
the [version 2 bindings and retirement](authority.md#local-version-2-records)
before dependent effects. The replacement gets a fresh Pod UID, ConfigMap UID
and runtime directory at the **same name and loopback IP**. No restart
adoption is implied.

```sh
cargo test --locked -p kuberic-tests --test processes controller::disposable_pair
```

## Deployed prototype

The [Phase 4b journey](../../kuberic-kind-tests/README.md#disposable-pair-qualification)
adds `--experimental-disposable-pairs` to the isolated operator Deployment.
The supervisor writes a distinct failure message on unexpected host exit.
The process backend cross-checks it against the kubelet's termination record
and the previously observed running container. Survivors use scoped watches
and direct GETs to consume the new binding. The FM and peer listeners use
the successor's actual Pod IP rather than the original slot's address.
This qualification covers application and RA crashes on healthy KinD nodes,
not node isolation or loss of the supervisor itself.

## Initial scope and constraints

- **No container runtime or Kubernetes cluster for phases 0-3.** Use the
  [existing Linux test infrastructure](validation.md#test-infrastructure)
  for the full local recovery journey. A developer must be able to reproduce
  a failure with Cargo, the pinned submodule and ordinary user permissions.
  Do not require a kubeconfig, a native SF installation or privileged
  network setup. Keep KinD tests separate from the default test run.
- The local and Kubernetes milestones (phases 0-4) used [fube](../../fube/)
  `667565267f1438e25f47dab834b7d9887159c93b`. Continue using public
  libraries without local patches, vendored copies or changes to its test app.
  The [fube-cluster Node lifecycle](../../fube/crates/tools/fube-cluster/src/fm/node_lifecycle.rs)
  is a reference, not a dependency on its private manager or filesystem.
- One volatile partition, three logical placements, write quorum two.
  Start from stable membership with a live FM, one confirmed failed pair
  and two eligible survivors. Repeat only after full repair.
- Keep Hosting, RAP IPC, RA orchestration and the replicator. The operator
  remains the sole durable authority writer. No per-replica CRD, PVC or
  persisted RA journal. Disposable runtime directories are allowed.
- Gate the new lifetime model explicitly for fresh deployments. Preserve
  the existing fixed-Node profile and its tests during development. Do not
  silently reinterpret version 1 bindings or mix the two repair policies
  in one deployment. Retire the old policy only after a separate parity
  decision.

**Accept reduced availability, not weaker correctness.** Block on unverified
termination, insufficient history, ambiguous completion or another failure
during repair. Keep accepted intent and report the missing evidence. Do not
turn a timeout into a fence, count an empty replacement as a survivor or
lower quorum to make a test pass.

## Delivery sequence

### 0. Establish identity and the regression baseline

Separate a stable placement from its current Node instance, replica ID and
instance, process session and eventual Pod binding. Trace their use through
[FM state](../../kuberic-fm/src/state.rs), [Node configuration](../../kuberic-node/src/config.rs)
and [authority validation](../../kuberic-api/src/authority.rs). Keep the
three-placement bound. Replace assumptions about permanent identity only
where the following steps need it.

Use the [process cluster](../../kuberic-tests/src/process/fm.rs) as the
starting point. Record each owned host, child and incarnation before fault
injection. Keep the existing application-only crash test as a regression
baseline, not as proof of whole-pair recovery.

**Exit:** existing bootstrap, application-only repair, failover and teardown
tests pass. The new profile can distinguish A.1 from A.2 at the same
placement and reject a delayed A.1 report without rejecting A.2.

### 1. Make loss of either process terminal for the pair

Implement the [lifetime contract](lifetime.md) in the
[Node drive loop](../../kuberic-node/src/lib.rs) and
[supervisor](../../kuberic-operator/src/node.rs). Use the existing
[parent-death setup](../../fube/crates/libs/fube-local-host/src/process.rs)
and [child-exit observation](../../fube/crates/libs/fube-hosting/src/local.rs).
Stop admission on unexpected child exit and terminate the host instead of
letting a surviving RA activate another application.

**Exit:** kill each process separately, including during registration.
Neither leaves a serving child, a reused RA nor a successful normal cleanup
receipt. Test a wedged RA loop separately; if the Hosting lease can still
renew, leave stall recovery unqualified rather than treating it as a crash.

### 2. Keep the FM and survivors alive after one confirmed loss

Change the [FM driver](../../kuberic-fm/src/runtime.rs) and policy together.
Correlate report, disconnect, failed reply and trusted termination evidence
as [one loss decision](reconfiguration.md#one-decision-regardless-of-event-order).
For local tests use the process owner's verified exit and containment
evidence, not a fabricated RA report. Isolate peer-link failure on surviving
Nodes. Reuse existing reconfiguration, candidate redirection and exact
completion checks; do not send a mandatory deletion request to a dead RA.

**Exit:** withhold termination proof and require refusal. Then confirm loss
and demonstrate native reconfiguration with the same FM and two original
survivors. Read the last acknowledged value and commit another write.
Secondary loss must not move the Primary. Vary observation order and lose
the final reply to the failed pair.

### 3. Restore three replicas without restoring an RA

Allocate fresh identities once. After completed survivor removal, rebind
the exact predecessor in RA, transport targets and ingress. Follow
[peer replacement ordering](fube-node-api.md#peer-replacement) using
`ControlledNode` and [Targets](../../fube/crates/libs/fube-node/src/control/wire/targets.rs). Start
the replacement with empty inventory and drive the existing
[Idle build and admission protocol](reconstruction.md#cold-start-and-admission).

**Local proof:** extend the [real-process journeys](../../kuberic-tests/tests/processes/fm.rs).
Hold copy, prove the Idle cannot vote, then release it and complete admission.
Reject stale predecessor traffic, fail over to a rebuilt member on a later
cycle and tear down. Include the [responsive unequal-progress case](validation.md#required-variant-responsive-survivors-with-unequal-progress).
A scripted recommendation does not qualify this case. If the fixture cannot
produce it, record the missing test capability and keep the milestone partial.

### 4. Run the same recovery through Kubernetes

**4a. Local controller integration.** Introduce the [versioned pair bindings
and commit points](authority.md) in the existing API and reconciler. Extend
the [mock Pod supervisor](../../kuberic-tests/src/process/controller.rs) to
observe unexpected exits and start a new pair for a new Pod UID. Drive the
production reconciler and FM against the mock API. Test status conflicts,
lost write responses, [abnormal retirement](lifetime.md#abnormal-retirement),
same-name replacement and parent deletion during repair. Preserve normal
cleanup checks for live pairs. This stage still requires no Docker or KinD.

**4b. Kubernetes qualification.** Reproduce phase 3 in an
[owned KinD cluster](../../kuberic-kind-tests/README.md). Replace local
process evidence with actual container termination observations. Verify
PID namespace containment, Node-side API access and real Service routing.
Verify a new Pod UID, unchanged survivor identities, data continuity through
the Primary Service, and complete finalizer-driven teardown. If the platform
cannot prove termination of the exact pair, stop at the local proof; Pod
absence is not an acceptable substitute.

### 5. FM restart (partial)

The [healthy membership cut](reconfiguration.md#healthy-admitted-membership)
supports one restart after initial admission or the first completed pair
repair. The operator and all three Nodes must have the current implementation.
The replay uses the current bindings, completed epoch and Primary without
persisting RA state. The [two-survivor cut](reconfiguration.md#completed-pair-removal)
supports the first completed Secondary removal or Primary failover before
Pod deletion, with separate opt-ins. [Pending Secondary removal](reconfiguration.md#pending-secondary-removal)
and [pending Primary promotion](reconfiguration.md#pending-primary-promotion)
cover a lost two-voter status write when the accepted loss retains the
dropped endpoints and supervisor evidence. Promotion requires the first
nominated candidate's completed swap and original progress exchange.
[Completed build before admission](reconfiguration.md#completed-build-before-admission)
replays the exact successful `AddReplica` after the old FM lost its result
and before `admitRepair` was committed. [Completed admission with pending
status](reconfiguration.md#completed-admission-with-pending-status) supports
the first bound successor when all three native participants have completed
T but its final status write was interrupted. Separate
[activation opt-ins](reconfiguration.md#interrupted-secondary-activation)
support the first replacement while the original or promoted Primary lacks
only its activation reply. Other intermediate stages, candidate redirection,
multiple repairs, switchover and teardown remain unsupported.

### Remaining recovery blockers

The following cases **block safely** on the current pin. They do not all
need the same fix. Keep the refusal cases as negative controls.

[Upstream R9](fm-handover.md#already-implemented-upstream) already provides
typed bindings, independent peer progress and exact held-result replay.
Review the pin and migrate Kuberic's typed operations on configured links
separately. For `LogicalNode`, request [membership-aware replay, fenced
replacement and attach-first startup](fm-handover.md#requested-fube-changes).
Kuberic owns [participant readiness, LFUM confirmation and source identity](fm-handover.md#kuberic-integration).
Follow the [acceptance order](fm-handover.md#acceptance-order) before opt-in.

| Interruption | What prevents recovery | Required before enabling continuation |
|---|---|---|
| [Copy finishes after FM loss](validation.md#unsent-build-reply-at-handover) | The Primary cannot dial until the unsent reply drains. | Exercise R9 replay with a freshly rebound peer, three matching inventory views, one copy and one admission. |
| Final `End` callback during [removal](reconfiguration.md#late-secondary-removal-with-an-unsent-reply), [promotion](reconfiguration.md#late-promotion-with-an-unsent-reply) or [admission](reconfiguration.md#late-admission-with-an-unsent-reply) | Handover was already refused when the final reply became available. Direct writes can commit despite disabled routing. | Bound the wait and revalidate the same owner, intent and bindings. Require [native completion and exact replay](validation.md#unsent-configuration-reply-at-handover) and preserve all acknowledged writes. |
| Promotion during [role change](reconfiguration.md#unfinished-primary-role-change), [catch-up](reconfiguration.md#interrupted-promotion-catch-up) or [peer exchange](reconfiguration.md#missing-promotion-peer-replies) | The pinned profile stops peer traffic. R9 can finish peer phases but requires all configured links for held-result replay. | [Prove failover with the old Primary gone](fm-handover.md#upstream-regression-test). Coordinate both survivors before changing generation and require the original completed swap. |
| [Replacement fails before admission](reconfiguration.md#replacement-loss-during-copy) | The two voters and failed successor binding are still authoritative. | Define a separate Kuberic retirement and allocation decision. Neither a timeout nor the original predecessor's exit authorizes reuse. |

The [unequal-progress experiment](validation.md#required-variant-responsive-survivors-with-unequal-progress)
is a separate fixture gap: withholding a `GetLSNReply` does not produce
two responsive voters with different progress. Do not treat it as an RA defect.

**Host-side reply retirement remains unsupported.** The
[review](validation.md#reply-retirement-review) separates a matching
native result from proof of delivery ownership. `offline_reply` records
local observations only. `ControlledNode` tracks attempts and buffered
receipts but does not establish the originating session of delayed RA
results. Do not discard or retarget the queue.

### Qualified dispatch and replay

**Configured-link dispatch.** Both Node lifetimes use `ControlledNode` at
`691f1c308477750d0589c497587e455464fe698c` ([youyuanwu/fube#138](https://github.com/youyuanwu/fube/pull/138)).
The [compatibility audit](fube-node-compatibility.md) maps the current
host to the merged APIs and identifies the downstream acceptance gate.
The [dispatch decisions](fube-replica-host.md#dispatch-decisions) are
settled for configured links. Follow the [migration sequence](fube-replica-host.md#migration-and-acceptance)
and [API guide](fube-node-api.md). Qualify the existing three-Node
recovery and refusal cases before extending them.

**Lost build replies.** As in [native FM retry](fube-replica-host.md#native-sf-semantics-come-first),
the successor can regenerate `AddReplica` when the first reply was written
but never processed. [KinD](../../kuberic-kind-tests/README.md#restart-after-build-completion)
checks that this replay does not repeat copy. It separately covers a
reply processed before the admission intent commits. Neither case needs
a `fube-ra` change.
An [unsent reply](validation.md#unsent-build-reply-at-handover) still
blocks the configured transport. Exact replay does not authorize retirement.

**Lost configuration replies.** After a [completed write](reconfiguration.md#configuration-reply-written-but-not-processed),
the successor can replay the retained removal, promotion or admission
even if the original FM never read the reply. This requires a completed
native configuration and a drained owner. It does not extend to an
[unsent result](validation.md#unsent-configuration-reply-at-handover)
or permit takeover while `End` is still in progress.

## Later phases

| Phase | Start only after | Required result |
|---|---|---|
| 5 (remaining). FM restart | Resolve the relevant [recovery blocker](#remaining-recovery-blockers) | Demonstrate safe continuation without repeating completed work or reallocating the successor. |
| 6. Advanced failures | Phase 5 and explicit fencing and supersession rules | Qualify partitions, stale reads, coordinator loss during swap and combined failures against the [interruption matrix](validation.md#interruption-matrix). |
| 7. Persistent applications | Phase 5 and a provider-specific [recovery evidence contract](reconstruction.md#persistent-applications-are-a-separate-contract) | Validate exclusive storage ownership, history and copy state before rejoin. Do not infer RA authority from a checkpoint. |

Phases 6 and 7 are separate investigations. Neither is a prerequisite for
the initial volatile proof.

## When to propose a fube change

Keep deployment policy, failure evidence, identity allocation and CRD writes
in Kuberic. A missing integration test is not by itself a defect in fube.
For example, the [controlled owner](../../fube/crates/libs/fube-node/src/control/controlled/bindings.rs)
currently retains up to 64 retired peer identities. Qualify bounded cycles
only; do not drop stale-message fences to claim unlimited replacement.

1. Reproduce the problem on the pinned revision with the smallest failing
   journey. Record the phase, identities, expected SF behavior, actual
   outcome and relevant API or validation guard in the
   [implementation backlog](validation.md#implementation-backlog).
2. Check whether existing public APIs and Kuberic policy can resolve it
   without weakening native checks. If not, mark the affected case blocked
   or explicitly unsupported. Continue independent work.
3. Propose the smallest Kubernetes-independent upstream change, its
   compatibility impact and a regression test. Distinguish a test-fixture
   capability from a production protocol change. Review the proposal before
   changing fube or its pin; rerun the blocked journey after any approved
   update.

## Validation commands

Run the relevant suite for each change. These commands exercise the existing
harnesses; the new scenarios above must be added before claiming coverage.

```sh
# Local: FM policy and native channels with scripted peers
cargo test --locked -p kuberic-tests --test reconciliation --test wire

# Local: real processes, including the mock-API controller journeys
cargo test --locked -p kuberic-tests --test processes

# Local: authority, access, controller and teardown
cargo test --locked -p kuberic-tests --test schema --test node_authority --test node_access
cargo test --locked -p kuberic-tests --test controller --test operator --test teardown

# Phase 4b only: after the owned-cluster setup in kuberic-kind-tests/README.md
just kind-test
```
