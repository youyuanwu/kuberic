# R27 proposal: hand over a committed Primary redirect before dispatch

**Request for fube, not implemented.** Allow `LogicalNode` to upload
inventory and activate a successor Failover Manager (FM) route when a
volatile 3/2 failover candidate has finished its round with `ChangeConfiguration`.
Preserve that outcome as a **recommendation**, not a successful promotion.
Keep the ordinary `ControlledNode` rebind, replay and replacement rules.

Kuberic owns the accepted redirect and the failed pair's exit proof. Fube
owns Reconfiguration Agent (RA) state, delivery obligations and the next
election. This requires no new Service Fabric message, persistent RA store
or Kubernetes dependency in fube.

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

There are two independent guards:

- **Fube:** [logical inventory readiness][logical] calls the [continuation
  check][continuation], which rejects every swap except `Complete`.
  Both `GenerationUpdate` and `activate_fm` require readiness.
- **Kuberic:** [retained request validation][host] expects the completed
  admission or swap to match the installed epoch. Here both survivors
  retain E0 admission history, have observed E1 and cannot prove E2.
  Neither [first dispatch nor completed replay](reconfiguration.md#pending-primary-promotion)
  describes this state.

## Service Fabric semantics

The historical Service Fabric source distinguishes three outcomes:

1. [Phase 1][sf-quorum] checks previous and current configurations. If
   another replica wins, the [RA sends `ChangeConfiguration`][sf-finish]
   instead of starting local catch-up. It [restores previous roles and
   clears LSNs][sf-revert] without undoing the attempted epoch.
2. The [recommendation][sf-selected] exposes progress only for the
   selected replica. On the live-candidate path the [FM changes Primary,
   advances the epoch and schedules `DoReconfiguration`][sf-fm]. The new
   candidate must perform its own `GetLSN`. The FM must not rank raw
   LSNs from different histories or transfer B's quorum result to C.
3. A [same-epoch retry][sf-retry] at B returns the recommendation, not
   `DoReconfigurationReply`. Although FM emits `ChangeConfigurationReply`,
   the RA [marks it deprecated][sf-deprecated] and [rejects it][sf-reject].
   Do not invent an acknowledgement gate or use it to retire queued work.

The following two-survivor barrier and one-redirect limit are Kuberic
policy, not requirements of every SF FM restart.

## Requested fube contract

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
3. Handle the [local retry timer][timer] explicitly. `ChangeConfiguration`
   [remains retryable][retry]; a drained observation at disconnect does
   not guarantee an empty queue at activation. During handover, defer
   regeneration of this recommendation rather than dropping an effect.
   Preserve ordinary same-epoch retries. An already queued, in-flight or
   uncertain report is outside this exception and must not be discarded,
   retargeted or treated as delivered. Do not pause unrelated peer work.
4. After activation the selected candidate can receive the higher-epoch
   request. B must accept C's valid [new progress query][query] and
   participate as Secondary without a new Open or a Primary callback.
   Activation alone must not issue reconfiguration, alter membership or
   authorize a peer replacement.

## Kuberic integration after upstream qualification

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
3. Validate each LFUM against its own history, not by requiring byte
   equality. B's [reverted view][revert] retains A as
   Dropped/down; C's [queried view][query] still describes A in the old
   roster. Neither is a live-Primary report. Require both original
   survivors and reject any other disagreement. If E2 has already
   started, use the existing interrupted-swap path, never this shortcut.
4. After both upload confirmations, restore the [accepted decision][decision]
   including B's duplicate-report history. Revalidate the parent before
   dispatching E2 to C through the ordinary proposal barrier. Reuse E0
   as previous configuration, A's dropped descriptor and the original
   survivor endpoints. Clear request LSNs as on live dispatch. A duplicate
   E1 report must not allocate E3 or reset E2's retry budget.
5. Only C's successful native result with both voters, progress and
   endpoint permits the two-voter commit at E2. Then resume normal cleanup,
   copy and separate admission at `0x3_0000_0005`. On conflicting evidence,
   timeout or another loss, block without inventing a winner.

## Acceptance gates

- **Fube first:** extend the [logical process fixture][process] with both
  survivor arrival orders. Cross a retry interval during disconnection
  and negotiation. Prove unchanged E1 evidence, one correlated inventory
  per survivor, no forced ACK, and one fresh E2 election at C. Count
  election rounds, not retransmitted packets.
- **Refusal cases:** stale generation, changed binding, missing or
  mismatched progress, unresolved delivery, a held report and an active
  nonterminal swap must not gain this permission. Preserve existing
  duplicate, ordinary rebind and completed-swap behavior.
- **Kuberic after a reviewed pin:** reject mixed votes, a changed exit
  or candidate, and an uncommitted redirect. Repeat the KinD probe with
  no release to the old operator. Require no second E1 election, one
  Primary callback at C, no early routing or cleanup, readback of the
  acknowledged write, B catching up, later promotion of B and teardown.

[logical]: ../../fube/crates/libs/fube-node/src/control/controlled/logical.rs#L266-L379
[continuation]: ../../fube/crates/libs/fube-node/src/control/controlled/bindings.rs#L344-L378
[host]: ../../kuberic-node/src/handover.rs#L18-L51
[timer]: ../../fube/crates/libs/fube-node/src/local.rs#L3206-L3226
[retry]: ../../fube/crates/libs/fube-ra/src/swap.rs#L38-L49
[query]: ../../fube/crates/libs/fube-ra/src/swap.rs#L665-L763
[revert]: ../../fube/crates/libs/fube-ra/src/swap.rs#L1056-L1078
[lfum]: ../../fube/crates/libs/fube-ra/src/generation.rs#L219-L342
[barrier]: ../../kuberic-fm/src/readiness.rs
[decision]: ../../kuberic-fm/src/state.rs#L2047-L2227
[process]: ../../fube/crates/tools/fube-cluster/src/node/report_tests/controlled/logical/process.rs
[sf-quorum]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L3013-L3055
[sf-finish]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L2902-L2923
[sf-revert]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L3543-L3575
[sf-selected]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L4153-L4188
[sf-fm]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/fm/FailoverUnitMessageProcessor.cpp#L529-L660
[sf-retry]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/FailoverUnit.cpp#L1355-L1383
[sf-deprecated]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/Communication.MessageMetadataTable.cpp#L46
[sf-reject]: https://github.com/microsoft/service-fabric/blob/3988b4518236d2d0a37f4d8bdcdf0a2093c5a61d/src/prod/src/Reliability/Failover/ra/MessageHandler.cpp#L162-L166
