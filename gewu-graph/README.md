# gewu-graph

Typed state graphs with deterministic BSP reduction, additive conditional routing,
waiting joins, parallel `GraphSend` activations and nested graphs. Existing
`StateGraph`, `NodeResult`, `GraphTool`, invocation and stream APIs remain available.

## Managed in-memory execution

`runtime::GraphRuntime` adds attempt records, bounded retries/backoff, deadlines,
cancellation, shared named-resource admission and output acceptance. Ordinary
builder nodes still receive only their state; `add_node_with_context` additionally
receives attempt identity, frozen handler configuration, scoped paths, cancellation,
bounded previous-attempt feedback and an observation sink.

- `NodePolicy::max_attempts` includes the first invocation and defaults to one.
- Only retryable execution/validation failures are retried. A valid negative
  verdict, such as `passed: false`, is normal output.
- `set_output_contract` binds a JSON pointer/schema and optional artifact checks.
  Custom validators implement `validation::OutputValidator`.
- Required outputs are checked before acceptance, including Send expansion.
  A Custom stream event is not a required output.
- Each sibling is accepted immediately; state is merged in deterministic task
  order only after the full superstep settles. Legacy stream ordering is retained.
- `GraphRuntime` and `store::memory::MemoryStore::default()` retain attempts, rejected candidates,
  validation receipts and events. Implicit invocation stores use transient retention
  so ordinary graphs do not accumulate historical state/input snapshots.
- Share an `AdmissionController` across runtimes to share execution capacity.
  Waiting/backoff and nested coordinators hold no worker slot. Resource keys are
  acquired together; unknown named keys have capacity one. Host limits may tighten,
  not relax, a registered plan's limits for those same keys.
- A handler that starts external resources must register an owned-resource cleanup
  hook. It must use identity-checked receipts, not kill arbitrary processes.
  Cancellation/timeouts wait for cleanup; failed cleanup quarantines capacity.
  Losing a data lease does not waive cleanup or permit stale output acceptance.

`NodeContext::observe` accepts a stable **source-event** ID. IDs are scoped to the
activation/attempt: repeated delivery of one source event is deduplicated, whereas
separate deltas for the same provider request are retained. Events are bounded to
64 KiB; large payloads belong in artifacts. Do not put credentials in configuration
or event payloads. The graph does not invent token counts or prices.

## Versioned plans

`graph::plan::GraphPlan` describes node/edge/join/routing definitions, output
contracts and policies. `BindingRegistry` supplies actual
handlers, routers, validators, cleanup and state schemas by name/version.
`validate_and_bind` rejects missing bindings, invalid references and unsupported
schema drafts. Initial and merged state are checked against the bound state schema.

The bound fingerprint includes the resolved plan, schemas, child manifests and
host-supplied executable build identity. Use a real frozen build hash for production,
not a mutable label. Anonymous closures remain valid for ordinary memory graphs;
they have no restorable code identity.

`GraphTool::new` keeps its existing input/final-state JSON schema and transient
default execution. `GraphTool::from_runtime` accepts an explicitly managed runtime
and returns its new instance ID in result metadata. Both bridge tool abort into
runtime cancellation and drain cleanup before returning. Only session/message IDs
and the selected working directory become frozen invocation provenance (also
inherited by children); metadata, inbox and session-state objects are never
persisted. Live progress uses GeWu's redacting `ProgressSink`. Filesystem
containment, when desired, is the handler's responsibility; provenance alone is
not containment.

The `gewu-tools` workflow adapter binds shared plans: workflow nodes contain
independent item subgraphs, and work/reviewer calls are separate activations with
bounded redo routing. Item-slot reservations preserve **per-node** concurrency
across work and review. Graph deadlines/cancellation replace the adapter's former
timeout, item semaphore and retry loop. Manager cancellation waits for cooperative
tool cleanup; dropping the manager signals its runtime instead of aborting it.
A tool that does not stop within cleanup grace fails closed without replacement.
Interactive sessions remain memory-only; registered bindings do not enable
automatic session restart. Partial UI results on cancellation are not accepted
graph outputs, and incomplete nodes remain unpublished on timeout.

```sh
cargo run -p gewu-graph --example validated_workflow
cargo test -p gewu-graph --all-targets
cargo test -p gewu-graph --doc
```

The example is deterministic and prints `{"passed":false}`: this demonstrates a
valid report, not a scientific benchmark result.

## Optional SQLite execution

Enable `sqlite` and construct `store::sqlite::SqliteStore::new(existing_pool).await`.
The store keeps graph state in normalized `gg_*` tables and checksum-checked
`gg_schema_migrations`, independently of the host's sqlx migration ledger. It works
with a one-connection pool: callbacks, artifact publication and model calls never
run inside a storage transaction.

Use `GraphRuntime::prepare` and `SqliteStore::create_in` inside a host-owned
transaction when domain submission and graph creation must commit together.
`get` returns the full ledger; `snapshot` returns the live frontier/latest attempts.
Mutation replies contain the command's working set, not the full historical ledger.

Resume binds the exact plan/schema/build and the originally frozen host options,
paths, deadlines and attempt budgets. Accepted artifact receipts are verified before
reuse. Expired claims become `cleanup_required`; independently fenced cleanup must
confirm owned resources stopped before retry or releasing their persisted grants.
Cleanup failure leaves the instance recoverable and its capacity quarantined. Hooks
must be idempotent and check resource identity; an absent hook asserts the handler
has no external resource requiring cleanup. Recovery context carries the original
attempt token/paths and recorded `owned_resource` observations. Logical leases do
not stop processes, and a lost cleanup fence does not abort owned-resource cleanup.

Custom validators can implement the additive `OutputValidator::verify_reuse` hook
for references to large, already-sealed external evidence. The runtime checks its
ordinary content receipts first, then this effect-free hook; it never calls a
producer again to repair corrupt evidence. Runtime observations and heartbeats are
polled concurrently with handlers, so a short host-domain transaction can commit
even while a graph-store operation waits for its connection or writer lock.
Persisted cancellation also wakes active work through store notifications rather
than waiting for the next lease heartbeat; owned cleanup still drains first.

```sh
cargo test -p gewu-graph --features sqlite --test store_contract --test checkpoint_recovery
cargo test -p gewu-graph --features sqlite --test process_recovery
```

The process test SIGKILLs a real fixture worker after score acceptance and resumes
the same database: score is not recalled, trace retries within its frozen budget,
and source waits for both accepted outputs. Interrupted usage remains explicitly
unknown. These are deterministic engineering fixtures, not scientific validation.

## Children and invocation exclusion

Subgraph creation and parent suspension commit atomically. The child identity is
derived from the parent instance/activation/slot; replay must match its binding and
input digest. Suspended parents hold no execution permit. Reattachment rotates the
coordination lease token without repeating or charging another parent attempt;
leaf retries still consume the original frozen attempt budget. `GraphSend` records
each parent/ordinal/input digest separately, even when targets repeat.

`NodePolicy::reservations` declares invocation-scoped exclusion on a **subgraph**
node. Acquire it before child creation, retain it while waiting, and inherit its
scope identity in descendants instead of reacquiring the key. Release only after
child termination and confirmed parent cleanup. Leaf nodes use `resources` for
attempt-scoped grants; leaf reservation declarations are rejected. Persisted
`cancel_scope` covers descendants and survives restart.

The normal `StoreCommand` API rejects raw child suspension that would bypass
atomic child creation. Legacy transient stores prune consumed terminal child
checkpoints. Ordinary waiting joins remain local to their graph; cross-instance
exports and settled-child failure isolation are not part of this release.

## Artifacts and current boundary

Artifact paths are normalized and relative. Unix reads use descriptor-relative
`openat` with `NOFOLLOW` on every component, including the root; non-regular files
are rejected. Publication copies into a unique candidate directory, syncs bytes,
hashes the published files and uses an atomic no-replace rename. Receipts detect
missing/changed content on reuse. Unaccepted candidates may remain for diagnosis.
Filesystem ownership still matters: checksums detect corruption, not a malicious
owner with permission to rewrite the receipt and the artifact together.

Named resource admission is not OS CPU/memory containment; hosts still own that
enforcement. Application-specific scheduling, release cutovers and scientific
acceptance remain host responsibilities, not guarantees of this crate.
