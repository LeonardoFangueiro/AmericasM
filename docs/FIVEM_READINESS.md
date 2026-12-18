# FiveM readiness

Check the features your scripts use before moving a live server. You can run a race, a freeroam server or a minigame without the optional roleplay resources.

AmericasM implements the public FiveM resource API independently. Some functions have different behavior or cover only part of the original API.

**Works** means typical scripts can use the feature as written. **Partial** means the limits below apply. **Missing** means there is no implementation yet.

---

## At a glance

| Area | Status | How it works here |
|---|---|---|
| `fxmanifest.lua` / `__resource.lua` | Works | Read statically (never executed) and converted to `resource.toml` on server start. See [Manifests](#manifests). |
| Hash literals (`` `adder` ``) | Works | Compile-time hashes are turned into the same integer `GetHashKey` returns before a script is compiled. Backticks inside strings and comments are left as text. |
| Popular resources | Partial | 55% of the natives 41 popular FiveM repositories call are mapped, 74% with raw game natives. See [Popular resources](#popular-resources). |
| `exports` | Works | `exports["res"]:fn(...)`, `exports.res.fn(...)`, `exports("name", fn)`. Values and Lua functions cross resources, also inside tables, as in FiveM (see [Functions across resources](#functions-across-resources)). Userdata and coroutines don't. |
| Events | Works | `RegisterNetEvent`, `AddEventHandler`, `TriggerEvent`, `TriggerServerEvent`, `TriggerClientEvent` (`-1` broadcasts), `CancelEvent`, `WasEventCanceled`. Latent variants send at once. |
| ox_lib | Partial | `@ox_lib/init.lua` maps to `americasm-lib`: callbacks, `cache` and `lib.onCache`, zones, points, timers, keybinds, notify, text UI, context and radial menus, `lib.registerMenu`/`showMenu`, progress bar, skill check, input and alert dialogs, `lib.addCommand`, `lib.array`, `lib.class`, `lib.string`, `lib.grid`, `lib.cron`, `lib.waitFor`, `lib.require`/`require` and `lib.load` for the resource's own files, `lib.request*`, `lib.getClosest*`/`getNearby*`, `lib.getRelativeCoords`, `lib.playAnim`, `lib.disableControls`, `lib.triggerClientEvent`, `lib.logger` (server log), `lib.checkDependency`, `lib.get/setVehicleProperties` (the fields whose natives exist). `lib.raycast` needs a game raycast native (not mapped yet). `lib.versionCheck` does nothing. Files of other resources can't be required. |
| ox_target / qb-target | Partial | Start `americasm-target`: it answers `exports.ox_target`, `exports['qb-target']` and `exports.qtarget` (a real resource of that name wins). Sphere, box and polygon zones, local and network entities, models, global ped/vehicle/object/player options, `canInteract`, `onSelect`, `action`, `event`, `serverEvent`, `command`, `export`, `groups`/`job`/`gang` and `items` through the framework bridge. Left Alt opens the menu, E picks the first option. Entities are picked by distance (the nearest one with options within 6 m), not by aiming; bones are not told apart; icons are not shown. |
| PolyZone | Partial | Start `americasm-polyzone`: it answers `PolyZone`, so `@PolyZone/client.lua`, `BoxZone.lua`, `CircleZone.lua`, `EntityZone.lua` and `ComboZone.lua` imports load it. `PolyZone:Create`, `BoxZone:Create`, `CircleZone:Create`, `EntityZone:Create`, `ComboZone:Create`, `isPointInside`, `onPlayerInOut`, `onPointInOut`, `destroy`, `minZ`/`maxZ`, heading and scale. Debug drawing (`debugPoly`, `debugGrid`) is ignored. |
| ox_inventory | Partial | Start `americasm-oxinventory`: it answers `exports.ox_inventory` on both sides over `americasm-inventory`. A number is a player, a string (or `{ id, owner }`) is a stash kept in resource KVP. `Items`, `AddItem` (returns `success, response`), `RemoveItem`, `GetItemCount`, `GetItem`, `Search` (`count`/`slots`), `CanCarryItem`, `CanCarryWeight`, `GetInventory`, `GetInventoryItems`, slot lookups, `RegisterStash` (with `owner` and `groups`), `ClearInventory`, `registerHook('usingItem')`, `forceOpenInventory`; client `Search`, `GetItemCount`, `GetPlayerItems`, weights, `openInventory` (player menu or stash menu), `useItem`. Put your items in `americasm-oxinventory/data/items.lua` (ox format; `server.export` and `client.event`/`client.export` run on use, `consume` is honoured). Item metadata, durability, ox shops, weapons and the ox UI are not covered. |
| C# server resources | Partial | FiveM's server C# API (`CitizenFX.Core`: `BaseScript`, event handler attributes, `[FromSource] Player`, `Players`, exports, the common `API.*` server natives) runs over the .NET 8 server runtime when the server owner allows the resource; see [CSHARP.md](CSHARP.md#fivem-c-server-resources). Client C# (for example vMenu's menus) does not run. |
| vMenu-style menu | Built in | `americasm-playermenu` gives the common vMenu actions (player list, go to, bring, message, kick, spawn vehicle, time, weather, heal, teleport) as a Lua menu on `M` or `/menu`. Each action is gated by the ACE `menu.<action>`, `menu.<section>` or `menu.all`; the player list and vehicle spawn are open to everyone by default (`shared/config.lua`). |
| Script cameras | Untested | `CreateCam`, `CreateCamWithParams`, `SetCamCoord`, `SetCamRot`, `PointCamAtCoord`, `SetCamFov`, `SetCamActive`, `RenderScriptCams` and `DestroyCam` call the game's own script camera natives; each camera belongs to the resource that made it. Not checked in game yet: rotation units and field of view may differ from FiveM. |
| Callbacks | Works | `lib.callback` (ox_lib style) via `americasm-lib`, or native `RegisterServerCallback` / `TriggerServerCallback`. |
| State bags | Works | `GlobalState`, `Player(src).state`, `Entity(netId).state`, `LocalPlayer.state`, `AddStateBagChangeHandler`. |
| Routing buckets | Partial | `SetPlayerRoutingBucket`, `GetPlayerRoutingBucket` and `SetEntityRoutingBucket` work. `SetRoutingBucketPopulationEnabled` and `SetRoutingBucketEntityLockdownMode` are stubs and have no effect. Set population server-wide in `server.toml` under `[world]`. |
| ACE permissions | Works | `add_ace`, `add_principal`, `remove_ace`, `remove_principal` in `server.cfg`; `IsPlayerAceAllowed`, `IsPrincipalAceAllowed`; `restricted` commands. |
| Convars and `server.cfg` | Works | `set` / `sets` / `setr`, `exec` (nested, relative to the cfg), `ensure` / `start` / `restart` / `stop`, `sv_hostname`, `sv_maxclients`, `sets tags`, `sets locale`, colour codes stripped. |
| Admin panel (txAdmin-like) | Works | Built-in web panel: players, kick, ban / unban, whitelist, announcements, live console, logs, resource start / stop / restart, resource monitor, presets, loading screen editor. |
| NUI | Works | `SendNUIMessage`, `RegisterNUICallback`, `SetNuiFocus`, `SetNuiFocusKeepInput`. FiveM-style pages (`fetch("https://<resource>/cb")`, `GetParentResourceName()`) work through one script include. Any visual style is allowed in your own pages. |
| Key bindings | Works | `RegisterKeyMapping` (`+cmd` / `-cmd`), saved per player, rebindable in F8. |
| Controls (`IsControlPressed`) | Partial | `IsControlPressed` / `JustPressed` / `JustReleased` / `Released` with FiveM control ids, the `IsDisabledControl*` reads, `GetControlNormal`, `DisableControlAction`, `EnableControlAction`, `DisableAllControlActions`, `IsUsingKeyboard`, `IsInputDisabled`, `GetFrameTime`, `GetFrameCount`, plus `GetDistanceBetweenCoords`, `Vdist`, `Vdist2`, `GetHeadingFromVector_2d`. Look axes read the mouse or right stick, movement axes the left stick. See [Controls](#controls). |
| Natives used by scripts | Partial | The common player, entity, vehicle, blip, timer, KVP and hash natives exist, plus `SetPlayerModel`, `SetPedComponentVariation`, `SetPedHeadOverlay`, `SetPedHairColor`, `DrawMarker` and the blip setters (sprite, colour, scale, name, entity and radius blips). Player peds also answer `GetEntitySpeed`, `GetEntityVelocity` (measured from positions over the last second), `GetEntityForwardVector`, `GetOffsetFromEntityInWorldCoords`, `GetEntityRotation`, `IsPedOnFoot`, and the network ID natives (a player's ped is its own network ID). The weapon natives `GetSelectedPedWeapon`, `GetCurrentPedWeapon`, `IsPedArmed`, `HasPedGotWeapon` and `SetCurrentPedWeapon` work on the local player: the game's weapons are not GTA V's, so a `WEAPON_*` name matches an owned weapon of the same kind (`WEAPON_PISTOL` is any pistol), and the hash a script reads back is the game's own. Setting another entity's position, health or weapons from a client script is not available. See [Player looks](#player-looks), [Blips](#blips), [Vehicles in client scripts](#vehicles-in-client-scripts) and [Markers](#markers) for what they map to. |
| OneSync-style entities | Works | Server-created vehicles, peds and objects, network IDs, entity state bags, orphan mode, routing per entity, `NetworkGetEntityOwner`. |
| ESX / QBCore | Partial | Opt-in bridge for the core player API (money, job, items, metadata, notify). Add-ons that keep their own data in MySQL run through `americasm-mysql`. |
| Qbox (qbx_core) | Partial | The framework bridge also answers `exports.qbx_core` on both sides: `GetPlayer` (by id or citizenid), `GetPlayerByCitizenId`, `GetSource`, `GetPlayers`, `GetPlayersData`, `Notify`, money (`GetMoney`, `AddMoney`, `RemoveMoney`, `SetMoney`), metadata, groups (`HasGroup`, `HasPrimaryGroup`, `GetGroups`, `AddPlayerToJob`, `RemovePlayerFromJob`, `SetPlayerPrimaryJob`, `SetJobDuty`, `GetDutyCountJob`), usable items, and client `GetPlayerData`. `@qbx_core/modules/lib.lua` gives the `qbx` helpers and `@qbx_core/modules/playerdata.lua` keeps `QBX.PlayerData`. A player has one job and no gang; offline players, multicharacter (`Login`/`Logout`) and bans are not covered. |
| Custom content (`stream/`) | Partial | `stream/` folders are sent to players and registered with the game. RAGE9 formats load; GTA V formats (`.yft`, `.ydr`, `.ytd`, ...) need converting first. `vehicles.meta` names are read; handling, carcols, carvariations and weapons files are parsed and checked, but not applied to the game yet. |
| MySQL (`oxmysql`, `mysql-async`, `ghmattimysql`) | Partial | `americasm-mysql` runs their APIs and MySQL-dialect SQL on the built-in database, and imports the `.sql` files resources ship. No stored procedures, triggers or views. See [MySQL](#mysql). |

---

## FiveM parity score

The numbers below are measured by a test in CI (`tools/americasm-cli/tests/parity_tests.rs`) and can only go up.

<!-- parity:start (generated by the parity test, do not edit) -->
| Measure | Now | Floor (a test fails below it) |
|---|---|---|
| FiveM's own API names present | 216 of 858 (25.1%) | 216 names that must stay |
| &nbsp;&nbsp;client | 71 of 554 | |
| &nbsp;&nbsp;server | 101 of 207 | |
| &nbsp;&nbsp;shared | 44 of 97 | |
| Game natives called by 41 popular resources, mapped | 56.9% | 56.5% |

Names come from FiveM's public declaration folder at `7ed0acb0`; 31 names tagged for other games and 0 marked "no such system in this game" are left out. "Present" means the name exists in this repository's runtime, resources or SDK; a few are documented stubs.
<!-- parity:end -->

## Popular resources

How many of the natives and globals popular FiveM resources call exist here, measured with `americasm-cli import-fivem <folder> --dry-run --report` (add `--json` for every name). **Mapped** means a global with FiveM behaviour exists on each side the name is called from. **Raw** means the client has a game native of that FiveM name, called by hash; it runs, but its behaviour is not checked against FiveM. **Missing** means nothing of that name exists. A resource can still need features that aren't natives (for example functions passed between resources), so a high score is a good sign, not a promise.

The corpus is pinned to the commits below and kept in `tools/americasm-cli/tests/fixtures/fivem-corpus.json` (names only, no code). A test fails if the mapped share goes down. Refresh it with `tools/compat-corpus.sh`.

Whole corpus (2026-12-17): **56.4% mapped** (1,704 of 3,020 called names), 75.5% with raw natives, 739 missing. The table below is the first run (55.3%); `tools/compat-corpus.sh` refreshes it.

| Repository | Resource | Mapped | Mapped + raw | Missing names |
|---|---|---|---|---|
| AvarianKnight/pma-voice | pma-voice | 88% | 91% | 6 |
| CommunityOx/ox_lib | ox_lib | 35% | 53% | 75 |
| InZidiuZ/LegacyFuel | LegacyFuel | 74% | 81% | 12 |
| Project-Sloth/ps-dispatch | ps-dispatch | 70% | 80% | 12 |
| Qbox-project/qbx_ambulancejob | qbx_ambulancejob | 66% | 90% | 6 |
| Qbox-project/qbx_core | qbx_core | 44% | 56% | 67 |
| Qbox-project/qbx_garages | qbx_garages | 88% | 94% | 2 |
| Qbox-project/qbx_hud | qbx_hud | 56% | 70% | 17 |
| Qbox-project/qbx_police | qbx_police | 48% | 76% | 35 |
| Qbox-project/qbx_smallresources | qbx_smallresources | 38% | 63% | 49 |
| Qbox-project/qbx_spawn | qbx_spawn | 36% | 55% | 16 |
| Qbox-project/qbx_vehiclekeys | qbx_vehiclekeys | 53% | 79% | 14 |
| Qbox-project/qbx_vehicleshop | qbx_vehicleshop | 82% | 94% | 2 |
| esx-framework/esx_core | cron | 100% | 100% | 0 |
| esx-framework/esx_core | es_extended | 54% | 73% | 53 |
| esx-framework/esx_core | esx_chat_theme | 100% | 100% | 0 |
| esx-framework/esx_core | esx_context | 100% | 100% | 0 |
| esx-framework/esx_core | esx_identity | 77% | 88% | 1 |
| esx-framework/esx_core | esx_inventory | 95% | 95% | 1 |
| esx-framework/esx_core | esx_lib | 76% | 76% | 6 |
| esx-framework/esx_core | esx_loadingscreen | 100% | 100% | 0 |
| esx-framework/esx_core | esx_menu_default | 100% | 100% | 0 |
| esx-framework/esx_core | esx_multicharacter | 60% | 84% | 7 |
| esx-framework/esx_core | esx_notify | 100% | 100% | 0 |
| esx-framework/esx_core | esx_progressbar | 75% | 87% | 1 |
| esx-framework/esx_core | esx_skin | 57% | 90% | 2 |
| esx-framework/esx_core | esx_textui | 100% | 100% | 0 |
| esx-framework/esx_core | esx_whitelist | 100% | 100% | 0 |
| esx-framework/esx_core | skinchanger | 51% | 51% | 13 |
| iLLeniumStudios/illenium-appearance | illenium-appearance | 42% | 66% | 40 |
| mkafrin/PolyZone | PolyZone | 74% | 82% | 7 |
| overextended/ox_doorlock | ox_doorlock | 59% | 72% | 15 |
| overextended/ox_fuel | ox_fuel | 76% | 84% | 4 |
| overextended/ox_inventory | ox_inventory | 100% | 100% | 0 |
| overextended/ox_target | ox_target | 85% | 90% | 2 |
| pedr0fontoura/fivem-appearance | fivem-appearance | 100% | 100% | 0 |
| qbcore-framework/qb-ambulancejob | qb-ambulancejob | 57% | 85% | 18 |
| qbcore-framework/qb-banking | qb-banking | 95% | 95% | 1 |
| qbcore-framework/qb-clothing | qb-clothing | 58% | 75% | 18 |
| qbcore-framework/qb-core | qb-core | 41% | 60% | 84 |
| qbcore-framework/qb-garages | qb-garages | 71% | 95% | 2 |
| qbcore-framework/qb-hud | qb-hud | 53% | 68% | 21 |
| qbcore-framework/qb-input | qb-input | 100% | 100% | 0 |
| qbcore-framework/qb-inventory | qb-inventory | 70% | 89% | 6 |
| qbcore-framework/qb-menu | qb-menu | 88% | 88% | 1 |
| qbcore-framework/qb-multicharacter | qb-multicharacter | 53% | 86% | 6 |
| qbcore-framework/qb-policejob | qb-policejob | 47% | 75% | 43 |
| qbcore-framework/qb-smallresources | qb-smallresources | 33% | 61% | 84 |
| qbcore-framework/qb-spawn | qb-spawn | 52% | 95% | 1 |
| qbcore-framework/qb-target | qb-target | 51% | 79% | 9 |
| qbcore-framework/qb-vehiclekeys | qb-vehiclekeys | 69% | 86% | 12 |
| qbcore-framework/qb-vehicleshop | qb-vehicleshop | 78% | 96% | 2 |

---

## Functions across resources

A Lua function can be passed to another resource through an export (as an argument or a result) or a local `TriggerEvent`, also inside a table. An export returns every value to a Lua caller (`local ok, res = exports.ox_inventory:AddItem(...)`), as in FiveM. This is what ox_target and qb-target options (`onSelect`, `canInteract`), ox_inventory hooks and menu actions need.

```lua
-- resource "my-shop": the option functions stay in my-shop
exports.ox_target:addBoxZone({
    coords = vector3(25.7, -1347.3, 29.5), size = vector3(1, 1, 1),
    options = {{
        label = "Open shop",
        canInteract = function(entity, distance) return distance < 2.0 end,
        onSelect = function(data) OpenShop() end,
    }},
})
```

- The function always runs in the resource that made it, with that resource's globals; the receiver gets a callable stand-in. Several return values come back, and functions returned or passed in turn work too.
- A function can call back into a resource that is still running (resource A calls B, B calls A's function).
- When the owning resource stops, calling the function fails with `resource <name> stopped`. Errors name the resource: `function of resource 'my-shop' failed: ...`.
- Functions never go over the network: `TriggerServerEvent`, `TriggerClientEvent`, state bags and callbacks still refuse them, as in FiveM.
- Lua and Node.js share this: a Node resource (listed in `allow_node_resources`) can pass a JavaScript function to a Lua export or event and call a Lua function it is given, as in FiveM. The sandboxed JavaScript subset (`runtime = "js"`) still receives the reference as a table `{ __cfx_functionReference = "..." }` and can't call it.

---

## Manifests

Drop a FiveM-style resource folder into `resources/`. On start the server reads `fxmanifest.lua` (or `__resource.lua`) without running it and writes `resource.toml` next to it. Hand-written `resource.toml` files are never touched.

- Script lists, globs (`client/*.lua`, `**`), `shared_script '@ox_lib/init.lua'`, `dependencies`, `exports`, `server_exports`, `ui_page`, `files`, `loadscreen` and `lua54` are understood.
- `ox_lib` maps to `americasm-lib`, `es_extended`, `qb-core` and `qbx_core` map to the framework bridge.
- Anything the converter cannot carry over is listed as a note with its line number, so you know what to change by hand.

To review the conversion or commit it to version control, run the converter yourself.

```powershell
americasm-cli import-fivem .\resources
```

---

## Making a FiveM script run

1. Put the folder in `resources/` and add it to `enabled_resources` in `server.toml` (or `ensure my-script` in `server.cfg`).
2. Converted resources import `americasm-compat-fivem` automatically, which fills in FiveM-style globals (`Citizen`, `json`, `vector3`, `PlayerPedId`, `GetEntityCoords`, `GetHashKey`, `TaskPlayAnim`, ...). Native AmericasM globals are never replaced.
3. Scripts that use `exports['es_extended']:getSharedObject()` or `exports['qb-core']:GetCoreObject()` get the framework bridge imported automatically. Enable `americasm-compat-framework` in `server.toml`.
4. For a NUI page, add this as the first script on the page:

   ```html
   <script src="https://americasm-nui.local/americasm-compat-fivem/nui/fivem-nui.js"></script>
   ```

5. Run `americasm-cli validate resources` and `americasm-cli test resources/my-script`. Your pages can use their own style. The validator still checks for issues such as inline scripts and connections to other sites.

For a small working example, see the [FiveM-style resource](examples/fivem-style-resource/).

---

## Player looks

RAGE9 dresses player characters from wardrobe slots, not GTA V numbered components, so the clothing natives map onto those slots:

| FiveM call | Changes |
|---|---|
| `SetPlayerModel(player, model)` | The character model. Pass the name (`"mp_m_freemode_01"`) or a `GetHashKey("name")` result. `mp_m_freemode_01` and `mp_f_freemode_01` map to the male and female player bases. A bare GTA V hash number has no RAGE9 model and is ignored with a warning. |
| `SetPedComponentVariation(ped, component, drawable, ...)` | Component 2 hair, 4 pants, 6 shoes, 7 accessories, 11 top. Drawable `d` picks the slot's item `d + 1`. Other components (masks, bags, armour) have no slot and are ignored. |
| `SetPedHeadOverlay(ped, overlay, index, ...)` | Overlay 1 beard, 2 eyebrows; index 255 removes it. |
| `SetPedHairColor(ped, color, ...)` | Hair colour. |

On the server these change the player's saved character, so everyone sees the new look and it is kept after reconnecting. The AmericasM call underneath is `SetPlayerAppearance(src, { model, hair, hairColor, beard, eyebrows, top, pants, shoes, accessories })` if you prefer to use it directly.

From client scripts (clothing menus) the calls change only the local player, are sent to the server as one request, and are applied when the server allows it:

```cfg
set amcompat_client_appearance "auto"   # default: allowed unless the character creator is running
set amcompat_client_appearance "true"   # always allowed
set amcompat_client_appearance "false"  # only server scripts change looks
add_ace group.vip americasm.appearance allow   # these players may always change their own look
```

`auto` keeps roleplay servers (where looks change at clothing and barber shops) as they are, and lets freeroam servers use FiveM clothing menus.

## Blips

Client scripts make blips the FiveM way, and they show on the pause map and the minimap as the game's own blips: `AddBlipForCoord`, `AddBlipForEntity` (player peds and vehicles; it follows them, see [Vehicles in client scripts](#vehicles-in-client-scripts)), `AddBlipForRadius`, `RemoveBlip` (takes the id, as Lua has no references), `DoesBlipExist`, `SetBlipSprite`, `SetBlipColour`, `SetBlipScale`, `SetBlipAlpha`, `SetBlipAsShortRange`, `SetBlipDisplay`, `SetBlipCoords`, `GetBlipCoords`, and the name text command (`BeginTextCommandSetBlipName("STRING")`, `AddTextComponentString` / `AddTextComponentSubstringPlayerName`, `EndTextCommandSetBlipName`).

- **Sprites:** this game names its blip icons with styles (`BLIP_STYLE_*` hashes), not GTA V's numbers. Common FiveM sprite ids map to the closest style: 1 plain, 8 waypoint, 40 safehouse, 50 and 357 garage, 52 shop, 72 car mod, 73 clothes, 75 tattoo, 93 bar, 108 bank, 109 golf, 110 gun shop, 225 car, 280 friend, 315 race, 361 gas station, 446 spray shop. Other ids (police 60, hospital 61, ...) have no known match: they pass through raw and the icon stays as it was. `SetBlipSpriteRaw(blip, "BLIP_STYLE_...")` sets a style directly.
- **Colours:** FiveM colour ids 0 to 85 map to RGB; values above 255 are `0xRRGGBB`.
- **Display:** modes 0 and 1 hide the blip; the other modes show it on both the pause map and the minimap.
- **Short range:** shown within 400 m.
- **Kept only:** `SetBlipRoute`, `SetBlipRouteColour` (no GPS route yet) and `SetBlipCategory`.

## Vehicles in client scripts

Client scripts see the vehicles the server sent, parked ones included, and the vehicles players sit in. A vehicle handle is the vehicle's network id plus `0x100000`, so it never equals a ped handle (a player server id).

- `GetVehiclePedIsIn(ped, last)` (`last` keeps the local player's last vehicle after getting out), `GetVehiclePedIsUsing`, `IsPedInVehicle`, `GetPedInVehicleSeat` (-1 is the driver), `IsVehicleSeatFree`.
- `GetEntityCoords`, `GetEntityHeading`, `GetEntitySpeed` (metres per second; a ped in a vehicle reads the vehicle's speed, on foot 0), `GetEntityModel`, `DoesEntityExist`, `IsEntityAVehicle`, `IsEntityAPed`.
- `NetworkGetNetworkIdFromEntity`, `NetworkGetEntityFromNetworkId`, `NetworkDoesNetworkIdExist`, `VehToNet`, `NetToVeh`, and `GetGamePool("CVehicle")`.
- Under them: `GetPlayerVehicle([player])` (network id and seat, driver 0), `GetVehicleState(netId)` (model, position, heading in radians, speed, occupants by seat) and `GetKnownVehicles()`.

A vehicle's place, speed and seats come from the server; a driver's own report places their car. At most 512 vehicles are listed. The vehicle setters (engine, doors, colours, ...) are not covered.

## Markers

`DrawMarker` works the FiveM way: call it every frame while the marker should show. Each distinct marker (type, position, size, colour) becomes a world marker and disappears about a quarter second after scripts stop drawing it. Cylinders, circles and spheres (types 1, 23, 25 to 28) draw as a ring, or a tall zone ring when the height is 3 m or more; arrows, chevrons, cones and numbers draw as a chevron. Direction, rotation, bobbing and textures are not drawn. A resource shows at most 128 markers at once. For markers that stay put, `RegisterWorldMarker` once is cheaper.

## MySQL

Resources written for `oxmysql`, `mysql-async` or `ghmattimysql` run without changes. The converter sees the dependency, the `@oxmysql/lib/MySQL.lua` line or MySQL calls in the scripts, then loads `@americasm-mysql/lib/MySQL.lua` into the resource and turns on its database access.

**Calls that work:**

- oxmysql style: `MySQL.query`, `single`, `scalar`, `insert`, `update`, `prepare`, `rawExecute`, `transaction`, each with `.await`; `MySQL.ready`.
- mysql-async style: `MySQL.Async.fetchAll`, `fetchScalar`, `fetchSingle`, `insert`, `execute`, `transaction`, `store`, and the same names under `MySQL.Sync`.
- Exports: `exports.oxmysql:query(...)` and the rest of its names (including `execute`, `fetchSync`, `scalar_async`), `exports['mysql-async']:mysql_fetch_all(...)`, `exports.ghmattimysql:execute(...)`.
- Parameters: `?` with a list, or `@name` / `:name` with a table (keys with or without the `@`).

**SQL that works:** MySQL syntax as scripts write it. Backtick names, `INSERT IGNORE`, `REPLACE INTO`, `INSERT ... SET`, `ON DUPLICATE KEY UPDATE` with `VALUES(col)`, `NOW()`, `UNIX_TIMESTAMP()`, `CURDATE()`, `LAST_INSERT_ID()`, `IF()`, `TRUNCATE`, `SELECT ... FOR UPDATE`. `CREATE TABLE` accepts `AUTO_INCREMENT`, `UNSIGNED`, `ENUM`, keys, character sets, comments and table options. `ALTER TABLE` with `ADD COLUMN`, `DROP COLUMN`, `RENAME COLUMN a TO b`, `RENAME TO`, `MODIFY [COLUMN] c <definition>` and `CHANGE [COLUMN] a b <definition>`, plus `CREATE [UNIQUE] INDEX` and `DROP INDEX` (index names are namespaced like tables).

**`MODIFY` and `CHANGE`:** SQLite cannot change a column in place, so the table is rebuilt in one transaction: a new table with the new definition, the rows copied over, the old table replaced, its indexes made again. The column keeps its keys as in MySQL (a primary key or `UNIQUE` stays unless the new definition states it), and an `AUTO_INCREMENT` id keeps numbering rows. If anything fails, nothing changes: for example `NOT NULL` on a column that still holds `NULL`s, a value that breaks a `UNIQUE` key or a foreign key, or a copy that takes longer than the database write limit (a quarter of a second). `FIRST` / `AFTER` are accepted but the column keeps its place. A `MODIFY` or `CHANGE` runs as its own call, not inside `MySQL.transaction`.

**Tables:** every MySQL-style resource shares one set of tables, the way FiveM resources share one MySQL database. They live in the server's SQLite file (`res_mysql__<table>`), next to the server's own data, which they cannot reach.

**`.sql` files:** the converter embeds the `.sql` files a resource ships. On the resource's first start they are imported before `MySQL.ready` callbacks run, and again when a file changes. Imports never drop tables: `DROP TABLE` is left out, `CREATE TABLE` gets `IF NOT EXISTS`, seed rows use `INSERT IGNORE`. phpMyAdmin exports work: their `ALTER TABLE ... ADD PRIMARY KEY` and `MODIFY ... AUTO_INCREMENT` lines are folded into the table. The server console lists what was imported and anything left out.

**Limits:**

- One statement per call, at most 16384 characters after conversion; long `INSERT`s in `.sql` files are split for you.
- One change per `ALTER TABLE`; `ALTER [COLUMN] c SET DEFAULT` / `DROP DEFAULT` is not available (use `MODIFY` with the full definition). Stored procedures, triggers and views are not available. In imported `.sql` files, unique indexes are folded into their `CREATE TABLE` and other indexes are left out (they only change speed); scripts can create them with `CREATE INDEX`.
- Transactions (`MySQL.transaction`, `MySQL.Async.transaction`, `MySQL.Sync.transaction`, `exports.ghmattimysql:transaction`) are all or nothing: every statement is translated and checked before the first one runs, they run as one database transaction, and if any statement fails none of them stay applied and the call gives `false` (the callback gets `false`). Up to 64 statements per transaction, counted as one database call. A malformed list also gives `false`. Table changes inside a transaction roll back too (MySQL would commit them on the spot).
- Values come back as SQLite stores them: `TINYINT(1)` is a number (not `true` / `false`), dates are text.
- At most 8 statements run per server tick per resource; calls from `CreateThread` and callbacks wait for the next tick automatically.

Check it on a server: type `mysqltest` in the server console. It prints `[americasm-mysql] self-test passed (15 checks)`.

---

## Game modes

The server preset decides the starting rules. Set it in `server.toml` (`[world] preset = "..."`) or from the web panel.

| Preset | Use for |
|---|---|
| `freeroam` (default) | Open-world servers: racing, drift, stunts, deathmatch, hangouts. Instant respawn. |
| `rp-starter` | Roleplay: character creator, economy, jobs, downed state before respawn. |
| `blank-sandbox` | Bare world for your own game mode. |
| `custom` | Your own mix from the web panel switches. |

Settings that used to assume roleplay now follow the preset and can be overridden:

- `set amdeath_downed_state "on"` / `"off"` / `"auto"`: the downed (bleed-out) state before respawn. On by default for every preset (rp-starter: /respawn after 120 s, hospital after 300 s; other presets: 10 s and 30 s). `auto` turns it on only for `rp-starter`; `off` respawns at the hospital right after the death.
- `/setdefaultspawn` (admins, needs `command.setdefaultspawn`): stand somewhere and run it to make that the join spawn. `/setdefaultspawn x y z [heading]` sets it by coordinates, `/setdefaultspawn clear` goes back to the default. Or set `amspawn_default "x, y, z, heading"` in `server.cfg`.
- `world_preset` is published as a replicated convar so resources can adapt (`GetConvar("world_preset", "freeroam")`).

---

## Built-in player features

These work on every server and every game mode. Each can be turned off by removing its resource from `enabled_resources`.

| Key | Feature | Resource |
|---|---|---|
| `F7` | Emote wheel (8 emotes, synced to other players) | `americasm-emotes` |
| `F6` | Photo mode: free camera around your character, HUD hidden | built in (`/photo`, F8 `photo`) |
| `T` | Chat | `americasm-chat` |
| `F8` | Console | built in |
| - | First-join welcome card with keys and rules (`/welcome` reopens it) | `americasm-welcome` |

Photo mode keys: `W` `A` `S` `D` move, `Q` / `E` down / up, arrow keys look, `Shift` faster, `Ctrl` slower, `F6` / `Esc` / `Backspace` exit. The camera stays within 30 m of your character. If a server resource maps `F6` (a common job-menu key), that resource keeps the key: use `/photo`, or move photo mode with F8 `bind photo_mode <key>`. Resources get the client event `americasm:photoMode` (`true` / `false`) so they can hide their own HUD.

Welcome card text comes from convars:

```cfg
set amwelcome_title "Night Drift"
set amwelcome_message "Drift events every evening. Ask staff in chat."
set amwelcome_rules "Be respectful|No cheating|English in global chat"
set amwelcome_link "discord.gg/example"
set amwelcome_version "2"   # bump to show the card again to everyone
```

---

## Custom content

Put files in the resource's `stream/` folder, as on FiveM. The server sends them to players (verified by hash), and the client registers them with the game's streamer before they are used.

- **Loads:** RAGE9 formats (`.zft` vehicles and fragments, `.zdr` drawables, `.ztd` texture dictionaries, and the other `.z*` types).
- **Skipped with a warning:** GTA V formats (`.yft`, `.ydr`, `.ytd`, ...). They have to be converted to RAGE9 formats first; the converter is in development.
- A file that replaces one already registered needs a game restart on the player's side.
- `data_file` lines: vehicles named in a `VEHICLE_METADATA_FILE` (`vehicles.meta`) become known to the server. `/veh <model>` spawns them, `exports['americasm-compat-fivem']:GetDataVehicles()` lists them for menus, and `GetDisplayNameFromVehicleModel` returns their `gameName`. `HANDLING_FILE`, `CARCOLS_FILE`, `VEHICLE_VARIATION_FILE` and `WEAPONINFO_FILE` files are parsed (entry names only) and reported by the converter and `americasm-cli doctor` (`1 handling entries parsed (MYCAR); applied: no, ...`), but none are applied in game: this repo has no handling, carcols or weapon-stat natives or loader. The other types (layouts, audio, ...) are listed in the server log as not loaded yet.
- `AddTextEntry` and `GetLabelText` work for labels your scripts add (as in `vehicle_names.lua` files).

Players can check that custom content loading works on their machine with F8 `streamproof`.

---

## ESX and QBCore

`americasm-compat-framework` is an opt-in bridge for scripts written against those frameworks. It covers the player object and the calls scripts use most:

- ESX: `getSharedObject`, `GetPlayerFromId`, `GetExtendedPlayers`, money and accounts, job, inventory items, metadata, `showNotification`, locales (`_U`, `Translate`).
- QBCore: `GetCoreObject`, `Functions.GetPlayer`, `PlayerData`, `Player.Functions` (money, job, duty, items, metadata), notifications, locales.

Player data is stored in the built-in database. Framework add-ons that keep their own tables in MySQL run through `americasm-mysql` (see [MySQL](#mysql)).

The bridge checks itself on start; run `exports["americasm-compat-framework"]:SelfTest()` from a server script to see the result.

---

## Controls

Client scripts read input the FiveM way: `IsControlJustPressed(0, 38)` is E (or LB on a pad), `IsControlPressed(0, 21)` is Shift (or A). The ids and their keys follow FiveM's default bindings; the full list is in [FIVEM_CONTROLS.md](FIVEM_CONTROLS.md). The older `IsControlJustPressed("E")` still works.

- Scripts run 20 times a second. Presses are collected every game frame, so a tap between two script ticks is still seen once by `IsControlJustPressed`, and `IsControlPressed` is true for that tick.
- Input is ignored while chat, the F8 console, a focused NUI or photo mode has it, as in FiveM. A key still held when that closes counts again only after it is let go.
- `DisableControlAction` lasts one script tick: call it every tick, as in FiveM. The control's keys, mouse buttons and pad buttons are hidden from the game too, so `DisableControlAction(0, 24, true)` stops shooting with the left mouse button. Hiding works per key: every game action on that key is blocked, not just the one control. `DisableAllControlActions` hides every key except Esc (disable 200 to hide Esc as well); `EnableControlAction` keeps a control's keys working. Mouse movement (camera look) cannot be hidden.
- Look axes (`GetControlNormal(0, 1)` and `(0, 2)`, the look-only, vehicle gun and camera, script right axis and scaled look ids) read the mouse: its average movement per frame since the last script tick, 40 raw counts a frame reading 1.0, more when it moves faster, right and down positive. Out of its dead zone the right stick reads instead (-1..1). Nothing is counted while the pause menu, map or settings are open. The movement axes (30, 31 and the like) read -1, 0 or 1 from their keys, or the left stick when it is pushed further.
- Controls read FiveM's default keys, not the keys set in the game's own menu.
- `GetFrameTime()` is the time between script ticks (about 0.05 s), which is what scripts that scale their movement per loop need.

---

## Not yet available

- MySQL features beyond the [limits](#mysql) above: stored procedures, triggers, views.
- Applying `data_file` game data to the game (handling, carcols, carvariations, weapons are parsed but not applied; layouts, audio and map data are not read).
- GTA V model formats in `stream/` until the converter ships.
- Remote ped animation from client scripts; clothing on other peds from client scripts.
- Node.js and npm for every resource: server JavaScript runs as a sandboxed subset (`runtime = "js"`) unless the resource is listed in `allow_node_resources` (opt-in Node.js 22+ with npm, see [PATCH_NOTES_3.1.0.md](PATCH_NOTES_3.1.0.md)). Client JavaScript runs in the game's built-in engine, and a resource can mix Lua and JS client scripts. C# server scripts run on .NET 8 when the server allows them: see [CSHARP.md](CSHARP.md).
- GPS routes to blips (`SetBlipRoute` is accepted but draws nothing: no route native is known for this game); blips on objects (`AddBlipForEntity` takes player peds and vehicles).
