# ControlledNode adoption: compatibility audit and upstream proposal

[Integration guide](fube-node-api.md) | [Ownership](fube-replica-host.md) | [Qualification](validation.md)

**Proposal for one additive `fube-node` change, not implemented.** Rechecked
against fube `845913aa346461f22206506dc9880cf49323aa16` after
[youyuanwu/fube#137](https://github.com/youyuanwu/fube/pull/137).
Cover both the default fixed Node
and disposable pairs, including startup failure, host replacement, FM
recovery, refusal diagnostics and shutdown. Kuberic still runs `Adapter`.

**Suggested upstream title:** `Expose bounded ControlledNode lifecycle and FM reply evidence with a local failure fence`.

**Decision requested from fube:** provide three capabilities on
[`ControlledNode`](../../fube/crates/libs/fube-node/src/control/controlled.rs)
in the same revision. The names below are suggestions; the behavior and
acceptance cases are the contract.

| Capability | What breaks without it |
|---|---|
| Local lifecycle observation and typed executor close | Cannot report the actual runtime directory, registration, replacement receipts and pending commands, or distinguish a retryable close from a failed one without parsing strings. |
| Exact FM reply observation | Cannot distinguish a matching native result from a different result with the same kind, partition and epoch. Kuberic must also check for uncollected receipts. |
| Irreversible local failure fence | Revoking the current lease alone does not prevent an already accepted replacement from launching a new host during cleanup. |

These are embedding requirements, not changes to Service Fabric (SF)
reliability semantics. Keep the existing `Adapter`, wire format, native
replay rules and volatile store. No Kubernetes types, additional journal,
queue consumer, mutable or shared `Node` handle, raw receipt drain, or
operation to retire a reply. Do not make `PendingWork` or `PendingAction`
larger just to support occasional diagnostics.

## What the new pin covers

The public `ControlledNode` methods and `PendingWork` fields have not
changed since `4c0f398`. The new RA APIs are not alternate ways to access
the attached owner. All three requests above still apply.

| New upstream capability | Decision for Kuberic |
|---|---|
| [`Targets::bootstrap_ra`](../../fube/crates/libs/fube-node/src/control/wire/targets/startup.rs) and [`VolatileStartup::bootstrap_volatile`](../../fube/crates/libs/fube-node/src/local/restart.rs) | The first drives exclusive NodeUp and batched inventory on an executor. The second claims a store at a path and reconciles restart inventory; `into_node` uses the original FM source. Neither is live FM takeover. Keep `bootstrap_fresh`, the in-memory store and Kuberic's authority extension; never run both bootstraps. |
| [Manager-specific generation and LFUM](../../fube/docs/cluster/ExternalRaDispatch.md#configured-transport-profile) | `Ingress::generation_ra` and `LfumUploadState::{advance_ra, complete_ra}` are for the original executor. They do not add an FMM binding to `ControlledNode`. Keep one ordinary FM and one upload owner. |
| [Replica queries and fault reporting](../../fube/crates/libs/fube-node/src/control/client.rs) | `client::admit` requires `&Executor`; the [local accessor](../../fube/crates/libs/fube-node/src/local.rs#L1313-L1315) is crate-private. Deployed replica data is not Hosting registration, runtime root, replacement history or queued payload evidence. Do not expose the executor to fill these gaps. |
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
not `generation_ra`'s active-source precondition. Qualify that path with
Kuberic's authority before adopting the candidate. No parallel ingress or
fourth upstream capability is proposed.

## 1. Local lifecycle observation and typed executor close

Expose one synchronous, read-only view. Borrow existing records rather
than cloning a deployment or maintaining another history. Rust sketch:

```rust
#[non_exhaustive]
pub struct LocalStatus<'a> {
    pub runtime_root: Option<&'a std::path::Path>,
    pub package_registered: bool,
    pub host_replacement_count: usize,
    pub host_replacements: &'a [fube_node::local::ReplicaHostReplacement],
    pub pending_commands: usize,
}

// On ControlledNode:
pub fn local_status(&self) -> LocalStatus<'_>;
pub async fn try_close_executor(&mut self, budget: std::time::Duration)
    -> fube_node::control::Result<bool>;
```

- Use `activation().root()` and `package_registration().registered`.
  Report absence before acquisition, not an invented path or readiness
  inferred from a PID. [Deployment reservation](../../fube/crates/libs/fube-local-host/src/deployment.rs#L34-L41)
  generates a unique child of the configured parent. The [upstream fixture](../../fube/crates/tools/fube-cluster/src/node/report_tests/controlled.rs#L85-L108)
  starts the application and saves its profile **before** attaching. That
  misses attach-first startup, partial startup and later host replacement.
  Kuberic copies the actual path before termination and verifies removal.
- Forward the lifetime count separately from the [bounded history](../../fube/crates/libs/fube-node/src/local.rs#L2981-L3003)
  (currently 32, oldest first). Keep the current and predecessor identities,
  PIDs, roots and physical cleanup flags already in `ReplicaHostReplacement`.
  No lease or activation handle. Fixed Nodes can change application hosts;
  disposable pairs must demonstrate **zero** in-place replacements.
- `pending_commands` is `Node::pending_commands()`, not buffered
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

Keep `close_executor` for existing callers. Add `try_close_executor` using
the [existing local close operation](../../fube/crates/libs/fube-node/src/local.rs#L3598-L3604)
and match its typed result **before** converting errors to strings:

| Result | Meaning and caller action |
|---|---|
| `Ok(false)` | Only `local::Error::Busy` from the pre-close guard. Shutdown of the RA executor has not started. Drive local releases, collect and retry within the original deadline. |
| `Ok(true)` | The executor closed successfully. This does not close the store, join channels or settle FM deliveries. |
| `Err(error)` | Propagate any other error, including timeout or failure after entering [RA close](../../fube/crates/libs/fube-ra/src/entity.rs#L1855-L1874). Never turn an uncertain close into a retryable refusal. |

Do not expose an advisory boolean or duplicate the guard in Kuberic.
`!pending().executing` checks [execution quiescence](../../fube/crates/libs/fube-node/src/local.rs#L1395-L1419),
not stopped producers or released Hosting usage. `pending().drained` also
depends on transport work. Neither authorizes executor close. Kuberic calls
the new operation after `terminate()` succeeds, passing the remaining budget.

## 2. Exact FM reply observation

Implement the [upstream recovery evidence contract](../../fube/docs/cluster/ExternalRaDispatch.md#recovery-evidence)
without returning payloads. One borrowed iterator, with opaque entries and
typed equality checks, suffices:

```rust
// On ControlledNode:
pub fn pending_fm_replies(&self) -> impl Iterator<Item = FmReplyRef<'_>>;

// On FmReplyRef<'_> (private fields):
pub fn action(&self) -> PendingAction;
pub fn entity(&self) -> fube_ra::entity::EntityId;
pub fn matches_add_replica(&self, expected: &AddReplicaReply) -> bool;
pub fn matches_reconfiguration(&self, expected: &ConfigurationReply) -> bool;
```

**Minimal counterexample:** take a successful `DoReconfigurationReply`
for partition P at epoch E. Change one Secondary's replica instance in
the reply but keep the committed state and dispatch metadata fixed. The
[description](../../fube/crates/libs/fube-node/src/control/dispatch.rs#L133-L184)
is identical; Kuberic must count one match before the change and zero
after. This is an observation test with synthetic inputs, not a claim
that the RA emits invalid replies in production.

1. Enumerate **every** collected FM `LocalResponse` in FIFO order, including
   nonmatching kinds, deferred heads, in-flight and uncertain replies still
   retained. Exclude peer work, external escrow, timers and uncollected
   receipts. No popping, native revalidation, scheduling or I/O on read.
   Reuse the existing [queue ID and dispatch pairing](../../fube/crates/libs/fube-node/src/control/dispatch.rs#L188-L236)
   and [capture classification](../../fube/crates/libs/fube-node/src/control/dispatch/core.rs#L249-L307).
   The existing bound is one batch of 32; no second queue is necessary.
2. Preserve the same owner-local `ActionId`, operation and original
   `Dispatched.entity`. `ActionScope` describes the payload, not a
   substitute for its dispatch entity. Use `pending().in_flight` and
   `pending().uncertain` by ID for current delivery state. An absent ID in
   either is **not** proof of no prior attempt.
3. Compare the **effect variant and entire typed reply**, not eligibility,
   serialization, an epoch or a hash. `AddReplicaReply` aliases another
   protocol type; a remove reply with identical fields must not match.
   Both variants being queried store their reply directly, so match
   `&dispatch.effect` and use `body == expected` in the appropriate arm.
   Kuberic passes `remote.add_reply()` when present, or constructs
   `ConfigurationReply { unit, replicas, error: 0 }` from the exact retained
   configuration or completed swap. Preserve replica order, roles, lifetime,
   endpoints, progress and error. Neither `ChangeConfiguration` nor
   `DataLossReport` is a configuration reply. Include both in the collected
   count but return false on wrong kind, including future kinds.

This reproduces [queued result counts](../../kuberic-node/src/lib.rs#L325-L375)
and the [offline observation](../../kuberic-node/src/handover.rs#L328-L445).
`offers()` omits blocked work. `pending().actions` mixes several sources
and cannot compare bodies. [Native eligibility](../../fube/crates/libs/fube-node/src/control/dispatch/eligibility.rs#L177-L258)
is a send decision, not a query over every retained reply.

**Kuberic owns the diagnostic stamp.** A single collected reply is not
necessarily the only reply. [Capture](../../fube/crates/libs/fube-node/src/control/dispatch/core.rs#L282-L307)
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

```rust
// On ControlledNode:
pub fn fence_failure(&mut self);
```

On fatal disposable-pair failure, [Host::fail](../../kuberic-node/src/lib.rs#L203-L220)
must be able to fence the owner synchronously before diagnostics or any
cleanup wait. Make this idempotent and terminal **for this Node lifetime**.
Use `&mut self` to serialize the transition with the drive loop. Do not
hand out a lease, terminate a child synchronously or claim a successful drain.

A wrapper around [`Node::stop_admission`](../../fube/crates/libs/fube-node/src/local.rs#L3586-L3597)
is insufficient. It revokes the current gate, not the right to create a
successor. A fresh higher-incarnation create after the stop is normally
rejected; the critical case is [work accepted before the stop](../../fube/crates/libs/fube-node/src/local.rs#L1119-L1237).
The [registration path](../../fube/crates/libs/fube-node/src/local.rs#L2892-L3004)
can install a new live gate and start a child when cleanup drives the Node.

- Record terminal failure separately from the existing per-host gate.
  Revoke the current lease immediately. Reject new starts and prevent
  **already queued** lookups, retries and replacement paths from installing
  a fresh gate or launching a successor. Enforce this where activation
  happens, not just at `admit_peer`. Account for accepted work through
  native failure or release paths; never manufacture success.
- Kuberic stops new dispatch and input. Keep local releases, settlement of
  owned attempts, termination and link joins possible. If cleanup cannot
  finish by its deadline, report it unproved rather than reopening admission.
- Do **not** make every internal `stop_admission()` permanent. Ordinary
  [fixed-host replacement](../../fube/crates/libs/fube-node/src/local.rs#L667-L740)
  also retires the old gate and must remain possible without `fence_failure`.

[`begin_shutdown`](../../fube/crates/libs/fube-node/src/control/controlled.rs#L423-L441)
sets the control shutdown deadline and ingress policy, not the local lease
fence. `terminate()` stops the current host, starts physical cleanup and can
wait on process disposal. Do not change graceful shutdown to revoke early:
the normal path still needs the live Node to request `Close`.

## Call-site audit: what stays downstream

The boundary is **after** fresh NodeUp and **before** ordinary work. The
following covers the production uses of `local::Node`, `Adapter`, `Ingress`
and `LfumUploadState` in `kuberic-node`. The FM and wire tests use
`control::wire` directly; they are not additional dispatch owners.

| Current dependency | Migration at this pin, except for sections 1-3 |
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
  selects the FM head only with a supplied link. [ControlledNode](../../fube/crates/libs/fube-node/src/control/controlled.rs#L199-L224)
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

## Evidence and acceptance before the next pin

**What was verified at `845913a`:** a downstream Rust compile probe against
the pinned library resolved the controlled operations, `DataLossReport`
and all `PendingWork` fields.
Transplanting the old reads failed with `E0599` for `activation`,
`package_registration`, `host_replacements`, `host_replacement_count`,
`pending_commands`, `quiescent`, `stop_admission` and `replies`, and
`E0609` for `PendingAction.effect` and `.entity`. The proposed signatures
type-check as declarations, but `local_status`, `try_close_executor`,
`pending_fm_replies` and `fence_failure` are still absent.

With the candidate generation fix, Kuberic's **Adapter** passed the
loopback regression and five KinD journeys: healthy restart, completed
build replay, activation continuation on original and promoted Primaries,
and active-copy refusal. These results do not qualify a `ControlledNode`
runtime switch.

**Historical probes at `4c0f398`.** Temporary fixtures exercised that revision's
behavior, not the proposed APIs. They do not establish three-Node recovery
parity or change Kuberic's production owner.

| Probe | Observation |
|---|---|
| Accepted replacement followed by two admission stops and a `terminate`/`drive` loop | In the fixed-Node Primary-loss journey the count changed from zero to one and the PID changed after two cleanup drives. This shows why the current gate is insufficient, **not** that a disposable pair admits this sequence. |
| Two real `NodeActivateReply` results, first head withheld | One visible action, one buffered effect receipt, no pending execution. After sending the head and collecting, a distinct second action appeared. |
| Synthetic obsolete `ChangeConfiguration`, FM disconnected | `Adapter` retained the head, an active controlled owner retired it on `advance`, and a controlled owner revoked before `advance` retained it. This does not show loss of a valid completed result. |
| Attach before `start` | All five modified [two-Node application scenarios](../../fube/docs/cluster/ExternalRaDispatch.md#implementation-and-acceptance) passed using test-only access to the fixture profile. One 3/2-profile Node with two loopback peers and a real child registered and shut down. No new startup primitive is needed. |
| Close before registration in the 3/2 probe | `pending().executing` was false, yet `close_executor` returned `"Busy"`. After termination and local drain, close succeeded. |

**Fube regression cases, in the same change:**

1. Attach before start using the public API. Observe no root, acquired root
   before registration, registration, partial failure and shutdown. Exercise
   fixed-host replacement and bounded history rollover; verify the lifetime
   count and retained cleanup receipts, and zero replacements for a
   disposable owner.
2. Queue build and configuration results. Vary one field at a time (error,
   epoch, replica instance, role, order, endpoint, LSN), and substitute a
   different variant with the same body type. Include `DataLossReport`
   alongside a matching configuration reply, duplicate matches, a
   mixed batch, unavailable route, cancelled waiter and ambiguous write.
   Assert exact cardinality, ID stability and identical pending work before
   and after repeated reads. A written or natively retired reply disappears.
3. Hold an FM head and produce a second reply. Verify one visible entry
   plus a nonzero effect receipt count, then expose the second ID after
   settlement and collection. Compare active and revoked offline advancement
   with an obsolete head; check stable IDs for valid retained results.
4. Accept a lost-host `CreateReplica` before fencing, then call
   `fence_failure` twice and drive cleanup through the queued lookup.
   Require immediate lease withdrawal, no new PID, unchanged replacement
   count and no false cleanup receipt. Also fence during registration and
   serving. Without the terminal fence, normal fixed-host replacement and
   graceful close must still work.
5. Exercise `try_close_executor` before producers stop and with retained
   usage. Require `Ok(false)` without starting RA close, then `Ok(true)`
   after release. Distinguish commands from buffered receipts. Inject a
   close failure or timeout and require `Err`, never `Ok(false)`.
6. Rebind to an authorized successor whose instance differs from the
   still-active predecessor. Through `admit_fm`, accept the proposal
   without changing the active source, then apply the update and complete
   LFUM on the original candidate link. Before activation permit only the
   approved exchanges and exact recovery replay. Reject a different
   candidate or round throughout. Do not substitute the current-source-only
   `generation_ra` entry point.

**Downstream acceptance gate:** before recommending merge, use the exact
candidate SHA in an isolated checkout, compile a Kuberic migration branch
against it and run the following with **only** the controlled owner after
attachment. Do not merge a pin based solely on upstream CI or tests still
using `Adapter`. Return any uncovered blockers together on the same fube
change. After merge, update the gitlink once and repeat against the merge SHA.
In particular, verify that Kuberic suppresses `offline_reply` for either
buffered receipt class, even if the backlog appears after the first sample.

| Gate | Evidence required |
|---|---|
| Public API and local ownership | `cargo check --locked --workspace --all-targets`; no post-attach raw Node, adapter, upload tracker, queue drain or direct sends. Fault startup and check cleanup ownership before and after attachment. |
| No Kubernetes dependency | `cargo test --locked -p kuberic-node` and `cargo test --locked -p kuberic-tests --test node_authority --test processes --test wire --test reconciliation`. Cover both lifetimes, registration loss, forced cleanup, switchover, repeated replacement, same-address fencing, changed grant during connection and retained input. |
| Dedicated KinD | Run `just kind-test` or all CI shards. Require restart with original and repaired membership, removal, completed copy, admission, promotion and both activation continuations. Require exact offline evidence and refusal for active copy and late results, and continued refusal for unfinished promotion. Verify writes and owned teardown where supported. |

No request to widen recovery, enable Federation/FMM, implement durable
restart, add per-CRD callbacks, or change authority or retry policy. New
protocol behavior needs a separate native reference and failing scenario.
