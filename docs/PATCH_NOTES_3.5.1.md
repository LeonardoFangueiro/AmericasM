# AmericasM 3.5.1

## Players

- **In-game menus.** Servers with many resources that have their own screen (NUI page) no longer stop loading them after 64. Each page now runs on its own, so one resource's page cannot read another's, and pages that are not used yet wait until they are needed.

## Server owners

- **NUI pages.** There is no default limit on resource pages any more. A server can still set one with `setr nui_max_frames <1-256>`. A resource over that limit shows a warning in F8.
- **F8 commands.** `nui_list` lists every page with its load state, `nui_stats` shows page and browser counters, and `nui_reload <resource>` reloads one page. `nui_devtools` opens the page browser's developer tools in developer mode.

## Resource developers

- **NUI pages.** Each page runs on its own origin, so `localStorage`, IndexedDB and caches belong to that resource only. Set `[nui] lazy = true` to load a page on first use (a message, `SetNuiFocus` or a reload); it then receives the latest broadcasts it missed.
- **NUI callbacks.** A page may only call its own resource's callbacks unless that resource sets `[nui] callback_strict_mode = false` (or `nui_callback_strict_mode 'no'` in `fxmanifest.lua`). Calls to another resource get HTTP 403, and calls to a stopped resource or a missing callback get 404. A Lua handler may now call `cb` after it returns, for example after a server reply.
- **Focus.** Each `SetNuiFocus` call stacks: releasing focus, stopping a resource or hiding its page gives input back to the page below.
- **DUI.** `SendDuiMouseMove`, `SendDuiMouseDown`, `SendDuiMouseUp` and `SendDuiMouseWheel` send mouse input to a DUI page, and `DrawSpritePoly` draws a DUI on a quad in the world.
- **API reference.** Examples for `DrawSprite` and `SetDrawOrigin` no longer pass extra arguments, and `InvokeNativeFloat`, `InvokeNativeBool`, `InvokeNativeVector` and `InvokeNativeString` list the native's arguments. `AddBlipForCoord` lists its sprite and colour arguments, and `PointerValueFloat`, `PointerValueVector` and the `onNetEventRateLimited` event are documented.
- **API as JSON.** `sdk.json` has a new `types` section that lists the fields of the tables that functions return or take and that events pass (for example `explosionEvent`, `weaponDamageEvent`, `GetVehicleState` and `GetShopZones`); parameters and return values point to them with `typeRef`. Every function, native and resource export now has `returnValues` (a name, type and description for each value, empty when nothing is returned), export parameters are objects under `parameters`, parameters say whether they are `optional`, `PerformHttpRequest` lists its two call forms under `overloads`, functions list their `aliases`, and natives list their placeholder parameters (`p0`) and whether a function of the same name replaces them. Existing fields are unchanged (`schemaVersion` 1, new `schemaRevision` 2). The published file is minified; https://americasm.tech/api/v1/sdk-core.json has everything except the natives, and https://americasm.tech/api/v1/sdk-natives.json has only the natives.
