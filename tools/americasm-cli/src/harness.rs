//! Headless Lua resource test runner (`americasm-cli test <path>`).
//!
//! Boots both a Server `LuaScriptRuntime` (2000 us tick budget) and Client `LuaScriptRuntime`
//! (480 us tick budget) backed by `InMemoryHostApi`, `:memory:` SQLite `DbBridge`,
//! `AceEngine`, and mock `EconomyBridge`. Routes cross-VM `TriggerServerEvent` /
//! `TriggerClientEvent` / `__am:rpc:req` / `__am:rpc:res` / State Bag replication every tick,
//! executes `tests/*.test.lua` with a `Test` harness API, and fails if any tick exceeds budget,
//! any resource quarantines, or any `ResourceOwnershipRegistry` handle leaks on stop.

#![forbid(unsafe_code)]

#[path = "profile_budget.rs"]
pub mod profile_budget;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use americasm_proto::{EventTarget, PlayerId};
use americasm_resources::{
    ConflictDetectorConfig, ConflictReport, ResourceBundle, ResourceManifest,
    detect_conflicts_in_dirs, resolve_start_order,
};
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{
    DbBridge, DbRow, DbValue, EVENT_RPC_REQUEST, EVENT_RPC_RESPONSE, EconomyBridge,
    InMemoryHostApi, LocalPlayerSnapshot, OutboundEvent, ScriptEvent, ScriptHostApi, ScriptRuntime,
    ScriptSide, ScriptValue, validate_economy_account_name, validate_resource_sql,
};
use mlua::chunk::ChunkMode;
use mlua::{Lua, MultiValue, Value};

/// Maximum per-tick server budget checked by the headless harness (2000 us).
pub const HARNESS_SERVER_BUDGET_US: u64 = 2_000;

/// Maximum per-tick client budget checked by the headless harness (480 us).
pub const HARNESS_CLIENT_BUDGET_US: u64 = 480;

/// Detailed report produced by [`run_resource_tests`].
#[derive(Clone, Debug)]
pub struct TestRunReport {
    pub target_resource: String,
    pub loaded_resources: Vec<String>,
    pub test_files_executed: usize,
    pub ticks_executed: u64,
    pub server_leaked_handles: usize,
    pub client_leaked_handles: usize,
    pub quarantined_resources: Vec<String>,
    pub conflict_report: ConflictReport,
    /// Tick cost per loaded resource and side after the idle ticks of
    /// [`run_resource_tests_profiled`] (empty without them).
    pub profile: Vec<TickProfile>,
}

/// One resource's Lua tick cost on one side, from the runtime's own metrics.
#[derive(Clone, Debug, PartialEq)]
pub struct TickProfile {
    pub resource: String,
    /// `server` or `client`.
    pub side: &'static str,
    /// Mean tick time over the idle ticks, microseconds.
    pub idle_avg_us: f64,
    /// Longest tick over the idle ticks, microseconds.
    pub idle_max_us: u64,
    /// Ticks over the warning budget so far (the test ticks included).
    pub warnings: u64,
    pub memory_bytes: usize,
}

/// In-memory SQLite [`DbBridge`] enforcing strict `validate_resource_sql` isolation.
struct MemorySqliteBridge {
    conn: Mutex<rusqlite::Connection>,
}

impl MemorySqliteBridge {
    fn new() -> Result<Self, String> {
        let conn = rusqlite::Connection::open_in_memory()
            .map_err(|e| format!("failed to open in-memory SQLite: {e}"))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }
}

impl DbBridge for MemorySqliteBridge {
    fn query(&self, resource: &str, sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, String> {
        validate_resource_sql(resource, sql, params.len(), true)?;
        let conn = self.conn.lock().expect("sqlite lock");
        let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
        let col_names: Vec<String> = stmt.column_names().map(str::to_owned).collect();
        let sql_params: Vec<rusqlite::types::Value> = params.iter().map(db_to_sql_value).collect();
        let mut rows_iter = stmt
            .query(rusqlite::params_from_iter(sql_params))
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        while let Some(row) = rows_iter.next().map_err(|e| e.to_string())? {
            let mut db_row = Vec::with_capacity(col_names.len());
            for (idx, col) in col_names.iter().enumerate() {
                let raw: rusqlite::types::Value = row.get(idx).map_err(|e| e.to_string())?;
                db_row.push((col.clone(), sql_to_db_value(raw)));
            }
            out.push(db_row);
        }
        Ok(out)
    }

    fn execute(&self, resource: &str, sql: &str, params: &[DbValue]) -> Result<u64, String> {
        validate_resource_sql(resource, sql, params.len(), false)?;
        let conn = self.conn.lock().expect("sqlite lock");
        let sql_params: Vec<rusqlite::types::Value> = params.iter().map(db_to_sql_value).collect();
        let changed = conn
            .execute(sql, rusqlite::params_from_iter(sql_params))
            .map_err(|e| e.to_string())?;
        Ok(changed as u64)
    }

    fn execute_insert(
        &self,
        resource: &str,
        sql: &str,
        params: &[DbValue],
        _table: &str,
    ) -> Result<(u64, i64), String> {
        validate_resource_sql(resource, sql, params.len(), false)?;
        let conn = self.conn.lock().expect("sqlite lock");
        let sql_params: Vec<rusqlite::types::Value> = params.iter().map(db_to_sql_value).collect();
        let changed = conn
            .execute(sql, rusqlite::params_from_iter(sql_params))
            .map_err(|e| e.to_string())?;
        let id = if changed == 0 { 0 } else { conn.last_insert_rowid() };
        Ok((changed as u64, id))
    }

    fn execute_transaction(
        &self,
        resource: &str,
        steps: Vec<(String, Vec<DbValue>, bool)>,
    ) -> Result<Vec<(u64, i64)>, String> {
        for (sql, params, is_query) in &steps {
            validate_resource_sql(resource, sql, params.len(), *is_query)?;
        }
        let mut conn = self.conn.lock().expect("sqlite lock");
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let mut out = Vec::with_capacity(steps.len());
        for (sql, params, is_query) in steps {
            let sql_params: Vec<rusqlite::types::Value> =
                params.iter().map(db_to_sql_value).collect();
            if is_query {
                let mut stmt = tx.prepare(&sql).map_err(|e| e.to_string())?;
                let mut rows = stmt
                    .query(rusqlite::params_from_iter(sql_params))
                    .map_err(|e| e.to_string())?;
                let mut count = 0u64;
                while rows.next().map_err(|e| e.to_string())?.is_some() {
                    count += 1;
                }
                out.push((count, 0));
            } else {
                let changed = tx
                    .execute(&sql, rusqlite::params_from_iter(sql_params))
                    .map_err(|e| e.to_string())?;
                let id = if changed == 0 {
                    0
                } else {
                    tx.last_insert_rowid()
                };
                out.push((changed as u64, id));
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(out)
    }

    fn change_column(
        &self,
        resource: &str,
        change: &americasm_scripting::ColumnChange,
    ) -> Result<(), String> {
        let mut conn = self.conn.lock().expect("sqlite lock");
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        americasm_scripting::run_column_change(
            resource,
            change,
            &mut |table| read_table_schema(&tx, table),
            &mut |sql| tx.execute_batch(sql).map_err(|e| e.to_string()),
        )?;
        tx.commit().map_err(|e| e.to_string())
    }
}

/// `CREATE TABLE` and named `CREATE INDEX` statements of `table` (`None`: no such table).
fn read_table_schema(
    conn: &rusqlite::Connection,
    table: &str,
) -> Result<Option<americasm_scripting::TableSchema>, String> {
    use rusqlite::OptionalExtension;
    let create_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some(create_sql) = create_sql else {
        return Ok(None);
    };
    let mut stmt = conn
        .prepare(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND tbl_name = ?1 AND sql IS NOT NULL ORDER BY rowid",
        )
        .map_err(|e| e.to_string())?;
    let index_sqls = stmt
        .query_map([table], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(Some(americasm_scripting::TableSchema {
        create_sql,
        index_sqls,
    }))
}
fn db_to_sql_value(v: &DbValue) -> rusqlite::types::Value {
    match v {
        DbValue::Null => rusqlite::types::Value::Null,
        DbValue::Int(i) => rusqlite::types::Value::Integer(*i),
        DbValue::Float(f) => rusqlite::types::Value::Real(*f),
        DbValue::Text(s) => rusqlite::types::Value::Text(s.clone()),
        DbValue::Blob(b) => rusqlite::types::Value::Blob(b.clone()),
    }
}

fn sql_to_db_value(v: rusqlite::types::Value) -> DbValue {
    match v {
        rusqlite::types::Value::Null => DbValue::Null,
        rusqlite::types::Value::Integer(i) => DbValue::Int(i),
        rusqlite::types::Value::Real(f) => DbValue::Float(f),
        rusqlite::types::Value::Text(s) => DbValue::Text(s),
        rusqlite::types::Value::Blob(b) => DbValue::Blob(b),
    }
}

/// Mock server-authoritative [`EconomyBridge`] for headless resource testing.
#[derive(Default)]
struct MockEconomyBridge {
    accounts: Mutex<BTreeMap<(u16, String), i64>>,
}

impl EconomyBridge for MockEconomyBridge {
    fn get_money(&self, player_id: PlayerId, account: &str) -> Result<i64, String> {
        let acct = validate_economy_account_name(account)?;
        let map = self.accounts.lock().expect("econ lock");
        Ok(*map.get(&(player_id.raw(), acct)).unwrap_or(&0))
    }

    fn set_money(&self, player_id: PlayerId, account: &str, amount: i64) -> Result<i64, String> {
        let acct = validate_economy_account_name(account)?;
        if amount < 0 {
            return Err("amount must be non-negative".to_owned());
        }
        self.accounts
            .lock()
            .expect("econ lock")
            .insert((player_id.raw(), acct), amount);
        Ok(amount)
    }

    fn add_money(&self, player_id: PlayerId, account: &str, delta: i64) -> Result<i64, String> {
        let acct = validate_economy_account_name(account)?;
        if delta < 0 {
            return Err("delta must be non-negative".to_owned());
        }
        let mut map = self.accounts.lock().expect("econ lock");
        let entry = map.entry((player_id.raw(), acct)).or_insert(0);
        let next = entry.checked_add(delta).ok_or("balance overflow")?;
        *entry = next;
        Ok(next)
    }

    fn remove_money(&self, player_id: PlayerId, account: &str, delta: i64) -> Result<i64, String> {
        let acct = validate_economy_account_name(account)?;
        if delta < 0 {
            return Err("delta must be non-negative".to_owned());
        }
        let mut map = self.accounts.lock().expect("econ lock");
        let entry = map.entry((player_id.raw(), acct)).or_insert(0);
        if *entry < delta {
            return Err("insufficient funds".to_owned());
        }
        *entry -= delta;
        Ok(*entry)
    }

    fn transfer_money(
        &self,
        from: PlayerId,
        to: PlayerId,
        account: &str,
        amount: i64,
    ) -> Result<(i64, i64), String> {
        let acct = validate_economy_account_name(account)?;
        if from == to || amount <= 0 {
            return Err("invalid transfer".to_owned());
        }
        let mut map = self.accounts.lock().expect("econ lock");
        let from_bal = *map.get(&(from.raw(), acct.clone())).unwrap_or(&0);
        if from_bal < amount {
            return Err("insufficient funds".to_owned());
        }
        let to_bal = *map.get(&(to.raw(), acct.clone())).unwrap_or(&0);
        let next_to = to_bal.checked_add(amount).ok_or("balance overflow")?;
        let next_from = from_bal - amount;
        map.insert((from.raw(), acct.clone()), next_from);
        map.insert((to.raw(), acct), next_to);
        Ok((next_from, next_to))
    }
}

struct DualVmState {
    server_rt: LuaScriptRuntime,
    client_rt: LuaScriptRuntime,
    server_host: InMemoryHostApi,
    client_host: InMemoryHostApi,
    players: BTreeMap<PlayerId, [f32; 3]>,
    local_player_id: PlayerId,
    local_pos: [f32; 3],
    loaded_order: Vec<String>,
    ticks_executed: u64,
    next_rpc_req_id: u32,
}

impl DualVmState {
    fn new() -> Result<Self, String> {
        let db = Arc::new(MemorySqliteBridge::new()?);
        let econ = Arc::new(MockEconomyBridge::default());

        let server_host = InMemoryHostApi::new();
        server_host.set_db_bridge(Some(db.clone()));
        server_host.set_economy_bridge(Some(econ.clone()));

        let client_host = InMemoryHostApi::new();

        let server_hard_us = if cfg!(debug_assertions) {
            50_000
        } else {
            HARNESS_SERVER_BUDGET_US * 4
        };
        let server_cfg = LuaSandboxConfig {
            warn_budget_us: HARNESS_SERVER_BUDGET_US,
            hard_budget_us: server_hard_us,
            ..Default::default()
        };
        let server_rt = LuaScriptRuntime::new(ScriptSide::Server, server_cfg);
        server_rt.set_db_bridge(Some(db));
        server_rt.set_economy_bridge(Some(econ));

        let client_hard_us = if cfg!(debug_assertions) {
            50_000
        } else {
            HARNESS_CLIENT_BUDGET_US * 4
        };
        let client_cfg = LuaSandboxConfig {
            warn_budget_us: HARNESS_CLIENT_BUDGET_US,
            hard_budget_us: client_hard_us,
            ..Default::default()
        };
        let client_rt = LuaScriptRuntime::new(ScriptSide::Client, client_cfg);

        let initial_id = PlayerId(1);
        let snap = LocalPlayerSnapshot {
            player_id: initial_id,
            pos: [0.0, 0.0, 0.0],
            heading: 0.0,
            health: 100.0,
            in_vehicle: false,
            current_shop_zone: None,
            ..LocalPlayerSnapshot::default()
        };
        client_host.set_local_player_snapshot(snap.clone());
        client_rt.sync_local_player_snapshot(snap);

        Ok(Self {
            server_rt,
            client_rt,
            server_host,
            client_host,
            players: BTreeMap::new(),
            local_player_id: initial_id,
            local_pos: [0.0, 0.0, 0.0],
            loaded_order: Vec::new(),
            ticks_executed: 0,
            next_rpc_req_id: 1,
        })
    }

    fn connect_player(&mut self, id: PlayerId, name: &str, cta_id: String) -> Result<(), String> {
        self.players.insert(id, [0.0, 0.0, 0.0]);
        self.server_host.set_player_snapshot(self.players.clone());
        self.server_host.set_player_identifier(id, cta_id);
        // Like the server's per-tick sync: natives such as GetPlayers read this roster cache.
        self.server_rt.sync_host_cache(
            self.players.iter().map(|(&pid, &pos)| (pid, pos)).collect(),
            Vec::new(),
        );
        if self.players.len() == 1 {
            self.local_player_id = id;
            self.update_local_snapshot();
        }
        // Same shape as the server: a local hook (`source: None`) with `(playerId, name)`.
        let ev = ScriptEvent {
            name: "playerJoining".to_owned(),
            source: None,
            args: vec![
                ScriptValue::Int(i64::from(id.0)),
                ScriptValue::Str(name.to_owned()),
            ],
        };
        self.server_rt
            .dispatch_event(&ev, &self.server_host)
            .map_err(|e| format!("playerJoining dispatch failed: {e}"))?;
        self.pump_bridges()?;
        Ok(())
    }

    fn update_local_snapshot(&mut self) {
        let snap = LocalPlayerSnapshot {
            player_id: self.local_player_id,
            pos: self.local_pos,
            heading: 0.0,
            health: 100.0,
            in_vehicle: false,
            current_shop_zone: None,
            ..LocalPlayerSnapshot::default()
        };
        self.client_host.set_local_player_snapshot(snap.clone());
        self.client_rt.sync_local_player_snapshot(snap);
        if self.players.contains_key(&self.local_player_id) {
            self.players.insert(self.local_player_id, self.local_pos);
            self.server_host.set_player_snapshot(self.players.clone());
        }
    }

    fn pump_bridges(&mut self) -> Result<(), String> {
        // 1. Replicate dirty server state bags to client host + fire client bag watchers.
        for (target, key, val, replicated) in self.server_host.drain_dirty_state_bags() {
            if replicated {
                let _ = self
                    .client_host
                    .set_state_bag("__harness__", target, &key, val, false);
                let _ = self.client_rt.dispatch_state_bag_changes(&self.client_host);
            }
        }
        let _ = self.server_rt.dispatch_state_bag_changes(&self.server_host);

        // 2. Route client -> server outbound events (including __am:rpc:req).
        for out in self.client_host.drain_outbound_events() {
            match out {
                OutboundEvent::Server { name, args, .. } => {
                    if name == EVENT_RPC_REQUEST {
                        self.handle_rpc_request(self.local_player_id, args)?;
                    } else {
                        let ev = ScriptEvent {
                            name,
                            source: Some(self.local_player_id),
                            args,
                        };
                        self.server_rt
                            .dispatch_event(&ev, &self.server_host)
                            .map_err(|e| format!("server event dispatch error: {e}"))?;
                    }
                }
                OutboundEvent::Local { name, args, .. } => {
                    let ev = ScriptEvent {
                        name,
                        source: None,
                        args,
                    };
                    self.client_rt
                        .dispatch_event(&ev, &self.client_host)
                        .map_err(|e| format!("client local event error: {e}"))?;
                }
                OutboundEvent::Client { .. } => {}
            }
        }

        // 3. Route server -> client outbound events (including __am:rpc:res).
        for out in self.server_host.drain_outbound_events() {
            match out {
                OutboundEvent::Client {
                    name, target, args, ..
                } => {
                    let deliver = match target {
                        EventTarget::Broadcast => true,
                        EventTarget::Player(pid) => pid == self.local_player_id,
                        EventTarget::Server => false,
                    };
                    if !deliver {
                        continue;
                    }
                    if name == EVENT_RPC_RESPONSE {
                        self.handle_rpc_response(args)?;
                    } else {
                        let ev = ScriptEvent {
                            name,
                            source: None,
                            args,
                        };
                        self.client_rt
                            .dispatch_event(&ev, &self.client_host)
                            .map_err(|e| format!("client event dispatch error: {e}"))?;
                    }
                }
                OutboundEvent::Local { name, args, .. } => {
                    let ev = ScriptEvent {
                        name,
                        source: None,
                        args,
                    };
                    self.server_rt
                        .dispatch_event(&ev, &self.server_host)
                        .map_err(|e| format!("server local event error: {e}"))?;
                }
                OutboundEvent::Server { .. } => {}
            }
        }

        Ok(())
    }

    fn handle_rpc_request(&mut self, sender: PlayerId, args: Vec<ScriptValue>) -> Result<(), String> {
        let req_id = match args.first() {
            Some(ScriptValue::Int(i)) if *i >= 0 && *i <= u32::MAX as i64 => *i as u32,
            _ => return Err("malformed __am:rpc:req req_id".to_owned()),
        };
        let cb_name = match args.get(1) {
            Some(ScriptValue::Str(s)) => s.clone(),
            _ => return Err("malformed __am:rpc:req callback name".to_owned()),
        };
        let call_args = match args.get(2) {
            Some(ScriptValue::Array(arr)) if args.len() == 3 => arr.clone(),
            Some(_) => args[2..].to_vec(),
            None => Vec::new(),
        };
        let (ok, payload) = self
            .server_rt
            .dispatch_server_callback(sender, req_id, &cb_name, call_args, &self.server_host)
            .map_err(|e| format!("RPC '{cb_name}' failed: {e}"))?;
        let _ = self.client_rt.dispatch_server_callback_response(
            req_id,
            ok,
            payload,
            &self.client_host,
        );
        Ok(())
    }

    fn handle_rpc_response(&mut self, args: Vec<ScriptValue>) -> Result<(), String> {
        let req_id = match args.first() {
            Some(ScriptValue::Int(i)) if *i >= 0 && *i <= u32::MAX as i64 => *i as u32,
            _ => return Ok(()),
        };
        let ok = matches!(args.get(1), Some(ScriptValue::Bool(true)));
        let payload = args.get(2).cloned().unwrap_or(ScriptValue::Null);
        self.client_rt
            .dispatch_server_callback_response(req_id, ok, payload, &self.client_host)
            .map_err(|e| format!("RPC response dispatch failed: {e}"))?;
        Ok(())
    }

    fn advance_ticks(&mut self, count: u32, dt_ms: u32) -> Result<(), String> {
        for _ in 0..count {
            self.server_rt
                .tick(dt_ms, &self.server_host)
                .map_err(|e| format!("server tick failed: {e}"))?;
            self.pump_bridges()?;
            self.client_rt
                .tick(dt_ms, &self.client_host)
                .map_err(|e| format!("client tick failed: {e}"))?;
            self.pump_bridges()?;
            self.ticks_executed += 1;

            for name in &self.loaded_order {
                if self.server_rt.is_quarantined(name) {
                    return Err(format!("server resource '{name}' was quarantined during test"));
                }
                if self.client_rt.is_quarantined(name) {
                    return Err(format!("client resource '{name}' was quarantined during test"));
                }
            }
        }
        Ok(())
    }
}

/// Runs headless server + client tests for the resource at `target_dir` and checks budgets and
/// deterministic zero-leak handle disposal on stop.
pub fn run_resource_tests(
    target_dir: &Path,
    extra_resources_dir: Option<&Path>,
) -> Result<TestRunReport, String> {
    run_resource_tests_profiled(target_dir, extra_resources_dir, 0)
}

/// [`run_resource_tests`], then `idle_ticks` more ticks with nothing happening, and the tick
/// cost of every loaded resource on both sides in [`TestRunReport::profile`].
pub fn run_resource_tests_profiled(
    target_dir: &Path,
    extra_resources_dir: Option<&Path>,
    idle_ticks: u32,
) -> Result<TestRunReport, String> {
    if !target_dir.join("resource.toml").is_file() {
        return Err(format!(
            "resource.toml not found in {}",
            target_dir.display()
        ));
    }

    let target_bundle = ResourceBundle::load_from_dir(target_dir)
        .map_err(|e| format!("failed to load target resource: {e}"))?;
    let target_name = target_bundle.manifest.resource.name.clone();

    // Discover dependency pool.
    let mut pool: BTreeMap<String, ResourceBundle> = BTreeMap::new();
    let mut search_roots: Vec<PathBuf> = Vec::new();
    if let Some(extra) = extra_resources_dir {
        search_roots.push(extra.to_path_buf());
    }
    if let Some(parent) = target_dir.parent() {
        search_roots.push(parent.to_path_buf());
    }
    let cwd_resources = PathBuf::from("resources");
    if cwd_resources.is_dir() {
        search_roots.push(cwd_resources);
    }

    for root in search_roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir()
                && p.join("resource.toml").is_file()
                && let Ok(b) = ResourceBundle::load_from_dir(&p)
            {
                pool.entry(b.manifest.resource.name.clone()).or_insert(b);
            }
        }
    }
    pool.insert(target_name.clone(), target_bundle);

    // Compute transitive dependency closure for target_name.
    let mut closure: BTreeSet<String> = BTreeSet::new();
    let mut stack = vec![target_name.clone()];
    while let Some(cur) = stack.pop() {
        if !closure.insert(cur.clone()) {
            continue;
        }
        let Some(bundle) = pool.get(&cur) else {
            return Err(format!(
                "missing dependency '{cur}' required by '{target_name}' (pass --resources-dir)"
            ));
        };
        for dep in &bundle.manifest.resource.dependencies {
            stack.push(dep.name.clone());
        }
    }

    let manifests: BTreeMap<String, ResourceManifest> = closure
        .iter()
        .filter_map(|n| pool.get(n).map(|b| (n.clone(), b.manifest.clone())))
        .collect();
    let load_order = resolve_start_order(&manifests, std::slice::from_ref(&target_name))
        .map_err(|e| format!("dependency resolution failed: {e}"))?;

    // Static & manifest conflict preflight across the target resource and its dependency closure,
    // using the full discovered pool for optional cross-resource export resolution.
    let closure_dirs: Vec<PathBuf> = load_order
        .iter()
        .filter_map(|name| pool.get(name).map(|b| b.root_dir.clone()))
        .collect();
    let pool_dirs: Vec<PathBuf> = pool.values().map(|b| b.root_dir.clone()).collect();
    let conflict_report = detect_conflicts_in_dirs(
        &closure_dirs,
        &ConflictDetectorConfig {
            extra_pool_dirs: pool_dirs,
        },
    )?;
    if conflict_report.has_conflicts() {
        return Err(format!(
            "resource conflict preflight failed:\n{}",
            conflict_report.format_human(false)
        ));
    }

    // Resolve static @<dep>/<path> imports in topological order.
    let mut loaded_bundles: BTreeMap<String, ResourceBundle> = BTreeMap::new();
    let mut ordered_bundles: Vec<ResourceBundle> = Vec::with_capacity(load_order.len());
    let mut typescript = None;
    for name in &load_order {
        let mut bundle = pool
            .get(name)
            .cloned()
            .ok_or_else(|| format!("missing bundle '{name}'"))?;
        if !bundle.typescript_scripts().is_empty() {
            let compiler = typescript.get_or_insert_with(|| {
                americasm_typescript::ResourceCompiler::new(
                    std::env::temp_dir().join("americasm-cli-typescript"),
                    true,
                )
            });
            let report = compiler
                .compile(&mut bundle, &pool, false)
                .map_err(|e| e.to_string())?;
            for line in report.lines(name) {
                eprintln!("{line}");
            }
        }
        bundle
            .resolve_imports_from(&loaded_bundles)
            .map_err(|e| format!("failed to resolve imports for '{name}': {e}"))?;
        loaded_bundles.insert(name.clone(), bundle.clone());
        ordered_bundles.push(bundle);
    }

    let state = Arc::new(Mutex::new(DualVmState::new()?));

    // Load resources into both Server and Client runtimes.
    {
        let mut st = state.lock().expect("state lock");
        for bundle in &ordered_bundles {
            let res_name = bundle.manifest.resource.name.clone();
            st.server_host.register_resource_capabilities(
                &res_name,
                bundle.manifest.resource.api_version,
                bundle.manifest.capabilities,
            );
            st.client_host.register_resource_capabilities(
                &res_name,
                bundle.manifest.resource.api_version,
                bundle.manifest.capabilities,
            );

            let DualVmState {
                server_rt,
                client_rt,
                server_host,
                client_host,
                loaded_order,
                ..
            } = &mut *st;
            server_rt
                .load_resource(bundle, server_host)
                .map_err(|e| format!("server load_resource('{res_name}') failed: {e}"))?;
            client_rt
                .load_resource(bundle, client_host)
                .map_err(|e| format!("client load_resource('{res_name}') failed: {e}"))?;
            loaded_order.push(res_name);
        }
        st.pump_bridges()?;
    }

    // Collect tests/*.test.lua files inside target_dir.
    let tests_dir = target_dir.join("tests");
    let mut test_files: Vec<PathBuf> = Vec::new();
    if tests_dir.is_dir() {
        for entry in fs::read_dir(&tests_dir)
            .map_err(|e| format!("failed to read {}: {e}", tests_dir.display()))?
        {
            let entry = entry.map_err(|e| e.to_string())?;
            let p = entry.path();
            if p.is_file()
                && p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.ends_with(".test.lua"))
            {
                test_files.push(p);
            }
        }
        test_files.sort();
    }

    if test_files.is_empty() {
        // Baseline smoke test: advance 10 ticks across both VMs.
        state.lock().expect("state lock").advance_ticks(10, 50)?;
    } else {
        for test_path in &test_files {
            run_lua_test_file(test_path, Arc::clone(&state))?;
        }
    }

    let mut profile = Vec::new();
    if idle_ticks > 0 {
        let mut st = state.lock().expect("state lock");
        // (resource, side) -> (sum, max, ticks) of the tick time after each idle tick.
        let mut acc: BTreeMap<(String, &'static str), (u64, u64, u64)> = BTreeMap::new();
        for _ in 0..idle_ticks {
            st.advance_ticks(1, 50)?;
            for name in &st.loaded_order {
                for (side, metrics) in [
                    ("server", st.server_rt.metrics(name)),
                    ("client", st.client_rt.metrics(name)),
                ] {
                    if let Some(m) = metrics {
                        let e = acc.entry((name.clone(), side)).or_insert((0, 0, 0));
                        e.0 += m.last_tick_us;
                        e.1 = e.1.max(m.last_tick_us);
                        e.2 += 1;
                    }
                }
            }
        }
        for ((resource, side), (sum, max, ticks)) in acc {
            let metrics = if side == "server" {
                st.server_rt.metrics(&resource)
            } else {
                st.client_rt.metrics(&resource)
            };
            let (warnings, memory_bytes) = metrics.map_or((0, 0), |m| (m.warnings, m.memory_bytes));
            profile.push(TickProfile {
                resource,
                side,
                idle_avg_us: sum as f64 / ticks.max(1) as f64,
                idle_max_us: max,
                warnings,
                memory_bytes,
            });
        }
        profile.sort_by(|a, b| b.idle_avg_us.total_cmp(&a.idle_avg_us));
    }

    // Deterministic teardown: unload in reverse dependency order and assert zero handle leaks!
    let mut st = state.lock().expect("state lock");
    let mut quarantined = Vec::new();
    for name in &st.loaded_order {
        if st.server_rt.is_quarantined(name) {
            quarantined.push(format!("server:{name}"));
        }
        if st.client_rt.is_quarantined(name) {
            quarantined.push(format!("client:{name}"));
        }
    }

    let unload_order: Vec<String> = st.loaded_order.iter().rev().cloned().collect();
    for name in &unload_order {
        let DualVmState {
            server_rt,
            client_rt,
            server_host,
            client_host,
            ..
        } = &mut *st;
        server_rt
            .unload_resource_with_host(name, server_host)
            .map_err(|e| format!("server unload('{name}') failed: {e}"))?;
        client_rt
            .unload_resource_with_host(name, client_host)
            .map_err(|e| format!("client unload('{name}') failed: {e}"))?;
    }

    let server_leaks = st.server_host.total_owned_handles();
    let client_leaks = st.client_host.total_owned_handles();

    if !quarantined.is_empty() {
        return Err(format!(
            "resource(s) quarantined during test: {}",
            quarantined.join(", ")
        ));
    }
    if server_leaks > 0 || client_leaks > 0 {
        return Err(format!(
            "resource handle leak detected after stop: server={server_leaks}, client={client_leaks}"
        ));
    }

    Ok(TestRunReport {
        target_resource: target_name,
        loaded_resources: st.loaded_order.clone(),
        test_files_executed: test_files.len(),
        ticks_executed: st.ticks_executed,
        server_leaked_handles: server_leaks,
        client_leaked_handles: client_leaks,
        quarantined_resources: quarantined,
        conflict_report,
        profile,
    })
}

fn run_lua_test_file(path: &Path, state: Arc<Mutex<DualVmState>>) -> Result<(), String> {
    let source = fs::read_to_string(path)
        .map_err(|e| format!("failed to read test {}: {e}", path.display()))?;
    let lua = Lua::new();
    let test_tbl = lua
        .create_table()
        .map_err(|e| format!("create Test table: {e}"))?;

    // Test.connectPlayer(id, name?, ctaId?)
    {
        let st_arc = Arc::clone(&state);
        test_tbl
            .set(
                "connectPlayer",
                lua.create_function(
                    move |_, (id, name, cta_id): (u16, Option<String>, Option<String>)| {
                        let pid = PlayerId(id);
                        let pname = name.unwrap_or_else(|| format!("Player{id}"));
                        let cid = cta_id.unwrap_or_else(|| format!("cta:{id:016x}"));
                        st_arc
                            .lock()
                            .expect("state lock")
                            .connect_player(pid, &pname, cid)
                            .map_err(mlua::Error::external)
                    },
                )
                .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
    }

    // Test.grantAce(principal, object, allow?)
    {
        let st_arc = Arc::clone(&state);
        test_tbl
            .set(
                "grantAce",
                lua.create_function(
                    move |_, (principal, object, allow): (String, String, Option<bool>)| {
                        let st = st_arc.lock().expect("state lock");
                        st.server_host
                            .ace()
                            .lock()
                            .expect("ace lock")
                            .add_ace(&principal, &object, allow.unwrap_or(true), None)
                            .map_err(mlua::Error::external)?;
                        Ok(true)
                    },
                )
                .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
    }

    // Test.grantPrincipal(child, parent)
    {
        let st_arc = Arc::clone(&state);
        test_tbl
            .set(
                "grantPrincipal",
                lua.create_function(move |_, (child, parent): (String, String)| {
                    let st = st_arc.lock().expect("state lock");
                    st.server_host
                        .ace()
                        .lock()
                        .expect("ace lock")
                        .add_principal(&child, &parent, None)
                        .map_err(mlua::Error::external)?;
                    Ok(true)
                })
                .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
    }

    // Test.setLocalPlayerPos(x, y, z)
    {
        let st_arc = Arc::clone(&state);
        test_tbl
            .set(
                "setLocalPlayerPos",
                lua.create_function(move |_, (x, y, z): (f32, f32, f32)| {
                    let mut st = st_arc.lock().expect("state lock");
                    st.local_pos = [x, y, z];
                    st.update_local_snapshot();
                    Ok(())
                })
                .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
    }

    // Test.triggerServerEvent(source, eventName, ...)
    {
        let st_arc = Arc::clone(&state);
        test_tbl
            .set(
                "triggerServerEvent",
                lua.create_function(move |_, (src, name, rest): (u16, String, MultiValue)| {
                    let args = multi_to_script_values(rest)?;
                    let mut st = st_arc.lock().expect("state lock");
                    let ev = ScriptEvent {
                        name,
                        source: Some(PlayerId(src)),
                        args,
                    };
                    let DualVmState {
                        server_rt,
                        server_host,
                        ..
                    } = &mut *st;
                    server_rt
                        .dispatch_event(&ev, server_host)
                        .map_err(mlua::Error::external)?;
                    st.pump_bridges().map_err(mlua::Error::external)?;
                    Ok(())
                })
                .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
    }

    // Test.triggerClientEvent(eventName, ...)
    {
        let st_arc = Arc::clone(&state);
        test_tbl
            .set(
                "triggerClientEvent",
                lua.create_function(move |_, (name, rest): (String, MultiValue)| {
                    let args = multi_to_script_values(rest)?;
                    let mut st = st_arc.lock().expect("state lock");
                    let ev = ScriptEvent {
                        name,
                        source: None,
                        args,
                    };
                    let DualVmState {
                        client_rt,
                        client_host,
                        ..
                    } = &mut *st;
                    client_rt
                        .dispatch_event(&ev, client_host)
                        .map_err(mlua::Error::external)?;
                    st.pump_bridges().map_err(mlua::Error::external)?;
                    Ok(())
                })
                .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
    }

    // Test.awaitCallback(source, name, ...) -> ok, payload
    {
        let st_arc = Arc::clone(&state);
        test_tbl
            .set(
                "awaitCallback",
                lua.create_function(move |lua, (src, name, rest): (u16, String, MultiValue)| {
                    let args = multi_to_script_values(rest)?;
                    let mut st = st_arc.lock().expect("state lock");
                    let req_id = st.next_rpc_req_id;
                    st.next_rpc_req_id = st.next_rpc_req_id.wrapping_add(1).max(1);
                    let DualVmState {
                        server_rt,
                        server_host,
                        ..
                    } = &mut *st;
                    let (ok, payload) = server_rt
                        .dispatch_server_callback(PlayerId(src), req_id, &name, args, server_host)
                        .map_err(mlua::Error::external)?;
                    st.pump_bridges().map_err(mlua::Error::external)?;
                    let lua_payload = script_value_to_lua(lua, &payload)?;
                    Ok((ok, lua_payload))
                })
                .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
    }

    // Test.callServerExport(resource, exportName, ...)
    {
        let st_arc = Arc::clone(&state);
        test_tbl
            .set(
                "callServerExport",
                lua.create_function(
                    move |lua, (res, exp, rest): (String, String, MultiValue)| {
                        let args = multi_to_script_values(rest)?;
                        let mut st = st_arc.lock().expect("state lock");
                        let DualVmState {
                            server_rt,
                            server_host,
                            ..
                        } = &mut *st;
                        let ret = server_rt
                            .call_export(&res, &exp, args, server_host)
                            .map_err(mlua::Error::external)?;
                        st.pump_bridges().map_err(mlua::Error::external)?;
                        script_value_to_lua(lua, &ret)
                    },
                )
                .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
    }

    // Test.callClientExport(resource, exportName, ...)
    {
        let st_arc = Arc::clone(&state);
        test_tbl
            .set(
                "callClientExport",
                lua.create_function(
                    move |lua, (res, exp, rest): (String, String, MultiValue)| {
                        let args = multi_to_script_values(rest)?;
                        let mut st = st_arc.lock().expect("state lock");
                        let DualVmState {
                            client_rt,
                            client_host,
                            ..
                        } = &mut *st;
                        let ret = client_rt
                            .call_export(&res, &exp, args, client_host)
                            .map_err(mlua::Error::external)?;
                        st.pump_bridges().map_err(mlua::Error::external)?;
                        script_value_to_lua(lua, &ret)
                    },
                )
                .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
    }

    // Test.advanceTicks(count?, dtMs?)
    {
        let st_arc = Arc::clone(&state);
        test_tbl
            .set(
                "advanceTicks",
                lua.create_function(move |_, (count, dt_ms): (Option<u32>, Option<u32>)| {
                    st_arc
                        .lock()
                        .expect("state lock")
                        .advance_ticks(count.unwrap_or(1), dt_ms.unwrap_or(50))
                        .map_err(mlua::Error::external)
                })
                .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
    }

    // Test.assert(cond, msg?)
    test_tbl
        .set(
            "assert",
            lua.create_function(|_, (cond, msg): (Value, Option<String>)| {
                let truthy = !matches!(cond, Value::Nil | Value::Boolean(false));
                if !truthy {
                    return Err(mlua::Error::external(
                        msg.unwrap_or_else(|| "assertion failed".to_owned()),
                    ));
                }
                Ok(())
            })
            .map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

    // Test.assertEq(actual, expected, msg?)
    test_tbl
        .set(
            "assertEq",
            lua.create_function(|_, (actual, expected, msg): (Value, Value, Option<String>)| {
                let a = lua_to_script_value(actual)?;
                let b = lua_to_script_value(expected)?;
                if a != b {
                    let prefix = msg.unwrap_or_else(|| "assertEq failed".to_owned());
                    return Err(mlua::Error::external(format!(
                        "{prefix}: expected {b:?}, got {a:?}"
                    )));
                }
                Ok(())
            })
            .map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

    lua.globals()
        .set("Test", test_tbl)
        .map_err(|e| e.to_string())?;

    let chunk_name = format!("@{}", path.display());
    lua.load(&source)
        .set_name(chunk_name)
        .set_mode(ChunkMode::Text)
        .exec()
        .map_err(|e| format!("test '{}' failed: {e}", path.display()))
}

fn multi_to_script_values(mv: MultiValue) -> mlua::Result<Vec<ScriptValue>> {
    mv.into_iter().map(lua_to_script_value).collect()
}

fn lua_to_script_value(v: Value) -> mlua::Result<ScriptValue> {
    match v {
        Value::Nil => Ok(ScriptValue::Null),
        Value::Boolean(b) => Ok(ScriptValue::Bool(b)),
        Value::Integer(i) => Ok(ScriptValue::Int(i)),
        Value::Number(f) => Ok(ScriptValue::Float(f)),
        Value::String(s) => Ok(ScriptValue::Str(s.to_str()?.to_owned())),
        Value::Table(t) => {
            let len = t.raw_len();
            let mut is_array = true;
            let mut count = 0usize;
            for pair in t.pairs::<Value, Value>() {
                let (k, _) = pair?;
                count += 1;
                match k {
                    Value::Integer(i) if i >= 1 && (i as usize) <= len => {}
                    _ => {
                        is_array = false;
                        break;
                    }
                }
            }
            if is_array && count == len && len > 0 {
                let mut arr = Vec::with_capacity(len);
                for idx in 1..=len {
                    arr.push(lua_to_script_value(t.raw_get(idx)?)?);
                }
                Ok(ScriptValue::Array(arr))
            } else {
                let mut map = BTreeMap::new();
                for pair in t.pairs::<Value, Value>() {
                    let (k, val) = pair?;
                    let key = match k {
                        Value::String(s) => s.to_str()?.to_owned(),
                        Value::Integer(i) => i.to_string(),
                        Value::Number(f) => f.to_string(),
                        other => {
                            return Err(mlua::Error::external(format!(
                                "unsupported table key type: {other:?}"
                            )));
                        }
                    };
                    map.insert(key, lua_to_script_value(val)?);
                }
                Ok(ScriptValue::Map(map))
            }
        }
        other => Err(mlua::Error::external(format!(
            "unsupported Lua test value type: {other:?}"
        ))),
    }
}

fn script_value_to_lua(lua: &Lua, v: &ScriptValue) -> mlua::Result<Value> {
    match v {
        ScriptValue::Null => Ok(Value::Nil),
        ScriptValue::Bool(b) => Ok(Value::Boolean(*b)),
        ScriptValue::Int(i) => Ok(Value::Integer(*i)),
        ScriptValue::Float(f) => Ok(Value::Number(*f)),
        ScriptValue::Str(s) => Ok(Value::String(lua.create_string(s)?)),
        ScriptValue::Bytes(b) => Ok(Value::String(lua.create_string(b)?)),
        ScriptValue::Array(arr) => {
            let tbl = lua.create_table_with_capacity(arr.len(), 0)?;
            for (i, item) in arr.iter().enumerate() {
                tbl.raw_set(i + 1, script_value_to_lua(lua, item)?)?;
            }
            Ok(Value::Table(tbl))
        }
        ScriptValue::Map(map) => {
            let tbl = lua.create_table_with_capacity(0, map.len())?;
            for (k, item) in map {
                tbl.set(k.as_str(), script_value_to_lua(lua, item)?)?;
            }
            Ok(Value::Table(tbl))
        }
    }
}

#[cfg(test)]
mod r08_client_tests {
    use super::*;

    fn stats_counts(v: &ScriptValue) -> (i64, i64) {
        let ScriptValue::Map(m) = v else {
            panic!("expected stats map, got {v:?}");
        };
        let p = match m.get("pending") {
            Some(ScriptValue::Int(i)) => *i,
            other => panic!("expected int pending, got {other:?}"),
        };
        let c = match m.get("completed") {
            Some(ScriptValue::Int(i)) => *i,
            other => panic!("expected int completed, got {other:?}"),
        };
        (p, c)
    }

    #[test]
    fn r08_client_callbacks_bound_lost_pending_expire_to_zero_and_ignore_late_replies() {
        let lib_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../resources/americasm-lib");
        let bundle = ResourceBundle::load_from_dir(&lib_dir).expect("load americasm-lib");
        let host = InMemoryHostApi::new();
        host.register_resource_capabilities(
            bundle.name(),
            bundle.manifest.resource.api_version,
            bundle.manifest.capabilities,
        );
        let mut rt = LuaScriptRuntime::new(
            ScriptSide::Client,
            LuaSandboxConfig {
                hard_budget_us: 250_000,
                ..LuaSandboxConfig::default()
            },
        );
        rt.load_resource(&bundle, &host).expect("load client lib");

        // 1. Trigger 400 callbacks with zero server replies -> pending strictly capped at 256.
        let mut last_lost_id = 0i64;
        for i in 0..400 {
            let id = rt
                .call_export(
                    "americasm-lib",
                    "TriggerCallback",
                    vec![ScriptValue::Str("test:lost".to_owned()), ScriptValue::Int(i)],
                    &host,
                )
                .unwrap();
            if let ScriptValue::Int(n) = id {
                last_lost_id = n;
            }
        }
        let _ = host.drain_outbound_events();
        let (pending, completed) = stats_counts(
            &rt.call_export("americasm-lib", "GetCallbackStats", vec![], &host)
                .unwrap(),
        );
        assert_eq!(pending, 256, "pendingCallbacks must cap at 256");
        assert_eq!(completed, 0);

        // 2. Advance ticks past 10s timeout -> pending returns to 0/0 baseline.
        for _ in 0..25 {
            rt.tick(500, &host).unwrap();
        }
        let (pending, completed) = stats_counts(
            &rt.call_export("americasm-lib", "GetCallbackStats", vec![], &host)
                .unwrap(),
        );
        assert_eq!((pending, completed), (0, 0), "expired pending must return to 0/0");

        // 3. Trigger a fresh request, then send a late reply for the expired request -> ignored!
        let fresh_id = match rt
            .call_export(
                "americasm-lib",
                "TriggerCallback",
                vec![ScriptValue::Str("test:fresh".to_owned())],
                &host,
            )
            .unwrap()
        {
            ScriptValue::Int(n) => n,
            other => panic!("expected int id, got {other:?}"),
        };
        assert!(fresh_id > last_lost_id);

        rt.dispatch_event(
            &ScriptEvent {
                name: "cta:lib:callbackResponse".to_owned(),
                source: Some(PlayerId(0)),
                args: vec![
                    ScriptValue::Int(last_lost_id),
                    ScriptValue::Bool(true),
                    ScriptValue::Str("stale".to_owned()),
                ],
            },
            &host,
        )
        .unwrap();
        assert_eq!(
            rt.call_export(
                "americasm-lib",
                "GetCallbackResult",
                vec![ScriptValue::Int(last_lost_id)],
                &host,
            )
            .unwrap(),
            ScriptValue::Null,
            "late reply for expired reqId must not resolve"
        );
        assert_eq!(
            rt.call_export(
                "americasm-lib",
                "GetCallbackResult",
                vec![ScriptValue::Int(fresh_id)],
                &host,
            )
            .unwrap(),
            ScriptValue::Null,
            "old reply must never resolve newer pending request"
        );

        // 4. Full dual-VM Lua test suite inside resources/americasm-lib/tests/ passes cleanly.
        let rep = run_resource_tests(&lib_dir, lib_dir.parent()).expect("americasm-lib tests");
        assert_eq!(rep.test_files_executed, 5); // + target_idle_keys, callback_busy_retry, oxlib_parity
        assert_eq!(rep.server_leaked_handles, 0);
        assert_eq!(rep.client_leaked_handles, 0);
    }

    #[test]
    fn r09_failed_migration_exposes_failed_state_never_fires_ready_and_retries_cleanly() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let root = std::env::temp_dir().join(format!(
            "americasm_r09_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();

        let mysql_src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../resources/americasm-mysql");
        let mysql_bundle = ResourceBundle::load_from_dir(&mysql_src).expect("load americasm-mysql");

        let app_dir = root.join("r09-app");
        fs::create_dir_all(app_dir.join("server")).unwrap();
        fs::write(
            app_dir.join("resource.toml"),
            r#"[resource]
api_version = 2
name = "r09-app"
version = "1.0.0"
dependencies = ["americasm-mysql"]

[capabilities]
db = true

[imports]
server = ["@americasm-mysql/lib/MySQL.lua"]

[scripts]
server = ["server/schema.lua", "server/main.lua"]
"#,
        )
        .unwrap();

        let write_schema = |second_sql: &str, second_hash: &str| {
            fs::write(
                app_dir.join("server/schema.lua"),
                format!(
                    r#"AmericasmMySqlSchema = {{
  {{ file = "01_users.sql", hash = "h1", sql = "CREATE TABLE r09_users (id INT PRIMARY KEY);" }},
  {{ file = "02_second.sql", hash = "{second_hash}", sql = "{second_sql}" }},
  {{ file = "03_after.sql", hash = "h3", sql = "CREATE TABLE r09_after (id INT PRIMARY KEY);" }},
}}
"#
                ),
            )
            .unwrap();
        };

        fs::write(
            app_dir.join("server/main.lua"),
            r#"
local readyCount = 0
local lateReadyCount = 0
local awaitResult = nil

MySQL.ready(function()
  readyCount = readyCount + 1
end)

exports("RegisterLateReady", function()
  MySQL.ready(function()
    lateReadyCount = lateReadyCount + 1
  end)
end)

exports("CheckAwait", function()
  CreateThread(function()
    local ok = MySQL.awaitConnection()
    awaitResult = ok
  end)
end)

exports("GetStatus", function()
  local state = type(MySQL.getState) == "function" and MySQL.getState() or "missing"
  local lastErr = type(MySQL.getLastError) == "function" and MySQL.getLastError() or nil
  local afterOk = pcall(function()
    MySQL.query.await("SELECT COUNT(*) FROM r09_after")
  end)
  return {
    readyCount = readyCount,
    lateReadyCount = lateReadyCount,
    isReady = MySQL.isReady(),
    state = state,
    lastErr = lastErr,
    awaitResult = awaitResult,
    afterExists = afterOk,
  }
end)
"#,
        )
        .unwrap();

        // Shared persistent SQLite bridge across initial failed boot and subsequent fixed restart.
        let db = Arc::new(MemorySqliteBridge::new().expect("sqlite bridge"));
        let server_host = InMemoryHostApi::new();
        server_host.set_db_bridge(Some(db.clone()));

        // --- Pass 1: migration #2 fails ---
        write_schema("INSERT INTO definitely_missing_table_xyz (id) VALUES (1);", "h2_bad");

        let mut app_bundle = ResourceBundle::load_from_dir(&app_dir).unwrap();
        let mut deps = BTreeMap::new();
        deps.insert("americasm-mysql".to_owned(), mysql_bundle.clone());
        app_bundle.resolve_imports_from(&deps).unwrap();

        server_host.register_resource_capabilities(
            app_bundle.name(),
            app_bundle.manifest.resource.api_version,
            app_bundle.manifest.capabilities,
        );
        let mut rt = LuaScriptRuntime::new(
            ScriptSide::Server,
            LuaSandboxConfig {
                // No wall-clock budget: this test is about migration and ready semantics, and a
                // tick that a busy runner stalls must not fail it (one CI run took 364 ms against
                // 250 ms). Runaway scripts belong to the watchdog tests.
                hard_budget_us: 60_000_000,
                ..LuaSandboxConfig::default()
            },
        );
        rt.set_db_bridge(Some(db.clone()));
        rt.load_resource(&app_bundle, &server_host).unwrap();

        for _ in 0..10 {
            rt.tick(50, &server_host).unwrap();
        }
        rt.call_export("r09-app", "RegisterLateReady", vec![], &server_host)
            .unwrap();
        rt.call_export("r09-app", "CheckAwait", vec![], &server_host)
            .unwrap();
        for _ in 0..5 {
            rt.tick(50, &server_host).unwrap();
        }

        let ScriptValue::Map(st1) = rt
            .call_export("r09-app", "GetStatus", vec![], &server_host)
            .unwrap()
        else {
            panic!("expected status map");
        };
        assert_eq!(
            st1.get("readyCount"),
            Some(&ScriptValue::Int(0)),
            "MySQL.ready must NOT fire after failed migration: {st1:?}"
        );
        assert_eq!(
            st1.get("lateReadyCount"),
            Some(&ScriptValue::Int(0)),
            "late MySQL.ready must NOT fire in failed state: {st1:?}"
        );
        assert_eq!(
            st1.get("isReady"),
            Some(&ScriptValue::Bool(false)),
            "MySQL.isReady must be false after failed migration: {st1:?}"
        );
        assert_eq!(
            st1.get("state"),
            Some(&ScriptValue::Str("failed".to_owned())),
            "MySQL.getState must report 'failed': {st1:?}"
        );
        assert_eq!(
            st1.get("awaitResult"),
            Some(&ScriptValue::Bool(false)),
            "MySQL.awaitConnection must return false on failed migration: {st1:?}"
        );
        assert_eq!(
            st1.get("afterExists"),
            Some(&ScriptValue::Bool(false)),
            "migration #3 must NOT run after migration #2 failed: {st1:?}"
        );

        // --- Pass 2: fix migration #2, restart & retry against the same DB ---
        rt.unload_resource("r09-app").unwrap();
        write_schema("CREATE TABLE r09_items (id INT PRIMARY KEY);", "h2_good");
        let mut app_bundle2 = ResourceBundle::load_from_dir(&app_dir).unwrap();
        app_bundle2.resolve_imports_from(&deps).unwrap();
        rt.load_resource(&app_bundle2, &server_host).unwrap();
        for _ in 0..10 {
            rt.tick(50, &server_host).unwrap();
        }
        rt.call_export("r09-app", "CheckAwait", vec![], &server_host)
            .unwrap();
        for _ in 0..5 {
            rt.tick(50, &server_host).unwrap();
        }
        let ScriptValue::Map(st2) = rt
            .call_export("r09-app", "GetStatus", vec![], &server_host)
            .unwrap()
        else {
            panic!("expected status map");
        };
        assert_eq!(st2.get("readyCount"), Some(&ScriptValue::Int(1)));
        assert_eq!(st2.get("isReady"), Some(&ScriptValue::Bool(true)));
        assert_eq!(
            st2.get("state"),
            Some(&ScriptValue::Str("available".to_owned()))
        );
        assert_eq!(st2.get("awaitResult"), Some(&ScriptValue::Bool(true)));
        assert_eq!(st2.get("afterExists"), Some(&ScriptValue::Bool(true)));

        let _ = fs::remove_dir_all(&root);
    }
}
