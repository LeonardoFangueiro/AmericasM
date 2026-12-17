//! Client Lua access to every game native by hash: `InvokeNative(hash, ...)` and its typed
//! variants, `InvokeNativeHandle` for 16-byte entity handles, `PointerValueInt/Float/Vector()` out-arguments,
//! `PointerValueHandle(handle)` in/out entity handles, `DoesNativeExist(hash)` and
//! `GetNativeCount()`.
//!
//! The call itself is the client's job ([`NativeHost`]): it finds the handler for the hash and
//! runs it on the game's script thread during the script tick. This module only turns Lua
//! values into native argument slots and the native's results back into Lua values.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mlua::{Lua, MultiValue, Table, Value};

use crate::{LockRecover, LuaScriptRuntime};

/// Most argument values one call takes (a vector takes two slots).
pub const MAX_NATIVE_CALL_ARGS: usize = 24;
/// Most out-pointer arguments (`PointerValue*()`) in one call.
pub const MAX_NATIVE_POINTERS: usize = 8;
/// Natives that delete an entity or hand it back to the game, given a pointer to its handle
/// (`DELETE_*`, `SET_*_AS_NO_LONGER_NEEDED`). A script may not use them on an entity the
/// multiplayer sync shows ([`EntityHandles`]): the client still drives it.
pub const ENTITY_RELEASE_NATIVES: [u64; 8] = [
    0x42E6_5B68_B32C_7387, // DELETE_ENTITY
    0x066C_9A3A_33F1_0EBF, // DELETE_PED
    0x73B5_8F07_1DF5_6F62, // DELETE_VEHICLE
    0x78DD_3D9C_6CE6_EBD9, // DELETE_OBJECT
    0xE9D4_698B_B68E_2D07, // SET_ENTITY_AS_NO_LONGER_NEEDED
    0xC9AB_631C_DA6A_22BD, // SET_PED_AS_NO_LONGER_NEEDED
    0xBE72_9DC6_9D64_058B, // SET_VEHICLE_AS_NO_LONGER_NEEDED
    0xA45A_5C19_C51D_D214, // SET_OBJECT_AS_NO_LONGER_NEEDED
];
/// Longest string argument passed to a native.
pub const MAX_NATIVE_STRING_ARG: usize = 4096;
/// Maximum `InvokeNative*` calls a single client resource may execute per script tick (P1-4).
pub const MAX_NATIVE_CALLS_PER_TICK: u32 = 128;
/// Maximum cumulative microseconds of native host time excluded from a resource's Lua CPU watchdog
/// within a single script tick (P1-4), preventing hostile scripts from spinning in slow natives.
pub const MAX_NATIVE_CREDIT_PER_TICK_US: u64 = 2_000;

thread_local! {
    /// The resource whose script is calling a native right now, on this thread.
    static CALLING_RESOURCE: RefCell<Option<Arc<str>>> = const { RefCell::new(None) };
    /// Monotonic per-thread script-tick epoch; bumped once at the start of every client script
    /// tick by [`LuaScriptRuntime::reset_native_tick_budget`] so per-resource call/credit budgets
    /// reset cleanly without touching `sandbox.rs` or `lib.rs`.
    static NATIVE_TICK_EPOCH: Cell<u64> = const { Cell::new(0) };
}

#[derive(Default)]
struct NativeTickBudget {
    epoch: u64,
    calls: u32,
    credited_us: u64,
}

impl NativeTickBudget {
    fn sync_epoch(&mut self) {
        let now_epoch = NATIVE_TICK_EPOCH.with(Cell::get);
        if self.epoch != now_epoch {
            self.epoch = now_epoch;
            self.calls = 0;
            self.credited_us = 0;
        }
    }

    fn try_consume_call(&mut self) -> bool {
        self.sync_epoch();
        if self.calls >= MAX_NATIVE_CALLS_PER_TICK {
            return false;
        }
        self.calls += 1;
        true
    }

    fn take_credit_us(&mut self, elapsed_us: u64) -> u64 {
        self.sync_epoch();
        let remaining = MAX_NATIVE_CREDIT_PER_TICK_US.saturating_sub(self.credited_us);
        let allow = elapsed_us.min(remaining);
        self.credited_us = self.credited_us.saturating_add(allow);
        allow
    }
}

/// One argument as the native gets it.
#[derive(Clone, Debug, PartialEq)]
pub enum NativeArg {
    /// An 8-byte slot holding this value (integers, handles, hashes, booleans).
    Int(i64),
    /// A 32-bit float in the low half of its slot.
    Float(f32),
    /// A pointer to this NUL-terminated string, valid during the call.
    Str(String),
    /// A 16-byte vector in two slots: `x, y` then `z, 0`.
    Vector([f32; 3]),
    /// A 16-byte entity handle in two slots (what `InvokeNativeHandle` returns).
    Handle([u64; 2]),
    /// A pointer to 16 zeroed bytes the native may write; read back as an integer.
    OutInt,
    /// As [`NativeArg::OutInt`], read back as a float.
    OutFloat,
    /// As [`NativeArg::OutInt`], read back as a vector.
    OutVector,
    /// A pointer to 16 bytes holding this entity handle, which the native may change (a delete
    /// clears it); read back as a handle.
    InOutHandle([u64; 2]),
}

/// What a native call left: its return slots and the 16 bytes behind each out-pointer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NativeResult {
    pub ret: [u64; 4],
    /// One entry per `Out*` argument, in argument order.
    pub outs: Vec<[u64; 2]>,
    /// The string `ret[0]` points at, when the caller asked for one and it was readable.
    pub string: Option<String>,
}

/// The client's native caller: `(hash, args, want_string, return_count)`. Errors are script errors
/// (unknown hash, not on the script tick, ...).
pub type NativeHost =
    Arc<dyn Fn(u64, &[NativeArg], bool, u32) -> Result<NativeResult, String> + Send + Sync>;

/// The client's setter of a game prompt's words: `(prompt, text)`. `Ok(false)` when the prompt
/// is not one of the game's or prompts are off on this build.
pub type PromptTextHost = Arc<dyn Fn(i64, &str) -> Result<bool, String> + Send + Sync>;

/// The resource whose script is calling a native on this thread, while the call runs: the client
/// files what the native makes (a prompt) under it, to remove it when the resource stops.
pub fn calling_resource() -> Option<Arc<str>> {
    CALLING_RESOURCE.with(|c| c.borrow().clone())
}

/// Puts back the previous calling resource when a native call ends, even by an error.
struct CallingResource(Option<Arc<str>>);

impl CallingResource {
    fn enter(res: &Arc<str>) -> Self {
        Self(CALLING_RESOURCE.with(|c| c.replace(Some(Arc::clone(res)))))
    }
}

impl Drop for CallingResource {
    fn drop(&mut self) {
        CALLING_RESOURCE.with(|c| *c.borrow_mut() = self.0.take());
    }
}

/// The client's native table queries: `Some(true)` when the hash has a handler, `None` while the
/// table is not built yet.
pub type NativeLookup = Arc<dyn Fn(u64) -> Option<bool> + Send + Sync>;

/// The game's 16-byte handles of the synced entities the client sees this tick, so client scripts
/// can pass other players' cars and characters to natives (`GetVehicleNativeHandle`,
/// `GetPlayerPedNativeHandle`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EntityHandles {
    /// Vehicle network id to handle.
    pub vehicles: HashMap<u32, [u64; 2]>,
    /// Player server id to the handle of the character the client shows for them.
    pub peds: HashMap<u16, [u64; 2]>,
    /// Other entities the sync keeps in the world (server characters, world props, weapon
    /// drops). Scripts get no lookup for them; they are only kept from being released.
    pub synced_other: Vec<[u64; 2]>,
}

impl EntityHandles {
    /// True when `h` is an entity the multiplayer sync shows and drives.
    pub fn is_synced(&self, h: [u64; 2]) -> bool {
        h != [0, 0]
            && (self.vehicles.values().any(|v| *v == h)
                || self.peds.values().any(|v| *v == h)
                || self.synced_other.contains(&h))
    }
}

/// Marker table key of a `PointerValue*()` argument.
const POINTER_KEY: &str = "__americasm_native_pointer";
/// Marker table key of an entity handle (`InvokeNativeHandle`).
pub(crate) const HANDLE_KEY: &str = "__americasm_native_handle";

/// A native hash from a Lua integer (any 64-bit pattern) or a `"0x..."` string.
pub fn native_hash(v: &Value) -> Option<u64> {
    match v {
        Value::Integer(i) => Some(*i as u64),
        Value::Number(n) if n.fract() == 0.0 && n.is_finite() => Some(*n as i64 as u64),
        Value::String(s) => {
            let s = s.to_str().ok()?;
            let t = s.trim();
            let hex = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X"))?;
            u64::from_str_radix(hex, 16).ok()
        }
        _ => None,
    }
}

fn f32_bits(v: f32) -> u64 {
    u64::from(v.to_bits())
}

/// Packs `args` into native argument slots: one slot each, two for a vector. `out_ptrs` gets the
/// out-pointer slot indexes in argument order, for the caller to fill with addresses.
pub fn pack_args(args: &[NativeArg]) -> (Vec<u64>, Vec<usize>) {
    let mut slots = Vec::with_capacity(args.len() + 2);
    let mut out_ptrs = Vec::new();
    for a in args {
        match a {
            NativeArg::Int(i) => slots.push(*i as u64),
            NativeArg::Float(f) => slots.push(f32_bits(*f)),
            NativeArg::Vector([x, y, z]) => {
                slots.push(f32_bits(*x) | (f32_bits(*y) << 32));
                slots.push(f32_bits(*z));
            }
            NativeArg::Handle([lo, hi]) => {
                slots.push(*lo);
                slots.push(*hi);
            }
            NativeArg::Str(_)
            | NativeArg::OutInt
            | NativeArg::OutFloat
            | NativeArg::OutVector
            | NativeArg::InOutHandle(_) => {
                out_ptrs.push(slots.len());
                slots.push(0);
            }
        }
    }
    (slots, out_ptrs)
}

/// The float in the low half of a slot.
pub fn slot_f32(slot: u64) -> f32 {
    f32::from_bits(slot as u32)
}

/// The vector in two slots (`x, y` then `z`).
pub fn slots_vector(a: u64, b: u64) -> [f32; 3] {
    [slot_f32(a), slot_f32(a >> 32), slot_f32(b)]
}

fn finite_f32(v: f64) -> f32 {
    let f = v as f32;
    if f.is_finite() { f } else { 0.0 }
}

fn lua_arg(lua_v: &Value) -> mlua::Result<NativeArg> {
    Ok(match lua_v {
        Value::Nil => NativeArg::Int(0),
        Value::Boolean(b) => NativeArg::Int(i64::from(*b)),
        Value::Integer(i) => NativeArg::Int(*i),
        Value::Number(n) => NativeArg::Float(finite_f32(*n)),
        Value::String(s) => {
            let s = s.to_str()?.to_owned();
            if s.len() > MAX_NATIVE_STRING_ARG || s.contains('\0') {
                return Err(mlua::Error::RuntimeError(
                    "native string arguments are at most 4096 bytes, without NUL".to_owned(),
                ));
            }
            NativeArg::Str(s)
        }
        Value::Table(t) if t.raw_get::<bool>(HANDLE_KEY).unwrap_or(false) => NativeArg::Handle([
            t.raw_get::<i64>(1).unwrap_or(0) as u64,
            t.raw_get::<i64>(2).unwrap_or(0) as u64,
        ]),
        Value::Table(t) => {
            if let Ok(kind) = t.raw_get::<String>(POINTER_KEY) {
                match kind.as_str() {
                    "handle" => NativeArg::InOutHandle([
                        t.raw_get::<i64>(1).unwrap_or(0) as u64,
                        t.raw_get::<i64>(2).unwrap_or(0) as u64,
                    ]),
                    "int" => NativeArg::OutInt,
                    "float" => NativeArg::OutFloat,
                    _ => NativeArg::OutVector,
                }
            } else {
                let c = |k: &str, i: i64| -> f32 {
                    t.raw_get::<f64>(k)
                        .or_else(|_| t.raw_get::<f64>(i))
                        .map_or(0.0, finite_f32)
                };
                NativeArg::Vector([c("x", 1), c("y", 2), c("z", 3)])
            }
        }
        other => {
            return Err(mlua::Error::RuntimeError(format!(
                "a native argument can't be a {}",
                other.type_name()
            )));
        }
    })
}

/// How a `InvokeNative*` variant returns the native's result.
#[derive(Clone, Copy)]
enum RetKind {
    Int,
    Float,
    Bool,
    Vector,
    Str,
    Handle,
}

fn push_vector(lua: &Lua, out: &mut Vec<Value>, v: [f32; 3]) -> mlua::Result<()> {
    let t = lua.create_table()?;
    t.set("x", v[0])?;
    t.set("y", v[1])?;
    t.set("z", v[2])?;
    out.push(Value::Table(t));
    Ok(())
}

impl LuaScriptRuntime {
    /// Installs `InvokeNative` and friends (client only) for a resource.
    pub(crate) fn install_natives(
        &self,
        globals: &Table,
        lua: &Lua,
        res: &Arc<str>,
    ) -> mlua::Result<()> {
        let budget = Arc::new(Mutex::new(NativeTickBudget {
            epoch: NATIVE_TICK_EPOCH.with(Cell::get),
            calls: 0,
            credited_us: 0,
        }));
        for (name, kind) in [
            ("InvokeNative", RetKind::Int),
            ("InvokeNativeFloat", RetKind::Float),
            ("InvokeNativeBool", RetKind::Bool),
            ("InvokeNativeVector", RetKind::Vector),
            ("InvokeNativeString", RetKind::Str),
            ("InvokeNativeHandle", RetKind::Handle),
        ] {
            let bridge = self.bridge.clone();
            let budget = Arc::clone(&budget);
            let res = Arc::clone(res);
            globals.set(
                name,
                lua.create_function(move |lua, args: MultiValue| {
                    if !budget.lock_recover().try_consume_call() {
                        return Err(mlua::Error::RuntimeError(format!(
                            "InvokeNative: per-tick call limit exceeded ({MAX_NATIVE_CALLS_PER_TICK})"
                        )));
                    }
                    let mut it = args.into_iter();
                    let hash = it.next().as_ref().and_then(native_hash).ok_or_else(|| {
                        mlua::Error::RuntimeError(
                            "the first argument is the native's hash (integer or \"0x...\")"
                                .to_owned(),
                        )
                    })?;
                    let rest: Vec<Value> = it.collect();
                    if rest.len() > MAX_NATIVE_CALL_ARGS {
                        return Err(mlua::Error::RuntimeError(format!(
                            "a native takes at most {MAX_NATIVE_CALL_ARGS} arguments"
                        )));
                    }
                    let native_args = rest.iter().map(lua_arg).collect::<mlua::Result<Vec<_>>>()?;
                    let pointers = native_args
                        .iter()
                        .filter(|a| {
                            matches!(
                                a,
                                NativeArg::OutInt
                                    | NativeArg::OutFloat
                                    | NativeArg::OutVector
                                    | NativeArg::InOutHandle(_)
                            )
                        })
                        .count();
                    if pointers > MAX_NATIVE_POINTERS {
                        return Err(mlua::Error::RuntimeError(format!(
                            "a native call takes at most {MAX_NATIVE_POINTERS} PointerValue arguments"
                        )));
                    }
                    if ENTITY_RELEASE_NATIVES.contains(&hash) {
                        let br = bridge.lock_recover();
                        let synced = native_args.iter().any(|a| {
                            matches!(a, NativeArg::InOutHandle(h) if br.entity_handles.is_synced(*h))
                        });
                        if synced {
                            return Err(mlua::Error::RuntimeError(
                                "this entity belongs to the multiplayer sync: scripts may not delete or release it"
                                    .to_owned(),
                            ));
                        }
                    }
                    let host = bridge.lock_recover().native_host.clone().ok_or_else(|| {
                        mlua::Error::RuntimeError(
                            "game natives are not available here (client only, in game)".to_owned(),
                        )
                    })?;
                    let return_count = match kind {
                        RetKind::Vector | RetKind::Handle => 2,
                        _ => 1,
                    };
                    let started = Instant::now();
                    let calling = CallingResource::enter(&res);
                    let res = host(hash, &native_args, matches!(kind, RetKind::Str), return_count);
                    drop(calling);
                    // P1-4: Never credit failed/rejected calls, and cap cumulative native credit
                    // per resource per tick to `MAX_NATIVE_CREDIT_PER_TICK_US` so hostile scripts
                    // cannot spin forever bypassing the Lua CPU watchdog.
                    let res = match res {
                        Ok(ok) => {
                            let elapsed_us = started.elapsed().as_micros() as u64;
                            let allow_us = budget.lock_recover().take_credit_us(elapsed_us);
                            if allow_us > 0
                                && let Some(capped_start) =
                                    Instant::now().checked_sub(Duration::from_micros(allow_us))
                            {
                                crate::sandbox::credit_trusted_native(capped_start);
                            }
                            ok
                        }
                        Err(err) => return Err(mlua::Error::RuntimeError(err)),
                    };
                    let mut out = Vec::with_capacity(1 + res.outs.len());
                    match kind {
                        RetKind::Int => out.push(Value::Integer(res.ret[0] as i64)),
                        RetKind::Float => out.push(Value::Number(f64::from(slot_f32(res.ret[0])))),
                        RetKind::Bool => out.push(Value::Boolean(res.ret[0] as u32 != 0)),
                        RetKind::Vector => {
                            push_vector(lua, &mut out, slots_vector(res.ret[0], res.ret[1]))?;
                        }
                        RetKind::Handle => {
                            let t = lua.create_table()?;
                            t.raw_set(HANDLE_KEY, true)?;
                            t.raw_set(1, res.ret[0] as i64)?;
                            t.raw_set(2, res.ret[1] as i64)?;
                            out.push(Value::Table(t));
                        }
                        RetKind::Str => out.push(match res.string {
                            Some(s) => Value::String(lua.create_string(&s)?),
                            None => Value::Nil,
                        }),
                    }
                    let mut outs = res.outs.iter();
                    for a in &native_args {
                        let v = match a {
                            NativeArg::OutInt => outs.next().map(|o| Value::Integer(o[0] as i64)),
                            NativeArg::OutFloat => {
                                outs.next().map(|o| Value::Number(f64::from(slot_f32(o[0]))))
                            }
                            NativeArg::OutVector => {
                                if let Some(o) = outs.next() {
                                    push_vector(lua, &mut out, slots_vector(o[0], o[1]))?;
                                }
                                None
                            }
                            NativeArg::InOutHandle(_) => match outs.next() {
                                Some(o) => {
                                    let t = lua.create_table()?;
                                    t.raw_set(HANDLE_KEY, true)?;
                                    t.raw_set(1, o[0] as i64)?;
                                    t.raw_set(2, o[1] as i64)?;
                                    Some(Value::Table(t))
                                }
                                None => None,
                            },
                            _ => None,
                        };
                        if let Some(v) = v {
                            out.push(v);
                        }
                    }
                    Ok(MultiValue::from_iter(out))
                })?,
            )?;
        }
        for (name, kind) in [
            ("PointerValueInt", "int"),
            ("PointerValueFloat", "float"),
            ("PointerValueVector", "vector"),
        ] {
            globals.set(
                name,
                lua.create_function(move |lua, ()| {
                    let t = lua.create_table()?;
                    t.raw_set(POINTER_KEY, kind)?;
                    Ok(t)
                })?,
            )?;
        }
        // An in/out entity handle: a pointer to 16 bytes that start as `handle` (an
        // `InvokeNativeHandle` result) and are read back as a handle after the call.
        globals.set(
            "PointerValueHandle",
            lua.create_function(|lua, handle: Value| {
                let (lo, hi) = match &handle {
                    Value::Table(h) if h.raw_get::<bool>(HANDLE_KEY).unwrap_or(false) => (
                        h.raw_get::<i64>(1).unwrap_or(0),
                        h.raw_get::<i64>(2).unwrap_or(0),
                    ),
                    Value::Nil => (0, 0),
                    _ => {
                        return Err(mlua::Error::RuntimeError(
                            "PointerValueHandle takes an entity handle (from InvokeNativeHandle) or nil"
                                .to_owned(),
                        ));
                    }
                };
                let t = lua.create_table()?;
                t.raw_set(POINTER_KEY, "handle")?;
                t.raw_set(1, lo)?;
                t.raw_set(2, hi)?;
                Ok(t)
            })?,
        )?;
        {
            let bridge = self.bridge.clone();
            globals.set(
                "DoesNativeExist",
                lua.create_function(move |_, hash: Value| {
                    let Some(hash) = native_hash(&hash) else {
                        return Ok(false);
                    };
                    let lookup = bridge.lock_recover().native_lookup.clone();
                    Ok(lookup.and_then(|l| l(hash)).unwrap_or(false))
                })?,
            )?;
        }
        for (name, vehicles) in [
            ("GetVehicleNativeHandle", true),
            ("GetPlayerPedNativeHandle", false),
        ] {
            let bridge = self.bridge.clone();
            globals.set(
                name,
                lua.create_function(move |lua, id: Value| {
                    let Some(id) = (match id {
                        Value::Integer(i) => Some(i),
                        Value::Number(n) if n.fract() == 0.0 => Some(n as i64),
                        _ => None,
                    }) else {
                        return Ok(Value::Nil);
                    };
                    let found = {
                        let br = bridge.lock_recover();
                        if vehicles {
                            u32::try_from(id)
                                .ok()
                                .and_then(|net| br.entity_handles.vehicles.get(&net).copied())
                        } else {
                            u16::try_from(id)
                                .ok()
                                .and_then(|pid| br.entity_handles.peds.get(&pid).copied())
                        }
                    };
                    let Some(h) = found.filter(|h| *h != [0, 0]) else {
                        return Ok(Value::Nil);
                    };
                    let t = lua.create_table()?;
                    t.raw_set(HANDLE_KEY, true)?;
                    t.raw_set(1, h[0] as i64)?;
                    t.raw_set(2, h[1] as i64)?;
                    Ok(Value::Table(t))
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetNativeCount",
                lua.create_function(move |_, ()| Ok(bridge.lock_recover().native_count))?,
            )?;
        }
        {
            // The words of a game prompt (`UiPromptRegisterBegin`), any text: the game's prompt
            // natives only take its own labels.
            let bridge = self.bridge.clone();
            globals.set(
                "UiPromptSetText",
                lua.create_function(move |_, (prompt, text): (i64, String)| {
                    let host = bridge.lock_recover().prompt_text_host.clone().ok_or_else(|| {
                        mlua::Error::RuntimeError(
                            "game prompts are not available here (client only, in game)".to_owned(),
                        )
                    })?;
                    host(prompt, &text).map_err(mlua::Error::RuntimeError)
                })?,
            )?;
        }
        Ok(())
    }

    /// Resets per-resource `InvokeNative*` per-tick call and watchdog-credit budgets on this
    /// script thread. Call once at the start of every client script tick.
    pub fn reset_native_tick_budget(&self) {
        NATIVE_TICK_EPOCH.with(|e| e.set(e.get().wrapping_add(1)));
    }

    /// Attaches (or clears) the client's prompt text setter behind `UiPromptSetText`.
    pub fn set_prompt_text_host(&self, host: Option<PromptTextHost>) {
        self.bridge.lock_recover().prompt_text_host = host;
    }

    /// Attaches (or clears) the client's native caller, its table lookup and the table's size.
    pub fn set_native_host(
        &self,
        host: Option<NativeHost>,
        lookup: Option<NativeLookup>,
        count: usize,
    ) {
        let mut br = self.bridge.lock_recover();
        br.native_host = host;
        br.native_lookup = lookup;
        br.native_count = count;
    }

    /// Replaces the handles behind `GetVehicleNativeHandle` / `GetPlayerPedNativeHandle`. The
    /// client refreshes them every tick.
    pub fn set_entity_handles(&self, handles: EntityHandles) {
        self.bridge.lock_recover().entity_handles = handles;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_pack_into_slots() {
        let (slots, ptrs) = pack_args(&[
            NativeArg::Int(-1),
            NativeArg::Float(1.5),
            NativeArg::Vector([1.0, 2.0, 3.0]),
            NativeArg::Str("a".into()),
            NativeArg::OutInt,
        ]);
        assert_eq!(slots.len(), 6);
        assert_eq!(slots[0], u64::MAX);
        assert_eq!(slots[1], u64::from(1.5f32.to_bits()));
        assert_eq!(slots_vector(slots[2], slots[3]), [1.0, 2.0, 3.0]);
        assert_eq!(ptrs, [4, 5]);
    }

    #[test]
    fn handles_take_two_slots() {
        let (slots, ptrs) = pack_args(&[NativeArg::Handle([7, 9]), NativeArg::Int(1)]);
        assert_eq!(slots, [7, 9, 1]);
        assert!(ptrs.is_empty());
    }

    #[test]
    fn hashes_from_integers_and_hex() {
        let lua = Lua::new();
        let s = Value::String(lua.create_string("0x9DB903CF05D701C5").unwrap());
        assert_eq!(native_hash(&s), Some(0x9db9_03cf_05d7_01c5));
        assert_eq!(
            native_hash(&Value::Integer(0x9db9_03cf_05d7_01c5_u64 as i64)),
            Some(0x9db9_03cf_05d7_01c5)
        );
        assert_eq!(native_hash(&Value::Boolean(true)), None);
    }

    #[test]
    fn a_native_call_knows_its_resource_only_while_it_runs() {
        let rt = LuaScriptRuntime::new(
            americasm_scripting::ScriptSide::Client,
            crate::sandbox::LuaSandboxConfig::default(),
        );
        rt.reset_native_tick_budget();
        let seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let seen_ref = Arc::clone(&seen);
        rt.set_native_host(
            Some(Arc::new(move |_hash, _args, _want_str, _ret| {
                seen_ref.lock().unwrap().push(calling_resource().map(|r| r.to_string()));
                Ok(NativeResult::default())
            })),
            None,
            1,
        );
        let lua = Lua::new();
        rt.install_natives(&lua.globals(), &lua, &Arc::from("res-a")).expect("install");
        lua.load("InvokeNative(0x1)").exec().expect("call");
        assert_eq!(*seen.lock().unwrap(), vec![Some("res-a".to_owned())]);
        assert!(calling_resource().is_none());
    }

    #[test]
    fn prompt_text_goes_to_the_client_and_is_an_error_without_one() {
        let rt = LuaScriptRuntime::new(
            americasm_scripting::ScriptSide::Client,
            crate::sandbox::LuaSandboxConfig::default(),
        );
        let lua = Lua::new();
        rt.install_natives(&lua.globals(), &lua, &Arc::from("res-a")).expect("install");
        assert!(lua.load(r#"UiPromptSetText(5, "Pick the lock")"#).exec().is_err());
        let seen = Arc::new(Mutex::new(Vec::<(i64, String)>::new()));
        let seen_ref = Arc::clone(&seen);
        rt.set_prompt_text_host(Some(Arc::new(move |p, t| {
            seen_ref.lock().unwrap().push((p, t.to_owned()));
            Ok(true)
        })));
        let ok: bool = lua.load(r#"return UiPromptSetText(5, "Pick the lock")"#).eval().expect("set");
        assert!(ok);
        assert_eq!(*seen.lock().unwrap(), vec![(5, "Pick the lock".to_owned())]);
    }

    #[test]
    fn p1_4_invoke_native_enforces_per_tick_call_cap_and_watchdog_credit_cap() {
        let rt = LuaScriptRuntime::new(
            americasm_scripting::ScriptSide::Client,
            crate::sandbox::LuaSandboxConfig::default(),
        );
        rt.reset_native_tick_budget();
        let seen_ret_counts = Arc::new(Mutex::new(Vec::<u32>::new()));
        let ret_counts_ref = Arc::clone(&seen_ret_counts);
        rt.set_native_host(
            Some(Arc::new(move |hash, _args, _want_str, ret_count| {
                ret_counts_ref.lock().unwrap().push(ret_count);
                if hash == 0xDEAD {
                    return Err("unknown native".to_owned());
                }
                Ok(NativeResult::default())
            })),
            None,
            1,
        );

        let lua = Lua::new();
        rt.install_natives(&lua.globals(), &lua, &Arc::from("res-a")).expect("install");

        // 1. Vector and Handle variants request return_count == 2; Int requests 1.
        lua.load(
            r#"
            InvokeNative(0x1)
            InvokeNativeVector(0x2)
            InvokeNativeHandle(0x3)
            "#,
        )
        .exec()
        .expect("typed calls");
        assert_eq!(*seen_ret_counts.lock().unwrap(), vec![1, 2, 2]);

        // 2. Per-tick call cap stops a spinning script at MAX_NATIVE_CALLS_PER_TICK.
        let hit_cap: bool = lua
            .load(
                r#"
                for i = 4, 200 do
                    local ok, err = pcall(InvokeNative, 0x1)
                    if not ok then
                        return string.find(tostring(err), "per-tick call limit exceeded", 1, true) ~= nil
                    end
                end
                return false
                "#,
            )
            .eval()
            .expect("cap loop");
        assert!(hit_cap, "InvokeNative must abort once per-tick call cap is reached");

        // 3. Resetting the tick budget allows fresh calls on the next tick.
        rt.reset_native_tick_budget();
        lua.load("InvokeNative(0x1)").exec().expect("next tick call");

        // 4. Credit cap strictly bounds cumulative credited_us per tick.
        let mut budget = NativeTickBudget {
            epoch: NATIVE_TICK_EPOCH.with(Cell::get),
            calls: 0,
            credited_us: 0,
        };
        assert_eq!(budget.take_credit_us(1_500), 1_500);
        assert_eq!(budget.take_credit_us(1_500), 500);
        assert_eq!(budget.take_credit_us(1_500), 0);
        assert_eq!(budget.credited_us, MAX_NATIVE_CREDIT_PER_TICK_US);
    }

    #[test]
    fn p2_1_lua_arg_sanitizes_non_finite_floats_and_vectors_to_zero() {
        let rt = LuaScriptRuntime::new(
            americasm_scripting::ScriptSide::Client,
            crate::sandbox::LuaSandboxConfig::default(),
        );
        rt.reset_native_tick_budget();
        let captured = Arc::new(Mutex::new(Vec::<NativeArg>::new()));
        let cap_ref = Arc::clone(&captured);
        rt.set_native_host(
            Some(Arc::new(move |_hash, args, _want_str, _ret_count| {
                *cap_ref.lock().unwrap() = args.to_vec();
                Ok(NativeResult::default())
            })),
            None,
            1,
        );
        let lua = Lua::new();
        rt.install_natives(&lua.globals(), &lua, &Arc::from("res-a")).expect("install");
        lua.load(
            r#"
            local nan = 0 / 0
            local inf = 1 / 0
            local ninf = -1 / 0
            InvokeNative(0x10, nan, inf, ninf, { x = nan, y = inf, z = 3.5 })
            "#,
        )
        .exec()
        .expect("lua");
        let args = captured.lock().unwrap().clone();
        assert_eq!(
            args,
            vec![
                NativeArg::Float(0.0),
                NativeArg::Float(0.0),
                NativeArg::Float(0.0),
                NativeArg::Vector([0.0, 0.0, 3.5]),
            ]
        );
    }
}
