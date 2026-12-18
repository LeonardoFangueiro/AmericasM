# Modding and scripting with AmericasM

A resource is a folder under `resources/`. Each one has its own manifest and Lua environment. You can change a script and restart that resource while players stay connected.

- Look up function signatures and examples in the [Lua 5.4 reference](./AMERICASM_LUA_API.md).
- For editor suggestions, add `sdk/` to `Lua.workspace.library` in VS Code or Neovim. The [LuaLS definitions](../sdk/americasm_natives.lua) live there.
- See the [freeroam template](../resources/americasm-freeroam-template/) for a working resource.

---

## 1. Create a manifest

Save the following as `resources/my-gamemode/resource.toml`. Change the file names to match your resource. Paths must stay inside the resource folder. The loader rejects `..`, drive letters, absolute paths and symlinks to external files.

```toml
[resource]
name = "my-gamemode"
version = "0.1.0"
author = "You"
dependencies = ["americasm-freeroam-template"]

[scripts]
shared = ["shared/config.lua"]
server = ["server/main.lua"]    # Runs on the server only
client = ["client/main.lua"]

[nui]
page = "ui/index.html"
files = ["ui/index.html", "ui/style.css", "ui/app.js"]

[stream]
assets = ["stream/custom_car.zft", "stream/custom_car.ztd"]
```

Run these commands in the server console. After editing a file, repeat the last command.
```text
refresh
ensure my-gamemode
restart my-gamemode   # Notify connected players of the changes
```

---

## 2. Run a Lua script

Each resource runs in its own Lua 5.4 VM. These are the defaults in `crates/americasm-script-lua`.
- The sandbox accepts Lua source text. It removes `io`, `package`, `debug`, `dofile`, `loadfile`, `load`, `require`, `collectgarbage`, `os.execute`, `os.remove`, `os.getenv` and `os.exit`. You can still call `os.time()`, `os.clock()`, `os.date()` and `os.difftime()`.
- The default memory limit is 16 MiB per VM. The CPU watchdog warns at 0.5 ms per tick and interrupts a script when it detects that the script has exceeded 2 ms. Lua uses generational garbage collection with a 16 KiB step per tick.
- Use `RegisterNetEvent` and `AddEventHandler` to listen for events. Send events locally with `TriggerEvent`, to the server with `TriggerServerEvent` or to a client with `TriggerClientEvent`.
- One network event carries 900 bytes of encoded arguments (`MAX_EVENT_PAYLOAD_LEN`) and a name of at most 256 bytes. A bigger event, up to 64 KiB, travels in pieces and arrives whole before your handler runs, both ways (`TriggerClientEvent` and `TriggerServerEvent`; both sides must run 4.0, older clients and servers ignore the pieces). Events to the server are paced under the server's event budget (about 12 a second), so a 64 KiB event takes about 6 seconds; keep client-to-server values small when you can. Over 64 KiB the event is refused: on the client F8 prints a `[script]` line with the size and the limit, on the server it is dropped with a warning.
- Keep what a client sends to the server small: under about 16 KiB in total. The server accepts at most 12 events a second from each client (24 at once), so the client sends script events at most 8 a second and queues the rest. A larger value split into parts, as above, still arrives in order, but slowly (1 MiB takes about 3 minutes), and F8 says so. For large data, keep it on the server and let the client send only small requests or changes.
- A server script can cap one event further for each player: `SetNetEventRateLimit('shop:buy', 3, 10000)` lets each player send `shop:buy` at most 3 times in any 10 seconds (count 1 to 1000, window 1 ms to 1 hour). The server limit above applies first. Extra events are dropped before any handler in any resource runs, the player is not kicked, and the server logs it and raises `onNetEventRateLimited(player, eventName)` at most once per window (and at most once a second) for that player and event. If several resources limit the same event, an event must pass all of their limits. A limit ends when the resource that set it stops or restarts; events without a limit behave as before.
- To share a function, register it with `exports("fn", fn)`. Another resource can call it with `exports["other_res"]:fn(...)`.
- For commands and controls, see `RegisterCommand` and `RegisterKeyMapping`. To share values, use `GlobalState.key`, `GetStateBag` or `SetStateBag`. The runtime combines changes each tick and skips unchanged values.
- A replicated State Bag key reaches every client. For data only its player may see (salary, job details), call `SetPlayerStatePrivate(source, "job:salary")` in a server script, then write the key as usual: `SetStateBag("player:" .. source, "job:salary", 1200, true)`. Only that player receives it; server scripts and their State Bag change handlers work as before. Turning it on for a public key removes the value from the other clients, and `SetPlayerStatePrivate(source, "job:salary", false)` sends the current value to everyone. The setting lasts until the player leaves, so set it again on each join. It also works in JavaScript (Node) and C#. `economy:*`, `player:economy:*`, `cash` and `bank` are always private.
- The API reference also covers `GetPlayersCount`, `GetPlayerCoords`, `GetShopZones` and `OnTick`.

### Calling between Lua and JavaScript

On the server, Lua resources and Node.js resources (section 5, JavaScript or TypeScript) share one set of exports and local events. Each resource keeps its own language; only values cross between them.

| From | Call another resource's export | Register an export | Events |
| --- | --- | --- | --- |
| Lua | `exports.res:fn(a, b)` or `exports["res"].fn(a, b)` | `exports("fn", function(a, b) ... end)` | `TriggerEvent` / `AddEventHandler` |
| Node (JS / TS) | `exports.res.fn(a, b)` | `exports("fn", (a, b) => ...)` | `emit` / `on` (or `TriggerEvent` / `AddEventHandler`) |

Lua calls Node exports and Node calls Lua exports the same way it calls any other resource. An event triggered in either language reaches the handlers in both.

How values cross:

- Numbers: integers stay integers and fractions stay floats. JavaScript has one number type, so a whole-number float from Lua (`3.0`) can come back as the integer `3`. Do not send `NaN` or infinities: depending on the path, the call fails or the value arrives as `null`.
- Strings, booleans, arrays and objects cross as they are, nested up to 16 levels. A Lua table with keys `1..n` and nothing else is an array; any other table is an object (number keys become strings).
- `nil`, `null` and `undefined` are all "no value". An argument that is `null` or `undefined` arrives in Lua as `nil` without moving the later arguments. An object field set to `null` or `undefined` disappears, because a Lua table cannot hold `nil`. A `null` inside an array leaves a hole: `[1, null, 3]` is `{1, nil, 3}` in Lua, and that table goes back to JavaScript as the object `{"1": 1, "3": 3}`. A trailing `null` is dropped.
- Functions do not cross between resources. Passing one as an argument or return value fails with `cannot pass Lua function across VM or network boundary`. Return a value or trigger an event instead of passing a callback. Inside one Node resource, its own Lua and JavaScript can still pass functions to each other.
- An export gives its caller one value. A Lua export that returns several values passes only the first to another resource, so return a table instead.

Errors and results:

- An export that fails raises an error in the caller. `pcall` catches it in Lua and `try`/`catch` catches it in Node. The message names the resource and export, then gives the original error, for example `export 'shop:buy' failed: ... Error: out of stock`. Nested calls show each export in the chain.
- A missing export gives `export 'res:fn' not found`, and a resource that is not running gives `export target resource 'res' is not loaded`.
- A call cannot come back into a resource that is still waiting for that call. For example, Lua `a` calls Node `b`, which calls `a` again. That gives a `re-entrant cross-resource export cycle` error.
- A Node export may be `async` or return a Promise. If it settles within 5 ms, the caller gets the value it resolves to, or an error if it rejects. After 5 ms the caller gets `nil`, the export keeps running, and the console names the export once. The server does nothing else while it waits, so anything that answers on a later server tick (the `MySQL` callback forms, a client's reply, an event) never settles in time. The same goes for HTTP, timers and an async export that calls back into its own waiting resource. For such work, trigger an event with the result:

  ```js
  // Node resource "shop": the caller passes an id and gets the result as an event.
  exports('loadItems', async (requestId) => {
    const items = await loadFromDatabase();
    emit('shop:itemsLoaded', requestId, items);
  });
  ```

- Event handlers are not awaited: an `async` handler runs in the background.

---

## 3. Add a WebView2 interface

Put HTML, stylesheets and scripts in the manifest’s `[nui]` file list. The client checks the files against their BLAKE3 hashes and serves them under `https://americasm-nui.local/<resource>/<rel_path>`. The content security policy starts with these directives.

```text
  default-src 'none'; script-src https://americasm-nui.local; style-src https://americasm-nui.local; ...
```

Keep JavaScript in separate files. The policy blocks inline scripts, `onclick=` handlers, `eval()` and external URLs. Display text from other players with `textContent`.

Each resource page runs in its own `<iframe>` with its own origin, `https://<label>.americasm-nui.local`, where the label is the resource name in lower case plus a short hash. A page has its own `localStorage`, IndexedDB and caches, and it cannot read other pages or the host page. Cookies are off. There is no limit on the number of pages: the browser loads them a few at a time and holds messages for a page until it has loaded. Use relative URLs for fonts and other assets.

Page options in `[nui]`:

```toml
[nui]
page = "ui/index.html"
lazy = true                    # load the page the first time it is used, not at resource start
callback_strict_mode = true    # default: only this resource's own page may call its callbacks
```

A lazy page loads when the resource first sends it a message, asks for focus with `SetNuiFocus`, or is reloaded. It also receives the latest broadcast messages it missed. A manifest in the other format can set strict mode with `nui_callback_strict_mode 'true'` or `'false'`.

Call a callback from the page with `fetch(`https://${GetParentResourceName()}/<callback>`, { method: 'POST', body: JSON.stringify(data) })`. The client script registers it with `RegisterNUICallback(name, function(data, cb) ... end)` and must call `cb(reply)`. It may call `cb` later, for example after a server reply. If it never does, the page gets `{}` once `cb` is collected. A callback that does not exist answers 404.

A page may call another resource's callbacks with `https://<other>/<callback>` only if that resource sets `callback_strict_mode = false`. Build that URL in script, as in ``fetch(`https://${other}/<callback>`)``: the file check refuses a literal URL whose host is not the page's own resource. Otherwise the request resolves with a non-ok response, status 403 and an empty body, and the console logs that strict mode blocked it. To share data with other resources while strict mode stays on, use exports, plus a callback of your own that calls the export.

A page can also post `parent.postMessage({ callback, reqId, payload }, "https://americasm-nui.local")` and check `event.source === window.parent` before handling the reply.

WebView2 renders on a separate DirectComposition surface. Under Proton or Wine, the client can draw some interface elements itself if WebView2 is unavailable. Test custom menus on the platform you plan to use.

### Loading screen

The client's own loading screen covers resolving the address, connecting, signing in and downloading the server's resources. After that, while the world loads and the player spawns, a server can show its own page. Name it `loadscreen` in `[nui]` and list it in `files`:

```toml
[capabilities]
nui = true

[nui]
loadscreen = "ui/loading.html"
loadscreen_manual_shutdown = true   # optional: stay up until a client script says so
files = ["ui/loading.html", "ui/loading.css", "ui/loading.js"]
```

Without a server page, the client's plain loading screen stays until the player is in the world. One resource's page shows per server: the first running resource that declares one. `americasm-cli conflicts` reports two.

The page closes about a second after the player is in the world. With `loadscreen_manual_shutdown = true` it stays until a client script calls `ShutdownLoadingScreenNui()`, at most two more minutes, so a spawn or character screen can finish first. If the resource also has a `page`, that page replaces the loading page when it closes.

The page gets the join's progress as `message` events, when it changes and once a second:

```js
window.addEventListener("message", (e) => {
  const d = e.data;
  if (d.type === "americasm:loading") {
    // d.stage: "resources" | "world" | "spawn" | "done"; d.text; d.fraction (0..1);
    // d.elapsed (seconds); d.done
  }
  if (d.eventName === "loadProgress") {
    // d.loadFraction (0..1), the shape many existing loading screens already read
  }
});
```

Client scripts can send the page anything with `SendLoadingScreenMessage(table)` (or a JSON string). It arrives as a `message` event too:

```lua
SendLoadingScreenMessage({ tip = "Press F8 for the console." })
-- americasm-spawnmanager sends this once it has placed the player.
AddEventHandler("cta:client:onPlayerSpawned", function()
    ShutdownLoadingScreenNui()
end)
```

---

## 4. Stream custom content

The client downloads resources over HTTP and stores them by BLAKE3 hash in `data-mp\resource-cache\<blake3>`. The cache drops the least recently used files first. The `high` and `standard` profiles have suggested budgets of 512 MiB and 192 MiB respectively.
- Use game-compatible files for vehicles (`.zft`, `.zvr`), clothing (`.zdd`, `.zmt`, `.zld`), maps (`.zmap`, `.ztyp`, `.zbn`, `.znv`, `.zdr`), textures (`.ztd`, `.ttpf`) and audio (`.awc`, `.rel`, `.oac`). The packager recognizes older formats such as `.yft` and `.ytd`, but the client skips them until you convert them.
- Leave custom shaders and binaries out of the bundle. The loader rejects `.fxc`, `.cso`, `.dxil`, `.hlsl`, `.pso`, `.spv`, `.dll` and `.exe`.

---

## 5. Run server JavaScript on Node (opt-in)

By default, JavaScript resources run in the built-in sandboxed JavaScript runtime. A server owner can instead run a resource's server JavaScript on real Node.js 22 or newer, with npm packages and Node's own modules (`fs`, `http`, `crypto`, `fetch`, and so on).

**Warning:** Node.js is not sandboxed. A Node resource can read and write any file, reach any address and start programs as the server's user. The Lua watchdog cannot stop it. Turn it on only for resources you trust.

Turn it on per resource in `server.toml`:

```toml
[capabilities]
allow_node_resources = ["my-node-mode"]
node_path = ""          # empty = "node" on the PATH
```

List `.js`, `.mjs` or `.cjs` files (or TypeScript, see below) among the server (or shared) scripts. A resource can mix Lua and JavaScript. Both share one set of events, exports and natives:

```toml
[resource]
name = "my-node-mode"
version = "0.1.0"
runtime = "node"        # optional; "js" resources in allow_node_resources run on Node too

[scripts]
server = ["server/main.lua", "server/main.js"]
client = ["client/main.lua"]   # clients run Lua or TypeScript compiled to Lua
```

The script API follows FiveM's server JavaScript:

```js
const { randomUUID } = require('crypto');   // Node modules and npm packages work

onNet('shop:buy', (item) => {
  const player = source;
  console.log(`${GetPlayerName(player)} bought ${item}`);
  emitNet('shop:bought', player, item, randomUUID());
});

on('playerDropped', (reason) => console.log(`left: ${reason}`));
exports('price', (item) => 100);              // Lua: exports['my-node-mode']:price(item)
const balance = exports.bank.balance(1);      // another resource's export
RegisterCommand('hello', (src, args) => emitNet('chat:addMessage', src, { args: ['hi'] }), false);
setTick(async () => { await Wait(1000); });
```

- `on`/`AddEventHandler`, `onNet`/`RegisterNetEvent`, `emit`/`TriggerEvent`, `emitNet`/`TriggerClientEvent`, `exports`, `setTick`/`clearTick`, `Wait`/`Delay` and the global `source` work as in FiveM. Every other server function from the [Lua API](./AMERICASM_LUA_API.md) is a global with the same name (`GetPlayerName`, `DropPlayer`, `PerformHttpRequest`, ...). A Lua function with several results gives an array.
- npm: put a `package.json` in the resource folder. On first start the server runs `npm ci` (or `npm install`) with `--omit=dev` if `node_modules` is missing. `require` resolves from the resource folder.
- Each Node resource runs in its own `node` process, which stops when the resource stops. Files in one resource share one global scope, as in FiveM. `.mjs` files load as ES modules.
- TypeScript: see [TypeScript on Node](#typescript-on-node) below.
- `console.log` writes to the server console with the resource name. Uncaught errors are logged and do not stop the server.
- Calls into the server from a timer, an HTTP reply or a promise are answered on the resource's next tick, so a burst of calls costs one tick. Calls inside an event handler or export are answered at once.
- To use `exports.oxmysql` from JavaScript, add `server = ["@americasm-mysql/lib/MySQL.lua"]` under `[imports]` and `db = true` under `[capabilities]`, then use the callback forms (`exports.oxmysql.query(sql, params, cb)`).
- Only the resource's script files are checked against the manifest's hashes. Node loads the rest (npm packages, files it `require`s) from disk as they are.

### TypeScript on Node

In a resource listed in `allow_node_resources`, `.ts`, `.mts` and `.cts` server scripts run on Node, like `.js`. There is no build step: Node strips the types when the resource loads. Client and shared `.ts` scripts of such a resource still compile to Lua, as described in [TypeScript](#6-typescript).

```toml
[scripts]
server = ["server/main.ts"]
```

```ts
// server/main.ts
import { fee } from './bank';      // or './bank.js' or './bank.ts'
on('shop:buy', (price: number) => console.log(`fee ${fee(price)}`));
```

- A listed `.ts` file without `import` or `export` runs in the resource's shared global scope like a `.js` file. One with `import` or `export` loads as an ES module; the globals (`on`, `emitNet`, `exports`, ...) work there too.
- Imports between TypeScript files may leave out the extension (`./bank`), use the `.js` name `tsc` would emit (`./bank.js`), name the `.ts` file, or name a folder with an `index.ts`.
- Types are replaced with blanks, so an error's file, line and column point into the `.ts` file. A syntax error stops the resource with the file and line, for example `server/main.ts:2`.
- Node does not type check and takes only erasable syntax: no `enum`, `namespace` or constructor parameter properties, and no `.tsx`.
- A listed `.ts` file needs Node 22.13 or newer. `.mts`, `.cts`, `.ts` files with `import` or `export`, `.ts` files you `require` and the import forms above need Node 22.18 or newer. `.d.ts` files in the list are skipped.

---

## 6. TypeScript

Client, server and shared scripts can be TypeScript. List `.ts` (or `.tsx`) files in `resource.toml` where you would list `.lua` files. The server compiles them to Lua when the resource starts, and they run in the same Lua sandbox, with the same functions, events and exports. Nothing needs installing: no Node.js, no npm, no type package, no build step.

```toml
[resource]
name = "shop"

[imports]
shared = ["@americasm-lib/init.lua"]

[scripts]
shared = ["shared/config.ts"]
server = ["server/main.ts", "server/legacy.lua"]   # Lua and TypeScript side by side
client = ["client/main.ts"]

[typescript]            # optional
check = "warn"          # type errors: "warn" (default), "error" (refuse to start) or "off"
strict = true           # TypeScript's strict option (default true)
jsx_factory = "h"       # the function a JSX element in a .tsx script calls
```

```ts
// server/main.ts
import { price } from "./prices";

RegisterNetEvent("shop:buy", (item: string) => {
  const player = source;
  TriggerClientEvent("shop:bought", player, item, price(item));
});

AddEventHandler("playerDropped", (src, reason) => print(`${src} left: ${reason}`));
exports("price", price);                       // Lua: exports.shop:price(item)
const balance = exports.bank.balance(1);       // typed when bank lists it under [exports]
```

**Editors.** When the server starts a resource with TypeScript, it writes the game's types to `.americasm/types/` in the resource and a `tsconfig.json` for each side (`client/`, `server/`, `shared/`, or one at the root when the sides share a folder). Any editor that understands TypeScript then completes every function and event of that side, shows their descriptions and parameters, marks wrong calls, and knows the exports other resources list under `[exports]`. A resource that imports a compatibility resource also gets its functions and the named game natives; one that imports `@americasm-lib` gets `lib`, and a server that imports `@americasm-mysql` gets `MySQL`. A `tsconfig.json` you wrote yourself is never overwritten (ours start with a `// Written by AmericasM` line). Before the first start, `americasm-cli new <name> --template ts` writes the same files, and so does **AmericasM: Set up TypeScript for a resource** in the VS Code extension.

**How it runs.**

- Each listed script becomes one Lua chunk under its own name (players download `client/main.ts`, which holds Lua). Files it imports go inside it; listed scripts of a resource share what they imported, so a module loads once per resource. A client script cannot import a server file (types only, with `import type`, are fine).
- Globals of the resource's other scripts on the same side are known to the type checker, so `shared/config.ts` can declare `const Config` for the others, as in Lua.
- Lines match: a runtime error names the TypeScript file and line, for example `shop/server/main.ts:7`. For an imported file, the server log lists the line where it starts inside the script.
- A syntax error stops the resource and names the file, line and column. Type errors are printed as warnings and the resource starts, unless `check = "error"`.
- Compiled Lua lives in `cache/typescript/` next to the resources folder. Unsigned servers can reuse it and precompile changes during hot reload. With `require_signed_resources`, the server verifies the TypeScript sources and compiles fresh on every start. Console, panel and hot reload restarts of signed TypeScript resources queue compilation in the background. The old version keeps running until the replacement passes validation. A queued reply (HTTP 202 in the panel API) confirms receipt. Check the server log for the result.
- Lua rules apply: numbers are Lua numbers, `undefined` and `null` are `nil` (so an array cannot hold holes), and arrays count from 0 in TypeScript as usual. A function returning several values is typed `LuaMultiReturn<[...]>`; destructure it (`const [ok, x, y] = World3dToScreen2d(...)`). `Promise` and `async`/`await` work; use `Wait` inside `CreateThread` as in Lua.
- `.d.ts` files in the resource are read for types. `.json` files can be imported. Folders with their own `package.json` (a web page's project, say) and `node_modules` are not read.

