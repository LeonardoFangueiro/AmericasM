//! Client-side persistent player blocking store (`<data-mp>\player_blocks.json`), O(1) hot-path
//! voice & chat filtering, Pause Menu Settings tab builder, and Scoreboard action integration.
//!
//! # Guarantees
//! - **Server-scoped & privacy-preserving:** Persisted blocks are partitioned by public
//!   [`ServerBlockScope`] (`srv:<32-hex>`) and keyed by server-issued [`OpaqueBlockId`]
//!   (`blk:<32-hex>`). Raw Ed25519 public keys and global `cta:` IDs are never stored or exposed.
//! - **Immune to network ID reuse:** Live numeric [`PlayerId`] mappings are cleared immediately on
//!   peer disconnect (`on_peer_left`) and session disconnect (`on_disconnected`). An unrelated
//!   player inheriting a former numeric `PlayerId` is never blocked.
//! - **Survives reconnects & renames:** When a blocked player reconnects with a new `PlayerId` or
//!   changes their nickname/character name, their [`OpaqueBlockId`] matches immediately, O(1)
//!   voice/text blocks re-arm from frame 0, and `last_known_name` updates cleanly.
//! - **Essential notices preserved:** `System`, `AdminAnnouncement`, and `EssentialBroadcast`
//!   origins are never blocked.
//! - **Corrupted / oversized stores bounded safely:** File reads are hard-capped at
//!   [`MAX_BLOCK_STORE_BYTES`] (512 KiB) via `Read::take`, server count is capped at
//!   [`MAX_TRACKED_SERVERS`] (128), and per-server blocks are capped at
//!   [`MAX_BLOCKED_PLAYERS_PER_SERVER`] (256).

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use americasm_proto::{
    BLOCK_UPDATE_WIRE_SIZE, BlockChannels, BlockError, BlockRosterPacket, BlockSyncEntry,
    BlockSyncPacket, BlockUpdatePacket, MAX_BLOCK_STORE_BYTES, MAX_BLOCKED_PLAYERS_PER_SERVER,
    MAX_TRACKED_SERVERS, MessageOrigin, OpaqueBlockId, PlayerId, ServerBlockScope, VoiceFrame,
    decode_block_roster, decode_block_sync, encode_block_sync_chunks, encode_block_update,
    sanitize_block_display_name,
};
use americasm_voice::LiveAudioEngine;

use crate::settings_tabs::pages::{Kind, Page, Row, Section};

/// Default persisted block store filename inside `<data-mp>\`.
pub const PLAYER_BLOCKS_FILENAME: &str = "player_blocks.json";

/// Current on-disk JSON schema version for `player_blocks.json`.
pub const BLOCK_STORE_SCHEMA_VERSION: u32 = 1;

/// Settings tab page ID registered with [`crate::settings_tabs::pages`].
pub const BLOCKED_PLAYERS_SETTINGS_PAGE_ID: &str = "blocked_players";

/// Settings row ID prefix for individual blocked player rows (`entry:blk:<32-hex>`).
pub const SETTINGS_ROW_ENTRY_PREFIX: &str = "entry:";

/// Settings row ID for the "Clear All Blocked Players" button.
pub const SETTINGS_ROW_CLEAR_ALL: &str = "clear_all";

/// Settings row ID shown when no players are blocked on the current server.
pub const SETTINGS_ROW_EMPTY_INFO: &str = "empty_info";

const MAX_JSON_DEPTH: usize = 16;
const MAX_JSON_NODES: usize = 32_768;

static TMP_SAVE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Single persisted player block entry scoped to one server.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientBlockEntry {
    pub opaque_id: OpaqueBlockId,
    pub channels: BlockChannels,
    pub last_known_name: String,
    pub blocked_at_unix: u64,
    pub updated_at_unix: u64,
}

/// Diagnostic outcome from loading `player_blocks.json`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BlockStoreLoadStatus {
    /// No persisted block store file existed yet (fresh install).
    NotFound,
    /// Loaded cleanly with zero malformed or over-cap entries.
    Clean,
    /// Loaded valid entries while dropping corrupted or over-cap entries safely.
    Recovered {
        dropped_entries: usize,
        truncated_servers: bool,
        truncated_entries: bool,
    },
    /// File exceeded [`MAX_BLOCK_STORE_BYTES`] and was rejected without full allocation.
    OversizedRejected { max_bytes: usize },
    /// File was unparseable JSON / wrong top-level structure; fell back to an empty store.
    CorruptedFallback { reason: String },
}

/// Full report returned by [`ClientBlockStore::load_from_path`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlockStoreLoadReport {
    pub status: BlockStoreLoadStatus,
    pub loaded_servers: usize,
    pub loaded_entries: usize,
}

/// Persisted multi-server client block store (`<data-mp>\player_blocks.json`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClientBlockStore {
    servers: BTreeMap<ServerBlockScope, BTreeMap<OpaqueBlockId, ClientBlockEntry>>,
}

impl ClientBlockStore {
    /// Creates an empty block store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the number of distinct server scopes currently stored.
    #[inline]
    pub fn server_count(&self) -> usize {
        self.servers.len()
    }

    /// Returns all entries for `scope`.
    pub fn entries_for_server(
        &self,
        scope: ServerBlockScope,
    ) -> Option<&BTreeMap<OpaqueBlockId, ClientBlockEntry>> {
        self.servers.get(&scope)
    }

    /// Returns a specific entry for `(scope, opaque_id)`, if blocked.
    #[inline]
    pub fn get(&self, scope: ServerBlockScope, opaque_id: OpaqueBlockId) -> Option<&ClientBlockEntry> {
        self.servers.get(&scope)?.get(&opaque_id)
    }

    /// Inserts or updates a block entry for `(scope, entry.opaque_id)` within `cap`.
    /// Setting `entry.channels == BlockChannels::NONE` removes the entry.
    pub fn upsert(
        &mut self,
        scope: ServerBlockScope,
        mut entry: ClientBlockEntry,
        cap: usize,
    ) -> Result<(), BlockError> {
        let effective_cap = cap.clamp(1, MAX_BLOCKED_PLAYERS_PER_SERVER);
        if entry.channels.is_empty() {
            self.remove(scope, entry.opaque_id);
            return Ok(());
        }

        if !self.servers.contains_key(&scope) && self.servers.len() >= MAX_TRACKED_SERVERS {
            // Evict the server scope with the oldest latest `updated_at_unix` to stay bounded.
            if let Some(evict_scope) = self.oldest_server_scope() {
                self.servers.remove(&evict_scope);
            }
        }

        entry.last_known_name = sanitize_block_display_name(&entry.last_known_name);
        let map = self.servers.entry(scope).or_default();
        if !map.contains_key(&entry.opaque_id) && map.len() >= effective_cap {
            return Err(BlockError::BlockListFull { cap: effective_cap });
        }
        if let Some(prev) = map.get(&entry.opaque_id) {
            if entry.blocked_at_unix == 0 {
                entry.blocked_at_unix = prev.blocked_at_unix;
            }
            if entry.last_known_name.is_empty() {
                entry.last_known_name = prev.last_known_name.clone();
            }
        }
        map.insert(entry.opaque_id, entry);
        Ok(())
    }

    /// Removes `(scope, opaque_id)` if present, pruning empty server scopes cleanly.
    pub fn remove(&mut self, scope: ServerBlockScope, opaque_id: OpaqueBlockId) -> bool {
        let Some(map) = self.servers.get_mut(&scope) else {
            return false;
        };
        let removed = map.remove(&opaque_id).is_some();
        if map.is_empty() {
            self.servers.remove(&scope);
        }
        removed
    }

    /// Removes all entries for `scope`.
    pub fn clear_server(&mut self, scope: ServerBlockScope) -> usize {
        self.servers.remove(&scope).map_or(0, |m| m.len())
    }

    /// Loads and validates a persisted JSON block store from `path` with strict byte and entry
    /// bounds. Never panics on corrupted, truncated, or oversized files.
    pub fn load_from_path(path: &Path) -> (Self, BlockStoreLoadReport) {
        let file = match File::open(path) {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return (
                    Self::new(),
                    BlockStoreLoadReport {
                        status: BlockStoreLoadStatus::NotFound,
                        loaded_servers: 0,
                        loaded_entries: 0,
                    },
                );
            }
            Err(err) => {
                return (
                    Self::new(),
                    BlockStoreLoadReport {
                        status: BlockStoreLoadStatus::CorruptedFallback {
                            reason: format!("I/O error reading block store: {err}"),
                        },
                        loaded_servers: 0,
                        loaded_entries: 0,
                    },
                );
            }
        };

        if let Ok(meta) = file.metadata()
            && meta.len() > MAX_BLOCK_STORE_BYTES as u64
        {
            return (
                Self::new(),
                BlockStoreLoadReport {
                    status: BlockStoreLoadStatus::OversizedRejected {
                        max_bytes: MAX_BLOCK_STORE_BYTES,
                    },
                    loaded_servers: 0,
                    loaded_entries: 0,
                },
            );
        }

        let mut raw = Vec::new();
        let read_limit = (MAX_BLOCK_STORE_BYTES + 1) as u64;
        if let Err(err) = file.take(read_limit).read_to_end(&mut raw) {
            return (
                Self::new(),
                BlockStoreLoadReport {
                    status: BlockStoreLoadStatus::CorruptedFallback {
                        reason: format!("failed to read block store: {err}"),
                    },
                    loaded_servers: 0,
                    loaded_entries: 0,
                },
            );
        }
        if raw.len() > MAX_BLOCK_STORE_BYTES {
            return (
                Self::new(),
                BlockStoreLoadReport {
                    status: BlockStoreLoadStatus::OversizedRejected {
                        max_bytes: MAX_BLOCK_STORE_BYTES,
                    },
                    loaded_servers: 0,
                    loaded_entries: 0,
                },
            );
        }

        let Ok(text) = std::str::from_utf8(&raw) else {
            return (
                Self::new(),
                BlockStoreLoadReport {
                    status: BlockStoreLoadStatus::CorruptedFallback {
                        reason: "block store is not valid UTF-8".to_owned(),
                    },
                    loaded_servers: 0,
                    loaded_entries: 0,
                },
            );
        };

        Self::parse_json_bounded(text)
    }

    /// Parses a JSON string into a bounded [`ClientBlockStore`], recovering valid entries and
    /// reporting any dropped/truncated items cleanly.
    pub fn parse_json_bounded(text: &str) -> (Self, BlockStoreLoadReport) {
        if text.len() > MAX_BLOCK_STORE_BYTES {
            return (
                Self::new(),
                BlockStoreLoadReport {
                    status: BlockStoreLoadStatus::OversizedRejected {
                        max_bytes: MAX_BLOCK_STORE_BYTES,
                    },
                    loaded_servers: 0,
                    loaded_entries: 0,
                },
            );
        }

        let root = match parse_json_value(text) {
            Ok(v) => v,
            Err(reason) => {
                return (
                    Self::new(),
                    BlockStoreLoadReport {
                        status: BlockStoreLoadStatus::CorruptedFallback { reason },
                        loaded_servers: 0,
                        loaded_entries: 0,
                    },
                );
            }
        };

        let JsonValue::Object(ref root_map) = root else {
            return (
                Self::new(),
                BlockStoreLoadReport {
                    status: BlockStoreLoadStatus::CorruptedFallback {
                        reason: "root JSON value must be an object".to_owned(),
                    },
                    loaded_servers: 0,
                    loaded_entries: 0,
                },
            );
        };

        if let Some(ver_val) = obj_get(root_map, "version") {
            match ver_val {
                JsonValue::Number(v) if *v == u64::from(BLOCK_STORE_SCHEMA_VERSION) => {}
                _ => {
                    return (
                        Self::new(),
                        BlockStoreLoadReport {
                            status: BlockStoreLoadStatus::CorruptedFallback {
                                reason: "unsupported or malformed block store schema version"
                                    .to_owned(),
                            },
                            loaded_servers: 0,
                            loaded_entries: 0,
                        },
                    );
                }
            }
        }

        let Some(JsonValue::Object(servers_obj)) = obj_get(root_map, "servers") else {
            return (
                Self::new(),
                BlockStoreLoadReport {
                    status: BlockStoreLoadStatus::CorruptedFallback {
                        reason: "missing 'servers' object in block store".to_owned(),
                    },
                    loaded_servers: 0,
                    loaded_entries: 0,
                },
            );
        };

        let mut store = Self::new();
        let mut dropped_entries = 0usize;
        let mut truncated_servers = false;
        let mut truncated_entries = false;
        let mut loaded_entries = 0usize;

        for (scope_str, entries_val) in servers_obj {
            let Some(scope) = ServerBlockScope::parse(scope_str) else {
                dropped_entries += 1;
                continue;
            };
            let JsonValue::Array(items) = entries_val else {
                dropped_entries += 1;
                continue;
            };
            if store.servers.len() >= MAX_TRACKED_SERVERS && !store.servers.contains_key(&scope) {
                truncated_servers = true;
                dropped_entries += items.len().max(1);
                continue;
            }

            let mut map: BTreeMap<OpaqueBlockId, ClientBlockEntry> = BTreeMap::new();
            for item in items {
                let JsonValue::Object(obj) = item else {
                    dropped_entries += 1;
                    continue;
                };
                let Some(JsonValue::String(opaque_str)) = obj_get(obj, "opaque_id") else {
                    dropped_entries += 1;
                    continue;
                };
                let Some(opaque_id) = OpaqueBlockId::parse(opaque_str) else {
                    dropped_entries += 1;
                    continue;
                };
                let channels = match obj_get(obj, "channels") {
                    Some(JsonValue::String(s)) => match s.parse::<BlockChannels>() {
                        Ok(ch) if !ch.is_empty() => ch,
                        _ => {
                            dropped_entries += 1;
                            continue;
                        }
                    },
                    Some(JsonValue::Number(n)) => match u8::try_from(*n)
                        .ok()
                        .and_then(BlockChannels::from_bits)
                    {
                        Some(ch) if !ch.is_empty() => ch,
                        _ => {
                            dropped_entries += 1;
                            continue;
                        }
                    },
                    _ => {
                        dropped_entries += 1;
                        continue;
                    }
                };
                let last_known_name = match obj_get(obj, "last_known_name") {
                    Some(JsonValue::String(s)) => sanitize_block_display_name(s),
                    _ => String::new(),
                };
                let blocked_at_unix = match obj_get(obj, "blocked_at") {
                    Some(JsonValue::Number(n)) => *n,
                    _ => 0,
                };
                let updated_at_unix = match obj_get(obj, "updated_at") {
                    Some(JsonValue::Number(n)) => *n,
                    _ => blocked_at_unix,
                };

                if let Some(existing) = map.get_mut(&opaque_id) {
                    if updated_at_unix >= existing.updated_at_unix {
                        *existing = ClientBlockEntry {
                            opaque_id,
                            channels,
                            last_known_name: if last_known_name.is_empty() {
                                existing.last_known_name.clone()
                            } else {
                                last_known_name
                            },
                            blocked_at_unix: if blocked_at_unix == 0 {
                                existing.blocked_at_unix
                            } else {
                                blocked_at_unix
                            },
                            updated_at_unix,
                        };
                    }
                    dropped_entries += 1;
                    continue;
                }

                if map.len() >= MAX_BLOCKED_PLAYERS_PER_SERVER {
                    truncated_entries = true;
                    dropped_entries += 1;
                    continue;
                }

                map.insert(
                    opaque_id,
                    ClientBlockEntry {
                        opaque_id,
                        channels,
                        last_known_name,
                        blocked_at_unix,
                        updated_at_unix,
                    },
                );
            }

            if !map.is_empty() {
                loaded_entries += map.len();
                store.servers.insert(scope, map);
            }
        }

        let loaded_servers = store.servers.len();
        let status = if dropped_entries > 0 || truncated_servers || truncated_entries {
            BlockStoreLoadStatus::Recovered {
                dropped_entries,
                truncated_servers,
                truncated_entries,
            }
        } else {
            BlockStoreLoadStatus::Clean
        };

        (
            store,
            BlockStoreLoadReport {
                status,
                loaded_servers,
                loaded_entries,
            },
        )
    }

    /// Serializes this store to deterministic, strict JSON.
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(256);
        out.push_str("{\n  \"version\": ");
        out.push_str(&BLOCK_STORE_SCHEMA_VERSION.to_string());
        out.push_str(",\n  \"servers\": {");
        if !self.servers.is_empty() {
            out.push('\n');
        }
        let total_servers = self.servers.len();
        for (s_idx, (scope, entries)) in self.servers.iter().enumerate() {
            out.push_str("    \"");
            out.push_str(&scope.to_prefixed_string());
            out.push_str("\": [\n");
            let total_entries = entries.len();
            for (e_idx, entry) in entries.values().enumerate() {
                out.push_str("      {\"opaque_id\": \"");
                out.push_str(&entry.opaque_id.to_prefixed_string());
                out.push_str("\", \"channels\": \"");
                out.push_str(entry.channels.as_str());
                out.push_str("\", \"last_known_name\": \"");
                push_json_escaped(&mut out, &entry.last_known_name);
                out.push_str("\", \"blocked_at\": ");
                out.push_str(&entry.blocked_at_unix.to_string());
                out.push_str(", \"updated_at\": ");
                out.push_str(&entry.updated_at_unix.to_string());
                out.push('}');
                if e_idx + 1 < total_entries {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str("    ]");
            if s_idx + 1 < total_servers {
                out.push(',');
            }
            out.push('\n');
        }
        if !self.servers.is_empty() {
            out.push_str("  }\n}\n");
        } else {
            out.push_str("}\n}\n");
        }
        out
    }

    /// Atomically persists this store to `path` (temp file + flush + sync + rename).
    pub fn save_to_path(&self, path: &Path) -> io::Result<()> {
        let serialized = self.to_json();
        if serialized.len() > MAX_BLOCK_STORE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "serialized block store exceeds maximum size ({} > {MAX_BLOCK_STORE_BYTES})",
                    serialized.len()
                ),
            ));
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!(
            "tmp.{}.{}",
            std::process::id(),
            TMP_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let write_res: io::Result<()> = (|| {
            let mut f = File::create(&tmp)?;
            f.write_all(serialized.as_bytes())?;
            f.flush()?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(())
    }

    fn oldest_server_scope(&self) -> Option<ServerBlockScope> {
        self.servers
            .iter()
            .min_by_key(|(_, entries)| {
                entries
                    .values()
                    .map(|e| e.updated_at_unix)
                    .max()
                    .unwrap_or(0)
            })
            .map(|(scope, _)| *scope)
    }
}

/// Live identity state for an online peer in the current server session.
#[derive(Clone, Debug, Eq, PartialEq)]
struct LivePeerIdentity {
    opaque_id: OpaqueBlockId,
    display_name: String,
}

/// Result of a local block mutation ready for network sync and voice-engine application.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BlockMutation {
    pub opaque_id: OpaqueBlockId,
    pub affected_player_id: Option<PlayerId>,
    pub channels: BlockChannels,
    pub wire_update: [u8; BLOCK_UPDATE_WIRE_SIZE],
}

/// Scoreboard row view-model carrying per-player block controls and badge state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScoreboardPlayerBlockState {
    pub player_id: PlayerId,
    pub opaque_id: Option<OpaqueBlockId>,
    pub display_name: String,
    pub channels: BlockChannels,
    pub can_block: bool,
    pub badge: &'static str,
}

/// Actions triggered by a player from the in-game Scoreboard overlay.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ScoreboardBlockAction {
    ToggleVoice(PlayerId),
    ToggleText(PlayerId),
    ToggleBoth(PlayerId),
    SetChannels(PlayerId, BlockChannels),
    Unblock(PlayerId),
}

/// Result of applying user edits from the Pause Menu Settings > "Blocked Players" page.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SettingsApplyResult {
    pub mutations: Vec<BlockMutation>,
    pub cleared_all_sync_chunks: Vec<Vec<u8>>,
    pub changed_voice_pids: Vec<PlayerId>,
}

/// Parsed F8 developer console block management command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BlockConsoleCommand {
    List,
    SetByPid {
        player_id: PlayerId,
        channels: BlockChannels,
    },
    SetByName {
        query: String,
        channels: BlockChannels,
    },
    UnblockByPid(PlayerId),
    UnblockByOpaque(OpaqueBlockId),
    UnblockByName(String),
    ClearAll,
}

/// Outcome returned by [`ClientBlockManager::execute_console_command`] for F8 console integration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConsoleBlockCommandOutcome {
    /// Human-readable English console feedback lines.
    pub lines: Vec<String>,
    /// Optional single-target `EVENT_PLAYER_BLOCK_UPDATE` payload to transmit to the server.
    pub wire_update: Option<Vec<u8>>,
    /// Optional `EVENT_PLAYER_BLOCK_SYNC` chunks (`blocks clear`) to transmit to the server.
    pub wire_sync_chunks: Vec<Vec<u8>>,
    /// Whether Pause Menu Settings > "Blocked Players" page should be refreshed.
    pub refresh_settings_page: bool,
}

/// Parses F8 console commands:
/// - `block <pid|name> [voice|text|both]`
/// - `unblock <pid|name|blk:...>`
/// - `blocks [clear]`
pub fn parse_block_console_command(cmd: &str, args: &str) -> Result<BlockConsoleCommand, String> {
    let trimmed = args.trim();
    match cmd.trim().to_ascii_lowercase().as_str() {
        "blocks" | "blocklist" => {
            if trimmed.eq_ignore_ascii_case("clear") {
                Ok(BlockConsoleCommand::ClearAll)
            } else {
                Ok(BlockConsoleCommand::List)
            }
        }
        "block" => {
            if trimmed.is_empty() {
                return Err("USAGE: BLOCK <PID|NAME> [VOICE|TEXT|BOTH]".to_owned());
            }
            let tokens: Vec<&str> = trimmed.split_whitespace().collect();
            let (target_tokens, channels) = if tokens.len() >= 2
                && let Ok(ch) = tokens[tokens.len() - 1].parse::<BlockChannels>()
            {
                (&tokens[..tokens.len() - 1], ch)
            } else {
                (&tokens[..], BlockChannels::BOTH)
            };
            if target_tokens.len() == 1 {
                let raw = target_tokens[0];
                if raw.chars().all(|c| c.is_ascii_digit()) {
                    let pid_num = raw
                        .parse::<u16>()
                        .map_err(|_| "BLOCK ERROR: INVALID PLAYER ID".to_owned())?;
                    let player_id = PlayerId(pid_num);
                    if !player_id.is_valid() {
                        return Err("BLOCK ERROR: PLAYER ID MUST BE NON-ZERO".to_owned());
                    }
                    return Ok(BlockConsoleCommand::SetByPid {
                        player_id,
                        channels,
                    });
                }
            }
            let query = target_tokens.join(" ");
            if query.is_empty() {
                return Err("USAGE: BLOCK <PID|NAME> [VOICE|TEXT|BOTH]".to_owned());
            }
            Ok(BlockConsoleCommand::SetByName { query, channels })
        }
        "unblock" => {
            if trimmed.is_empty() {
                return Err("USAGE: UNBLOCK <PID|NAME|BLK:...>".to_owned());
            }
            if let Some(opaque) = OpaqueBlockId::parse(trimmed) {
                return Ok(BlockConsoleCommand::UnblockByOpaque(opaque));
            }
            if trimmed.chars().all(|c| c.is_ascii_digit()) {
                let pid_num = trimmed
                    .parse::<u16>()
                    .map_err(|_| "UNBLOCK ERROR: INVALID PLAYER ID".to_owned())?;
                let player_id = PlayerId(pid_num);
                if !player_id.is_valid() {
                    return Err("UNBLOCK ERROR: PLAYER ID MUST BE NON-ZERO".to_owned());
                }
                return Ok(BlockConsoleCommand::UnblockByPid(player_id));
            }
            Ok(BlockConsoleCommand::UnblockByName(trimmed.to_owned()))
        }
        _ => Err(format!("UNKNOWN BLOCK COMMAND: {cmd}")),
    }
}

/// Complete client-side player blocking controller combining persistent multi-server storage,
/// live session roster resolution, O(1) voice/chat filtering, Settings tab, and Scoreboard actions.
pub struct ClientBlockManager {
    store: ClientBlockStore,
    storage_path: Option<PathBuf>,
    active_server: Option<ServerBlockScope>,
    local_player_id: PlayerId,
    local_opaque_id: Option<OpaqueBlockId>,
    max_blocks_per_server: usize,
    needs_initial_sync: bool,

    // Strictly live-session maps (wiped per peer on `on_peer_left` and globally on `on_disconnected`).
    pid_to_peer: HashMap<PlayerId, LivePeerIdentity>,
    opaque_to_pid: HashMap<OpaqueBlockId, PlayerId>,
    active_by_pid: HashMap<PlayerId, BlockChannels>,
}

impl Default for ClientBlockManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientBlockManager {
    /// Creates an in-memory block manager with no backing file configured yet.
    pub fn new() -> Self {
        Self {
            store: ClientBlockStore::new(),
            storage_path: None,
            active_server: None,
            local_player_id: PlayerId::NONE,
            local_opaque_id: None,
            max_blocks_per_server: MAX_BLOCKED_PLAYERS_PER_SERVER,
            needs_initial_sync: true,
            pid_to_peer: HashMap::new(),
            opaque_to_pid: HashMap::new(),
            active_by_pid: HashMap::new(),
        }
    }

    /// Loads `<data_mp_dir>\player_blocks.json` safely, returning both the manager and load report.
    pub fn load_or_default(data_mp_dir: &Path) -> (Self, BlockStoreLoadReport) {
        Self::load_from_file(data_mp_dir.join(PLAYER_BLOCKS_FILENAME))
    }

    /// Loads a specific block store file path safely.
    pub fn load_from_file(path: PathBuf) -> (Self, BlockStoreLoadReport) {
        let (store, report) = ClientBlockStore::load_from_path(&path);
        let mgr = Self {
            store,
            storage_path: Some(path),
            active_server: None,
            local_player_id: PlayerId::NONE,
            local_opaque_id: None,
            max_blocks_per_server: MAX_BLOCKED_PLAYERS_PER_SERVER,
            needs_initial_sync: true,
            pid_to_peer: HashMap::new(),
            opaque_to_pid: HashMap::new(),
            active_by_pid: HashMap::new(),
        };
        (mgr, report)
    }

    /// Overrides the per-server cap (clamped to `1..=MAX_BLOCKED_PLAYERS_PER_SERVER`, useful for tests).
    pub fn set_max_blocks_per_server(&mut self, cap: usize) {
        self.max_blocks_per_server = cap.clamp(1, MAX_BLOCKED_PLAYERS_PER_SERVER);
    }

    /// Returns the currently active server scope, if connected.
    #[inline]
    pub const fn active_server(&self) -> Option<ServerBlockScope> {
        self.active_server
    }

    /// Returns the configured backing file path, if any.
    #[inline]
    pub fn storage_path(&self) -> Option<&Path> {
        self.storage_path.as_deref()
    }

    /// Returns a read-only view of the underlying persisted store.
    #[inline]
    pub fn store(&self) -> &ClientBlockStore {
        &self.store
    }

    /// Records the local player's numeric `PlayerId` even if the server's `ServerBlockScope`
    /// arrives slightly later in the initial `EVENT_PLAYER_BLOCK_ROSTER` snapshot.
    #[inline]
    pub fn set_local_player_id(&mut self, local_player_id: PlayerId) {
        self.local_player_id = local_player_id;
    }

    /// Transitions the manager into a newly connected server session, clearing any transient
    /// numeric `PlayerId` bindings from prior sessions.
    pub fn on_connected(&mut self, server_scope: ServerBlockScope, local_player_id: PlayerId) {
        self.pid_to_peer.clear();
        self.opaque_to_pid.clear();
        self.active_by_pid.clear();
        self.active_server = Some(server_scope);
        self.local_player_id = local_player_id;
        self.local_opaque_id = None;
        self.needs_initial_sync = true;
    }

    /// Ends the active server session, clearing all live numeric `PlayerId` mappings while keeping
    /// all persisted server-scoped [`OpaqueBlockId`] blocks intact.
    pub fn on_disconnected(&mut self) {
        self.pid_to_peer.clear();
        self.opaque_to_pid.clear();
        self.active_by_pid.clear();
        self.active_server = None;
        self.local_player_id = PlayerId::NONE;
        self.local_opaque_id = None;
        self.needs_initial_sync = false;
    }

    /// Decodes and applies an incoming [`EVENT_PLAYER_BLOCK_ROSTER`] payload from the server.
    /// Returns the list of `PlayerId`s touched so the caller can sync [`LiveAudioEngine`].
    pub fn apply_roster_payload(
        &mut self,
        payload: &[u8],
        now_unix: u64,
    ) -> Result<Vec<PlayerId>, BlockError> {
        let packet = decode_block_roster(payload)?;
        Ok(self.apply_roster_packet(&packet, now_unix))
    }

    /// Applies a decoded [`BlockRosterPacket`], updating live `PlayerId -> OpaqueBlockId` bindings
    /// and re-arming O(1) active blocks for any blocked players who are present.
    pub fn apply_roster_packet(
        &mut self,
        packet: &BlockRosterPacket,
        now_unix: u64,
    ) -> Vec<PlayerId> {
        if self.active_server != Some(packet.server_scope) {
            self.pid_to_peer.clear();
            self.opaque_to_pid.clear();
            self.active_by_pid.clear();
            self.active_server = Some(packet.server_scope);
            self.needs_initial_sync = true;
        } else if packet.full_snapshot {
            self.pid_to_peer.clear();
            self.opaque_to_pid.clear();
            self.active_by_pid.clear();
        }

        let mut touched = Vec::with_capacity(packet.peers.len());
        for peer in &packet.peers {
            let _ = self.on_peer_joined(
                peer.player_id,
                peer.opaque_id,
                &peer.display_name,
                now_unix,
            );
            touched.push(peer.player_id);
        }
        touched
    }

    /// Binds an online peer's numeric `player_id` to their server-scoped `opaque_id` and
    /// immediately activates any persisted block channels for that `opaque_id` in O(1).
    pub fn on_peer_joined(
        &mut self,
        player_id: PlayerId,
        opaque_id: OpaqueBlockId,
        display_name: &str,
        now_unix: u64,
    ) -> BlockChannels {
        if !player_id.is_valid() {
            return BlockChannels::NONE;
        }
        // Defensively clear any prior occupant of `player_id` so numeric ID reuse never leaks!
        self.on_peer_left(player_id);

        // If the same opaque identity reconnected before its previous PlayerId departure arrived,
        // unbind the stale PlayerId cleanly.
        if let Some(old_pid) = self.opaque_to_pid.remove(&opaque_id) {
            self.pid_to_peer.remove(&old_pid);
            self.active_by_pid.remove(&old_pid);
        }

        let clean_name = sanitize_block_display_name(display_name);
        if player_id == self.local_player_id {
            self.local_opaque_id = Some(opaque_id);
            self.pid_to_peer.insert(
                player_id,
                LivePeerIdentity {
                    opaque_id,
                    display_name: clean_name,
                },
            );
            self.opaque_to_pid.insert(opaque_id, player_id);
            self.active_by_pid.remove(&player_id);
            // Scrub any hand-edited/corrupted self-block entry from the active server store.
            if let Some(scope) = self.active_server
                && self.store.remove(scope, opaque_id)
            {
                let _ = self.persist_if_configured();
            }
            return BlockChannels::NONE;
        }

        self.pid_to_peer.insert(
            player_id,
            LivePeerIdentity {
                opaque_id,
                display_name: clean_name.clone(),
            },
        );
        self.opaque_to_pid.insert(opaque_id, player_id);

        let Some(scope) = self.active_server else {
            return BlockChannels::NONE;
        };

        let mut name_updated = false;
        let active_channels = if let Some(entry) = self
            .store
            .servers
            .get_mut(&scope)
            .and_then(|m| m.get_mut(&opaque_id))
        {
            if !clean_name.is_empty() && entry.last_known_name != clean_name {
                entry.last_known_name = clean_name;
                entry.updated_at_unix = now_unix.max(entry.updated_at_unix);
                name_updated = true;
            }
            entry.channels
        } else {
            BlockChannels::NONE
        };

        if name_updated {
            let _ = self.persist_if_configured();
        }

        if active_channels.is_empty() {
            self.active_by_pid.remove(&player_id);
        } else {
            self.active_by_pid.insert(player_id, active_channels);
        }
        active_channels
    }

    /// Updates a live peer's display name (e.g., character rename or nickname change) without
    /// weakening or clearing any active block. Returns `true` if a persisted block entry's
    /// display label was refreshed.
    pub fn on_peer_renamed(
        &mut self,
        player_id: PlayerId,
        new_display_name: &str,
        now_unix: u64,
    ) -> bool {
        let clean = sanitize_block_display_name(new_display_name);
        let Some(peer) = self.pid_to_peer.get_mut(&player_id) else {
            return false;
        };
        peer.display_name = clean.clone();
        let opaque_id = peer.opaque_id;

        let Some(scope) = self.active_server else {
            return false;
        };
        if let Some(entry) = self
            .store
            .servers
            .get_mut(&scope)
            .and_then(|m| m.get_mut(&opaque_id))
            && !clean.is_empty()
            && entry.last_known_name != clean
        {
            entry.last_known_name = clean;
            entry.updated_at_unix = now_unix.max(entry.updated_at_unix);
            let _ = self.persist_if_configured();
            return true;
        }
        false
    }

    /// Scrubs `player_id` from all live session maps on disconnect while preserving any persisted
    /// [`OpaqueBlockId`] block entry.
    pub fn on_peer_left(&mut self, player_id: PlayerId) {
        if let Some(peer) = self.pid_to_peer.remove(&player_id)
            && self.opaque_to_pid.get(&peer.opaque_id) == Some(&player_id)
        {
            self.opaque_to_pid.remove(&peer.opaque_id);
        }
        self.active_by_pid.remove(&player_id);
    }

    /// Handles a peer departure alongside [`LiveAudioEngine`]: clears numeric `PlayerId` mute
    /// state on real disconnect so a new player inheriting `player_id` is never muted.
    pub fn on_peer_left_with_voice(
        &mut self,
        player_id: PlayerId,
        routing_change: bool,
        voice: &mut LiveAudioEngine,
    ) {
        if !routing_change {
            self.on_peer_left(player_id);
        }
        voice.remove_speaker(player_id, routing_change);
    }

    /// O(1) hot-path check: returns `true` when incoming voice audio from `speaker_id` must be
    /// suppressed.
    #[inline]
    pub fn should_block_voice(&self, speaker_id: PlayerId) -> bool {
        if !speaker_id.is_valid() || speaker_id == self.local_player_id {
            return false;
        }
        self.active_by_pid
            .get(&speaker_id)
            .is_some_and(|ch| ch.blocks_voice())
    }

    /// O(1) hot-path check: returns `true` when incoming text chat from `origin` must be
    /// suppressed. Essential notices (`System`, `AdminAnnouncement`, `EssentialBroadcast`) ALWAYS
    /// return `false`.
    #[inline]
    pub fn should_block_text(&self, origin: MessageOrigin) -> bool {
        if origin.is_essential() {
            return false;
        }
        let Some(sender_id) = origin.blockable_player() else {
            return false;
        };
        if sender_id == self.local_player_id {
            return false;
        }
        self.active_by_pid
            .get(&sender_id)
            .is_some_and(|ch| ch.blocks_text())
    }

    /// Drops voice frames from voice-blocked speakers in O(N) before they enter
    /// [`LiveAudioEngine::ingest_rx_frames`], conserving Opus decoder slots.
    pub fn filter_incoming_voice_frames(&self, frames: Vec<VoiceFrame>) -> Vec<VoiceFrame> {
        if self.active_by_pid.is_empty() {
            return frames;
        }
        frames
            .into_iter()
            .filter(|f| !self.should_block_voice(f.speaker_id))
            .collect()
    }

    /// Synchronizes a single online peer's hard `F06` voice-block state into [`LiveAudioEngine`].
    #[inline]
    pub fn sync_voice_engine_peer(&self, voice: &mut LiveAudioEngine, player_id: PlayerId) {
        if player_id.is_valid() {
            voice.set_player_blocked(player_id, self.should_block_voice(player_id));
        }
    }

    /// Synchronizes all currently known online peers' hard `F06` voice-block states into [`LiveAudioEngine`].
    pub fn sync_voice_engine_all(&self, voice: &mut LiveAudioEngine) {
        for &pid in self.pid_to_peer.keys() {
            if pid != self.local_player_id {
                voice.set_player_blocked(pid, self.should_block_voice(pid));
            }
        }
    }

    /// Sets `channels` for an online player identified by numeric `target_pid`.
    ///
    /// Rejects self-blocking and rejects unknown/offline `target_pid`s (never creates a fragile
    /// numeric-ID-only block).
    pub fn set_block_for_player(
        &mut self,
        target_pid: PlayerId,
        channels: BlockChannels,
        now_unix: u64,
    ) -> Result<BlockMutation, BlockError> {
        if !target_pid.is_valid() {
            return Err(BlockError::InvalidPlayerId);
        }
        if target_pid == self.local_player_id {
            return Err(BlockError::CannotBlockSelf);
        }
        let Some(peer) = self.pid_to_peer.get(&target_pid).cloned() else {
            return Err(BlockError::UnknownPlayer(target_pid));
        };
        self.set_block_for_opaque(peer.opaque_id, &peer.display_name, channels, now_unix)
    }

    /// Sets `channels` for `target_opaque` on the active server, updates O(1) live filter maps,
    /// atomically persists to disk if configured, and returns a [`BlockMutation`] containing the
    /// pre-encoded [`EVENT_PLAYER_BLOCK_UPDATE`] wire payload.
    pub fn set_block_for_opaque(
        &mut self,
        target_opaque: OpaqueBlockId,
        display_name: &str,
        channels: BlockChannels,
        now_unix: u64,
    ) -> Result<BlockMutation, BlockError> {
        if self.local_opaque_id == Some(target_opaque) {
            return Err(BlockError::CannotBlockSelf);
        }
        let Some(scope) = self.active_server else {
            return Err(BlockError::InvalidServerScope);
        };

        if channels.is_empty() {
            self.store.remove(scope, target_opaque);
        } else {
            let live_name = self
                .opaque_to_pid
                .get(&target_opaque)
                .and_then(|pid| self.pid_to_peer.get(pid))
                .map(|p| p.display_name.as_str())
                .unwrap_or("");
            let chosen_name = if !display_name.trim().is_empty() {
                display_name
            } else {
                live_name
            };
            self.store.upsert(
                scope,
                ClientBlockEntry {
                    opaque_id: target_opaque,
                    channels,
                    last_known_name: sanitize_block_display_name(chosen_name),
                    blocked_at_unix: now_unix,
                    updated_at_unix: now_unix,
                },
                self.max_blocks_per_server,
            )?;
        }

        let affected_player_id = self.opaque_to_pid.get(&target_opaque).copied();
        if let Some(pid) = affected_player_id {
            if channels.is_empty() {
                self.active_by_pid.remove(&pid);
            } else {
                self.active_by_pid.insert(pid, channels);
            }
        }

        let _ = self.persist_if_configured();

        Ok(BlockMutation {
            opaque_id: target_opaque,
            affected_player_id,
            channels,
            wire_update: encode_block_update(BlockUpdatePacket {
                opaque_id: target_opaque,
                channels,
            }),
        })
    }

    /// Clears every block for the active server, updates live O(1) maps, persists atomically,
    /// and returns the empty `full_replace` [`EVENT_PLAYER_BLOCK_SYNC`] payload(s) for the server.
    pub fn clear_active_server_blocks(&mut self) -> (Vec<PlayerId>, Vec<Vec<u8>>) {
        let affected_pids: Vec<PlayerId> = self.active_by_pid.keys().copied().collect();
        self.active_by_pid.clear();
        if let Some(scope) = self.active_server {
            self.store.clear_server(scope);
            let _ = self.persist_if_configured();
        }
        (affected_pids, encode_block_sync_chunks(true, &[]))
    }

    /// Encodes the client's persisted blocks for the active server into MTU-safe
    /// [`EVENT_PLAYER_BLOCK_SYNC`] chunks (`full_replace = true`).
    pub fn build_sync_chunks_for_active_server(&self) -> Vec<Vec<u8>> {
        let entries: Vec<BlockSyncEntry> = self
            .active_server_entries()
            .into_iter()
            .map(|e| BlockSyncEntry {
                opaque_id: e.opaque_id,
                channels: e.channels,
            })
            .collect();
        encode_block_sync_chunks(true, &entries)
    }

    /// Encodes the client's persisted blocks for the active server as non-destructive merge chunks
    /// (`full_replace = false`). Returns an empty `Vec` when the client has no local blocks for
    /// the active server so a fresh client never wipes server-side SQLite blocks.
    pub fn build_merge_sync_chunks_for_active_server(&self) -> Vec<Vec<u8>> {
        let entries: Vec<BlockSyncEntry> = self
            .active_server_entries()
            .into_iter()
            .map(|e| BlockSyncEntry {
                opaque_id: e.opaque_id,
                channels: e.channels,
            })
            .collect();
        if entries.is_empty() {
            return Vec::new();
        }
        encode_block_sync_chunks(false, &entries)
    }

    /// One-shot connect helper: on the first roster arrival after [`Self::on_connected`], returns
    /// non-destructive merge sync chunks (`full_replace = false`) for any local persisted blocks
    /// and clears the pending initial-sync flag so subsequent incremental roster updates do not
    /// re-sync. Returns an empty `Vec` when already synced or when the local store is empty.
    pub fn take_initial_sync_chunks(&mut self) -> Vec<Vec<u8>> {
        if !self.needs_initial_sync || self.active_server.is_none() {
            return Vec::new();
        }
        self.needs_initial_sync = false;
        self.build_merge_sync_chunks_for_active_server()
    }

    /// Applies a server-pushed [`EVENT_PLAYER_BLOCK_SYNC`] payload into the active server scope.
    pub fn apply_server_sync_payload(
        &mut self,
        payload: &[u8],
        now_unix: u64,
    ) -> Result<Vec<PlayerId>, BlockError> {
        let packet = decode_block_sync(payload)?;
        Ok(self.apply_server_sync_packet(&packet, now_unix))
    }

    /// Merges a decoded server [`BlockSyncPacket`] into the active server scope and refreshes
    /// O(1) active filter maps, returning all online `PlayerId`s whose voice state should sync.
    pub fn apply_server_sync_packet(
        &mut self,
        packet: &BlockSyncPacket,
        now_unix: u64,
    ) -> Vec<PlayerId> {
        let Some(scope) = self.active_server else {
            return Vec::new();
        };
        let mut touched: Vec<PlayerId> = self.active_by_pid.keys().copied().collect();
        if packet.full_replace {
            self.store.clear_server(scope);
            self.active_by_pid.clear();
        }
        for entry in &packet.entries {
            if self.local_opaque_id == Some(entry.opaque_id) || entry.channels.is_empty() {
                continue;
            }
            let live_name = self
                .opaque_to_pid
                .get(&entry.opaque_id)
                .and_then(|pid| self.pid_to_peer.get(pid))
                .map(|p| p.display_name.clone())
                .unwrap_or_default();
            if self
                .store
                .upsert(
                    scope,
                    ClientBlockEntry {
                        opaque_id: entry.opaque_id,
                        channels: entry.channels,
                        last_known_name: live_name,
                        blocked_at_unix: now_unix,
                        updated_at_unix: now_unix,
                    },
                    self.max_blocks_per_server,
                )
                .is_err()
            {
                break;
            }
            if let Some(&pid) = self.opaque_to_pid.get(&entry.opaque_id) {
                self.active_by_pid.insert(pid, entry.channels);
                if !touched.contains(&pid) {
                    touched.push(pid);
                }
            }
        }
        let _ = self.persist_if_configured();
        touched
    }

    /// Returns all persisted block entries for the active server sorted by display name then ID.
    pub fn active_server_entries(&self) -> Vec<ClientBlockEntry> {
        let Some(scope) = self.active_server else {
            return Vec::new();
        };
        let mut entries: Vec<ClientBlockEntry> = self
            .store
            .entries_for_server(scope)
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        entries.sort_by(|a, b| {
            a.last_known_name
                .to_ascii_lowercase()
                .cmp(&b.last_known_name.to_ascii_lowercase())
                .then_with(|| a.opaque_id.cmp(&b.opaque_id))
        });
        entries
    }

    /// Builds Scoreboard view-model rows for every connected peer, exposing current block state
    /// and whether blocking is allowed (`false` for local player or unresolved peer identity).
    pub fn scoreboard_entries(
        &self,
        peers: &[(PlayerId, String)],
    ) -> Vec<ScoreboardPlayerBlockState> {
        peers
            .iter()
            .map(|(pid, fallback_name)| {
                let live = self.pid_to_peer.get(pid);
                let opaque_id = live.map(|p| p.opaque_id);
                let display_name = live
                    .map(|p| p.display_name.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| sanitize_block_display_name(fallback_name));
                let channels = self
                    .active_by_pid
                    .get(pid)
                    .copied()
                    .unwrap_or(BlockChannels::NONE);
                let can_block =
                    pid.is_valid() && *pid != self.local_player_id && opaque_id.is_some();
                ScoreboardPlayerBlockState {
                    player_id: *pid,
                    opaque_id,
                    display_name,
                    channels,
                    can_block,
                    badge: channels.scoreboard_badge(),
                }
            })
            .collect()
    }

    /// Executes a Scoreboard block action (`ToggleVoice`, `ToggleText`, `ToggleBoth`,
    /// `SetChannels`, `Unblock`) and returns the resulting [`BlockMutation`].
    pub fn apply_scoreboard_action(
        &mut self,
        action: ScoreboardBlockAction,
        now_unix: u64,
    ) -> Result<BlockMutation, BlockError> {
        match action {
            ScoreboardBlockAction::ToggleVoice(pid) => {
                let current = self
                    .active_by_pid
                    .get(&pid)
                    .copied()
                    .unwrap_or(BlockChannels::NONE);
                self.set_block_for_player(pid, current.toggle_voice(), now_unix)
            }
            ScoreboardBlockAction::ToggleText(pid) => {
                let current = self
                    .active_by_pid
                    .get(&pid)
                    .copied()
                    .unwrap_or(BlockChannels::NONE);
                self.set_block_for_player(pid, current.toggle_text(), now_unix)
            }
            ScoreboardBlockAction::ToggleBoth(pid) => {
                let current = self
                    .active_by_pid
                    .get(&pid)
                    .copied()
                    .unwrap_or(BlockChannels::NONE);
                let next = if current.blocks_both() {
                    BlockChannels::NONE
                } else {
                    BlockChannels::BOTH
                };
                self.set_block_for_player(pid, next, now_unix)
            }
            ScoreboardBlockAction::SetChannels(pid, channels) => {
                self.set_block_for_player(pid, channels, now_unix)
            }
            ScoreboardBlockAction::Unblock(pid) => {
                self.set_block_for_player(pid, BlockChannels::NONE, now_unix)
            }
        }
    }

    /// Returns `(can_block, voice_blocked, text_blocked)` for a Scoreboard player row (`M2-F06-03`),
    /// ready to inject into `scoreboard:open` JSON payloads in `runtime.rs`.
    #[inline]
    pub fn scoreboard_player_block_flags(&self, player_id: PlayerId) -> (bool, bool, bool) {
        let can_block = player_id.is_valid()
            && player_id != self.local_player_id
            && self.pid_to_peer.contains_key(&player_id);
        let channels = self
            .active_by_pid
            .get(&player_id)
            .copied()
            .unwrap_or(BlockChannels::NONE);
        (can_block, channels.blocks_voice(), channels.blocks_text())
    }

    /// Handles Scoreboard NUI callbacks (`blocks:toggleVoice`, `blocks:toggleText`,
    /// `blocks:toggleBoth`, `blocks:unblock`), immediately synchronizing active voice playback
    /// (`voice.remove_speaker(target_pid, false)` when newly muted + `sync_voice_engine_peer`)
    /// and returning the [`BlockMutation`] containing the `EVENT_PLAYER_BLOCK_UPDATE` payload (`M2-F06-03`).
    pub fn handle_scoreboard_nui_callback(
        &mut self,
        callback_name: &str,
        target_pid: PlayerId,
        voice: Option<&mut LiveAudioEngine>,
        now_unix: u64,
    ) -> Result<Option<BlockMutation>, BlockError> {
        let action = match callback_name {
            "blocks:toggleVoice" => ScoreboardBlockAction::ToggleVoice(target_pid),
            "blocks:toggleText" => ScoreboardBlockAction::ToggleText(target_pid),
            "blocks:toggleBoth" => ScoreboardBlockAction::ToggleBoth(target_pid),
            "blocks:unblock" => ScoreboardBlockAction::Unblock(target_pid),
            _ => return Ok(None),
        };
        let mutation = self.apply_scoreboard_action(action, now_unix)?;
        if let Some(audio) = voice {
            if mutation.channels.blocks_voice() {
                audio.remove_speaker(target_pid, false);
            }
            self.sync_voice_engine_peer(audio, target_pid);
        }
        Ok(Some(mutation))
    }

    /// Resolves an online non-local player by display name (case-insensitive exact match first,
    /// then unique prefix match) for F8 console `block <name>` commands (`M2-F06-04`).
    pub fn resolve_online_player_by_name(&self, query: &str) -> Result<PlayerId, String> {
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Err("PLAYER NAME CANNOT BE EMPTY".to_owned());
        }
        let mut exact: Vec<PlayerId> = Vec::new();
        let mut prefix: Vec<PlayerId> = Vec::new();
        for (&pid, peer) in &self.pid_to_peer {
            if pid == self.local_player_id {
                continue;
            }
            let lower = peer.display_name.to_ascii_lowercase();
            if lower == needle {
                exact.push(pid);
            } else if lower.starts_with(&needle) {
                prefix.push(pid);
            }
        }
        if exact.len() == 1 {
            return Ok(exact[0]);
        }
        if exact.len() > 1 {
            return Err(format!(
                "MORE THAN ONE PLAYER IS NAMED '{query}'. USE THE PLAYER ID INSTEAD"
            ));
        }
        if prefix.len() == 1 {
            return Ok(prefix[0]);
        }
        if prefix.len() > 1 {
            return Err(format!(
                "MORE THAN ONE PLAYER STARTS WITH '{query}'. USE THE PLAYER ID INSTEAD"
            ));
        }
        Err(format!("NO ONLINE PLAYER MATCHING '{query}'"))
    }

    /// Resolves a blocked entry on the active server by last-known display name for `unblock <name>`.
    pub fn resolve_blocked_opaque_by_name(&self, query: &str) -> Result<OpaqueBlockId, String> {
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Err("PLAYER NAME CANNOT BE EMPTY".to_owned());
        }
        let entries = self.active_server_entries();
        let mut exact: Vec<OpaqueBlockId> = Vec::new();
        let mut prefix: Vec<OpaqueBlockId> = Vec::new();
        for entry in &entries {
            let lower = entry.last_known_name.to_ascii_lowercase();
            if lower == needle {
                exact.push(entry.opaque_id);
            } else if lower.starts_with(&needle) {
                prefix.push(entry.opaque_id);
            }
        }
        if exact.len() == 1 {
            return Ok(exact[0]);
        }
        if exact.len() > 1 {
            return Err(format!(
                "MORE THAN ONE BLOCKED PLAYER IS NAMED '{query}'. USE `blocks`, THEN `unblock blk:...`"
            ));
        }
        if prefix.len() == 1 {
            return Ok(prefix[0]);
        }
        if prefix.len() > 1 {
            return Err(format!(
                "MORE THAN ONE BLOCKED PLAYER STARTS WITH '{query}'. USE `blocks`, THEN `unblock blk:...`"
            ));
        }
        Err(format!("NO BLOCKED PLAYER MATCHING '{query}'"))
    }

    /// Executes an F8 console command (`block`, `unblock`, `blocks`) end-to-end (`M2-F06-04`),
    /// updating persistent storage, syncing [`LiveAudioEngine`], and returning wire payloads and
    /// console feedback lines ready for `runtime.rs`.
    pub fn execute_console_command(
        &mut self,
        cmd: &str,
        args: &str,
        mut voice: Option<&mut LiveAudioEngine>,
        now_unix: u64,
    ) -> ConsoleBlockCommandOutcome {
        let parsed = match parse_block_console_command(cmd, args) {
            Ok(p) => p,
            Err(err) => {
                return ConsoleBlockCommandOutcome {
                    lines: vec![err],
                    wire_update: None,
                    wire_sync_chunks: Vec::new(),
                    refresh_settings_page: false,
                };
            }
        };
        match parsed {
            BlockConsoleCommand::List => {
                let entries = self.active_server_entries();
                if entries.is_empty() {
                    return ConsoleBlockCommandOutcome {
                        lines: vec!["No players blocked on this server.".to_owned()],
                        wire_update: None,
                        wire_sync_chunks: Vec::new(),
                        refresh_settings_page: false,
                    };
                }
                let mut lines = Vec::with_capacity(entries.len() + 1);
                lines.push(format!("Blocked players on this server ({}):", entries.len()));
                for entry in entries {
                    let online = match self.opaque_to_pid.get(&entry.opaque_id) {
                        Some(pid) => format!(" [Online #{pid}]"),
                        None => String::new(),
                    };
                    let name = if entry.last_known_name.is_empty() {
                        "Unknown Player"
                    } else {
                        entry.last_known_name.as_str()
                    };
                    lines.push(format!(
                        "  {name}{online} ({}) -> {}",
                        entry.opaque_id,
                        entry.channels.settings_label()
                    ));
                }
                ConsoleBlockCommandOutcome {
                    lines,
                    wire_update: None,
                    wire_sync_chunks: Vec::new(),
                    refresh_settings_page: false,
                }
            }
            BlockConsoleCommand::SetByPid {
                player_id,
                channels,
            } => self.finish_console_pid_mutation(player_id, channels, voice.as_deref_mut(), now_unix),
            BlockConsoleCommand::SetByName { query, channels } => {
                match self.resolve_online_player_by_name(&query) {
                    Ok(pid) => self.finish_console_pid_mutation(
                        pid,
                        channels,
                        voice.as_deref_mut(),
                        now_unix,
                    ),
                    Err(err) => ConsoleBlockCommandOutcome {
                        lines: vec![err],
                        wire_update: None,
                        wire_sync_chunks: Vec::new(),
                        refresh_settings_page: false,
                    },
                }
            }
            BlockConsoleCommand::UnblockByPid(player_id) => {
                self.finish_console_pid_mutation(
                    player_id,
                    BlockChannels::NONE,
                    voice.as_deref_mut(),
                    now_unix,
                )
            }
            BlockConsoleCommand::UnblockByOpaque(opaque_id) => {
                match self.set_block_for_opaque(opaque_id, "", BlockChannels::NONE, now_unix) {
                    Ok(m) => {
                        if let (Some(audio), Some(pid)) = (voice.as_deref_mut(), m.affected_player_id) {
                            self.sync_voice_engine_peer(audio, pid);
                        }
                        ConsoleBlockCommandOutcome {
                            lines: vec![format!("Unblocked {opaque_id}.")],
                            wire_update: Some(m.wire_update.to_vec()),
                            wire_sync_chunks: Vec::new(),
                            refresh_settings_page: true,
                        }
                    }
                    Err(err) => ConsoleBlockCommandOutcome {
                        lines: vec![format!("UNBLOCK ERROR: {err}")],
                        wire_update: None,
                        wire_sync_chunks: Vec::new(),
                        refresh_settings_page: false,
                    },
                }
            }
            BlockConsoleCommand::UnblockByName(query) => {
                // Check online peers first, then offline blocked entries by last-known name.
                if let Ok(pid) = self.resolve_online_player_by_name(&query) {
                    return self.finish_console_pid_mutation(
                        pid,
                        BlockChannels::NONE,
                        voice.as_deref_mut(),
                        now_unix,
                    );
                }
                match self.resolve_blocked_opaque_by_name(&query) {
                    Ok(opaque_id) => match self.set_block_for_opaque(
                        opaque_id,
                        "",
                        BlockChannels::NONE,
                        now_unix,
                    ) {
                        Ok(m) => {
                            if let (Some(audio), Some(pid)) =
                                (voice.as_deref_mut(), m.affected_player_id)
                            {
                                self.sync_voice_engine_peer(audio, pid);
                            }
                            ConsoleBlockCommandOutcome {
                                lines: vec![format!("Unblocked '{query}' ({opaque_id}).")],
                                wire_update: Some(m.wire_update.to_vec()),
                                wire_sync_chunks: Vec::new(),
                                refresh_settings_page: true,
                            }
                        }
                        Err(err) => ConsoleBlockCommandOutcome {
                            lines: vec![format!("UNBLOCK ERROR: {err}")],
                            wire_update: None,
                            wire_sync_chunks: Vec::new(),
                            refresh_settings_page: false,
                        },
                    },
                    Err(err) => ConsoleBlockCommandOutcome {
                        lines: vec![err],
                        wire_update: None,
                        wire_sync_chunks: Vec::new(),
                        refresh_settings_page: false,
                    },
                }
            }
            BlockConsoleCommand::ClearAll => {
                let (pids, chunks) = self.clear_active_server_blocks();
                if let Some(audio) = voice {
                    for pid in pids {
                        self.sync_voice_engine_peer(audio, pid);
                    }
                }
                ConsoleBlockCommandOutcome {
                    lines: vec!["Cleared all blocked players on this server.".to_owned()],
                    wire_update: None,
                    wire_sync_chunks: chunks,
                    refresh_settings_page: true,
                }
            }
        }
    }

    fn finish_console_pid_mutation(
        &mut self,
        player_id: PlayerId,
        channels: BlockChannels,
        voice: Option<&mut LiveAudioEngine>,
        now_unix: u64,
    ) -> ConsoleBlockCommandOutcome {
        match self.set_block_for_player(player_id, channels, now_unix) {
            Ok(m) => {
                if let Some(audio) = voice {
                    if m.channels.blocks_voice() {
                        audio.remove_speaker(player_id, false);
                    }
                    self.sync_voice_engine_peer(audio, player_id);
                }
                let msg = if channels.is_empty() {
                    format!("Unblocked player #{player_id} ({}).", m.opaque_id)
                } else {
                    format!(
                        "Blocked player #{player_id} ({}) -> {}.",
                        m.opaque_id,
                        channels.settings_label()
                    )
                };
                ConsoleBlockCommandOutcome {
                    lines: vec![msg],
                    wire_update: Some(m.wire_update.to_vec()),
                    wire_sync_chunks: Vec::new(),
                    refresh_settings_page: true,
                }
            }
            Err(err) => ConsoleBlockCommandOutcome {
                lines: vec![format!("BLOCK ERROR: {err}")],
                wire_update: None,
                wire_sync_chunks: Vec::new(),
                refresh_settings_page: false,
            },
        }
    }

    /// Builds the native Pause Menu > Settings > `"Blocked Players"` [`Page`] (100% English).
    ///
    /// Each blocked player row exposes a 4-state list (`Unblock`, `Voice Only`, `Text Only`,
    /// `Voice & Text`) so players can adjust channels or unblock directly from Settings.
    pub fn build_settings_page(&self) -> Page {
        let entries = self.active_server_entries();
        let mut rows = Vec::new();
        if entries.is_empty() {
            rows.push(Row {
                id: SETTINGS_ROW_EMPTY_INFO.to_owned(),
                label: "No Blocked Players".to_owned(),
                description:
                    "Use the Scoreboard or console (`block <id>`) to block a player's voice or text."
                        .to_owned(),
                kind: Kind::Text("0 blocked".to_owned()),
                value: 0,
            });
        } else {
            let options = vec![
                BlockChannels::NONE.settings_label().to_owned(),
                BlockChannels::VOICE.settings_label().to_owned(),
                BlockChannels::TEXT.settings_label().to_owned(),
                BlockChannels::BOTH.settings_label().to_owned(),
            ];
            for entry in &entries {
                let online_suffix = match self.opaque_to_pid.get(&entry.opaque_id) {
                    Some(pid) => format!(" [Online #{pid}]"),
                    None => String::new(),
                };
                let label_name = if entry.last_known_name.is_empty() {
                    "Unknown Player".to_owned()
                } else {
                    entry.last_known_name.clone()
                };
                rows.push(Row {
                    id: format!(
                        "{SETTINGS_ROW_ENTRY_PREFIX}{}",
                        entry.opaque_id.to_prefixed_string()
                    ),
                    label: format!("{label_name}{online_suffix}"),
                    description: format!(
                        "Change blocked channels or select Unblock (Server token {}). Essential system and admin announcements are never blocked.",
                        entry.opaque_id
                    ),
                    kind: Kind::List(options.clone()),
                    value: entry.channels.to_settings_index(),
                });
            }
            rows.push(Row {
                id: SETTINGS_ROW_CLEAR_ALL.to_owned(),
                label: "Clear All Blocked Players".to_owned(),
                description: format!(
                    "Unblock all {} blocked player(s) on this server.",
                    entries.len()
                ),
                kind: Kind::Button,
                value: 0,
            });
        }

        Page {
            id: BLOCKED_PLAYERS_SETTINGS_PAGE_ID.to_owned(),
            label: "Blocked Players".to_owned(),
            on: None,
            sections: vec![Section {
                title: "Blocked Players (This Server)".to_owned(),
                rows,
            }],
        }
    }

    /// Applies user interactions drained from [`crate::settings_tabs::pages::changes`] for
    /// [`BLOCKED_PLAYERS_SETTINGS_PAGE_ID`].
    pub fn apply_settings_page_changes(
        &mut self,
        changes: &[(String, u32)],
        now_unix: u64,
    ) -> SettingsApplyResult {
        let mut out = SettingsApplyResult::default();
        for (row_id, value) in changes {
            if row_id == SETTINGS_ROW_CLEAR_ALL {
                let (pids, sync_chunks) = self.clear_active_server_blocks();
                out.changed_voice_pids.extend(pids);
                out.cleared_all_sync_chunks = sync_chunks;
                continue;
            }
            if let Some(opaque_str) = row_id.strip_prefix(SETTINGS_ROW_ENTRY_PREFIX)
                && let Some(opaque_id) = OpaqueBlockId::parse(opaque_str)
                && let Some(channels) = BlockChannels::from_settings_index(*value)
                && let Ok(mutation) = self.set_block_for_opaque(opaque_id, "", channels, now_unix)
            {
                if let Some(pid) = mutation.affected_player_id
                    && !out.changed_voice_pids.contains(&pid)
                {
                    out.changed_voice_pids.push(pid);
                }
                out.mutations.push(mutation);
            }
        }
        out
    }

    /// Builds a strict JSON snapshot for the NUI Settings / Scoreboard Blocked Players panel.
    /// Never exposes raw Ed25519 keys or cross-server `cta:` identifiers.
    pub fn build_settings_nui_json(&self) -> String {
        let entries = self.active_server_entries();
        let mut out = String::with_capacity(256);
        out.push_str("{\"type\":\"blocks:state\",\"serverScope\":");
        match self.active_server {
            Some(scope) => {
                out.push('"');
                out.push_str(&scope.to_prefixed_string());
                out.push('"');
            }
            None => out.push_str("null"),
        }
        out.push_str(",\"maxBlocks\":");
        out.push_str(&self.max_blocks_per_server.to_string());
        out.push_str(",\"entries\":[");
        for (i, entry) in entries.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"opaqueId\":\"");
            out.push_str(&entry.opaque_id.to_prefixed_string());
            out.push_str("\",\"displayName\":\"");
            push_json_escaped(&mut out, &entry.last_known_name);
            out.push_str("\",\"channels\":\"");
            out.push_str(entry.channels.as_str());
            out.push_str("\",\"voice\":");
            out.push_str(if entry.channels.blocks_voice() {
                "true"
            } else {
                "false"
            });
            out.push_str(",\"text\":");
            out.push_str(if entry.channels.blocks_text() {
                "true"
            } else {
                "false"
            });
            out.push_str(",\"onlinePlayerId\":");
            match self.opaque_to_pid.get(&entry.opaque_id) {
                Some(pid) => out.push_str(&pid.raw().to_string()),
                None => out.push_str("null"),
            }
            out.push('}');
        }
        out.push_str("]}");
        out
    }

    /// Saves the current block store atomically if a storage path is configured.
    pub fn persist_if_configured(&self) -> io::Result<()> {
        if let Some(path) = &self.storage_path {
            self.store.save_to_path(path)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Zero-dependency, strict, bounded JSON serializer & parser for player_blocks.json
// ---------------------------------------------------------------------------

fn push_json_escaped(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
}

#[derive(Debug)]
enum JsonValue {
    Null,
    Bool,
    Number(u64),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

fn obj_get<'a>(entries: &'a [(String, JsonValue)], key: &str) -> Option<&'a JsonValue> {
    entries.iter().find_map(|(k, v)| (k == key).then_some(v))
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    nodes_seen: usize,
}

fn parse_json_value(input: &str) -> Result<JsonValue, String> {
    let mut parser = JsonParser {
        bytes: input.as_bytes(),
        pos: 0,
        nodes_seen: 0,
    };
    let val = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err("trailing characters after JSON document".to_owned());
    }
    Ok(val)
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > MAX_JSON_DEPTH {
            return Err("JSON nesting depth exceeded".to_owned());
        }
        self.nodes_seen += 1;
        if self.nodes_seen > MAX_JSON_NODES {
            return Err("JSON node count limit exceeded".to_owned());
        }
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err("unexpected end of JSON input".to_owned());
        };
        match b {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(JsonValue::String),
            b'0'..=b'9' => self.parse_u64().map(JsonValue::Number),
            b't' => self.expect_literal(b"true", JsonValue::Bool),
            b'f' => self.expect_literal(b"false", JsonValue::Bool),
            b'n' => self.expect_literal(b"null", JsonValue::Null),
            b'-' => {
                // Reject negative numbers cleanly as invalid for unsigned timestamps/versions
                // without crashing, by consuming the number token and returning 0 only if valid.
                self.skip_negative_number()?;
                Ok(JsonValue::Number(0))
            }
            _ => Err(format!("unexpected byte 0x{b:02x} at offset {}", self.pos)),
        }
    }

    fn expect_literal(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, String> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("invalid JSON literal at offset {}", self.pos))
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.pos += 1; // '{'
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!("expected object key string at offset {}", self.pos));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' at offset {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            entries.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(entries));
                }
                _ => return Err(format!("expected ',' or '}}' at offset {}", self.pos)),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            let val = self.parse_value(depth)?;
            items.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(format!("expected ',' or ']' at offset {}", self.pos)),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1; // opening '"'
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let Some(&esc) = self.bytes.get(self.pos) else {
                        return Err("unterminated escape sequence".to_owned());
                    };
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if let Some(ch) = char::from_u32(u32::from(code)) {
                                out.push(ch);
                            } else {
                                out.push(char::REPLACEMENT_CHARACTER);
                            }
                        }
                        _ => return Err(format!("invalid JSON escape '\\{}'", esc as char)),
                    }
                }
                0x00..=0x1f => {
                    return Err(format!("unescaped control byte at offset {}", self.pos));
                }
                _ => {
                    let rest = std::str::from_utf8(&self.bytes[self.pos..])
                        .map_err(|_| "invalid UTF-8 in JSON string".to_owned())?;
                    let ch = rest
                        .chars()
                        .next()
                        .ok_or_else(|| "unexpected end of UTF-8".to_owned())?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        Err("unterminated JSON string".to_owned())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("truncated \\uXXXX escape".to_owned());
        }
        let mut val = 0u16;
        for &b in &self.bytes[self.pos..self.pos + 4] {
            let digit = match b {
                b'0'..=b'9' => u16::from(b - b'0'),
                b'a'..=b'f' => u16::from(b - b'a' + 10),
                b'A'..=b'F' => u16::from(b - b'A' + 10),
                _ => return Err("invalid hex digit in \\uXXXX escape".to_owned()),
            };
            val = (val << 4) | digit;
        }
        self.pos += 4;
        Ok(val)
    }

    fn parse_u64(&mut self) -> Result<u64, String> {
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(format!("expected number at offset {start}"));
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid UTF-8 in number".to_owned())?;
        let val = s
            .parse::<u64>()
            .map_err(|_| format!("integer overflow at offset {start}"))?;
        // Consume optional fractional/exponent suffix if present (not used by our schema).
        if self.peek() == Some(b'.') {
            self.pos += 1;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        Ok(val)
    }

    fn skip_negative_number(&mut self) -> Result<(), String> {
        self.pos += 1; // '-'
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(format!("invalid negative number at offset {start}"));
        }
        Ok(())
    }
}
