# Client console (F8)

Press **F8** in the game to open the client console. Type a command and press Enter. Up and Down
go through the commands you typed before. The mouse wheel and the scroll bar scroll the log.

The menu bar at the top runs the common commands with a click: overlays, leaving the server, quitting,
tools and game commands. A blue square marks an overlay that is on, and `dev` marks an entry that
needs developer mode. **Open log** opens the client log file in Notepad.

Warnings are yellow and errors are red. A line a resource printed starts with the resource in
brackets, for example `[shop] ERROR: attempt to index a nil value`. The level comes
from the word the line opens with, so a script can `print('WARNING: ...')`.

Type `cmdlist` to list every command, the commands resources registered and every variable with
its value. `cmdlist <text>` lists only names that contain the text. `help <command>` explains one
command or variable.

A line that is not a console command goes to the resources and the server as `/<line>`, the same
as typing it in chat. Resources add console commands with `RegisterCommand`; they show in
`cmdlist` under `RESOURCE COMMANDS`.

## Command sequences

Join commands with `;` and pause between them with `wait <ms>` (at most 60000):

```text
netgraph true; wait 2000; cl_drawperf true
```

A `;` inside double quotes does not split the line.

## Developer mode

Some commands are for server developers. Without developer mode they answer
`Access denied: <command> needs developer mode`, and they stay out of `help`, `cmdlist`
and the console menus.

Developer mode is on when either is true:

- the server sets the replicated variable `sv_devMode` to `true`, for example `setr sv_devMode true`
  in `server.cfg` (it ends when you leave that server);
- the game was started with the environment variable `AMERICASM_DEV_MODE=1`.

`devmode` says whether it is on and why.

## Commands

| Command | What it does |
| :--- | :--- |
| `help [command]` | How to use a command or variable. |
| `cmdlist [filter]` | Commands, resource commands and variables. |
| `clear` | Empties the console. |
| `openlog` | Opens the client log in Notepad. |
| `connect <host>` | Joins a server (`host` or `host:port`). |
| `disconnect` | Leaves the server and goes back to the server list. |
| `quit [reason]` | Closes the game, telling the server the reason when you give one. |
| `storymode` | Leaves multiplayer: the game closes and starts again in story mode. |
| `status` | Connection, ping, player id and voice. |
| `say <message>` | Sends a chat message. |
| `set <name> <value>` | Sets a variable for this session. |
| `seta <name> <value>` | Sets a variable and saves it (see Saved settings). |
| `bind` | Lists your console binds. |
| `bind keyboard <key> "<command>"` | Runs a command (or a sequence) when you press the key. |
| `unbind keyboard <key>` | Removes the binds of a key. |
| `rbind <resource> keyboard <key> "<command>"` | Like `bind`, but only while that resource runs. |
| `bind <action> <key>` | Moves a key mapping (chat, scoreboard, push to talk ...) to another key. |
| `binds` | Lists the key mappings and your console binds. |
| `devmode` | Says whether developer mode is on. |
| `strlist [filter]` | Developer. Every streamed asset a resource mounted, and the files the game registered. |
| `strmem [filter]` | Developer. Streamed assets by size, with a total per resource. |
| `nui_devtools [1\|0\|true\|false]` | Developer. Opens the page browser's dev tools (with no argument: on), or closes them. |
| `nui_list` | Every resource page: origin, layer, load stage, load time, messages, callbacks and focus. |
| `nui_stats` | Page counters, the browser's process count, memory and CPU time. |
| `nui_reload <resource>` | Developer. Reloads one resource's page (a lazy page loads now). |
| `devhud [on\|off]` | Position, heading and nearby player counts. |
| `netdump [start\|stop]` | Records anonymised network frames. |
| `capture` | Logs every nearby player and car this client holds. |
| `diag` | Exports a redacted diagnostics report. |
| `photo` | Photo mode. |
| `gadget <rod\|binoculars\|flashlight\|off>` | Holds a gadget. |
| `hudhide <wheel\|off\|id,id,...>`, `hudshow <id\|off>` | Hide or keep game HUD parts. |
| `streamproof [folder]` | Checks custom content mounting. |
| `streamreset` | Forget the current server's saved game-file choice for the next join. Verified servers still skip the prompt. Restart the game to unload files already mounted. |
| `voice_vol <id> <0.0-2.0>`, `voice_mute <id>`, `voice_vad [on\|off]`, `voice_test` | Voice settings. |
| `block`, `unblock`, `blocks` | Player blocking, see [player blocking](PLAYER_BLOCKING.md). |

Bindable keys: `A`-`Z`, `0`-`9`, `F1`-`F12` (not `F8`), `TAB`, `SPACE`, `CAPSLOCK`, `TILDE`,
`INSERT`, `DELETE`, `HOME`, `END`, `PGUP`, `PGDN`, `NUM0`-`NUM9`. Binds run once per key press
while you are in the world with no chat, console or page focused; the game still receives the key.
Binds with Ctrl or Shift held do not run.

## Variables

Type a variable's name to see it, `<name> <value>` to set it for this session. An on/off variable
typed alone switches. Values: `true`/`false`, `1`/`0` or `on`/`off`.

| Variable | Default | What it does |
| :--- | :--- | :--- |
| `cl_drawfps` | `false` | Frame rate on the right of the screen. |
| `cl_drawperf` | `false` | FPS, frame time, ping, packet loss and the game process's CPU use. GPU load is not measured. |
| `netgraph` | `false` | Ping, loss, server tick, and packets and bytes in and out per second. |
| `resmon` | `false` | Developer. The [resource monitor](#resource-monitor). |
| `netEventLog` | `false` | Developer. Logs each script network event: direction (`IN`/`OUT`), name and size. At most 40 lines a second. |
| `netobjviewer` | `false` | Developer. Synced players, vehicles and NPCs, nearest first, with net id, owner and distance. |
| `strdbg` | `false` | Developer. What resource streaming mounted and registered, and each registration in the log. |
| `net_statsFile` | (empty) | Writes the network stats once a second to this CSV in the multiplayer data folder. `net_statsFile off` stops. |

### Resource monitor

`resmon true`, or **Overlays > Resource monitor**, opens a window with one row per client resource:

| Column | Meaning |
| :--- | :--- |
| Resource | The resource's name. |
| CPU msec | Script time per frame, and its recent history as a line. Green is fine, amber is 0.25 ms or more, red is 0.48 ms or more. |
| Time % | The share of a whole frame that time takes. |
| Peak msec | The slowest recent frame. |
| Memory | Lua memory. |
| Streaming | Size of the files it streams to the game, `-` for none. |

With the console open, click a column title to sort, drag the title bar to move the window, scroll
over it for more rows, and use the arrow to fold it or the X to close it. The window stays when the
console closes. `resmon sort cpu|peak|mem|stream|name` and `resmon reset` do the same from the
console.

### Network stats file

The CSV columns are `unix_ms, ping_ms, loss_pct, in_packets_s, out_packets_s, in_bytes_s,
out_bytes_s, fps`. The name must be a plain file name ending in `.csv`.

### Server variables

Variables a server replicates (`setr <name> <value>`) show in `cmdlist` with `(server)` and cannot
be changed in the console. When you leave the server your own value, if any, applies again.
`sv_` variables can only come from a server. The built-in client variables (`cl_drawfps`,
`netgraph`, `net_statsFile` and the other overlays) stay yours: a server cannot set them.

## Saved settings

`seta`, `bind`, `unbind` and `rbind` save to `console.cfg` in the multiplayer data folder
(`%LOCALAPPDATA%\AmericasM\data-mp\console.cfg` by default). It is read when the game starts:

```text
seta cl_drawfps "true"
bind keyboard F5 "netgraph true; wait 500; cl_drawperf true"
rbind shop keyboard G "/shop"
```

## Not available yet

- `str_maxVehicleTextureRes`: the client has no hook into the game's texture streaming that could
  cap vehicle texture size.
- Voice, audio and camera variables, and the developer GUI (`devgui_cmd`, `devgui_convar`).
