# Persistent Player Blocking (F06)

Personal player blocking lets every player independently silence another player's voice, text chat, or both on a given server. The block lasts across disconnects, reconnects, and name changes without exposing raw Ed25519 keys or affecting unrelated players who inherit old numeric network IDs.

## Privacy & Identity Architecture

1. **No Raw Keys or Cross-Server Correlation**
   - Clients **never** receive other players' Ed25519 public keys or global `cta:<32-hex>` identities for blocking.
   - Each server maintains a private 256-bit `ServerBlockSecret` (persisted in SQLite `player_block_meta` or a `0o600` key file and scrubbed from memory on drop).
   - For each player's authenticated Ed25519 identity (`PlayerIdentityId`), the server derives a deterministic 128-bit `OpaqueBlockId` (`blk:<32-hex>`):
     ```text
     subkey    = BLAKE3-derive_key("americasm.player_block.token_key.v1", server_secret)
     opaque_id = BLAKE3-keyed_hash(subkey, "americasm.player_block.subject.v1:" || canonical_cta_id)[0..16]
     ```
   - Because `server_secret` never leaves the server, the same player gets the exact same `blk:<32-hex>` across reconnects and renames on Server A, and a completely unlinkable `blk:<32-hex>` on Server B.
2. **Server-Scoped Local Storage**
   - Clients partition `<data-mp>\player_blocks.json` by the server's public `ServerBlockScope` (`srv:<32-hex>`, derived via `BLAKE3-derive_key("americasm.player_block.server_scope.v1", server_ed25519_pubkey)[0..16]`).
   - Blocking a player on Server A never blocks them on Server B.

## Communication Channels & Essential Announcements

| Channel Mask | Voice (Proximity + Radio) | Player Text (Global, `/ooc`, `/me`, `/do`) | System / Admin / Broadcast Notices |
| :--- | :--- | :--- | :--- |
| `BlockChannels::NONE` (`0`) | Allowed | Allowed | Always Allowed |
| `BlockChannels::VOICE` (`1`) | **Blocked** | Allowed | Always Allowed |
| `BlockChannels::TEXT` (`2`) | Allowed | **Blocked** | Always Allowed |
| `BlockChannels::BOTH` (`3`) | **Blocked** | **Blocked** | Always Allowed |

- **Essential announcements are never blocked:** `MessageOrigin::System`, `MessageOrigin::AdminAnnouncement`, `MessageOrigin::EssentialBroadcast`, and `PlayerId::SERVER` (`0`) bypass all personal text blocks, even if a staff member's personal player account is on the recipient's blocklist.
- **Anti-spoofing classification:** Player-authored chat carrying an explicit non-zero sender `PlayerId` (or non-server `wire_sender`) is always classified as `MessageOrigin::Player(pid)` **before** inspecting `channel_label`, so a blocked player naming their character `"Admin"`, `"System"`, `"Notice"`, `"Broadcast"`, or `"Server"` can never bypass text blocks.
- **Self-blocking is forbidden:** Both client and server reject self-block requests by `PlayerId` and by `OpaqueBlockId`.

## Network ID Reuse Protection & Hot-Path Performance

- Both `ServerBlockRegistry` (`apps/americasm-server/src/player_blocks.rs`) and `ClientBlockManager` (`crates/americasm-client-asi/src/player_blocks.rs`) maintain a strict separation between:
  1. **Persistent canonical maps** keyed by `OpaqueBlockId` (`blk:<32-hex>`), which survive disconnects, reconnects, and character/nickname renames.
  2. **Transient live-session maps** keyed by numeric `PlayerId` (`active_by_listener` / `active_by_pid`) providing **O(1)** hot-path checks during 50 Hz voice routing and chat fan-out with zero heap allocations and zero cryptography on the hot path.
- On `on_player_left(pid)` / `on_peer_left(pid)`, `pid` is scrubbed immediately from every active table and from `LiveAudioEngine::remove_speaker(pid, false)`. When an unrelated player later inherits `pid`, their `OpaqueBlockId` is distinct and they are never blocked.
- When a blocked player reconnects under a new `PlayerId` or a new display name, `on_player_joined` / `on_peer_joined` matches their `OpaqueBlockId` in O(1), immediately re-arms their exact `BlockChannels`, and refreshes `last_known_name` for display in Settings.

## Wire Protocol (`americasm-proto::player_block`)

All messages travel over encrypted LMP2 ChaCha20-Poly1305 reliable `NetEvent`s without bumping `PROTOCOL_VERSION`:

- `__americasm:block_roster` (Server -> Client): Chunked MTU-safe (`<= 900 B`) mapping of live `PlayerId` -> `OpaqueBlockId` + sanitized display name, plus `ServerBlockScope`.
- `__americasm:block_sync` (Client <-> Server): Chunked MTU-safe (`<= 900 B`, up to 52 entries per packet) snapshot of active `(OpaqueBlockId, BlockChannels)` pairs pushed on connect or full clear.
- `__americasm:block_update` (Client <-> Server): Fixed 18-byte incremental mutation (`[ver=1, opaque_id: 16B, channels: 1B]`).

## User Controls (Settings, Scoreboard & F8 Console)

1. **Pause Menu > Settings > Blocked Players** (`ClientBlockManager::build_settings_page` / `apply_settings_page_changes`):
   - Lists every blocked player on the active server with live `[Online #id]` status and a 4-option selector (`Unblock`, `Voice Only`, `Text Only`, `Voice & Text`), plus `Clear All Blocked Players`.
2. **Scoreboard Actions** (`ClientBlockManager::scoreboard_entries` / `apply_scoreboard_action`):
   - Per-row `ToggleVoice`, `ToggleText`, `ToggleBoth`, `SetChannels`, and `Unblock` actions with flat-industrial badges (`VOICE BLOCKED`, `TEXT BLOCKED`, `BLOCKED`).
3. **F8 Console Commands** (`parse_block_console_command`):
   - `block <pid> [voice|text|both]`
   - `unblock <pid|blk:<32-hex>>`
   - `blocks` / `blocks clear`

## Safety Bounds & Corruption Recovery

| Guard | Limit | Behavior on Violation |
| :--- | :--- | :--- |
| Per-user blocklist cap | `256` players/server | Returns `BlockError::BlockListFull` (updating existing entries still succeeds) |
| Client tracked server scopes | `128` servers | Evicts oldest-updated server scope on insert; truncates on load |
| Client `player_blocks.json` size | `512 KiB` (`Read::take`) | Rejected without unbounded allocation (`OversizedRejected`) |
| Display-name hint length | `64` UTF-8 bytes | Control chars stripped; truncated cleanly on UTF-8 boundary |
| Corrupted JSON / SQLite rows | Zero-panic fallback | Drops malformed/zero-ID/invalid-channel entries, recovers valid entries or falls back cleanly |
| Persistence writes | Atomic temp + fsync + rename | Crash-safe; singleplayer `data\` is never touched |
