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
  Keep the unequal-progress case open until real GetLSN results demonstrate it.

### Where local evidence ends

The [mock Pod supervisor](../../kuberic-tests/src/process/controller.rs)
launches Node hosts directly and disables their direct Kubernetes authority
observer. Exercise [authority watches](../../kuberic-tests/tests/node_authority.rs)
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

These are integration gaps relative to the proposed profile, not regressions
in the current fixed-Node profile or evidence that an RA store is required.

- [x] **ControlledNode API availability:** [the current pin](fube-node-compatibility.md#what-the-new-pin-covers)
  provides lifecycle observations, typed executor close, exact FM reply
  matching and an irreversible local failure fence.
- [x] **LogicalNode API availability:** [R10](fm-handover.md#r10-recovery-contract)
  covers replay after verified peer exit, fenced replacement and attach-first startup.
- [x] **LogicalNode opt-in:** coordinate readiness and LFUM completion
  across Pods and exercise [logical recovery](../../kuberic-kind-tests/README.md#logical-fm-recovery)
  separately from the configured-link refusal controls below.
- [x] **ControlledNode adoption:** [both Node lifetimes](../../kuberic-node/src/dispatch.rs)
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
- [x] **Opt-in deployment:** the [KinD journey](../../kuberic-kind-tests/README.md#disposable-pair-qualification)
  exercises application and RA host loss, kubelet termination, changed
  Pod IPs, scoped Node API access, two rebuilds and live ClusterIP routing.
  It requires an intact supervisor, a running operator and healthy workers.
- [x] **Replacement host loss during copy (refusal only):** [KinD](../../kuberic-kind-tests/README.md#replacement-loss-during-copy)
  kills the bound Idle's RA host after Secondary loss on both FM profiles.
  Match `status.failedReplacement` against the actual container exit. Retain
  the two voters, assignment and failed resources with routing disabled. Check the original
  survivors after the copy callback deadline. The [FM state test](../../kuberic-tests/tests/reconciliation.rs)
  also rejects staged build and admission replies after a disconnect.
- [x] **Native failed Idle retirement:** [fube R12](failed-idle-retirement.md#fube-r12)
  covers both Primary histories and three pre-admission failure points,
  with scripted FM acceptance of the removal.
- [x] **Second fresh allocation before admission:** the
  [controller test](../../kuberic-tests/tests/operator.rs) injects conflicts
  and lost status responses at retirement, removal, allocation and binding.
  [KinD](../../kuberic-kind-tests/README.md#retry-a-failed-idle) exercises all
  three failure points on both Primary histories with `retryFailedIdle`.
- [x] **Healthy FM restart:** the [KinD restart journeys](../../kuberic-kind-tests/README.md#healthy-fm-restart)
  restart once after initial admission, first Primary repair or first
  Secondary repair. They preserve all three current replicas, the Primary
  endpoint and acknowledged data across generation negotiation. Each then
  requires another repair and Service write. In the Secondary case the
  rebuilt member takes over from the failed Primary.
- [x] **FM restart with one removed pair:** [KinD](../../kuberic-kind-tests/README.md#restart-with-two-survivors)
  holds the failed Pod after Secondary removal or completed Primary failover.
  It restarts the operator, checks the committed Primary and both surviving
  processes, and requires one admission followed by successful promotion of
  the rebuilt member and further writes.
- [x] **Configuration reply written but not processed:** [KinD](../../kuberic-kind-tests/README.md#configuration-reply-written-before-fm-exit)
  pauses the old FM at `End` during Secondary removal, Primary promotion
  and admission under either Primary. Release the callback with the old
  socket open and require the original owner to drain before FM exit.
  Require one exact successor replay, no new election and no repeated
  build or activation for an already completed admission.
- [x] **Secondary removal before status commit:** [KinD](../../kuberic-kind-tests/README.md#restart-during-the-secondary-removal-status-commit)
  rejects the first owner's two-voter write. Keep the original bindings
  and accepted three-voter loss until both survivors prove removal. Require
  the successor's exact two-voter commit before replacement, unchanged
  Primary routing after repair and later promotion of the rebuilt member.
- [x] **FM exit during the final Secondary removal callback (refusal only):**
  [KinD](../../kuberic-kind-tests/README.md#restart-during-the-final-secondary-removal-callback)
  holds `End` after the surviving Secondary's activation. The Primary
  keeps an unsent result and commits direct writes across the interruption.
  Require the original three-voter loss, failed Pod and ConfigMap, no
  replacement and the surviving Secondary's applied LSN.
- [x] **Primary promotion before status commit:** [KinD](../../kuberic-kind-tests/README.md#restart-during-the-promotion-status-commit)
  rejects the original owner's two-voter write after a completed swap.
  Require the same winner, progress, endpoint and `GetLSN` counts across
  takeover, followed by cold replacement, a second failover and writes.
- [x] **Logical promotion recovery:** [KinD](../../kuberic-kind-tests/README.md#logical-promotion-recovery)
  interrupts the three peer replies, role change, catch-up installation
  and quorum wait. Require both survivors to finish the original swap,
  retain the election and replay one result before cold replacement.
  The configured-link cases below remain refusal controls.
- [x] **FM exit during promotion peer exchanges (configured refusal):**
  [KinD](../../kuberic-kind-tests/README.md#restart-during-promotion-peer-exchanges)
  withholds `GetLSNReply`, `DeactivateReply` or `ActivateReply` before send. Release the
  gate after disconnect and verify the exact pending action and both
  generation-one sessions survive refusal. Require no listener during
  election and read-only access during deactivation and activation.
  A completed Secondary must not count as an acknowledgement at the candidate.
- [x] **FM exit during Primary role change (configured refusal):** [KinD](../../kuberic-kind-tests/README.md#restart-during-primary-role-change)
  holds the candidate at `Catchup` until its handover is refused. The
  callback then returns but the swap stops at `Deactivate`. Both survivors
  remain at generation one with unchanged election and build counts.
  The candidate serves the acknowledged value directly but rejects a
  write. The Service stays disabled and the parent retains the original
  loss, three voters and failed Pod.
- [x] **FM exit during promotion catch-up (configured refusal):**
  [KinD](../../kuberic-kind-tests/README.md#restart-during-promotion-catch-up)
  holds replica-set installation and the quorum wait separately. Require
  an open listener that refuses reads and writes, followed by read-only
  access at `Deactivate`. Preserve both original progress samples and
  generation-one sessions without another election or allocation.
- [x] **FM exit during the final promotion callback (refusal only):**
  [KinD](../../kuberic-kind-tests/README.md#restart-during-the-final-promotion-callback)
  holds `End` after peer activation. The candidate refuses writes until
  release. Its completed reply remains queued on generation one while
  the Secondary also stays on generation one. Verify native writes independently
  of the disabled Service and blocked parent.
- [x] **FM exit during active copy (refusal only):** [KinD](../../kuberic-kind-tests/README.md#restart-during-active-copy)
  holds the Primary's copy-state enumeration across restart. Completion
  leaves an unsent reply on the fenced session. No additional `AddReplica`
  submission, vote, new allocation or client routing is allowed.
- [x] **Build reply written but not processed:** [KinD](../../kuberic-kind-tests/README.md#restart-after-build-completion)
  stops FM 1 before releasing the original Primary's copy stream. Require
  one completed reply write and a drained owner before killing FM 1.
  FM 2 must recover by exact replay without enumerating copy state again.
- [x] **Build completed before admission intent:** [KinD](../../kuberic-kind-tests/README.md#restart-after-build-completion)
  rejects the first `admitRepair` write after Primary replacement. The
  successor must recover the build result, admit that Idle once and
  preserve acknowledged writes through its subsequent promotion.
- [x] **Activation interrupted after Secondary replacement:** [KinD](../../kuberic-kind-tests/README.md#restart-during-secondary-activation)
  holds the new replica's Secondary callback across operator restart. Require
  a successor-generation `Activate` for that replica only, no new build,
  the same C/T until the final reply, and promotion with acknowledged data intact.
- [x] **Activation interrupted after Primary failover:** hold the first
  replacement's callback with the promoted candidate at `Activate`. Require
  the same completed election, endpoint and progress, one accepted FM
  replay, unchanged `GetLSN` and `AddReplica` counts, and no activation
  retries to the surviving Secondary. The rebuilt member must later lead.
- [x] **Admission completed before status commit:** [KinD](../../kuberic-kind-tests/README.md#restart-during-the-admission-status-commit)
  rejects the original operator's final write after Primary replacement.
  The new FM must prove the same admission, retain all three processes and
  complete the parent transition without allocating another replica.
- [x] **FM exit during the final admission callback (refusal only):**
  [KinD](../../kuberic-kind-tests/README.md#restart-during-the-final-admission-callback)
  holds `End` on the original or promoted Primary after both activation
  replies. Check both Secondaries' applied LSNs before release and after
  `Blocked`. Keep the two-voter baseline, admission intent, exact successor
  and one unsent native result.
- [ ] **Kuberic integration tests:** qualify the unequal-progress variant.
  Fube [models history-aware redirection](../../fube/crates/libs/fube-ra/tests/entity.rs),
  but its [restart journey](../../fube/crates/tools/fube-cluster/src/tests/restart.rs)
  waits for both Secondaries to apply X. Kuberic's [redirection tests](../../README.md#failover-candidate-redirection-scripted-qualification)
  inject the recommendation. In the [real pause/resume journey](../../kuberic-tests/tests/processes/safety.rs),
  replica 10 was at 0 and replica 30 at 1 when the write was acknowledged.
  After Primary death and resume, the winning RA's `failover_progress`
  showed **1 and 1** at GetLSN. Pausing through the query instead makes the
  replica unresponsive. The [engine](../../fube/crates/libs/fube-data/src/engine.rs)
  reports received progress on a Secondary, so holding application apply
  alone is insufficient. The pinned [fixture](../../fube/crates/samples/hosting-local-app/src/main.rs)
  has copy and role barriers but no selective replication-receive barrier.
  A qualification-only gate before receipt on one established data link,
  independent of RAP and RA control, would allow a deterministic test.
  This is a fixture gap, not an established election defect.

### Unsent build reply at handover

Reproduced on fube `667565267f1438e25f47dab834b7d9887159c93b` with
`active_copy_fm_restart`. Remove Secondary 10, retain Primary 20 and
Secondary 30 at epoch `1:4294967299`, and bind replica 31/31 on Node
incarnation 2. Hold the Primary's real `get_copy_state` stream, kill FM 1,
then release it after FM 2 withdraws routing and the old link closes.

The expected recovery is to finish the original build once and prove its
result to FM 2 before admission. Instead, the Idle and Secondary finish
generation 2 uploads, but the Primary stays on generation 1. Its RA
records result 0 and the adapter holds **one** matching `AddReplicaReply`.
The [RA](../../fube/crates/libs/fube-ra/src/peer.rs) can replay that success,
but the [adapter](../../fube/crates/libs/fube-node/src/control/mod.rs)
exposes the queue read-only and `resume_fm_after_quiescence` rejects it.
This is not a missing application checkpoint. Kuberic cannot safely
retire that transport obligation with the current public API.

The [configured barrier](fm-handover.md#configured-recovery-barrier) now
leaves **all** participants on generation one when the Primary cannot
connect, unlike the historical reproduction above.

**Logical profile:** the [KinD journeys](../../kuberic-kind-tests/README.md#logical-fm-recovery)
release the original copy while disconnected or after successor discovery.
Both require exact replay, one response, no second `BuildIdle`, one
admission, promotion, acknowledged data and normal teardown. Incomplete
copy must not be replayed as success. Keep the configured-link refusal
as a control.

### Unsent configuration reply at handover

On the same pin, `late_removal_fm_restart` removes Secondary 10 with
Primary 20 and Secondary 30. Hold the current-configuration callback at
`1:4294967299`, restart FM 1 and release after the Primary refuses
handover at `End`. Replica 30 negotiates generation two. Replica 20
finishes at generation one with a matching successful `DoReconfigurationReply`
and `fm_quiescent == false`. Replica 30 applies LSN 2 while held and LSN 3
after `Blocked`. The late promotion and admission cases above reproduce
the same delivery problem with different retained requests. With the
configured barrier, no participant advances generation in these refusals.

**Kuberic gate for R10:** repeat late `End` after Pod loss and operator
restart. For removal and promotion, require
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
| Fence | [Authorizing a successor](../../kuberic-node/src/authority.rs) permits generation negotiation; the control source changes on generation update. [Pair observation](../../kuberic-node/src/observer/pairs.rs) delivers a one-time owner notification. | Stop old ingress, drain any held inbound request and LFUM work, then recheck the same live successor, owner, C/T and assignment after a bounded wait. A cached notification is not a renewable grant. |

**Configured links at `7098c33`.** The [controlled owner](fube-node-api.md)
accounts for undrained receipts, holds writes across cancelled waits and
requires confirmed predecessor closure. `pending_fm_replies()` allows
exact typed comparisons, not request-to-link provenance or retirement.
Its [two-Node tests](../../fube/docs/cluster/ExternalRaDispatch.md#implementation-and-acceptance)
distinguish written-but-unapplied build replay from an unsent reply after
active copy. The three-Node KinD cases exercise both outcomes with the
same initial Secondary loss, replacement and parent authority. The Node's
`build_reply_writes` counts only `Written` events for an `AddReplicaReply`
action ID. Neither that counter nor an empty queue proves FM receipt.

Do not intercept `take_effect_receipts()` in Kuberic. It drains the whole
batch and cannot restore unrelated receipts on rejection. `retire_peer`
only retires peer work. Replacing a live adapter would lose other obligations
and retired peer fences. Select routes through the single owner instead.
Never fabricate an ACK or move an old attempt onto a new link.

**Local qualification, not an authorization API.** The
[Node](../../kuberic-node/src/handover.rs) records `offline_reply` only
when a previously empty FM queue gains a single result and the drive
loop offers no FM link. A route, attempted send or buffered receipt
invalidates the observation. Validate the observed session against the
configured incarnation and proposed, receive and send generations, and
the dispatch against the exact partition and live Primary. For a build
check `RemoteIdle` and the retained successful build. For configuration
check the completed request and stable reply, using the swap at its own
epoch rather than a previous admission. A single promotion reply can
match both `queued_configuration_replies` and `queued_failover_replies`;
do not add those counts. This does **not** prove the
original request's transport provenance, an empty hidden backlog, or
current parent authority. It is never read by the recovery decision.

**Controlled owner gate.** Withhold the first FM reply while another
arrives. The second enters the FIFO if capacity permits; a full destination
leaves receipts on the Node. Suppress the stamp for multiple results or
if either receipt count is nonzero, including
when a backlog appears after capture. Late promotion and removal can
leave additional receipts behind an exact successful configuration reply.
[KinD](../../kuberic-kind-tests/src/host.rs) checks that the collected
reply still matches the committed result, the original generation remains
blocked, and the stamp is absent in that case. Revoke a lost FM binding before
`advance` and verify that valid offline build, promotion and configuration
results keep their original action IDs through refusal. Test an obsolete
head separately; its retirement while active is not a delivery receipt.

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
| FM exits during the final Secondary removal callback | Retain the failed pair and outstanding loss. Do not count the Secondary's completed inventory or applied writes as proof of FM acceptance. |
| Build completes but reply is lost | Require matching replay or observation before admitting that Idle; a new Idle cannot inherit completion. |
| FM exits while copy is active | Preserve the original build. Configured links block on an unsent reply. With `LogicalNode`, negotiate with that result held and prove exact replay without another copy. |
| FM exits during the first replacement's Secondary callback | Require the matching activation flag, both completed Secondary views and the committed Primary's exact pending activation. After promotion also require completed failover history. Otherwise block. |
| FM exits during the Primary's final admission update | Do not count completed Secondary views or replication progress as FM acceptance. Preserve the allocation and account for an active writer. |
| Replacement fails before admission | Record only a verified exit. Do not count its vote, reuse its identity or allocate another pair without native retirement and a new allocation fence. |
| B.1 loses volatile state after A.1+B.1 acknowledge X; A.1 then disappears | B.2+C.1 must not elect a Primary or claim X survived. |
| FM dies after promotion, before C is committed | Recover the exact result from original participants or block. A role label alone is insufficient. |
| FM dies with a progress, deactivation or activation reply still on the surviving Secondary | Configured links block at the original stage. [R10 integration](fm-handover.md#connection-lifecycle) must finish the original exchange between survivors before generation updates. Do not count an unsent reply or restart the election. |
| FM dies during the candidate's Primary callback | Block without a completed swap. Check direct access separately from Service routing; a successful read is not write authority. |
| FM dies during catch-up installation or quorum wait | An open listener grants neither reads nor writes. Configured links block; logical links must finish the original swap before inventory and replay. |
| FM dies after peer activation, during the final configuration callback | Keep the unsent swap result and original loss. A blocked FM can coexist with a writable native Primary. |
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
