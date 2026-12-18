//! Functions that cross resources, as in FiveM.
//!
//! A Lua function passed to another resource (an export argument or result, a local event
//! argument, also inside tables) stays in its own VM. It travels as a map with the single key
//! [`FUNC_REF_KEY`] holding `"<resource>:<id>"` (a random 64-bit id), and the receiving VM gets a
//! callable proxy that runs the function in its owner's VM, in the same process, and returns
//! its results. The id is released when its last proxy is garbage collected (a reference no VM
//! took a proxy of goes after [`UNCLAIMED_TTL`]), and every id of a resource dies when the
//! resource stops (calls then fail with "resource X stopped").
//! Function references never cross the network: those conversions still refuse functions.

use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap};
use std::hash::BuildHasher;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use americasm_scripting::ScriptValue;
use mlua::{Function, Lua, MultiValue, Value};

use super::{ExportDepthGuard, InvokingResourceGuard, LocalReg, LockRecover};
use crate::convert::{lua_to_script_value_with, script_to_lua_value_with};
use crate::sandbox::WatchdogState;

/// Map key of a function reference (the name FiveM's JavaScript runtime uses).
pub const FUNC_REF_KEY: &str = "__cfx_functionReference";
/// Function references one resource may have alive at a time.
pub const MAX_FUNC_REFS_PER_RESOURCE: usize = 16_384;
/// How long a reference no VM has taken a proxy of stays callable (an event nobody handled).
pub const UNCLAIMED_TTL: Duration = Duration::from_secs(60);

#[derive(Clone)]
struct Entry {
    resource: Arc<str>,
    lua: Lua,
    func: Function,
    watchdog: Arc<WatchdogState>,
    regs: Arc<Mutex<LocalReg>>,
    /// Live proxies of this reference in any VM.
    proxies: u32,
    born: Instant,
}

/// Every live function reference of one runtime.
pub(crate) struct FuncRefs {
    entries: HashMap<u64, Entry>,
    per_resource: HashMap<Arc<str>, usize>,
    counter: u64,
    keys: RandomState,
}

impl Default for FuncRefs {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            per_resource: HashMap::new(),
            counter: 0,
            keys: RandomState::new(),
        }
    }
}

impl FuncRefs {
    fn insert(&mut self, entry: Entry, gone: &mut Vec<Entry>) -> mlua::Result<u64> {
        if self.counter.is_multiple_of(256) {
            let now = entry.born;
            let stale: Vec<u64> = self
                .entries
                .iter()
                .filter(|(_, e)| e.proxies == 0 && now.duration_since(e.born) > UNCLAIMED_TTL)
                .map(|(id, _)| *id)
                .collect();
            gone.extend(stale.into_iter().filter_map(|id| self.remove(id)));
        }
        let count = self
            .per_resource
            .entry(Arc::clone(&entry.resource))
            .or_insert(0);
        if *count >= MAX_FUNC_REFS_PER_RESOURCE {
            return Err(mlua::Error::RuntimeError(format!(
                "resource '{}' has too many functions passed to other resources ({MAX_FUNC_REFS_PER_RESOURCE} alive)",
                entry.resource
            )));
        }
        *count += 1;
        let id = loop {
            self.counter = self.counter.wrapping_add(1);
            let id = self.keys.hash_one(self.counter);
            if id != 0 && !self.entries.contains_key(&id) {
                break id;
            }
        };
        self.entries.insert(id, entry);
        Ok(id)
    }

    fn remove(&mut self, id: u64) -> Option<Entry> {
        let e = self.entries.remove(&id)?;
        if let Some(c) = self.per_resource.get_mut(&e.resource) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                self.per_resource.remove(&e.resource);
            }
        }
        Some(e)
    }

    /// Live references (all resources).
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

pub(crate) type SharedFuncRefs = Arc<Mutex<FuncRefs>>;

/// Drops every reference to `resource`'s functions (the resource stopped). The entries are
/// dropped after the lock is released: dropping one touches its Lua state.
pub(crate) fn purge_resource(refs: &SharedFuncRefs, resource: &str) {
    let gone: Vec<Entry> = {
        let mut r = refs.lock_recover();
        let ids: Vec<u64> = r
            .entries
            .iter()
            .filter(|(_, e)| &*e.resource == resource)
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter().filter_map(|id| r.remove(id)).collect()
    };
    drop(gone);
}

/// Releases one reference when the proxy holding it is collected.
struct Release {
    refs: SharedFuncRefs,
    id: u64,
}

impl Drop for Release {
    fn drop(&mut self) {
        let gone = {
            let mut r = self.refs.lock_recover();
            match r.entries.get_mut(&self.id) {
                Some(e) if e.proxies > 1 => {
                    e.proxies -= 1;
                    None
                }
                Some(_) => r.remove(self.id),
                None => None,
            }
        };
        drop(gone);
    }
}

/// What one resource's VM needs to send and receive function references.
#[derive(Clone)]
pub(crate) struct FuncRefScope {
    pub(crate) refs: SharedFuncRefs,
    pub(crate) resource: Arc<str>,
    pub(crate) watchdog: Arc<WatchdogState>,
    pub(crate) regs: Arc<Mutex<LocalReg>>,
    pub(crate) depth: Arc<AtomicUsize>,
}

impl FuncRefScope {
    /// Converts a value of this VM for another resource: functions become references.
    pub(crate) fn to_script(&self, lua: &Lua, val: Value) -> mlua::Result<ScriptValue> {
        lua_to_script_value_with(val, &|f| self.mint(lua, f))
    }

    /// Converts a value from another resource into this VM: references become proxies.
    pub(crate) fn to_lua(&self, lua: &Lua, val: &ScriptValue) -> mlua::Result<Value> {
        script_to_lua_value_with(lua, val, &|lua, map| self.proxy_for(lua, map))
    }

    fn mint(&self, lua: &Lua, func: Function) -> mlua::Result<ScriptValue> {
        let mut gone = Vec::new();
        let entry = Entry {
            resource: Arc::clone(&self.resource),
            lua: lua.clone(),
            func,
            watchdog: Arc::clone(&self.watchdog),
            regs: Arc::clone(&self.regs),
            proxies: 0,
            born: Instant::now(),
        };
        let id = self.refs.lock_recover().insert(entry, &mut gone);
        drop(gone);
        let id = id?;
        let mut m = BTreeMap::new();
        m.insert(
            FUNC_REF_KEY.to_owned(),
            ScriptValue::Str(format!("{}:{id:016x}", self.resource)),
        );
        Ok(ScriptValue::Map(m))
    }

    fn proxy_for(
        &self,
        lua: &Lua,
        map: &BTreeMap<String, ScriptValue>,
    ) -> mlua::Result<Option<Value>> {
        let Some(id) = parse_ref(map) else {
            return Ok(None);
        };
        let (owner, id) = id;
        // Only references this runtime minted are callable; the rest fail when called.
        let known = match self.refs.lock_recover().entries.get_mut(&id) {
            Some(e) => {
                e.proxies += 1;
                true
            }
            None => false,
        };
        let release = known.then(|| Release {
            refs: Arc::clone(&self.refs),
            id,
        });
        let scope = self.clone();
        let f = lua.create_function(move |lua, args: MultiValue| {
            let _keep = &release;
            if !known {
                return Err(mlua::Error::RuntimeError(format!(
                    "function reference from resource '{owner}' is not valid here"
                )));
            }
            scope.call(lua, &owner, id, args)
        })?;
        Ok(Some(Value::Function(f)))
    }

    /// Runs reference `id` (owned by `owner`) for this VM's script and returns its results.
    fn call(&self, lua: &Lua, owner: &str, id: u64, args: MultiValue) -> mlua::Result<MultiValue> {
        self.watchdog.check_budget()?;
        let _depth = ExportDepthGuard::enter(&self.depth)?;
        let mut sv_args = Vec::with_capacity(args.len());
        for a in args {
            sv_args.push(self.to_script(lua, a)?);
        }
        let entry = self
            .refs
            .lock_recover()
            .entries
            .get(&id)
            .cloned()
            .ok_or_else(|| {
                mlua::Error::RuntimeError(format!(
                    "cannot call a function of resource '{owner}': resource {owner} stopped"
                ))
            })?;
        let owner_scope = FuncRefScope {
            refs: Arc::clone(&self.refs),
            resource: Arc::clone(&entry.resource),
            watchdog: Arc::clone(&entry.watchdog),
            regs: Arc::clone(&entry.regs),
            depth: Arc::clone(&self.depth),
        };
        let results = {
            let mut mv = MultiValue::new();
            for a in &sv_args {
                mv.push_back(owner_scope.to_lua(&entry.lua, a)?);
            }
            let _pause = self.watchdog.pause_for_export();
            let _invoker = InvokingResourceGuard::enter(&entry.regs, Some(&*self.resource));
            // A call back into a resource that is already running keeps its running budget.
            let _armed = (!entry.watchdog.is_active()).then(|| entry.watchdog.arm(None));
            let out = entry.func.call::<MultiValue>(mv).map_err(|e| {
                mlua::Error::RuntimeError(format!("function of resource '{owner}' failed: {e}"))
            })?;
            let mut svs = Vec::with_capacity(out.len());
            for v in out {
                svs.push(owner_scope.to_script(&entry.lua, v)?);
            }
            svs
        };
        self.watchdog.check_budget()?;
        let mut mv = MultiValue::new();
        for r in &results {
            mv.push_back(self.to_lua(lua, r)?);
        }
        Ok(mv)
    }
}

/// `(owner resource, id)` of a function reference map.
fn parse_ref(map: &BTreeMap<String, ScriptValue>) -> Option<(String, u64)> {
    if map.len() != 1 {
        return None;
    }
    let ScriptValue::Str(s) = map.get(FUNC_REF_KEY)? else {
        return None;
    };
    let (res, hex) = s.rsplit_once(':')?;
    let id = u64::from_str_radix(hex, 16).ok()?;
    Some((res.to_owned(), id))
}
