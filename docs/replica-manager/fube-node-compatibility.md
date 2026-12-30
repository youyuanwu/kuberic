# ControlledNode adoption: compatibility audit and migration gates

[Integration guide](fube-node-api.md) | [Ownership](fube-replica-host.md) | [Qualification](validation.md)

**Upstream requirements met; Kuberic runtime migration pending.**
[youyuanwu/fube#138](https://github.com/youyuanwu/fube/pull/138) merged at
`691f1c308477750d0589c497587e455464fe698c`, now pinned here. The remaining
work is to replace `Adapter` in `kuberic-node-host` and [qualify both Node
lifetimes](#downstream-acceptance-gate) with `ControlledNode` as the sole
owner after attachment.

## What the new pin covers

The pin adds four methods without changing the wire format, RA transitions
or persisted state. The host can now observe and dispose of an attached
Node without accessing its executor, draining receipts or running a second
dispatcher.

| `ControlledNode` API | Kuberic use |
|---|---|
| [`local_status()`](../../fube/crates/libs/fube-node/src/control/controlled.rs#L442-L450) | Observe registration, runtime root, replacement history and pending commands. |
| [`try_close_executor()`](../../fube/crates/libs/fube-node/src/control/controlled.rs#L501-L508) | Distinguish a pre-close refusal from a failure after shutdown starts. |
| [`pending_fm_replies()`](../../fube/crates/libs/fube-node/src/control/controlled.rs#L215-L221) | Match the exact collected FM results without taking their payloads. |
| [`fence_failure()`](../../fube/crates/libs/fube-node/src/control/controlled.rs#L480-L484) | Revoke local admission permanently, including queued host replacement. |

The lower-level RA features from [youyuanwu/fube#137](https://github.com/youyuanwu/fube/pull/137)
remain separate from this live dispatch API:

| RA capability | Decision for Kuberic |
|---|---|
| [`Targets::bootstrap_ra`](../../fube/crates/libs/fube-node/src/control/wire/targets/startup.rs) and [`VolatileStartup::bootstrap_volatile`](../../fube/crates/libs/fube-node/src/local/restart.rs) | The first drives exclusive NodeUp and batched inventory on an executor. The second claims a store at a path and reconciles restart inventory; `into_node` uses the original FM source. Neither is live FM takeover. Keep `bootstrap_fresh`, the in-memory store and Kuberic's authority extension; never run both bootstraps. |
| [Manager-specific generation and LFUM](../../fube/docs/cluster/ExternalRaDispatch.md#configured-transport-profile) | `Ingress::generation_ra` and `LfumUploadState::{advance_ra, complete_ra}` are for the original executor. They do not add an FMM binding to `ControlledNode`. Keep one ordinary FM and one upload owner. |
| [Replica queries and fault reporting](../../fube/crates/libs/fube-node/src/control/client.rs) | `client::admit` requires `&Executor`; the [local accessor](../../fube/crates/libs/fube-node/src/local.rs#L1326-L1328) is crate-private. Use the controlled owner's lifecycle and reply views instead. |
| [Missing/closed GetLSN](../../fube/docs/cluster/RustRaPort.md#r3a-missing-and-closed-getlsn) and [data-loss reports](../../fube/docs/cluster/RustRaPort.md#r4b-phase-1-data-loss-reporting) | Missing or dropped replicas do not supply progress. `ActionKind::DataLossReport` is a one-way FM report (`DatalossReport`), not a successful configuration, an ACK or permission to declare loss. [Kuberic FM](../../kuberic-fm/src/state.rs#L1607-L1685) does not implement that recovery policy. Continue to fail closed. |

### Successor generation negotiation

At this pin [`Ingress::generation`](../../fube/crates/libs/fube-node/src/control/ingress.rs#L622-L663)
calls `generation_ra`, which [requires the active manager source](../../fube/crates/libs/fube-node/src/control/wire.rs#L419-L435).
The authorized successor is **not** that source until its update starts
LFUM. Passing the first successor proposal through this path failed with
`missing original RA manager binding` in the [loopback regression](../../kuberic-node/src/authority.rs#L447-L539).

While using `Adapter`, [Kuberic](../../kuberic-node/src/handover.rs#L565-L611)
passes only the candidate proposal and update from the checked recovery
link to `Node::process_generation_proposal` and `process_generation_update`.
The RA still checks the exact source and round through `FmAuthority`.
The proposal alone cannot change owner; the send generation still waits
for the correlated upload acknowledgement. Established traffic uses normal
ingress. Do not change `FmAuthority::source()` to report a pending grant.

Remove this compatibility path when switching owners.
[`ControlledNode::admit_fm`](../../fube/crates/libs/fube-node/src/control/controlled/incoming.rs#L29-L79)
uses the registered candidate binding and its own generation handling,
not `generation_ra`'s active-source precondition. Keep the Kuberic
authority checks and remove the parallel generation path on attachment.

## 1. Local lifecycle observation and typed executor close

`local_status()` returns a borrowed [LocalStatus](../../fube/crates/libs/fube-node/src/control/controlled.rs#L60-L70).
Copy the fields needed across a mutable drive turn.

- Read `runtime_root` and `package_registered` independently. A PID does
  not prove registration. [Deployment reservation](../../fube/crates/libs/fube-local-host/src/deployment.rs#L34-L41)
  generates a unique child of the configured parent. Copy its actual path
  before termination and verify removal, even if startup failed.
- Read the lifetime `host_replacement_count` separately from
  `host_replacements`, the [last 32 records](../../fube/crates/libs/fube-node/src/local.rs#L659-L668)
  in oldest-first order. Preserve the predecessor identities, PIDs, roots
  and cleanup flags. Fixed Nodes can change application hosts; disposable
  pairs must demonstrate **zero** in-place replacements.
- `pending_commands` counts outstanding local commands, not buffered
  `command_receipts` or dispatched `tracked` work. It gates the
  [graceful close loop](../../kuberic-node/src/lib.rs#L775-L799).

Consumers: [Node status](../../kuberic-node/src/lib.rs#L251-L323),
[registration and root checks](../../kuberic-tests/src/process/fm.rs#L289-L320),
[fixed-host retirement](../../kuberic-tests/tests/processes/fm.rs#L373-L453)
and [KinD restoration](../../kuberic-kind-tests/src/host.rs#L1890-L1931).
Keep `process_status()` and `cleanup_status()` for current physical facts.
Do not reconstruct receipts from logs, `/proc` alone, directory scans or
changes between samples.

### Close is an operation, not a readiness flag

Use `try_close_executor` after `terminate()` succeeds, passing the
remaining budget. It maps the [local close result](../../fube/crates/libs/fube-node/src/local.rs#L3612-L3618)
before errors are converted to strings:

| Result | Meaning and caller action |
|---|---|
| `Ok(false)` | Only `local::Error::Busy` from the pre-close guard. Shutdown of the RA executor has not started. Drive local releases, collect and retry within the original deadline. |
| `Ok(true)` | The executor closed successfully. This does not close the store, join channels or settle FM deliveries. |
| `Err(error)` | Propagate any other error, including timeout or failure after entering [RA close](../../fube/crates/libs/fube-ra/src/entity.rs#L1855-L1874). Never turn an uncertain close into a retryable refusal. |

Do not duplicate the guard in Kuberic.
`!pending().executing` checks [execution quiescence](../../fube/crates/libs/fube-node/src/local.rs#L1408-L1432),
not stopped producers or released Hosting usage. `pending().drained` also
depends on transport work. Neither authorizes executor close.

## 2. Exact FM reply observation

Use `pending_fm_replies()` for [queued result counts](../../kuberic-node/src/lib.rs#L325-L375)
and the [offline observation](../../kuberic-node/src/handover.rs#L328-L445).
It borrows the collected FM response FIFO, including retained deferred,
in-flight and uncertain entries. It excludes peer work, external escrow,
timers and uncollected receipts. `offers()` omits blocked work, while
`pending().actions` mixes sources and cannot compare bodies.

Each [FmReplyRef](../../fube/crates/libs/fube-node/src/control/controlled.rs#L72-L94)
exposes the original dispatch entity via `entity()` and the owner-local
ID, operation, kind and scope via `action()`. Use `pending().in_flight`
and `pending().uncertain` by ID for current delivery state, not history.

- Pass the retained `remote.add_reply()` to `matches_add_replica` when
  present. A remove result with the same body type does not match.
- Pass `ConfigurationReply { unit, replicas, error: 0 }` from the retained
  configuration or completed swap to `matches_reconfiguration`. This checks
  the entire typed result, including replica order, roles, lifetimes,
  endpoints and progress. `ChangeConfiguration` and `DataLossReport` count
  as collected entries but never as successful configuration replies.

**Kuberic owns the diagnostic stamp.** A single collected reply is not
necessarily the only reply. [Capture](../../fube/crates/libs/fube-node/src/control/dispatch/core.rs#L286-L311)
leaves later receipts on the Node until **both** reply queues empty.
Use the existing `PendingWork` counts, not a new upstream drain:

1. Observe the transition from an empty FM reply queue to exactly one
   entry in total after `collect`, with no live FM route. Require an exact
   match on that entry. In the same owner turn require
   `pending().effect_receipts == 0` and `pending().command_receipts == 0`.
   Track the exact action ID, dispatch entity, operation and observed session.
2. Recheck both counts and the sole matching entry before publishing.
   Invalidate on buffered receipts, any attempted send of that reply, route
   restoration, mixed batch, changed ID/session or uncertain evidence.
   Never recreate the stamp just because the visible count returns to one.
3. Preserve the generation, partition, replica and completed-result checks
   in the [KinD refusal assertions](../../kuberic-kind-tests/src/host.rs#L1142-L1169).
   Zero buffered receipts is a conservative observation, not proof that
   no further callback can produce a reply.

The observed session is **not** causal provenance. We do not need a
per-command FM lineage journal for this migration. Never use the stamp
to authorize takeover, discard, retarget or acknowledge a result.

## 3. Irreversible local failure fence

For a fatal disposable-pair failure, replace the current
[Host::fail](../../kuberic-node/src/lib.rs#L203-L220) admission stop with
`fence_failure()` after attachment. Call it before diagnostics or a cleanup
wait. It [revokes the current lease and records terminal failure](../../fube/crates/libs/fube-node/src/local.rs#L3595-L3605)
for the Node lifetime. Unlike `stop_admission()`, it also prevents
[a queued registration lookup](../../fube/crates/libs/fube-node/src/local.rs#L3041-L3055)
from launching a replacement while cleanup drives the Node.

Stop new input and dispatch in Kuberic. Continue driving releases, settling
owned attempts and joining links. The fence is idempotent; it does not
terminate the process, revoke the FM binding or prove cleanup.
[`begin_shutdown`](../../fube/crates/libs/fube-node/src/control/controlled.rs#L477-L498)
sets the shutdown deadline and ingress policy. Neither graceful `Close`
nor [ordinary fixed-host replacement](../../fube/crates/libs/fube-node/src/local.rs#L676-L747)
should set the terminal fence.

## Call-site audit: what stays downstream

The boundary is **after** fresh NodeUp and **before** ordinary work. The
following covers the production uses of `local::Node`, `Adapter`, `Ingress`
and `LfumUploadState` in `kuberic-node`. The FM and wire tests use
`control::wire` directly; they are not additional dispatch owners.

| Current dependency | Migration at this pin |
|---|---|
| [Startup](../../kuberic-node/src/lib.rs#L392-L541) | Keep `Targets`, link readers, `bootstrap_fresh`, `MemoryBackend`, `Node::new_with_fm_authority`, `bind_peers` and `apply_fresh_node_up_ack`. Pass the real description and [3/2 stateful ingress](../../kuberic-node/src/config.rs#L173-L207) to `ControlledNode::new`. Restore `AttachError.node` on refusal. Retain the owner across `register_peer` or `start` failure. No pre-attach adapter work. |
| [Local drive and observation](../../kuberic-node/src/lib.rs#L543-L610) | `drive`, `process_status` and `collect(now)`. Keep the disposable-pair exit check, including pre-registration exit. Use `snapshot()` for committed state, fence, roles, progress, endpoints, builds, configuration and swap history. No new RA reconstruction API. |
| [Dispatch and timing](../../kuberic-node/src/lib.rs#L557-L627) | Replace `capture`, `advance_with_peer`, `peer_target` and manual upload `advance/receive/complete` with `collect`, `advance`, `offers`, `start_send`, `next_event`. Kuberic selects authorized bindings fairly, owns deadlines and polls during closure even with no offers. Never bypass a blocked FIFO head. |
| [Inbound traffic](../../kuberic-node/src/lib.rs#L628-L768) | Keep `receive_checked` and one host slot per binding. Use `admit_peer`/`admit_fm`; internal tracking replaces capacity peeks, command IDs, ACK registration and `reject_deprecated`. `Retained` retries the identical frame on the original binding. Count accepted `Activate`, `GetLSN`, `AddReplica` and exact activation replay once; inspect the action/header before moving the frame. A held `ActivateReply` is not an `Activate` submission. |
| [Status and errors](../../kuberic-node/src/lib.rs#L307-L375) | `pending().tracked/semantic/external/uploads` cover existing counters. Report receipts, exchanges, closures, held input and uncertainty separately; actions and in-flight IDs overlap tracked work. Use the stricter `drained` for initial takeover, not `tracked == 0`. Document the stronger `fm_quiescent` status meaning when migrating. Preserve `peer_command_error()` separately. Record link failures, `WriteFailed` and returned errors in the host instead of `Adapter` error slots. |
| [Authority](../../kuberic-node/src/authority.rs#L253-L269) | Port `Requests::advance` to `fm_session` and `with_generation_state`; retain the custom `FmAuthority`. `generation_state` and `pending().uploads` cover the LFUM gate. Existing bare-Node authority tests may keep a test harness; exercise the attached owner too. |
| [Peer replacement](../../kuberic-node/src/replacement.rs) | Validate termination, removal epoch and survivors. Account for old input; `retire_peer_link` and await exact `Closed`. Use `replace_peer_after_fencing` with the complete ingress placement, not only `NodeInstance`. Only `Busy` retries. It updates ingress and retires old work. Kuberic still replaces the wire target, rechecks the grant and registers the new link. Partial rebind is terminal. |
| [FM recovery](../../kuberic-node/src/handover.rs#L719-L996) | Replace `resume_fm_after_quiescence`, candidate generation handling and direct ingress substitution with the permit sequence below. Retain the existing completed-build, removal, promotion and activation evidence checks. A fresh permit is not evidence of the right committed request. |
| [Shutdown](../../kuberic-node/src/lib.rs#L775-L925) | `fence_failure` only for fatal pair failure. Use `begin_shutdown`, graceful `close` when applicable, `terminate`, then `try_close_executor`. Keep the store close report, unregistered candidate disposal and [supervisor checks](../../kuberic-operator/src/node.rs#L111-L183). Join registered links through owner events. Report unresolved work even when physical cleanup succeeds. |

### Ordering differences to test before switching

- **Revoke before advancing after observed FM loss.** [Adapter](../../fube/crates/libs/fube-node/src/control/mod.rs#L528-L544)
  selects the FM head only with a supplied link. [ControlledNode](../../fube/crates/libs/fube-node/src/control/controlled.rs#L244-L271)
  can retire an obsolete head while still in ordinary mode, even with a
  dead link. On loss or revocation call `revoke_fm` for that binding
  before the next `advance`; merely withholding a send route is insufficient.
  Keep collecting and polling through `Closed`. This is Kuberic ordering,
  not a request to change native obsolescence rules.
- **Authority before preparation, again before installation.** Today's
  adapter installs the pending grant after connecting. Both
  [`prepare_fm_rebind` and `rebind_fm`](../../fube/crates/libs/fube-node/src/control/controlled/bindings.rs#L349-L435)
  call `check_candidate`. After revocation, successful `Closed` and full
  initial drain, re-read the parent and install the *negotiation-only*
  grant before preparation. Re-read after connecting; on change or API
  failure cancel an unused permit, dispose of the candidate and block.
  Cancelling a permit does not clear Kuberic's pending authorization.
  Never retarget it or un-fence the old FM. Keep Kubernetes I/O outside
  the admission lock.
- **Acceptance is not a generation decision.** A proposal can be accepted
  before it is applied; an update can be accepted for rejection. Poll
  `ProposalApplied`, `GenerationReply` and `Upload`, check actual source,
  receive/send generations and outstanding exchanges. Preserve the
  [post-upload probe](../../kuberic-fm/src/recovery.rs#L619-L659). Do not
  submit replay while its response write is outstanding. On the Primary
  activate only after exact replay submission; on other participants wait
  for completed negotiation. No inventory-only success.
- **Held traffic is not a drain.** Keep reading bounded wire input while
  RA admission pauses. Initial drain includes host-held input. Only after
  preparation let the owner hold matching activation replies. Ordinary
  `drained` may then be false; use the [continuation predicate](../../fube/docs/cluster/ExternalRaDispatch.md#initial-drain-and-installation-predicates)
  and keep polling through replay and `activate_fm`. Never exempt FM work.
- **Delivery errors are not receipts.** Distinguish `NotSubmitted`,
  `Written`, `WriteFailed`, `Closed` and `next_event()` errors. Retain the
  pending action and route association until settlement. A peer write
  failure alone is not a death certificate. Do not parse strings for
  capacity or grant decisions. The existing [closed one-way workaround](../../kuberic-fm/src/runtime.rs#L90-L104)
  is a separate wire concern, not a reason to expand this change.

## Evidence at the pin

The merge has the same source tree as the reviewed candidate `0fd2ccc`.
The following evidence establishes API compatibility, not an end-to-end
Kuberic migration.

| Scope | Evidence |
|---|---|
| [Fube Node tests](../../fube/crates/libs/fube-node/src/control/controlled/tests.rs#L156-L331) | History rollover, timeout after executor shutdown starts, typed result equality, offline head preservation after revocation and hidden receipt counts. |
| [Controlled process scenarios](../../fube/crates/tools/fube-cluster/src/tests.rs#L7028-L7071) | [Attach-first startup](../../fube/crates/tools/fube-cluster/src/node/report_tests/controlled.rs#L957-L1024), generation negotiation, replay and refusal, and [the same accepted replacement with and without fencing](../../fube/crates/tools/fube-cluster/src/node/report_tests/controlled.rs#L809-L954). Only the unfenced path launches a successor. |
| Isolated Kuberic probe on `0fd2ccc` | One 3/2-profile owner with two loopback peer bindings exercised Kuberic's `FmAuthority`, proposal, update, LFUM acknowledgement and activation. Separate runs covered real registration and cleanup after a failed launch. This was not a three-Node deployment. |
| Kuberic runtime | Workspace compilation and Node tests passed on `691f1c3`. The existing process and KinD journeys use `Adapter`; their results are the behavior to preserve, not controlled-owner coverage. |

## Downstream acceptance gate

Run the following on the migrated host with **only** `ControlledNode`
after attachment. Verify that `offline_reply` is suppressed for either
buffered receipt class, even if the backlog appears after the first sample.

| Gate | Evidence required |
|---|---|
| Public API and local ownership | `cargo check --locked --workspace --all-targets`; no post-attach raw Node, adapter, upload tracker, queue drain or direct sends. Fault startup and check cleanup ownership before and after attachment. |
| No Kubernetes dependency | `cargo test --locked -p kuberic-node` and `cargo test --locked -p kuberic-tests --test node_authority --test processes --test wire --test reconciliation`. Cover both lifetimes, registration loss, forced cleanup, switchover, repeated replacement, same-address fencing, changed grant during connection and retained input. |
| Dedicated KinD | Run `just kind-test` or all CI shards. Require restart with original and repaired membership, removal, completed copy, admission, promotion and both activation continuations. Require exact offline evidence and refusal for active copy and late results, and continued refusal for unfinished promotion. Verify writes and owned teardown where supported. |

This migration does not widen recovery, enable Federation/FMM, implement
durable restart or change authority and retry policy. New protocol behavior
needs a separate native reference and failing scenario.
