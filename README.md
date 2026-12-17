<p align="center">
  <img src="docs/media/banner.jpg" alt="AmericasM. Play on a community server or host one of your own." width="100%">
</p>

<p align="center">
  <a href="https://github.com/Vonsek/AmericasM/releases/latest/download/AmericasM-Setup.exe"><img src="docs/media/download.svg" width="184" height="37" alt="Download for Windows"></a>
  <a href="#host-a-server"><img src="docs/media/host.svg" width="184" height="37" alt="Host a server"></a>
  <a href="#make-a-gamemode"><img src="docs/media/develop.svg" width="184" height="37" alt="Build a game mode"></a>
  <a href="https://discord.gg/8CRqESWxuS"><img src="docs/media/discord.svg" width="184" height="37" alt="Join the Discord"></a>
</p>

<p align="center">
  <a href="https://americasm.tech/">Website</a> &nbsp;·&nbsp;
  <a href="https://americasm.tech/servers">Servers</a> &nbsp;·&nbsp;
  <a href="https://discord.gg/8CRqESWxuS"><b>Discord</b></a> &nbsp;·&nbsp;
  <a href="https://github.com/Vonsek/AmericasM/releases/latest">Releases (v3.1.0)</a> &nbsp;·&nbsp;
  <a href="#screenshots">Screenshots</a> &nbsp;·&nbsp;
  <a href="#documentation">Docs</a>
</p>

**AmericasM 3.1** is an open-source multiplayer mod and dedicated server written in Rust. You can [host a server](#host-a-server) on **Windows, Linux or macOS** with sandboxed **Lua 5.4**, **C# (.NET 8)**, **JavaScript** (or opt-in **Node.js 22+** with npm), and **WASM** scripts. Each server runs its own game mode and keeps player data isolated.

## Play

The installer above (`AmericasM-Setup.exe`, **~5.3 MB**) is a native Direct2D/DirectWrite launcher for **Windows 10 or 11 (64-bit)**. You need your own copy of the game. Your singleplayer saves and settings stay separate in an isolated `data-mp` folder.

1. Run [AmericasM-Setup.exe](https://github.com/Vonsek/AmericasM/releases/latest/download/AmericasM-Setup.exe) and follow the **3-step Get ready to play** checklist on Home:
   - **Step 1, launcher folder:** Choose the folder of your host runtime, such as VODKA or larp (auto-detects **74/74 reachable PC host forks**, including `larp`, `VODKA`, `HyperPort`, `Ravana`, `Delphinium`, and single-folder Xbox/OceanDrive layouts).
   - **Step 2, game files folder:** Choose the folder holding `game_scarlett_master.exe` (auto-detected when present).
   - **Step 3, install AmericasM:** Checks and installs the signed client files into your isolated multiplayer folder.
2. Open **Servers**, pick a community server from **All**, **Favorites**, **Recent**, or **LAN**, inspect its profile/banner/whitelist status, and select **Join server**.
3. Your singleplayer graphics settings, frame-rate cap, and upscaler / frame-generation runtimes (DLSS, FSR, XeSS) carry over to multiplayer on their own.

Already have an address? Use **Direct Connect** or open an `americasm://connect/<address>` link.

> [!TIP]
> Before switching PCs, go to **Settings → Player ID → Back up** in the launcher. Keep that file private and restore it on the new PC so servers recognize you and load your characters.

<details>
<summary>Can I play on Linux, Steam Deck or Mac?</summary>

On Linux and Steam Deck, the Windows client includes a fallback for on-screen menus when Proton or Wine can't load WebView2. Full play sessions on Proton/Wine aren't formally verified yet. There is no native Linux or macOS game client.

</details>

## Screenshots

<table>
  <tr>
    <td width="50%" valign="top"><a href="docs/media/launcher-home.png"><img src="docs/media/launcher-home.png" alt="AmericasM launcher Home with live stats and patch notes"></a><br><sub>Launcher · Home, live stats & patch notes</sub></td>
    <td width="50%" valign="top"><a href="docs/media/launcher-servers.png"><img src="docs/media/launcher-servers.png" alt="AmericasM launcher Servers browser with whitelist badges and filters"></a><br><sub>Servers · Internet, Favorites, Recent & LAN</sub></td>
  </tr>
  <tr>
    <td width="50%" valign="top"><a href="docs/media/launcher-server-detail.png"><img src="docs/media/launcher-server-detail.png" alt="AmericasM Server Detail page with banner, description and whitelist info"></a><br><sub>Server profile · Banner, details, favorites & whitelist apply</sub></td>
    <td width="50%" valign="top"><a href="docs/media/launcher-settings.png"><img src="docs/media/launcher-settings.png" alt="AmericasM Settings with Host build folder and Game files folder"></a><br><sub>Settings · Two-folder setup, repair & player ID backup</sub></td>
  </tr>
</table>

<details>
<summary>First-run 3-step setup checklist</summary>

![AmericasM launcher Home showing the 3-step Get ready to play onboarding card](docs/media/launcher-onboarding.png)

</details>

<details>
<summary>Admin web panel & gameplay screenshots (earlier build)</summary>

![Standalone staff panel (americasm-webpanel) dashboard](docs/media/webpanel.jpg)

The screenshot is the standalone staff panel, [`americasm-webpanel`](apps/americasm-webpanel/README.md), with staff accounts and roles. The server's built-in panel at `http://127.0.0.1:40120/` is a simpler page.

![Two players outside the airport terminal](docs/media/two-players.jpg)

[Character creator](docs/media/creator-player.jpg) · [Character search](docs/media/character-search.jpg)

</details>

## What's new in AmericasM 3.0

| Area | How it works |
| --- | --- |
| **Sync** | Car damage (doors, tyres, windows, body, engine), repairs, dirt and wrecks show for everyone, late joiners included. Parked cars are shared and keep the same paint, body and parts on every screen. Seats, shots, explosions, headlights and high beams are synced, nearby pedestrians are shared, and dropped weapons can be picked up by anyone. |
| **Voice** | Built-in proximity voice with whisper, normal and shout, radio (`/radio`), phone calls (`/call`) and a Voice tab in Settings for devices, push-to-talk and volumes. |
| **Joining** | Missing server files download in parallel (about 4x faster in tests), stalled downloads no longer fail the join, and the first start says when the game is building its graphics cache. |
| **Players & HUD** | Bigger Character Creator in its own private world, customizable UI with a new dark look from 1080p to 4K and ultrawide, emote wheel (`F7`, `/e`), photo mode (`F6`), a new in-game server browser and loading screen, the radio wheel, highlight and focus mode in multiplayer, respawn countdown and camera fixes. Server scripts can no longer touch your game memory. |
| **Hosts** | The ASX roleplay framework (characters, inventory, jobs, bank, shops, cars, apartments, deliveries) via `americasm-cli init --template roleplay`, 24 story switches in `[story]` or the admin panel, per-server colour themes, a [Pterodactyl egg](docs/PTERODACTYL.md), and 46 bundled resources. 3.0 servers accept 2.0.x and 1.1.x clients ([CROSSPLAY.md](docs/CROSSPLAY.md)). |
| **Scripting** | About 2,100 named game natives for client scripts, `explosionEvent` and `weaponDamageEvent`, pma-voice support, `PerformHttpRequest` callbacks with status, body and headers, opt-in `private_backend_hosts`, a WebSocket client, and working script sounds. Share scripts on the [Scripts page](https://americasm.tech/scripts). Full notes: [PATCH_NOTES_3.0.0.md](docs/PATCH_NOTES_3.0.0.md). |

<details>
<summary>Can I bring over a FiveM server?</summary>

AmericasM reads `fxmanifest.lua` and `server.cfg` and supports common natives and events, including all 361 control IDs (`IsControlPressed`, `DisableControlAction`), blip natives (`AddBlipForEntity`/`Radius`, 17 sprites, colours, labels), world clock/weather natives, and player identifiers. Its built-in database runs `oxmysql` and `mysql-async` scripts. Check the [migration guide](docs/MIGRATING_FROM_FIVEM.md) before switching.

</details>

## Host a server

The dedicated server runs on **Windows, Linux or macOS** and does not need the game installed. Choose a preset in the [admin panel](docs/SERVER_ADMIN_GUIDE.md) or launch from the command line.

On Linux or macOS, build the server and tools from the repository root with Rust 1.89 or later (add `.NET 8 SDK` if you want C# server scripts):

```sh
cargo build --locked --release -p americasm-server -p americasm-webpanel -p americasm-cli -p americasm-diag
./target/release/americasm-server --bind 0.0.0.0:30120 --name "My City" --asset-http-bind 0.0.0.0:30122
```

To start the standalone staff panel on Linux or macOS, create a private token file first: `openssl rand -hex 32 > admin_token.txt && chmod 600 admin_token.txt`, then run `./target/release/americasm-webpanel --api-token-file admin_token.txt` (the server takes the same file with `--admin-api-token-file admin_token.txt`).

```powershell
# Windows: from the release package or your own build
.\americasm-server.exe --bind 0.0.0.0:30120 --name "My City" --asset-http-bind 0.0.0.0:30122
```

```bash
# Linux with Docker (runs as a non-root user)
cd docker
CTA_ADMIN_API_TOKEN="$(openssl rand -hex 32)" docker compose up -d
```

Allow UDP port `30120` for players and TCP port `30122` for resource downloads & whitelist endpoints. The first launch writes a commented `server.cfg` (the same as [server.example.cfg](server.example.cfg)): one command per line, `ensure` for resources, `set`/`setr`/`sets` for convars, and every `server.toml` setting as `<setting> <value>`, such as showcase metadata (`icon_url`, `banner_url`, `description`, `website`, `discord`), `allow_csharp_resources`, `allow_node_resources` and privacy defaults (`script_player_ips false`). A folder with a `server.toml` keeps using it. For example:

```cfg
sv_hostname "My City"
sv_maxclients 64
sv_tags "freeroam, eu"
ensure americasm-chat
ensure americasm-spawnmanager
ensure americasm-vehicles
```

The default `high` profile has 64 slots (`standard` has 32; both scale up to 1,024). Use `ensure` to load any of the **29 [bundled resources](resources/)**, or select **RP Starter**, **Freeroam**, or **Blank Sandbox** in the web panel.

See the [server admin guide](docs/SERVER_ADMIN_GUIDE.md) for permissions, bans, and backups, and the [Linux VPS guide](docs/VPS_HOSTING.md) for systemd hosting.

## Make a gamemode

Start with a Lua chat command, or see [docs/CSHARP.md](docs/CSHARP.md) for `.NET 8` C# server scripts. Create `resources/my-mode/` with two files:

**`resource.toml`**

```toml
[resource]
api_version = 2
name = "my-mode"
version = "0.1.0"
author = "My City"
description = "Greet the player who types /hello."

[scripts]
server = ["server/main.lua"]
```

**`server/main.lua`**

```lua
RegisterCommand("hello", function(source)
    TriggerClientEvent("cta:ui:chatMessage", source, "Server", "Welcome to the city!")
end, false)
```

Run `ensure my-mode` in the server console, join the server, and type `/hello` in chat. Edit the greeting and run `restart my-mode` without disconnecting, or run `americasm-cli dev resources/my-mode --token-file <path>` for automatic reloads.

The [race example](examples/example-race/) shows client/server checkpoint sync. You can also author `fxmanifest.lua` resources or convert existing packs with `americasm-cli import-fivem <folder>`. For editor autocomplete, use the [Lua stubs](sdk/), [TypeScript definitions](docs/americasm.d.ts), or [VS Code extension](editors/vscode-americasm).

## Documentation

| Guide | What it covers |
| --- | --- |
| [Server administration](docs/SERVER_ADMIN_GUIDE.md) | Permissions, moderation, RCON, admin API, PostgreSQL, and metrics |
| [Hosting on a Linux VPS](docs/VPS_HOSTING.md) | Running the server, directory, and web panel under systemd |
| [Hosting on Pterodactyl](docs/PTERODACTYL.md) | Running the server from a Pterodactyl or Pelican panel with the bundled egg |
| [Modding & scripting](docs/MODDING_SDK.md) | Writing resources in Lua 5.4, JavaScript, Node.js, and WASM |
| [C# server scripting (.NET 8)](docs/CSHARP.md) | Building opt-in `.NET 8` C# resources with `AmericasM.Runtime` |
| [Lua API reference](docs/AMERICASM_LUA_API.md) | Native functions and events generated from source |
| [Control natives](docs/FIVEM_CONTROLS.md) | All 361 control IDs, `DisableControlAction`, and math helpers |
| [Migrating from FiveM](docs/MIGRATING_FROM_FIVEM.md) | What transfers directly and what differs |
| [Supported host forks](docs/PORTWATCH_HOSTS.md) | 74/74 reachable PC host forks (89 catalogued) & VODKA/Xbox layouts |
| [Whitelists & server rules](docs/WHITELIST_AND_RULES.md) | In-launcher whitelist applications (`F02`) & rules gate (`F08`) |
| [Instance worlds & cues](docs/INSTANCE_ENVIRONMENTS_AND_VARS.md) | Per-bucket weather/time (`F09`/`F10`) & [presentation cues](docs/PRESENTATION_EVENTS_API.md) (`F11`) |
| [Typed events & scheduler](docs/TYPED_EVENTS_AND_SCHEDULER.md) | Schema-validated events (`F12`) & restartable tasks (`F13`) |
| [Admin approvals & shifts](docs/ADMIN_APPROVAL_AND_TEMP_STAFF.md) | Two-person approvals (`F18`), webhooks (`F19`), & temp shifts (`F20`) |
| [Conflict detector & blocking](docs/RESOURCE_CONFLICT_DETECTOR.md) | `americasm-cli conflicts` (`F15`) & [player blocking](docs/PLAYER_BLOCKING.md) (`F06`) |
| [Client console (F8)](docs/CLIENT_CONSOLE.md) | Console commands, variables, binds, developer mode and overlays |
| [Host integration](docs/HOST_INTEGRATION.md) | How the client hooks into the game runtime |
| [Game reference](docs/game/README.md) | Engine facts, natives, vehicles, and weapons on the supported build |
| [Design system](DESIGN.md) | Colors, typography, and interface conventions |

### Offline reference

Build the searchable docs site, validate the 29 bundled resources and examples, and check for resource conflicts:

```sh
cargo run --locked -p americasm-api-docgen -- --html-site target/docs-site
cargo run --locked -p americasm-cli -- validate resources
cargo run --locked -p americasm-cli -- conflicts resources
cargo run --locked -p americasm-cli -- validate examples
cargo run --locked -p americasm-cli -- test examples/example-freeroam
```

Open `target/docs-site/index.html` in your browser.

## Code layout

<details>
<summary>Find the client, server and developer tools</summary>

| Directory | Contents |
| --- | --- |
| [Client](crates/americasm-client-asi/) | Windows client, overlays, weapon wheel, radio, voice page, and sync |
| [Protocol](crates/americasm-proto/) | UDP transport, X25519 handshake, ChaCha20-Poly1305, and reliable lanes |
| `crates/americasm-script-*` | Lua 5.4, C# (.NET 8), JavaScript, Node.js, and WASM runtimes |
| [DotNet Runtime](dotnet/) | `AmericasM.Runtime` `.NET 8` C# scripting host library |
| [Voice](crates/americasm-voice/) | Proximity voice chat using Opus & WASAPI recovery |
| [NUI](crates/americasm-nui/) | WebView2 overlays for resource interfaces |
| [Server](apps/americasm-server/) | Dedicated server with SQLite, PostgreSQL, MySQL or MariaDB storage |
| [Web panel](apps/americasm-webpanel/) | Browser-based server administration |
| [Launcher & Installer](apps/americasm-installer/) | Direct2D/DirectWrite launcher, setup, signature checks, and delta updates |
| [Tools](tools/) | CLI (`validate`, `conflicts`, `import-fivem`), packet capture, benchmarks, and docgen |

</details>

### Build from source

The full workspace includes the Windows client (`x86_64-pc-windows-msvc`). Run the following on Windows with Rust 1.89+ (and `.NET 8 SDK` for C# tests):

```powershell
cargo build --release --workspace
cargo test --workspace
```

## Community

Come hang out with other players, server owners and contributors on the [AmericasM Discord](https://discord.gg/8CRqESWxuS). It's the place to ask questions, share your server, show off what you're building and talk about where the project goes next.

## Contributing

[Build status](https://github.com/Vonsek/AmericasM/actions/workflows/ci.yml) · [Discord](https://discord.gg/8CRqESWxuS) · [Open issues](https://github.com/Vonsek/AmericasM/issues) · [Pull requests](https://github.com/Vonsek/AmericasM/pulls)

For bug reports, include steps to reproduce, expected vs actual behavior, and a redacted `americasm-diag.exe` bundle if relevant. Please report security issues privately.

Before opening a pull request, run `cargo fmt`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, and `cargo test --locked --workspace`.

## License

The code in `crates/`, `apps/`, `tools/`, `dotnet/`, and `docker/` uses [AGPL-3.0-or-later](LICENSE). The bundled resources in `resources/` and stubs in `sdk/` use the [MIT license](resources/LICENSE). See [third-party notices](THIRD_PARTY_NOTICES.md) for other licenses.

## Disclaimer

AmericasM is an independent fan project with no affiliation to the game's developer or publisher. All trademarks belong to their owners. This repository contains no game files or game code. AmericasM requires your own copy of the game and does not bypass DRM or online services. [Read the full disclaimer](DISCLAIMER.md).

<p align="center">
  <a href="#play"><img src="assets/americasm-icon.svg" width="48" alt="Back to Play"></a>
</p>
