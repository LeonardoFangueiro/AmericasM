# `americasm-compat-fivem`

Opt-in, clean-room Lua 5.4 compatibility adapter for FiveM-style scripts (any game mode) running on AmericasM. Resources converted from `fxmanifest.lua` import it automatically.

This resource adds thin ergonomic shims over native AmericasM APIs without modifying core runtime semantics or overwriting existing native globals.

## Enabling the Resource

Add `"americasm-compat-fivem"` to `enabled_resources` in your `server.toml`:

```toml
[resources]
enabled_resources = [
    "americasm-lib",
    "americasm-compat-fivem",
    # ... your other resources
]
```

## Using in Your Resource

### Option 1: Static Import (Recommended)

Declare a dependency and static shared import in your `resource.toml` so `Compat` runs directly inside your resource's Lua 5.4 VM:

```toml
[resource]
api_version = 2
name = "my-rp-script"
version = "1.0.0"
dependencies = ["americasm-compat-fivem >= 3.0.0"]

[imports]
shared = ["@americasm-compat-fivem/shared/compat.lua"]
```

Then use the `Compat` namespace directly:

```lua
Compat.CreateThread(function()
    Compat.Wait(1000)
    local weather = Compat.GlobalState.weather
    print("Current weather:", weather)
end)
```

### Option 2: Non-Destructive Global Aliases

If a ported script expects `Citizen`, `Player(src).state`, `Entity(netId).state`, `LocalPlayer.state`, `GetPlayers()`, `GetPlayerPed()`, or `IsAceAllowed()`, call `Compat.InstallGlobals()` once at startup:

```lua
Compat.InstallGlobals()
```

`Compat.InstallGlobals()` **never overwrites** an existing native AmericasM global; it only populates slots that are `nil`.

On the client it also installs about 2,100 named game natives from `client/natives_named.lua` (for example `SetEntityVisible`, `IsVehicleTyreBurst`, `GetActualScreenResolution`), after the hand-written shims so those keep their names. They follow FiveM's calling rules: a vector parameter takes a `vector3` or three numbers, a hash parameter takes a name or a number, and out-parameters are left out of the call and returned after the result. Entity parameters take handles that natives return, plus `PlayerPedId()` and the car the local player is in; any other compat number is passed as no entity. Regenerate the table with `python3 tools/gen_named_natives.py <natives.json>`.

### Option 3: Cross-Resource Exports

Call server/client helpers without importing:

```lua
local players = exports["americasm-compat-fivem"].GetPlayers()
local allowed = exports["americasm-compat-fivem"].IsAceAllowed(source, "admin.menu")
```

## API Summary

| Helper | Side | Description |
|---|---|---|
| `Compat.RegisterCommand(name, fn, restricted)` | Shared | Wraps native `RegisterCommand`. |
| `Compat.CreateThread(fn)` / `Compat.Wait(ms)` / `Compat.SetTimeout(ms, fn)` | Shared | Wraps native watchdog-guarded coroutine scheduling. |
| `Compat.GlobalState` | Shared | Read/write State Bag proxy for `"global"` (`proxy[k]`, `proxy:set(k, v, replicated)`). |
| `Compat.PlayerState(src)` / `Compat.EntityState(netId)` | Shared | Returns `{ state = <proxy> }` backed by `GetStateBag` / `SetStateBag`. |
| `Compat.SafeExport(res, fn, ...)` | Shared | Calls `exports[res][fn](...)` inside `pcall`, returning `(ok, resultOrErr)`. |
| `Compat.GetPlayers()` | Server | Returns sorted array of connected player IDs tracked via `playerJoining` / `playerDropped`. |
| `Compat.GetPlayerIdentifier(src)` / `Compat.GetPlayerIdentifiers(src)` | Server | Wraps verified Ed25519 `cta:<hex>` player identity. |
| `Compat.IsAceAllowed(src, object)` | Server | Wraps native `IsPlayerAceAllowed(src, object)`. |
| `Compat.Callback.register(name, fn)` | Server | Delegates to `lib.callback.register` or native `RegisterServerCallback`. |
| `Compat.LocalPlayerState` | Client | State Bag proxy for the local player (`player:<own server id>`). |
| `Compat.GetPlayerPed(playerId?)` | Client | Clean-room ped handle shim (`1` for local player, player ID otherwise). |
| `Compat.Callback.trigger(name, cb, ...)` / `Compat.Callback.await(name, timeoutMs?, ...)` | Client | Delegates to `lib.callback` or native `TriggerServerCallback` / `AwaitServerCallback`. |
| `Compat.GetHashKey(name)` | Shared | Signed 32-bit name hash (also installed as `GetHashKey` and `joaat`). Natives accept the plain name too. |
| `Compat.TriggerLatentClientEvent(name, target, bps, ...)` | Server | Sends at once (payloads are bounded); the bandwidth cap is ignored. |
| `Compat.TriggerLatentServerEvent(name, bps, ...)` | Client | Same, client to server. |
| `Compat.TaskPlayAnim(ped, dict, clip, ..., flag)` / `Compat.ClearPedTasks(ped)` | Client | Local ped only; plays through the synced emote system so other players see it. |
| `RequestModel`, `HasModelLoaded`, `RequestAnimDict`, `HasAnimDictLoaded` | Client | Installed as ready-at-once globals: assets stream in when used. |
| `Compat.InstallGlobals()` | Shared | Opt-in installer for missing global aliases (`Citizen`, `Player`, `Entity`, `LocalPlayer`, `GetPlayers`, `GetPlayerPed`, `IsAceAllowed`). |

See [`docs/MIGRATING_FROM_FIVEM.md`](../../docs/MIGRATING_FROM_FIVEM.md) for the full migration guide.

## State getters

`shared/api_state.lua` adds 84 FiveM getters that read entity or player state (vehicle, heli,
train, ped and player getters). Only what the server tracks is answered for real:
`GetVehicleLightsState`, `GetVehicleType` (models declared in a converted `vehicles.meta`),
`GetPlayerMaxHealth`, `GetPlayerMaxArmour`, `IsVehicleEngineStarting` (always false: no starting
phase) and `HasEntityBeenMarkedAsNoLongerNeeded` (always false). Every other name is a documented
default: it logs once and returns FiveM's "nothing set" value, because clients do not report that
state to the server yet. `StateGetterKinds` lists which is which. A real game native of the same
name is never replaced.
