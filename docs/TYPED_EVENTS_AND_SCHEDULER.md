# AmericasM Typed Network Events (F12) & Restart-Safe Scheduled Tasks (F13)

## Part 1: Optional Typed Network Events (F12)

AmericasM provides an **optional** typed network event system declared directly in `resource.toml`.

- **100% Backward Compatible**: Existing resources that do not declare `[events]` or `[[events]]` continue using untyped `RegisterNetEvent`, `TriggerServerEvent`, and `TriggerClientEvent` with zero changes.
- **Pre-Handler Validation**: Whenever an event is declared in `resource.toml`, incoming and outgoing payloads are automatically validated **before** any Lua, JavaScript, or WASM handler executes.
- **Exact Field-Path Diagnostics**: Validation failures report the owning resource, event name, direction, expected vs. actual version, and exact field paths (for example `meta.shop_id`, `tags[2]`, `$direction`, `$version`, `$payload`).
- **Complements Server-Side Authorization**: Schema validation only proves payload shape, bounds, direction, and version. It is **never** a substitute for server-side authorization (`IsPlayerAceAllowed`, entity ownership, distance/proximity checks, inventory/economy invariants, or anti-cheat rules). Optional `require_permission` metadata provides an additional pre-dispatch ACE gate, while handlers still enforce domain-specific authorization.

---

### Declaring Typed Events in `resource.toml`

Two equivalent TOML syntaxes are supported:

1. **Table-of-tables (`[[events]]`)**: recommended for readable multi-field events:

```toml
[[events]]
name = "shop:purchase"
direction = "c2s"                  # "c2s" | "s2c" | "bidirectional"
version = 2                        # current schema version (>= 1)
min_version = 1                    # oldest accepted wire version (default: version)
require_version_envelope = false   # if true, raw unversioned positional calls are rejected
max_payload_bytes = 2048           # capped at 65536 bytes
max_collection_len = 8             # capped at 1024 items/entries
max_depth = 8                      # capped at 16
allow_extra_fields = false         # reject undeclared keys by default
require_permission = "shop.use"    # optional server-side ACE pre-check (c2s)
description = "Client request to buy an item from an in-world shop."
args = [
  { name = "item_id", type = "string", required = true, min_len = 1, max_len = 32, ascii_only = true },
  { name = "quantity", type = "int", required = true, min = 1, max = 50 },
  { name = "payment", type = "enum", required = true, values = ["cash", "bank"] },
  { name = "tags", type = "array<string>", required = false, max_items = 4, item_max_len = 16 },
  { name = "meta", type = "object", required = false, fields = [
      { name = "shop_id", type = "string", required = true, min_len = 1, max_len = 24 },
      { name = "gift", type = "bool", required = false }
    ] }
]
```

2. **Inline section (`[events]`)**: compact style matching `[exports]`:

```toml
[events]
strict = false # if true, this resource may not emit undeclared net events
c2s = [
  { name = "trade:offer", version = 1, args = [ { name = "target", type = "player_id" }, { name = "amount", type = "int", min = 1 } ] }
]
s2c = [
  { name = "trade:status", version = 1, args = [ { name = "accepted", type = "bool" } ] }
]
```

---

### Supported Field Types & Constraints

| Type | Wire Representation | Optional Constraints |
|---|---|---|
| `bool` | `ScriptValue::Bool` | — |
| `int` | `ScriptValue::Int` (rejects floats) | `min`, `max` |
| `float` | Finite `ScriptValue::Float` or widened `Int` (rejects `NaN`/`Inf`) | `min`, `max` |
| `string` | NUL-free `ScriptValue::Str` | `min_len`, `max_len` (default 4096), `ascii_only` |
| `bytes` | `ScriptValue::Bytes` | `min_len`, `max_len` |
| `enum` | `ScriptValue::Str` in explicit allowlist | `values = [...]` (1..=64 entries) |
| `vec3` | `[x, y, z]` or `{ x, y, z }` finite numbers | normalized to `[Float, Float, Float]` |
| `player_id` | `ScriptValue::Int` in `1..=65535` | — |
| `entity_id` | `ScriptValue::Int` in `0..=4294967295` | — |
| `array<T>` | `ScriptValue::Array` | `min_items`, `max_items`, `item_max_len` |
| `map<T>` | `ScriptValue::Map` | `max_entries`, `max_key_len` (default 64) |
| `object` | `ScriptValue::Map` with named `fields` | `fields = [...]`, `allow_extra_fields` |
| `any` | Dynamic value (still bounded by depth & payload caps) | — |

Reserved prefixes:
- Event names cannot begin with `__am:` or `__americasm:`.
- Field names cannot begin with `__` (reserved for envelope metadata).

---

### Wire Envelope & Versioning Semantics

Typed senders emit the canonical versioned envelope:

```json
{
  "__am_typed_v": 2,
  "fields": {
    "item_id": "medkit",
    "quantity": 2,
    "payment": "cash",
    "meta": { "shop_id": "downtown", "gift": false }
  }
}
```

- When `min_version <= wire_version <= version`, the payload is accepted and validated against the schema.
- When `wire_version` is outside `min_version..=version`, validation fails with code `version_mismatch` at path `$version`.
- If `min_version == 1` and `require_version_envelope = false`, legacy unversioned positional calls (e.g. `TriggerServerEvent("shop:purchase", "medkit", 2, "cash")`) are still accepted and validated positionally.
- If `require_version_envelope = true` or `min_version > 1`, unversioned payloads are rejected at `$version`.

---

### Runtime Integration & Binding Generation

- **Server `ResourceManager`**: Automatically registers resource typed event schemas on `start`/`restart`, removes them on `stop` or transactional startup rollback, validates inbound C2S events in `dispatch_client_net_event` before Lua/JS/WASM handlers execute, and validates outbound S2C events in `drain_flush` (dropping malformed S2C emissions with exact field-path logs).
- **Lua Runtime (`americasm-script-lua`)**: Exposes `RegisterTypedNetEvent(name, handler)` (network-only; receives `(payload, src)` on server and `(payload)` on client), `TriggerTypedServerEvent(name, payload)`, and `TriggerTypedClientEvent(name, target, payload)`, validates inbound S2C typed events on client VMs before handler execution, and remains 100% compatible with positional `RegisterNetEvent`.
- **JavaScript Runtime (`americasm-script-js`)**: Exposes `RegisterTypedNetEvent(name, handler)`, `TriggerTypedServerEvent(name, payload)`, and `TriggerTypedClientEvent(name, target, payload)`, and validates inbound/outbound typed events automatically.
- **Generated Bindings**:
  - `americasm_scripting::generate_lua_bindings(resource, &manifest.events)` emits Lua 5.4 helpers with LuaLS `---@class` / `---@field` / `---@param` annotations.
  - `americasm_scripting::generate_typescript_bindings(resource, &manifest.events)` emits strict TypeScript interfaces, `EVENT_META`, and typed send/receive wrappers.
  - `americasm_scripting::generate_js_bindings(resource, &manifest.events)` emits sandboxed JS-subset helpers.
- **Reference Resource**: See [`examples/example-typed-events/`](../examples/example-typed-events/README.md).

---

## Part 2: Restart-Safe Persistent Scheduled Tasks (F13)

AmericasM separates **ephemeral in-memory timers** from **restart-safe persistent scheduled tasks**:

- **Lightweight timers (`CreateThread`, `Wait`, `SetTimeout`, `OnTick`) remain completely untouched and lightweight**: purely in-memory, zero SQLite I/O, suited for sub-second frame/gameplay coroutines.
- **Persistent scheduled tasks (`PersistentScheduler` + `TaskSchedulerStore` / `PersistentTaskService`)** are explicitly opt-in, named, resource-owned jobs with persistent UTC deadlines that survive server restarts and crashes.

---

### Explicit Delivery Semantics: At-Least-Once + Idempotency Keys

> **IMPORTANT**: Persistent scheduled tasks guarantee **at-least-once delivery with stable deterministic idempotency keys** (`delivery_semantics = "at-least-once-with-idempotency-key"`). AmericasM **never falsely promises exactly-once execution**.

Why? If the server process crashes *after* a task handler commits an external side effect (such as crediting an economy balance, writing to SQL, or sending a webhook) but *before* the scheduler commits task completion to SQLite WAL, restart recovery will re-deliver that interrupted occurrence with the **exact same `idempotency_key`**.

Every dispatch provides a deterministic, collision-free `idempotency_key`:

```text
am-task/v1/<owner_resource>/<job_name>/g<generation>/o<occurrence_index>
```

- **Retries & crash recovery of the same occurrence** always reuse the **exact same `idempotency_key`**.
- **Separate occurrences** (`o0`, `o1`, `o2`, ...) and **replaced job definitions** (`g1`, `g2`, ...) always produce **distinct `idempotency_key`s**.
- Handlers performing non-idempotent side effects MUST deduplicate on `ctx.idempotency_key` (for example via a SQL `PRIMARY KEY`/`UNIQUE` table or resource KVP marker).

---

### Schedule Types, Bounds & Policies

| Parameter | Rules & Bounds |
|---|---|
| Identity | Composite `(owner_resource, job_name)` (`job_name`: 1..=64 ASCII `[A-Za-z0-9_.:-]`) |
| Schedules | `OneTime { run_at_utc_ms }` or `Recurring { interval_ms, first_run_utc_ms, max_executions }` |
| Recurring interval | `1_000 ms` (1 s) ..= `365 days` (use `SetTimeout`/`OnTick` for sub-second loops) |
| Payload | Bounded `ScriptValue` (`<= 8 KiB`) |
| Job caps | `<= 64` jobs per resource, `<= 1,024` jobs server-wide |
| Tick dispatch cap | `<= 8` due dispatches per server tick (prevents catch-up storms) |
| Retry policy | Bounded exponential backoff: `max_retries <= 10`, `base_backoff_ms` (`1s..=24h`), `max_backoff_ms` |
| Execution lease | `1s..=10m` (default `30s`); expired leases automatically trigger bounded retry with same idempotency key |
| Missed execution | `run_once` (default), `skip`, or `catch_up_bounded { max_catch_up: 1..=16 }` |
| Non-blocking store | SQLite WAL worker behind bounded `mpsc::sync_channel(1024)` (`try_send`, zero tick stalls) |

---

### Missed-Execution Policies

When a server restarts after downtime (or a resource resumes after being stopped beyond `misfire_grace_ms`, default `5,000 ms`):

1. **`run_once`**: Collapses any number of missed recurring slots into **one** execution for the latest missed slot, records the skipped count, and advances `next_run_utc_ms` strictly into the future.
2. **`skip`**: Drops all missed occurrences past `misfire_grace_ms`. A recurring job advances strictly to the next future slot; a one-time job transitions to `missed_skipped`.
3. **`catch_up_bounded { max_catch_up }`**: Replays at most `max_catch_up` (clamped to `1..=16`) most-recent missed slots in chronological order (each with its own unique `occurrence_index` and `idempotency_key`), dropping older excess overflow and recording `total_missed_skipped`.

---

### Server-Side Lua & JS Script Bindings (F13)

Both Lua (`americasm-script-lua`) and JavaScript (`americasm-script-js`) expose identical server-only bindings scoped strictly to the calling resource via `ScriptHostApi` / `PersistentTaskBridge` (`SharedPersistentTaskService`):

- `SchedulePersistentTask(job_name, schedule_spec, handler_export, payload?, options?) -> job_status`
  - `schedule_spec`: `{ kind = "one_time", run_at_utc_ms = ... }` (or `delay_ms`), or `{ kind = "recurring", interval_ms = ..., first_run_utc_ms = ..., max_executions = ... }`.
  - `options`: `{ missed_policy = "run_once" | "skip" | "catch_up_bounded", max_catch_up = 1..16, manual_ack = false, max_retries = 0..10, base_backoff_ms = ..., max_backoff_ms = ..., execution_timeout_ms = ..., misfire_grace_ms = ..., upsert_mode = "replace" | "reject_if_active" }`.
- `AckPersistentTask(dispatch_id_or_job_name, ok?, error_msg?) -> boolean`
  - Explicitly acknowledges (`ok = true`, default) or rejects (`ok = false`) an in-flight dispatch owned by the calling resource. Cross-resource dispatch IDs are rejected with `PermissionDenied`.
  - When `manual_ack = true` (or the handler returns `"defer"` / `{ defer = true }`), the task stays `running` until `AckPersistentTask` is called; if the server restarts or the lease expires before acknowledgement, recovery retries with the **exact same `idempotency_key` / `operation_id`**.
- `CancelPersistentTask(job_name, reason?) -> boolean`
- `GetPersistentTask(job_name) -> job_status | nil`
- `ListPersistentTasks() -> job_status[]`

**Call limit.** `SchedulePersistentTask`, `AckPersistentTask` and `CancelPersistentTask` write to the scheduler's SQLite store, so they share the per-turn DB call allowance with `DbQuery`, `DbExecute`, `DbTransaction` and the MySQL natives: at most 8 calls per server tick, event handler or export call, and 64 while the resource file loads (top-level chunk). One more call raises the Lua error `maximum DB calls per tick (8) exceeded` (`(64)` during load), which `pcall` can catch; the allowance is refilled for the next tick, event or export call. `GetPersistentTask` and `ListPersistentTasks` only read and are not counted. Because the disk time of these calls is not charged to the script's CPU budget, a resource that needs many jobs should schedule them over several ticks rather than in one loop.

Handler exports receive a `ctx` object with `dispatch_id`, `idempotency_key`, `operation_id` (alias of `idempotency_key`), `resource`, `job_name`, `attempt`, `max_attempts`, `scheduled_utc_ms`, `dispatched_utc_ms`, `lease_expires_utc_ms`, `is_catch_up`, `is_retry`, `manual_ack`, `delivery_semantics`, and `payload`.

---

### Resource Ownership, Startup Rollback & Removed-Resource Cleanup

- Jobs only execute while their `owner_resource` is running in `ResourceManager`.
- **Transactional Startup Rollback Safety**: If a resource schedules persistent tasks during startup and its dependency group subsequently fails in `ResourceManager::start()`, `rollback_started_group` purges jobs created by the rolled-back resources so failed startups never leak orphaned SQLite jobs. Normal `stop()` / `restart()` preserves persisted jobs across restarts.
- `reconcile_installed_resources(installed_resources, policy, now_utc_ms)` enforces cleanup for removed resources:
  - `OrphanCleanupPolicy::GracePeriodThenPurge { grace_ms }` (default 7 days): transitions missing resources' jobs to `orphaned` (halting execution), automatically restores them if the resource reappears before `grace_ms`, and permanently deletes them once `grace_ms` elapses.
  - `OrphanCleanupPolicy::PurgeImmediately`: immediately deletes jobs owned by removed resources.
- Administrators can also call `cancel_job` or `purge_resource_jobs` directly.

---

### Administrative Inspection

`PersistentTaskService::inspect()` returns a `SchedulerInspectionSnapshot` (with `.to_json()`) exposing:
- `delivery_semantics`: `"at-least-once-with-idempotency-key"`
- Job counts by state (`scheduled`, `running`, `orphaned`, `failed`, `cancelled`, `completed`)
- Cumulative `SchedulerMetrics` (`total_scheduled`, `total_dispatched`, `total_completed`, `total_failed`, `total_retries`, `total_missed_skipped`, `total_catch_up_runs`, `total_recovered_in_flight`, `total_orphans_purged`)
- Per-job status views (`next_run_utc_ms`, `current_attempt`, `active_idempotency_key`, `last_error`, `orphaned_since_utc_ms`)
- Bounded execution audit history (`<= 256` in-memory / `<= 1,024` persisted rows)
