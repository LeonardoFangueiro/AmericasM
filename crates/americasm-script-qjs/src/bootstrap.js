// AmericasM client JavaScript host (QuickJS). Gives a resource's client .js files FiveM's
// client JavaScript API over the resource's Lua state: every capitalised Lua function (natives,
// events, exports, NUI, commands) is a JavaScript function of the same name. Runs once per
// resource before its scripts; its own names stay inside this function.
(function (g, call, callRef, names) {
'use strict';

// ---- values the Rust side turns into Lua and back ----
const fns = new Map();
const fnIds = new WeakMap();
let nextFn = 1;
// A JavaScript function handed to Lua gets a number; Lua calls it through __am_js_call.
g.__am_fn_id = (f) => {
  let id = fnIds.get(f);
  if (id === undefined) {
    id = nextFn++;
    fnIds.set(f, id);
    fns.set(id, f);
  }
  return id;
};
// A Lua function handed to JavaScript.
g.__am_lua_fn = (ref) => {
  const f = (...args) => callRef(ref, ...args);
  f.__luaRef = ref;
  return f;
};

function errorText(e) {
  if (e && e.stack) return `${e.name || 'Error'}: ${e.message}\n${e.stack}`;
  return String(e);
}
function report(e) {
  call('print', 'SCRIPT ERROR: ' + errorText(e));
}

// Lua calls a JavaScript function: `source` is the event's sender, as in FiveM.
g.__am_js_call = (id, src, ...args) => {
  const f = fns.get(id);
  if (!f) throw new Error('that JavaScript function is gone');
  const before = g.source;
  g.source = src;
  try {
    const r = f(...args);
    if (r && typeof r.then === 'function') {
      r.then(undefined, report);
      return undefined;
    }
    return r;
  } finally {
    g.source = before;
  }
};

// ---- the script API ----
for (const name of names) {
  if (!(name in g)) g[name] = (...args) => call(name, ...args);
}

const fmt = (args) => args.map((a) => {
  if (typeof a === 'string') return a;
  if (a instanceof Error) return errorText(a);
  try { return JSON.stringify(a); } catch (_) { return String(a); }
}).join(' ');
g.console = {
  log: (...a) => call('print', fmt(a)),
  info: (...a) => call('print', fmt(a)),
  debug: (...a) => call('print', fmt(a)),
  trace: (...a) => call('print', fmt(a)),
  warn: (...a) => call('print', '[warn] ' + fmt(a)),
  error: (...a) => call('print', '[error] ' + fmt(a)),
};

g.source = undefined;
g.on = g.addEventListener = g.AddEventHandler = (name, fn) => call('AddEventHandler', name, fn);
g.onNet = g.addNetEventListener = (name, fn) => {
  call('RegisterNetEvent', name);
  return call('AddEventHandler', name, fn);
};
g.RegisterNetEvent = (name, fn) => (fn ? g.onNet(name, fn) : call('RegisterNetEvent', name));
g.emit = g.TriggerEvent = (name, ...args) => call('TriggerEvent', name, ...args);
g.emitNet = g.TriggerServerEvent = (name, ...args) => call('TriggerServerEvent', name, ...args);
// Lua keeps its own handler objects, so a JavaScript handler cannot be found again to remove
// it; handlers stay until the resource stops, which also removes them.
g.removeEventListener = g.RemoveEventHandler = () => {};

// ---- timers, ticks and promises; time moves with the game frames ----
let now = 0;
const timers = new Map();
let nextTimer = 1;
function addTimer(fn, ms, repeat, args) {
  if (typeof fn !== 'function') throw new TypeError('callback must be a function');
  const id = nextTimer++;
  const delay = Math.max(0, Number(ms) || 0);
  timers.set(id, { fn, at: now + delay, every: repeat ? Math.max(1, delay) : 0, args });
  return id;
}
g.setTimeout = (fn, ms, ...args) => addTimer(fn, ms, false, args);
g.setInterval = (fn, ms, ...args) => addTimer(fn, ms, true, args);
g.setImmediate = (fn, ...args) => addTimer(fn, 0, false, args);
g.clearTimeout = g.clearInterval = g.clearImmediate = (id) => { timers.delete(id); };
g.queueMicrotask = (fn) => { Promise.resolve().then(fn); };
g.Wait = g.Delay = (ms) => new Promise((resolve) => addTimer(resolve, ms, false, []));

const ticks = new Map();
let nextTick = 1;
g.setTick = (fn) => {
  const id = nextTick++;
  ticks.set(id, { fn, busy: false });
  return id;
};
g.clearTick = (id) => { ticks.delete(id); };
g.GetGameTimer = g.GetGameTimer || (() => Math.floor(now));

g.Citizen = {
  trace: (s) => call('print', String(s).replace(/\n$/, '')),
  wait: g.Wait,
  setTick: g.setTick,
  clearTick: g.clearTick,
  createThread: (fn) => g.setImmediate(fn),
};

// exports('name', fn) registers; exports.res.name(...) calls another resource.
function resourceExports(resource) {
  return new Proxy({}, {
    get: (_, name) => (typeof name === 'string'
      ? (...args) => call(`exports\0${resource}\0${name}`, ...args)
      : undefined),
  });
}
g.exports = new Proxy((name, fn) => call('exports', name, fn), {
  get: (target, resource) => (typeof resource === 'string' ? resourceExports(resource) : target[resource]),
});

// Called by the Lua tick every frame with the milliseconds since the last one.
g.__am_tick = (dt) => {
  now += Number(dt) || 0;
  const due = [];
  for (const [id, t] of timers) if (t.at <= now) due.push([id, t]);
  due.sort((a, b) => a[1].at - b[1].at || a[0] - b[0]);
  for (const [id, t] of due) {
    if (!timers.has(id)) continue;
    if (t.every) t.at = now + t.every; else timers.delete(id);
    try { t.fn(...t.args); } catch (e) { report(e); }
  }
  for (const t of ticks.values()) {
    if (t.busy) continue;
    try {
      const r = t.fn();
      if (r && typeof r.then === 'function') {
        t.busy = true;
        r.then(() => { t.busy = false; }, (e) => { t.busy = false; report(e); });
      }
    } catch (e) {
      report(e);
    }
  }
};
g.__am_report = report;
})(globalThis, globalThis.__am_call, globalThis.__am_call_ref, globalThis.__am_names);
