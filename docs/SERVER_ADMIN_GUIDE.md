# AmericasM server administration

You can host AmericasM on Windows, Linux or macOS. The server runs without a local copy of the game. A startup preset selects the resources to load. A capacity profile sets the initial number of player slots.

## Quick start (3 steps)

Get a working server running in under 2 minutes:

### 1. Put the server files in a new folder

Place `americasm-server.exe` (or `americasm-server` on Linux/macOS) and the bundled `resources/` folder into an empty server directory.

If you want to start from a specific starter template before first launch, run `americasm-cli init`:

```powershell
# Freeroam starter
.\americasm-cli.exe init --template freeroam .

# Full ASX roleplay starter (copies templates/asx-rp-starter/)
.\americasm-cli.exe init --template roleplay .
```

### 2. Start the server

Open PowerShell (or a terminal) in your server folder and run the server:

```powershell
.\americasm-server.exe
```

On first launch with no config file, the server writes a commented default `server.cfg` (`AmericasM 3.0 Official Server`, safe defaults and the bundled resources), generates `admin_token.txt` (keep this file private), prints the join address and listening UDP port, and stays running. `server.example.cfg` in the repository is the same file. A folder that already has a `server.toml` keeps using it, see [The config file](#the-config-file).

On Linux or macOS, build from the repository root with Rust 1.89 or later and run from the same directory so it finds `resources/`:

```sh
cargo build --locked --release -p americasm-server
./target/release/americasm-server
```

To run the standalone staff panel on Linux or macOS, create a private token file with `openssl rand -hex 32 > admin_token.txt && chmod 600 admin_token.txt` and start `./target/release/americasm-webpanel --api-token-file admin_token.txt` (the server reads the same file with `--admin-api-token-file admin_token.txt`).

### 3. Check your setup and connect

Run `americasm-cli doctor` to verify your UDP port is free, `resources/` is present, every listed resource validates, any configured database is reachable, and your Windows Firewall rule is ready:

```powershell
.\americasm-cli.exe doctor .
```

Then connect to `127.0.0.1:30120` locally (or your server IP and port for remote players). If anything is misconfigured on startup (busy port, bad TOML line, unknown key, missing resource, or unreachable database), the server exits with a plain-English error and the exact fix. A bad `server.cfg` line only gives a warning with the file, line and fix, and the server starts; an invalid `sv_database_url` is the exception and stops startup.

### Starter presets & changing modes

- **`freeroam`** (`americasm-cli init --template freeroam` or `americasm-server --init --non-interactive --preset freeroam`) includes the F2 menu, chat, voice, map markers, and temporary vehicles (`/veh sultan`, `/dv`).
- **`roleplay`** (`americasm-cli init --template roleplay`) copies the ready-made ASX roleplay starter (`templates/asx-rp-starter/`) with characters, inventory, shops, banking, garages, housing, and jobs.
- **`rp-starter`** (`americasm-server --init --non-interactive --preset rp-starter`) starts the built-in AmericasM roleplay scripts (character creator, Job Center, shops, inventory, garage, economy).
- **`blank-sandbox`** (`americasm-server --init --non-interactive --preset blank-sandbox`) starts no resources (`enabled_resources = []`) while keeping core networking and identities active.

To change built-in modes later from the panel, open World & Presets and choose **Save for next start** twice (or edit the config file directly and restart). **Apply live controls** updates world settings for connected players without rewriting the file.

### The config file

Without `--config`, the server reads `server.toml` when the folder has one and `server.cfg` otherwise, and logs which one it uses. When both are present, `server.toml` wins and the server warns that `server.cfg` is ignored. `--config <file>` picks one; a missing `server.cfg` or `server.toml` named there is created with the defaults.

`server.cfg` holds one command per line, read from top to bottom. A later line wins over an earlier one.

- Every `server.toml` setting is a line `<setting> <value>`, and `sv_<setting>` works too: `max_players 48`, `sv_enable_pvp false`, `weather RAIN`. `sv_hostname`, `sv_maxclients` and `endpoint_add_udp` are the same as `name`, `max_players` and `bind`. A setting from a section with its own keys is written `<section>.<key>`: `loading_screen.title "Welcome"`, `characters.locked_groups "police, gangs"`, `scripting.watchdog_hard_us 5000`, `story.disable_focus_mode true`, `shop_zones.my_barber "barber | Cut | 1, 2, 3 | 8"`. A list setting takes its items separated by commas: `sv_tags "rp, drift"`.
- `ensure <resource>` (or `start`, `restart`) starts a resource and `stop <resource>` takes it out of the list again. `ensure [folder]` starts every resource inside `resources/[folder]`, including nested `[folders]`.
- `set`, `setr` and `sets <name> <value>` store a server-only, replicated and server-info convar. `setr` values reach every player and `sets` values are published in the server list, so the server warns when either is used for a name that looks like a secret (password, token, key, database or webhook). Use `set` for those.
- Any other `name value` line stores the convar `name`, as `set` does. When the name is a near miss of a setting (`sv_maxclient`), the server warns and suggests the setting.
- `exec <file.cfg>` reads another cfg in place (only `.cfg` files), relative to the folder of `server.cfg`. A file that is already being read is skipped.
- `add_ace`, `remove_ace`, `add_principal`, `remove_principal`, `add_admin cta:<id>` and `add_whitelist cta:<id>` manage permissions, admins and the whitelist.
- Comments start with `#`, or with `//` at the start of a word, so `https://...` is a value. Put values with spaces, `#` or `//` in double quotes.

A bad value or malformed line gives a startup warning such as `server.cfg line 7: invalid value for 'sv_maxclients' (expected a whole number); line ignored. Fix: Set 'sv_maxclients' to a whole number (for example: max_players 64)`. The default stays in place and the server starts. Warnings never print the value, so passwords, tokens and database addresses stay out of the log.

The server console, RCON and the web panel console take the same `start`, `stop`, `restart`, `ensure` (also `[folder]`), `refresh`, `set`, `setr`, `sets`, `exec`, `add_ace`, `remove_ace`, `add_principal` and `remove_principal` commands, with the same quoting and comments. `exec` there runs the commands of a cfg file while the server runs. It reads only `.cfg` files inside the server folder, reports a line it does not know by its number without showing the text, never runs a bare `stop` (which would shut the server down), and reports server settings such as `sv_maxclients`, which apply at the next start.

`americasm-server --init`, the web panel setup page, starters, recipes and the hot reload switch all save into `server.cfg` in place: comments, order, line endings and every other line stay, and the file is replaced atomically. Starters and recipes rewrite the `ensure` lines, so they refuse a `server.cfg` that lists resources through `exec`, `stop` or `ensure [folder]`.

## 1. Capacity profiles

| Profile (`--profile` or `sv_profile`) | Default slots | Suggested file budget | Ambient characters |
|---|---|---|---|
| `high` (default) | 64 | 512 MiB | On (`server_controls_population = false`) |
| `standard` | 32 | 192 MiB | On (`server_controls_population = false`) |

Set `--max-players` or `sv_maxclients` to change the slot count, up to 1,024. The server groups players in 128 m cells and sends more frequent updates for nearby players. The slot limit is a configuration setting. Test your own scripts and hardware before opening a large server.

```powershell
# Start a server with the high profile
.\americasm-server.exe `
  --profile high `
  --bind 0.0.0.0:30120 `
  --name "Harbor City Freeroam" `
  --asset-http-bind 0.0.0.0:30122
```

The server reads `server.cfg` or `server.toml`. This example uses the `server.cfg` format.

```cfg
sv_hostname "Harbor City RP"
sv_profile high
sv_maxclients 64
sv_bind 0.0.0.0:30120
sv_asset_http_bind 0.0.0.0:30122
sv_masterlist http://127.0.0.1:30130
sv_tags "rp,high,harbor"
sv_disable_sp_economy true
rcon_bind 127.0.0.1:30121
admin_api_bind 127.0.0.1:30123
add_admin cta:0123456789abcdef0123456789abcdef
sv_allow_loopback_admin false
ensure americasm-freeroam-template
setr map "Harbor City"
# Police scanner and dispatch chatter for players (off unless you turn it on)
setr police_chatter false
# Vehicle fires on remote copies and seconds until a burning vehicle is wrecked
setr vehicle_fire_copies true
set vehicle_burn_seconds 5
# Show nearby players a short-lived marker for thrown or fired items (default on)
setr sync_projectiles true
# Car radio sync for players (on by default)
setr vehicle_radio true
# Optional limit on resource NUI pages per player (1-256). Without it there is no limit.
# setr nui_max_frames 64
```

Set `vehicle_fire_copies` to `false` with `setr` to skip fire calls on remote copies.
The driver still reports fires and the server still tracks wrecks. The burn time
accepts positive whole seconds and defaults to 5. Changes apply to new fires only.

Set `setr sync_projectiles false` to stop relaying and displaying these markers.
Each client shows at most 32 at once. The markers have no collision or damage and
do not load models supplied by other players. Exact model matching is unverified.

### UDP buffers on Linux

The game socket is created with the kernel's default buffer sizes. On most distributions that
is 212992 bytes, which holds roughly 220 small datagrams. A busy server receives that many in a few
tens of milliseconds, so one slow tick drops packets and players see stutter. Raise the
defaults before a server fills up. These are the values `tools/loadtest/vps/setup.sh` uses,
and they apply to every UDP socket on the host:

```sh
sudo tee /etc/sysctl.d/90-americasm.conf >/dev/null <<'SYS'
net.core.rmem_default = 8388608
net.core.wmem_default = 8388608
net.core.rmem_max = 67108864
net.core.wmem_max = 67108864
SYS
sudo sysctl --system
```

Restart the server afterwards: a socket keeps the size it was created with.
`ss -lunm | grep -A1 ':30120'` shows the socket's buffers (`rb` receive, `tb` send), and
`nstat -az UdpRcvbufErrors` counts the datagrams the kernel dropped because a buffer was full.

---

## 2. Connections and player identity

- After the LMP2 handshake, the client and server use separate encryption keys for each direction. The protocol uses X25519 for key exchange and ChaCha20-Poly1305 for traffic.
- The client creates an Ed25519 key pair in `data-mp\identity.key`. The public key determines the player ID, written as `cta:` followed by 32 hexadecimal characters. Players can use Quick Play to back up this identity.
- Use `ban <id> [reason]`, `unban <cta_id|ip>` and `bans` to manage bans. A ban can apply to a player ID, an IP address or both. You can set an expiry time.
- The server limits connection attempts by IP and tracks how often each client sends events, chat messages and voice data. It also checks player movement against the world bounds.

---

## 3. Characters and appearance changes

- On a roleplay server, the initial `CharacterCreateRequest` sets the character’s name and base model (`ped_model`). The client can’t change those fields through `LocalState`, `SetModel` or a direct write to `character:appearance`.
- The server checks the player’s current position before accepting a `ShopAppearanceRequest`. The player must have a synchronized position (`has_state == true`) inside a registered `ShopZone`.
  - `downtown_clothing_1` (`[-5333, 3481, 66.8]`, r = 12 m), `midtown_clothing_1` (`[125, -220, 54]`, r = 15 m), and `westside_clothing_1` (`[-1190, -770, 17]`, r = 15 m): **Clothing only**
  - `harbor_barber_1` (`[-5361, 3451, 66.5]`, r = 12 m), `midtown_barber_1` (`[-815, -184, 37.5]`, r = 12 m), and `westside_barber_1` (`[136, -1708, 29.3]`, r = 12 m): **Hair & beard only**

### The connect page

Open `http://<your server>:30120` (your game port) in a browser and the server answers with a card: name, description, player count and a **Connect** button. The page also opens `americasm://connect/<address>` by itself, so the browser asks right away whether to open AmericasM. Browsers allow that once per tab; after a reload, use the button. Share the address anywhere you would post a join link.

- The card uses `name`, `icon_url`, `banner_url` and `description` from `server.toml`.
- Allow **TCP** on the game port in your firewall as well as UDP. If another program already uses that TCP port, the server logs a warning and starts anyway. The page is also on the asset port (`30122`).
- Anyone who can open the address sees the name and player count, also on a private server. Turn the page off with `connect_page = false` (`sv_connect_page false` in `server.cfg`). It is off too when `asset_http_bind` is off.
- The page is plain HTTP. Behind a reverse proxy, keep the `Host` header: the link uses that host with the game port, so the name must also reach the server over UDP.

### Web API for server lists

The same two ports (the game port over TCP, and the asset port) answer three `GET` requests with JSON, for server lists, status bots and dashboards:

| Path | What it holds |
| --- | --- |
| `/info.json` | `server` (AmericasM and its version), `resources` (running resources), `vars` (public settings), `icon` (the server icon as Base64, when set) and `version` (a number that changes whenever the rest changes) |
| `/players.json` | One entry per connected player: `id` (server id), `name`, `ping` |
| `/dynamic.json` | `hostname`, `clients`, `sv_maxclients`, `gametype`, `mapname` and `iv` (icon version, `"0"` without an icon) |

Secure by default:

- `vars` holds only the values you marked public with `sets` (`[server_info_convars]` in `server.toml`, `SetConvarServerInfo` in scripts), plus `sync_mode` (your `onesync_population_mode`) and `enforced_game_build` (your `allowed_client_builds`, when set). `set` and `setr` values are never listed. A public name that still looks private (it contains `password`, `token`, `key`, `secret`, `database`, `webhook`, `auth`, `license` and the like) is left out anyway, and so is a URL with a user name or password in it.
- `/players.json` shows only how many players are online: each entry has `id` 0, an empty name and `ping` 0. Set `webapi_players_token` to a random string of 16 characters or more, and a request that sends it in the `X-Players-Token` header gets each player's id, name and ping. Without a token, or with a shorter one (ignored with a warning at startup), nobody gets more than the count. A token in the URL counts for nothing. After 5 wrong tokens in a minute, an address gets `429` for the rest of that minute.
- No answer holds a player's IP address or identifiers, a password, a token or a database setting, also with `script_player_ips = true`.
- Each address may send 20 requests at once, then 2 a second, on top of the asset port's own limit; above that it gets `429`. Answers are not cached by browsers (`Cache-Control: no-store`). Websites on other domains can read the public answers, but not the one the token opens.
- `server_icon` points to a PNG file of 64 KiB at most (96×96 works best); a relative path is next to your `server.toml`. A missing or non-PNG file is left out with a warning.

| `server.toml` | `server.cfg` | Default |
| --- | --- | --- |
| `webapi_info = false` | `webapi_info false` | on |
| `webapi_players = false` | `webapi_players false` | on |
| `webapi_dynamic = false` | `webapi_dynamic false` | on |
| `webapi_players_token = "<random>"` | `webapi_players_token <random>` | none |
| `server_icon = "icon.png"` | `server_icon icon.png` | none |

`server.cfg` also takes the `sv_` names (`sv_webapi_info false` and so on). In `server.cfg`, set the token with its own line as shown, not with `set`, `sets` or `setr`: those would make it a ConVar that scripts could read. A switched-off path answers `404`. The game port keeps its TCP listener while the connect page or any of the three is on, and closes it when all four are off.

### Your server's look

Every in-game UI follows four replicated ConVars. Set them in `server.cfg` or type them in the server console; players see the change within a second, without reconnecting. A missing or invalid value keeps the AmericasM default.

```cfg
setr ui_brand "#C0392B"              # accent colour: buttons, highlights, the talking dot
setr ui_radius 8                     # corner radius in px at 1080p, 0 to 24 (default 14)
setr ui_font "Segoe UI"              # font for the web UIs, if players have it installed
setr ui_hide "core:scoreboard,core:voice"  # HUD widgets hidden for everyone
```

`ui_hide` accepts `core:voice`, `core:health_armor`, `core:chat`, `core:scoreboard` and `core:weapon_ammo`. Players can still move and resize the rest with the HUD editor (F12). The overlay keeps its built-in font.

---

## 4. Economy, admin commands and audit history

With `disable_sp_economy = true`, the server tracks accounts by `cta:` ID. Review staff actions in `admin_audit.jsonl`. The commands below work in the server console and over authenticated RCON.

| Command | Effect |
|---|---|
| `status` / `players` / `bans` | Show server status, connected players or bans |
| `say <msg>` / `announce <msg>` | Server chat or global announcement banner |
| `kick <id>` / `ban <id> [reason]` / `unban <cta\|ip>` | Disconnect a player or manage bans |
| `sv_whitelist [true\|false]` | Turn whitelist-only access on or off while the server runs, or print it with no argument. See below |
| `mute <id>` / `unmute <id>` | Server-authoritative voice mute |
| `tp <id> <x> <y> <z>` / `bring <id> [dest]` | Teleport (auto-grants 5 s anticheat grace) |
| `freeze <id> <on\|off>` / `spectate <admin_id> <target\|off>` | Replicated State Bag admin controls |
| `givecash <id> <amount>` / `giveweapon <id> <hash>` | Authoritative economy & loadout grants |
| `start` / `stop` / `restart` / `ensure <res>`, `refresh`, `resources` | Manage resources while players stay connected |
| `bot add [mirror\|orbit\|crowd]` / `bot stress <n>` / `bot clear` | Solo & 64/128-player stress-test bots |

### Weapons on the ground

A player drops the weapon in their hand with the drop key (G by default, they can rebind it). Everyone nearby sees it lying there with a small name tag, and the first player to press E within 1.5 m gets it. The server decides who that is, so two players pressing at once never both get the gun. Pickups work on foot only.

Two settings in the `[world]` section of `server.toml` control it:

```toml
drop_weapon_on_death = false     # true: a player who dies drops the weapon they were holding
weapon_drop_expiry_secs = 300    # how long an unclaimed weapon stays on the ground (at least 5)
```

With `disable_sp_economy = true` a dropped weapon leaves the player's saved loadout and goes to whoever picks it up. If the server cannot save that, the weapon stays on the ground and the player sees a short notice. Scripts can veto a drop or a pickup with `OnWeaponDrop` and `OnWeaponPickup`, and hear about finished ones with `weaponDropped` and `weaponPickedUp`.

### Dents and broken props

Players see dents on each other's cars, and map props another player broke (fences, lamp posts). A broken prop stays broken for everyone in that routing bucket, also for players who join later, until the last player leaves the bucket. Nothing a player does repairs it. To switch one of them off, list it in `server.cfg`:

```
set sync_disabled_facets "veh.deform world.prop"
```

### Story and singleplayer switches

The `[story]` section of `server.toml` decides which of the game's story and singleplayer features players get. Every player on the server gets the same set, whatever their own `multiplayer.ini` says, and a change made from the admin panel or API reaches players already in the game. Leave a switch out to keep its default.

| Switch | Default | What it does |
|---|---|---|
| `disable_highlight_mode` | `false` | `true` hides highlight mode (both sticks: loot and doors glow) |
| `disable_alarm_highlight` | `false` | `true` hides the red glow on alarmed doors in highlight mode |
| `disable_focus_mode` | `false` | `true` hides focus mode. Focus mode never slows time in multiplayer |
| `disable_native_weapon_wheel` | `false` | `true` hides the game's weapon and gear wheel so your own script can use the key |
| `disable_native_radio_panel` | `false` | `true` hides the game's radio panel in cars (stations, lights, trunk, locks) |
| `disable_native_phone` | `false` | `true` hides the game's phone |
| `disable_open_interiors` | `false` | `true` keeps story-locked interiors and doors (motel rooms and the like) locked |
| `disable_cutscenes`, `disable_character_switch`, `disable_story_phone_sms`, `disable_sp_story_hud` and the rest | see the panel | The panel's world policy lists all 27 |

A typo or a value other than `true` or `false` stops the server at start with the line to fix.

Scripts read any switch with `GetStorySwitch("name")`, which returns `true`, `false`, or `nil` for a name that isn't a switch. A replacement weapon wheel, for example, shows itself when `GetStorySwitch("disable_native_weapon_wheel")` is `true`. Hiding a game system keeps its key free for scripts: they still see the key press, the game doesn't.

The game's own systems are on in multiplayer unless a switch hides them: highlight and focus mode, the weapon wheel, the phone, and in a car the radio wheel with its vehicle entries. The game's main story script runs to drive them, while the story itself (intro, missions, cutscenes, phone calls) stays off: the client drops that script's own scenes and its changes to the player's position and to the game's clock, speed and weather, and the player arrives on the server's spawn. Time always runs at normal speed, also while an ability is in use.

---

### Whitelist switch (`sv_whitelist`)

`sv_whitelist true` means only whitelisted identities may join, and the server is marked "Whitelist" on americasm.tech. `sv_whitelist false` lets anyone join. Add identities with `whitelist add <cta:id>`.

- In `server.cfg`, write `sv_whitelist true` (or `set sv_whitelist true`). The older name `sv_whitelist_only` still works. In `server.toml`, the key is `whitelist_enabled` in `[visibility]`.
- While the server runs, type `sv_whitelist true|false` (or `set sv_whitelist ...`) in the server console, over RCON or in the admin console of the web panel. The next connection attempt uses the new value. `sv_whitelist` with no argument prints the current value.
- Turning the whitelist on never kicks players who are already in the server. It only affects new joins.
- The change is saved to `whitelist_enabled` in `server.toml`, or to the `sv_whitelist` line in `server.cfg`, so a restart keeps it.
- The server sends its masterlist status at once (at most one extra update every 2 seconds), so americasm.tech shows the change within seconds instead of after the next 30-second update.

## 5. RCON, the server directory and the admin API

- RCON uses `rcon_bind` (default `127.0.0.1:30121`). Set a private `rcon_password` to enable it. The client authenticates with a BLAKE3 challenge and response.
- The admin API uses `admin_api_bind` (default `127.0.0.1:30123`). Configure an admin token and send it in the `Authorization: Bearer <token>` header. Common routes include the following.
  - `GET /v1/status`, `GET /v1/players`, `GET /v1/resources`
  - `POST /v1/kick` (`{"player_id":1,"reason":"..."}`), `POST /v1/ban`, `POST /v1/resource/restart` (`{"resource":"..."}`)
- A server configured with `sv_masterlist` sends periodic status updates signed with its Ed25519 identity.

### Server list page and privacy

A listed server sends a signed heartbeat every 30 seconds. After the first accepted heartbeat it also sends the list of every resource (started and stopped) and one entry per connected player. Player names are not sent unless you turn them on with `sv_privacy_player false`. It sends this list again within a few seconds when a resource starts or stops or a player joins or leaves, and at least once a minute. Resources are always published.

| Setting (`server.cfg`, or the same key in `server.toml`) | Default | Effect |
|---|---|---|
| `sv_icon_url` | none | Square picture on the server list. Recommended 256×256 PNG, JPG or WebP. |
| `sv_banner_url` | none | Wide banner on the server page. Recommended 1600×400 JPG or WebP. |
| `sv_description` | none | Plain text, up to 500 characters. |
| `sv_website` | none | An `https://` website. |
| `sv_discord` | none | An `https://discord.gg/<code>` invite. |
| `sv_privacy` | `true` | Public listings show the join link printed in the console. Set `sv_privacy = false` to publish the IP address and port. |
| `sv_privacy_player` | not set (names stay private) | `false` publishes the real player names on the website and API. Not set or `true`, the server only sends `Player` once per connected player, so names never leave it. The player count stays accurate. |
| `sv_privacy_join_epoch` | `0` | Raise it to get a new join link. The old link stops working. |
| `sets locale` (`locale` under `[server_info_convars]` in `server.toml`) | not set (International) | The server's one language, as a BCP 47 tag such as `pt-BR`, `en` or `pl-PL`. The server list shows its flag and lets players filter by language. A list such as `pt-BR,en-US`, or anything else that is not one tag, makes the server International, and the console warns at startup. |

Links must be public `https://` addresses: no IP addresses in private ranges, no `localhost`, no spaces or quotes. Icon and banner links can be at most 256 characters. The server logs a warning and leaves out any link that breaks these rules. Host the pictures where anyone can load them without signing in.

```cfg
sv_icon_url "https://cdn.example.com/myserver/icon.png"
sv_banner_url "https://cdn.example.com/myserver/banner.jpg"
sv_description "Serious RP, custom jobs and cars."
sv_discord "https://discord.gg/example"
sv_privacy true
sets locale "pt-BR"
```

`sv_privacy` hides the address from casual scraping only. The join page obtains it from `POST /v1/join/<id>/connect` and players connect directly. Existing configurations with an explicit `false` still publish the address.

If the server is running but the list shows it offline, check the console for the masterlist's answer:

- `endpoint_ip_mismatch`: the advertised address is not the one the heartbeat comes from. The server sends the heartbeat over IPv4 when `public_endpoint` is an IPv4 address. Check that `public_endpoint` is this machine's public address, or leave it out.
- `heartbeat timestamp outside allowed skew window`: the server clock is more than 5 minutes off. Turn on time sync (NTP).

## 6. Signed resources

Set `require_signed_resources = true` and list trusted keys in `resource_signing_pubkeys` (under `[resources]` in `server.toml`) to refuse any resource that is not signed by one of them. The signature covers every file in the resource folder, so an edited script is refused too.

```powershell
americasm-sign keygen --out resource-signing.key        # once; keep the key file private
americasm-cli sign-resource resources\my-script --key resource-signing.key
```

`sign-resource` writes `resource.toml.sig.json` next to `resource.toml` and prints the `public_key_hex` to add to `resource_signing_pubkeys`. Sign again after every change. With signing on, the bundled `americasm-*` resources need a signature as well.

### Script cameras

Script cameras are on by default. Add `setr script_cameras false` to `server.cfg`
to disable them for all clients. Use `setr script_cameras true` to enable them again.

Client resources can request `CreateCamera(0x019286A9, false)` on a game script
tick. Check for a positive handle before positioning or activating the camera.
Only the resource that created it may control it. Other camera types return zero.
The host game script can end before the resource does, so a saved handle can expire.

After activating the camera, call `RenderScriptCams(true, false, 0, true, false, 0)`.
The six arguments control rendering and do not include a camera handle. When the
menu closes, call `RenderScriptCams(false, false, 0, true, false, 0)` and
`DestroyCam(camera, false)`. Stopping the resource also schedules cleanup.

### Player identifiers in scripts

`GetPlayerIdentifiers(source)` lists a player's `cta:<hex>` identity first, then any verified `discord:`/`steam:`/`github:`/`sso:` tokens. Set `script_player_ips = true` in `server.toml` to add `ip:<address>` as well. It is off by default, so scripts never see player addresses unless you turn it on. `GetPlayerIdentifierByType(source, "discord")`, `GetNumPlayerIdentifiers(source)` and `GetPlayerIdentifier(source, index)` (from 0) read the same list.

Set `[scripting] watchdog_hard_us` in `server.toml` (default `2000`, valid range `2000..=20000` microseconds) to adjust the per-call Lua CPU watchdog hard abort budget; a resource is quarantined only after 3 trips within 60 s.

## 7. Discord and other webhooks

To use `PerformHttpRequest`, allow the resource in `allow_http_resources` and the destination in `webhook_allowed_hosts`. In `server.cfg`, the matching settings are `sv_allow_http_resources "my-logs"` and `sv_webhook_allowed_hosts "discord.com"`. The server refuses requests to private, loopback and cloud metadata addresses. For HTTPS webhooks, check that `curl` is installed on the host.

Scripts that talk to their own backend have two more tools. The callback form `PerformHttpRequest(url, function(status, body, headers, err) ... end, method, data, headers)` returns the status, body and headers. `WebSocketConnect` keeps a two-way link open. Both still need the resource in `allow_http_resources`. Public WebSocket hosts go in `websocket_allowed_hosts` (`sv_websocket_allowed_hosts`). An entry such as `api.example.com` allows ports 80 and 443, and an entry such as `api.example.com:8443` allows that one port. To reach a backend on this machine or your private network, list its exact `host:port` in `private_backend_hosts` (`sv_private_backend_hosts "127.0.0.1:3000"`). That is the only way to reach a private or loopback address. Cloud metadata and link-local addresses stay blocked. Both lists are empty by default, so nothing is reachable until you add it.

## 8. Upload a resource from the panel

In the built-in panel, open Dashboard and choose **Upload Resource Pack**. Select the folder that contains `resource.toml` or `fxmanifest.lua` at its root. The panel uses the folder name as the resource name.

- Up to 64 MiB and 4096 files per upload. Hidden files and folders (such as `.git`) are skipped.
- Programs, libraries and shell scripts (`.exe`, `.dll`, `.asi`, `.bat`, `.ps1`, `.sh`, ... and any
  file that starts with a Windows or Linux executable header) are refused, as are paths with `..`,
  drive letters, absolute paths or backslashes.
- Bundled `americasm-*` resources can't be replaced by an upload. An existing resource is only
  replaced when **Replace existing** is ticked.
- The server tries to load and start the upload. If a script has a syntax error, a dependency is missing or a signature check fails, the server removes the failed upload. When replacing an existing resource, it puts the previous files back and restarts the resource.
- Every upload, and every refused one, is written to the admin audit log.
- To upload through the API, send an `AMPACK1` body to `POST /v1/resources/upload` with the Bearer token. See
  `parse_upload_pack` in `admin_http.rs`). The larger body limit is granted only after the token,
  Host and Origin were checked, and only one upload runs at a time.

## 9. PostgreSQL

### Choose the database

| You want | Do this |
|---|---|
| SQLite (the default) | Nothing. The server keeps everything in the local file `americasm.db`. |
| PostgreSQL | Set `database_url` in `server.toml`, `sv_database_url` in `server.cfg`, or the `AMERICASM_DATABASE_URL` environment variable to a `postgres://` address. |
| MySQL or MariaDB | The same setting, with a `mysql://` or `mariadb://` address. |

With PostgreSQL, MySQL or MariaDB the server still keeps a working copy in `americasm.db`, and the
database server is the store of record. Resources written for MySQL work with all of them: their
queries run on the working copy. The setting applies to the whole server, not to single resources,
and is read at start.

### Use PostgreSQL

Set `database_url = "postgres://user:password@host:5432/database"` (or the
`AMERICASM_DATABASE_URL` environment variable) to store core server data in PostgreSQL. This includes
characters, economy accounts, bans, whitelist, saved world vehicles and props, and ACE rules.
Script data is stored there too: the tables resources create (including the MySQL compatibility
tables) and their key-value storage (KVP). Scripts need no changes.

- At start the server creates its tables (`americasm_*`) if needed. If the database is new, the
  server's existing local data is uploaded once, so switching an existing server keeps everything.
  On later starts, the server refreshes the local copy from PostgreSQL.
- The server writes changes to PostgreSQL in the background. During an outage, it keeps pending changes
  and retries when the connection returns. It logs one warning per outage.
- If PostgreSQL can't be reached at start, or `database_url` is not valid, the server does not
  start, so it never runs on old data by mistake.
- Logins use SCRAM-SHA-256 (the PostgreSQL default). Plain-text passwords are only accepted from
  PostgreSQL on the same machine, and MD5 is not supported. Special characters in the password
  must be %-encoded (`@` is `%40`).
- The built-in client rejects `sslmode=require` because it has no TLS support. Run PostgreSQL on the same machine
  or a private network, or reach it through an SSH tunnel.
- Script data is sent at most every 5 seconds, and again when the server stops. Resources choose
  their own columns, so their rows are kept as JSON in `americasm_script_rows`
  (`americasm_script_tables` holds the table definitions). To read a table:
  `SELECT data->>'identifier', data->>'money' FROM americasm_script_rows WHERE table_name = 'res_mysql__users';`
  Make changes through the server: edits made in PostgreSQL while it runs can be overwritten.
- Give each server its own PostgreSQL database. One server owns the script data in a database. A
  server that already has script data of its own keeps it local instead of replacing it, and logs a
  warning.

### Use MySQL or MariaDB

Set `database_url = "mysql://user:password@host:3306/database"` (`mariadb://` works the same). Create
the database first, for example `CREATE DATABASE americasm;`. The user needs to create tables in it.
Everything in "Use PostgreSQL" above applies, with these differences:

- Logins use `mysql_native_password` or `caching_sha2_password` (the MySQL 8 default).
  `caching_sha2_password` sends the full password only over TLS: keep TLS on, or log in once with
  the `mysql` client so the server caches the password. Special characters in the password must be
  %-encoded (`@` is `%40`).
- TLS is chosen with `ssl-mode` in the address, for example `mysql://...?ssl-mode=required`:

  | `ssl-mode` | Meaning |
  |---|---|
  | `preferred` (default) | TLS when the server offers it, without checking its certificate |
  | `disabled` | No TLS |
  | `required` | TLS or no connection, without checking the certificate |
  | `verify_identity` | TLS, and the certificate must be valid for the host name (public certificates only) |

  With `preferred`, a database server that does not offer TLS gets an unencrypted connection. The
  server logs a warning once when that happens with a database on another machine. Use `required`
  or `verify_identity` to refuse an unencrypted connection.

- Text keys (player IDs, ACE names, script table names) can be up to 255 characters. Tables are
  created with InnoDB and `utf8mb4` with a binary collation, so `cta:AB` and `cta:ab` stay two
  different keys.
- MySQL can't store NaN or infinity. A number like that is saved as 0 (NaN) or as the largest
  number MySQL can hold (infinity).
- Script rows are JSON text in `americasm_script_rows.data`. To read a table, in MySQL 8.0.21 or
  later and MariaDB 10.2.3 or later:
  `SELECT JSON_VALUE(data, '$.identifier'), JSON_VALUE(data, '$.money') FROM americasm_script_rows WHERE table_name = 'res_mysql__users';`

## 10. Backup and restore

A SQLite backup includes the whitelist, bans, characters,
money, inventory, garage vehicles, saved world objects, ACE rules and resource data (KVP and
MySQL compatibility tables). It is taken with `VACUUM INTO`, so it is consistent even while
players are online.

Choose one of these methods.

- Type `backup` in the server console or over RCON.
- Select **Backup** in the panel.
- Send `POST /v1/backup` to the admin API with your token.

The server writes the file to `backup_dir` (default `backups` next to the database) as
`americasm-YYYYMMDD-HHMMSS.db`, and the command prints its full path.

### Restore a backup

1. Stop the server.
2. Create an empty data folder. Keep the old folder until you have checked the restore.
3. Copy the backup file into it and rename it to `americasm.db`.
4. Copy the old `server_identity.key` into it. This keeps the server's identity, so players'
   clients still trust it (they pin the key). Without it every player sees a "server changed"
   refusal.
5. Copy `server.toml` (and `admin_token.txt` if you use one). Check that the folder contains no old
   `americasm.db-wal` or `americasm.db-shm` files.
6. Start the server. Data saved after the backup was taken is not in it.

If you use PostgreSQL (section 9), back it up separately with `pg_dump`. The server reads core data
from PostgreSQL at startup and replaces the local copy.

## 11. C# resources

Resources can include C# server scripts (compiled `.dll` files) that run on .NET 8. .NET code is not sandboxed: it runs with the server's own permissions. The server runs C# only for the resources you list:

```toml
[capabilities]
allow_csharp_resources = ["bank"]
```

The host needs the .NET 8 runtime, and `americasm-server` needs the `dotnet` folder from the release package next to it. A resource that has C# but is not on the list does not start. The panel upload refuses `.dll` files, so copy C# resources to the server yourself. For writing them, see [CSHARP.md](CSHARP.md).

### Node.js resources

Resources can also run their server JavaScript on Node.js 22 or newer, with npm packages. Like C#, Node.js is not sandboxed: a Node resource can read and write any file, reach any address and start programs as the server's user. The server uses Node only for the resources you list:

```toml
[capabilities]
allow_node_resources = ["my-node-mode"]
node_path = ""   # empty = "node" on the PATH
```

The host needs Node.js 22 or newer (and npm, if a resource has a `package.json`). On first start the server installs a resource's npm packages if its `node_modules` folder is missing. JavaScript resources that are not listed keep running in the sandboxed JavaScript runtime, and a resource that says `runtime = "node"` but is not listed does not start. The server logs a warning at startup while any resource is listed. For writing them, see [MODDING_SDK.md](MODDING_SDK.md#5-run-server-javascript-on-node-opt-in).

## 12. Map markers

Enable `americasm-map-markers` to place custom icons on the pause map and minimap without writing a script. Edit `resources/americasm-map-markers/shared/config.lua` and restart the resource to apply changes.

```lua
MapMarkersConfig = {
    markers = {
        {
            id = "harbor_garage",
            label = "Harbor Garage",
            coords = { x = -5284.2, y = 3466.2, z = 65.9 },
            sprite = 50,
            colour = 3,
            scale = 0.9,
            short_range = true,
            marker = {
                type = 1,
                size = { x = 1.5, y = 1.5, z = 1.0 },
                colour = { r = 93, g = 182, b = 229, a = 180 },
                draw_distance = 25.0,
            },
        },
        {
            id = "alpha_gas_station",
            label = "Alpha Gas Station",
            coords = { x = -5285.5, y = 3507.0, z = 65.7 },
            sprite = 361,
            colour = 5,
            scale = 0.9,
            short_range = true,
        },
        {
            id = "harbor_corner_market",
            label = "Harbor Corner Market",
            coords = { x = -5329.7, y = 3437.0, z = 67.0 },
            sprite = 52,
            colour = 2,
            scale = 0.9,
            short_range = true,
            radius = 20.0,
        },
    },
}
```

Each entry takes `id`, `label` (up to 64 characters), `coords` (`{ x, y, z }`), `sprite` (`0..1000`), `colour` (`0..85`), optional `scale` (default `0.9`), `short_range` (default `true`), `radius` (area blip in metres), `marker` (3D ground marker drawn only inside `draw_distance`), and `job` (shown only to players with that job when ASX is running).

Staff with ACE permission `command.marker` can also manage persistent runtime markers (saved in the `americasm_map_markers` table) directly in-game:

- `/marker add <label> [sprite] [colour]`: places a persistent marker at your current position.
- `/marker remove <id>`: removes a marker by ID.
- `/marker list`: lists all active config and runtime markers.

Server scripts can manage markers dynamically via `exports["americasm-map-markers"]:addMarker(def)`, `updateMarker(id, partial)`, `removeMarker(id)`, and `getMarkers()`.
