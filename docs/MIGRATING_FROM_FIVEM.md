# Migrating from FiveM to AmericasM

Start with a single resource on a private test server. Put the resource folder in `resources/` and enable it in your server configuration. When the server starts, it reads `fxmanifest.lua` and generates `resource.toml` if needed.

Compare your script with the [FiveM-style example](examples/fivem-style-resource/). Check [FiveM compatibility](FIVEM_READINESS.md) for missing functions or differences in behavior before moving a live server.

Each resource gets its own Lua 5.4 environment. Converted resources import the [`americasm-compat-fivem` adapter](../resources/americasm-compat-fivem/README.md) to provide familiar names such as `Citizen.Wait`.

Use `provide 'legacy'` to satisfy a dependency on `legacy` with a replacement resource. The converter writes `provides = ["legacy"]` under `[resource]`. An installed resource with the exact name takes priority. If two replacements claim a missing name, startup reports the ambiguity. Exports still use the resource's own name.

On the client, `Citizen.InvokeNative` shares the same binding and restrictions as `InvokeNative`. The chat overlay accepts local and server-sent `chat:addMessage` (plain text or a table with string `args`), `chat:addSuggestion` and `chat:removeSuggestion`. Suggestions only supply help text. Register the command separately. HTML templates and custom chat styling are unsupported.

### At a glance

| FiveM | AmericasM |
|---|---|
| `fxmanifest.lua` per resource | Read as is and turned into `resource.toml` on start ([section 1](#1-convert-the-manifest)). |
| `server.cfg`, `ensure` / `restart` in the console | `server.cfg` or `server.toml`; `ensure`, `start`, `stop`, `restart` work in the console and the panel ([section 10](#10-server-config-and-the-admin-panel)). |
| txAdmin | Built-in web panel: players, bans, whitelist, live console, logs, resource start / stop / restart. |
| Lua 5.4 (CfxLua) | Lua 5.4, one isolated state per resource, with FiveM's additions: `+=`, `?.`, `in` unpacking, `{ .a }` sets, `/* */` comments, backtick hashes, `vector3`/`quat`/`glm` ([section 9](#9-languages)). |
| JavaScript on Node.js with npm | A sandboxed JavaScript subset (`runtime = "js"`), no Node.js or npm ([section 9](#9-languages)). |
| C# on Mono | C# on .NET 8 ([CSHARP.md](CSHARP.md)). |
| Natives by name (`GetEntityCoords`) | The common ones are built in; 2,100+ more named natives are added on clients for converted resources ([section 11](#11-natives)). |
| `oxmysql`, `mysql-async` | Run on the built-in database through `americasm-mysql` ([section 4](#4-database-access-and-resource-permissions)). |
| `ox_lib` | `americasm-lib` (`lib.callback`, zones, menus, notify and more). |
| ESX, QBCore | Opt-in bridge `americasm-compat-framework` ([section 8](#8-esx-and-qbcore-scripts)). |

---

## 1. Convert the manifest

Run `americasm-cli import-fivem <folder> --dry-run` to review the proposed manifest. Use `americasm-cli validate` with the resource path to check the file after conversion.

| FiveM (`fxmanifest.lua`) | AmericasM (`resource.toml`) | Notes |
|---|---|---|
| `fx_version 'cerulean'` | `api_version = 2` under `[resource]` | Enables capability gating, static imports, and Flat Industrial NUI checks. |
| `name`, `version`, `author` | `name`, `version`, `author` under `[resource]` | Directory name must match `resource.name`. |
| `dependency 'ox_lib'` | `dependencies = ["americasm-lib >= 2.0.0"]` | Semver-checked topological start order. |
| `shared_script '@ox_lib/init.lua'` | `[imports]` `shared = ["@americasm-lib/init.lua"]` | Statically inlined into your resource's isolated Lua 5.4 VM. |
| `shared_scripts`, `server_scripts`, `client_scripts` | `[scripts]` `shared`, `server`, `client` | Explicit relative file arrays. |
| `ui_page` + `files` | `[nui]` `page`, `layer`, `cursor_allowed`, `files` | Strict CSP audited; requires `[capabilities] nui = true`. |
| `server_exports` / `exports` | `[exports]` `server = [...]`, `client = [...]` | Typed metadata used by `americasm-api-docgen` and `exports["res"].fn(...)`. |

A shop with a browser interface might use this `resource.toml` file.

```toml
[resource]
api_version = 2
name = "my-rp-shop"
version = "1.0.0"
author = "Your Studio"
description = "Example migrated RP shop resource"
dependencies = ["americasm-lib >= 2.0.0"]

[capabilities]
nui = true
db = true

[imports]
shared = ["@americasm-lib/init.lua"]

[scripts]
shared = ["shared/config.lua"]
server = ["server/main.lua"]
client = ["client/main.lua"]

[nui]
page = "ui/index.html"
layer = "modal"
cursor_allowed = true
files = ["ui/index.html", "ui/style.css", "ui/app.js"]
```

---

## 2. Events and callbacks

`TriggerClientEvent` sends up to 64 KiB of arguments (larger events travel in pieces and arrive whole). `TriggerServerEvent` also sends up to 64 KiB, but events to the server are paced, so a big one takes a few seconds (about 10 KiB a second). Choose the function for the side where your script runs.

- `RegisterNetEvent(eventName, handler?)` (shared)
- `AddEventHandler(eventName, handler)` (shared)
- `TriggerEvent(eventName, ...)` (shared)
- `TriggerServerEvent(eventName, ...)` (client)
- `TriggerClientEvent(eventName, target, ...)` (server; `-1` broadcasts)

For a request that needs a reply, use `RegisterServerCallback`, `TriggerServerCallback` and `AwaitServerCallback`. The following example uses `lib.callback` from `@americasm-lib/init.lua`.

```lua
-- server/main.lua
lib.callback.register("shop:buy", function(src, itemId, qty)
    local ok, bal = RemovePlayerMoney(src, "cash", 250 * (qty or 1))
    return { ok = ok, balance = bal }
end)

-- client/main.lua (inside CreateThread or SetTimeout)
CreateThread(function()
    local res, ok = lib.callback.await("shop:buy", "water", 2)
    if ok and res and res.ok then
        ShowNotification("Purchased 2x water.")
    end
end)
```

---

## 3. State bags

Use `'global'`, `'player:<id>'` or `'entity:<net_id>'` to choose where to store a value. The runtime groups changes by tick and skips repeated values.

```lua
-- Native API
SetStateBag("global", "weather", "CLEAR", true)
local weather = GetStateBag("global", "weather")

local cookie = AddStateBagChangeHandler("weather", "global", function(bag, key, value)
    print(bag, key, value)
end)
RemoveStateBagChangeHandler(cookie)
```

- `GlobalState.weather` works natively on both server and client.
- If your script uses `Player(src).state`, `Entity(netId).state`, or `LocalPlayer.state`, import `americasm-compat-fivem` (see Section 7).

---

## 4. Database access and resource permissions

The built-in SQLite database uses write-ahead logging. You can try it without installing a MySQL server.

If you use `oxmysql`, `mysql-async` or `ghmattimysql`, the converter imports `@americasm-mysql/lib/MySQL.lua` and enables `db = true`. On first start, it imports the resource’s `.sql` files. Resources using this adapter share their tables. Review the [MySQL compatibility notes](FIVEM_READINESS.md#mysql) for supported queries.

For a new resource with `api_version = 2`, set `db = true` under `[capabilities]`. Use tables in the resource’s `res_<resource_name>__*` namespace and pass parameters with `?` placeholders.

```lua
-- server/main.lua (inside resource "my-rp-shop")
DbExecute([[
    CREATE TABLE IF NOT EXISTS res_my_rp_shop__stock (
        item_id TEXT PRIMARY KEY,
        qty INTEGER NOT NULL
    )
]])

local rows = DbQuery("SELECT item_id, qty FROM res_my_rp_shop__stock WHERE item_id = ?", { "water" })
```

These settings belong in `[capabilities]` in the version 2 manifest.

| Capability | Gates |
|---|---|
| `nui = true` | `SendNUIMessage`, `SetNuiFocus`, `RegisterNUICallback`, `[nui]` mounting |
| `db = true` | `DbQuery`, `DbExecute` (auto-scoped to `res_<name>__*`), and the MySQL-style API of `americasm-mysql` (shared `res_mysql__*` tables) |
| `entity_spawn = true` | `SpawnWorldProp`, `DeleteWorldProp`, `SpawnServerPed`, `DeleteServerPed` |
| `ped_damage = true` | Players can shoot this resource's server peds; `SetPedHealth`, `GetPedHealth`, `SetPedMaxHealth`, `GetPedMaxHealth`, `SetPedInvincible`, `IsPedDead`, and the `pedDamaged` / `pedDied` events |
| `audio = true` | `SetPlayerGameVolume`, `SetPlayerAudioMuted`, `GetPlayerGameVolume`, `IsPlayerAudioMuted`, `PlayPlayerSound`, `StopPlayerSound`, `StopAllPlayerSounds` |
| `http = true` | `PerformHttpRequest` (both the FiveM callback form and the queued form) and `WebSocketConnect` (also requires server `allow_http_resources` + `webhook_allowed_hosts`, `websocket_allowed_hosts` or `private_backend_hosts`) |
| `ace_mutate = true` | `AddAce`, `RemoveAce`, `AddPrincipal`, `RemovePrincipal` (also requires `allow_ace_mutate_resources`) |

---

## 5. Player identity and ACE permissions

The server derives a player’s `cta:` ID from their Ed25519 public key. Use the ID in ACE permission rules.

```lua
local ctaId = GetPlayerIdentifier(source) -- "cta:<32-hex>"
if IsPlayerAceAllowed(source, "admin.menu") then
    -- authorized
end
```

To keep principals and rules after a restart, add them to `[ace]` in `server.toml`.

```toml
[ace]
principals = [
    "identifier.cta:<hex> -> group.admin",
    "group.admin -> group.mod",
]
rules = [
    "group.mod command.kick allow",
    "group.admin admin.* allow",
]
```

An explicit `deny` takes priority over `allow`. Rules that a resource adds with `AddAce` or `AddPrincipal` expire when that resource stops or restarts.

---

## 6. Browser interface rules

Run `americasm-cli validate` on your resource folder to check its interface. WebView2 also applies the content security policy at runtime.

1. Keep scripts in local files. Avoid inline `<script>` blocks, inline handlers such as `onclick=`, `eval()`, `new Function()` and external CDNs.
2. You can style your own resources freely. The flat style check applies to bundled `americasm-*` resources. They use solid surfaces and 1 px borders, without gradients or glow effects.
3. When a resource stops or crashes, the client releases focus acquired with `SetNuiFocus(true, true)`. Players can also press `Shift+Esc`.
4. **FiveM-style callbacks:** ``fetch(`https://${GetParentResourceName()}/cb`)``, `"https://" + GetParentResourceName()` and `https://<your-resource>/cb` are allowed. Add `<script src="https://americasm-nui.local/americasm-compat-fivem/nui/fivem-nui.js"></script>` as the first script on the page so they reach `RegisterNUICallback`. Requests to any other host are refused.

Check the resource before you deploy it.

```powershell
americasm-cli validate ./resources/my-rp-shop
```

---

## 7. Enable `americasm-compat-fivem`

For a hand-written manifest, you can import the adapter in `resources/americasm-compat-fivem` and move one script at a time.

1. Enable the adapter in `server.toml`.

```toml
[resources]
enabled_resources = [
    "americasm-lib",
    "americasm-compat-fivem",
    "my-rp-shop",
]
```

2. Import it in your resource’s `resource.toml`.

```toml
[resource]
dependencies = ["americasm-compat-fivem >= 3.0.0"]

[imports]
shared = ["@americasm-compat-fivem/shared/compat.lua"]
```

3. Use the `Compat` namespace directly, or opt into non-destructive global aliases:

```lua
-- Non-destructive: only fills nil globals, never overwrites native AmericasM bindings
Compat.InstallGlobals()

Citizen.CreateThread(function()
    Citizen.Wait(500)
    local ped = GetPlayerPed(-1)
    local weather = GlobalState.weather
    print("Ped handle:", ped, "Weather:", weather)
end)
```

Available `Compat` helpers include `Compat.RegisterCommand`, `Compat.CreateThread`, `Compat.Wait`, `Compat.SetTimeout`, `Compat.GetPlayers`, `Compat.GetPlayerIdentifier`, `Compat.GetPlayerPed`, `Compat.IsAceAllowed`, `Compat.GlobalState`, `Compat.PlayerState`, `Compat.LocalPlayerState`, `Compat.SafeExport`, `Compat.GetHashKey`, `Compat.TaskPlayAnim`, `Compat.ClearPedTasks`, `Compat.TriggerLatentClientEvent` / `Compat.TriggerLatentServerEvent`, and `Compat.Callback`.

`RequestModel`, `HasModelLoaded`, `RequestAnimDict` and `HasAnimDictLoaded` are installed as ready-at-once: models and animations stream in when they are used, so loops that wait on them carry on immediately.

## 8. ESX and QBCore scripts

Enable `americasm-compat-framework` in `server.toml`. Resources whose manifests depend on `es_extended` or `qb-core`, or whose scripts call `exports['es_extended']:getSharedObject()` / `exports['qb-core']:GetCoreObject()`, import the bridge automatically. See the ESX and QBCore section of [FIVEM_READINESS.md](FIVEM_READINESS.md#esx-and-qbcore) for what it covers.

---

## 9. Languages

- **Lua 5.4** is the main language, on both server and client. Most FiveM Lua runs after conversion.
- **JavaScript** runs as a sandboxed subset on the server (`runtime = "js"` under `[resource]`): variables, functions, arrow functions, objects, arrays, loops, `JSON`, events, `exports.register` / `exports.call`. It is not Node.js, so `require`, npm packages, `fs`, timers from Node and network access are not there. Servers that list the resource in `allow_node_resources` run its server JavaScript with Node.js instead.
- **Client JavaScript** runs in the game's built-in JavaScript engine (ES2023, no Node). FiveM's client JS API works: every native as a global (`GetPlayerPed(-1)`), `on` / `onNet` / `emit` / `emitNet`, `setTick`, `setTimeout` / `setInterval`, `Wait` / `Delay` as promises, `exports`, `console.log`. A resource can mix `.lua` and `.js` client scripts: events, exports and functions passed between them work both ways. A JS script gets 64 MiB of memory, and a loop that does not yield for 1 second is stopped with an error that names the resource.
- **C#** server resources run on .NET 8 when the server allows them. `BaseScript`, `EventHandlers`, `Tick` and `Debug.WriteLine` work as in FiveM. See [CSHARP.md](CSHARP.md).

### FiveM's Lua additions

Lua files may use what FiveM's Lua adds to Lua 5.4. They are turned into plain Lua when the file loads, so line numbers in errors stay right:

- compound assignment: `x += 1`, `t.n -= 2`, `t[k] *= 3`, `/=`, `<<=`, `>>=`, `&=`, `|=` and `^=` (bitwise xor, as in FiveM);
- safe navigation: `player?.job?.name` is `nil` instead of an error when a part is missing; also `t?[k]`, `obj?:method()`;
- `in` unpacking: `local name, job in data` is `local name, job = data.name, data.job`;
- set constructors: `{ .police, .ambulance }` is `{ police = true, ambulance = true }`;
- C block comments `/* ... */` and backtick hashes `` `adder` ``.

Converted resources also get `type(v) == "vector3"` (and `vector2`, `vector4`, `quat`), `quat(...)`, the `glm` functions popular resources use (`glm.polygon`, `glm.rayPicking`, `glm.quatEulerAngleZYX` ...), `each(t)` and `__ipairs`. Not supported: `defer`.

### Client scripts run every frame

As in FiveM, client scripts run on every game frame: `Wait(0)` waits one frame, so a loop that calls `DrawText`, `DrawMarker` or `DisableControlAction` each time works as written. A server can switch client scripts back to the old fixed 20 runs per second with `setr client_script_rate 20`.

## 10. Server config and the admin panel

`server.cfg` works: `set`, `sets`, `setr`, `exec`, `ensure`, `start`, `stop`, `restart`, `add_ace`, `add_principal`, `sv_hostname`, `sv_maxclients`. You can also write the same settings in `server.toml`. Resources restart while players stay connected.

What txAdmin does for FiveM is built into the web panel: players, kick and ban, whitelist, announcements, live console, logs, resource start / stop / restart and a resource monitor. See [SERVER_ADMIN_GUIDE.md](SERVER_ADMIN_GUIDE.md).

## 11. Natives

- The functions most scripts use (players, entities, vehicles, blips, controls, timers, KVP, hashes, markers) are built in. The full list with signatures is [AMERICASM_LUA_API.md](AMERICASM_LUA_API.md).
- Converted resources also get 2,100+ named game natives on clients (`AbsolvePedFromWitnesses`, `WouldEntityBeOccluded`, ...). The game is not GTA V, so natives that only exist in GTA V are missing. Their signatures are in `sdk/americasm_named_natives.lua`.
- Out parameters are not passed. `local ok, coords = WaypointRecordingGetCoord(rec, i)` instead of passing a pointer.
- Vector parameters take three numbers or one `vector3`.
- A player's ped is that player's server id (`PlayerPedId()`, `GetPlayerPed(id)`), and a player's ped is also its own network id.
- Setting another entity's position, health or weapons from a client script is not available. Do it on the server.
- `Citizen.InvokeNative` and `InvokeNative` take this game's native hashes, so GTA V hashes copied from FiveM docs do not apply. Use the named function instead.

If a script calls a native that does not exist, the console shows the file and line with a hint (see [section 13](#13-reading-script-errors)).

## 12. Editor setup

- **VS Code:** install the AmericasM extension (`editors/vscode-americasm`, build it with `npm run package`). It sets up the Lua language server with completion and types for every function, export, built-in event and named native, validates `resource.toml` and adds snippets. Run **AmericasM: Add TypeScript types to a resource** for TypeScript.
- **Other editors:** point LuaLS at the `sdk/` folder, or reference `sdk/americasm.d.ts` from TypeScript. See [sdk/README.md](../sdk/README.md).
- Built-in events are typed: `AddEventHandler("playerDropped", function(src, reason) ... end)` knows `src` is an integer and `reason` a string.

## 13. Reading script errors

Script errors in the server console, the panel's live console and the client F8 console name the file and line and add a short hint on the usual cause:

```text
script runtime error in 'garage': garage/client/main.lua:42: attempt to index a nil value (local 'veh'). Hint: a value used here is nil. Check that it exists first (if x then ... end), for example a player that left or an export whose resource is not started
```

Lua errors always carry the line. JavaScript syntax errors carry the line. C# errors carry the file and line when the resource ships its `.pdb` next to the `.dll`.

### Profiler

`profiler record 5` in the server console or the client F8 console records every Lua script call for 5 seconds (up to 60). `profiler view` prints the time each resource took; `profiler save` writes a Chrome trace (server: `profiles/` beside the config, client: `%LOCALAPPDATA%\AmericasM\profiles`) that opens in [ui.perfetto.dev](https://ui.perfetto.dev) with one row per resource. Scripts mark their own spans with `ProfilerEnterScope(name)` / `ProfilerExitScope()`, as in FiveM.

## 14. Not supported

- Node.js and npm packages (see [section 9](#9-languages)).
- GTA V model formats in `stream/` until the converter ships, and `data_file` game data other than vehicle names.
- MySQL stored procedures, triggers and views.
- Remote ped animation and clothing on other peds from client scripts.
- GTA V-only natives and hashes.

The full status list is in [FIVEM_READINESS.md](FIVEM_READINESS.md#not-yet-available).
