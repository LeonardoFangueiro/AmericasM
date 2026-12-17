# Independent Instance Environments (F09) & Instance-Specific Shared Variables (F10)

This document specifies the architecture, wire compatibility, lifecycle rules, performance
bounds, and scripting API for AmericasM 2.0's routing-bucket instance worlds:

- **F09: Independent Instance Environments** (shipped)
- **F10: Instance-Specific Shared Variables** (shipped)

---

## F09: Independent Instance Environments

### Overview

Routing buckets isolate players and entities into parallel instances at identical map
coordinates. F09 extends routing buckets with independent world environments managed by
[`InstanceEnvManager`](../apps/americasm-server/src/instance_env.rs):

- **Per-instance weather & smooth transitions:** Each bucket can override its active weather
  (`SetInstanceWeather(bucket, weatherName, [transitionSecs])`) with linear interpolation
  (`transition_pct` advancing smoothly from `0.0` to `1.0`, completing cleanly to the target
  weather).
- **Per-instance time of day & independent clock progression:** Each bucket can override time
  (`SetInstanceTime(bucket, hour, minute, [second])`), freeze/unfreeze its clock independently
  (`SetInstanceClockFrozen(bucket, frozen)`), or apply a custom progression speed multiplier
  (`SetInstanceTimeScale(bucket, scale)`, `0.0..=60.0`).
- **Default inheritance from the global world:** Any non-overridden field (`weather`, `time`,
  `freeze_clock`, `population_density`, `server_controls_population`, `enable_wanted_police`)
  transparently inherits from the global `WorldEnvState`. Clearing an individual override
  (`ClearInstanceWeather`, `ClearInstanceTime`, `ClearInstanceClockFrozen`) or calling
  `ResetInstanceEnvironment(bucket)` restores global inheritance immediately.
- **Late-join synchronization:** `InstanceEnvManager::sync_for_join(bucket)` returns the exact
  effective `WorldEnvState` (including live elapsed clock and exact continuous `transition_pct`
  mid-transition) together with the bucket's monotonic lifecycle generation.
- **Bucket transition restoration:** `InstanceEnvManager::on_player_bucket_transition` resolves
  the destination bucket's effective environment (restoring global sunny midday when returning
  to bucket `0`, or switching directly between two customized instances) and automatically
  cleans up the departed non-default bucket if its last occupant just left.
- **Automatic cleanup & clean-slate reuse:**
  - Non-default buckets (`bucket != 0`) with `auto_cleanup = true` (the default) are destroyed
    immediately when their last player leaves or disconnects, and periodically pruned by
    housekeeping (`prune_empty_buckets`).
  - Script-preconfigured buckets that have not yet been entered by any player are protected by
    a configurable pre-join grace window (`DEFAULT_PRE_JOIN_GRACE_SECS = 60.0`) so a script can
    configure weather/time one tick before moving players into the bucket without racing
    housekeeping.
  - Calling `DestroyInstance(bucket)` immediately wipes overrides and retires the bucket's
    generation. Reusing the same bucket ID later starts with a completely clean slate
    inheriting the global environment and receives a strictly greater monotonic generation ID.

### Wire Compatibility & Generation Fencing

- **Legacy LMP2 / older LMP3 peers:** Servers always deliver the bucket's effective
  `WorldEnvState` over the existing `ReliableMsg::WorldEnvState(WorldEnvState)` message. Older
  peers receive full per-instance weather and clock sync with zero wire changes or decode errors.
- **Capable peers (`CAP_INSTANCE_STATE = 1 << 7`):** Peers that negotiate `CAP_INSTANCE_STATE`
  additionally accept `EVENT_INSTANCE_ENV_SYNC = "__americasm:inst_env:sync"` carrying a fixed
  41-byte `InstanceEnvSyncFrame { routing_bucket, generation, transition_epoch, env }`.
- **Client generation fence (`ClientInstanceEnvFence`):** Tracks
  `(active_bucket, active_generation, transition_epoch)` directly from each wire frame.
  `transition_epoch > current` atomically transitions the fence (supporting returns to lower-
  generation bucket `0`), `transition_epoch < current` drops stale pre-transition frames, and
  `transition_epoch == current` requires exact bucket match and `generation >= active_generation`.

### Bounds & Zero Per-Frame Allocations

- `MAX_INSTANCE_ENVS = 1024`: Hard cap on concurrent overridden routing buckets.
- `MAX_TRACKED_GENERATIONS = 4096`: Hard cap on tracked generation records (global monotonic
  counter guarantees recycled IDs never collide even after eviction).
- `MAX_PENDING_INSTANCE_OPS = 512`: Hard cap on per-tick queued script operations.
- `WEATHER_TRANSITION_SYNC_STEP = 0.05`: Quantizes transition broadcasts to at most 20 updates
  per smooth transition while keeping late-join `transition_pct` exact on every tick.
- `InstanceEnvManager::tick`, `tick_and_plan_broadcasts`, and `plan_last_tick_broadcasts` reuse
  internal/caller scratch buffers for zero steady-state per-frame heap allocations.

### Server Scripting API (F09)

All server functions require `ResourceCapability::RoutingBuckets` for `api_version >= 2`
resources:

| Function | Description |
| --- | --- |
| `SetInstanceWeather(bucket, weatherName, [transitionSecs])` | Override bucket weather with optional smooth transition (`0..=3600` s). |
| `ClearInstanceWeather(bucket)` | Revert bucket weather to inherit global weather. |
| `SetInstanceTime(bucket, hour, minute, [second])` | Set independent time of day (`0..23`, `0..59`, `0..59`). |
| `ClearInstanceTime(bucket)` | Revert bucket clock to inherit global time. |
| `SetInstanceClockFrozen(bucket, frozen)` | Freeze or unfreeze bucket clock independently. |
| `ClearInstanceClockFrozen(bucket)` | Revert bucket clock freeze state to inherit global setting. |
| `SetInstanceTimeScale(bucket, scale)` | Set independent clock speed multiplier (`0.0..=60.0`). |
| `ResetInstanceEnvironment(bucket)` | Clear all environment overrides on `bucket` (inherit global). |
| `DestroyInstance(bucket)` | Destroy bucket environment and retire its lifecycle generation. |

---

## F10: Instance-Specific Shared Variables

### Overview

F10 extends AmericasM's state synchronization with routing-bucket-scoped shared variables
managed on the server by [`InstanceStateManager`](../apps/americasm-server/src/instance_state.rs)
and on the client by [`ClientInstanceVarStore`](../crates/americasm-proto/src/instance_state.rs):

- **Strict bucket isolation:** Identical variable names (e.g., `"mission_stage"`, `"loot_value"`)
  in separate routing buckets store independent typed `BagValue`s (`Bool`, `Int`, `Float`,
  `Str`, `Bytes`, or `Null` for deletion) and replicate exclusively to occupants of that bucket.
- **Server-authoritative by default:** `InstanceStateConfig::allow_client_writes_by_default` is
  `false` and `client_writable_keys` is empty by default. Client write requests are denied with
  `UnauthorizedClientWrite` unless a server explicitly allowlists a key.
- **Monotonic revisions, generations & epoch fencing:**
  - Every write, removal, and bucket clear receives a strictly increasing `revision: u64`.
  - Every routing bucket incarnation receives a strictly monotonic `generation: u64`.
  - Every player carries a monotonic `transition_epoch: u64` incremented on join and on every
    bucket transition.
  - Any in-flight client write carrying an outdated `(bucket, generation, transition_epoch)`
    from before a bucket transfer or from a destroyed/reused bucket is rejected (`StaleFence`).
  - Any delayed server->client delta or snapshot chunk from a departed bucket or older
    incarnation is dropped by `ClientInstanceVarStore`.
  - Explicit `ClearInstanceVars(bucket)` emits an `InstanceVarClearFrame` carrying
    `clear_revision`, raising the client's `min_revision_floor` so delayed pre-clear deltas
    cannot resurrect cleared keys.
- **Late-join & bucket-transition synchronization:** `on_player_join` and
  `on_player_moved_bucket` pack all variables in the target bucket into MTU-safe
  (`<= 880` B) `InstanceVarSnapshotChunk`s. Entering an empty or reused clean bucket still
  emits a 1-chunk empty snapshot (`entries = []`) so the client atomically advances its fence
  and wipes variables from the previous bucket.
- **Automatic cleanup & clean-slate reuse:** Non-default buckets auto-clean immediately when
  their last occupant leaves or disconnects (with `pre_join_grace_secs = 60.0` for
  script-populated buckets not yet entered by a player). Calling `DestroyInstance(bucket)`
  while players are still inside bumps the bucket's generation and emits an immediate
  `InstanceVarClearFrame` wiping cached client state; when empty, the bucket is retired so
  reusing that bucket number later starts 100% clean with a strictly greater generation.
- **Change handlers:** Both server (`InstanceStateManager::add_change_handler`) and script
  runtimes (`InstanceVarHandlerRegistry`) support filtered change handlers
  (`key_filter`, `bucket_filter`) with resource-scoped teardown on resource stop/reload.
- **Configurable payload size & rate limits:** `InstanceStateConfig` enforces configurable
  `max_key_len` (`<= 128`), `max_value_bytes` (`<= 512`, strings `<= 256`), `max_keys_per_bucket`
  (`<= 256`), `max_buckets` (`<= 1024`), `max_total_entries` (`<= 8192`), per-bucket token-bucket
  rate limits, and per-player client write rate limits. Removals and cleanup bypass rate limits
  and capacity caps so teardown never stalls.

### Wire Protocol & Legacy Compatibility

All F10 wire messages are carried over capability-gated `NetEvent`s gated behind
`CAP_INSTANCE_STATE` (`1 << 7`). Legacy `LMP2` and pre-F10 `LMP3` peers never receive any of
these events:

| Event Name | Direction | Wire Type | Max Payload |
| --- | --- | --- | --- |
| `__americasm:inst_var:delta` | Server -> Client | `InstanceVarDeltaBatch` | `<= 880` B |
| `__americasm:inst_var:snap` | Server -> Client | `InstanceVarSnapshotChunk` | `<= 880` B |
| `__americasm:inst_var:clear` | Server -> Client | `InstanceVarClearFrame` | `29` B fixed |
| `__americasm:inst_var:write` | Client -> Server | `InstanceVarWriteRequest` | `<= 880` B |

### Scripting API (F10)

Server mutations require `ResourceCapability::RoutingBuckets` for `api_version >= 2` resources:

| Function | Side | Description |
| --- | --- | --- |
| `GetInstanceVar(bucket, key)` / `GetInstanceVar(key)` | Shared | Read an instance variable (server specifies bucket; client reads active bucket). |
| `SetInstanceVar(bucket, key, value)` | Server | Set a server-authoritative variable replicated strictly within `bucket`. |
| `RemoveInstanceVar(bucket, key)` | Server | Remove a variable from `bucket` and replicate deletion. |
| `ClearInstanceVars(bucket)` | Server | Remove all variables in `bucket` with monotonic `clear_revision` fence. |
| `AddInstanceVarChangeHandler(keyFilter, bucketFilter, fn)` | Shared | Register reactive change listener (bounded per VM, auto-cleaned on stop). |
| `RemoveInstanceVarChangeHandler(cookie)` | Shared | Unregister a change listener by cookie ID. |
