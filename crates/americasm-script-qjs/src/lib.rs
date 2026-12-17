//! Client JavaScript for resources, like FiveM's client `.js` scripts, on QuickJS.
//!
//! A resource's client `.js` files run in one QuickJS context per resource, over the resource's
//! Lua state: every capitalised Lua function (natives, events, exports, NUI, commands) is a
//! JavaScript function of the same name, and `on`, `onNet`, `emitNet`, `setTick`, `Wait`,
//! `setTimeout`, `exports` work as on FiveM (see `bootstrap.js`). Because both languages share
//! the Lua state, one resource may list Lua and JavaScript client scripts together.
//!
//! Values cross directly: numbers, strings, booleans, arrays and objects are copied (vectors
//! become `[x, y, z]` arrays, as FiveM gives them to JavaScript); functions cross as callable
//! references in both directions. Time in JavaScript moves with the resource's Lua tick, so
//! `setTick` runs every frame.
//!
//! Limits: 64 MiB of memory per resource, a small native stack, and a runaway stop: one call into
//! JavaScript that runs longer than [`RUNAWAY_MS`] (loading: [`LOAD_RUNAWAY_MS`]) is interrupted.
//! JavaScript has no file, network or process access here; it reaches the game only through the
//! resource's Lua API.

// The one unsafe block: re-entering a context this thread already holds (see `enter`).
#![deny(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use americasm_script_lua::ScriptSourceLoader;
use mlua::{Lua, MultiValue, Value as LuaValue, WeakLua};
use rquickjs::function::Rest;
use rquickjs::{
    Array, CatchResultExt, CaughtError, Context, Ctx, Function, Object, Runtime, Value as JsValue,
    context::EvalOptions,
};

/// The JavaScript side of the host.
pub const BOOTSTRAP: &str = include_str!("bootstrap.js");

/// Memory one resource's JavaScript may use.
pub const MEMORY_LIMIT: usize = 64 << 20;
/// Native stack QuickJS may use for one call (deep recursion stops with a RangeError).
pub const STACK_LIMIT: usize = 256 << 10;
/// One call into JavaScript that runs longer is stopped (the game has frozen by then).
pub const RUNAWAY_MS: u64 = 1_000;
/// The same for loading a resource's scripts.
pub const LOAD_RUNAWAY_MS: u64 = 10_000;
/// Deepest nesting copied between the languages.
const MAX_DEPTH: usize = 32;
/// Most failing promise jobs reported after one tick (a loop of them must not hang a frame;
/// one that never ends is stopped by the runaway limit).
const MAX_JOB_ERRORS: usize = 64;

fn clock_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One resource's JavaScript.
struct Shared {
    resource: String,
    // Field order: the context goes before the runtime.
    context: Context,
    runtime: Runtime,
    lua: WeakLua,
    /// Lua functions handed to JavaScript, by number.
    lua_refs: Mutex<HashMap<i64, mlua::Function>>,
    next_ref: AtomicU64,
    /// Clock time (`clock_ms`) after which running JavaScript is interrupted; 0 = none.
    deadline: Arc<AtomicU64>,
}

thread_local! {
    /// Contexts this thread is inside right now, innermost last.
    static ACTIVE: RefCell<Vec<(usize, NonNull<rquickjs::qjs::JSContext>)>> =
        const { RefCell::new(Vec::new()) };
}

struct ActiveGuard;
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        ACTIVE.with(|a| {
            a.borrow_mut().pop();
        });
    }
}

impl Shared {
    fn key(self: &Arc<Self>) -> usize {
        Arc::as_ptr(self) as usize
    }

    /// Runs `f` inside this resource's context. A call from Lua that JavaScript itself started
    /// (an event JavaScript triggers that a JavaScript handler hears) is already inside it: the
    /// runtime's lock is held by this thread, so it continues there instead of locking again.
    fn enter<R>(self: &Arc<Self>, limit_ms: u64, f: impl for<'js> FnOnce(Ctx<'js>) -> R) -> R {
        let key = self.key();
        let inner = ACTIVE.with(|a| {
            a.borrow()
                .iter()
                .rev()
                .find(|(k, _)| *k == key)
                .map(|(_, p)| *p)
        });
        if let Some(raw) = inner {
            #[allow(unsafe_code)]
            // SAFETY: `raw` was pushed by an outer `enter` on this same thread, which still holds
            // the runtime's lock inside `Context::with` (the entry is popped before that returns),
            // so the context is alive and locked by us. The new `Ctx` lives only for `f`.
            let ctx = unsafe { Ctx::from_raw(raw) };
            return f(ctx);
        }
        self.deadline
            .store(clock_ms().saturating_add(limit_ms), Ordering::Relaxed);
        let out = self.context.with(|ctx| {
            ACTIVE.with(|a| a.borrow_mut().push((key, ctx.as_raw())));
            let _guard = ActiveGuard;
            f(ctx)
        });
        self.deadline.store(0, Ordering::Relaxed);
        out
    }

    /// Runs promise jobs until none are left; a job that throws is reported and the rest run.
    fn run_jobs(self: &Arc<Self>) -> Vec<String> {
        self.enter(RUNAWAY_MS, |ctx| {
            let mut errors = Vec::new();
            for _ in 0..MAX_JOB_ERRORS {
                match ctx.drain_jobs() {
                    Ok(()) => break,
                    Err(e) => errors.push(e.to_string()),
                }
            }
            errors
        })
    }

    fn lua(&self) -> mlua::Result<Lua> {
        self.lua
            .try_upgrade()
            .ok_or_else(|| mlua::Error::RuntimeError("the resource has stopped".into()))
    }
}

fn js_error_text(e: CaughtError<'_>) -> String {
    match e {
        CaughtError::Exception(ex) => {
            let msg = ex.message().unwrap_or_default();
            match ex.stack() {
                Some(stack) if !stack.is_empty() => format!("{msg}\n{}", stack.trim_end()),
                _ => msg,
            }
        }
        CaughtError::Value(v) => format!("uncaught {}", js_display(&v)),
        CaughtError::Error(e) => e.to_string(),
    }
}

fn js_display(v: &JsValue<'_>) -> String {
    if let Some(s) = v.as_string() {
        return s.to_string().unwrap_or_default();
    }
    format!("{v:?}")
}

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// The size of a compat vector (`vector2/3/4`), if `t` is one.
fn vector_size(t: &mlua::Table) -> Option<usize> {
    let mt = t.metatable()?;
    let name: Option<String> = mt.raw_get("__name").ok()?;
    match name.as_deref() {
        Some("vector2") => Some(2),
        Some("vector3") => Some(3),
        Some("vector4") => Some(4),
        Some("quat") => Some(4),
        _ => None,
    }
}

fn lua_to_js<'js>(
    shared: &Arc<Shared>,
    ctx: &Ctx<'js>,
    v: &LuaValue,
    depth: usize,
) -> rquickjs::Result<JsValue<'js>> {
    if depth > MAX_DEPTH {
        return Err(rquickjs::Error::new_from_js_message(
            "lua value",
            "js value",
            "value nested too deeply",
        ));
    }
    Ok(match v {
        LuaValue::Nil => JsValue::new_undefined(ctx.clone()),
        LuaValue::Boolean(b) => JsValue::new_bool(ctx.clone(), *b),
        LuaValue::Integer(i) => {
            if let Ok(small) = i32::try_from(*i) {
                JsValue::new_int(ctx.clone(), small)
            } else {
                JsValue::new_float(ctx.clone(), *i as f64)
            }
        }
        LuaValue::Number(n) => JsValue::new_float(ctx.clone(), *n),
        LuaValue::String(s) => {
            rquickjs::String::from_str(ctx.clone(), &s.to_string_lossy())?.into_value()
        }
        LuaValue::Table(t) => {
            if let Some(n) = vector_size(t) {
                let arr = Array::new(ctx.clone())?;
                for (i, key) in ["x", "y", "z", "w"].iter().take(n).enumerate() {
                    let c: f64 = t.get(*key).unwrap_or(0.0);
                    arr.set(i, c)?;
                }
                return Ok(arr.into_value());
            }
            let len = t.raw_len();
            let is_seq = len > 0 && t.clone().pairs::<LuaValue, LuaValue>().count() == len;
            if is_seq {
                let arr = Array::new(ctx.clone())?;
                for i in 1..=len {
                    let item: LuaValue = t.raw_get(i).unwrap_or(LuaValue::Nil);
                    arr.set(i - 1, lua_to_js(shared, ctx, &item, depth + 1)?)?;
                }
                arr.into_value()
            } else {
                let obj = Object::new(ctx.clone())?;
                for (k, item) in t.clone().pairs::<LuaValue, LuaValue>().flatten() {
                    let key = match &k {
                        LuaValue::String(s) => s.to_string_lossy(),
                        LuaValue::Integer(i) => i.to_string(),
                        LuaValue::Number(n) => n.to_string(),
                        LuaValue::Boolean(b) => b.to_string(),
                        _ => continue,
                    };
                    obj.set(key, lua_to_js(shared, ctx, &item, depth + 1)?)?;
                }
                obj.into_value()
            }
        }
        LuaValue::Function(f) => {
            let id = shared.next_ref.fetch_add(1, Ordering::Relaxed) as i64 + 1;
            locked(&shared.lua_refs).insert(id, f.clone());
            let make: Function = ctx.globals().get("__am_lua_fn")?;
            make.call((id,))?
        }
        _ => JsValue::new_undefined(ctx.clone()),
    })
}

fn js_to_lua<'js>(
    shared: &Arc<Shared>,
    lua: &Lua,
    ctx: &Ctx<'js>,
    v: &JsValue<'js>,
    depth: usize,
) -> mlua::Result<LuaValue> {
    if depth > MAX_DEPTH {
        return Err(mlua::Error::RuntimeError("value nested too deeply".into()));
    }
    if v.is_undefined() || v.is_null() {
        return Ok(LuaValue::Nil);
    }
    if let Some(b) = v.as_bool() {
        return Ok(LuaValue::Boolean(b));
    }
    if let Some(i) = v.as_int() {
        return Ok(LuaValue::Integer(i64::from(i)));
    }
    if let Some(n) = v.as_float() {
        // Whole numbers become Lua integers, as FiveM's runtimes pass them.
        if n.fract() == 0.0 && n.abs() < 9.0e15 {
            return Ok(LuaValue::Integer(n as i64));
        }
        return Ok(LuaValue::Number(n));
    }
    if let Some(s) = v.as_string() {
        let text = s
            .to_string()
            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
        return Ok(LuaValue::String(lua.create_string(&text)?));
    }
    if let Some(f) = v.as_function() {
        let lua_ref: Option<i64> = f.get::<_, Option<i64>>("__luaRef").ok().flatten();
        if let Some(r) = lua_ref
            && let Some(func) = locked(&shared.lua_refs).get(&r).cloned()
        {
            return Ok(LuaValue::Function(func));
        }
        let fn_id: Function = ctx
            .globals()
            .get("__am_fn_id")
            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
        let id: i64 = fn_id
            .call((f.clone(),))
            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
        return Ok(LuaValue::Function(js_function_for_lua(shared, lua, id)?));
    }
    if let Some(arr) = v.as_array() {
        let t = lua.create_table_with_capacity(arr.len(), 0)?;
        for (i, item) in arr.iter::<JsValue>().enumerate() {
            let item = item.map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
            t.raw_set(i + 1, js_to_lua(shared, lua, ctx, &item, depth + 1)?)?;
        }
        return Ok(LuaValue::Table(t));
    }
    if let Some(obj) = v.as_object() {
        if v.is_promise() {
            return Ok(LuaValue::Nil);
        }
        let t = lua.create_table()?;
        for entry in obj.props::<String, JsValue>() {
            let (k, item) = entry.map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
            t.raw_set(k, js_to_lua(shared, lua, ctx, &item, depth + 1)?)?;
        }
        return Ok(LuaValue::Table(t));
    }
    Ok(LuaValue::Nil)
}

/// A Lua function that calls JavaScript function `id`.
fn js_function_for_lua(shared: &Arc<Shared>, lua: &Lua, id: i64) -> mlua::Result<mlua::Function> {
    let weak = Arc::downgrade(shared);
    lua.create_function(move |lua, args: MultiValue| {
        let Some(shared) = weak.upgrade() else {
            return Err(mlua::Error::RuntimeError(
                "the resource's JavaScript has stopped".into(),
            ));
        };
        let source: LuaValue = lua.globals().get("source").unwrap_or(LuaValue::Nil);
        let started = Instant::now();
        let result = shared.enter(RUNAWAY_MS, |ctx| -> mlua::Result<LuaValue> {
            let call: Function = ctx
                .globals()
                .get("__am_js_call")
                .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
            let mut js_args = rquickjs::function::Args::new(ctx.clone(), args.len() + 2);
            let push_err = |e: rquickjs::Error| mlua::Error::RuntimeError(e.to_string());
            js_args.push_arg(id).map_err(push_err)?;
            js_args
                .push_arg(lua_to_js(&shared, &ctx, &source, 0).map_err(push_err)?)
                .map_err(push_err)?;
            for a in args.iter() {
                js_args
                    .push_arg(lua_to_js(&shared, &ctx, a, 0).map_err(push_err)?)
                    .map_err(push_err)?;
            }
            let out: rquickjs::Result<JsValue> = call.call_arg(js_args);
            match out.catch(&ctx) {
                Ok(v) => js_to_lua(&shared, lua, &ctx, &v, 0),
                Err(e) => Err(mlua::Error::RuntimeError(format!(
                    "{}: {}",
                    shared.resource,
                    js_error_text(e)
                ))),
            }
        });
        americasm_scripting::profiler::record(
            &shared.resource,
            "javascript",
            started.elapsed().as_micros() as u64,
        );
        result
    })
}

/// What Lua returned, as one JavaScript value: none is `undefined`, more than one an array.
fn results_to_js<'js>(
    shared: &Arc<Shared>,
    ctx: &Ctx<'js>,
    results: MultiValue,
) -> rquickjs::Result<JsValue<'js>> {
    match results.len() {
        0 => Ok(JsValue::new_undefined(ctx.clone())),
        1 => lua_to_js(shared, ctx, &results[0], 0),
        _ => {
            let arr = Array::new(ctx.clone())?;
            for (i, v) in results.iter().enumerate() {
                arr.set(i, lua_to_js(shared, ctx, v, 0)?)?;
            }
            Ok(arr.into_value())
        }
    }
}

/// The Lua function a name from JavaScript stands for: a global, or a path split by `\0`
/// (`exports\0bank\0pay`). A table with `__call` (as `exports`) is called with itself first.
fn callable(lua: &Lua, name: &str) -> Option<(mlua::Function, Option<LuaValue>)> {
    let mut parts = name.split('\0');
    let mut v: LuaValue = lua.globals().get(parts.next()?).ok()?;
    for part in parts {
        let LuaValue::Table(t) = v else { return None };
        v = t.get(part).ok()?;
    }
    match v {
        LuaValue::Function(f) => Some((f, None)),
        LuaValue::Table(t) => {
            let call = t.metatable()?.raw_get::<mlua::Function>("__call").ok()?;
            Some((call, Some(LuaValue::Table(t))))
        }
        _ => None,
    }
}

fn lua_message(e: &mlua::Error) -> String {
    match e {
        mlua::Error::CallbackError { cause, .. } => lua_message(cause),
        mlua::Error::RuntimeError(m) => m.clone(),
        other => other.to_string(),
    }
}

/// Calls Lua function `f` from JavaScript with `args`.
fn call_lua<'js>(
    shared: &Arc<Shared>,
    ctx: &Ctx<'js>,
    f: mlua::Function,
    this: Option<LuaValue>,
    args: &[JsValue<'js>],
) -> rquickjs::Result<JsValue<'js>> {
    let to_js_err = |ctx: &Ctx<'js>, msg: String| -> rquickjs::Error {
        rquickjs::Exception::throw_message(ctx, &msg)
    };
    let lua = shared.lua().map_err(|e| to_js_err(ctx, e.to_string()))?;
    let mut lua_args = Vec::with_capacity(args.len() + 1);
    if let Some(t) = this {
        lua_args.push(t);
    }
    for a in args {
        lua_args
            .push(js_to_lua(shared, &lua, ctx, a, 0).map_err(|e| to_js_err(ctx, lua_message(&e)))?);
    }
    let results = f
        .call::<MultiValue>(MultiValue::from_vec(lua_args))
        .map_err(|e| to_js_err(ctx, lua_message(&e)))?;
    results_to_js(shared, ctx, results)
}

/// The capitalised Lua globals that are functions (the script API), plus `print`.
fn api_names(lua: &Lua) -> Vec<String> {
    const OWN: &[&str] = &[
        "CreateThread",
        "Wait",
        "SetTimeout",
        "Citizen",
        "AddEventHandler",
    ];
    let mut names = Vec::new();
    for (k, v) in lua.globals().pairs::<LuaValue, LuaValue>().flatten() {
        let (LuaValue::String(k), LuaValue::Function(_)) = (k, v) else {
            continue;
        };
        let k = k.to_string_lossy();
        if k.starts_with(|c: char| c.is_ascii_uppercase()) && !OWN.contains(&k.as_str()) {
            names.push(k);
        }
    }
    names.sort();
    names
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

/// What a running resource keeps: dropping it ends the resource's JavaScript.
pub struct JsResource {
    shared: Arc<Shared>,
}

impl Drop for JsResource {
    fn drop(&mut self) {
        // The Lua state is still alive here: let go of its functions now, and of the
        // JavaScript that refers to them.
        locked(&self.shared.lua_refs).clear();
        self.shared.enter(RUNAWAY_MS, |ctx| {
            let g = ctx.globals();
            if let Ok(keys) = g.keys::<String>().collect::<rquickjs::Result<Vec<_>>>() {
                for k in keys {
                    let _ = g.remove(k);
                }
            }
        });
        self.shared.runtime.run_gc();
    }
}

/// Runs client JavaScript files for the Lua runtime (see the crate docs).
#[derive(Default)]
pub struct QuickJsLoader;

impl QuickJsLoader {
    pub fn new() -> Self {
        Self
    }
}

impl ScriptSourceLoader for QuickJsLoader {
    fn load_sources(
        &self,
        resource: &str,
        lua: &Lua,
        sources: &[(String, String)],
    ) -> Result<Box<dyn std::any::Any + Send>, String> {
        start(resource, lua, sources).map(|r| Box::new(r) as Box<dyn std::any::Any + Send>)
    }
}

/// Starts `resource`'s JavaScript over `lua` and runs `sources` (path, text) in order.
pub fn start(
    resource: &str,
    lua: &Lua,
    sources: &[(String, String)],
) -> Result<JsResource, String> {
    let runtime = Runtime::new().map_err(|e| format!("JavaScript runtime: {e}"))?;
    runtime.set_memory_limit(MEMORY_LIMIT);
    runtime.set_max_stack_size(STACK_LIMIT);
    let deadline = Arc::new(AtomicU64::new(0));
    {
        let deadline = deadline.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            let d = deadline.load(Ordering::Relaxed);
            d != 0 && clock_ms() > d
        })));
    }
    let context = Context::full(&runtime).map_err(|e| format!("JavaScript context: {e}"))?;
    let shared = Arc::new(Shared {
        resource: resource.to_owned(),
        context,
        runtime,
        lua: lua.weak(),
        lua_refs: Mutex::new(HashMap::new()),
        next_ref: AtomicU64::new(0),
        deadline,
    });

    let names = api_names(lua);
    let setup = shared.enter(LOAD_RUNAWAY_MS, |ctx| {
        install(&shared, ctx, resource, &names, sources)
    });
    setup?;
    for e in shared.run_jobs() {
        report(&shared, lua, &e);
    }

    // Every Lua tick moves JavaScript's clock, runs its timers and `setTick` handlers, then
    // its promise jobs.
    let weak = Arc::downgrade(&shared);
    let tick = lua
        .create_function(move |lua, dt: Option<f64>| {
            let Some(shared) = weak.upgrade() else {
                return Ok(());
            };
            let failed = shared.enter(RUNAWAY_MS, |ctx| -> Option<String> {
                let tick: Function = ctx.globals().get("__am_tick").ok()?;
                let out: rquickjs::Result<()> = tick.call((dt.unwrap_or(0.0),));
                out.catch(&ctx).err().map(js_error_text)
            });
            if let Some(e) = failed {
                report(&shared, lua, &e);
            }
            for e in shared.run_jobs() {
                report(&shared, lua, &e);
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    let on_tick: mlua::Function = lua
        .globals()
        .get("OnTick")
        .map_err(|_| "OnTick is missing from the Lua API".to_owned())?;
    on_tick.call::<()>(tick).map_err(|e| e.to_string())?;
    Ok(JsResource { shared })
}

/// Puts the host functions and the bootstrap into a new context, then runs the scripts.
fn install<'js>(
    shared: &Arc<Shared>,
    ctx: Ctx<'js>,
    resource: &str,
    names: &[String],
    sources: &[(String, String)],
) -> Result<(), String> {
    let g = ctx.globals();
    let err = |e: rquickjs::Error| e.to_string();
    let weak = Arc::downgrade(shared);
    let call = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>,
              name: String,
              args: Rest<JsValue<'js>>|
              -> rquickjs::Result<JsValue<'js>> {
            let Some(shared) = weak.upgrade() else {
                return Ok(JsValue::new_undefined(ctx));
            };
            let lua = shared
                .lua()
                .map_err(|e| rquickjs::Exception::throw_message(&ctx, &e.to_string()))?;
            let (f, this) = callable(&lua, &name).ok_or_else(|| {
                rquickjs::Exception::throw_message(
                    &ctx,
                    &format!("{} is not a function here", name.replace('\0', ".")),
                )
            })?;
            call_lua(&shared, &ctx, f, this, &args.0)
        },
    )
    .map_err(err)?;
    g.set("__am_call", call).map_err(err)?;
    let weak = Arc::downgrade(shared);
    let call_ref = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, r: i64, args: Rest<JsValue<'js>>| -> rquickjs::Result<JsValue<'js>> {
            let Some(shared) = weak.upgrade() else {
                return Ok(JsValue::new_undefined(ctx));
            };
            let f = locked(&shared.lua_refs).get(&r).cloned().ok_or_else(|| {
                rquickjs::Exception::throw_message(&ctx, "that Lua function is gone")
            })?;
            call_lua(&shared, &ctx, f, None, &args.0)
        },
    )
    .map_err(err)?;
    g.set("__am_call_ref", call_ref).map_err(err)?;
    g.set("__am_names", names.to_vec()).map_err(err)?;
    let boot: rquickjs::Result<()> = ctx.eval_with_options(
        BOOTSTRAP,
        script_options("@americasm/js-bootstrap.js".to_owned()),
    );
    boot.catch(&ctx).map_err(js_error_text)?;
    for (rel, text) in sources {
        let ran: rquickjs::Result<()> =
            ctx.eval_with_options(text.as_str(), script_options(format!("@{resource}/{rel}")));
        ran.catch(&ctx)
            .map_err(|e| format!("{resource}/{rel}: {}", js_error_text(e)))?;
    }
    Ok(())
}

/// A classic (non-module, sloppy-mode) script, as FiveM loads client `.js` files.
fn script_options(filename: String) -> EvalOptions {
    let mut o = EvalOptions::default();
    o.global = true;
    o.strict = false;
    o.filename = Some(filename);
    o
}

fn report(shared: &Shared, lua: &Lua, text: &str) {
    if let Ok(print) = lua.globals().get::<mlua::Function>("print") {
        let _ = print.call::<()>(format!("SCRIPT ERROR: @{}: {text}", shared.resource));
    }
}
