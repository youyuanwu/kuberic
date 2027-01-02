# Failure scenarios and adoption gates

[Design guide](README.md) | [Reconfiguration protocol](reconfiguration.md)

These are proposed acceptance tests, **not results**. Start with real
processes and one volatile 3/2 partition, no persistent volumes or recovery
files. Repeat the supported journeys under Kubernetes with actual Pod
replacement. Observe client results, exact native identities, installed
epochs, copy completion and committed status, not just Pod readiness.

## Test infrastructure

Extend [kuberic-tests](../../kuberic-tests/) rather than adding another
cluster simulator. Borrow the [archived PoC's scenario approach](../../archive/docs/features/kuberic/in-process-testing.md#scenario-ownership):
drive production code to observable milestones, keep references to old
incarnations for stale-work tests and bound waits with deadlines. Keep real
process boundaries where a crash or an IPC failure is part of the claim.

| Layer | Harness | Evidence |
|---|---|---|
| Local decision tests | [FM reconciliation](../../kuberic-tests/tests/reconciliation.rs) | Loss orderings, authority changes, duplicate and stale inputs, safe refusal |
| Local wire tests | [Loopback channels](../../kuberic-tests/tests/wire.rs) | Native framing, correlation and disconnects; scripted replies do not prove RA selection |
| Local process tests | [FM cluster](../../kuberic-tests/src/process/fm.rs) and [safety tests](../../kuberic-tests/tests/processes/safety.rs) | Real FM, three RA hosts and three application children; observe native replication, process exit, copy and client results |
| Local controller tests | [Mock API with real processes](../../kuberic-tests/tests/processes/controller.rs) | Production reconciliation and FM decisions against simulated Pod, status and Service objects |
| Deployment qualification | [Owned KinD cluster](../../kuberic-kind-tests/README.md) | Kubelet and container behavior, projected credentials, RBAC enforcement, watches, Pod replacement and network routing |

The [fixture builder](../../kuberic-tests/src/process.rs) builds the FM,
Node host and pinned fube sample automatically. Use loopback sockets,
per-run temporary directories and owned process handles. Run the
[local Cargo commands](implementation-plan.md#validation-commands) during
development. No image build or cluster setup is part of the local loop.

### What the harness may control

- Inject failure into an exact owned host or child. Observe both exits and
  process-group cleanup independently. Withhold or delay evidence to test
  refusal; never synthesize success from a missing PID or a timeout.
- Launch a replacement only from the assignment produced by the code under
  test. Use fresh directories and bindings. Retain old handles and collect
  per-incarnation diagnostics on timeout. The harness must not choose the
  next Primary, advance epochs or decide when a replica may vote.
- Use existing copy barriers and process pause/resume helpers. Pausing an
  entire application cannot prove selection among responsive survivors.
  Use the [KinD data-link fault](../../kuberic-kind-tests/README.md#unequal-progress-at-getlsn)
  for the unequal-progress case.

### Where local evidence ends

The [mock Pod supervisor](../../kuberic-tests/src/process/controller.rs)
launches Node hosts directly and disables their direct Kubernetes authority
observer. Exercise [authority revalidation](../../kuberic-node/src/observer.rs)
and [access rules](../../kuberic-tests/tests/node_access.rs) separately.
Mock routing assertions inspect desired objects, not actual packet delivery.
Local reaping cannot certify container teardown. Only phase 4b qualifies
these deployed paths; lack of a cluster must not silently count as a pass.

## First milestone: one confirmed loss

1. Bootstrap A.1, B.1 and C.1. Commit a client write and record its value.
   Kill the application, then in a separate run kill the RA host. Exercise
   both Primary and Secondary loss without a final report. Also deliver a
   valid dropped report before EOF, lose its reply, and deliver termination
   proof first in another run. Require one accepted loss and no FM restart
   in every [event ordering](reconfiguration.md#one-decision-regardless-of-event-order).
2. Verify both processes and their descendants stop. No local application
   restart, synthetic deletion ACK or successful normal cleanup claim is
   allowed. Withhold termination evidence and require refusal.
3. Verify both surviving pairs keep their identities and can execute native
   work. Reconfigure, read the acknowledged value and commit another write.
   For Secondary loss, verify the same Primary remains selected.
4. Bind the new pair, hold copy incomplete and verify it cannot vote or
   satisfy an old quorum. Release copy, complete admission and verify three
   current replicas. Replay traffic from the retired pair and require
   rejection. Promote a rebuilt replica in a subsequent qualified journey
   and check data rather than only membership.
5. In the standalone process harness, shut down and verify all owned
   processes are reaped. In the controller journeys, delete the parent and
   verify complete teardown. Repeat with deletion between the retirement
   commit and old Pod finalizer release. Require no stranded finalizer,
   fabricated clean receipt or successor creation after deletion is observed.

### Required variant: responsive survivors with unequal progress

Use the same history and a retained log sufficient for catch-up. Let A.1
and C.1 acknowledge X while B.1 is behind. Confirm the difference at the
real GetLSN boundary: B.1 must answer, not remain paused. Kill only A.1
and arrange for the FM to nominate B.1 first.

Require B.1's RA to recommend C.1 without promoting B.1. Verify that the
operator commits the redirected intent before dispatch, C.1 completes native
reconfiguration and serves X, and B.1 catches up. Continue through repair
and teardown. A scripted recommendation or equal progress at election time
does not exercise this case.

## Implementation backlog

The Kubernetes journeys use disposable pairs and logical routing throughout.

- [x] **ControlledNode API availability:** [the current pin](fube-node-compatibility.md#what-the-new-pin-covers)
  provides lifecycle observations, typed executor close, exact FM reply
  matching and an irreversible local failure fence.
- [x] **LogicalNode API availability:** [R10](fm-handover.md#r10-recovery-contract)
  covers replay after verified peer exit, fenced replacement and attach-first startup.
- [x] **LogicalNode:** coordinate readiness and LFUM completion
  across Pods and exercise [logical recovery](../../kuberic-kind-tests/README.md#logical-fm-recovery).
- [x] **Standalone dispatch:** [both standalone Node lifetimes](../../kuberic-node/src/dispatch.rs)
  use a single owner after fresh NodeUp. Run the
  [downstream acceptance gate](fube-node-compatibility.md#downstream-acceptance-gate)
  for changes to dispatch, recovery or cleanup.
- [x] **Standalone FM:** isolate loss to one pair from stable membership.
  [State tests](../../kuberic-tests/tests/reconciliation.rs) permute report,
  EOF and termination. [Wire tests](../../kuberic-tests/tests/wire.rs) lose
  the final reply and exercise scripted redirection. Pinned fube can report
  a closed [one-way response slot](../../fube/crates/libs/fube-node/src/control/wire/one_way.rs)
  as `Invalid("Closed")`; the [driver](../../kuberic-fm/src/runtime.rs) checks
  for that exact error and a terminal transport, never a generic decode error.
  The [process journeys](../../kuberic-tests/tests/processes/fm.rs) kill either
  half of a Primary or Secondary, verify the acknowledged value, write again
  and delete only the survivors. This does not qualify Kubernetes fencing.
- [x] **Standalone cold rebuild:** hold real copy on a fresh pair and check
  both the FM's two-member configuration and the Primary replicator's
  `building=true`, `configured=false` observation. Complete admission,
  replay the old termination, fail over to the rebuilt member, rebuild
  again and shut down all three. This qualifies bounded local cycles only.
- [x] **Local controller:** [abnormal retirement](lifetime.md#abnormal-retirement)
  with a trusted process owner. The [mock journeys](../../kuberic-tests/tests/processes/controller.rs)
  inject a status conflict and a lost response, replace a Primary and a
  Secondary, replay the old finalizer action and delete the parent between
  removal and release. Survivor-only teardown requires both real native and
  cleanup receipts.
- [x] **Standard deployment:** the [KinD journey](../../kuberic-kind-tests/README.md#disposable-pair-qualification)
  exercises application and RA host loss, kubelet termination, changed
  Pod IPs, scoped Node API access, two rebuilds and live ClusterIP routing.
  It requires an intact supervisor, a running operator and healthy workers.
- [x] **Native failed Idle retirement:** [fube R12](failed-idle-retirement.md#fube-r12)
  covers both Primary histories and three pre-admission failure points,
  with scripted FM acceptance of the removal.
- [x] **Second fresh allocation before admission:** the
  [controller test](../../kuberic-tests/tests/operator.rs) injects conflicts
  and lost status responses at retirement, removal, allocation and binding.
  [KinD](../../kuberic-kind-tests/README.md#retry-a-failed-idle) exercises all
  three failure points on both Primary histories with the standard runtime.
- [x] **Healthy FM restart:** the [KinD restart journeys](../../kuberic-kind-tests/README.md#healthy-fm-restart)
  restart once after initial admission, Primary or Secondary repair, A.3
  admission after an Idle failure, or two successive Primary repairs.
  They preserve all three current replicas, the Primary endpoint and
  acknowledged data across generation negotiation and require a new Service
  write. The A.3 case then promotes the rebuilt member in another repair.
- [x] **FM restart before Idle removal:** [KinD](../../kuberic-kind-tests/README.md#restart-during-idle-retirement)
  holds dispatch after the retirement commit. Require no previous removal
  and a successful successor-generation reply. Exercise a Ready build and
  an unfinished copy under both Primary histories. Only the successor can
  cancel the held stream, and cancellation must not count as removal.
- [x] **R26 removal replies:** [FM reconciliation](../../kuberic-tests/tests/reconciliation.rs)
  rejects an echo before retry and a changed replica instance. After retry,
  accept the opened Dropped result or the exact role-less, down request
  echo. A Dropped/down Idle in LFUM is neither reply. Late replies for A.2
  must not complete A.3's build.
- [x] **FM restart in InDrop:** [KinD](../../kuberic-kind-tests/README.md#pending-rap-removal)
  interrupts the original FM after copy cancellation or an injected RAP
  failure. Require a pending removal with no queued success, a fresh
  successor retry and removal acceptance before cleanup and promotion.
- [x] **Remove instead of replaying a dead Idle's Add:** [KinD](../../kuberic-kind-tests/README.md#unsent-add-reply)
  holds one successful Add before send under both Primary histories.
  Require one supersession, no A.2 rebuild or Add delivery, and no cleanup
  until removal commits. Exercise activation while RAP is still pending.
- [x] **Production replay of an unsent removal:** [KinD](../../kuberic-kind-tests/README.md#unsent-removal-reply)
  finishes the application callback after disconnect under both Primary
  histories. Require one replay on the Primary without another application
  removal. Commit removal before cleanup, A.3 allocation, admission and promotion.
- [x] **FM restart during Idle retirement:** [KinD](../../kuberic-kind-tests/README.md#restart-during-idle-retirement)
  interrupts the removal status write or holds cleanup of the failed Pod.
  Require exact successful native removal replay, unchanged voters and
  epoch, fresh A.3 admission and continuing writes after promoting A.3.
- [x] **FM restart during Idle cleanup:** [KinD](../../kuberic-kind-tests/README.md#restart-during-idle-retirement)
  interrupts finalizer release, ConfigMap deletion or the vacancy commit.
  Require the cleanup checkpoint and native replay before resuming cleanup.
- [x] **FM restart after committed Idle cleanup:** [KinD](../../kuberic-kind-tests/README.md#restart-during-idle-retirement)
  holds the first retry resource creation or the binding write. Require
  two-survivor removal replay and reuse of any reserved A.3 identity.
- [x] **FM restart with A.3 bound:** [KinD](../../kuberic-kind-tests/README.md#restart-during-idle-retirement)
  interrupts the first A.3 Add, its admission intent or the final membership
  write. Require the same bound retry, one copy and a single admission before
  promoting A.3.
- [x] **FM restart with one removed pair:** [KinD](../../kuberic-kind-tests/README.md#restart-with-two-survivors)
  holds the failed Pod after Secondary removal or completed Primary failover
  to either the first candidate or the redirected winner.
  It restarts the operator, checks the committed Primary and both surviving
  processes, and requires one admission followed by successful promotion of
  the rebuilt member and further writes.
- [x] **FM restart during voter cleanup:** [KinD](../../kuberic-kind-tests/README.md#restart-with-two-survivors)
  interrupts Pod finalization or either side of the vacancy commit. Require
  the committed exit and cleanup checkpoint, two surviving processes and
  replay of the same removal or promotion before replacement.
- [x] **FM restart after A.2 reservation:** [KinD](../../kuberic-kind-tests/README.md#restart-with-two-survivors)
  holds the first binding write after either voter loss. Require the
  original reserved replica and staged resource UIDs after admission.
- [x] **Secondary removal before status commit:** [KinD](../../kuberic-kind-tests/README.md#restart-during-the-secondary-removal-status-commit)
  rejects the first owner's two-voter write. Keep the original bindings
  and accepted three-voter loss until both survivors prove removal. Require
  the successor's exact two-voter commit before replacement, unchanged
  Primary routing after repair and later promotion of the rebuilt member.
- [x] **Before the first promotion request:** [KinD](../../kuberic-kind-tests/README.md#restart-during-the-promotion-status-commit)
  holds the accepted loss before dispatch. Require two untouched Secondaries,
  no election traffic until takeover, one promotion and no logical replay.
  [Wire tests](../../kuberic-tests/tests/wire.rs) require dispatch permission
  and reject even matching inventories that change the failed endpoint.
- [x] **Undispatched redirect:** [KinD](../../kuberic-kind-tests/README.md#unequal-progress-at-getlsn)
  keeps the old dispatch barrier closed. Require [matching first-round evidence](redirect-handover.md),
  no repeated query at C, new election traffic at B and one Primary
  callback at C. Verify readback, separate admission and later failover to B.
- [x] **Primary promotion before status commit:** [KinD](../../kuberic-kind-tests/README.md#restart-during-the-promotion-status-commit)
  rejects the original owner's two-voter write after a completed swap.
  Exercise both the first candidate and the redirected winner after
  unequal progress. Require the same winner, progress, endpoint and
  `GetLSN` counts across takeover, followed by cold replacement, a second
  failover and writes.
- [x] **Logical promotion recovery:** [KinD](../../kuberic-kind-tests/README.md#logical-promotion-recovery)
  interrupts the three peer replies, role change, catch-up installation
  and quorum wait for both the initial and redirected candidates. Require
  both survivors to finish the original swap, retain the election and
  replay one result before cold replacement. Also interrupt the redirected
  candidate's final configuration callback before its reply is submitted.
- [x] **Held results:** [KinD](../../kuberic-kind-tests/README.md#logical-fm-recovery)
  interrupts copy and the final removal, promotion and admission callbacks.
  A matching unsubmitted reply requires one proven replay, unchanged
  assignments and no duplicate build, role change or election.
- [x] **Bound replacement before launch:** [KinD](../../kuberic-kind-tests/README.md#logical-fm-recovery)
  holds A.2's launch map or A.3's release write. Require two-voter
  negotiation followed by fresh bootstrap and one copy on the same binding.
- [x] **Partial peer connection:** [KinD](../../kuberic-kind-tests/README.md#logical-fm-recovery)
  holds the second voter before peer acceptance for A.2 and A.3. Require
  one connected voter before FM loss, both links before inventory and
  one build on the original binding after recovery.
- [x] **Interrupted replacement registration:** [KinD](../../kuberic-kind-tests/README.md#logical-fm-recovery)
  holds A.2's NodeUp or A.3's empty ReplicaUp before acceptance. Require
  two live peer links, fresh registration under the successor, one copy
  and admission on the same binding.
- [x] **Lost registration reply after commit:** [KinD](../../kuberic-kind-tests/README.md#logical-fm-recovery)
  interrupts A.2 and A.3 after authority acceptance but before the ACK.
  Require a verified unattached host, both voter confirmations, unchanged
  binding and one build without rolling back the checkpoint.
- [x] **Before first Add:** [KinD](../../kuberic-kind-tests/README.md#logical-fm-recovery)
  interrupts both Primary histories with A.2 bootstrapped but empty. Require
  one fresh copy, the original bound placement and one admission.
- [x] **Drained build:** the Primary replays the same successful Add without another copy.
- [x] **Interrupted activation:** the replacement completes its original callback
  before inventory. Both Primary histories require one replay, stable membership
  and subsequent promotion of the rebuilt member.
- [x] **Admission completed before status commit:** [KinD](../../kuberic-kind-tests/README.md#restart-during-the-admission-status-commit)
  rejects the original operator's final write after Primary replacement.
  The new FM must prove the same admission, retain all three processes and
  complete the parent transition without allocating another replica.
- [x] **Responsive survivors at unequal progress:** [KinD](../../kuberic-kind-tests/README.md#unequal-progress-at-getlsn)
  isolates the original Primary's replication traffic to replica 10 only.
  Its RA sees **0 and 1** at GetLSN and recommends replica 30 at the
  original candidate epoch `0x2_0000_0003`. Require the redirected intent
  at `0x3_0000_0004` before dispatch and admission at `0x3_0000_0005`.
  Verify preserved data, catch-up of replica 10 and promotion on the next
  failure. The [standalone pause/resume test](../../kuberic-tests/tests/processes/safety.rs)
  checks ACK-time lag only: the [engine](../../fube/crates/libs/fube-data/src/engine.rs)
  reports received progress, so queued traffic can erase that gap.

### Unsent build reply at handover

**Logical profile:** the [KinD journeys](../../kuberic-kind-tests/README.md#logical-fm-recovery)
release the original copy while disconnected or after successor discovery.
Both require exact replay, one response, no second `BuildIdle`, one
admission, promotion, acknowledged data and normal teardown. Incomplete
copy must not be replayed as success.

### Unsent configuration reply at handover

Interrupt the last `End` callback during Pod loss and operator restart.
For removal and promotion, require
[replay without the terminated peer](fm-handover.md#replay-after-a-confirmed-exit).
Bound the callback wait and revalidate the same
owner, intent, bindings and final native result. Match the local Primary,
partition, epoch, retained request and stable replicas including endpoints
and progress. A failover requires the completed swap, not the earlier
admission record. Require generation negotiation, matching inventories
and exact replay before committing status. A failed, ambiguous or
intermediate result cannot qualify. Prove no repeated activation,
election, lost direct writes or additional allocation.

### Reply retirement review

**Decision: do not remove a queue entry based on a matching result.**
The [logical profile](fm-handover.md#already-implemented-upstream) retains
logical work from the outset. It does not reinterpret the configured
owner's existing queue. The table records why explicit retirement in the
original `6675652` adapter was not selected.

| Evidence | Original adapter (`6675652`) | Required before explicit retirement |
|---|---|---|
| Owner | [`Dispatched`](../../fube/crates/libs/fube-ra/src/entity.rs) carries operation, entity and effect, not the originating FM or physical link. `node.fm_session()` reports the current session. | Bind the accepted request to its original FM source, generation and link lifetime, including replies generated by later RAP or peer completions. Never stamp a delayed result with a new owner. |
| Delivery | [`advance_with_peer`](../../fube/crates/libs/fube-node/src/control/mod.rs) pops a valid reply **after** awaiting send. A failed or cancelled send may leave the same head. A successful local write is not an FM ACK. | Mark the attempt before awaiting I/O. Refuse attempted, ambiguous or in-flight delivery, even after link loss. Require the original link to be closed and drained, not just `!is_live()`. |
| Backlog | `capture` takes a receipt batch only when both reply queues are empty. [`execution_quiescent`](../../fube/crates/libs/fube-node/src/local.rs) does not check buffered command or effect receipts. | Check the Node's undrained receipts as well as the adapter. Preserve every ordinary `fm_quiescent` condition except for the one verified reply. Reject additional work without changing either queue. |
| Fence | [Authorizing a successor](../../kuberic-node/src/authority.rs) permits generation negotiation; the control source changes on generation update. [Pair observation](../../kuberic-node/src/observer.rs) delivers a one-time owner notification. | Stop old ingress, drain any held inbound request and LFUM work, then recheck the same live successor, owner, C/T and assignment after a bounded wait. A cached notification is not a renewable grant. |

**Configured links at `7098c33`.** The [controlled owner](fube-node-api.md)
accounts for undrained receipts, holds writes across cancelled waits and
requires confirmed predecessor closure. `pending_fm_replies()` allows
exact typed comparisons, not request-to-link provenance or retirement.
Its [two-Node tests](../../fube/docs/cluster/ExternalRaDispatch.md#implementation-and-acceptance)
distinguish written-but-unapplied build replay from an unsent reply after
active copy. The Node's
`build_reply_writes` counts only `Written` events for an `AddReplicaReply`
action ID. Neither that counter nor an empty queue proves FM receipt.

Do not intercept `take_effect_receipts()` in Kuberic. It drains the whole
batch and cannot restore unrelated receipts on rejection. `retire_peer`
only retires peer work. Replacing a live adapter would lose other obligations
and retired peer fences. Select routes through the single owner instead.
Never fabricate an ACK or move an old attempt onto a new link.

**Logical profile regression cases:** test a second receipt behind the
head, a mixed batch, an identical result from another operation, a
cancelled send and a changed grant. Require bounded backpressure and
independent negotiation, not FIFO bypass. Only the native core can
supersede an unsubmitted result after proven replay. Preserve unresolved
work and the binding fence on refusal.

## Interruption matrix

Inject each failure before and after the named boundary. A safe refusal
must retain accepted authority and explain the missing evidence. It is not
a successful availability test.

| Interruption | Required outcome |
|---|---|
| Child launch, parent exit or application exit during registration | Neither an orphan nor a second child may serve. No unverified launch is admitted. |
| RA drive loop blocked, IPC thread still running | Lease renewal stops on the health deadline; check this separately from stopping the entire host. |
| Bootstrap after allocation, before first C | Resume only the exact bootstrap or block. No second initial Primary. |
| FM status write commits but response is lost | Reread and reuse the exact accepted epoch and identities. No duplicate allocation. |
| Peer connection lost, old process alive | Keep unaffected links usable. No inference of death or permission to rebind. |
| FM exits after native Secondary removal, before the two-voter write | Verify the retained loss, failed Pod, both inventories and original Primary's exact replay. Commit before releasing the Pod. |
| FM exits during the final Secondary removal callback | Keep the failed pair and intent until both survivors finish and replay the exact removal. |
| Build completes but reply is lost | Require matching replay or observation before admitting that Idle; a new Idle cannot inherit completion. |
| FM exits while copy is active | Finish and replay only the original build. |
| FM exits during Secondary activation | Complete the original peer work before inventory; never accept an intermediate configuration. |
| FM exits during final admission | Require three completed inventories and exact replay. |
| Replacement fails before admission | Require verified exit and native removal before one more allocation; never count the failed Idle as a voter. |
| B.1 loses volatile state after A.1+B.1 acknowledge X; A.1 then disappears | B.2+C.1 must not elect a Primary or claim X survived. |
| FM dies after promotion, before C is committed | Recover the exact result from original participants or block. A role label alone is insufficient. |
| FM dies during promotion, catch-up or peer exchange | The survivors must finish the original swap, retain the original election samples and prove the result by replay. |
| One pair dies and FM restarts before repair | Fence old FM sessions, account for the absent binding and resume with original survivors or block. No dependency on a dead RA's ACK. |
| Coordinator dies during demotion, GetLSN, catch-up, deactivation, activation or final reply | Test each stage separately, then with FM restart. No rollback to C, blind epoch advance or reuse of a lost vote. |
| Lagging Secondary is force-closed during handoff | No all-up completion is invented. Retire the pair only under a validated down-member result. |
| Delete races with crash | Distinguish actual native deletion, abnormal termination and normal cleanup; do not clear finalizers on absence. |

## Gates beyond confirmed loss

- **Network partition:** keep the old Primary reachable by a direct client.
  Verify no conflicting commits and no stale reads presented as current after
  takeover. Withhold one required survivor response and require refusal.
- **FM takeover:** leave the old control connection open. Verify stale effects
  and late completions cannot mutate newer authority. Exercise a missing
  participant as well as the original all-live case.
- **Interrupted handoff:** prove safe continuation or supersession for each
  supported stage. Demonstrate preservation of acknowledged writes under
  delayed replies and divergent progress. Keep unproven stages explicitly
  blocked, even if all three Pod names are visible again.
- **Persistent reopen:** establish the [recovery evidence contract](reconstruction.md#persistent-applications-are-a-separate-contract)
  for mismatched storage, interrupted copy and divergent histories before
  counting any recovered vote.

For each blocked case, identify the missing fact and its last reliable
source. Prefer a protocol observation or safe supersession. Add a durable
FM receipt only if its timing closes the demonstrated crash window. Do not
introduce a remote copy of RA state by default.
