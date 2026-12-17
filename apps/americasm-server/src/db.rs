//! Off-tick crash-safe SQLite WAL persistence worker (`characters`, `economy_accounts`, `bans`,
//! `schema_migrations`) and parameterized resource-isolated Lua [`DbBridge`].
//!
//! All 30 Hz server tick mutations enqueue non-blocking writes onto a bounded `mpsc` channel
//! (`DB_QUEUE_CAPACITY`), eliminating synchronous JSON file I/O stalls on the simulation thread.

use std::collections::HashMap;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_proto::CharacterAppearance;
use americasm_scripting::{
    ColumnChange, DbBridge, DbRow, DbValue, KvpBridge, KvpValue, MAX_DB_CELL_BYTES,
    MAX_DB_QUERY_ROWS, MAX_SERVER_KVP_KEYS_PER_RESOURCE, ScriptError, TableSchema,
    run_column_change, validate_kvp_key, validate_kvp_prefix, validate_kvp_resource,
    validate_kvp_value, validate_resource_sql,
};
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, InterruptHandle, TransactionBehavior, params, params_from_iter};

use crate::bans::{BanEntry, BanList};
use crate::character_store::{CharacterRecord, CharacterStore};
use crate::economy::{EconomyStore, PlayerAccount};

/// Bounded capacity of the off-tick authoritative SQLite write channel (backpressures instead of OOM).
pub const DB_QUEUE_CAPACITY: usize = 4_096;

/// Bounded capacity of the dedicated Lua resource SQLite query/execute channel.
pub const LUA_DB_QUEUE_CAPACITY: usize = 128;

/// Maximum SQLite pages permitted on the isolated Lua connection (`16384 * 4 KiB = 64 MiB`).
const LUA_SQLITE_MAX_PAGE_COUNT: u64 = 16_384;

/// Maximum consecutive write commands coalesced into one SQLite WAL transaction per wakeup.
const MAX_WRITE_BATCH: usize = 64;

/// Tight budget for synchronous Lua `DbQuery` / `DbExecute` calls on the server tick thread (`<= 25 ms`).
pub const LUA_DB_TIMEOUT: Duration = Duration::from_millis(25);
/// Budget for one Lua `DbExecute` / `DbTransaction` write. A write that runs out of time is a
/// refused purchase or a lost save, so writes get generous room for slow-disk commits: a busy
/// or slow disk costs one longer tick instead of an aborted transaction. Reads keep the tight
/// [`LUA_DB_TIMEOUT`].
pub const LUA_DB_WRITE_TIMEOUT: Duration = Duration::from_millis(1_000);
/// Budget for one resource KVP call (`GetResourceKvp*`, `SetResourceKvp*`, `DeleteResourceKvp`,
/// key listing). These are single-row reads and writes that resources make mostly while they
/// load, and a KVP write that runs out of time is a lost save, so they get more room than a
/// free-form `DbQuery`: a busy or slow disk costs one longer tick instead of a script error.
pub const LUA_KVP_TIMEOUT: Duration = Duration::from_millis(250);

/// Generous timeout for explicit `flush()` / `shutdown()` WAL checkpoints.
const FLUSH_DB_TIMEOUT: Duration = Duration::from_secs(5);

/// Latest schema migration version applied by [`ServerDb`].
pub const CURRENT_SCHEMA_VERSION: i64 = 12;

/// Default SQLite WAL database filename used by fresh V2.4+ servers.
pub const DEFAULT_DB_FILENAME: &str = "americasm.db";

/// Legacy V1 SQLite WAL database filename automatically honored if already present on disk.
pub const LEGACY_DB_FILENAME: &str = "cta_server.db";

/// Resolves the default SQLite database path inside `base_dir`:
/// - Uses `americasm.db` for fresh servers (or when `americasm.db` already exists).
/// - Automatically falls back to legacy `cta_server.db` if it exists on disk and `americasm.db` does not.
pub fn resolve_default_db_path(base_dir: &Path) -> PathBuf {
    let modern = base_dir.join(DEFAULT_DB_FILENAME);
    if modern.exists() {
        return modern;
    }
    let legacy = base_dir.join(LEGACY_DB_FILENAME);
    if legacy.exists() {
        return legacy;
    }
    modern
}

/// Formats a UTC Unix timestamp (seconds) as `YYYYMMDD-HHMMSS` using Howard Hinnant's
/// proleptic Gregorian civil-from-days algorithm (zero external crate dependencies).
pub fn format_utc_backup_timestamp(unix_secs: u64) -> String {
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let z = (unix_secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + i64::from(month <= 2);

    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// Creates a crash-safe, consistent standalone backup of a live SQLite WAL database using
/// parameterized `VACUUM INTO ?1` inside `<backups_root>/americasm-YYYYMMDD-HHMMSS.db`.
///
/// Enforces path traversal safety: rejects any `..` components in `backups_root` and verifies
/// the destination stays strictly inside `backups_root`.
pub fn backup_sqlite_database(
    source_db_path: &Path,
    backups_root: &Path,
) -> Result<PathBuf, String> {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let ts = format_utc_backup_timestamp(now_secs);
    let filename = format!("americasm-{ts}.db");
    backup_sqlite_database_named(source_db_path, backups_root, &filename)
}

/// Creates a crash-safe SQLite WAL backup at `<backups_root>/<filename>` via `VACUUM INTO ?1`,
/// strictly validating `filename` and `backups_root` against path traversal.
pub fn backup_sqlite_database_named(
    source_db_path: &Path,
    backups_root: &Path,
    filename: &str,
) -> Result<PathBuf, String> {
    if !source_db_path.is_file() {
        return Err(format!(
            "source SQLite database does not exist: {}",
            source_db_path.display()
        ));
    }
    if backups_root
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("backups_root must not contain parent directory traversal ('..')".to_owned());
    }
    if filename.is_empty()
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
        || filename.contains('\0')
        || !filename.ends_with(".db")
    {
        return Err(
            "invalid backup filename (path traversal or non-.db extension rejected)".to_owned(),
        );
    }

    fs::create_dir_all(backups_root)
        .map_err(|e| format!("failed to create backups directory: {e}"))?;
    let canon_root = fs::canonicalize(backups_root)
        .map_err(|e| format!("failed to canonicalize backups directory: {e}"))?;
    let dest_path = canon_root.join(filename);
    if dest_path.parent() != Some(canon_root.as_path()) {
        return Err("backup destination escaped backups_root".to_owned());
    }
    if dest_path.exists() {
        return Err(format!(
            "backup target already exists: {}",
            dest_path.display()
        ));
    }

    let dest_str = dest_path
        .to_str()
        .ok_or_else(|| "backup destination path is not valid UTF-8".to_owned())?;

    // VACUUM INTO writes into an empty file: make it owner-only first, like the database.
    crate::config::precreate_private_db_file(&dest_path);
    let conn = Connection::open(source_db_path)
        .map_err(|e| format!("failed to open source SQLite database: {e}"))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("failed to set busy_timeout: {e}"))?;
    conn.execute("VACUUM INTO ?1", params![dest_str])
        .map_err(|e| format!("SQLite VACUUM INTO backup failed: {e}"))?;

    Ok(without_verbatim_prefix(dest_path))
}

/// `canonicalize` on Windows gives `\\?\C:\...`; admins see this path in the console, the web
/// panel and `POST /v1/backup`, so give it back in the usual `C:\...` form.
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => path,
    }
}

/// Persisted world vehicle record stored in SQLite WAL (`world_vehicles`) so synced & parked
/// vehicles and their metadata survive player relogs and server restarts.
#[derive(Clone, Debug, PartialEq)]
pub struct PersistedWorldVehicle {
    pub net_id: u32,
    pub model: u64,
    pub pos: [f32; 3],
    pub rot_quat: [f32; 4],
    pub routing_bucket: u32,
    pub plate: String,
    pub color_primary: i32,
    pub color_secondary: i32,
    pub body_health: f32,
    pub engine_health: f32,
    pub locked: bool,
    pub owner_identity: String,
}

/// Persisted server-authoritative `WorldProp` record stored in SQLite WAL (`world_props`, v7).
#[derive(Clone, Debug, PartialEq)]
pub struct PersistedWorldProp {
    pub net_id: u32,
    pub model: u64,
    pub pos: [f32; 3],
    pub rot_quat: [f32; 4],
    pub routing_bucket: u32,
    pub frozen: bool,
    pub owner_resource: String,
    pub meta_json: String,
}

/// Initial snapshot loaded from SQLite WAL (and optional legacy `.json` auto-import) on boot.
#[derive(Debug, Default)]
pub struct LoadedDbSnapshot {
    pub(crate) history: crate::server::history::History,
    pub characters: Vec<CharacterRecord>,
    pub economy_accounts: Vec<PlayerAccount>,
    pub bans: Vec<BanEntry>,
    pub whitelist_ids: Vec<String>,
    pub world_vehicles: Vec<PersistedWorldVehicle>,
    pub world_props: Vec<PersistedWorldProp>,
    pub ace_principals: Vec<(String, String)>,
    pub ace_rules: Vec<(String, String, bool)>,
    pub imported_legacy_characters: usize,
    pub imported_legacy_economy: usize,
    pub imported_legacy_bans: usize,
    pub schema_version: i64,
}

enum DbCommand {
    History(crate::server::history::Entry),
    UpsertCharacter(CharacterRecord),
    UpsertEconomy(PlayerAccount),
    TransferEconomy(Box<[PlayerAccount; 2]>),
    ReplaceBans(Vec<BanEntry>),
    ReplaceWhitelist(Vec<String>),
    ReplaceWorldVehicles(Vec<PersistedWorldVehicle>),
    ReplaceWorldProps(Vec<PersistedWorldProp>),
    ReplaceAce {
        principals: Vec<(String, String)>,
        rules: Vec<(String, String, bool)>,
    },
    ReplacePlayerBlocks {
        blocker_identity: americasm_proto::PlayerIdentityId,
        records: Vec<crate::player_blocks::ServerBlockRecord>,
    },
    LoadPlayerBlocks {
        server_pubkey: [u8; 32],
        reply: mpsc::SyncSender<
            Result<
                (
                    crate::player_blocks::ServerBlockRegistry,
                    crate::player_blocks::ServerBlockLoadStats,
                ),
                String,
            >,
        >,
    },
    Flush(mpsc::SyncSender<Result<(), String>>),
    Shutdown(mpsc::SyncSender<Result<(), String>>),
}

enum LuaDbCommand {
    Query {
        resource: String,
        sql: String,
        params: Vec<DbValue>,
        reply: mpsc::SyncSender<Result<Vec<DbRow>, String>>,
        deadline: Instant,
    },
    Execute {
        resource: String,
        sql: String,
        params: Vec<DbValue>,
        reply: mpsc::SyncSender<Result<(u64, i64), String>>,
        deadline: Instant,
    },
    /// Statements that commit together or not at all (see [`ServerDbHandle::lua_transaction`]).
    Transaction {
        resource: String,
        steps: Vec<LuaTxStep>,
        reply: mpsc::SyncSender<Result<Vec<(u64, i64)>, String>>,
        deadline: Instant,
    },
    /// A column change, as one transaction (see [`ServerDbHandle::lua_change_column`]).
    ChangeColumn {
        resource: String,
        change: ColumnChange,
        reply: mpsc::SyncSender<Result<(), String>>,
        deadline: Instant,
    },
    KvpGet {
        resource: String,
        key: String,
        reply: mpsc::SyncSender<Result<Option<KvpValue>, ScriptError>>,
        deadline: Instant,
    },
    KvpSet {
        resource: String,
        key: String,
        value: KvpValue,
        reply: mpsc::SyncSender<Result<(), ScriptError>>,
        deadline: Instant,
    },
    KvpDelete {
        resource: String,
        key: String,
        reply: mpsc::SyncSender<Result<bool, ScriptError>>,
        deadline: Instant,
    },
    KvpList {
        resource: String,
        prefix: String,
        reply: mpsc::SyncSender<Result<Vec<String>, ScriptError>>,
        deadline: Instant,
    },
    Shutdown,
}

struct DbHandleInner {
    tx: Mutex<mpsc::SyncSender<DbCommand>>,
    lua_tx: Mutex<mpsc::SyncSender<LuaDbCommand>>,
    lua_interrupt: InterruptHandle,
    pending_writes: AtomicUsize,
    enqueued_writes: AtomicU64,
    dropped_writes: AtomicU64,
    blocked_enqueues: AtomicU64,
    enqueue_wait_micros: AtomicU64,
    /// PostgreSQL push thread when `database_url` is `postgres://` (see [`crate::pg_mirror`]).
    pg_mirror: Mutex<Option<crate::pg_mirror::PgMirror>>,
    /// The same for script data (see [`crate::pg_script_mirror`]).
    pg_scripts: Mutex<Option<crate::pg_script_mirror::PgScriptMirror>>,
}

/// Cloneable thread-safe handle to the off-tick SQLite WAL worker, implementing [`DbBridge`].
#[derive(Clone)]
pub struct ServerDbHandle {
    inner: Arc<DbHandleInner>,
}

impl ServerDbHandle {
    pub(crate) fn enqueue_history(&self, entry: crate::server::history::Entry) {
        self.try_enqueue(DbCommand::History(entry), "staff history");
    }

    /// Non-blocking off-tick enqueue for a character create/update mutation.
    pub fn enqueue_upsert_character(&self, record: CharacterRecord) {
        self.try_enqueue(DbCommand::UpsertCharacter(record), "character");
    }

    /// Non-blocking off-tick enqueue for an economy/inventory/weapon mutation.
    pub fn enqueue_upsert_economy(&self, account: PlayerAccount) {
        self.try_enqueue(DbCommand::UpsertEconomy(account), "economy");
    }

    pub(crate) fn enqueue_transfer(&self, pair: [PlayerAccount; 2]) {
        self.try_enqueue(DbCommand::TransferEconomy(Box::new(pair)), "economy");
    }

    /// Non-blocking off-tick enqueue replacing the persisted ban table snapshot.
    pub fn enqueue_replace_bans(&self, entries: Vec<BanEntry>) {
        self.try_enqueue(DbCommand::ReplaceBans(entries), "bans");
    }

    /// Non-blocking off-tick enqueue replacing the persisted whitelist table snapshot.
    pub fn enqueue_replace_whitelist(&self, ids: Vec<String>) {
        self.try_enqueue(DbCommand::ReplaceWhitelist(ids), "whitelist");
    }

    /// Non-blocking off-tick enqueue replacing the persisted world vehicles table snapshot.
    pub fn enqueue_replace_world_vehicles(&self, vehicles: Vec<PersistedWorldVehicle>) {
        self.try_enqueue(DbCommand::ReplaceWorldVehicles(vehicles), "world_vehicles");
    }

    /// Non-blocking off-tick enqueue replacing the persisted world props table snapshot.
    pub fn enqueue_replace_world_props(&self, props: Vec<PersistedWorldProp>) {
        self.try_enqueue(DbCommand::ReplaceWorldProps(props), "world_props");
    }

    /// Non-blocking off-tick enqueue replacing the persisted ACE principals & rules snapshot.
    pub fn enqueue_replace_ace(
        &self,
        principals: Vec<(String, String)>,
        rules: Vec<(String, String, bool)>,
    ) {
        self.try_enqueue(DbCommand::ReplaceAce { principals, rules }, "ace");
    }

    /// Non-blocking off-tick enqueue replacing persisted F06 player block records for one blocker.
    pub fn enqueue_replace_player_blocks(
        &self,
        blocker_identity: americasm_proto::PlayerIdentityId,
        records: Vec<crate::player_blocks::ServerBlockRecord>,
    ) {
        self.try_enqueue(
            DbCommand::ReplacePlayerBlocks {
                blocker_identity,
                records,
            },
            "player_blocks",
        );
    }

    /// Loads or atomically initializes the F06 per-server block secret and persisted block rows.
    pub fn load_player_blocks(
        &self,
        server_pubkey: &[u8; 32],
    ) -> Result<
        (
            crate::player_blocks::ServerBlockRegistry,
            crate::player_blocks::ServerBlockLoadStats,
        ),
        String,
    > {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.inner.tx.lock().expect("db tx lock");
            guard
                .send(DbCommand::LoadPlayerBlocks {
                    server_pubkey: *server_pubkey,
                    reply: reply_tx,
                })
                .map_err(|_| "SQLite WAL worker disconnected".to_owned())?;
        }
        reply_rx
            .recv_timeout(FLUSH_DB_TIMEOUT)
            .map_err(|e| format!("SQLite WAL load_player_blocks wait failed: {e}"))?
    }

    fn try_enqueue(&self, cmd: DbCommand, kind: &'static str) {
        // Count the write before publishing it, so the worker can never finish it first and
        // leave a phantom backlog behind. Undone below if the send fails.
        let pending = self.inner.pending_writes.fetch_add(1, Ordering::Relaxed) + 1;
        let send_res = {
            let guard = self.inner.tx.lock().expect("db tx lock");
            match guard.try_send(cmd) {
                Ok(()) => Ok(()),
                Err(mpsc::TrySendError::Full(cmd)) => {
                    // Backpressure: a write is never dropped, so the caller waits for the
                    // writer. Say so before blocking, and measure the wait on its own.
                    let blocked = self.inner.blocked_enqueues.fetch_add(1, Ordering::Relaxed) + 1;
                    if blocked == 1 || blocked.is_multiple_of(512) {
                        tracing::warn!(
                            kind,
                            pending,
                            blocked,
                            capacity = DB_QUEUE_CAPACITY,
                            "SQLite WAL write queue is full: the caller waits for the writer \
                             (slow disk?)"
                        );
                    }
                    let started = Instant::now();
                    let res = guard.send(cmd);
                    let waited = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                    self.inner
                        .enqueue_wait_micros
                        .fetch_add(waited, Ordering::Relaxed);
                    res.map_err(|_| ())
                }
                Err(mpsc::TrySendError::Disconnected(_)) => Err(()),
            }
        };
        match send_res {
            Ok(()) => {
                self.inner.enqueued_writes.fetch_add(1, Ordering::Relaxed);
                if pending == DB_QUEUE_CAPACITY
                    || (pending > DB_QUEUE_CAPACITY && pending.is_multiple_of(512))
                {
                    tracing::warn!(
                        kind,
                        pending,
                        watermark = DB_QUEUE_CAPACITY,
                        "SQLite WAL write queue under pressure (preserving critical persistence write)"
                    );
                }
            }
            Err(()) => {
                self.inner.pending_writes.fetch_sub(1, Ordering::Relaxed);
                self.inner.dropped_writes.fetch_add(1, Ordering::Relaxed);
                tracing::error!(
                    kind,
                    "SQLite WAL worker disconnected; write could not be persisted"
                );
            }
        }
    }

    /// Blocks until every previously enqueued write has committed to SQLite WAL.
    pub fn flush(&self) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.inner.tx.lock().expect("db tx lock");
            guard
                .send(DbCommand::Flush(reply_tx))
                .map_err(|_| "SQLite WAL worker disconnected".to_owned())?;
        }
        reply_rx
            .recv_timeout(FLUSH_DB_TIMEOUT)
            .map_err(|e| format!("SQLite WAL flush failed: {e}"))?
    }

    /// Total write commands successfully enqueued onto the off-tick worker.
    pub fn enqueued_writes(&self) -> u64 {
        self.inner.enqueued_writes.load(Ordering::Relaxed)
    }

    /// Total write commands dropped due to worker disconnect.
    pub fn dropped_writes(&self) -> u64 {
        self.inner.dropped_writes.load(Ordering::Relaxed)
    }

    /// Writes accepted but not yet committed: queued, or held for retry after a failed batch.
    pub fn pending_writes(&self) -> usize {
        self.inner.pending_writes.load(Ordering::Relaxed)
    }

    /// Enqueues that found the queue full and waited for the writer (backpressure events).
    pub fn blocked_enqueues(&self) -> u64 {
        self.inner.blocked_enqueues.load(Ordering::Relaxed)
    }

    /// Total time callers spent waiting on a full queue, in microseconds.
    pub fn enqueue_wait_micros(&self) -> u64 {
        self.inner.enqueue_wait_micros.load(Ordering::Relaxed)
    }
}

impl DbBridge for ServerDbHandle {
    fn query(&self, resource: &str, sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, String> {
        validate_resource_sql(resource, sql, params.len(), true)?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.inner.lua_tx.lock().expect("lua db tx lock");
            guard
                .try_send(LuaDbCommand::Query {
                    resource: resource.to_owned(),
                    sql: sql.to_owned(),
                    params: params.to_vec(),
                    reply: reply_tx,
                    deadline: Instant::now() + LUA_DB_TIMEOUT,
                })
                .map_err(|e| match e {
                    mpsc::TrySendError::Full(_) => {
                        "DbQuery rejected: Lua SQLite worker queue is full".to_owned()
                    }
                    mpsc::TrySendError::Disconnected(_) => {
                        "Lua SQLite WAL worker disconnected".to_owned()
                    }
                })?;
        }
        match reply_rx.recv_timeout(LUA_DB_TIMEOUT) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Interrupt ONLY the dedicated Lua connection — NEVER the authoritative persistence writer!
                self.inner.lua_interrupt.interrupt();
                Err(format!(
                    "DbQuery exceeded {} ms tick budget and was aborted",
                    LUA_DB_TIMEOUT.as_millis()
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("DbQuery failed: Lua SQLite WAL worker disconnected".to_owned())
            }
        }
    }

    fn execute(&self, resource: &str, sql: &str, params: &[DbValue]) -> Result<u64, String> {
        self.lua_execute(resource, sql, params)
            .map(|(affected, _)| affected)
    }

    fn execute_insert(
        &self,
        resource: &str,
        sql: &str,
        params: &[DbValue],
        _table: &str,
    ) -> Result<(u64, i64), String> {
        self.lua_execute(resource, sql, params)
    }

    fn execute_transaction(
        &self,
        resource: &str,
        steps: Vec<(String, Vec<DbValue>, bool)>,
    ) -> Result<Vec<(u64, i64)>, String> {
        self.lua_transaction(
            resource,
            steps
                .into_iter()
                .map(|(sql, params, query)| LuaTxStep { sql, params, query })
                .collect(),
        )
    }

    fn change_column(&self, resource: &str, change: &ColumnChange) -> Result<(), String> {
        self.lua_change_column(resource, change.clone())
    }
}

/// One statement of [`ServerDbHandle::lua_transaction`].
#[derive(Clone, Debug, PartialEq)]
pub struct LuaTxStep {
    pub sql: String,
    pub params: Vec<DbValue>,
    /// A `SELECT` (its rows are not returned; it runs inside the transaction).
    pub query: bool,
}

impl ServerDbHandle {
    /// Changes one column's definition on the Lua connection by rebuilding its table
    /// ([`run_column_change`]) in one SQLite transaction: on any failure, a timeout or an
    /// interrupt nothing changes. Like [`Self::lua_transaction`], a timed-out change is
    /// interrupted and its real outcome awaited.
    pub fn lua_change_column(&self, resource: &str, change: ColumnChange) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.inner.lua_tx.lock().expect("lua db tx lock");
            guard
                .try_send(LuaDbCommand::ChangeColumn {
                    resource: resource.to_owned(),
                    change,
                    reply: reply_tx,
                    deadline: Instant::now() + LUA_DB_WRITE_TIMEOUT,
                })
                .map_err(|e| match e {
                    mpsc::TrySendError::Full(_) => {
                        "column change rejected: Lua SQLite worker queue is full".to_owned()
                    }
                    mpsc::TrySendError::Disconnected(_) => {
                        "Lua SQLite WAL worker disconnected".to_owned()
                    }
                })?;
        }
        match reply_rx.recv_timeout(LUA_DB_WRITE_TIMEOUT) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.inner.lua_interrupt.interrupt();
                match reply_rx.recv_timeout(FLUSH_DB_TIMEOUT) {
                    Ok(res) => res,
                    Err(_) => Err(
                        "column change outcome unknown: the Lua SQLite worker did not answer"
                            .to_owned(),
                    ),
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("column change failed: Lua SQLite WAL worker disconnected".to_owned())
            }
        }
    }

    /// Runs `steps` on the Lua connection as one SQLite transaction: either every statement
    /// commits, or (on the first failure, a timeout or an interrupt) none does. Every statement is
    /// validated before anything runs. Returns each statement's affected row count and insert
    /// rowid (`(0, 0)` for a query).
    ///
    /// Unlike single statements, a timed-out transaction is not reported as failed while it may
    /// still commit: the caller interrupts it and then waits for its real outcome.
    pub fn lua_transaction(
        &self,
        resource: &str,
        steps: Vec<LuaTxStep>,
    ) -> Result<Vec<(u64, i64)>, String> {
        const MAX_LUA_TX_STEPS: usize = 64;
        if steps.is_empty() {
            return Ok(Vec::new());
        }
        if steps.len() > MAX_LUA_TX_STEPS {
            return Err(format!(
                "transaction exceeds maximum statement limit ({MAX_LUA_TX_STEPS})"
            ));
        }
        for (idx, step) in steps.iter().enumerate() {
            validate_resource_sql(resource, &step.sql, step.params.len(), step.query)
                .map_err(|e| format!("transaction statement {}: {e}", idx + 1))?;
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.inner.lua_tx.lock().expect("lua db tx lock");
            guard
                .try_send(LuaDbCommand::Transaction {
                    resource: resource.to_owned(),
                    steps,
                    reply: reply_tx,
                    deadline: Instant::now() + LUA_DB_WRITE_TIMEOUT,
                })
                .map_err(|e| match e {
                    mpsc::TrySendError::Full(_) => {
                        "transaction rejected: Lua SQLite worker queue is full".to_owned()
                    }
                    mpsc::TrySendError::Disconnected(_) => {
                        "Lua SQLite WAL worker disconnected".to_owned()
                    }
                })?;
        }
        match reply_rx.recv_timeout(LUA_DB_WRITE_TIMEOUT) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.inner.lua_interrupt.interrupt();
                match reply_rx.recv_timeout(FLUSH_DB_TIMEOUT) {
                    Ok(res) => res,
                    Err(_) => Err(
                        "transaction outcome unknown: the Lua SQLite worker did not answer"
                            .to_owned(),
                    ),
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("transaction failed: Lua SQLite WAL worker disconnected".to_owned())
            }
        }
    }

    /// Runs a Lua write on the Lua connection and returns the affected row count with that
    /// connection's last insert rowid, read in the same step so no other write can come between.
    fn lua_execute(
        &self,
        resource: &str,
        sql: &str,
        params: &[DbValue],
    ) -> Result<(u64, i64), String> {
        validate_resource_sql(resource, sql, params.len(), false)?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.inner.lua_tx.lock().expect("lua db tx lock");
            guard
                .try_send(LuaDbCommand::Execute {
                    resource: resource.to_owned(),
                    sql: sql.to_owned(),
                    params: params.to_vec(),
                    reply: reply_tx,
                    deadline: Instant::now() + LUA_DB_WRITE_TIMEOUT,
                })
                .map_err(|e| match e {
                    mpsc::TrySendError::Full(_) => {
                        "DbExecute rejected: Lua SQLite worker queue is full".to_owned()
                    }
                    mpsc::TrySendError::Disconnected(_) => {
                        "Lua SQLite WAL worker disconnected".to_owned()
                    }
                })?;
        }
        match reply_rx.recv_timeout(LUA_DB_WRITE_TIMEOUT) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Interrupt ONLY the dedicated Lua connection — NEVER the authoritative persistence
                // writer. The write may still have committed (or be committing), so wait for its
                // real outcome: reporting a committed write as failed makes a script refund a
                // purchase whose item was stored.
                self.inner.lua_interrupt.interrupt();
                match reply_rx.recv_timeout(FLUSH_DB_TIMEOUT) {
                    Ok(Ok(done)) => Ok(done),
                    Ok(Err(e)) => Err(format!(
                        "DbExecute exceeded {} ms tick budget and was aborted ({e})",
                        LUA_DB_WRITE_TIMEOUT.as_millis()
                    )),
                    Err(_) => Err(
                        "DbExecute outcome unknown: the Lua SQLite worker did not answer"
                            .to_owned(),
                    ),
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("DbExecute failed: Lua SQLite WAL worker disconnected".to_owned())
            }
        }
    }
}

impl KvpBridge for ServerDbHandle {
    fn get_kvp(&self, resource: &str, key: &str) -> Result<Option<KvpValue>, ScriptError> {
        let res = validate_kvp_resource(resource)?;
        let k = validate_kvp_key(key)?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.inner.lua_tx.lock().expect("lua db tx lock");
            guard
                .try_send(LuaDbCommand::KvpGet {
                    resource: res,
                    key: k,
                    reply: reply_tx,
                    deadline: Instant::now() + LUA_KVP_TIMEOUT,
                })
                .map_err(|_| ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: "KVP SQLite worker queue is full or disconnected".to_owned(),
                })?;
        }
        match reply_rx.recv_timeout(LUA_KVP_TIMEOUT) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.inner.lua_interrupt.interrupt();
                Err(ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: "KVP get exceeded tick budget".to_owned(),
                })
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ScriptError::Runtime {
                resource: resource.to_owned(),
                message: "KVP SQLite worker disconnected".to_owned(),
            }),
        }
    }

    fn set_kvp(&self, resource: &str, key: &str, value: KvpValue) -> Result<(), ScriptError> {
        let res = validate_kvp_resource(resource)?;
        let k = validate_kvp_key(key)?;
        validate_kvp_value(&value)?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.inner.lua_tx.lock().expect("lua db tx lock");
            guard
                .try_send(LuaDbCommand::KvpSet {
                    resource: res,
                    key: k,
                    value,
                    reply: reply_tx,
                    deadline: Instant::now() + LUA_KVP_TIMEOUT,
                })
                .map_err(|_| ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: "KVP SQLite worker queue is full or disconnected".to_owned(),
                })?;
        }
        match reply_rx.recv_timeout(LUA_KVP_TIMEOUT) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.inner.lua_interrupt.interrupt();
                Err(ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: "KVP set exceeded tick budget".to_owned(),
                })
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ScriptError::Runtime {
                resource: resource.to_owned(),
                message: "KVP SQLite worker disconnected".to_owned(),
            }),
        }
    }

    fn delete_kvp(&self, resource: &str, key: &str) -> Result<bool, ScriptError> {
        let res = validate_kvp_resource(resource)?;
        let k = validate_kvp_key(key)?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.inner.lua_tx.lock().expect("lua db tx lock");
            guard
                .try_send(LuaDbCommand::KvpDelete {
                    resource: res,
                    key: k,
                    reply: reply_tx,
                    deadline: Instant::now() + LUA_KVP_TIMEOUT,
                })
                .map_err(|_| ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: "KVP SQLite worker queue is full or disconnected".to_owned(),
                })?;
        }
        match reply_rx.recv_timeout(LUA_KVP_TIMEOUT) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.inner.lua_interrupt.interrupt();
                Err(ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: "KVP delete exceeded tick budget".to_owned(),
                })
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ScriptError::Runtime {
                resource: resource.to_owned(),
                message: "KVP SQLite worker disconnected".to_owned(),
            }),
        }
    }

    fn list_kvp_keys(&self, resource: &str, prefix: &str) -> Result<Vec<String>, ScriptError> {
        let res = validate_kvp_resource(resource)?;
        let pref = validate_kvp_prefix(prefix)?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.inner.lua_tx.lock().expect("lua db tx lock");
            guard
                .try_send(LuaDbCommand::KvpList {
                    resource: res,
                    prefix: pref,
                    reply: reply_tx,
                    deadline: Instant::now() + LUA_KVP_TIMEOUT,
                })
                .map_err(|_| ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: "KVP SQLite worker queue is full or disconnected".to_owned(),
                })?;
        }
        match reply_rx.recv_timeout(LUA_KVP_TIMEOUT) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.inner.lua_interrupt.interrupt();
                Err(ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: "KVP list exceeded tick budget".to_owned(),
                })
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ScriptError::Runtime {
                resource: resource.to_owned(),
                message: "KVP SQLite worker disconnected".to_owned(),
            }),
        }
    }
}

/// Owned off-tick SQLite WAL worker lifecycle handle held by [`crate::Server`].
pub struct ServerDb {
    handle: ServerDbHandle,
    worker: Option<JoinHandle<()>>,
    lua_worker: Option<JoinHandle<()>>,
}

impl ServerDb {
    /// Opens (or creates) the SQLite WAL database at `db_path`, applies schema migrations,
    /// auto-imports legacy `.json` stores when the corresponding DB table is empty, and spawns
    /// the dedicated off-tick writer thread.
    pub fn open(
        db_path: &Path,
        legacy_characters: Option<&Path>,
        legacy_economy: Option<&Path>,
        legacy_bans: Option<&Path>,
    ) -> Result<(Self, LoadedDbSnapshot), String> {
        Self::open_with_postgres(
            db_path,
            legacy_characters,
            legacy_economy,
            legacy_bans,
            None,
        )
    }

    /// Like [`Self::open`], with PostgreSQL as the store of record for the core tables when
    /// `postgres` is set (see [`crate::pg_mirror`]). Fails if PostgreSQL cannot be reached.
    pub fn open_with_postgres(
        db_path: &Path,
        legacy_characters: Option<&Path>,
        legacy_economy: Option<&Path>,
        legacy_bans: Option<&Path>,
        postgres: Option<crate::pg_wire::PgConfig>,
    ) -> Result<(Self, LoadedDbSnapshot), String> {
        Self::open_with_remote(
            db_path,
            legacy_characters,
            legacy_economy,
            legacy_bans,
            postgres.map(crate::remote_db::RemoteConfig::Postgres),
        )
    }

    /// Like [`Self::open`], with PostgreSQL, MySQL or MariaDB as the store of record when
    /// `remote` is set (see [`crate::pg_mirror`]). Fails if that database cannot be reached.
    pub fn open_with_remote(
        db_path: &Path,
        legacy_characters: Option<&Path>,
        legacy_economy: Option<&Path>,
        legacy_bans: Option<&Path>,
        postgres: Option<crate::remote_db::RemoteConfig>,
    ) -> Result<(Self, LoadedDbSnapshot), String> {
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create DB directory {}: {e}", parent.display()))?;
        }

        crate::config::precreate_private_db_file(db_path);
        let mut conn = Connection::open(db_path)
            .map_err(|e| format!("failed to open SQLite DB {}: {e}", db_path.display()))?;
        configure_wal_pragmas(&conn)?;
        backup_before_schema_upgrade(&conn, db_path)?;
        let schema_version = run_migrations(&mut conn)?;
        crate::player_blocks::ensure_player_blocks_schema(&conn)?;
        let mut synced_scripts = None;
        if let Some(cfg) = &postgres {
            let (product, target) = (cfg.product(), cfg.target());
            let report = crate::pg_mirror::startup_sync(&mut conn, cfg)
                .map_err(|e| format!("{product} ({target}): {e}"))?;
            if report.pulled {
                tracing::info!(
                    rows = report.rows,
                    database = product,
                    "loaded core data from the database (store of record)"
                );
            } else if report.pushed_unsynced {
                tracing::warn!(
                    rows = report.rows,
                    database = product,
                    "uploaded local changes the database missed during the last run"
                );
            } else {
                tracing::info!(
                    rows = report.rows,
                    database = product,
                    "the database was empty: uploaded the local data to it once"
                );
            }
            synced_scripts = crate::pg_script_mirror::startup_sync(&conn, cfg)
                .map_err(|e| format!("{product} ({target}): {e}"))?;
        }

        let mut snapshot = LoadedDbSnapshot {
            schema_version,
            ..LoadedDbSnapshot::default()
        };

        // Legacy `.json` stores are imported once, into an empty table, and a damaged legacy
        // file stops the start instead of importing a part of it (or nothing).
        let damaged = |path: &Path, e: std::io::Error| {
            format!(
                "legacy file {} could not be imported ({e}); repair it or move it away, then \
                 start again",
                path.display()
            )
        };
        snapshot.characters = load_characters(&conn)?;
        if let Some(path) = legacy_characters
            && !legacy_import_done(&conn, "characters")?
        {
            if snapshot.characters.is_empty() && path.exists() {
                let legacy = CharacterStore::load(path).map_err(|e| damaged(path, e))?;
                let recs: Vec<CharacterRecord> = legacy.records().cloned().collect();
                if !recs.is_empty() {
                    import_characters_tx(&mut conn, &recs)?;
                    snapshot.imported_legacy_characters = recs.len();
                    snapshot.characters = recs;
                }
            }
            mark_legacy_import_done(&conn, "characters")?;
        }

        snapshot.economy_accounts = load_economy(&conn)?;
        if let Some(path) = legacy_economy
            && !legacy_import_done(&conn, "economy")?
        {
            if snapshot.economy_accounts.is_empty() && path.exists() {
                let legacy = EconomyStore::load(path).map_err(|e| damaged(path, e))?;
                let accs: Vec<PlayerAccount> = legacy.accounts().cloned().collect();
                if !accs.is_empty() {
                    import_economy_tx(&mut conn, &accs)?;
                    snapshot.imported_legacy_economy = accs.len();
                    snapshot.economy_accounts = accs;
                }
            }
            mark_legacy_import_done(&conn, "economy")?;
        }

        snapshot.bans = load_bans(&conn)?;
        if let Some(path) = legacy_bans
            && !legacy_import_done(&conn, "bans")?
        {
            if snapshot.bans.is_empty() && path.exists() {
                let legacy = BanList::load(path).map_err(|e| damaged(path, e))?;
                let entries = legacy.entries().to_vec();
                if !entries.is_empty() {
                    replace_bans_tx(&mut conn, &entries)?;
                    snapshot.imported_legacy_bans = entries.len();
                    snapshot.bans = entries;
                }
            }
            mark_legacy_import_done(&conn, "bans")?;
        }
        if let Some(cfg) = &postgres
            && (snapshot.imported_legacy_characters > 0
                || snapshot.imported_legacy_economy > 0
                || snapshot.imported_legacy_bans > 0)
        {
            crate::pg_mirror::push_all(&conn, cfg)
                .map_err(|e| format!("{}: upload imported legacy data: {e}", cfg.product()))?;
        }
        snapshot.whitelist_ids = load_whitelist(&conn)?;
        snapshot.world_vehicles = load_world_vehicles(&conn)?;
        snapshot.world_props = load_world_props(&conn)?;
        snapshot.ace_principals = load_ace_principals(&conn)?;
        snapshot.ace_rules = load_ace_rules(&conn)?;
        snapshot.history = crate::server::history::History::load(&conn)
            .map_err(|e| format!("load local staff history: {e}"))?;

        // Open a dedicated WAL-mode SQLite connection exclusively for sandboxed Lua queries so
        // `lua_interrupt.interrupt()` on a slow Lua query can NEVER abort authoritative persistence!
        let lua_conn = Connection::open(db_path)
            .map_err(|e| format!("failed to open Lua SQLite DB {}: {e}", db_path.display()))?;
        configure_lua_conn_pragmas(&lua_conn)?;

        let (tx, rx) = mpsc::sync_channel::<DbCommand>(DB_QUEUE_CAPACITY);
        let (lua_tx, lua_rx) = mpsc::sync_channel::<LuaDbCommand>(LUA_DB_QUEUE_CAPACITY);
        let lua_interrupt = lua_conn.get_interrupt_handle();
        let handle = ServerDbHandle {
            inner: Arc::new(DbHandleInner {
                tx: Mutex::new(tx),
                lua_tx: Mutex::new(lua_tx),
                lua_interrupt,
                pending_writes: AtomicUsize::new(0),
                enqueued_writes: AtomicU64::new(0),
                dropped_writes: AtomicU64::new(0),
                blocked_enqueues: AtomicU64::new(0),
                enqueue_wait_micros: AtomicU64::new(0),
                pg_mirror: Mutex::new(None),
                pg_scripts: Mutex::new(None),
            }),
        };
        let mut script_writes = None;
        if let Some(cfg) = postgres {
            if let Some(synced) = synced_scripts {
                let scripts =
                    crate::pg_script_mirror::PgScriptMirror::spawn(db_path, cfg.clone(), synced)?;
                script_writes = Some(scripts.writes());
                *handle.inner.pg_scripts.lock().expect("pg scripts lock") = Some(scripts);
            }
            let mirror = crate::pg_mirror::PgMirror::spawn(db_path, cfg)?;
            *handle.inner.pg_mirror.lock().expect("pg mirror lock") = Some(mirror);
        }
        let worker_inner = handle.inner.clone();
        let worker = thread::Builder::new()
            .name("larp-sqlite-wal".to_owned())
            .spawn(move || worker_loop(conn, rx, worker_inner))
            .map_err(|e| format!("failed to spawn SQLite WAL worker thread: {e}"))?;
        let lua_worker = thread::Builder::new()
            .name("larp-sqlite-lua".to_owned())
            .spawn(move || lua_worker_loop(lua_conn, lua_rx, script_writes))
            .map_err(|e| format!("failed to spawn Lua SQLite worker thread: {e}"))?;

        Ok((
            Self {
                handle,
                worker: Some(worker),
                lua_worker: Some(lua_worker),
            },
            snapshot,
        ))
    }

    pub fn handle(&self) -> ServerDbHandle {
        self.handle.clone()
    }

    pub fn enqueue_upsert_character(&self, record: CharacterRecord) {
        self.handle.enqueue_upsert_character(record);
    }

    pub fn enqueue_upsert_economy(&self, account: PlayerAccount) {
        self.handle.enqueue_upsert_economy(account);
    }

    pub fn enqueue_replace_bans(&self, entries: Vec<BanEntry>) {
        self.handle.enqueue_replace_bans(entries);
    }

    pub fn enqueue_replace_whitelist(&self, ids: Vec<String>) {
        self.handle.enqueue_replace_whitelist(ids);
    }

    pub fn enqueue_replace_world_vehicles(&self, vehicles: Vec<PersistedWorldVehicle>) {
        self.handle.enqueue_replace_world_vehicles(vehicles);
    }

    pub fn enqueue_replace_world_props(&self, props: Vec<PersistedWorldProp>) {
        self.handle.enqueue_replace_world_props(props);
    }

    pub fn enqueue_replace_ace(
        &self,
        principals: Vec<(String, String)>,
        rules: Vec<(String, String, bool)>,
    ) {
        self.handle.enqueue_replace_ace(principals, rules);
    }

    pub fn enqueue_replace_player_blocks(
        &self,
        blocker_identity: americasm_proto::PlayerIdentityId,
        records: Vec<crate::player_blocks::ServerBlockRecord>,
    ) {
        self.handle
            .enqueue_replace_player_blocks(blocker_identity, records);
    }

    pub fn load_player_blocks(
        &self,
        server_pubkey: &[u8; 32],
    ) -> Result<
        (
            crate::player_blocks::ServerBlockRegistry,
            crate::player_blocks::ServerBlockLoadStats,
        ),
        String,
    > {
        self.handle.load_player_blocks(server_pubkey)
    }

    pub fn flush(&self) -> Result<(), String> {
        self.handle.flush()
    }

    /// Flushes all pending writes, checkpoints the SQLite WAL, and joins both worker threads.
    pub fn shutdown(&mut self) -> Result<(), String> {
        if let Some(lua_join) = self.lua_worker.take() {
            self.handle.inner.lua_interrupt.interrupt();
            {
                let guard = self.handle.inner.lua_tx.lock().expect("lua db tx lock");
                if guard.send(LuaDbCommand::Shutdown).is_err() {
                    tracing::warn!("Lua SQLite worker already stopped");
                }
            }
            let _ = lua_join.join();
        }
        let Some(join) = self.worker.take() else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let send_ok = {
            let guard = self.handle.inner.tx.lock().expect("db tx lock");
            guard.send(DbCommand::Shutdown(reply_tx)).is_ok()
        };
        let res = if send_ok {
            reply_rx
                .recv_timeout(FLUSH_DB_TIMEOUT)
                .map_err(|e| format!("SQLite WAL shutdown wait failed: {e}"))
                .and_then(|inner| inner)
        } else {
            Ok(())
        };
        let _ = join.join();
        let mirror = self
            .handle
            .inner
            .pg_mirror
            .lock()
            .expect("pg mirror lock")
            .take();
        if let Some(mut m) = mirror
            && let Err(err) = m.shutdown()
        {
            tracing::warn!(%err, "database: not every change was saved before shutdown");
        }
        let scripts = self
            .handle
            .inner
            .pg_scripts
            .lock()
            .expect("pg scripts lock")
            .take();
        if let Some(mut m) = scripts
            && let Err(err) = m.shutdown()
        {
            tracing::warn!(%err, "database: not all script data was saved before shutdown");
        }
        res
    }
}

impl Drop for ServerDb {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn configure_wal_pragmas(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 10;",
    )
    .map_err(|e| format!("failed to configure SQLite WAL pragmas: {e}"))
}

fn configure_lua_conn_pragmas(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(&format!(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 10;
         PRAGMA trusted_schema = OFF;
         PRAGMA cell_size_check = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA max_page_count = {LUA_SQLITE_MAX_PAGE_COUNT};"
    ))
    .map_err(|e| format!("failed to configure isolated Lua SQLite pragmas: {e}"))
}

/// Copies the database next to itself (`<name>.before-v<new>.bak`) when this version is about to
/// upgrade its schema, so an owner who forgot a backup can still go back. A new database, one
/// already at the current version, or one whose copy already exists is left alone. If the copy
/// cannot be made the server does not start, because the upgrade cannot be undone.
fn backup_before_schema_upgrade(conn: &Connection, db_path: &Path) -> Result<Option<PathBuf>, String> {
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("failed to read the database schema version: {e}"))?;
    if !has_table {
        return Ok(None);
    }
    let current: i64 = conn
        .query_row("SELECT COALESCE(MAX(version), 0) FROM schema_migrations", [], |row| row.get(0))
        .map_err(|e| format!("failed to read the database schema version: {e}"))?;
    if current == 0 || current >= CURRENT_SCHEMA_VERSION {
        return Ok(None);
    }
    let mut name = db_path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".before-v{CURRENT_SCHEMA_VERSION}.bak"));
    let backup = db_path.with_file_name(name);
    if backup.exists() {
        return Ok(None);
    }
    conn.execute("VACUUM INTO ?1", [backup.to_string_lossy().as_ref()])
        .map_err(|e| {
            format!(
                "this version upgrades the database from schema {current} to {CURRENT_SCHEMA_VERSION} and could not save a backup first to {}: {e}. Free disk space or copy the database yourself, then start again",
                backup.display()
            )
        })?;
    tracing::info!(
        backup = %backup.display(),
        from = current,
        to = CURRENT_SCHEMA_VERSION,
        "saved a copy of the database before upgrading its schema"
    );
    Ok(Some(backup))
}

fn run_migrations(conn: &mut Connection) -> Result<i64, String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             version INTEGER PRIMARY KEY,
             name TEXT NOT NULL,
             applied_unix_secs INTEGER NOT NULL
         );",
    )
    .map_err(|e| format!("failed to create schema_migrations table: {e}"))?;

    let current: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("failed to query schema_migrations: {e}"))?;

    if current < 1 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("migration v1 begin failed: {e}"))?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS characters (
                 cta_id TEXT PRIMARY KEY,
                 locked INTEGER NOT NULL,
                 first_name TEXT NOT NULL,
                 last_name TEXT NOT NULL,
                 ped_model INTEGER NOT NULL,
                 hair_style INTEGER NOT NULL,
                 hair_color INTEGER NOT NULL,
                 beard_style INTEGER NOT NULL,
                 top_drawable INTEGER NOT NULL,
                 top_texture INTEGER NOT NULL,
                 pants_drawable INTEGER NOT NULL,
                 pants_texture INTEGER NOT NULL,
                 shoes_drawable INTEGER NOT NULL,
                 shoes_texture INTEGER NOT NULL,
                 accessories_drawable INTEGER NOT NULL,
                 accessories_texture INTEGER NOT NULL,
                 updated_unix_secs INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS economy_accounts (
                 cta_id TEXT PRIMARY KEY,
                 cash INTEGER NOT NULL,
                 bank INTEGER NOT NULL,
                 max_weight REAL NOT NULL,
                 weapons_csv TEXT NOT NULL,
                 items_csv TEXT NOT NULL,
                 updated_unix_secs INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS bans (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 identity_id TEXT,
                 ip TEXT,
                 reason TEXT NOT NULL,
                 created_unix_secs INTEGER NOT NULL,
                 expires_unix_secs INTEGER
             );",
        )
        .map_err(|e| format!("migration v1 DDL failed: {e}"))?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, name, applied_unix_secs) VALUES (?1, ?2, ?3)",
            params![1i64, "001_initial_core_tables", now_unix_i64()],
        )
        .map_err(|e| format!("migration v1 record failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("migration v1 commit failed: {e}"))?;
    }

    if current < 2 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("migration v2 begin failed: {e}"))?;
        tx.execute_batch(
            "ALTER TABLE economy_accounts ADD COLUMN custom_accounts_csv TEXT NOT NULL DEFAULT '';",
        )
        .map_err(|e| format!("migration v2 DDL failed: {e}"))?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, name, applied_unix_secs) VALUES (?1, ?2, ?3)",
            params![2i64, "002_economy_custom_accounts", now_unix_i64()],
        )
        .map_err(|e| format!("migration v2 record failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("migration v2 commit failed: {e}"))?;
    }

    if current < 3 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("migration v3 begin failed: {e}"))?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS whitelist (
                 cta_id TEXT PRIMARY KEY,
                 added_unix_secs INTEGER NOT NULL
             );",
        )
        .map_err(|e| format!("migration v3 DDL failed: {e}"))?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, name, applied_unix_secs) VALUES (?1, ?2, ?3)",
            params![3i64, "003_whitelist_table", now_unix_i64()],
        )
        .map_err(|e| format!("migration v3 record failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("migration v3 commit failed: {e}"))?;
    }

    if current < 4 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("migration v4 begin failed: {e}"))?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS world_vehicles (
                 net_id INTEGER PRIMARY KEY,
                 model INTEGER NOT NULL,
                 pos_x REAL NOT NULL,
                 pos_y REAL NOT NULL,
                 pos_z REAL NOT NULL,
                 qx REAL NOT NULL,
                 qy REAL NOT NULL,
                 qz REAL NOT NULL,
                 qw REAL NOT NULL,
                 routing_bucket INTEGER NOT NULL DEFAULT 0,
                 updated_unix_secs INTEGER NOT NULL
             );",
        )
        .map_err(|e| format!("migration v4 DDL failed: {e}"))?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, name, applied_unix_secs) VALUES (?1, ?2, ?3)",
            params![4i64, "004_world_vehicles_table", now_unix_i64()],
        )
        .map_err(|e| format!("migration v4 record failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("migration v4 commit failed: {e}"))?;
    }

    if current < 5 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("migration v5 begin failed: {e}"))?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS ace_principals (
                 child_principal TEXT NOT NULL,
                 parent_principal TEXT NOT NULL,
                 created_unix_secs INTEGER NOT NULL,
                 PRIMARY KEY (child_principal, parent_principal)
             );
             CREATE TABLE IF NOT EXISTS ace_rules (
                 principal TEXT NOT NULL,
                 object TEXT NOT NULL,
                 allow INTEGER NOT NULL,
                 created_unix_secs INTEGER NOT NULL,
                 PRIMARY KEY (principal, object)
             );",
        )
        .map_err(|e| format!("migration v5 DDL failed: {e}"))?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, name, applied_unix_secs) VALUES (?1, ?2, ?3)",
            params![5i64, "005_ace_tables", now_unix_i64()],
        )
        .map_err(|e| format!("migration v5 record failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("migration v5 commit failed: {e}"))?;
    }

    if current < 6 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("migration v6 begin failed: {e}"))?;
        tx.execute_batch(
            "ALTER TABLE world_vehicles ADD COLUMN plate TEXT NOT NULL DEFAULT '';
             ALTER TABLE world_vehicles ADD COLUMN color_primary INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE world_vehicles ADD COLUMN color_secondary INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE world_vehicles ADD COLUMN body_health REAL NOT NULL DEFAULT 1000.0;
             ALTER TABLE world_vehicles ADD COLUMN engine_health REAL NOT NULL DEFAULT 1000.0;
             ALTER TABLE world_vehicles ADD COLUMN locked INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE world_vehicles ADD COLUMN owner_identity TEXT NOT NULL DEFAULT '';",
        )
        .map_err(|e| format!("migration v6 DDL failed: {e}"))?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, name, applied_unix_secs) VALUES (?1, ?2, ?3)",
            params![6i64, "006_world_vehicles_metadata", now_unix_i64()],
        )
        .map_err(|e| format!("migration v6 record failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("migration v6 commit failed: {e}"))?;
    }

    if current < 7 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("migration v7 begin failed: {e}"))?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS world_props (
                 net_id INTEGER PRIMARY KEY,
                 model INTEGER NOT NULL,
                 pos_x REAL NOT NULL,
                 pos_y REAL NOT NULL,
                 pos_z REAL NOT NULL,
                 qx REAL NOT NULL,
                 qy REAL NOT NULL,
                 qz REAL NOT NULL,
                 qw REAL NOT NULL,
                 routing_bucket INTEGER NOT NULL DEFAULT 0,
                 frozen INTEGER NOT NULL DEFAULT 1,
                 owner_resource TEXT NOT NULL DEFAULT '',
                 meta_json TEXT NOT NULL DEFAULT '',
                 updated_unix_secs INTEGER NOT NULL
             );",
        )
        .map_err(|e| format!("migration v7 DDL failed: {e}"))?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, name, applied_unix_secs) VALUES (?1, ?2, ?3)",
            params![7i64, "007_world_props", now_unix_i64()],
        )
        .map_err(|e| format!("migration v7 record failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("migration v7 commit failed: {e}"))?;
    }

    if current < 8 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("migration v8 begin failed: {e}"))?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS resource_kvp (
                 resource TEXT NOT NULL,
                 k TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 val TEXT NOT NULL,
                 updated_at INTEGER NOT NULL,
                 PRIMARY KEY (resource, k)
             );
             CREATE INDEX IF NOT EXISTS idx_resource_kvp_resource ON resource_kvp(resource);",
        )
        .map_err(|e| format!("migration v8 DDL failed: {e}"))?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, name, applied_unix_secs) VALUES (?1, ?2, ?3)",
            params![8i64, "008_resource_kvp", now_unix_i64()],
        )
        .map_err(|e| format!("migration v8 record failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("migration v8 commit failed: {e}"))?;
    }

    if current < 9 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("migration v9 begin failed: {e}"))?;
        // Hat and glasses slots, worn together with the accessory, and the T-shirt under an open
        // top. Existing characters get none (the plain T-shirt).
        tx.execute_batch(
            "ALTER TABLE characters ADD COLUMN hat INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE characters ADD COLUMN glasses INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE characters ADD COLUMN undershirt INTEGER NOT NULL DEFAULT 0;",
        )
        .map_err(|e| format!("migration v9 DDL failed: {e}"))?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, name, applied_unix_secs) VALUES (?1, ?2, ?3)",
            params![9i64, "009_character_hat_glasses_undershirt", now_unix_i64()],
        )
        .map_err(|e| format!("migration v9 record failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("migration v9 commit failed: {e}"))?;
    }

    if current < 10 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("migration v10 begin failed: {e}"))?;
        // A game character's outfit (1.0.0). Existing characters wear their model's default.
        tx.execute_batch("ALTER TABLE characters ADD COLUMN outfit INTEGER NOT NULL DEFAULT 0;")
            .map_err(|e| format!("migration v10 DDL failed: {e}"))?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, name, applied_unix_secs) VALUES (?1, ?2, ?3)",
            params![10i64, "010_character_outfit", now_unix_i64()],
        )
        .map_err(|e| format!("migration v10 record failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("migration v10 commit failed: {e}"))?;
    }

    if current < 11 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("migration v11 begin failed: {e}"))?;
        // The server's own bookkeeping: one-time legacy JSON import markers and the PostgreSQL
        // change counter (see `crate::pg_mirror`).
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS server_meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );",
        )
        .map_err(|e| format!("migration v11 DDL failed: {e}"))?;
        if current >= 1 {
            // Every earlier start of an existing database already ran the legacy JSON import,
            // so an emptied table must never import the old file again.
            for kind in LEGACY_IMPORT_KINDS {
                tx.execute(
                    "INSERT OR IGNORE INTO server_meta (key, value) VALUES (?1, ?2)",
                    params![legacy_import_key(kind), "done before schema v11"],
                )
                .map_err(|e| format!("migration v11 marker failed: {e}"))?;
            }
        }
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, name, applied_unix_secs) VALUES (?1, ?2, ?3)",
            params![11i64, "011_server_meta", now_unix_i64()],
        )
        .map_err(|e| format!("migration v11 record failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("migration v11 commit failed: {e}"))?;
    }

    if current < 12 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("migration v12 begin failed: {e}"))?;
        // 4.0 Creator settings (`AppearanceSetting::list_to_text`). Existing characters have none.
        // Checked first, so a database whose marker was removed by hand upgrades again cleanly.
        let has_column: bool = tx
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('characters') WHERE name = 'settings'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|e| format!("migration v12 column check failed: {e}"))?
            > 0;
        if !has_column {
            tx.execute_batch(
                "ALTER TABLE characters ADD COLUMN settings TEXT NOT NULL DEFAULT '';",
            )
            .map_err(|e| format!("migration v12 DDL failed: {e}"))?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, name, applied_unix_secs) VALUES (?1, ?2, ?3)",
            params![12i64, "012_character_settings", now_unix_i64()],
        )
        .map_err(|e| format!("migration v12 record failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("migration v12 commit failed: {e}"))?;
    }

    Ok(CURRENT_SCHEMA_VERSION)
}

/// First wait before writes kept from a failed batch are tried again; it doubles per failure.
const RETRY_MIN_BACKOFF: Duration = Duration::from_millis(100);

/// Longest wait between retries of kept writes.
const RETRY_MAX_BACKOFF: Duration = Duration::from_secs(5);

/// The row or table a write command replaces.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum WriteKey {
    History(i64),
    Character(String),
    Economy(String),
    Bans,
    Whitelist,
    WorldVehicles,
    WorldProps,
    Ace,
    PlayerBlocks(String),
}

fn write_key(cmd: &DbCommand) -> Option<WriteKey> {
    Some(match cmd {
        DbCommand::History(e) => WriteKey::History(e.slot()),
        DbCommand::UpsertCharacter(rec) => WriteKey::Character(rec.cta_id.clone()),
        DbCommand::UpsertEconomy(acc) => WriteKey::Economy(acc.cta_id.clone()),
        DbCommand::ReplaceBans(_) => WriteKey::Bans,
        DbCommand::ReplaceWhitelist(_) => WriteKey::Whitelist,
        DbCommand::ReplaceWorldVehicles(_) => WriteKey::WorldVehicles,
        DbCommand::ReplaceWorldProps(_) => WriteKey::WorldProps,
        DbCommand::ReplaceAce { .. } => WriteKey::Ace,
        DbCommand::ReplacePlayerBlocks {
            blocker_identity, ..
        } => WriteKey::PlayerBlocks(blocker_identity.as_str().to_owned()),
        DbCommand::TransferEconomy(_)
        | DbCommand::LoadPlayerBlocks { .. }
        | DbCommand::Flush(_)
        | DbCommand::Shutdown(_) => {
            return None;
        }
    })
}

/// Writes a failed batch left uncommitted. They stay in memory in order and are retried as one
/// transaction until it commits. A later write of the same row or table replaces the kept one:
/// both would land in that one transaction, so the end state is the same and memory stays
/// bounded by the number of distinct rows.
#[derive(Default)]
struct RetainedWrites {
    cmds: Vec<DbCommand>,
    slots: HashMap<WriteKey, usize>,
    /// Queue commands (counted in `pending_writes`) these stand for.
    absorbed: usize,
}

impl RetainedWrites {
    fn is_empty(&self) -> bool {
        self.cmds.is_empty()
    }

    fn push(&mut self, cmd: DbCommand) {
        self.absorbed += 1;
        match cmd {
            // Both sides go into the same retry transaction, so the transfer stays atomic.
            DbCommand::TransferEconomy(pair) => {
                let [from, to] = *pair;
                self.put(DbCommand::UpsertEconomy(from));
                self.put(DbCommand::UpsertEconomy(to));
            }
            other => self.put(other),
        }
    }

    fn put(&mut self, cmd: DbCommand) {
        let Some(key) = write_key(&cmd) else {
            return;
        };
        match self.slots.get(&key) {
            Some(&idx) => self.cmds[idx] = cmd,
            None => {
                self.slots.insert(key, self.cmds.len());
                self.cmds.push(cmd);
            }
        }
    }
}

/// State of the authoritative writer thread.
struct Writer {
    conn: Connection,
    inner: Arc<DbHandleInner>,
    retained: RetainedWrites,
    /// Latest failure while `retained` holds writes; flush, backup and shutdown report it.
    write_error: Option<String>,
    backoff: Duration,
    next_retry: Instant,
    /// Local change counter for the PostgreSQL mirror (see [`crate::pg_mirror`]); `None` when
    /// PostgreSQL is not used.
    pg_seq: Option<i64>,
}

/// Commits `cmds` in one transaction and tells the PostgreSQL mirror what changed.
fn commit_writes(
    conn: &mut Connection,
    inner: &DbHandleInner,
    pg_seq: &mut Option<i64>,
    cmds: &[DbCommand],
) -> Result<(), String> {
    // Staff history belongs to this server and never advances the remote mirror.
    let next_seq = pg_seq
        .filter(|_| cmds.iter().any(|c| !matches!(c, DbCommand::History(_))))
        .map(|s| s.saturating_add(1));
    apply_write_batch(conn, cmds, next_seq)?;
    if let Some(seq) = next_seq {
        *pg_seq = Some(seq);
        if let Some(m) = inner.pg_mirror.lock().expect("pg mirror lock").as_ref() {
            m.mark(cmds.iter().flat_map(mirror_dirty_of).collect(), seq);
        }
    }
    Ok(())
}

impl Writer {
    /// Commits a batch taken from the queue, or keeps it behind earlier failed writes so the
    /// order of writes to one row never changes.
    fn write(&mut self, batch: Vec<DbCommand>) {
        let n = batch.len();
        if self.retained.is_empty() {
            match commit_writes(&mut self.conn, &self.inner, &mut self.pg_seq, &batch) {
                Ok(()) => {
                    self.inner.pending_writes.fetch_sub(n, Ordering::Relaxed);
                    return;
                }
                Err(err) => {
                    tracing::error!(
                        %err,
                        writes = n,
                        "SQLite WAL write batch failed; the writes are kept and retried"
                    );
                    self.write_error = Some(err);
                    self.backoff = RETRY_MIN_BACKOFF;
                    self.next_retry = Instant::now() + self.backoff;
                }
            }
        }
        for cmd in batch {
            self.retained.push(cmd);
        }
        if Instant::now() >= self.next_retry {
            self.retry();
        }
    }

    /// Tries the kept writes again, in one transaction.
    fn retry(&mut self) {
        if self.retained.is_empty() {
            return;
        }
        match commit_writes(
            &mut self.conn,
            &self.inner,
            &mut self.pg_seq,
            &self.retained.cmds,
        ) {
            Ok(()) => {
                let n = std::mem::take(&mut self.retained).absorbed;
                self.inner.pending_writes.fetch_sub(n, Ordering::Relaxed);
                self.write_error = None;
                self.backoff = RETRY_MIN_BACKOFF;
                tracing::info!(
                    writes = n,
                    "SQLite writes kept after a failed batch are now committed"
                );
            }
            Err(err) => {
                self.backoff = (self.backoff * 2).min(RETRY_MAX_BACKOFF);
                self.next_retry = Instant::now() + self.backoff;
                tracing::error!(
                    %err,
                    writes = self.retained.absorbed,
                    retry_in_ms = u64::try_from(self.backoff.as_millis()).unwrap_or(u64::MAX),
                    "SQLite retry of kept writes failed"
                );
                self.write_error = Some(err);
            }
        }
    }

    /// `Err` while any accepted write is not committed yet.
    fn outstanding(&self) -> Result<(), String> {
        match &self.write_error {
            Some(err) if !self.retained.is_empty() => Err(format!(
                "{} write(s) not saved to SQLite yet (kept in memory and retried): {err}",
                self.retained.absorbed
            )),
            _ => Ok(()),
        }
    }
}

/// Legacy JSON stores imported once into SQLite (see [`legacy_import_key`]).
const LEGACY_IMPORT_KINDS: [&str; 3] = ["characters", "economy", "bans"];

fn legacy_import_key(kind: &str) -> String {
    format!("legacy_import_done:{kind}")
}

fn legacy_import_done(conn: &Connection, kind: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT 1 FROM server_meta WHERE key = ?1",
        params![legacy_import_key(kind)],
        |_| Ok(()),
    )
    .map(|()| true)
    .or_else(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => Ok(false),
        e => Err(format!("read legacy import marker failed: {e}")),
    })
}

fn mark_legacy_import_done(conn: &Connection, kind: &str) -> Result<(), String> {
    conn.execute(
        "INSERT OR IGNORE INTO server_meta (key, value) VALUES (?1, ?2)",
        params![
            legacy_import_key(kind),
            format!("imported at unix {}", now_unix_i64())
        ],
    )
    .map(|_| ())
    .map_err(|e| format!("record legacy import marker failed: {e}"))
}

fn worker_loop(conn: Connection, rx: mpsc::Receiver<DbCommand>, inner: Arc<DbHandleInner>) {
    // Counted also while `database_url` is switched off, so the next start with PostgreSQL
    // uploads those changes instead of pulling older rows over them.
    let pg_seq = if inner.pg_mirror.lock().expect("pg mirror lock").is_some()
        || crate::pg_mirror::was_used(&conn)
    {
        Some(crate::pg_mirror::read_local_seq(&conn))
    } else {
        None
    };
    let mut w = Writer {
        conn,
        inner,
        retained: RetainedWrites::default(),
        write_error: None,
        backoff: RETRY_MIN_BACKOFF,
        next_retry: Instant::now(),
        pg_seq,
    };
    let mut deferred: Option<DbCommand> = None;
    loop {
        let cmd = match deferred.take() {
            Some(c) => c,
            None if w.retained.is_empty() => match rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            },
            None => match rx.recv_timeout(w.next_retry.saturating_duration_since(Instant::now())) {
                Ok(c) => c,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    w.retry();
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    w.retry();
                    if let Err(err) = w.outstanding() {
                        tracing::error!(%err, "SQLite writer stopped with unsaved writes");
                    }
                    break;
                }
            },
        };

        match cmd {
            DbCommand::UpsertCharacter(_)
            | DbCommand::UpsertEconomy(_)
            | DbCommand::TransferEconomy(_)
            | DbCommand::ReplaceBans(_)
            | DbCommand::ReplaceWhitelist(_)
            | DbCommand::ReplaceWorldVehicles(_)
            | DbCommand::ReplaceWorldProps(_)
            | DbCommand::History(_)
            | DbCommand::ReplaceAce { .. }
            | DbCommand::ReplacePlayerBlocks { .. } => {
                let mut batch = Vec::with_capacity(8);
                batch.push(cmd);
                while batch.len() < MAX_WRITE_BATCH {
                    match rx.try_recv() {
                        Ok(
                            next @ (DbCommand::UpsertCharacter(_)
                            | DbCommand::UpsertEconomy(_)
                            | DbCommand::TransferEconomy(_)
                            | DbCommand::ReplaceBans(_)
                            | DbCommand::ReplaceWhitelist(_)
                            | DbCommand::ReplaceWorldVehicles(_)
                            | DbCommand::ReplaceWorldProps(_)
                            | DbCommand::History(_)
                            | DbCommand::ReplaceAce { .. }
                            | DbCommand::ReplacePlayerBlocks { .. }),
                        ) => batch.push(next),
                        Ok(other) => {
                            deferred = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                w.write(batch);
            }
            DbCommand::LoadPlayerBlocks {
                server_pubkey,
                reply,
            } => {
                w.retry();
                let res = crate::player_blocks::ServerBlockRegistry::open_from_sqlite(
                    &server_pubkey,
                    &mut w.conn,
                );
                let _ = reply.send(res);
            }
            DbCommand::Flush(reply) => {
                // A barrier tries kept writes right away instead of waiting for the backoff.
                w.retry();
                let _ = reply.send(w.outstanding());
            }
            DbCommand::Shutdown(reply) => {
                w.retry();
                let res = w
                    .conn
                    .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                    .map_err(|e| format!("WAL checkpoint failed: {e}"));
                let _ = reply.send(w.outstanding().and(res));
                break;
            }
        }
    }
}

/// Runs a script write. With `count`, the write and its PostgreSQL change counter commit together
/// (see [`crate::pg_script_mirror`]).
fn script_write<T, E>(
    conn: &Connection,
    count: bool,
    fail: impl Fn(String) -> E,
    write: impl FnOnce(&Connection) -> Result<T, E>,
) -> Result<T, E> {
    if !count {
        return write(conn);
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(|e| fail(format!("script write BEGIN failed: {e}")))?;
    crate::pg_script_mirror::count_write(&tx).map_err(&fail)?;
    let out = write(&tx)?;
    tx.commit()
        .map_err(|e| fail(format!("script write COMMIT failed: {e}")))?;
    Ok(out)
}

fn lua_worker_loop(
    conn: Connection,
    rx: mpsc::Receiver<LuaDbCommand>,
    script_writes: Option<crate::pg_script_mirror::ScriptWrites>,
) {
    let count = crate::pg_script_mirror::counts_writes(&conn);
    let written = || {
        if let Some(w) = &script_writes {
            w.written();
        }
    };
    while let Ok(cmd) = rx.recv() {
        match cmd {
            LuaDbCommand::Query {
                resource,
                sql,
                params,
                reply,
                deadline,
            } => {
                // Caller already timed out: running it now would be an unreported (double) write/read.
                if Instant::now() >= deadline {
                    let _ = reply.send(Err("DbQuery expired in queue and was skipped".to_owned()));
                    continue;
                }
                let res = exec_lua_query(&conn, &resource, &sql, &params);
                let _ = reply.send(res);
            }
            LuaDbCommand::Execute {
                resource,
                sql,
                params,
                reply,
                deadline,
            } => {
                if Instant::now() >= deadline {
                    let _ =
                        reply.send(Err("DbExecute expired in queue and was skipped".to_owned()));
                    continue;
                }
                let res = script_write(&conn, count, std::convert::identity, |c| {
                    exec_lua_execute(c, &resource, &sql, &params)
                })
                .map(|affected| {
                    let id = if affected == 0 {
                        0
                    } else {
                        conn.last_insert_rowid()
                    };
                    (affected, id)
                });
                let _ = reply.send(res);
                written();
            }
            LuaDbCommand::Transaction {
                resource,
                steps,
                reply,
                deadline,
            } => {
                if Instant::now() >= deadline {
                    let _ = reply.send(Err(
                        "transaction expired in queue and was skipped (nothing was applied)"
                            .to_owned(),
                    ));
                    continue;
                }
                let _ = reply.send(exec_lua_transaction(&conn, &resource, &steps));
                written();
            }
            LuaDbCommand::ChangeColumn {
                resource,
                change,
                reply,
                deadline,
            } => {
                if Instant::now() >= deadline {
                    let _ = reply.send(Err(
                        "column change expired in queue and was skipped (nothing changed)"
                            .to_owned(),
                    ));
                    continue;
                }
                let _ = reply.send(exec_lua_change_column(&conn, &resource, &change));
                written();
            }
            LuaDbCommand::KvpGet {
                resource,
                key,
                reply,
                deadline,
            } => {
                if Instant::now() >= deadline {
                    let _ = reply.send(Err(ScriptError::Runtime {
                        resource,
                        message: "KVP get expired in queue".to_owned(),
                    }));
                    continue;
                }
                let _ = reply.send(exec_kvp_get(&conn, &resource, &key));
            }
            LuaDbCommand::KvpSet {
                resource,
                key,
                value,
                reply,
                deadline,
            } => {
                if Instant::now() >= deadline {
                    let _ = reply.send(Err(ScriptError::Runtime {
                        resource,
                        message: "KVP set expired in queue".to_owned(),
                    }));
                    continue;
                }
                let fail = |message| ScriptError::Runtime {
                    resource: resource.clone(),
                    message,
                };
                let _ = reply.send(script_write(&conn, count, fail, |c| {
                    exec_kvp_set(c, &resource, &key, &value)
                }));
                written();
            }
            LuaDbCommand::KvpDelete {
                resource,
                key,
                reply,
                deadline,
            } => {
                if Instant::now() >= deadline {
                    let _ = reply.send(Err(ScriptError::Runtime {
                        resource,
                        message: "KVP delete expired in queue".to_owned(),
                    }));
                    continue;
                }
                let fail = |message| ScriptError::Runtime {
                    resource: resource.clone(),
                    message,
                };
                let _ = reply.send(script_write(&conn, count, fail, |c| {
                    exec_kvp_delete(c, &resource, &key)
                }));
                written();
            }
            LuaDbCommand::KvpList {
                resource,
                prefix,
                reply,
                deadline,
            } => {
                if Instant::now() >= deadline {
                    let _ = reply.send(Err(ScriptError::Runtime {
                        resource,
                        message: "KVP list expired in queue".to_owned(),
                    }));
                    continue;
                }
                let _ = reply.send(exec_kvp_list(&conn, &resource, &prefix));
            }
            LuaDbCommand::Shutdown => break,
        }
    }
}

fn exec_kvp_get(
    conn: &Connection,
    resource: &str,
    key: &str,
) -> Result<Option<KvpValue>, ScriptError> {
    let mut stmt = conn
        .prepare_cached("SELECT kind, val FROM resource_kvp WHERE resource = ?1 AND k = ?2")
        .map_err(|e| ScriptError::Runtime {
            resource: resource.to_owned(),
            message: format!("KVP select prepare failed: {e}"),
        })?;
    let row: Option<(String, String)> = match stmt.query_row(params![resource, key], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    }) {
        Ok(pair) => Some(pair),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => {
            return Err(ScriptError::Runtime {
                resource: resource.to_owned(),
                message: format!("KVP select failed: {e}"),
            });
        }
    };
    Ok(row.and_then(|(kind, val)| KvpValue::from_storage(&kind, &val)))
}

fn exec_kvp_set(
    conn: &Connection,
    resource: &str,
    key: &str,
    value: &KvpValue,
) -> Result<(), ScriptError> {
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM resource_kvp WHERE resource = ?1 AND k = ?2",
            params![resource, key],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if !exists {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM resource_kvp WHERE resource = ?1",
                params![resource],
                |r| r.get(0),
            )
            .map_err(|e| ScriptError::Runtime {
                resource: resource.to_owned(),
                message: format!("KVP count failed: {e}"),
            })?;
        if count >= MAX_SERVER_KVP_KEYS_PER_RESOURCE as i64 {
            return Err(ScriptError::SandboxViolation(format!(
                "kvp key capacity limit ({MAX_SERVER_KVP_KEYS_PER_RESOURCE}) reached for resource '{resource}'"
            )));
        }
    }
    let kind = value.kind().as_str();
    let val_str = value.to_storage_string();
    conn.execute(
        "INSERT INTO resource_kvp (resource, k, kind, val, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(resource, k) DO UPDATE SET
             kind = excluded.kind,
             val = excluded.val,
             updated_at = excluded.updated_at",
        params![resource, key, kind, val_str, now_unix_i64()],
    )
    .map_err(|e| ScriptError::Runtime {
        resource: resource.to_owned(),
        message: format!("KVP upsert failed: {e}"),
    })?;
    Ok(())
}

fn exec_kvp_delete(conn: &Connection, resource: &str, key: &str) -> Result<bool, ScriptError> {
    let affected = conn
        .execute(
            "DELETE FROM resource_kvp WHERE resource = ?1 AND k = ?2",
            params![resource, key],
        )
        .map_err(|e| ScriptError::Runtime {
            resource: resource.to_owned(),
            message: format!("KVP delete failed: {e}"),
        })?;
    Ok(affected > 0)
}

fn exec_kvp_list(
    conn: &Connection,
    resource: &str,
    prefix: &str,
) -> Result<Vec<String>, ScriptError> {
    let mut stmt = conn
        .prepare_cached("SELECT k FROM resource_kvp WHERE resource = ?1 ORDER BY k ASC")
        .map_err(|e| ScriptError::Runtime {
            resource: resource.to_owned(),
            message: format!("KVP list prepare failed: {e}"),
        })?;
    let rows = stmt
        .query_map(params![resource], |r| r.get::<_, String>(0))
        .map_err(|e| ScriptError::Runtime {
            resource: resource.to_owned(),
            message: format!("KVP list query failed: {e}"),
        })?;
    let mut keys = Vec::new();
    for r in rows {
        let k = r.map_err(|e| ScriptError::Runtime {
            resource: resource.to_owned(),
            message: format!("KVP list row failed: {e}"),
        })?;
        if k.starts_with(prefix) {
            keys.push(k);
        }
    }
    Ok(keys)
}

/// Which PostgreSQL-mirrored rows/tables a write command changes.
fn mirror_dirty_of(cmd: &DbCommand) -> Vec<crate::pg_mirror::Dirty> {
    use crate::pg_mirror::Dirty;
    match cmd {
        DbCommand::UpsertCharacter(rec) => vec![Dirty::Row("characters", rec.cta_id.clone())],
        DbCommand::TransferEconomy(pair) => pair
            .iter()
            .map(|acc| Dirty::Row("economy_accounts", acc.cta_id.clone()))
            .collect(),
        DbCommand::UpsertEconomy(acc) => vec![Dirty::Row("economy_accounts", acc.cta_id.clone())],
        DbCommand::ReplaceBans(_) => vec![Dirty::Table("bans")],
        DbCommand::ReplaceWhitelist(_) => vec![Dirty::Table("whitelist")],
        DbCommand::ReplaceWorldVehicles(_) => vec![Dirty::Table("world_vehicles")],
        DbCommand::ReplaceWorldProps(_) => vec![Dirty::Table("world_props")],
        DbCommand::ReplaceAce { .. } => {
            vec![Dirty::Table("ace_principals"), Dirty::Table("ace_rules")]
        }
        DbCommand::History(_)
        | DbCommand::ReplacePlayerBlocks { .. }
        | DbCommand::LoadPlayerBlocks { .. }
        | DbCommand::Flush(_)
        | DbCommand::Shutdown(_) => Vec::new(),
    }
}

/// Applies `batch` in one transaction. `pg_seq` (PostgreSQL in use) is stored in the same
/// transaction, so the change counter can never disagree with the data it counts.
fn apply_write_batch(
    conn: &mut Connection,
    batch: &[DbCommand],
    pg_seq: Option<i64>,
) -> Result<(), String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("begin write batch failed: {e}"))?;
    let now = now_unix_i64();
    for cmd in batch {
        match cmd {
            DbCommand::History(e) => e.save(&tx)?,
            DbCommand::UpsertCharacter(rec) => upsert_character_in_tx(&tx, rec, now)?,
            DbCommand::TransferEconomy(pair) => {
                for acc in pair.iter() {
                    upsert_economy_in_tx(&tx, acc, now)?;
                }
            }
            DbCommand::UpsertEconomy(acc) => upsert_economy_in_tx(&tx, acc, now)?,
            DbCommand::ReplaceBans(entries) => replace_bans_in_tx(&tx, entries)?,
            DbCommand::ReplaceWhitelist(ids) => replace_whitelist_in_tx(&tx, ids, now)?,
            DbCommand::ReplaceWorldVehicles(vehs) => replace_world_vehicles_in_tx(&tx, vehs, now)?,
            DbCommand::ReplaceWorldProps(props) => replace_world_props_in_tx(&tx, props, now)?,
            DbCommand::ReplaceAce { principals, rules } => {
                replace_ace_in_tx(&tx, principals, rules, now)?;
            }
            DbCommand::ReplacePlayerBlocks {
                blocker_identity,
                records,
            } => {
                crate::player_blocks::save_blocker_records_in_tx(&tx, blocker_identity, records)?;
            }
            _ => {}
        }
    }
    if let Some(seq) = pg_seq {
        crate::pg_mirror::write_local_seq(&tx, seq)?;
    }
    tx.commit()
        .map_err(|e| format!("commit write batch failed: {e}"))
}

fn upsert_character_in_tx(
    tx: &rusqlite::Transaction<'_>,
    rec: &CharacterRecord,
    now: i64,
) -> Result<(), String> {
    let a = &rec.appearance;
    tx.execute(
        "INSERT OR REPLACE INTO characters (
             cta_id, locked, first_name, last_name, ped_model,
             hair_style, hair_color, beard_style,
             top_drawable, top_texture, pants_drawable, pants_texture,
             shoes_drawable, shoes_texture, accessories_drawable, accessories_texture,
             updated_unix_secs, hat, glasses, undershirt, outfit, settings
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
        params![
            rec.cta_id,
            i64::from(rec.locked),
            a.first_name,
            a.last_name,
            a.ped_model as i64,
            i64::from(a.hair_style),
            i64::from(a.hair_color),
            i64::from(a.beard_style),
            i64::from(a.top_drawable),
            i64::from(a.top_texture),
            i64::from(a.pants_drawable),
            i64::from(a.pants_texture),
            i64::from(a.shoes_drawable),
            i64::from(a.shoes_texture),
            i64::from(a.accessories_drawable),
            i64::from(a.accessories_texture),
            now,
            i64::from(a.hat),
            i64::from(a.glasses),
            i64::from(a.undershirt),
            i64::from(a.outfit),
            americasm_proto::AppearanceSetting::list_to_text(&a.settings),
        ],
    )
    .map_err(|e| format!("upsert character '{}' failed: {e}", rec.cta_id))?;
    Ok(())
}

fn import_characters_tx(conn: &mut Connection, recs: &[CharacterRecord]) -> Result<(), String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("begin legacy character import failed: {e}"))?;
    let now = now_unix_i64();
    for rec in recs {
        upsert_character_in_tx(&tx, rec, now)?;
    }
    tx.commit()
        .map_err(|e| format!("commit legacy character import failed: {e}"))
}

fn load_characters(conn: &Connection) -> Result<Vec<CharacterRecord>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT cta_id, locked, first_name, last_name, ped_model,
                    hair_style, hair_color, beard_style,
                    top_drawable, top_texture, pants_drawable, pants_texture,
                    shoes_drawable, shoes_texture, accessories_drawable, accessories_texture,
                    hat, glasses, undershirt, outfit, settings
             FROM characters",
        )
        .map_err(|e| format!("prepare load_characters failed: {e}"))?;

    let rows = stmt
        .query_map([], |row| {
            let ped_model_i64: i64 = row.get(4)?;
            Ok(CharacterRecord {
                cta_id: row.get(0)?,
                locked: row.get::<_, i64>(1)? != 0,
                appearance: CharacterAppearance {
                    first_name: row.get(2)?,
                    last_name: row.get(3)?,
                    ped_model: ped_model_i64 as u64,
                    hair_style: row.get::<_, i64>(5)?.clamp(0, i64::from(u16::MAX)) as u16,
                    hair_color: row.get::<_, i64>(6)?.clamp(0, i64::from(u8::MAX)) as u8,
                    beard_style: row.get::<_, i64>(7)?.clamp(0, i64::from(u16::MAX)) as u16,
                    top_drawable: row.get::<_, i64>(8)?.clamp(0, i64::from(u16::MAX)) as u16,
                    top_texture: row.get::<_, i64>(9)?.clamp(0, i64::from(u8::MAX)) as u8,
                    pants_drawable: row.get::<_, i64>(10)?.clamp(0, i64::from(u16::MAX)) as u16,
                    pants_texture: row.get::<_, i64>(11)?.clamp(0, i64::from(u8::MAX)) as u8,
                    shoes_drawable: row.get::<_, i64>(12)?.clamp(0, i64::from(u16::MAX)) as u16,
                    shoes_texture: row.get::<_, i64>(13)?.clamp(0, i64::from(u8::MAX)) as u8,
                    accessories_drawable: row.get::<_, i64>(14)?.clamp(0, i64::from(u16::MAX))
                        as u16,
                    accessories_texture: row.get::<_, i64>(15)?.clamp(0, i64::from(u8::MAX)) as u8,
                    hat: row.get::<_, i64>(16)?.clamp(0, i64::from(u16::MAX)) as u16,
                    glasses: row.get::<_, i64>(17)?.clamp(0, i64::from(u16::MAX)) as u16,
                    undershirt: row.get::<_, i64>(18)?.clamp(0, i64::from(u16::MAX)) as u16,
                    outfit: row.get::<_, i64>(19)?.clamp(0, i64::from(u32::MAX)) as u32,
                    // A bad value (edited by hand) loads as no settings rather than no character.
                    settings: americasm_proto::AppearanceSetting::list_from_text(
                        &row.get::<_, String>(20)?,
                    )
                    .unwrap_or_default(),
                },
            })
        })
        .map_err(|e| format!("query load_characters failed: {e}"))?;

    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| format!("decode character row failed: {e}"))?);
    }
    Ok(out)
}

fn upsert_economy_in_tx(
    tx: &rusqlite::Transaction<'_>,
    acc: &PlayerAccount,
    now: i64,
) -> Result<(), String> {
    let weapons_csv = EconomyStore::encode_weapons_csv(&acc.weapons);
    let items_csv = EconomyStore::encode_items_csv(&acc.items);
    let custom_csv = EconomyStore::encode_custom_accounts_csv(&acc.custom_accounts);
    tx.execute(
        "INSERT OR REPLACE INTO economy_accounts (
             cta_id, cash, bank, max_weight, weapons_csv, items_csv, custom_accounts_csv, updated_unix_secs
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            acc.cta_id,
            acc.cash,
            acc.bank,
            f64::from(acc.max_weight),
            weapons_csv,
            items_csv,
            custom_csv,
            now,
        ],
    )
    .map_err(|e| format!("upsert economy '{}' failed: {e}", acc.cta_id))?;
    Ok(())
}

fn import_economy_tx(conn: &mut Connection, accs: &[PlayerAccount]) -> Result<(), String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("begin legacy economy import failed: {e}"))?;
    let now = now_unix_i64();
    for acc in accs {
        upsert_economy_in_tx(&tx, acc, now)?;
    }
    tx.commit()
        .map_err(|e| format!("commit legacy economy import failed: {e}"))
}

fn load_economy(conn: &Connection) -> Result<Vec<PlayerAccount>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT cta_id, cash, bank, max_weight, weapons_csv, items_csv, custom_accounts_csv FROM economy_accounts",
        )
        .map_err(|e| format!("prepare load_economy failed: {e}"))?;

    let rows = stmt
        .query_map([], |row| {
            let weapons_csv: String = row.get(4)?;
            let items_csv: String = row.get(5)?;
            let custom_csv: String = row.get(6)?;
            let max_weight_f64: f64 = row.get(3)?;
            let max_weight = if max_weight_f64.is_finite() && max_weight_f64 > 0.0 {
                max_weight_f64 as f32
            } else {
                crate::economy::DEFAULT_MAX_INVENTORY_WEIGHT
            };
            Ok(PlayerAccount {
                cta_id: row.get(0)?,
                cash: row.get(1)?,
                bank: row.get(2)?,
                custom_accounts: EconomyStore::decode_custom_accounts_csv(&custom_csv),
                max_weight,
                weapons: EconomyStore::decode_weapons_csv(&weapons_csv),
                items: EconomyStore::decode_items_csv(&items_csv),
            })
        })
        .map_err(|e| format!("query load_economy failed: {e}"))?;

    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| format!("decode economy row failed: {e}"))?);
    }
    Ok(out)
}

fn replace_bans_in_tx(tx: &rusqlite::Transaction<'_>, entries: &[BanEntry]) -> Result<(), String> {
    tx.execute("DELETE FROM bans", [])
        .map_err(|e| format!("clear bans table failed: {e}"))?;
    for entry in entries {
        let ip_str = entry.ip.map(|ip| ip.to_string());
        let created = i64::try_from(entry.created_unix_secs).unwrap_or(i64::MAX);
        let expires = entry
            .expires_unix_secs
            .map(|ts| i64::try_from(ts).unwrap_or(i64::MAX));
        tx.execute(
            "INSERT INTO bans (identity_id, ip, reason, created_unix_secs, expires_unix_secs)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![entry.identity_id, ip_str, entry.reason, created, expires],
        )
        .map_err(|e| format!("insert ban failed: {e}"))?;
    }
    Ok(())
}

fn replace_bans_tx(conn: &mut Connection, entries: &[BanEntry]) -> Result<(), String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("begin legacy bans import failed: {e}"))?;
    replace_bans_in_tx(&tx, entries)?;
    tx.commit()
        .map_err(|e| format!("commit legacy bans import failed: {e}"))
}

fn load_bans(conn: &Connection) -> Result<Vec<BanEntry>, String> {
    let mut stmt = conn
        .prepare("SELECT identity_id, ip, reason, created_unix_secs, expires_unix_secs FROM bans")
        .map_err(|e| format!("prepare load_bans failed: {e}"))?;

    let rows = stmt
        .query_map([], |row| {
            let identity_id: Option<String> = row.get(0)?;
            let ip_str: Option<String> = row.get(1)?;
            let ip = ip_str.and_then(|s| s.parse::<IpAddr>().ok());
            let reason: String = row.get(2)?;
            let created: i64 = row.get(3)?;
            let expires: Option<i64> = row.get(4)?;
            Ok(BanEntry {
                identity_id,
                ip,
                reason,
                created_unix_secs: u64::try_from(created).unwrap_or(0),
                expires_unix_secs: expires.and_then(|v| u64::try_from(v).ok()),
            })
        })
        .map_err(|e| format!("query load_bans failed: {e}"))?;

    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| format!("decode ban row failed: {e}"))?);
    }
    Ok(out)
}

fn replace_whitelist_in_tx(
    tx: &rusqlite::Transaction<'_>,
    ids: &[String],
    now: i64,
) -> Result<(), String> {
    tx.execute("DELETE FROM whitelist", [])
        .map_err(|e| format!("clear whitelist table failed: {e}"))?;
    for id in ids {
        tx.execute(
            "INSERT OR IGNORE INTO whitelist (cta_id, added_unix_secs) VALUES (?1, ?2)",
            params![id, now],
        )
        .map_err(|e| format!("insert whitelist '{id}' failed: {e}"))?;
    }
    Ok(())
}

fn load_whitelist(conn: &Connection) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare("SELECT cta_id FROM whitelist ORDER BY cta_id ASC")
        .map_err(|e| format!("prepare load_whitelist failed: {e}"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| format!("query load_whitelist failed: {e}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| format!("decode whitelist row failed: {e}"))?);
    }
    Ok(out)
}

fn replace_world_vehicles_in_tx(
    tx: &rusqlite::Transaction<'_>,
    vehicles: &[PersistedWorldVehicle],
    now: i64,
) -> Result<(), String> {
    tx.execute("DELETE FROM world_vehicles", [])
        .map_err(|e| format!("clear world_vehicles failed: {e}"))?;
    for v in vehicles {
        let body_hp = if v.body_health.is_finite() {
            v.body_health.clamp(0.0, 1000.0)
        } else {
            1000.0
        };
        let engine_hp = if v.engine_health.is_finite() {
            v.engine_health.clamp(0.0, 1000.0)
        } else {
            1000.0
        };
        tx.execute(
            "INSERT OR REPLACE INTO world_vehicles (
                 net_id, model, pos_x, pos_y, pos_z, qx, qy, qz, qw, routing_bucket,
                 plate, color_primary, color_secondary, body_health, engine_health, locked, owner_identity,
                 updated_unix_secs
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                i64::from(v.net_id),
                v.model as i64,
                f64::from(v.pos[0]),
                f64::from(v.pos[1]),
                f64::from(v.pos[2]),
                f64::from(v.rot_quat[0]),
                f64::from(v.rot_quat[1]),
                f64::from(v.rot_quat[2]),
                f64::from(v.rot_quat[3]),
                i64::from(v.routing_bucket),
                v.plate,
                i64::from(v.color_primary),
                i64::from(v.color_secondary),
                f64::from(body_hp),
                f64::from(engine_hp),
                i64::from(v.locked),
                v.owner_identity,
                now,
            ],
        )
        .map_err(|e| format!("insert world_vehicle {} failed: {e}", v.net_id))?;
    }
    Ok(())
}

fn load_world_vehicles(conn: &Connection) -> Result<Vec<PersistedWorldVehicle>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT net_id, model, pos_x, pos_y, pos_z, qx, qy, qz, qw, routing_bucket,
                    plate, color_primary, color_secondary, body_health, engine_health, locked, owner_identity
             FROM world_vehicles ORDER BY net_id ASC",
        )
        .map_err(|e| format!("prepare load_world_vehicles failed: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            let net_id_i64: i64 = row.get(0)?;
            let model_i64: i64 = row.get(1)?;
            let bucket_i64: i64 = row.get(9)?;
            let body_f64: f64 = row.get(13)?;
            let engine_f64: f64 = row.get(14)?;
            Ok(PersistedWorldVehicle {
                net_id: net_id_i64.clamp(0, i64::from(u32::MAX)) as u32,
                model: model_i64 as u64,
                pos: [
                    row.get::<_, f64>(2)? as f32,
                    row.get::<_, f64>(3)? as f32,
                    row.get::<_, f64>(4)? as f32,
                ],
                rot_quat: [
                    row.get::<_, f64>(5)? as f32,
                    row.get::<_, f64>(6)? as f32,
                    row.get::<_, f64>(7)? as f32,
                    row.get::<_, f64>(8)? as f32,
                ],
                routing_bucket: bucket_i64.clamp(0, i64::from(u32::MAX)) as u32,
                plate: row.get(10)?,
                color_primary: row.get::<_, i64>(11)?.clamp(0, i64::from(i32::MAX)) as i32,
                color_secondary: row.get::<_, i64>(12)?.clamp(0, i64::from(i32::MAX)) as i32,
                body_health: if body_f64.is_finite() {
                    (body_f64 as f32).clamp(0.0, 1000.0)
                } else {
                    1000.0
                },
                engine_health: if engine_f64.is_finite() {
                    (engine_f64 as f32).clamp(0.0, 1000.0)
                } else {
                    1000.0
                },
                locked: row.get::<_, i64>(15)? != 0,
                owner_identity: row.get(16)?,
            })
        })
        .map_err(|e| format!("query load_world_vehicles failed: {e}"))?;
    let mut out = Vec::new();
    for row in rows {
        let v = row.map_err(|e| format!("decode world_vehicle row failed: {e}"))?;
        if v.net_id != 0 && v.model != 0 && v.pos.iter().all(|c| c.is_finite()) {
            out.push(v);
        }
    }
    Ok(out)
}

fn replace_world_props_in_tx(
    tx: &rusqlite::Transaction<'_>,
    props: &[PersistedWorldProp],
    now: i64,
) -> Result<(), String> {
    tx.execute("DELETE FROM world_props", [])
        .map_err(|e| format!("clear world_props failed: {e}"))?;
    for p in props {
        if p.net_id == 0 || p.model == 0 || !p.pos.iter().all(|c| c.is_finite()) {
            continue;
        }
        tx.execute(
            "INSERT OR REPLACE INTO world_props (
                 net_id, model, pos_x, pos_y, pos_z, qx, qy, qz, qw,
                 routing_bucket, frozen, owner_resource, meta_json, updated_unix_secs
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                i64::from(p.net_id),
                p.model as i64,
                f64::from(p.pos[0]),
                f64::from(p.pos[1]),
                f64::from(p.pos[2]),
                f64::from(p.rot_quat[0]),
                f64::from(p.rot_quat[1]),
                f64::from(p.rot_quat[2]),
                f64::from(p.rot_quat[3]),
                i64::from(p.routing_bucket),
                i64::from(p.frozen),
                p.owner_resource,
                p.meta_json,
                now,
            ],
        )
        .map_err(|e| format!("insert world_prop {} failed: {e}", p.net_id))?;
    }
    Ok(())
}

fn load_world_props(conn: &Connection) -> Result<Vec<PersistedWorldProp>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT net_id, model, pos_x, pos_y, pos_z, qx, qy, qz, qw,
                    routing_bucket, frozen, owner_resource, meta_json
             FROM world_props ORDER BY net_id ASC",
        )
        .map_err(|e| format!("prepare load_world_props failed: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            let net_id_i64: i64 = row.get(0)?;
            let model_i64: i64 = row.get(1)?;
            let bucket_i64: i64 = row.get(9)?;
            Ok(PersistedWorldProp {
                net_id: net_id_i64.clamp(0, i64::from(u32::MAX)) as u32,
                model: model_i64 as u64,
                pos: [
                    row.get::<_, f64>(2)? as f32,
                    row.get::<_, f64>(3)? as f32,
                    row.get::<_, f64>(4)? as f32,
                ],
                rot_quat: [
                    row.get::<_, f64>(5)? as f32,
                    row.get::<_, f64>(6)? as f32,
                    row.get::<_, f64>(7)? as f32,
                    row.get::<_, f64>(8)? as f32,
                ],
                routing_bucket: bucket_i64.clamp(0, i64::from(u32::MAX)) as u32,
                frozen: row.get::<_, i64>(10)? != 0,
                owner_resource: row.get(11)?,
                meta_json: row.get(12)?,
            })
        })
        .map_err(|e| format!("query load_world_props failed: {e}"))?;
    let mut out = Vec::new();
    for row in rows {
        let p = row.map_err(|e| format!("decode world_prop row failed: {e}"))?;
        if p.net_id != 0 && p.model != 0 && p.pos.iter().all(|c| c.is_finite()) {
            out.push(p);
        }
    }
    Ok(out)
}

fn replace_ace_in_tx(
    tx: &rusqlite::Transaction<'_>,
    principals: &[(String, String)],
    rules: &[(String, String, bool)],
    now: i64,
) -> Result<(), String> {
    tx.execute("DELETE FROM ace_principals", [])
        .map_err(|e| format!("clear ace_principals failed: {e}"))?;
    tx.execute("DELETE FROM ace_rules", [])
        .map_err(|e| format!("clear ace_rules failed: {e}"))?;
    for (child, parent) in principals {
        tx.execute(
            "INSERT OR IGNORE INTO ace_principals (child_principal, parent_principal, created_unix_secs)
             VALUES (?1, ?2, ?3)",
            params![child, parent, now],
        )
        .map_err(|e| format!("insert ace_principal '{child}' -> '{parent}' failed: {e}"))?;
    }
    for (principal, object, allow) in rules {
        tx.execute(
            "INSERT OR REPLACE INTO ace_rules (principal, object, allow, created_unix_secs)
             VALUES (?1, ?2, ?3, ?4)",
            params![principal, object, i64::from(*allow), now],
        )
        .map_err(|e| format!("insert ace_rule '{principal}' '{object}' failed: {e}"))?;
    }
    Ok(())
}

fn load_ace_principals(conn: &Connection) -> Result<Vec<(String, String)>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT child_principal, parent_principal FROM ace_principals ORDER BY child_principal ASC, parent_principal ASC",
        )
        .map_err(|e| format!("prepare load_ace_principals failed: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| format!("query load_ace_principals failed: {e}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| format!("decode ace_principal row failed: {e}"))?);
    }
    Ok(out)
}

fn load_ace_rules(conn: &Connection) -> Result<Vec<(String, String, bool)>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT principal, object, allow FROM ace_rules ORDER BY principal ASC, object ASC",
        )
        .map_err(|e| format!("prepare load_ace_rules failed: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? != 0,
            ))
        })
        .map_err(|e| format!("query load_ace_rules failed: {e}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| format!("decode ace_rule row failed: {e}"))?);
    }
    Ok(out)
}

fn exec_lua_query(
    conn: &Connection,
    resource: &str,
    sql: &str,
    params: &[DbValue],
) -> Result<Vec<DbRow>, String> {
    validate_resource_sql(resource, sql, params.len(), true)?;
    let bound = db_values_to_sql(params)?;
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| format!("SQL prepare error: {e}"))?;
    if !stmt.readonly() {
        return Err("DbQuery rejected non-read-only SQLite statement".to_owned());
    }
    let col_names: Vec<String> = stmt.column_names().map(str::to_owned).collect();
    let mut rows = stmt
        .query(params_from_iter(bound.iter()))
        .map_err(|e| format!("SQL query error: {e}"))?;

    let mut out = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|e| format!("SQL row fetch error: {e}"))?
    {
        if out.len() >= MAX_DB_QUERY_ROWS {
            break;
        }
        let mut cols = Vec::with_capacity(col_names.len());
        for (idx, name) in col_names.iter().enumerate() {
            let val_ref = row
                .get_ref(idx)
                .map_err(|e| format!("SQL column '{name}' read error: {e}"))?;
            let db_val = sql_ref_to_db_value(val_ref)?;
            cols.push((name.clone(), db_val));
        }
        out.push(cols);
    }
    Ok(out)
}

/// One `BEGIN IMMEDIATE` .. `COMMIT` on the Lua connection; any failure rolls everything back
/// (dropping the transaction rolls back).
fn exec_lua_transaction(
    conn: &Connection,
    resource: &str,
    steps: &[LuaTxStep],
) -> Result<Vec<(u64, i64)>, String> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(|e| format!("transaction BEGIN failed: {e}"))?;
    crate::pg_script_mirror::count_write(&tx)?;
    let mut out = Vec::with_capacity(steps.len());
    for (idx, step) in steps.iter().enumerate() {
        let res = if step.query {
            exec_lua_query(&tx, resource, &step.sql, &step.params).map(|_| (0, 0))
        } else {
            exec_lua_execute(&tx, resource, &step.sql, &step.params).map(|affected| {
                let id = if affected == 0 {
                    0
                } else {
                    tx.last_insert_rowid()
                };
                (affected, id)
            })
        };
        match res {
            Ok(r) => out.push(r),
            Err(e) => {
                return Err(format!(
                    "transaction statement {} of {} failed, nothing was applied: {e}",
                    idx + 1,
                    steps.len()
                ));
            }
        }
    }
    tx.commit()
        .map_err(|e| format!("transaction COMMIT failed, nothing was applied: {e}"))?;
    Ok(out)
}

/// Runs a column change ([`run_column_change`]) in one transaction, the way SQLite documents
/// table rebuilds: foreign key enforcement is off around the transaction (dropping a table that
/// other rows point at would otherwise count as breaking them, even though the same rows come
/// back), and the references to and from the table are checked before the commit instead.
fn exec_lua_change_column(
    conn: &Connection,
    resource: &str,
    change: &ColumnChange,
) -> Result<(), String> {
    conn.execute_batch("PRAGMA foreign_keys = OFF")
        .map_err(|e| format!("column change failed, nothing changed: {e}"))?;
    let outcome = rebuild_in_transaction(conn, resource, change);
    let restored = conn
        .execute_batch("PRAGMA foreign_keys = ON")
        .or_else(|_| conn.execute_batch("PRAGMA foreign_keys = ON"));
    match (outcome, restored) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(re)) => {
            tracing::error!(
                resource,
                table = %change.table,
                error = %re,
                "failed to re-enable PRAGMA foreign_keys after column change"
            );
            Err(format!(
                "column changed, but foreign keys could not be turned back on: {re}"
            ))
        }
        (Err(e), Ok(())) => Err(e),
        (Err(e), Err(re)) => {
            tracing::error!(
                resource,
                table = %change.table,
                rebuild_error = %e,
                restore_error = %re,
                "failed to re-enable PRAGMA foreign_keys after aborted column change"
            );
            Err(format!(
                "{e}; additionally failed to re-enable foreign_keys: {re}"
            ))
        }
    }
}

fn rebuild_in_transaction(
    conn: &Connection,
    resource: &str,
    change: &ColumnChange,
) -> Result<(), String> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(|e| format!("column change BEGIN failed: {e}"))?;
    crate::pg_script_mirror::count_write(&tx)?;
    let table = change.table.to_ascii_lowercase();
    let broken_before = foreign_key_violations(&tx, &table)?;
    run_column_change(
        resource,
        change,
        &mut |table| read_table_schema(&tx, table),
        &mut |sql| exec_lua_execute(&tx, resource, sql, &[]).map(|_| ()),
    )
    .map_err(|e| format!("column change failed, nothing changed: {e}"))?;
    let broken = foreign_key_violations(&tx, &table)?;
    if broken > broken_before {
        return Err(format!(
            "column change failed, nothing changed: it would break {} foreign key reference(s)",
            broken - broken_before
        ));
    }
    tx.commit()
        .map_err(|e| format!("column change COMMIT failed, nothing changed: {e}"))
}

/// Rows whose foreign keys point from or to `table` and find no match.
fn foreign_key_violations(conn: &Connection, table: &str) -> Result<i64, String> {
    let fail = |e: rusqlite::Error| format!("column change failed, nothing changed: {e}");
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND (name = ?1 OR (sql LIKE '%REFERENCES%' AND sql LIKE '%' || ?1 || '%'))",
        )
        .map_err(fail)?;
    let names = stmt
        .query_map([table], |row| row.get::<_, String>(0))
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(fail)?;
    let mut total = 0;
    for name in names {
        total += conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_foreign_key_check(?1) WHERE \"table\" = ?2 OR parent = ?2",
                [name.as_str(), table],
                |row| row.get::<_, i64>(0),
            )
            .map_err(fail)?;
    }
    Ok(total)
}

/// `CREATE TABLE` and named `CREATE INDEX` statements of `table` (`None`: no such table).
fn read_table_schema(conn: &Connection, table: &str) -> Result<Option<TableSchema>, String> {
    use rusqlite::OptionalExtension;
    let create_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("reading the table failed: {e}"))?;
    let Some(create_sql) = create_sql else {
        return Ok(None);
    };
    let mut stmt = conn
        .prepare(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND tbl_name = ?1 AND sql IS NOT NULL ORDER BY rowid",
        )
        .map_err(|e| format!("reading the table's indexes failed: {e}"))?;
    let index_sqls = stmt
        .query_map([table], |row| row.get::<_, String>(0))
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("reading the table's indexes failed: {e}"))?;
    Ok(Some(TableSchema {
        create_sql,
        index_sqls,
    }))
}

fn exec_lua_execute(
    conn: &Connection,
    resource: &str,
    sql: &str,
    params: &[DbValue],
) -> Result<u64, String> {
    validate_resource_sql(resource, sql, params.len(), false)?;
    let bound = db_values_to_sql(params)?;
    let affected = conn
        .execute(sql, params_from_iter(bound.iter()))
        .map_err(|e| format!("SQL execute error: {e}"))?;
    Ok(affected as u64)
}

fn db_values_to_sql(params: &[DbValue]) -> Result<Vec<SqlValue>, String> {
    let mut out = Vec::with_capacity(params.len());
    for v in params {
        let sv = match v {
            DbValue::Null => SqlValue::Null,
            DbValue::Int(i) => SqlValue::Integer(*i),
            DbValue::Float(f) => {
                if !f.is_finite() {
                    return Err("non-finite float SQL parameter is forbidden".to_owned());
                }
                SqlValue::Real(*f)
            }
            DbValue::Text(s) => {
                if s.len() > MAX_DB_CELL_BYTES {
                    return Err(format!(
                        "SQL text parameter length {} exceeds limit {MAX_DB_CELL_BYTES}",
                        s.len()
                    ));
                }
                SqlValue::Text(s.clone())
            }
            DbValue::Blob(b) => {
                if b.len() > MAX_DB_CELL_BYTES {
                    return Err(format!(
                        "SQL blob parameter length {} exceeds limit {MAX_DB_CELL_BYTES}",
                        b.len()
                    ));
                }
                SqlValue::Blob(b.clone())
            }
        };
        out.push(sv);
    }
    Ok(out)
}

fn sql_ref_to_db_value(v: ValueRef<'_>) -> Result<DbValue, String> {
    match v {
        ValueRef::Null => Ok(DbValue::Null),
        ValueRef::Integer(i) => Ok(DbValue::Int(i)),
        ValueRef::Real(f) => {
            if f.is_finite() {
                Ok(DbValue::Float(f))
            } else {
                Ok(DbValue::Null)
            }
        }
        ValueRef::Text(bytes) => {
            if bytes.len() > MAX_DB_CELL_BYTES {
                return Err(format!(
                    "returned SQL text cell length {} exceeds limit {MAX_DB_CELL_BYTES}",
                    bytes.len()
                ));
            }
            Ok(DbValue::Text(String::from_utf8_lossy(bytes).into_owned()))
        }
        ValueRef::Blob(bytes) => {
            if bytes.len() > MAX_DB_CELL_BYTES {
                return Err(format!(
                    "returned SQL blob cell length {} exceeds limit {MAX_DB_CELL_BYTES}",
                    bytes.len()
                ));
            }
            Ok(DbValue::Blob(bytes.to_vec()))
        }
    }
}

fn now_unix_i64() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    i64::try_from(secs).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn temp_db(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("persist-{tag}-{}.db", std::process::id()));
        for ext in ["", "-wal", "-shm"] {
            let mut p = path.as_os_str().to_owned();
            p.push(ext);
            let _ = fs::remove_file(PathBuf::from(p));
        }
        path
    }

    fn account(id: &str, cash: i64) -> PlayerAccount {
        let mut acc = PlayerAccount::new(id.to_owned());
        acc.cash = cash;
        acc
    }

    #[test]
    fn failed_batch_is_kept_and_retried_in_order_until_it_commits() {
        let path = temp_db("retry");
        let (mut db, _) = ServerDb::open(&path, None, None, None).unwrap();
        let handle = db.handle();
        let side = Connection::open(&path).unwrap();
        side.execute_batch(
            "CREATE TRIGGER reject_write BEFORE INSERT ON economy_accounts
             BEGIN SELECT RAISE(ABORT, 'disk says no'); END;",
        )
        .unwrap();
        handle.enqueue_upsert_economy(account("cta:a", 1));
        handle.enqueue_upsert_economy(account("cta:a", 2));
        handle.enqueue_transfer([account("cta:a", 3), account("cta:b", 7)]);
        let err = db.flush().unwrap_err();
        assert!(err.contains("disk says no"), "{err}");
        assert_eq!(
            handle.pending_writes(),
            3,
            "kept writes still count as pending"
        );

        // The fault clears: the next barrier commits the kept writes, newest value per row.
        side.execute_batch("DROP TRIGGER reject_write;").unwrap();
        db.flush().unwrap();
        assert_eq!(handle.pending_writes(), 0);
        db.shutdown().unwrap();
        drop(db);
        drop(side);

        let (mut db, snap) = ServerDb::open(&path, None, None, None).unwrap();
        let cash = |id: &str| {
            snap.economy_accounts
                .iter()
                .find(|a| a.cta_id == id)
                .map(|a| a.cash)
        };
        assert_eq!(cash("cta:a"), Some(3));
        assert_eq!(cash("cta:b"), Some(7));
        db.shutdown().unwrap();
        drop(db);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn kept_writes_retry_on_their_own_after_a_fault() {
        let path = temp_db("retry-bg");
        let (mut db, _) = ServerDb::open(&path, None, None, None).unwrap();
        let side = Connection::open(&path).unwrap();
        side.execute_batch(
            "CREATE TRIGGER reject_write BEFORE INSERT ON characters
             BEGIN SELECT RAISE(ABORT, 'disk says no'); END;",
        )
        .unwrap();
        db.enqueue_upsert_character(CharacterRecord {
            cta_id: "cta:c".to_owned(),
            locked: true,
            appearance: CharacterAppearance {
                first_name: "A".to_owned(),
                last_name: "B".to_owned(),
                ped_model: 1,
                ..CharacterAppearance::default()
            },
        });
        assert!(db.flush().is_err());
        side.execute_batch("DROP TRIGGER reject_write;").unwrap();
        // No barrier: the backoff timer alone commits it.
        let deadline = Instant::now() + Duration::from_secs(5);
        while db.handle().pending_writes() != 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(db.handle().pending_writes(), 0);
        let n: i64 = side
            .query_row("SELECT COUNT(*) FROM characters", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        db.shutdown().unwrap();
        drop(db);
        drop(side);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn creator_settings_survive_a_restart() {
        let path = temp_db("settings");
        let settings = vec![
            americasm_proto::AppearanceSetting { key: 3, value: 900 },
            americasm_proto::AppearanceSetting { key: 257, value: 12 },
        ];
        let (mut db, _) = ServerDb::open(&path, None, None, None).unwrap();
        db.enqueue_upsert_character(CharacterRecord {
            cta_id: "cta:s".to_owned(),
            locked: true,
            appearance: CharacterAppearance {
                first_name: "A".to_owned(),
                last_name: "B".to_owned(),
                ped_model: 1,
                settings: settings.clone(),
                ..CharacterAppearance::default()
            },
        });
        db.flush().unwrap();
        db.shutdown().unwrap();
        drop(db);
        let (mut db, snap) = ServerDb::open(&path, None, None, None).unwrap();
        assert_eq!(snap.characters[0].appearance.settings, settings);
        db.shutdown().unwrap();
        drop(db);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn queue_accounting_returns_to_zero_after_a_burst() {
        let path = temp_db("accounting");
        let (mut db, _) = ServerDb::open(&path, None, None, None).unwrap();
        let handle = db.handle();
        for round in 0..20 {
            for i in 0..200 {
                handle.enqueue_upsert_economy(account(&format!("cta:q{}", i % 16), round));
            }
            db.flush().unwrap();
            assert_eq!(
                handle.pending_writes(),
                0,
                "no phantom backlog (round {round})"
            );
        }
        assert_eq!(handle.dropped_writes(), 0);
        db.shutdown().unwrap();
        drop(db);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn legacy_bans_import_once_even_after_the_table_is_emptied() {
        let path = temp_db("legacy-once");
        let bans_json = path.with_extension("bans.json");
        let mut legacy = BanList::new();
        legacy.add_ban(BanEntry {
            identity_id: Some("cta:old".to_owned()),
            ip: None,
            reason: "old".to_owned(),
            created_unix_secs: 1,
            expires_unix_secs: None,
        });
        legacy.save(&bans_json).unwrap();

        let (mut db, snap) = ServerDb::open(&path, None, None, Some(&bans_json)).unwrap();
        assert_eq!(snap.imported_legacy_bans, 1);
        // The admins unban the last player.
        db.enqueue_replace_bans(Vec::new());
        db.shutdown().unwrap();
        drop(db);

        let (mut db, snap) = ServerDb::open(&path, None, None, Some(&bans_json)).unwrap();
        assert_eq!(
            snap.imported_legacy_bans, 0,
            "the stale file is not imported again"
        );
        assert!(snap.bans.is_empty());
        db.shutdown().unwrap();
        drop(db);

        // A database from before the marker (schema v10) has had its import already.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "DROP TABLE server_meta; DELETE FROM schema_migrations WHERE version >= 11;",
        )
        .unwrap();
        drop(conn);
        let (mut db, snap) = ServerDb::open(&path, None, None, Some(&bans_json)).unwrap();
        assert_eq!(snap.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(
            snap.imported_legacy_bans, 0,
            "upgraded v10 database does not re-import"
        );
        db.shutdown().unwrap();
        drop(db);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&bans_json);
    }

    #[test]
    fn damaged_legacy_file_stops_the_start_instead_of_importing_nothing() {
        let path = temp_db("legacy-damaged");
        let chars = path.with_extension("characters.json");
        fs::write(&chars, "[\n  {\n    \"cta_id\": \"cta:x\",\n").unwrap();
        let err = ServerDb::open(&path, Some(&chars), None, None)
            .err()
            .expect("damaged legacy file must fail the start");
        assert!(err.contains("could not be imported"), "{err}");
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&chars);
    }

    #[test]
    fn core_writes_are_counted_while_postgres_is_switched_off() {
        // A database that was used with PostgreSQL once, then started without `database_url`.
        let path = temp_db("pg-seq-off");
        let (mut db, _) = ServerDb::open(&path, None, None, None).unwrap();
        db.shutdown().unwrap();
        drop(db);
        let conn = Connection::open(&path).unwrap();
        crate::pg_mirror::local_instance_id(&conn).unwrap();
        drop(conn);
        let (mut db, _) = ServerDb::open(&path, None, None, None).unwrap();
        db.enqueue_upsert_economy(account("cta:offline", 5));
        db.flush().unwrap();
        db.shutdown().unwrap();
        drop(db);
        // So the next start with PostgreSQL uploads this change instead of pulling over it.
        let conn = Connection::open(&path).unwrap();
        assert_eq!(crate::pg_mirror::read_local_seq(&conn), 1);
        drop(conn);

        // A database never used with PostgreSQL counts nothing.
        let fresh = temp_db("pg-seq-never");
        let (mut db, _) = ServerDb::open(&fresh, None, None, None).unwrap();
        db.enqueue_upsert_economy(account("cta:local", 5));
        db.flush().unwrap();
        db.shutdown().unwrap();
        drop(db);
        let conn = Connection::open(&fresh).unwrap();
        assert_eq!(crate::pg_mirror::read_local_seq(&conn), 0);
        drop(conn);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&fresh);
    }

    #[test]
    fn pg_change_counter_is_written_with_the_batch_and_drives_startup() {
        use crate::pg_mirror::{StartupAction, startup_action};
        let path = temp_db("pg-seq");
        let (mut db, _) = ServerDb::open(&path, None, None, None).unwrap();
        db.shutdown().unwrap();
        drop(db);
        let mut conn = Connection::open(&path).unwrap();
        let id = crate::pg_mirror::local_instance_id(&conn).unwrap();
        assert_eq!(
            crate::pg_mirror::local_instance_id(&conn).unwrap(),
            id,
            "stable"
        );
        assert_eq!(crate::pg_mirror::read_local_seq(&conn), 0);
        apply_write_batch(
            &mut conn,
            &[DbCommand::UpsertEconomy(account("cta:p", 9))],
            Some(1),
        )
        .unwrap();
        apply_write_batch(
            &mut conn,
            &[DbCommand::UpsertEconomy(account("cta:p", 8))],
            Some(2),
        )
        .unwrap();
        assert_eq!(crate::pg_mirror::read_local_seq(&conn), 2);
        // A failed batch leaves the counter where it was.
        conn.execute_batch(
            "CREATE TRIGGER reject_write BEFORE INSERT ON economy_accounts
             BEGIN SELECT RAISE(ABORT, 'no'); END;",
        )
        .unwrap();
        assert!(
            apply_write_batch(
                &mut conn,
                &[DbCommand::UpsertEconomy(account("cta:p", 7))],
                Some(3)
            )
            .is_err()
        );
        assert_eq!(crate::pg_mirror::read_local_seq(&conn), 2);

        // PostgreSQL got batch 1 only (outage at shutdown): upload instead of pulling.
        assert_eq!(
            startup_action(true, Some(&id), Some(1), &id, 2),
            StartupAction::PushUnsynced
        );
        assert_eq!(
            startup_action(true, Some(&id), Some(2), &id, 2),
            StartupAction::Pull
        );
        assert_eq!(
            startup_action(true, Some("other"), Some(1), &id, 2),
            StartupAction::Pull
        );
        assert_eq!(
            startup_action(true, None, None, &id, 2),
            StartupAction::Pull
        );
        assert_eq!(
            startup_action(false, None, None, &id, 2),
            StartupAction::Upload
        );
        drop(conn);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn lua_transaction_commits_all_or_nothing() {
        let path = temp_db("lua-tx");
        let (mut db, _) = ServerDb::open(&path, None, None, None).unwrap();
        let h = db.handle();
        let step = |sql: &str, params: Vec<DbValue>| LuaTxStep {
            sql: sql.to_owned(),
            params,
            query: false,
        };
        let res = "txtest";
        h.execute(
            res,
            "CREATE TABLE res_txtest__acct (id INTEGER PRIMARY KEY, money INTEGER NOT NULL)",
            &[],
        )
        .unwrap();
        h.execute(
            res,
            "INSERT INTO res_txtest__acct (id, money) VALUES (1, 100), (2, 0)",
            &[],
        )
        .unwrap();
        let money = |id: i64| -> i64 {
            let rows = h
                .query(
                    res,
                    "SELECT money FROM res_txtest__acct WHERE id = ?",
                    &[DbValue::Int(id)],
                )
                .unwrap();
            match rows[0][0].1 {
                DbValue::Int(n) => n,
                _ => panic!("money"),
            }
        };

        // The credit fails (duplicate key): the debit must not stay applied.
        let err = h
            .lua_transaction(
                res,
                vec![
                    step(
                        "UPDATE res_txtest__acct SET money = money - 40 WHERE id = 1",
                        vec![],
                    ),
                    step(
                        "INSERT INTO res_txtest__acct (id, money) VALUES (1, 40)",
                        vec![],
                    ),
                ],
            )
            .unwrap_err();
        assert!(err.contains("nothing was applied"), "{err}");
        assert_eq!(money(1), 100);

        // A statement that fails validation rejects the transaction before any write.
        assert!(
            h.lua_transaction(
                res,
                vec![
                    step("UPDATE res_txtest__acct SET money = 0 WHERE id = 1", vec![]),
                    step("DELETE FROM bans", vec![]),
                ],
            )
            .is_err()
        );
        assert_eq!(money(1), 100);

        let out = h
            .lua_transaction(
                res,
                vec![
                    step(
                        "UPDATE res_txtest__acct SET money = money - 40 WHERE id = 1",
                        vec![],
                    ),
                    step(
                        "UPDATE res_txtest__acct SET money = money + 40 WHERE id = 2",
                        vec![],
                    ),
                    LuaTxStep {
                        sql: "SELECT money FROM res_txtest__acct".to_owned(),
                        params: vec![],
                        query: true,
                    },
                ],
            )
            .unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!((out[0].0, out[1].0, out[2]), (1, 1, (0, 0)));
        assert_eq!((money(1), money(2)), (60, 40));
        db.shutdown().unwrap();
        drop(db);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn review_flush_and_shutdown_report_lost_writes() {
        let path = std::env::temp_dir().join(format!("review-write-{}.db", std::process::id()));
        let _ = fs::remove_file(&path);
        let (mut db, _) = ServerDb::open(&path, None, None, None).unwrap();
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_write BEFORE INSERT ON economy_accounts
             BEGIN SELECT RAISE(ABORT, 'rejected account'); END;",
            )
            .unwrap();
        db.enqueue_upsert_economy(PlayerAccount::new("cta:lost".into()));
        let first = db.flush();
        let second = db.flush();
        let shutdown = db.shutdown();
        drop(db);
        fs::remove_file(path).unwrap();
        for outcome in [first, second, shutdown] {
            assert!(outcome.unwrap_err().contains("rejected account"));
        }
    }

    #[test]
    fn review_lua_shutdown_survives_queue_pressure() {
        let path = std::env::temp_dir().join(format!("review-queue-{}.db", std::process::id()));
        let _ = fs::remove_file(&path);
        let (mut db, _) = ServerDb::open(&path, None, None, None).unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(LuaDbCommand::Shutdown).unwrap();
        *db.handle.inner.lua_tx.lock().unwrap() = tx;
        let drain = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            rx.recv().unwrap();
            matches!(
                rx.recv_timeout(Duration::from_secs(1)),
                Ok(LuaDbCommand::Shutdown)
            )
        });
        db.shutdown().unwrap();
        let sent = drain.join().unwrap();
        drop(db);
        fs::remove_file(path).unwrap();
        assert!(sent);
    }

    #[test]
    fn lua_worker_skips_commands_past_their_deadline() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (x INTEGER);").unwrap();
        let (tx, rx) = mpsc::sync_channel(4);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(LuaDbCommand::Execute {
            resource: "r".to_owned(),
            sql: "INSERT INTO t VALUES (1)".to_owned(),
            params: vec![],
            reply: reply_tx,
            deadline: Instant::now() - Duration::from_millis(1),
        })
        .unwrap();
        tx.send(LuaDbCommand::Shutdown).unwrap();
        lua_worker_loop(conn, rx, None);
        assert!(reply_rx.recv().unwrap().is_err());
    }

    #[test]
    fn critical_writes_never_drop_under_burst_and_runaway_lua_sql_aborts_within_budget() {
        let tmp = std::env::temp_dir().join(format!("larp_db_p1_08_{}.db", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let (mut db, _) = ServerDb::open(&tmp, None, None, None).expect("open db");
        let handle = db.handle();

        // 1. Burst > DB_QUEUE_CAPACITY critical economy writes -> ZERO silent drops!
        let burst = DB_QUEUE_CAPACITY + 128;
        for i in 0..burst {
            let mut acc = PlayerAccount::new(format!("cta:burst{:024x}", i % 32));
            acc.cash = (i as i64) + 100;
            handle.enqueue_upsert_economy(acc);
        }
        assert_eq!(
            handle.dropped_writes(),
            0,
            "critical persistence writes must never drop"
        );
        db.flush().expect("flush burst");

        // 2. Runaway SQLite query via DbBridge aborts cleanly within budget without 5 s tick stall!
        let _ = handle.execute(
            "slowmod",
            "CREATE TABLE IF NOT EXISTS res_slowmod_t (id INTEGER PRIMARY KEY)",
            &[],
        );
        let t0 = Instant::now();
        // Heavy cross-join / recursive CTE that would normally take seconds.
        let runaway = "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 50000000) SELECT COUNT(*) FROM cnt, res_slowmod_t";
        let res = handle.query("slowmod", runaway, &[]);
        let elapsed = t0.elapsed();
        assert!(
            res.is_err(),
            "runaway SQL query must be rejected or aborted within tick budget"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "Lua SQL must never stall the tick thread for 5 seconds (took {elapsed:?})"
        );

        let _ = db.shutdown();
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn lua_blocks_zeroblob_oom_protected_tables_and_timeout_never_interrupts_persistence() {
        let tmp = std::env::temp_dir().join(format!("larp_db_sec03_{}.db", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let (mut db, _) = ServerDb::open(&tmp, None, None, None).expect("open db");
        let handle = db.handle();

        // 1. zeroblob/randomblob OOM and protected tables (`whitelist`, `bans`, `economy_accounts`) blocked!
        handle
            .execute(
                "shopmod",
                "CREATE TABLE IF NOT EXISTS res_shopmod__items (id INTEGER PRIMARY KEY, val TEXT)",
                &[],
            )
            .expect("create own table");
        for bad_sql in [
            "SELECT zeroblob(100000000) FROM res_shopmod__items",
            "SELECT randomblob(100000000) FROM res_shopmod__items",
            "SELECT * FROM whitelist",
            "SELECT * FROM bans",
            "SELECT * FROM economy_accounts",
            "SELECT * FROM (SELECT 1) a, whitelist",
            "SELECT * FROM (SELECT 1) a, res_cta_inventory_items",
        ] {
            assert!(
                handle.query("shopmod", bad_sql, &[]).is_err(),
                "must reject dangerous SQL: {bad_sql}"
            );
        }

        // 2. Slow Lua cross-join timeout triggers `lua_interrupt` on the ISOLATED Lua connection
        //    while concurrent authoritative persistence writes commit cleanly without interruption!
        for i in 0..80 {
            handle
                .execute(
                    "shopmod",
                    "INSERT INTO res_shopmod__items (id, val) VALUES (?, ?)",
                    &[DbValue::Int(i), DbValue::Text("x".to_owned())],
                )
                .expect("seed row");
        }
        // Enqueue authoritative character + economy + whitelist writes concurrently with a heavy 4-way cross-join.
        for i in 0..64 {
            let mut acc = PlayerAccount::new(format!("cta:iso{:026x}", i));
            acc.cash = 5000 + i;
            handle.enqueue_upsert_economy(acc);
        }
        handle.enqueue_replace_whitelist(vec!["cta:00000000000000000000000000000001".to_owned()]);
        // 80^4 = 40.96M row Cartesian product on the isolated Lua connection -> times out & interrupts ONLY lua_conn!
        let heavy_sql = "SELECT COUNT(*) FROM res_shopmod__items a, res_shopmod__items b, res_shopmod__items c, res_shopmod__items d";
        let _ = handle.query("shopmod", heavy_sql, &[]);

        // Authoritative persistence writer MUST flush cleanly with ALL 64 economy accounts + whitelist intact!
        db.flush().expect("persistence flush must succeed");
        db.shutdown().expect("shutdown");

        let (mut db2, snap) = ServerDb::open(&tmp, None, None, None).expect("reopen db");
        assert_eq!(snap.economy_accounts.len(), 64);
        assert_eq!(
            snap.whitelist_ids,
            vec!["cta:00000000000000000000000000000001".to_owned()]
        );
        let _ = db2.shutdown();
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn migration_v5_persists_ace_tables_and_blocks_lua_sql_access() {
        let tmp = std::env::temp_dir().join(format!("larp_db_v5_ace_{}.db", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let (mut db, snap) = ServerDb::open(&tmp, None, None, None).expect("open v5 db");
        assert_eq!(snap.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(CURRENT_SCHEMA_VERSION, 12);

        let handle = db.handle();
        assert!(
            handle
                .query("evilmod", "SELECT * FROM ace_principals", &[])
                .is_err()
        );
        assert!(
            handle
                .query("evilmod", "SELECT * FROM ace_rules", &[])
                .is_err()
        );

        db.enqueue_replace_ace(
            vec![
                ("identifier.cta:abc123".to_owned(), "group.mod".to_owned()),
                ("group.admin".to_owned(), "group.mod".to_owned()),
            ],
            vec![
                ("group.mod".to_owned(), "command.kick".to_owned(), true),
                ("group.mod".to_owned(), "admin.nuke".to_owned(), false),
            ],
        );
        db.flush().expect("flush ace tables");
        db.shutdown().expect("shutdown");

        let (mut db2, snap2) = ServerDb::open(&tmp, None, None, None).expect("reopen v5 db");
        assert_eq!(snap2.ace_principals.len(), 2);
        assert_eq!(snap2.ace_rules.len(), 2);
        assert!(snap2.ace_rules.contains(&(
            "group.mod".to_owned(),
            "command.kick".to_owned(),
            true
        )));
        assert!(snap2.ace_rules.contains(&(
            "group.mod".to_owned(),
            "admin.nuke".to_owned(),
            false
        )));
        let _ = db2.shutdown();
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn migration_v6_persists_world_vehicles_metadata_and_upgrades_v5() {
        let tmp =
            std::env::temp_dir().join(format!("larp_db_v6_veh_meta_{}.db", std::process::id()));
        let _ = fs::remove_file(&tmp);

        // 1. Seed a genuine v5 database (world_vehicles without metadata columns) and verify
        //    automatic additive upgrade to v6 preserves existing rows with defaults.
        {
            let mut conn = Connection::open(&tmp).expect("create legacy v5 db");
            conn.execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_unix_secs INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES (1, '001_initial_core_tables', 1),
                                                      (2, '002_economy_custom_accounts', 1),
                                                      (3, '003_whitelist_table', 1),
                                                      (4, '004_world_vehicles_table', 1),
                                                      (5, '005_ace_tables', 1);
                 CREATE TABLE characters (cta_id TEXT PRIMARY KEY, locked INTEGER NOT NULL, first_name TEXT NOT NULL, last_name TEXT NOT NULL, ped_model INTEGER NOT NULL, hair_style INTEGER NOT NULL, hair_color INTEGER NOT NULL, beard_style INTEGER NOT NULL, top_drawable INTEGER NOT NULL, top_texture INTEGER NOT NULL, pants_drawable INTEGER NOT NULL, pants_texture INTEGER NOT NULL, shoes_drawable INTEGER NOT NULL, shoes_texture INTEGER NOT NULL, accessories_drawable INTEGER NOT NULL, accessories_texture INTEGER NOT NULL, updated_unix_secs INTEGER NOT NULL);
                 CREATE TABLE economy_accounts (cta_id TEXT PRIMARY KEY, cash INTEGER NOT NULL, bank INTEGER NOT NULL, max_weight REAL NOT NULL, weapons_csv TEXT NOT NULL, items_csv TEXT NOT NULL, custom_accounts_csv TEXT NOT NULL DEFAULT '', updated_unix_secs INTEGER NOT NULL);
                 CREATE TABLE bans (id INTEGER PRIMARY KEY AUTOINCREMENT, identity_id TEXT, ip TEXT, reason TEXT NOT NULL, created_unix_secs INTEGER NOT NULL, expires_unix_secs INTEGER);
                 CREATE TABLE whitelist (cta_id TEXT PRIMARY KEY, added_unix_secs INTEGER NOT NULL);
                 CREATE TABLE world_vehicles (net_id INTEGER PRIMARY KEY, model INTEGER NOT NULL, pos_x REAL NOT NULL, pos_y REAL NOT NULL, pos_z REAL NOT NULL, qx REAL NOT NULL, qy REAL NOT NULL, qz REAL NOT NULL, qw REAL NOT NULL, routing_bucket INTEGER NOT NULL DEFAULT 0, updated_unix_secs INTEGER NOT NULL);
                 CREATE TABLE ace_principals (child_principal TEXT NOT NULL, parent_principal TEXT NOT NULL, created_unix_secs INTEGER NOT NULL, PRIMARY KEY (child_principal, parent_principal));
                 CREATE TABLE ace_rules (principal TEXT NOT NULL, object TEXT NOT NULL, allow INTEGER NOT NULL, created_unix_secs INTEGER NOT NULL, PRIMARY KEY (principal, object));
                 INSERT INTO world_vehicles VALUES (7, 4660, 10.0, 20.0, 30.0, 0.0, 0.0, 0.0, 1.0, 0, 100);",
            )
            .expect("seed v5 schema");
            let ver = run_migrations(&mut conn).expect("upgrade v5 -> v7");
            assert_eq!(ver, CURRENT_SCHEMA_VERSION);
        }

        // 2. Open with ServerDb: legacy row survives with v6 defaults.
        let (mut db, snap) = ServerDb::open(&tmp, None, None, None).expect("open upgraded v7 db");
        assert_eq!(snap.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(snap.world_vehicles.len(), 1);
        assert_eq!(snap.world_vehicles[0].net_id, 7);
        assert_eq!(snap.world_vehicles[0].plate, "");
        assert_eq!(snap.world_vehicles[0].body_health, 1000.0);
        assert_eq!(snap.world_vehicles[0].engine_health, 1000.0);
        assert!(!snap.world_vehicles[0].locked);

        // 3. Persist rich v6 vehicle metadata and verify roundtrip across restart.
        db.enqueue_replace_world_vehicles(vec![PersistedWorldVehicle {
            net_id: 42,
            model: 0x4128_94d2,
            pos: [120.5, -340.25, 28.0],
            rot_quat: [0.0, 0.0, 0.5, 0.866_025_4],
            routing_bucket: 2,
            plate: "EMS007".to_owned(),
            color_primary: 0x5B8E1C,
            color_secondary: 0x171A21,
            body_health: 875.5,
            engine_health: 920.0,
            locked: true,
            owner_identity: "cta:00112233445566778899aabbccddeeff".to_owned(),
        }]);
        db.flush().expect("flush v6 vehicles");
        db.shutdown().expect("shutdown");

        let (mut db2, snap2) = ServerDb::open(&tmp, None, None, None).expect("reopen v6 db");
        assert_eq!(snap2.world_vehicles.len(), 1);
        let v = &snap2.world_vehicles[0];
        assert_eq!(v.net_id, 42);
        assert_eq!(v.plate, "EMS007");
        assert_eq!(v.color_primary, 0x5B8E1C);
        assert_eq!(v.color_secondary, 0x171A21);
        assert!((v.body_health - 875.5).abs() < 1e-3);
        assert!((v.engine_health - 920.0).abs() < 1e-3);
        assert!(v.locked);
        assert_eq!(v.owner_identity, "cta:00112233445566778899aabbccddeeff");
        assert_eq!(v.routing_bucket, 2);

        let _ = db2.shutdown();
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn migration_v7_world_props_roundtrip_and_v6_upgrade() {
        let tmp =
            std::env::temp_dir().join(format!("larp_db_v7_world_props_{}.db", std::process::id()));
        let _ = fs::remove_file(&tmp);

        // 1. Seed a genuine v6 database (no world_props table) and verify additive upgrade to v7.
        {
            let mut conn = Connection::open(&tmp).expect("create legacy v6 db");
            conn.execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_unix_secs INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES (1, '001_initial_core_tables', 1),
                                                      (2, '002_economy_custom_accounts', 1),
                                                      (3, '003_whitelist_table', 1),
                                                      (4, '004_world_vehicles_table', 1),
                                                      (5, '005_ace_tables', 1),
                                                      (6, '006_world_vehicles_metadata', 1);
                 CREATE TABLE characters (cta_id TEXT PRIMARY KEY, locked INTEGER NOT NULL, first_name TEXT NOT NULL, last_name TEXT NOT NULL, ped_model INTEGER NOT NULL, hair_style INTEGER NOT NULL, hair_color INTEGER NOT NULL, beard_style INTEGER NOT NULL, top_drawable INTEGER NOT NULL, top_texture INTEGER NOT NULL, pants_drawable INTEGER NOT NULL, pants_texture INTEGER NOT NULL, shoes_drawable INTEGER NOT NULL, shoes_texture INTEGER NOT NULL, accessories_drawable INTEGER NOT NULL, accessories_texture INTEGER NOT NULL, updated_unix_secs INTEGER NOT NULL);
                 CREATE TABLE economy_accounts (cta_id TEXT PRIMARY KEY, cash INTEGER NOT NULL, bank INTEGER NOT NULL, max_weight REAL NOT NULL, weapons_csv TEXT NOT NULL, items_csv TEXT NOT NULL, custom_accounts_csv TEXT NOT NULL DEFAULT '', updated_unix_secs INTEGER NOT NULL);
                 CREATE TABLE bans (id INTEGER PRIMARY KEY AUTOINCREMENT, identity_id TEXT, ip TEXT, reason TEXT NOT NULL, created_unix_secs INTEGER NOT NULL, expires_unix_secs INTEGER);
                 CREATE TABLE whitelist (cta_id TEXT PRIMARY KEY, added_unix_secs INTEGER NOT NULL);
                 CREATE TABLE world_vehicles (net_id INTEGER PRIMARY KEY, model INTEGER NOT NULL, pos_x REAL NOT NULL, pos_y REAL NOT NULL, pos_z REAL NOT NULL, qx REAL NOT NULL, qy REAL NOT NULL, qz REAL NOT NULL, qw REAL NOT NULL, routing_bucket INTEGER NOT NULL DEFAULT 0, plate TEXT NOT NULL DEFAULT '', color_primary INTEGER NOT NULL DEFAULT 0, color_secondary INTEGER NOT NULL DEFAULT 0, body_health REAL NOT NULL DEFAULT 1000.0, engine_health REAL NOT NULL DEFAULT 1000.0, locked INTEGER NOT NULL DEFAULT 0, owner_identity TEXT NOT NULL DEFAULT '', updated_unix_secs INTEGER NOT NULL);
                 CREATE TABLE ace_principals (child_principal TEXT NOT NULL, parent_principal TEXT NOT NULL, created_unix_secs INTEGER NOT NULL, PRIMARY KEY (child_principal, parent_principal));
                 CREATE TABLE ace_rules (principal TEXT NOT NULL, object TEXT NOT NULL, allow INTEGER NOT NULL, created_unix_secs INTEGER NOT NULL, PRIMARY KEY (principal, object));",
            )
            .expect("seed v6 schema");
            let ver = run_migrations(&mut conn).expect("upgrade v6 -> current");
            assert_eq!(ver, CURRENT_SCHEMA_VERSION);
        }

        // 2. Open with ServerDb and persist world_props off-tick, then reopen and assert exact roundtrip.
        let (mut db, snap) = ServerDb::open(&tmp, None, None, None).expect("open upgraded db");
        assert_eq!(snap.schema_version, CURRENT_SCHEMA_VERSION);
        assert!(snap.world_props.is_empty());

        db.enqueue_replace_world_props(vec![PersistedWorldProp {
            net_id: 901,
            model: 0x00ab_cdef,
            pos: [12.5, -45.25, 30.0],
            rot_quat: [0.0, 0.0, 0.382_683_43, 0.923_879_5],
            routing_bucket: 3,
            frozen: true,
            owner_resource: "americasm-police".to_owned(),
            meta_json: r#"{"kind":"barrier"}"#.to_owned(),
        }]);
        db.flush().expect("flush v7 props");
        db.shutdown().expect("shutdown");

        let (mut db2, snap2) = ServerDb::open(&tmp, None, None, None).expect("reopen v7 db");
        assert_eq!(snap2.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(snap2.world_props.len(), 1);
        let p = &snap2.world_props[0];
        assert_eq!(p.net_id, 901);
        assert_eq!(p.model, 0x00ab_cdef);
        assert!((p.pos[0] - 12.5).abs() < 1e-3);
        assert_eq!(p.routing_bucket, 3);
        assert!(p.frozen);
        assert_eq!(p.owner_resource, "americasm-police");
        assert_eq!(p.meta_json, r#"{"kind":"barrier"}"#);

        let _ = db2.shutdown();
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn v3_7_backup_sqlite_database_creates_valid_wal_snapshot_and_blocks_traversal() {
        let base_dir =
            std::env::temp_dir().join(format!("americasm_v3_backup_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base_dir);
        fs::create_dir_all(&base_dir).expect("create temp dir");
        let db_path = base_dir.join("americasm.db");
        let backups_dir = base_dir.join("backups");

        let (mut db, _) = ServerDb::open(&db_path, None, None, None).expect("open WAL db");
        db.enqueue_replace_whitelist(vec!["cta:0123456789abcdef".to_owned()]);
        db.flush().expect("flush WAL write");

        // Path traversal attempts MUST be rejected.
        assert!(
            backup_sqlite_database_named(&db_path, &backups_dir, "../escape.db").is_err(),
            "parent traversal filename must fail"
        );
        assert!(
            backup_sqlite_database_named(&db_path, &backups_dir, "sub/escape.db").is_err(),
            "nested path filename must fail"
        );
        assert!(
            backup_sqlite_database(&db_path, Path::new("../bad_backups")).is_err(),
            "parent traversal backups_root must fail"
        );

        // Timestamp formatter sanity check (2026-12-09 01:02:03 UTC -> 1796778123).
        assert_eq!(format_utc_backup_timestamp(0), "19700101-000000");

        // Live WAL backup succeeds while ServerDb is still open!
        let backup_file =
            backup_sqlite_database(&db_path, &backups_dir).expect("WAL VACUUM INTO backup");
        assert!(backup_file.is_file());
        let fname = backup_file
            .file_name()
            .and_then(|n| n.to_str())
            .expect("utf-8 filename");
        assert!(fname.starts_with("americasm-") && fname.ends_with(".db"));

        // Verify the backup is a complete, readable SQLite database containing the flushed row!
        let verify_conn = Connection::open(&backup_file).expect("open backup db");
        let wl_count: i64 = verify_conn
            .query_row(
                "SELECT COUNT(*) FROM whitelist WHERE cta_id = 'cta:0123456789abcdef'",
                [],
                |row| row.get(0),
            )
            .expect("query backup whitelist");
        assert_eq!(wl_count, 1);

        drop(verify_conn);
        let _ = db.shutdown();
        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn exec_lua_change_column_enforces_multichar_check_and_restores_foreign_keys() {
        use americasm_scripting::mysql_compat::{
            MYSQL_SHARED_RESOURCE, translate_mysql_column_change,
        };

        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;\
             CREATE TABLE server_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);\
             CREATE TABLE res_mysql__qc_chk (id INT PRIMARY KEY, bal INT, code TEXT);\
             INSERT INTO res_mysql__qc_chk (id, bal, code) VALUES (1, 50, 'ok');",
        )
        .expect("seed table");

        let change = translate_mysql_column_change(
            "ALTER TABLE qc_chk MODIFY bal INT NOT NULL DEFAULT 0 CHECK (bal >= 0 AND bal <= 100 AND code != 'x')",
        )
        .expect("column change")
        .expect("valid column change");

        exec_lua_change_column(&conn, MYSQL_SHARED_RESOURCE, &change)
            .expect("rebuild with >=, <=, != check constraint must succeed");

        // PRAGMA foreign_keys must be restored to ON.
        let fk: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .expect("query foreign_keys");
        assert_eq!(fk, 1);

        // CHECK constraint must actually be active in SQLite.
        assert!(
            conn.execute(
                "INSERT INTO res_mysql__qc_chk (id, bal, code) VALUES (2, 10, 'ok')",
                []
            )
            .is_ok()
        );
        assert!(
            conn.execute(
                "INSERT INTO res_mysql__qc_chk (id, bal, code) VALUES (3, -1, 'ok')",
                []
            )
            .is_err(),
            "bal < 0 must violate CHECK (bal >= 0)"
        );
        assert!(
            conn.execute(
                "INSERT INTO res_mysql__qc_chk (id, bal, code) VALUES (4, 101, 'ok')",
                []
            )
            .is_err(),
            "bal > 100 must violate CHECK (bal <= 100)"
        );
        assert!(
            conn.execute(
                "INSERT INTO res_mysql__qc_chk (id, bal, code) VALUES (5, 50, 'x')",
                []
            )
            .is_err(),
            "code = 'x' must violate CHECK (code != 'x')"
        );

        // Even when a column change fails (missing column), PRAGMA foreign_keys stays ON.
        let bad_change = translate_mysql_column_change("ALTER TABLE qc_chk MODIFY missing INT")
            .expect("column change")
            .expect("valid syntax");
        assert!(exec_lua_change_column(&conn, MYSQL_SHARED_RESOURCE, &bad_change).is_err());
        let fk_after_err: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .expect("query foreign_keys after error");
        assert_eq!(fk_after_err, 1);
    }
}

#[cfg(test)]
mod backup_before_upgrade_tests {
    use super::*;

    #[test]
    fn an_older_database_is_copied_once_before_its_schema_upgrade() {
        let dir = std::env::temp_dir().join(format!("am-dbbak-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("americasm.db");
        let conn = Connection::open(&db).unwrap();

        // A new database has nothing to save.
        assert_eq!(backup_before_schema_upgrade(&conn, &db).unwrap(), None);

        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_unix_secs INTEGER NOT NULL);
             INSERT INTO schema_migrations VALUES (11, 'old', 0);
             CREATE TABLE keep (v TEXT); INSERT INTO keep VALUES ('player data');",
        )
        .unwrap();
        let backup = backup_before_schema_upgrade(&conn, &db).unwrap().expect("a copy");
        let copy = Connection::open(&backup).unwrap();
        let v: String = copy.query_row("SELECT v FROM keep", [], |r| r.get(0)).unwrap();
        assert_eq!(v, "player data");
        drop(copy);
        // The copy is made once; a second start does not overwrite it.
        assert_eq!(backup_before_schema_upgrade(&conn, &db).unwrap(), None);

        // A database already at the current version is left alone.
        fs::remove_file(&backup).unwrap();
        conn.execute("INSERT INTO schema_migrations VALUES (?1, 'new', 0)", [CURRENT_SCHEMA_VERSION])
            .unwrap();
        assert_eq!(backup_before_schema_upgrade(&conn, &db).unwrap(), None);
        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }
}
