# AmericasM 3.5

## Players

- **Character creator.** Adjust upper and lower body parts separately on supported models, undo or redo edits and save up to three looks on this computer. Copy a look code to share it. Paste the whole look or, when the models match, just the hair, body or clothes.
- **Other players.** The game now shares reloads, knock-downs and health with nearby players. Cars share indicators, hazard lights, brake lights, steering and engine shutdown. Nearby players also receive updates for dents, vehicle fires and broken map objects.
- **F8 console.** Select and copy lines from the log. Commands that require developer mode stay hidden until you enable it.
- **Server files.** Run `streamreset` in F8 to forget your choice for the current server. The next join asks again unless the server is verified. Restart the game to unload files already in use.
- **ASX.** A new character starts with the default look. Screens such as garages now handle empty lists.
- **Server list.** Servers show their language with a flag, and you can filter the list by language. A server's page lists only the resources that are running. Long server names and tags no longer break the list.
- **Joining.** Joining a server with many resources is faster the second time, and a join no longer stalls on a large resource list. A join that a server holds for more than a few seconds (for example a queue) no longer times out.
- **Dying and respawning.** A player revived by an admin or another resource is no longer sent to the hospital later by the old timer, and their next death shows the downed screen again.
- **Crashes.** Fixed a crash when a car you were sitting in was deleted (for example with `/dv`).
- **Quitting.** Fixed a case where closing the server browser or using `quit` or `storymode` in F8 could leave the game running in the background.
- **Scripts that sometimes failed.** Client scripts now call game functions every time. Before, many direct game calls from scripts failed silently after the first few seconds, so some features only worked some of the time.
- **Anonymous bug reports.** The launcher asks once whether to send anonymous reports when the game or a script breaks. A report holds the error, the last two minutes of the log, the resources in use and basic PC facts, with no name, IP address or server address. Errors inside in-game menus and other NUI pages are included. Turn it on or off any time in Settings under Help.

## Server owners

- Public and public-whitelisted servers show a join link by default. Existing configurations with `sv_privacy = false` still publish the IP address and now log a reminder at startup. Set `sv_privacy = true` to hide the address from the public list.
- **Car radio.** People in and around a car now hear the same station. It is on by default. Use `setr vehicle_radio false` to turn it off. Configure a stream you have permission to play in `asx-radiostation` to add your own station to the radio wheel. The station stays off the wheel until you replace the example address.
- **Server language.** Set one language with `sets locale "pt-BR"` (or `locale` under `[server_info_convars]` in `server.toml`). The list shows its flag. Anything that is not a single language tag lists the server as International and logs a warning.
- **Network.** A script event too large to send now gives an F8 message instead of a kick, and one broken message no longer holds up the ones after it. Webhook addresses with non-English characters are hidden correctly in logs. The admin guide explains how to size UDP buffers on Linux.
- **Tuning shop.** The new `americasm-tuning` resource lets the driver buy and save car builds. It is not in the default configuration; add it to your server to use it.
- **Vehicle fires.** A burning car becomes a wreck after five seconds by default. Set `vehicle_burn_seconds` to a positive whole number to change the delay for new fires. Use `setr vehicle_fire_copies false` to turn off flames on other players' screens.
- **Projectiles.** Nearby players see short-lived markers for thrown or fired items. The markers do no damage. Use `setr sync_projectiles false` to disable them.
- **New roleplay servers.** `americasm-cli init --template roleplay` now sets `[scripting] watchdog_hard_us = 8000`, so building the database on the first start no longer stops asx-core on a slow machine. If a new roleplay server says asx-core was quarantined on its first start, add that setting to its `server.toml`.
- **NUI pages.** Players load up to 64 resource NUI pages at once (was 16). Change the limit with `setr nui_max_frames <1-256>`. A resource over the limit shows a warning in F8.
- **Upgrading.** The character changes update the database schema from 11 to 12. Before it upgrades, the server saves a copy of the old database next to it as `americasm.db.before-v12.bak`, and it does not start if it cannot save that copy. Keep your own backups too.

## Resource developers

- **Signed TypeScript resources.** Console, panel and hot reload restarts compile in the background. The old version keeps running until its replacement passes validation. A panel response of HTTP 202 means the restart is queued. Check the server log for the result.
- **Lua scripts.** A single slow step that finishes no longer puts a resource in quarantine. Repeated overruns still count.
- **FiveM compatibility.** Use `provide` in an imported manifest to satisfy a dependency under another name. Client Lua supports `Citizen.InvokeNative` with the same restrictions as `InvokeNative`. Chat accepts plain messages and command suggestions.
- **Client scripts.** Use the game's interaction prompts and script cameras, read the player's language with `GetPlayerLanguage()` and change gearbox settings. Parts fitted or removed by script are shared through the car's existing appearance data.
- **Armor.** Client scripts can read the player's armor with `GetPlayerArmour()` and fill it with `SetPlayerArmour(value)` (0 to 100). The FiveM layer maps `GetPedArmour`, `SetPedArmour` and `AddArmourToPed` onto them. Armor only fills the armor pieces the player wears, so `SetPlayerArmour` returns false without them. Another player's armor is the `ped:armor` value in their state bag.
- **JavaScript.** Server scripts receive damage events for the pedestrians they spawn.
- **API as JSON.** The full scripting reference (functions, events, resource exports and named game natives) is available as JSON at https://americasm.tech/api/v1/sdk.json for tools and editor plugins. Each release also has a pinned copy, listed in https://americasm.tech/api/v1/versions.json.

## Dependencies

- Building from source now requires Rust 1.89 or newer. The server uses `rusqlite` 0.41. Radio streams use `symphonia` for audio and `png` for station icons.
- Updated `mlua` to 0.12, `ed25519-dalek` to 3, `windows` and `windows-numerics` to 0.101 and `serde` to 1.0.230. Lua now refuses a number with a fraction (such as `1.5`) where a whole number is required, instead of rounding it.

## Known issues


- **Startup crashes.** This release includes an attempted fix for a crash while loading the world. Tell us if it still happens.
- **Armor.** Scripts cannot yet give armor to a player who wears no armor pieces.
- **Broken map objects.** We still need to confirm in a two-player session that a broken object stays broken when another player returns to the area.
