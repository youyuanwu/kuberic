# ControlledNode adoption: compatibility audit and migration gates

[Integration guide](fube-node-api.md) | [Ownership](fube-replica-host.md) | [Qualification](validation.md)

**Configured runtime: `ControlledNode` is the sole dispatcher after attachment.**
The [logical profile](fm-handover.md#connection-lifecycle) instead attaches
`LogicalNode` at startup and uses its read-only control view.
The current pin is `06851f321004515c24b3e7b7f24747b14850f8ab`
([youyuanwu/fube#147](https://github.com/youyuanwu/fube/pull/147)). The
[downstream acceptance gate](#downstream-acceptance-gate) applies to both
fixed Nodes and disposable pairs.

## What the new pin covers

R27 supports [logical handover after a drained recommendation](../../fube/docs/cluster/ExternalRaDispatch.md#r27-drained-redirect-handover).
It does not restore Kuberic's accepted redirect. See the [remaining FM
and Node integration](redirect-handover.md#kuberic-integration-after-upstream-qualification).

R26 extends [failed repair Idle retirement](failed-idle-retirement.md#fube-r12)
with [idempotent removal across FM handover](../../fube/docs/cluster/ExternalRaDispatch.md#r26-idempotent-removal-across-fm-handover).
The original RAP result and a later request echo are distinct. Kuberic
accepts the echo on retry, including when the Primary retains
[one unsent RAP result](failed-idle-retirement.md#unsent-removal-reply).
Volatile pairs do not require the persisted Node restart path from fube R11.
Existing sets cannot switch to `LogicalNode`. The configured
profile retains the four methods introduced by
[youyuanwu/fube#138](https://github.com/youyuanwu/fube/pull/138):

| `ControlledNode` API | Kuberic use |
|---|---|
| [`local_status()`](../../fube/crates/libs/fube-node/src/control/controlled.rs#L457-L465) | Observe registration, runtime root, replacement history and pending commands. |
| [`try_close_executor()`](../../fube/crates/libs/fube-node/src/control/controlled.rs#L522-L529) | Distinguish a pre-close refusal from a failure after shutdown starts. |
| [`pending_fm_replies()`](../../fube/crates/libs/fube-node/src/control/controlled.rs#L223-L230) | Match the exact collected FM results without taking their payloads. |
| [`fence_failure()`](../../fube/crates/libs/fube-node/src/control/controlled.rs#L501-L505) | Revoke local admission permanently, including queued host replacement. |

The lower-level RA features from [youyuanwu/fube#137](https://github.com/youyuanwu/fube/pull/137)
remain separate from this live dispatch API:

| RA capability | Decision for Kuberic |
|---|---|
| [`Targets::bootstrap_ra`](../../fube/crates/libs/fube-node/src/control/wire/targets/startup.rs) and [`VolatileStartup::bootstrap_volatile`](../../fube/crates/libs/fube-node/src/local/restart.rs) | The first drives exclusive NodeUp and batched inventory on an executor. The second claims a store at a path and reconciles restart inventory; `into_node` uses the original FM source. Neither is live FM takeover. Keep `bootstrap_fresh`, the in-memory store and Kuberic's authority extension; never run both bootstraps. |
| [Manager-specific generation and LFUM](../../fube/docs/cluster/ExternalRaDispatch.md#configured-transport-profile) | `Ingress::generation_ra` and `LfumUploadState::{advance_ra, complete_ra}` are for the original executor. They do not add an FMM binding to `ControlledNode`. Keep one ordinary FM and one upload owner. |
| [Replica queries and fault reporting](../../fube/crates/libs/fube-node/src/control/client.rs) | `client::admit` requires `&Executor`; the [local accessor](../../fube/crates/libs/fube-node/src/local.rs#L1437-L1439) is crate-private. Use the controlled owner's lifecycle and reply views instead. |
| [Missing/closed GetLSN](../../fube/docs/cluster/RustRaPort.md#r3a-missing-and-closed-getlsn) and [data-loss reports](../../fube/docs/cluster/RustRaPort.md#r4b-phase-1-data-loss-reporting) | Missing or dropped replicas do not supply progress. `ActionKind::DataLossReport` is a one-way FM report (`DatalossReport`), not a successful configuration, an ACK or permission to declare loss. [Kuberic FM](../../kuberic-fm/src/operations.rs#L35-L60) does not implement that recovery policy. Continue to fail closed. |

### Successor generation negotiation

At this pin [`Ingress::generation`](../../fube/crates/libs/fube-node/src/control/ingress.rs#L674-L715)
calls `generation_ra`, which [requires the active manager source](../../fube/crates/libs/fube-node/src/control/wire.rs#L248-L264).
The authorized successor is **not** that source until its update starts
LFUM. Passing the first successor proposal through this path failed with
`missing original RA manager binding` in the [loopback regression](../../kuberic-node/src/authority.rs#L505-L582).

The [host](../../kuberic-node/src/dispatch.rs) no longer needs a separate
candidate generation path.
[`ControlledNode::admit_fm`](../../fube/crates/libs/fube-node/src/control/controlled/incoming.rs#L29-L79)
uses the registered candidate binding and its own generation handling,
not `generation_ra`'s active-source precondition. The RA still checks the
exact source and round through `FmAuthority`. The proposal alone cannot
change owner; the send generation still waits for the correlated upload
acknowledgement. `FmAuthority::source()` never reports a pending grant.

## 1. Local lifecycle observation and typed executor close

`local_status()` returns a borrowed [LocalStatus](../../fube/crates/libs/fube-node/src/control/controlled.rs#L62-L72).
Copy the fields needed across a mutable drive turn.

- Read `runtime_root` and `package_registered` independently. A PID does
  not prove registration. [Deployment reservation](../../fube/crates/libs/fube-local-host/src/deployment.rs#L54-L61)
  generates a unique child of the configured parent. Copy its actual path
  before termination and verify removal, even if startup failed.
- Read the lifetime `host_replacement_count` separately from
  `host_replacements`, the [last 32 records](../../fube/crates/libs/fube-node/src/local.rs#L677-L689)
  in oldest-first order. Preserve the predecessor identities, PIDs, roots
  and cleanup flags. Fixed Nodes can change application hosts; disposable
  pairs must demonstrate **zero** in-place replacements.
- `pending_commands` counts outstanding local commands, not buffered
  `command_receipts` or dispatched `tracked` work. It gates the
  [graceful close loop](../../kuberic-node/src/lib.rs#L658-L681).

Consumers: [Node status](../../kuberic-node/src/lib.rs#L282-L357),
[registration and root checks](../../kuberic-tests/src/process/fm.rs#L289-L320),
[fixed-host retirement](../../kuberic-tests/tests/processes/fm.rs#L373-L453)
and [KinD restoration](../../kuberic-kind-tests/src/host.rs).
Keep `process_status()` and `cleanup_status()` for current physical facts.
Do not reconstruct receipts from logs, `/proc` alone, directory scans or
changes between samples.

### Close is an operation, not a readiness flag

Use `try_close_executor` after `terminate()` succeeds, passing the
remaining budget. It maps the [local close result](../../fube/crates/libs/fube-node/src/local.rs#L3967-L3973)
before errors are converted to strings:

| Result | Meaning and caller action |
|---|---|
| `Ok(false)` | Only `local::Error::Busy` from the pre-close guard. Shutdown of the RA executor has not started. Drive local releases, collect and retry within the original deadline. |
| `Ok(true)` | The executor closed successfully. This does not close the store, join channels or settle FM deliveries. |
| `Err(error)` | Propagate any other error, including timeout or failure after entering [RA close](../../fube/crates/libs/fube-ra/src/entity.rs#L2049-L2068). Never turn an uncertain close into a retryable refusal. |

Do not duplicate the guard in Kuberic.
`!pending().executing` checks [execution quiescence](../../fube/crates/libs/fube-node/src/local.rs#L1529-L1553),
not stopped producers or released Hosting usage. `pending().drained` also
depends on transport work. Neither authorizes executor close.

## 2. Exact FM reply observation

Use `pending_fm_replies()` for [queued result counts](../../kuberic-node/src/lib.rs#L391-L449)
and the [offline observation](../../kuberic-node/src/handover.rs#L339-L500).
It borrows the collected FM response FIFO, including retained deferred,
in-flight and uncertain entries. It excludes peer work, external escrow,
timers and uncollected receipts. `offers()` omits blocked work, while
`pending().actions` mixes sources and cannot compare bodies.

Each [FmReplyRef](../../fube/crates/libs/fube-node/src/control/controlled.rs#L74-L96)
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
necessarily the only reply. [Capture](../../fube/crates/libs/fube-node/src/control/dispatch/core.rs#L300-L334)
collects an ordered prefix and leaves the suffix on the Node when a
destination FIFO fills.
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

For a fatal disposable-pair failure,
[Host::fail](../../kuberic-node/src/lib.rs) calls
`fence_failure()` after attachment, before diagnostics or a cleanup
wait. It [revokes the current lease and records terminal failure](../../fube/crates/libs/fube-node/src/local.rs#L3936-L3946)
for the Node lifetime. Unlike `stop_admission()`, it also prevents
[a queued registration lookup](../../fube/crates/libs/fube-node/src/local.rs#L3382-L3396)
from launching a replacement while cleanup drives the Node.

Stop new input and dispatch in Kuberic. Continue driving releases, settling
owned attempts and joining links. The fence is idempotent; it does not
terminate the process, revoke the FM binding or prove cleanup.
[`begin_shutdown`](../../fube/crates/libs/fube-node/src/control/controlled.rs#L492-L513)
sets the shutdown deadline and ingress policy. Neither graceful `Close`
nor [ordinary fixed-host replacement](../../fube/crates/libs/fube-node/src/local.rs#L697-L768)
should set the terminal fence.

## Call-site audit: what stays downstream

The boundary is **after** fresh NodeUp and **before** ordinary work. The
following maps the responsibilities in `kuberic-node`. The FM and wire tests use
`control::wire` directly; they are not additional dispatch owners.

| Host responsibility | Contract at this pin |
|---|---|
| [Startup](../../kuberic-node/src/lib.rs#L400-L570) | Keep `Targets`, link readers, `bootstrap_fresh`, `MemoryBackend`, `Node::new_with_fm_authority`, `bind_peers` and `apply_fresh_node_up_ack`. Pass the real description and [3/2 stateful ingress](../../kuberic-node/src/config.rs#L183-L211) to `ControlledNode::new`. Restore `AttachError.node` on refusal. Retain the owner across `register_peer` or `start` failure. [Startup fault tests](../../kuberic-node/src/tests.rs) exercise all three cases. |
| [Local drive and observation](../../kuberic-node/src/lib.rs) | `drive`, `process_status` and `collect(now)`. Check disposable-pair exit even before registration. Use `snapshot()` for committed state, fence, roles, progress, endpoints, builds, configuration and swap history. |
| [Dispatch and timing](../../kuberic-node/src/dispatch.rs) | `collect`, `advance`, `offers`, `start_send`, `next_event`. Kuberic rotates among authorized offers, owns deadlines and polls during closure even with no offers. Never bypass a blocked FIFO head. |
| [Inbound traffic](../../kuberic-node/src/dispatch.rs) | `receive_checked` and one host slot per binding. `admit_peer`/`admit_fm` track commands, ACKs and generation exchanges. `Retained` retries the identical frame on the original binding. Count accepted `Activate`, `GetLSN`, `AddReplica` and exact activation replay once. A held `ActivateReply` is not an `Activate` submission. |
| [Status and errors](../../kuberic-node/src/lib.rs) | `pending().tracked/semantic/external/uploads` cover existing counters. Receipts, exchanges, closures, held input and uncertainty are separate; actions and in-flight IDs overlap tracked work. `fm_quiescent` requires `drained` and no host-held input, not just `tracked == 0`. Keep `peer_command_error()` separate from link failures. |
| [Authority](../../kuberic-node/src/authority.rs#L253-L273) | `Requests::advance` uses `fm_session` and `with_generation_state` on the attached owner with Kuberic's `FmAuthority`. `generation_state` and `pending().uploads` cover the LFUM gate. |
| [Peer replacement](../../kuberic-node/src/replacement.rs) | Validate termination, removal epoch and survivors. Account for old input; `retire_peer_link` and await exact `Closed`. Use `replace_peer_after_fencing` with the complete ingress placement, not only `NodeInstance`. Only `Busy` retries. It updates ingress and retires old work. Kuberic still replaces the wire target, rechecks the grant and registers the new link. Partial rebind is terminal. |
| [FM recovery](../../kuberic-node/src/handover.rs) | Use the permit sequence below. Retain the existing completed-build, removal, promotion and activation evidence checks. A fresh permit is not evidence of the right committed request. |
| [Shutdown](../../kuberic-node/src/lib.rs) | `fence_failure` only for fatal pair failure. Use `begin_shutdown`, graceful `close` when applicable, `terminate`, then `try_close_executor`. Keep the store close report, unregistered candidate disposal and [supervisor checks](../../kuberic-operator/src/node.rs#L111-L183). Join registered links through owner events. Report unresolved work even when physical cleanup succeeds. |

### Ordering invariants

- **Revoke before advancing after observed FM loss.** [Adapter](../../fube/crates/libs/fube-node/src/control/mod.rs#L553-L569)
  selects the FM head only with a supplied link. [ControlledNode](../../fube/crates/libs/fube-node/src/control/controlled.rs#L246-L275)
  can retire an obsolete head while still in ordinary mode, even with a
  dead link. On loss or revocation call `revoke_fm` for that binding
  before the next `advance`; merely withholding a send route is insufficient.
  Keep collecting and polling through `Closed`. During the bounded
  [activation peer drain](fube-node-api.md#fm-handover), the old FM socket
  is retired immediately and `advance` is suspended until revocation.
- **Authority before preparation, again before installation.** Both
  [`prepare_fm_rebind` and `rebind_fm`](../../fube/crates/libs/fube-node/src/control/controlled/bindings.rs#L371-L457)
  call `check_candidate`. Re-read the parent at the initial drain. Require
  successful `Closed` and install the *negotiation-only* grant before
  preparation. Re-read after connecting; on change or API
  failure cancel an unused permit, dispose of the candidate and block.
  Cancelling a permit does not clear Kuberic's pending authorization.
  Never retarget it or un-fence the old FM. Keep Kubernetes I/O outside
  the admission lock.
- **Acceptance is not a generation decision.** A proposal can be accepted
  before it is applied; an update can be accepted for rejection. Poll
  `ProposalApplied`, `GenerationReply` and `Upload`, check actual source,
  receive/send generations and outstanding exchanges. Preserve the
  [host readiness barrier](fm-handover.md#recovery-barrier). Do not
  submit replay until every participant confirms consumption. On the Primary
  activate only after exact replay submission; on other participants wait
  for completed negotiation. No inventory-only success.
- **Held traffic is not a drain.** Keep reading bounded wire input while
  RA admission pauses. Initial drain includes host-held input. A single
  [matching delayed activation reply](fube-node-api.md#fm-handover) received
  after that drain must enter the owner's hold immediately after preparation
  and before connecting. Ordinary
  `drained` may then be false; use the [continuation predicate](../../fube/docs/cluster/ExternalRaDispatch.md#initial-drain-and-installation-predicates)
  and keep polling through replay and `activate_fm`. Never exempt FM work.
- **Delivery errors are not receipts.** Distinguish `NotSubmitted`,
  `Written`, `WriteFailed`, `Closed` and `next_event()` errors. Retain the
  pending action and route association until settlement. A peer write
  failure alone is not a death certificate. Do not parse strings for
  capacity or grant decisions. The existing [closed one-way workaround](../../kuberic-fm/src/runtime.rs#L90-L104)
  is a separate wire concern, not a reason to expand this change.

## Configured-link evidence

The original migration probe used `0fd2ccc`. The following evidence is
for configured links, not end-to-end logical recovery on Kubernetes.

| Scope | Evidence |
|---|---|
| [Fube Node tests](../../fube/crates/libs/fube-node/src/control/controlled/tests.rs#L169-L343) | History rollover, timeout after executor shutdown starts, typed result equality, offline head preservation after revocation and ordered collection behind a held reply. |
| [Controlled process scenarios](../../fube/crates/tools/fube-cluster/src/tests.rs#L7035-L7083) | [Attach-first startup](../../fube/crates/tools/fube-cluster/src/node/report_tests/controlled.rs#L1101-L1169), generation negotiation, replay and refusal, and [the same accepted replacement with and without fencing](../../fube/crates/tools/fube-cluster/src/node/report_tests/controlled.rs#L953-L1098). Only the unfenced path launches a successor. |
| Isolated Kuberic probe on `0fd2ccc` | One 3/2-profile owner with two loopback peer bindings exercised Kuberic's `FmAuthority`, proposal, update, LFUM acknowledgement and activation. Separate runs covered real registration and cleanup after a failed launch. This was not a three-Node deployment. |
| Kuberic runtime | The [loopback test](../../kuberic-node/src/authority.rs) exercises real binding retirement, candidate preparation, generation negotiation and correlated upload. Three-Node and Kubernetes behavior require the gate below. |

## Downstream acceptance gate

Run these checks with a single native owner per Node: `LogicalNode` on
Kubernetes and `ControlledNode` in standalone tests.

| Gate | Evidence required |
|---|---|
| Public API and local ownership | `cargo check --locked --workspace --all-targets`; no post-attach raw Node, adapter, upload tracker, queue drain or direct sends. Fault startup and check cleanup ownership before and after attachment. |
| No Kubernetes dependency | `cargo test --locked -p kuberic-node` and `cargo test --locked -p kuberic-tests --test node_access --test processes --test wire --test reconciliation`. Cover both lifetimes, registration loss, forced cleanup, switchover, repeated replacement, same-address fencing, changed grant during connection and retained input. |
| Dedicated KinD | Run `just kind-test` or all CI shards. Verify [logical replay](../../kuberic-kind-tests/README.md#logical-fm-recovery), admission, failover, continued writes and owned teardown. |

This migration does not widen recovery, enable Federation/FMM, implement
durable restart or change authority and retry policy. New protocol behavior
needs a separate native reference and failing scenario.
