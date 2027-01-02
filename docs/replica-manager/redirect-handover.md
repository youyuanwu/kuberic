# R27: hand over a committed Primary redirect before dispatch

**Enable [pending promotion restart](../../kuberic-operator/README.md#restart-before-the-promotion-status-commit)
on matching operator and Node builds.** [youyuanwu/fube#147](https://github.com/youyuanwu/fube/pull/147)
at `06851f3` allows `LogicalNode` to upload
inventory and activate a successor Failover Manager (FM) route when a
volatile 3/2 failover candidate has finished its round with `ChangeConfiguration`.
Preserve that outcome as a **recommendation**, not a successful promotion.
Keep the ordinary `ControlledNode` rebind, replay and replacement rules.

Kuberic owns the accepted redirect and the failed pair's exit proof. Fube
owns Reconfiguration Agent (RA) state, delivery obligations and the next
election. This requires no new Service Fabric message, persistent RA store
or Kubernetes dependency in fube.

## What the pin provides

- **R27a:** The RA projects current roles only, stops timer-driven
  recommendations and [clears ordinary failover reply LSNs][reply]
  without erasing local election evidence. Kuberic now consumes these
  projections for live reports, completed replay and held results.
- **R27b:** [Redirect evidence][evidence] pins the original volatile 3/2
  election. The [logical owner][logical] rechecks the closed and live
  peer bindings, generation and drained result. Ordinary rebind is unchanged.
- **R27c:** The [process fixture][process] exercises real unequal progress,
  both survivor orders, retry intervals, catch-up and a later write. It
  also refuses held, reserved, rebound and superseded cases. Its [FM
  ledger][ledger] survives; it is not Kuberic's restarted operator.

Kuberic [compares both first-round histories](#kuberic-integration)
before dispatch. It carries the selected range through live dispatch and
reconstruction and ignores delayed copies of the accepted recommendation.

## Reproduction on R26

Start with the [unequal-progress KinD journey](../../kuberic-kind-tests/README.md#unequal-progress-at-getlsn)
on [fube `fe112dc`](https://github.com/youyuanwu/fube/commit/fe112dc120389c852dcbf933dbca24f8adba6100).
A (replica 20) and C (30) acknowledge a write; B (10) remains responsive
but has not received it. A exits. The following are **configuration**
epochs; the data-loss epoch stays at 1. FM generation is independent.

| Epoch | FM decision | What actually ran |
|---|---|---|
| E0 `0x1_0000_0002` | Committed A Primary, B and C Secondary | Last completed three-voter admission. |
| E1 `0x2_0000_0003` | Nominate B after confirmed A exit | B observes local LSN 0 and remote LSN 1. Only C.1 has initialized `[first, last] = [1, 1]` in the recommendation. B reverts to Secondary. |
| E2 `0x3_0000_0004` | Commit C in the accepted loss, still based on E0 | Stop before C receives `DoReconfiguration`. E2 is not the completed membership. |

In the probe, keep the [operator barrier](../../kuberic-operator/src/plan.rs)
closed instead of [releasing it](../../kuberic-kind-tests/src/host/progress.rs)
after `redirect_committed`. Restart the operator with pending-promotion
recovery enabled. Both RAs were Secondaries at E1 with zero Primary
callbacks and no queued FM replies. B retained `ChangeConfiguration`;
C retained the answered `GetLSN` query and no swap. C's host refused
`stale completed configuration`, the other route closed, and the parent
blocked with E0 intact. This was a temporary probe, not a passing test.

The R26 probe encountered two independent guards:

- **Fube R26:** logical inventory readiness used the [continuation
  check][continuation], which rejects every swap except `Complete`.
  R27 adds a separate [logical readiness path][logical] for this case.
- **Kuberic R26:** [retained request validation][host] expected the completed
  admission or swap to match the installed epoch. Here both survivors
  retain E0 admission history, have observed E1 and cannot prove E2.
  Neither [first dispatch nor completed replay](reconfiguration.md#pending-primary-promotion)
  describes this state.

## Service Fabric semantics

**Validation against [the historical SF source][sf-source]:** the two
election rounds and the need for a [successful final reply][sf-commit]
match. This is a source comparison,
not an interoperability result or a claim about current SF binaries.

1. [Phase 1][sf-quorum] checks previous and current configurations. If
   another replica wins, the [RA sends `ChangeConfiguration`][sf-finish]
   instead of starting local catch-up. It [restores previous roles and
   clears LSNs][sf-revert] without undoing the attempted epoch. SF
   [ends the round][sf-end] with [stage `None` and a retained result][sf-reset].
   Fube's `SwapStage::ChangeConfiguration` represents that result, not
   ongoing catch-up.
2. The [recommendation][sf-selected] exposes progress only for the
   selected replica. On the live-candidate path the [FM changes Primary,
   advances the epoch and schedules `DoReconfiguration`][sf-fm]. The new
   candidate must perform its own `GetLSN`. The RA, not the recovering
   FM, applies [deactivation history and catch-up eligibility][sf-history].
3. A [same-epoch retry][sf-retry] at B returns the recommendation, not
   `DoReconfigurationReply`. Although FM emits `ChangeConfigurationReply`,
   the RA [marks it deprecated][sf-deprecated] and [rejects it][sf-reject].
   Do not invent an acknowledgement gate or use it to retire queued work.

### Compatibility requirements

| Boundary | SF evidence and consequence for R27 |
|---|---|
| Recommendation | SF sends [current roles with previous role `None`][sf-roles], as the [native retry test][sf-repeat-test] shows. R27 [projects current roles][recommend]. Kuberic [checks that projection][decision] and retains previous roles from the frozen E1 intent. |
| Redirected request | SF [keeps LSNs on the live redirect][sf-fm], [advances only the current epoch][sf-epoch] and [copies the replica descriptions into the request][sf-body]. Kuberic [preserves only C's range][range-test]. It is input, not a quorum certificate: the RA [accepts supplied progress][sf-input] and [issues fresh local and peer queries][sf-round]. |
| Retry ownership | SF [regenerates pending `DoReconfiguration` at the FM][sf-pending]. Its [RA resend path][sf-resend] does not periodically send a finished recommendation. B can answer a repeated E1 request. At the FM a delayed E1 report after acceptance of E2 is [stale][sf-stale] and [gets no second reply][duplicate-test]. |
| Upload and completion | SF [omits LSNs from LFUM][sf-lfum]. It also [completes the round before replying][sf-finish-reply], [clearing progress][sf-clear] from the [reply descriptors][sf-reply]. Kuberic [checks retained progress on the candidate][progress-check] separately from the R27 wire reply. Never substitute E1 samples for E2. |

The two-survivor barrier, retained query evidence, one-redirect limit and
physical exit proof are Kuberic policy. In particular, SF [installs the
query epoch and clears the sender after replying][sf-query]; it need not
retain a copy of C's reply for a future FM. The [generation ACK][sf-ack]
advances the send generation, not the partition epoch or Primary role.

## Fube contract

Limit the exception to the logical route. A terminal recommendation ends
B's attempt, **not** the partition reconfiguration. Do not merely add
`ChangeConfiguration` to the shared list of completed stages.

1. Require an unfenced, open Ready Secondary, completed previous admission,
   a successful failover recommendation for the exact live peer and
   retained local and remote progress for that attempt. Require the original
   failed Primary down and Dropped in the intent, the previous roles
   restored, no intermediate configuration and no local Primary endpoint.
   Exclude planned swaps, data loss, persistent replicas and unresolved
   builds, removals or role callbacks.
2. Require the old FM connection closed and joined, the successor grant
   current and the survivor binding unchanged. Apply the existing execution,
   receipt, peer, delivery and generation checks. Recheck the evidence at upload
   and activation; an expired grant or changed snapshot invalidates the
   attempt. Do not mutate RA state to obtain a stable-looking inventory.
3. Separate [automatic timer work][timer] from [explicit retry][retry-test].
   R27 [excludes terminal recommendations][retry] from the timer. For this
   failover outcome, do not generate unsolicited recommendations on timer
   ticks, including after activation. Preserve the initial send and
   regenerate the saved report on an exact, still-current E1 request
   without starting another election. An already queued, in-flight or
   uncertain report is outside this exception and must not be discarded,
   retargeted or treated as delivered. Do not pause unrelated peer work.
4. After activation the selected candidate can receive the higher-epoch
   request. B must accept C's valid [new progress query][query] and
   participate as Secondary without a new Open or a Primary callback.
   Activation alone must not issue reconfiguration, alter membership or
   authorize a peer replacement.

## Kuberic integration

1. Claim only a new FM owner. Preserve E0, the exact accepted E2 loss
   naming C, the original Pod bindings and A's verified termination and
   endpoints. Keep routing disabled and A's resources retained.
2. At the [readiness barrier][barrier] require B's exact E1 request,
   recommendation and progress, and C's matching E1 query from B and
   successful reply. Bind both observations to the grant, partition,
   incarnations and epochs. Compare the selected identity, progress and
   deactivation history across the two observations. Use bounded,
   transient evidence on Kuberic's readiness channel, not CRD fields or
   new RA wire fields. The [local failover unit map (LFUM)][lfum] omits LSNs.
   Each Node [checks its own snapshot][votes] against the grant and sends
   only the range and deactivation epoch/catch-up LSN for this attempt.
   A completed E2 instead requires C's original range from the retained
   swap intent and B's completed Secondary vote. Never mix the two paths.
3. Validate each LFUM against its own history, not by requiring byte
   equality. B's [reverted view][revert] retains A as
   Dropped/down; C's [queried view][query] still describes A in the old
   roster. Neither is a live-Primary report. Require both original
   survivors and reject any other disagreement. If E2 has already
   started, use the existing interrupted-swap path, never this shortcut.
4. After both upload confirmations, restore the [accepted decision][decision].
   Fence stale E1 traffic before processing a candidate change. Revalidate
   the parent before dispatching E2 to C through the ordinary proposal
   barrier. Keep E0 as the previous configuration, A's dropped descriptor
   and the original survivor endpoints. Use the same selected range as the SF-aligned
   live request. Ignore a late E1 report without sending another ACK,
   allocating E3 or resetting E2's retry budget.
5. Require C's successful E2 result with the two exact voters and new
   endpoint before committing membership. Verify progress from the
   retained E2 exchange; do not require initialized LSNs in the reply.
   Then resume normal cleanup, copy and separate admission at
   `0x3_0000_0005`. On conflicting evidence, timeout or another loss,
   block without inventing a winner.

## Acceptance gates

- **Implemented upstream:** the [logical process fixture][process] covers both
  survivor arrival orders. Cross a retry interval during disconnection
  and negotiation. Prove unchanged E1 evidence, one correlated inventory
  per survivor, no unsolicited recommendation, and one fresh E2 election
  at C. Retry E1 at B before E2 and require the original recommendation
  without a new election. Count election rounds, not retransmitted packets.
- **Refusal cases:** stale generation, changed binding, missing or
  mismatched progress, unresolved delivery, a held report and an active
  nonterminal swap must not gain this permission. Preserve existing
  duplicate, ordinary rebind and completed-swap behavior.
- **Wire compatibility:** exercise an SF-shaped report with no previous
  roles, C's range in E2, a stale E1 report after E2, and a successful
  final reply with invalid LSNs. Update live and recovered dispatch,
  replay validation and their fixtures together. For an already completed
  E2, verify the original request against C's retained swap intent: LFUM
  cannot reconstruct the selected range. Do not weaken checks for wrong
  source, incarnation, epoch, membership or absent E2 evidence.
- **Kuberic:** reject mixed votes, a changed exit
  or candidate, and an uncommitted redirect. [Run the KinD scenario][kind] with
  no release to the old operator. Require no second E1 election, one
  Primary callback at C, no early routing or cleanup, readback of the
  acknowledged write, B catching up, later promotion of B and teardown.

[logical]: ../../fube/crates/libs/fube-node/src/control/controlled/logical.rs#L324-L443
[evidence]: ../../fube/crates/libs/fube-ra/src/redirect.rs
[reply]: ../../fube/crates/libs/fube-ra/src/swap.rs#L1227-L1252
[ledger]: ../../fube/crates/tools/fube-cluster/src/fm.rs#L1334-L1414
[continuation]: ../../fube/crates/libs/fube-node/src/control/controlled/bindings.rs#L344-L378
[host]: ../../kuberic-node/src/handover.rs#L18-L51
[timer]: ../../fube/crates/libs/fube-node/src/local.rs#L3206-L3226
[retry]: ../../fube/crates/libs/fube-ra/src/swap.rs#L38-L49
[query]: ../../fube/crates/libs/fube-ra/src/swap.rs#L665-L763
[revert]: ../../fube/crates/libs/fube-ra/src/redirect.rs#L41-L53
[lfum]: ../../fube/crates/libs/fube-ra/src/generation.rs#L219-L342
[barrier]: ../../kuberic-fm/src/readiness.rs
[decision]: ../../kuberic-fm/src/state.rs#L2061-L2197
[votes]: ../../kuberic-fm/src/redirect.rs
[kind]: ../../kuberic-kind-tests/README.md#unequal-progress-at-getlsn
[process]: ../../fube/crates/tools/fube-cluster/src/node/report_tests/controlled/logical/process/redirect.rs
[recommend]: ../../fube/crates/libs/fube-ra/src/redirect.rs#L29-L39
[retry-test]: ../../fube/crates/libs/fube-ra/tests/entity.rs#L8620-L8667
[range-test]: ../../kuberic-tests/tests/reconciliation.rs#L2053-L2139
[duplicate-test]: ../../kuberic-tests/tests/wire.rs#L750-L759
[progress-check]: ../../kuberic-node/src/handover.rs#L1075-L1101
[sf-source]: https://github.com/microsoft/service-fabric/tree/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover
[sf-commit]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnitMessageProcessor.cpp#L413-L518
[sf-end]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/ReconfigurationState.cpp#L206-L215
[sf-reset]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/ReconfigurationState.cpp#L58-L64
[sf-history]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L2094-L2158
[sf-roles]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/Replica.cpp#L183-L186
[sf-repeat-test]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/Test.StateMachine.DoReconfiguration.cpp#L221-L235
[sf-epoch]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnit.cpp#L878-L896
[sf-body]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnit.cpp#L1524-L1548
[sf-input]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L1890-L1927
[sf-round]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L2204-L2239
[sf-pending]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/PendingTask.cpp#L131-L137
[sf-resend]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L3667-L3754
[sf-stale]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnitMessageTask.cpp#L195-L212
[sf-lfum]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/Replica.cpp#L217-L231
[sf-finish-reply]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L3263-L3272
[sf-clear]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L3376-L3425
[sf-reply]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L3487-L3495
[sf-query]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L624-L703
[sf-ack]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/GenerationStateManager.cpp#L315-L330
[sf-quorum]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L3013-L3055
[sf-finish]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L2902-L2923
[sf-revert]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L3543-L3575
[sf-selected]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L4153-L4188
[sf-fm]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnitMessageProcessor.cpp#L529-L660
[sf-retry]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L1355-L1383
[sf-deprecated]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/Communication.MessageMetadataTable.cpp#L46
[sf-reject]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/MessageHandler.cpp#L162-L166
