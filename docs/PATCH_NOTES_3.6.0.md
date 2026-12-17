# AmericasM 3.6.0

## Players

- **Loading screen.** The loading screen shows its own font and colours again while the world loads. Before, it asked for them before they were ready and fell back to plain text.
- **Server HUDs.** A busy server HUD or other script is no longer stopped for good after one slow frame. Scripts get up to 12 ms in one tick before they are stopped, and only scripts that keep running too long are stopped.
- **Cars.** After packet loss, a car whose driver stopped sending no longer stays invisible (no model) for good. Its model is sent again every 2 seconds.
- **Voice.** A broken voice packet from another player now drops only that packet instead of stopping voice.
- **Launcher.** If the launcher cannot check for updates for seven days, it tells you, so you don't play on an old version without knowing.

## Server owners

- **MySQL.** With the default `ssl-mode = preferred`, the server now warns once when a database on another machine gives an unencrypted connection. Set `ssl-mode` to `required` or `verify_identity` to refuse it (see the server admin guide).
- **Webhooks.** A slow webhook endpoint can no longer hold up webhook delivery: the whole answer must arrive within 3 seconds.

## Resource developers

- **Delete and release entities.** `DeleteEntity`, `DeletePed`, `DeleteVehicle`, `DeleteObject` and the `Set*AsNoLongerNeeded` natives now work in client scripts. The new `PointerValueHandle(handle)` passes an entity handle by pointer to `InvokeNative*`. Players, synced cars, server characters, world props and weapon drops cannot be deleted or released by a script; such a call fails with an error and the entity stays.
- **Persistent tasks.** `SchedulePersistentTask`, `AckPersistentTask` and `CancelPersistentTask` no longer count disk time against the script's time limit, so a resource that schedules a task while it loads no longer fails to start on a slow disk. Like `DbQuery`, more than 8 of these calls in one turn get the "maximum DB calls per tick" error.

## Thanks

- @Dom-in for entity delete and release natives for client scripts (#238).
- @LeonardoFangueiro for the car model refresh, voice, launcher update check, MySQL, webhook, persistent task and test fixes (#240-#248).
