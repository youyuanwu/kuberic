# Replica management without a persistent RA store

**KubericSet runtime with local and KinD qualification.** See
[current support](../../README.md#current-scope). The target is one
volatile Service Fabric (SF) partition, three replicas, a write quorum of two,
and one confirmed replica failure from stable membership.

The [prototype](implementation-plan.md#standalone-prototype) implements
shared process fate, survivor reconfiguration and a cold rebuild back to three.
The [unequal-progress election](validation.md#required-variant-responsive-survivors-with-unequal-progress)
is qualified in KinD with both survivors responsive.
The [local controller journey](implementation-plan.md#local-controller-prototype)
uses the production reconciler with a mock API and real child processes.
The [deployed journey](../../kuberic-kind-tests/README.md#disposable-pair-qualification)
uses real Pod termination, Node API access, address changes and Service
routing. Deployed Nodes use logical FM routing and start empty on replacement.

**Reconstruct the assignment, not the lost agent.** Kubernetes remembers
which configuration the Failover Manager (FM) accepted. A surviving
Reconfiguration Agent (RA) remembers what it actually executed. A replacement
RA starts empty. It cannot vote, serve or acknowledge work on behalf of the
old replica, even if Kubernetes gives it the same name and IP address.

```text
                       KubericSet status
                      ^                 |
          sole writer |                 | read-only observation
                      |                 v
           Operator + FM <----------> Kuberic Node <----> peer RAs
                      native control    | observer and dispatcher
                                        | local RA + Hosting / RAP IPC
                                        v
                                    Application
                                    +-- RA proxy (RAP)
                                    +-- service
                                    +-- replicator <--> peer replicators
```

The RA host and application are separate Linux processes but **one failure
and recovery unit**. The FM survives independently. No Pod needs a durable
Kuberic database, local epoch file or recovery journal. Keep the RA's
in-memory store and its ordering of state changes before effects. Do not map
store writes to Kubernetes API calls.

## Design guide

Start with the [implementation plan](implementation-plan.md) for the delivery
sequence, initial fube pin and rules for proposing upstream changes.

**Develop locally, qualify on Kubernetes.** Phases 0-3 must run on Linux
without Docker, KinD or a kubeconfig. Extend the existing process and mock
API tests rather than rebuilding the archived in-process harness. Phase 4
adds real-cluster qualification for behavior the local fixtures cannot prove.

| Question | Contract |
|---|---|
| Which tests run locally and what do they prove? | [Test infrastructure](validation.md#test-infrastructure) |
| How do two processes fail together? | [Replica lifetime and containment](lifetime.md) |
| Who writes the CRD, and what must survive? | [FM authority and commit points](authority.md) |
| Which RA actions should Kuberic control? | [ControlledNode integration design](fube-replica-host.md) |
| How will the Kuberic Node drive native dispatch? | [API and migration guide](fube-node-api.md) |
| Which fube APIs are available and what remains to qualify? | [Compatibility audit and migration gates](fube-node-compatibility.md) |
| What does logical FM recovery still need after a Pod exits? | [R10 recovery contract and Kuberic integration](fm-handover.md) |
| What if the FM commits a redirect but dies before dispatch? | [R27 proposal for logical FM handover](redirect-handover.md) |
| Can a failed replacement be replaced before admission? | [Failed Idle retirement and reallocation](failed-idle-retirement.md) |
| Can a new RA reconstruct its state from the CRD? | [RA field inventory, cold start and replacement](reconstruction.md) |
| What if the FM or coordinating RA dies during a transition? | [Reconfiguration and recovery](reconfiguration.md) |
| What would demonstrate that this works? | [Failure scenarios and adoption gates](validation.md) |

## What to keep

- **Kuberic FM** chooses membership, epochs and a proposed Primary. The
  operator commits its decisions. A candidate recommendation from an RA
  is evidence for another FM decision, not permission to change membership.
- **Kuberic Node** observes the parent, authorizes routes and supervises
  the pair. Kubernetes uses fube's [LogicalNode](fm-handover.md) for
  native dispatch. Standalone processes use configured links.
- **Fube RA** continues to run the [swap](../../fube/crates/libs/fube-ra/src/swap.rs)
  and [membership](../../fube/crates/libs/fube-ra/src/reconfiguration.rs)
  state machines. Keep peer progress queries, history comparison,
  previous/current quorum checks, demotion, catch-up and activation in RA.
  Do not reproduce those phases as a Kubernetes workflow.
- **Hosting, RAP and the replicator** retain activation, local lifecycle,
  partition access and replication semantics. Neither Kubernetes nor the FM
  is on the application write path.

The [archived controller](../../archive/docs/features/kuberic/level-triggered-operator.md)
provides precedents for observing progress and committing intent before
effects. Its [durable agent](../../archive/kuberic-runtime/README.md#durable-ownership)
is not part of this design. Borrow [CloudNativePG's target/current distinction
and instance-side observation](../background/operator-restart-research.md#cnpg-compact-intent-and-reconstructed-progress),
not its database-specific election rules. CNPG can inspect
[PostgreSQL role files](https://github.com/cloudnative-pg/cloudnative-pg/blob/8f824a4aa60050ab0b85c48fdb4d32452ef4e3db/pkg/management/postgres/instance.go#L1007-L1025)
and writes a [startup marker](https://github.com/cloudnative-pg/cloudnative-pg/blob/8f824a4aa60050ab0b85c48fdb4d32452ef4e3db/internal/management/controller/instance_controller.go#L559-L577).
Our volatile profile cannot depend on either.

## Limits

Fube's [explicit Node restart](../../fube/docs/cluster/MinimalFmCluster.md)
demonstrates the key building block: surviving replicas can rebuild an empty
replacement after verified predecessor termination. It uses a local supervisor
and a surviving FM. It does not prove Kubernetes fencing, combined FM and RA
recovery, or recovery during a swap.

Those cases have separate gates. Losing a volatile quorum can leave the
partition unavailable; total loss cannot be repaired from status. Persistent
applications, migration of existing KubericSets and compatibility with
unmodified SF binaries are not requirements for the first profile.
