# Replica lifetime and containment

[Design guide](README.md) | [FM authority](authority.md)

The FM assigns a **pair incarnation** to one RA host and one application
lifetime. Shared fate means neither half may continue independently after
the other fails. It does not mean they exit at the same instant.

## Process boundary

Retain the [Pod layout](../../kuberic-operator/src/resources.rs) and
[supervisor](../../kuberic-operator/src/node.rs). Use one Linux container
with a private PID namespace and `restartPolicy: Never`, not independently
restarted sidecars.

```text
tini (PID 1)
  Kuberic supervisor
    RA host (in-memory RA, Hosting, peer connections)
      application (RAP, user service, replicator)
```

The host can start before placement. Launch the child through Hosting when
authorized, bind its registration to this pair, and use the existing RAP
completion path. Never attach a surviving child to a new RA or activate a
second application under an already used pair identity. The operator replaces
the whole Pod. Scratch files, IPC sockets and logs are disposable.

## Local failure rules

| Event | Required behavior |
|---|---|
| RA host exits | The kernel signals the direct application child. The supervisor performs bounded cleanup and fails the container on unexpected host exit. |
| Application exits unexpectedly, even with code zero | Observe the owned child exit, stop RA admission, reap the child, drain its process group and exit unsuccessfully. Do not follow the existing [application-only replacement path](../../fube/crates/libs/fube-node/src/local.rs). |
| Fatal RA or runtime task failure | Escalate to process failure. A task exiting does not trigger Linux parent-death handling. |
| Replica permanently dropped while both processes live | Complete the required native close and report obligations, revoke access and retire the pair. Do not silently reopen it. A normal demotion is not a drop. |
| Operator requests deletion | Revoke access and drive normal native close, application disposal and process cleanup. Preserve the distinction between native completion and physical cleanup. |

Fube's [launcher](../../fube/crates/libs/fube-hosting/src/local.rs) uses the
[owned process helper](../../fube/crates/libs/fube-local-host/src/process.rs).
It sets `PR_SET_PDEATHSIG` to `SIGKILL` before `exec` and checks for a parent
change. The [Linux guarantee](https://man7.org/linux/man-pages/man2/PR_SET_PDEATHSIG.2const.html)
depends on the spawning **thread** staying alive and does not extend to forked
descendants. Verify the launch thread lifetime and the fork-to-exec race.
Use process-group cleanup and [PID namespace teardown](https://man7.org/linux/man-pages/man7/pid_namespaces.7.html)
for containment. A signal request is not proof of termination.

### Stalls are different from crashes

The [Hosting IPC thread](../../fube/crates/libs/fube-hosting/src/ipc.rs)
can [renew a lease](../../fube/crates/libs/fube-hosting/src/ipc/rpc.rs)
while the RA loop is stuck. The [runtime watchdog](../../fube/crates/libs/fube-runtime/src/lease.rs)
alone therefore does not establish shared fate.

Require lease renewal to depend on recent successful RA loop health checks
using a local monotonic deadline. An idle but responsive RA can pass; an
independent timer advancing while the RA is wedged cannot. On expiry stop
renewing and have the supervisor bound termination of the pair. Qualify a
blocked RA loop with healthy IPC separately from a stopped process. This
local check says nothing about network isolation or global Primary authority.

## What the FM can conclude

Today's [cleanup validator](../../kuberic-operator/src/processes.rs) requires
a successful exit and a matching cleanup report. Keep that meaning. Add a
distinct crash observation for the proposed profile:

| Observation | Permitted conclusion |
|---|---|
| Channel loss, heartbeat timeout, missing Pod or deletion request | Suspect loss. Do not infer exit, native deletion or loss of write access. |
| Trusted evidence that the exact container and its processes terminated | The pair cannot execute again. The replica did not necessarily close cleanly. |
| Protocol fence against an old epoch | Only the operations covered by the fence are excluded. This does not prove physical cleanup or storage release. |
| Successful native deletion and verified supervisor cleanup | Record each receipt separately before releasing the corresponding finalizer obligation. |

For the first profile, evaluate kubelet-reported termination against the
bound Pod UID, container ID and pair incarnation, with no container restart
or shared PID namespace. Establish which runtime guarantees cover descendants
and stale status before accepting this as termination proof. `Failed` phase
alone is insufficient. If evidence is missing, conflicting or outside the
qualified environment, block the confirmed-loss path. Retain the exact
observation until the operator commits its consequence; a crash must never
be recorded as a normal deletion ACK.

## Abnormal retirement

For a confirmed crash of a volatile pair, **verified termination** discharges
the obligation to stop that exact workload. **Completed survivor removal**
discharges the obligation to remove that incarnation from active membership.
Neither fact substitutes for the other. A protocol fence alone does not
release the Pod finalizer.

1. Retain the old Pod and its binding while collecting termination evidence.
   When committing the survivor configuration, record abnormal retirement
   against the predecessor binding and removal epoch. Never set the normal
   native-deletion or successful-cleanup flags for that pair.
2. Only after that commit, request deletion of the exact old Pod and remove
   only Kuberic's cleanup finalizer using UID and resource-version checks.
   Wait for that UID to disappear before creating a same-name successor.
   If the response is lost, reconcile against the committed retirement and
   observed UID; never release or delete a successor by name alone.
3. If parent deletion intervenes, suppress new repair work. Finish any
   accepted removal and account for each binding: normal deletion and cleanup
   for live pairs, committed abnormal retirement for the crashed pair. Require
   Pod removal, FM shutdown/join and remaining resource cleanup before
   releasing the parent. Do not wait for three original deletion ACKs.

Keep the retirement record until the old Pod is gone and no outstanding
repair or teardown depends on it. Preserve the incarnation fence after
compaction. Missing proof or an unresolved removal blocks release; this
rule does not authorize forced cleanup during quorum loss.
