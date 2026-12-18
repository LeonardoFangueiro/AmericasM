-- AmericasM V2 Standard Framework Primitives (`@americasm-lib/init.lua`).
-- Imported statically via `[imports] shared = ["@americasm-lib/init.lua"]` into
-- each resource's isolated Lua 5.4 VM so closures (`onEnter`, `onSelect`, callbacks)
-- execute natively with zero cross-VM overhead and automatic ownership attribution.

if type(lib) == "table" and lib.__americasm_v2 == true then
    return lib
end

local floor = math.floor
local sqrt = math.sqrt
local cos = math.cos
local sin = math.sin
local rad = math.rad
local abs = math.abs
local min = math.min
local max = math.max

lib = {
    __americasm_v2 = true,
    version = "2.0.0",
    resource = (type(GetCurrentResourceName) == "function" and GetCurrentResourceName()) or "unknown",
}

-- ============================================================================
-- lib.math
-- ============================================================================
lib.math = {}

function lib.math.vec3(x, y, z)
    return { x = tonumber(x) or 0.0, y = tonumber(y) or 0.0, z = tonumber(z) or 0.0 }
end

function lib.math.clamp(val, minVal, maxVal)
    local n = tonumber(val) or minVal
    if n < minVal then
        return minVal
    end
    if n > maxVal then
        return maxVal
    end
    return n
end

function lib.math.round(val, decimals)
    local n = tonumber(val) or 0.0
    local mult = 10 ^ (tonumber(decimals) or 0)
    return floor(n * mult + 0.5) / mult
end

function lib.math.lerp(a, b, t)
    local fa = tonumber(a) or 0.0
    local fb = tonumber(b) or 0.0
    local ft = lib.math.clamp(t or 0.0, 0.0, 1.0)
    return fa + (fb - fa) * ft
end

local function extractXYZ(a, b, c)
    if type(a) == "table" then
        return tonumber(a.x or a[1]) or 0.0,
            tonumber(a.y or a[2]) or 0.0,
            tonumber(a.z or a[3]) or 0.0
    end
    return tonumber(a) or 0.0, tonumber(b) or 0.0, tonumber(c) or 0.0
end

function lib.math.dist2d(ax, ay, bx, by)
    if type(ax) == "table" and type(ay) == "table" then
        local x1, y1 = extractXYZ(ax)
        local x2, y2 = extractXYZ(ay)
        local dx = x1 - x2
        local dy = y1 - y2
        return sqrt(dx * dx + dy * dy)
    end
    local dx = (tonumber(ax) or 0.0) - (tonumber(bx) or 0.0)
    local dy = (tonumber(ay) or 0.0) - (tonumber(by) or 0.0)
    return sqrt(dx * dx + dy * dy)
end

-- Supports:
--   dist3d(ax, ay, az, bx, by, bz)
--   dist3d(ax, ay, az, vecB)
--   dist3d(vecA, vecB)
function lib.math.dist3d(a, b, c, d, e, f)
    local x1, y1, z1, x2, y2, z2
    if type(a) == "table" then
        x1, y1, z1 = extractXYZ(a)
        if type(b) == "table" then
            x2, y2, z2 = extractXYZ(b)
        else
            x2, y2, z2 = tonumber(b) or 0.0, tonumber(c) or 0.0, tonumber(d) or 0.0
        end
    else
        x1, y1, z1 = tonumber(a) or 0.0, tonumber(b) or 0.0, tonumber(c) or 0.0
        if type(d) == "table" then
            x2, y2, z2 = extractXYZ(d)
        else
            x2, y2, z2 = tonumber(d) or 0.0, tonumber(e) or 0.0, tonumber(f) or 0.0
        end
    end
    local dx = x1 - x2
    local dy = y1 - y2
    local dz = z1 - z2
    return sqrt(dx * dx + dy * dy + dz * dz)
end

-- ============================================================================
-- lib.table
-- ============================================================================
lib.table = {}

function lib.table.deepClone(tbl, seen)
    if type(tbl) ~= "table" then
        return tbl
    end
    seen = seen or {}
    if seen[tbl] then
        return seen[tbl]
    end
    local copy = {}
    seen[tbl] = copy
    for k, v in pairs(tbl) do
        copy[lib.table.deepClone(k, seen)] = lib.table.deepClone(v, seen)
    end
    return copy
end

function lib.table.merge(dst, src)
    local out = type(dst) == "table" and dst or {}
    if type(src) ~= "table" then
        return out
    end
    for k, v in pairs(src) do
        if type(v) == "table" and type(out[k]) == "table" then
            lib.table.merge(out[k], v)
        else
            out[k] = lib.table.deepClone(v)
        end
    end
    return out
end

function lib.table.contains(tbl, value)
    if type(tbl) ~= "table" then
        return false
    end
    for _, v in pairs(tbl) do
        if v == value then
            return true
        end
    end
    return false
end

function lib.table.keys(tbl)
    local out = {}
    if type(tbl) ~= "table" then
        return out
    end
    for k in pairs(tbl) do
        out[#out + 1] = k
    end
    return out
end

function lib.table.count(tbl)
    if type(tbl) ~= "table" then
        return 0
    end
    local n = 0
    for _ in pairs(tbl) do
        n = n + 1
    end
    return n
end

function lib.table.isEmpty(tbl)
    if type(tbl) ~= "table" then
        return true
    end
    return next(tbl) == nil
end

function lib.table.filter(tbl, pred)
    local out = {}
    if type(tbl) ~= "table" or type(pred) ~= "function" then
        return out
    end
    for i = 1, #tbl do
        if pred(tbl[i], i) then
            out[#out + 1] = tbl[i]
        end
    end
    return out
end

function lib.table.map(tbl, fn)
    local out = {}
    if type(tbl) ~= "table" or type(fn) ~= "function" then
        return out
    end
    for i = 1, #tbl do
        out[i] = fn(tbl[i], i)
    end
    return out
end

-- ============================================================================
-- lib.cache
-- ============================================================================
local cacheStore = {
    resource = lib.resource,
}
local cacheListeners = {}
local nextCacheListenerId = 1

lib.cache = {}

function lib.cache.get(key)
    return cacheStore[key]
end

function lib.cache.set(key, value)
    local old = cacheStore[key]
    if old == value then
        return false
    end
    cacheStore[key] = value
    local listeners = cacheListeners[key]
    if listeners then
        for _, fn in pairs(listeners) do
            pcall(fn, value, old)
        end
    end
    return true
end

function lib.cache.onChange(key, fn)
    if type(fn) ~= "function" then
        return 0
    end
    local id = nextCacheListenerId
    nextCacheListenerId = nextCacheListenerId + 1
    cacheListeners[key] = cacheListeners[key] or {}
    cacheListeners[key][id] = fn
    return id
end

function lib.cache.removeListener(key, id)
    local listeners = cacheListeners[key]
    if listeners and listeners[id] then
        listeners[id] = nil
        return true
    end
    return false
end

-- ============================================================================
-- lib.callback (Native Async Coroutine RPC)
-- ============================================================================
lib.callback = {}

local CALLBACK_BUSY_RETRY_MIN_MS = 250
local CALLBACK_BUSY_RETRY_MAX_MS = 400

local function callbackBusyRetryDelayMs()
    return math.random(CALLBACK_BUSY_RETRY_MIN_MS, CALLBACK_BUSY_RETRY_MAX_MS)
end

function lib.callback.register(name, handler)
    if type(RegisterServerCallback) ~= "function" then
        error("lib.callback.register can only be called on the server", 2)
    end
    return RegisterServerCallback(name, handler)
end

function lib.callback.trigger(name, cb, ...)
    if type(TriggerServerCallback) ~= "function" then
        error("lib.callback.trigger can only be called on the client", 2)
    end
    if type(cb) ~= "function" or type(SetTimeout) ~= "function" then
        return TriggerServerCallback(name, cb, ...)
    end
    local args = table.pack(...)
    local retried = false
    local function onReply(ok, res)
        if not ok and res == "busy" then
            if not retried then
                retried = true
                SetTimeout(callbackBusyRetryDelayMs(), function()
                    local sent = pcall(TriggerServerCallback, name, onReply, table.unpack(args, 1, args.n))
                    if not sent then
                        cb(false, "server busy")
                    end
                end)
                return
            end
            cb(false, "server busy")
            return
        end
        cb(ok, res)
    end
    return TriggerServerCallback(name, onReply, ...)
end

function lib.callback.awaitWithTimeout(name, timeoutMs, ...)
    if type(AwaitServerCallback) ~= "function" then
        error("lib.callback.await can only be called on the client", 2)
    end
    local timeout = timeoutMs or 10000
    local ok, res = AwaitServerCallback(name, timeout, ...)
    if not ok and res == "busy" then
        if type(Wait) == "function" then
            Wait(callbackBusyRetryDelayMs())
        end
        ok, res = AwaitServerCallback(name, timeout, ...)
        if not ok and res == "busy" then
            return nil, "server busy"
        end
    end
    if not ok then
        return nil, res
    end
    return res, true
end

function lib.callback.await(name, ...)
    return lib.callback.awaitWithTimeout(name, 10000, ...)
end

-- ============================================================================
-- lib.isAllowed / lib.throttle (server-side guards for network handlers)
-- ============================================================================

-- Asks americasm-permissions first. `exports[...]` always returns a proxy, so availability is
-- probed by the call itself: only when that call fails (resource stopped or erroring) does the
-- check fall back to the engine's native ACE. Fails closed.
function lib.isAllowed(playerId, perm)
    local pid = tonumber(playerId)
    if pid == nil or pid ~= pid or pid < 1 or floor(pid) ~= pid or type(perm) ~= "string" or perm == "" then
        return false
    end
    -- Native AceEngine explicit `deny` ALWAYS overrides Lua-side group grants (`SEC-MED-05`).
    if type(IsPlayerAceDenied) == "function" then
        local okDeny, denied = pcall(IsPlayerAceDenied, pid, perm)
        if okDeny and denied == true then
            return false
        end
    end
    local ok, allowed = pcall(function()
        return exports["americasm-permissions"]:IsAllowed(pid, perm)
    end)
    if ok then
        return allowed == true
    end
    if type(IsPlayerAceAllowed) == "function" then
        local okAce, aceAllowed = pcall(IsPlayerAceAllowed, pid, perm)
        return okAce and aceAllowed == true
    end
    return false
end

-- Per-player token bucket for handlers that write to the DB or broadcast to every client.
-- Allows `burst` calls at once, refilled at `perSec` per second. Returns true if the call may
-- proceed. The console (playerId <= 0) is never throttled.
local throttleBuckets = {}
local throttleEntries = 0
local MAX_THROTTLE_ENTRIES = 4096

function lib.throttle(name, playerId, burst, perSec)
    local pid = tonumber(playerId)
    if pid == nil or pid ~= pid or pid <= 0 or type(os) ~= "table" or type(os.clock) ~= "function" then
        return true
    end
    local cap = max(1, tonumber(burst) or 5)
    local rate = max(0, tonumber(perSec) or 1)
    local key = tostring(name) .. ":" .. tostring(floor(pid))
    local now = os.clock()
    local b = throttleBuckets[key]
    if b == nil then
        if throttleEntries >= MAX_THROTTLE_ENTRIES then
            throttleBuckets = {}
            throttleEntries = 0
        end
        b = { tokens = cap, at = now }
        throttleBuckets[key] = b
        throttleEntries = throttleEntries + 1
    else
        b.tokens = min(cap, b.tokens + (now - b.at) * rate)
        b.at = now
    end
    if b.tokens < 1 then
        return false
    end
    b.tokens = b.tokens - 1
    return true
end

-- ============================================================================
-- Shared NUI Bridge Helpers (routes through americasm-lib shared NUI frame)
-- ============================================================================
local isClientSide = (type(SendNUIMessage) == "function")
    or (type(TriggerServerCallback) == "function")
    or (type(ShowNotification) == "function")

local function sendLibNui(action, data)
    if not isClientSide then
        return false
    end
    if lib.resource == "americasm-lib" and type(SendNUIMessage) == "function" then
        local ok = pcall(SendNUIMessage, { action = action, data = data })
        return ok
    end
    if type(TriggerEvent) == "function" then
        TriggerEvent("americasm:lib:nui:send", action, data)
        return true
    end
    if type(SendNUIMessage) == "function" then
        local ok = pcall(SendNUIMessage, { action = action, data = data })
        return ok
    end
    return false
end

local function setLibNuiFocus(hasFocus, hasCursor, keepInput)
    if not isClientSide then
        return false
    end
    if lib.resource == "americasm-lib" and type(SetNuiFocus) == "function" then
        pcall(SetNuiFocus, hasFocus == true, hasCursor == true)
        if keepInput ~= nil and type(SetNuiFocusKeepInput) == "function" then
            pcall(SetNuiFocusKeepInput, keepInput == true)
        end
        return true
    end
    if type(TriggerEvent) == "function" then
        TriggerEvent("americasm:lib:nui:focus", hasFocus == true, hasCursor == true, keepInput == true)
        return true
    end
    return false
end

-- ============================================================================
-- lib.notify & lib.showTextUI
-- ============================================================================
local textUiOpen = false
local textUiCurrent = nil

function lib.notify(msgOrOpts, targetOrNil)
    local title = ""
    local desc = ""
    local kind = "info"
    local duration = 4000
    if type(msgOrOpts) == "table" then
        title = msgOrOpts.title and tostring(msgOrOpts.title) or ""
        desc = msgOrOpts.description and tostring(msgOrOpts.description) or ""
        kind = tostring(msgOrOpts.type or "info")
        duration = tonumber(msgOrOpts.duration) or 4000
    else
        desc = tostring(msgOrOpts or "")
    end
    local text = ""
    if title ~= "" and desc ~= "" then
        text = title .. ": " .. desc
    elseif title ~= "" then
        text = title
    else
        text = desc
    end
    if text == "" then
        return false
    end
    if type(TriggerClientEvent) == "function" and type(RegisterServerCallback) == "function" then
        TriggerClientEvent("cta:lib:notify", tonumber(targetOrNil) or -1, text)
        return true
    end
    sendLibNui("notify", {
        title = title ~= "" and title or nil,
        description = desc ~= "" and desc or title,
        type = kind,
        duration = duration,
    })
    if type(ShowNotification) == "function" then
        ShowNotification(text)
    end
    return true
end

function lib.showTextUI(text, opts)
    local msg = tostring(text or "")
    if msg == "" then
        return false
    end
    opts = type(opts) == "table" and opts or {}
    textUiOpen = true
    textUiCurrent = msg
    sendLibNui("showTextUI", {
        text = msg,
        key = opts.key and tostring(opts.key) or nil,
    })
    if type(ShowHelpText) == "function" then
        ShowHelpText(msg)
    end
    return true
end

function lib.hideTextUI()
    textUiOpen = false
    textUiCurrent = nil
    sendLibNui("hideTextUI", {})
    return true
end

function lib.isTextUIOpen()
    return textUiOpen, textUiCurrent
end

-- ============================================================================
-- lib.registerContext / lib.showContext / lib.hideContext (Flat Industrial NUI)
-- ============================================================================
local registeredContexts = {}
local openContextId = nil

function lib.registerContext(ctx)
    if type(ctx) ~= "table" or type(ctx.id) ~= "string" or ctx.id == "" then
        error("lib.registerContext requires a table with a non-empty string 'id'", 2)
    end
    registeredContexts[ctx.id] = {
        id = ctx.id,
        title = tostring(ctx.title or ctx.id),
        menu = ctx.menu and tostring(ctx.menu) or nil,
        onExit = ctx.onExit,
        options = type(ctx.options) == "table" and ctx.options or {},
    }
    return true
end

function lib.showContext(id)
    local ctx = registeredContexts[tostring(id or "")]
    if not ctx then
        return false
    end
    openContextId = ctx.id
    local wireOptions = {}
    for i = 1, #ctx.options do
        local opt = ctx.options[i]
        if type(opt) == "table" then
            wireOptions[i] = {
                title = tostring(opt.title or ("Option " .. tostring(i))),
                description = opt.description and tostring(opt.description) or nil,
                disabled = opt.disabled == true,
                arrow = opt.arrow == true,
                menu = opt.menu and tostring(opt.menu) or nil,
            }
        end
    end
    setLibNuiFocus(true, true, false)
    sendLibNui("showContext", {
        id = ctx.id,
        caller = lib.resource,
        title = ctx.title,
        menu = ctx.menu,
        options = wireOptions,
    })
    return true
end

function lib.hideContext(invokeExit)
    local prevId = openContextId
    openContextId = nil
    setLibNuiFocus(false, false, false)
    sendLibNui("hideContext", {})
    if invokeExit == true and prevId and registeredContexts[prevId] then
        local onExit = registeredContexts[prevId].onExit
        if type(onExit) == "function" then
            pcall(onExit)
        end
    end
    return true
end

function lib.getOpenContextMenu()
    return openContextId
end

-- ============================================================================
-- lib.progressBar / lib.cancelProgress (Flat Industrial NUI)
-- ============================================================================
local nextUiOpId = 1
local activeProgress = nil

function lib.progressBar(opts)
    opts = type(opts) == "table" and opts or {}
    local duration = max(100, floor(tonumber(opts.duration) or 2000))
    local label = tostring(opts.label or "Working...")
    local canCancel = opts.canCancel == true
    local id = nextUiOpId
    nextUiOpId = nextUiOpId + 1
    activeProgress = {
        id = id,
        label = label,
        duration = duration,
        canCancel = canCancel,
        onComplete = opts.onComplete or opts.cb,
    }
    sendLibNui("progressStart", {
        id = id,
        caller = lib.resource,
        label = label,
        duration = duration,
        canCancel = canCancel,
    })
    return id
end

function lib.progressActive()
    return activeProgress ~= nil
end

function lib.cancelProgress()
    if not activeProgress then
        return false
    end
    local prev = activeProgress
    activeProgress = nil
    sendLibNui("progressCancel", { id = prev.id })
    if type(prev.onComplete) == "function" then
        pcall(prev.onComplete, false)
    end
    return true
end

-- ============================================================================
-- lib.skillCheck / lib.cancelSkillCheck (Flat Industrial NUI)
-- ============================================================================
local activeSkillCheck = nil

local SKILL_PRESETS = {
    easy = { areaSize = 26, speed = 55 },
    medium = { areaSize = 18, speed = 78 },
    hard = { areaSize = 12, speed = 108 },
}

local function normalizeSkillRounds(difficulty)
    local list = type(difficulty) == "table" and difficulty or { difficulty or "medium" }
    local out = {}
    for i = 1, #list do
        local entry = list[i]
        if type(entry) == "string" then
            local p = SKILL_PRESETS[entry:lower()] or SKILL_PRESETS.medium
            out[i] = { areaSize = p.areaSize, speed = p.speed }
        elseif type(entry) == "table" then
            out[i] = {
                areaSize = tonumber(entry.areaSize) or 18,
                speed = tonumber(entry.speed) or 75,
            }
        else
            out[i] = { areaSize = 18, speed = 75 }
        end
    end
    if #out == 0 then
        out[1] = { areaSize = 18, speed = 75 }
    end
    return out
end

function lib.skillCheck(difficulty, inputs, cb)
    if type(inputs) == "function" and cb == nil then
        cb = inputs
        inputs = { "E" }
    end
    local keyList = type(inputs) == "table" and inputs or { "E" }
    local id = nextUiOpId
    nextUiOpId = nextUiOpId + 1
    activeSkillCheck = {
        id = id,
        cb = cb,
    }
    setLibNuiFocus(true, false, true)
    sendLibNui("skillCheckStart", {
        id = id,
        caller = lib.resource,
        rounds = normalizeSkillRounds(difficulty),
        inputs = keyList,
    })
    return id
end

function lib.skillCheckActive()
    return activeSkillCheck ~= nil
end

function lib.cancelSkillCheck()
    if not activeSkillCheck then
        return false
    end
    local prev = activeSkillCheck
    activeSkillCheck = nil
    setLibNuiFocus(false, false, false)
    sendLibNui("skillCheckCancel", { id = prev.id })
    if type(prev.cb) == "function" then
        pcall(prev.cb, false)
    end
    return true
end

-- ============================================================================
-- lib.inputDialog / lib.closeInputDialog (Flat Industrial NUI)
-- ============================================================================
local activeInputDialog = nil

function lib.inputDialog(heading, rows, optsOrCb)
    local opts = type(optsOrCb) == "table" and optsOrCb or {}
    local cb = type(optsOrCb) == "function" and optsOrCb or opts.onSubmit or opts.cb
    local id = nextUiOpId
    nextUiOpId = nextUiOpId + 1
    activeInputDialog = {
        id = id,
        cb = cb,
    }
    setLibNuiFocus(true, true, false)
    sendLibNui("openInputDialog", {
        id = id,
        caller = lib.resource,
        heading = tostring(heading or "Input"),
        rows = type(rows) == "table" and rows or {},
    })
    return id
end

function lib.closeInputDialog()
    if not activeInputDialog then
        return false
    end
    local prev = activeInputDialog
    activeInputDialog = nil
    setLibNuiFocus(false, false, false)
    sendLibNui("closeInputDialog", { id = prev.id })
    if type(prev.cb) == "function" then
        pcall(prev.cb, nil)
    end
    return true
end

-- `lib.alertDialog({ header, content, cancel?, labels? = { confirm, cancel } }, cb?)`: a modal
-- message with Confirm (and Cancel when `cancel = true`); `cb("confirm" | "cancel")`.
local activeAlert = nil

function lib.alertDialog(data, cb)
    data = type(data) == "table" and data or {}
    if activeAlert then
        lib.closeAlertDialog()
    end
    local id = nextUiOpId
    nextUiOpId = nextUiOpId + 1
    activeAlert = { id = id, cb = cb or data.onResult }
    setLibNuiFocus(true, true, false)
    local labels = type(data.labels) == "table" and data.labels or {}
    sendLibNui("openAlert", {
        id = id,
        caller = lib.resource,
        header = tostring(data.header or "Alert"),
        content = tostring(data.content or ""),
        cancel = data.cancel == true,
        labels = {
            confirm = labels.confirm and tostring(labels.confirm) or nil,
            cancel = labels.cancel and tostring(labels.cancel) or nil,
        },
    })
    return id
end

-- Closes the open alert dialog; its callback gets "cancel".
function lib.closeAlertDialog()
    if not activeAlert then
        return false
    end
    local prev = activeAlert
    activeAlert = nil
    setLibNuiFocus(false, false, false)
    sendLibNui("closeAlert", { id = prev.id })
    if type(prev.cb) == "function" then
        pcall(prev.cb, "cancel")
    end
    return true
end

-- Radial menus: `lib.registerRadial({ id, items = { { label, onSelect?, menu?, event?,
-- serverEvent?, args? }, ... } })`, then `lib.showRadial(id)`. An item with `menu` opens that
-- radial (with Back); at most 12 items are shown.
local registeredRadials = {}
local openRadialId = nil
local radialHistory = {}

function lib.registerRadial(data)
    if type(data) ~= "table" or type(data.id) ~= "string" or data.id == "" then
        return false
    end
    registeredRadials[data.id] = {
        id = data.id,
        items = type(data.items) == "table" and data.items or {},
        onClose = data.onClose,
    }
    return true
end

local function radialPayload(menu, back)
    local items = {}
    for i, item in ipairs(menu.items) do
        if i > 12 then
            break
        end
        items[i] = { label = tostring(item.label or ("Option " .. i)), menu = item.menu ~= nil }
    end
    return { id = menu.id, caller = lib.resource, items = items, back = back }
end

function lib.showRadial(id, fromMenu)
    local menu = registeredRadials[tostring(id or "")]
    if not menu then
        return false
    end
    if fromMenu then
        radialHistory[#radialHistory + 1] = fromMenu
    else
        radialHistory = {}
    end
    openRadialId = menu.id
    setLibNuiFocus(true, true, false)
    sendLibNui("showRadial", radialPayload(menu, #radialHistory > 0))
    return true
end

function lib.hideRadial()
    if not openRadialId then
        return false
    end
    local menu = registeredRadials[openRadialId]
    openRadialId = nil
    radialHistory = {}
    setLibNuiFocus(false, false, false)
    sendLibNui("hideRadial", {})
    if menu and type(menu.onClose) == "function" then
        pcall(menu.onClose)
    end
    return true
end

function lib.getOpenRadial()
    return openRadialId
end

-- Applies a radial reply (`radialSelect` / `radialClose`) from the NUI page.
local function handleRadialReply(kind, payload)
    local menu = registeredRadials[tostring(payload.id or "")]
    if not menu or openRadialId ~= menu.id then
        return
    end
    if kind == "radialClose" then
        local back = table.remove(radialHistory)
        if back and registeredRadials[back] then
            openRadialId = back
            setLibNuiFocus(true, true, false)
            sendLibNui("showRadial", radialPayload(registeredRadials[back], #radialHistory > 0))
            return
        end
        openRadialId = nil
        radialHistory = {}
        if type(menu.onClose) == "function" then
            pcall(menu.onClose)
        end
        return
    end
    local item = menu.items[tonumber(payload.index) or 0]
    if not item then
        return
    end
    if item.menu and registeredRadials[item.menu] then
        lib.showRadial(item.menu, menu.id)
        return
    end
    openRadialId = nil
    radialHistory = {}
    if type(item.onSelect) == "function" then
        pcall(item.onSelect, item.args)
    elseif type(item.event) == "string" and item.event ~= "" and type(TriggerEvent) == "function" then
        TriggerEvent(item.event, item.args)
    elseif type(item.serverEvent) == "string" and item.serverEvent ~= "" and type(TriggerServerEvent) == "function" then
        TriggerServerEvent(item.serverEvent, item.args)
    end
end
lib._handleRadialReply = handleRadialReply

if isClientSide and type(AddEventHandler) == "function" then
    local function handleLibNuiReply(kind, payload)
        if type(payload) ~= "table" or payload.caller ~= lib.resource then
            return
        end
        if kind == "contextSelect" then
            local ctx = registeredContexts[tostring(payload.id or "")]
            local idx = tonumber(payload.index) or 0
            openContextId = nil
            if ctx and ctx.options[idx] then
                local opt = ctx.options[idx]
                if opt.menu and registeredContexts[opt.menu] then
                    lib.showContext(opt.menu)
                    return
                end
                if type(opt.onSelect) == "function" then
                    pcall(opt.onSelect, opt.args)
                elseif type(opt.event) == "string" and opt.event ~= "" and type(TriggerEvent) == "function" then
                    TriggerEvent(opt.event, opt.args)
                elseif type(opt.serverEvent) == "string" and opt.serverEvent ~= "" and type(TriggerServerEvent) == "function" then
                    TriggerServerEvent(opt.serverEvent, opt.args)
                end
            end
        elseif kind == "contextBack" then
            local menuId = tostring(payload.menu or "")
            if menuId ~= "" and registeredContexts[menuId] then
                lib.showContext(menuId)
            end
        elseif kind == "contextClose" then
            local prevId = tostring(payload.id or openContextId or "")
            openContextId = nil
            local ctx = registeredContexts[prevId]
            if ctx and type(ctx.onExit) == "function" then
                pcall(ctx.onExit)
            end
        elseif kind == "progressComplete" then
            if activeProgress and activeProgress.id == tonumber(payload.id) then
                local prev = activeProgress
                activeProgress = nil
                if type(prev.onComplete) == "function" then
                    pcall(prev.onComplete, payload.completed == true)
                end
            end
        elseif kind == "skillCheckResult" then
            if activeSkillCheck and activeSkillCheck.id == tonumber(payload.id) then
                local prev = activeSkillCheck
                activeSkillCheck = nil
                if type(prev.cb) == "function" then
                    pcall(prev.cb, payload.passed == true)
                end
            end
        elseif kind == "inputSubmit" then
            if activeInputDialog and activeInputDialog.id == tonumber(payload.id) then
                local prev = activeInputDialog
                activeInputDialog = nil
                if type(prev.cb) == "function" then
                    pcall(prev.cb, payload.values)
                end
            end
        elseif kind == "inputCancel" then
            if activeInputDialog and activeInputDialog.id == tonumber(payload.id) then
                local prev = activeInputDialog
                activeInputDialog = nil
                if type(prev.cb) == "function" then
                    pcall(prev.cb, nil)
                end
            end
        elseif kind == "alertResult" then
            if activeAlert and activeAlert.id == tonumber(payload.id) then
                local prev = activeAlert
                activeAlert = nil
                if type(prev.cb) == "function" then
                    pcall(prev.cb, payload.result == "confirm" and "confirm" or "cancel")
                end
            end
        elseif kind == "radialSelect" or kind == "radialClose" then
            handleRadialReply(kind, payload)
        elseif kind == "targetSelect" then
            if type(lib.target) == "table" and type(lib.target._handleNuiSelect) == "function" then
                lib.target._handleNuiSelect(payload)
            end
        elseif kind == "targetClose" then
            if type(lib.target) == "table" and type(lib.target._handleNuiClose) == "function" then
                lib.target._handleNuiClose(payload)
            end
        end
    end
    lib._handleNuiReply = handleLibNuiReply
    AddEventHandler("americasm:lib:nui:reply", handleLibNuiReply)
end

-- ============================================================================
-- lib.blips (Managed Client Blips)
-- ============================================================================
local managedBlips = {}
lib.blips = {}

function lib.blips.add(opts)
    opts = type(opts) == "table" and opts or {}
    local x, y, z = extractXYZ(opts.coords or opts)
    local label = tostring(opts.label or opts.name or "Point")
    local id = 0
    if type(AddBlipForCoord) == "function" then
        id = AddBlipForCoord(x, y, z, label, opts.sprite, opts.color) or 0
    end
    local handle = {
        id = id,
        x = x,
        y = y,
        z = z,
        label = label,
        sprite = opts.sprite,
        color = opts.color,
    }
    function handle:remove()
        return lib.blips.remove(self.id)
    end
    if id > 0 then
        managedBlips[id] = handle
    end
    return handle
end

function lib.blips.remove(id)
    local num = tonumber(id) or 0
    if num <= 0 then
        return false
    end
    managedBlips[num] = nil
    if type(RemoveBlip) == "function" then
        return RemoveBlip(num) == true
    end
    return false
end

function lib.blips.getAll()
    return managedBlips
end

function lib.blips.clear()
    for id in pairs(managedBlips) do
        lib.blips.remove(id)
    end
end

-- ============================================================================
-- lib.markers (Managed Client 3D Markers + Optional Floating World Text)
-- ============================================================================
local managedMarkers = {}
local nextMarkerId = 1
lib.markers = {}

local function resolveMarkerKindInt(rawKind)
    if type(rawKind) == "number" then
        return floor(rawKind)
    end
    local k = tostring(rawKind or "ring"):lower()
    if k == "chevron" or k == "diamond" then
        return 1
    elseif k == "pillar" or k == "cylinder" then
        return 2
    end
    return 0
end

function lib.markers.add(opts)
    opts = type(opts) == "table" and opts or {}
    local x, y, z = extractXYZ(opts.coords or opts)
    local id = nextMarkerId
    nextMarkerId = nextMarkerId + 1
    local radius = tonumber(opts.radius) or 1.5
    local drawDist = tonumber(opts.drawDist or opts.draw_dist) or 40.0
    local kindInt = resolveMarkerKindInt(opts.kind or opts.type)
    local nativeHandle = nil
    if type(RegisterWorldMarker) == "function" then
        nativeHandle = RegisterWorldMarker({
            x = x,
            y = y,
            z = z,
            kind = kindInt,
            radius = radius,
            scale = opts.scale,
            color = opts.color,
            drawDist = drawDist,
        })
    end
    local textHandle = nil
    local promptText = opts.text or opts.worldText or opts.prompt
    if type(promptText) == "string" and promptText ~= "" and type(RegisterWorldText) == "function" then
        local tz = tonumber(opts.textZ) or (z + 1.0)
        textHandle = RegisterWorldText(x, y, tz, promptText, tonumber(opts.textDist) or min(drawDist, 20.0))
    end
    local entry = {
        id = id,
        nativeHandle = nativeHandle,
        textHandle = textHandle,
        x = x,
        y = y,
        z = z,
        radius = radius,
        kind = tostring(opts.kind or "ring"),
        color = opts.color,
        drawDist = drawDist,
    }
    function entry:remove()
        return lib.markers.remove(self.id)
    end
    managedMarkers[id] = entry
    return entry
end

function lib.markers.remove(id)
    local entry = managedMarkers[id]
    if not entry then
        return false
    end
    managedMarkers[id] = nil
    if entry.nativeHandle and entry.nativeHandle > 0 and type(RemoveWorldMarker) == "function" then
        RemoveWorldMarker(entry.nativeHandle)
    end
    if entry.textHandle and entry.textHandle > 0 and type(RemoveWorldText) == "function" then
        RemoveWorldText(entry.textHandle)
    end
    return true
end

function lib.markers.getAll()
    return managedMarkers
end

function lib.markers.clear()
    for id in pairs(managedMarkers) do
        lib.markers.remove(id)
    end
end

-- ============================================================================
-- lib.zones (128 m Spatial Cell-Bucketed Sphere / Box / Poly Zones)
-- ============================================================================
local ZONE_CELL_SIZE = 128.0
local zonesById = {}
local zoneCells = {}
local activeZoneCount = 0
local nextZoneId = 1
local insideZones = {}
local zoneTickInstalled = false

local function cellKey(cx, cy)
    return cx * 1000003 + cy
end

local function cellCoord(v)
    return floor(v / ZONE_CELL_SIZE)
end

local function insertZoneIntoCells(zone)
    local minCx = cellCoord(zone.minX)
    local maxCx = cellCoord(zone.maxX)
    local minCy = cellCoord(zone.minY)
    local maxCy = cellCoord(zone.maxY)
    zone._cells = {}
    for cx = minCx, maxCx do
        for cy = minCy, maxCy do
            local key = cellKey(cx, cy)
            local bucket = zoneCells[key]
            if not bucket then
                bucket = {}
                zoneCells[key] = bucket
            end
            bucket[#bucket + 1] = zone
            zone._cells[#zone._cells + 1] = key
        end
    end
end

local function removeZoneFromCells(zone)
    local keys = zone._cells
    if not keys then
        return
    end
    for i = 1, #keys do
        local key = keys[i]
        local bucket = zoneCells[key]
        if bucket then
            for j = #bucket, 1, -1 do
                if bucket[j].id == zone.id then
                    bucket[j] = bucket[#bucket]
                    bucket[#bucket] = nil
                    break
                end
            end
            if #bucket == 0 then
                zoneCells[key] = nil
            end
        end
    end
    zone._cells = nil
end

local function pointInPoly2D(px, py, pts)
    local inside = false
    local n = #pts
    if n < 3 then
        return false
    end
    local j = n
    for i = 1, n do
        local xi, yi = pts[i][1], pts[i][2]
        local xj, yj = pts[j][1], pts[j][2]
        local intersect = ((yi > py) ~= (yj > py))
            and (px < (xj - xi) * (py - yi) / ((yj - yi) ~= 0 and (yj - yi) or 1e-9) + xi)
        if intersect then
            inside = not inside
        end
        j = i
    end
    return inside
end

local function attachZoneVisuals(zone, opts)
    if not isClientSide then
        return
    end
    if opts.marker then
        local mOpts = type(opts.marker) == "table" and lib.table.deepClone(opts.marker) or {}
        mOpts.x = mOpts.x or zone.x or ((zone.minX + zone.maxX) * 0.5)
        mOpts.y = mOpts.y or zone.y or ((zone.minY + zone.maxY) * 0.5)
        mOpts.z = mOpts.z or zone.z or zone.minZ or 0.0
        mOpts.radius = mOpts.radius or zone.radius or zone.halfX or 1.5
        zone._marker = lib.markers.add(mOpts)
    end
    local wt = opts.worldText or opts.prompt
    if type(wt) == "string" and wt ~= "" and type(RegisterWorldText) == "function" then
        local tx = zone.x or ((zone.minX + zone.maxX) * 0.5)
        local ty = zone.y or ((zone.minY + zone.maxY) * 0.5)
        local tz = (zone.z or zone.minZ or 0.0) + 1.0
        zone._worldTextHandle = RegisterWorldText(tx, ty, tz, wt, tonumber(opts.promptDist) or 15.0)
    end
end

local function attachZoneMethods(zone)
    function zone:remove()
        if not zonesById[self.id] then
            return false
        end
        zonesById[self.id] = nil
        removeZoneFromCells(self)
        if self._marker then
            self._marker:remove()
            self._marker = nil
        end
        if self._worldTextHandle and self._worldTextHandle > 0 and type(RemoveWorldText) == "function" then
            RemoveWorldText(self._worldTextHandle)
            self._worldTextHandle = nil
        end
        if insideZones[self.id] then
            insideZones[self.id] = nil
            if type(self.onExit) == "function" then
                pcall(self.onExit, self)
            end
        end
        activeZoneCount = max(0, activeZoneCount - 1)
        return true
    end
end

local ZONE_IDLE_POLL_MS = 50
local zonePollAccumMs = ZONE_IDLE_POLL_MS

local function ensureZoneTick()
    if zoneTickInstalled or type(OnTick) ~= "function" or type(TriggerServerCallback) ~= "function" then
        return
    end
    zoneTickInstalled = true
    OnTick(function(dtMs)
        if activeZoneCount == 0 or type(GetPlayerCoords) ~= "function" then
            return
        end
        if next(insideZones) == nil then
            local stepMs = (type(dtMs) == "number" and dtMs == dtMs and dtMs > 0) and dtMs or ZONE_IDLE_POLL_MS
            zonePollAccumMs = zonePollAccumMs + stepMs
            if zonePollAccumMs < ZONE_IDLE_POLL_MS then
                return
            end
            zonePollAccumMs = 0
        else
            zonePollAccumMs = ZONE_IDLE_POLL_MS
        end
        local px, py, pz = GetPlayerCoords()
        if px == nil then
            return
        end
        lib.zones.step(px, py, pz)
    end)
end

lib.zones = {}

function lib.zones.sphere(opts)
    opts = type(opts) == "table" and opts or {}
    local x, y, z = extractXYZ(opts.coords or opts)
    local r = max(0.1, tonumber(opts.radius) or 2.0)
    local rSq = r * r
    local id = nextZoneId
    nextZoneId = nextZoneId + 1
    local zone = {
        id = id,
        kind = "sphere",
        x = x,
        y = y,
        z = z,
        radius = r,
        minX = x - r,
        maxX = x + r,
        minY = y - r,
        maxY = y + r,
        onEnter = opts.onEnter,
        onExit = opts.onExit,
        inside = opts.inside,
        onInteract = opts.onInteract,
        interactKey = tostring(opts.interactKey or "E"),
        data = opts.data,
    }
    function zone:contains(px, py, pz)
        local dx = px - self.x
        local dy = py - self.y
        local dz = pz - self.z
        return (dx * dx + dy * dy + dz * dz) <= rSq
    end
    attachZoneMethods(zone)
    attachZoneVisuals(zone, opts)
    zonesById[id] = zone
    activeZoneCount = activeZoneCount + 1
    insertZoneIntoCells(zone)
    ensureZoneTick()
    return zone
end

function lib.zones.box(opts)
    opts = type(opts) == "table" and opts or {}
    local x, y, z = extractXYZ(opts.coords or opts)
    local sx, sy, sz = extractXYZ(opts.size or { x = 2.0, y = 2.0, z = 2.0 })
    local hx = max(0.05, abs(sx) * 0.5)
    local hy = max(0.05, abs(sy) * 0.5)
    local hz = max(0.05, abs(sz) * 0.5)
    local rot = rad(tonumber(opts.rotation) or 0.0)
    local cosR = cos(-rot)
    local sinR = sin(-rot)
    local bound = sqrt(hx * hx + hy * hy)
    local id = nextZoneId
    nextZoneId = nextZoneId + 1
    local zone = {
        id = id,
        kind = "box",
        x = x,
        y = y,
        z = z,
        halfX = hx,
        halfY = hy,
        halfZ = hz,
        minX = x - bound,
        maxX = x + bound,
        minY = y - bound,
        maxY = y + bound,
        onEnter = opts.onEnter,
        onExit = opts.onExit,
        inside = opts.inside,
        onInteract = opts.onInteract,
        interactKey = tostring(opts.interactKey or "E"),
        data = opts.data,
    }
    function zone:contains(px, py, pz)
        if abs(pz - self.z) > self.halfZ then
            return false
        end
        local dx = px - self.x
        local dy = py - self.y
        local lx = dx * cosR - dy * sinR
        local ly = dx * sinR + dy * cosR
        return abs(lx) <= self.halfX and abs(ly) <= self.halfY
    end
    attachZoneMethods(zone)
    attachZoneVisuals(zone, opts)
    zonesById[id] = zone
    activeZoneCount = activeZoneCount + 1
    insertZoneIntoCells(zone)
    ensureZoneTick()
    return zone
end

function lib.zones.poly(opts)
    opts = type(opts) == "table" and opts or {}
    local rawPts = type(opts.points) == "table" and opts.points or {}
    local pts = {}
    local minX, maxX = 1e18, -1e18
    local minY, maxY = 1e18, -1e18
    local defaultZ = 0.0
    for i = 1, #rawPts do
        local px, py, pz = extractXYZ(rawPts[i])
        pts[i] = { px, py }
        if px < minX then minX = px end
        if px > maxX then maxX = px end
        if py < minY then minY = py end
        if py > maxY then maxY = py end
        if i == 1 then defaultZ = pz end
    end
    if #pts < 3 then
        error("lib.zones.poly requires at least 3 points", 2)
    end
    local thickness = tonumber(opts.thickness) or 4.0
    local minZ = tonumber(opts.minZ) or (defaultZ - thickness * 0.5)
    local maxZ = tonumber(opts.maxZ) or (defaultZ + thickness * 0.5)
    local id = nextZoneId
    nextZoneId = nextZoneId + 1
    local zone = {
        id = id,
        kind = "poly",
        points = pts,
        minX = minX,
        maxX = maxX,
        minY = minY,
        maxY = maxY,
        minZ = minZ,
        maxZ = maxZ,
        onEnter = opts.onEnter,
        onExit = opts.onExit,
        inside = opts.inside,
        onInteract = opts.onInteract,
        interactKey = tostring(opts.interactKey or "E"),
        data = opts.data,
    }
    function zone:contains(px, py, pz)
        if pz < self.minZ or pz > self.maxZ then
            return false
        end
        if px < self.minX or px > self.maxX or py < self.minY or py > self.maxY then
            return false
        end
        return pointInPoly2D(px, py, self.points)
    end
    attachZoneMethods(zone)
    attachZoneVisuals(zone, opts)
    zonesById[id] = zone
    activeZoneCount = activeZoneCount + 1
    insertZoneIntoCells(zone)
    ensureZoneTick()
    return zone
end

function lib.zones.queryPoint(px, py, pz)
    local out = {}
    if activeZoneCount == 0 then
        return out
    end
    local key = cellKey(cellCoord(px), cellCoord(py))
    local bucket = zoneCells[key]
    if not bucket then
        return out
    end
    for i = 1, #bucket do
        local z = bucket[i]
        if z:contains(px, py, pz) then
            out[#out + 1] = z
        end
    end
    return out
end

function lib.zones.step(px, py, pz)
    if type(px) == "table" then
        px, py, pz = extractXYZ(px)
    elseif px == nil and type(GetPlayerCoords) == "function" then
        px, py, pz = GetPlayerCoords()
    end
    if type(px) ~= "number" or type(py) ~= "number" or type(pz) ~= "number" then
        return {}
    end
    local nowInside = {}
    local hits = lib.zones.queryPoint(px, py, pz)
    for i = 1, #hits do
        local z = hits[i]
        nowInside[z.id] = z
        if not insideZones[z.id] then
            insideZones[z.id] = z
            if type(z.onEnter) == "function" then
                pcall(z.onEnter, z)
            end
        end
        if type(z.inside) == "function" then
            pcall(z.inside, z)
        end
        if type(z.onInteract) == "function" and type(IsControlJustPressed) == "function" then
            if IsControlJustPressed(z.interactKey or "E") then
                pcall(z.onInteract, z)
            end
        end
    end
    for id, z in pairs(insideZones) do
        if not nowInside[id] then
            insideZones[id] = nil
            if type(z.onExit) == "function" then
                pcall(z.onExit, z)
            end
        end
    end
    return hits
end

function lib.zones.tick(px, py, pz)
    return lib.zones.step(px, py, pz)
end

function lib.zones.count()
    return activeZoneCount
end

function lib.zones.getActive()
    return zonesById
end

function lib.zones.clear()
    for _, z in pairs(zonesById) do
        if z._marker then
            z._marker:remove()
            z._marker = nil
        end
        if z._worldTextHandle and z._worldTextHandle > 0 and type(RemoveWorldText) == "function" then
            RemoveWorldText(z._worldTextHandle)
            z._worldTextHandle = nil
        end
        removeZoneFromCells(z)
    end
    zonesById = {}
    zoneCells = {}
    insideZones = {}
    activeZoneCount = 0
end

-- ============================================================================
-- lib.target (V2.3 3D Proximity / Target-Eye Interaction System)
-- ============================================================================
local targetZones = {}
local nextTargetId = 1
local targetEyeOpen = false
local targetActiveZone = nil
local targetTickInstalled = false

lib.target = {}

local function filterTargetOptions(zone, dist)
    local out = {}
    local raw = type(zone.options) == "table" and zone.options or {}
    for i = 1, #raw do
        local opt = raw[i]
        if type(opt) == "table" then
            local maxD = tonumber(opt.distance) or zone.distance or 3.0
            local allowed = dist <= maxD
            if allowed and type(opt.canInteract) == "function" then
                local ok, res = pcall(opt.canInteract, zone, dist)
                allowed = ok and (res == true)
            end
            if allowed then
                out[#out + 1] = {
                    index = i,
                    name = tostring(opt.name or ("opt_" .. tostring(i))),
                    label = tostring(opt.label or opt.name or "Interact"),
                    opt = opt,
                }
            end
        end
    end
    return out
end

local function invokeTargetOption(zone, opt)
    if type(opt) ~= "table" then
        return false
    end
    if type(opt.onSelect) == "function" then
        pcall(opt.onSelect, { zone = zone, args = opt.args })
        return true
    elseif type(opt.event) == "string" and opt.event ~= "" and type(TriggerEvent) == "function" then
        TriggerEvent(opt.event, opt.args or zone.data)
        return true
    elseif type(opt.serverEvent) == "string" and opt.serverEvent ~= "" and type(TriggerServerEvent) == "function" then
        TriggerServerEvent(opt.serverEvent, opt.args or zone.data)
        return true
    end
    return false
end

local function closeTargetUi()
    if targetEyeOpen then
        targetEyeOpen = false
        targetActiveZone = nil
        setLibNuiFocus(false, false, false)
        sendLibNui("targetHide", {})
    end
end

function lib.target._handleNuiSelect(payload)
    local zid = tonumber(payload.zoneId) or 0
    local optIdx = tonumber(payload.index) or 0
    local zone = targetZones[zid]
    closeTargetUi()
    if zone and type(zone.options) == "table" and zone.options[optIdx] then
        invokeTargetOption(zone, zone.options[optIdx])
    end
end

function lib.target._handleNuiClose()
    closeTargetUi()
end

local TARGET_IDLE_POLL_MS = 50
local TARGET_ACTIVE_MARGIN = 4.0
local targetPollAccumMs = TARGET_IDLE_POLL_MS
local targetNearAny = false

local function findNearestTarget(px, py, pz)
    local bestZone = nil
    local bestDist = 1e9
    local bestOpts = nil
    local nearAny = false
    for _, zone in pairs(targetZones) do
        local dx = px - zone.x
        local dy = py - zone.y
        local dz = pz - zone.z
        local dSq = dx * dx + dy * dy + dz * dz
        local nearLimit = zone.distance + TARGET_ACTIVE_MARGIN
        if dSq <= nearLimit * nearLimit then
            nearAny = true
            if dSq <= zone.distance * zone.distance then
                local dist = sqrt(dSq)
                if dist < bestDist then
                    local opts = filterTargetOptions(zone, dist)
                    if #opts > 0 then
                        bestZone = zone
                        bestDist = dist
                        bestOpts = opts
                    end
                end
            end
        end
    end
    return bestZone, bestDist, bestOpts, nearAny
end

local function stepTargetAt(px, py, pz)
    local zone, dist, opts, nearAny = findNearestTarget(px, py, pz)
    if not targetEyeOpen and not zone then
        return nil, dist, nil, nearAny
    end
    local altPressed = type(IsControlJustPressed) == "function" and IsControlJustPressed("Alt")
    local ePressed = type(IsControlJustPressed) == "function" and IsControlJustPressed("E")

    if altPressed then
        if targetEyeOpen then
            closeTargetUi()
        elseif zone and opts and #opts > 0 then
            targetEyeOpen = true
            targetActiveZone = zone
            local uiOpts = {}
            for i = 1, #opts do
                uiOpts[i] = {
                    index = opts[i].index,
                    name = opts[i].name,
                    label = opts[i].label,
                }
            end
            setLibNuiFocus(true, true, false)
            sendLibNui("targetShow", {
                caller = lib.resource,
                zoneId = zone.id,
                title = zone.label,
                options = uiOpts,
            })
        end
    elseif ePressed and not targetEyeOpen and zone and opts and opts[1] then
        invokeTargetOption(zone, opts[1].opt)
    elseif targetEyeOpen and (not zone or (targetActiveZone and targetActiveZone.id ~= zone.id)) then
        closeTargetUi()
    end

    return zone, dist, opts, nearAny
end

function lib.target.step(px, py, pz)
    if type(px) == "table" then
        px, py, pz = extractXYZ(px)
    elseif px == nil and type(GetPlayerCoords) == "function" then
        px, py, pz = GetPlayerCoords()
    end
    if type(px) ~= "number" or type(py) ~= "number" or type(pz) ~= "number" then
        return nil
    end
    local zone, dist, opts = stepTargetAt(px, py, pz)
    return zone, dist, opts
end

local function ensureTargetTick()
    if targetTickInstalled or not isClientSide or type(OnTick) ~= "function" then
        return
    end
    targetTickInstalled = true
    OnTick(function(dtMs)
        if next(targetZones) == nil then
            targetNearAny = false
            if targetEyeOpen then
                closeTargetUi()
            end
            return
        end
        if not targetEyeOpen and not targetNearAny then
            local stepMs = (type(dtMs) == "number" and dtMs == dtMs and dtMs > 0) and dtMs or TARGET_IDLE_POLL_MS
            targetPollAccumMs = targetPollAccumMs + stepMs
            if targetPollAccumMs < TARGET_IDLE_POLL_MS then
                return
            end
            targetPollAccumMs = 0
        else
            targetPollAccumMs = TARGET_IDLE_POLL_MS
        end
        if type(GetPlayerCoords) ~= "function" then
            return
        end
        local px, py, pz = GetPlayerCoords()
        if type(px) ~= "number" or type(py) ~= "number" or type(pz) ~= "number" then
            targetNearAny = false
            return
        end
        local zone, _, _, nearAny = stepTargetAt(px, py, pz)
        targetNearAny = (zone ~= nil) or nearAny
    end)
end

local function registerTargetZone(kind, opts)
    opts = type(opts) == "table" and opts or {}
    local x, y, z = extractXYZ(opts.coords or opts)
    local id = nextTargetId
    nextTargetId = nextTargetId + 1
    local radius = max(0.3, tonumber(opts.radius) or 2.0)
    local distance = max(radius, tonumber(opts.distance) or 3.0)
    local label = tostring(opts.label or opts.name or "Target")
    local markerHandle = nil
    if opts.drawMarker and isClientSide then
        -- Zone coords are player-position style (about 1 m above the ground), so the ground
        -- ring goes 1 m lower; it floated at waist height otherwise. `markerCoords` and
        -- `markerRadius` put the ring somewhere a player can stand when the zone's point is at
        -- a wall or inside a building (the ring would cross the wall otherwise).
        local mx, my, mz = x, y, z
        if type(opts.markerCoords) == "table" then
            mx, my, mz = extractXYZ(opts.markerCoords)
            if opts.markerCoords.z == nil and opts.markerCoords[3] == nil then
                mz = z
            end
        end
        markerHandle = lib.markers.add({
            x = mx,
            y = my,
            z = mz - (tonumber(opts.markerZOffset) or 1.0),
            radius = min(tonumber(opts.markerRadius) or radius, 1.5),
            kind = opts.markerKind or "ring",
            drawDist = max(distance * 3.0, 20.0),
        })
    end
    local textHandle = nil
    local prompt = opts.prompt or opts.worldText
    if type(prompt) == "string" and prompt ~= "" and type(RegisterWorldText) == "function" then
        textHandle = RegisterWorldText(x, y, z + 0.95, prompt, max(distance * 2.0, 10.0))
    end
    local zone = {
        id = id,
        kind = kind,
        label = label,
        x = x,
        y = y,
        z = z,
        radius = radius,
        distance = distance,
        options = type(opts.options) == "table" and opts.options or {},
        data = opts.data,
        _marker = markerHandle,
        _textHandle = textHandle,
    }
    function zone:remove()
        return lib.target.removeZone(self.id)
    end
    targetZones[id] = zone
    ensureTargetTick()
    return id, zone
end

function lib.target.addSphereZone(opts)
    local id = registerTargetZone("sphere", opts)
    return id
end

function lib.target.addBoxZone(opts)
    local id = registerTargetZone("box", opts)
    return id
end

function lib.target.addLocalPoint(opts)
    local id = registerTargetZone("point", opts)
    return id
end

function lib.target.removeZone(id)
    local zid = tonumber(id) or 0
    local zone = targetZones[zid]
    if not zone then
        return false
    end
    targetZones[zid] = nil
    if zone._marker then
        zone._marker:remove()
    end
    if zone._textHandle and zone._textHandle > 0 and type(RemoveWorldText) == "function" then
        RemoveWorldText(zone._textHandle)
    end
    if targetActiveZone and targetActiveZone.id == zid then
        closeTargetUi()
    end
    return true
end

function lib.target.getZones()
    return targetZones
end

--- True while the Alt target menu is open.
function lib.target.isOpen()
    return targetEyeOpen
end

function lib.target.clear()
    for id in pairs(targetZones) do
        lib.target.removeZone(id)
    end
    closeTargetUi()
end

-- ============================================================================
-- Ergonomic State Bag proxies: Player(id).state & Entity(id).state
-- ============================================================================
local function makeStateBagProxy(bagName)
    local proxy = {}
    function proxy:set(key, value, replicated)
        if type(SetStateBag) == "function" then
            return SetStateBag(bagName, tostring(key), value, replicated == true)
        end
        return false
    end
    return setmetatable(proxy, {
        __index = function(_, key)
            if type(GetStateBag) == "function" then
                return GetStateBag(bagName, tostring(key))
            end
            return nil
        end,
        __newindex = function(_, key, value)
            if type(SetStateBag) == "function" then
                SetStateBag(bagName, tostring(key), value, true)
            end
        end,
    })
end

if type(Player) ~= "function" then
    function Player(playerId)
        local pid = floor(tonumber(playerId) or 0)
        return {
            id = pid,
            state = makeStateBagProxy("player:" .. tostring(pid)),
        }
    end
end

if type(Entity) ~= "function" then
    function Entity(netId)
        local nid = floor(tonumber(netId) or 0)
        return {
            id = nid,
            state = makeStateBagProxy("entity:" .. tostring(nid)),
        }
    end
end

-- ============================================================================
-- lib.points: proximity points (`onEnter`, `onExit`, `nearby` while inside)
-- ============================================================================
lib.points = {}

local MAX_POINTS = 4096
local POINT_IDLE_POLL_MS = 100
local points = {}
local pointCount = 0
local nextPointId = 1
local pointsInside = {}
local closestPoint = nil
local pointTickInstalled = false
local pointPollAccumMs = POINT_IDLE_POLL_MS

local function pointCall(fn, p)
    if type(fn) == "function" then
        local ok, err = pcall(fn, p)
        if not ok and type(print) == "function" then
            print(("[lib.points] callback error on point %s: %s"):format(tostring(p.id), tostring(err)))
        end
    end
end

-- Updates every point for the player at `px, py, pz`: `currentDistance`, `isClosest`,
-- `onEnter`/`onExit` when crossing `distance`, `nearby` each step while inside.
function lib.points.step(px, py, pz)
    if type(px) == "table" then
        px, py, pz = extractXYZ(px)
    elseif px == nil and type(GetPlayerCoords) == "function" then
        px, py, pz = GetPlayerCoords()
    end
    if type(px) ~= "number" or type(py) ~= "number" or type(pz) ~= "number" then
        return nil
    end
    local best, bestDist = nil, math.huge
    for id, p in pairs(points) do
        local dx, dy, dz = p.coords.x - px, p.coords.y - py, p.coords.z - pz
        local d = sqrt(dx * dx + dy * dy + dz * dz)
        p.currentDistance = d
        p.isClosest = false
        if d <= p.distance then
            if d < bestDist then
                best, bestDist = p, d
            end
            if not pointsInside[id] then
                pointsInside[id] = p
                pointCall(p.onEnter, p)
            end
        elseif pointsInside[id] then
            pointsInside[id] = nil
            pointCall(p.onExit, p)
        end
    end
    closestPoint = best
    if best then
        best.isClosest = true
    end
    for id, p in pairs(pointsInside) do
        if points[id] then
            pointCall(p.nearby, p)
        end
    end
    return best
end

local function ensurePointTick()
    if pointTickInstalled or type(OnTick) ~= "function" or type(GetPlayerCoords) ~= "function" then
        return
    end
    pointTickInstalled = true
    OnTick(function(dtMs)
        if pointCount == 0 then
            return
        end
        -- Every tick while inside a point (for `nearby`), else every 100 ms.
        if next(pointsInside) == nil then
            local stepMs = (type(dtMs) == "number" and dtMs == dtMs and dtMs > 0) and dtMs or POINT_IDLE_POLL_MS
            pointPollAccumMs = pointPollAccumMs + stepMs
            if pointPollAccumMs < POINT_IDLE_POLL_MS then
                return
            end
            pointPollAccumMs = 0
        end
        lib.points.step()
    end)
end

-- `lib.points.new({ coords = vec3, distance = number, onEnter?, onExit?, nearby?, ... })`:
-- the other fields stay on the point. Returns the point (`point:remove()`), or nil.
function lib.points.new(data)
    if type(data) ~= "table" or pointCount >= MAX_POINTS then
        return nil
    end
    local x, y, z = extractXYZ(data.coords)
    local distance = tonumber(data.distance)
    if not distance or distance ~= distance or distance <= 0 or distance > 5000 then
        return nil
    end
    local p = {}
    for k, v in pairs(data) do
        p[k] = v
    end
    p.id = nextPointId
    p.coords = { x = x, y = y, z = z }
    p.distance = distance
    p.currentDistance = nil
    p.isClosest = false
    p.remove = function(self)
        return lib.points.remove(self)
    end
    nextPointId = nextPointId + 1
    points[p.id] = p
    pointCount = pointCount + 1
    ensurePointTick()
    return p
end

-- Removes a point (or point id); calls its `onExit` when the player was inside.
function lib.points.remove(point)
    local id = type(point) == "table" and point.id or point
    local p = points[id]
    if not p then
        return false
    end
    points[id] = nil
    pointCount = pointCount - 1
    if pointsInside[id] then
        pointsInside[id] = nil
        pointCall(p.onExit, p)
    end
    if closestPoint == p then
        closestPoint = nil
    end
    return true
end

function lib.points.getAllPoints()
    return points
end

-- The points the player is inside, as a list.
function lib.points.getNearbyPoints()
    local out = {}
    for _, p in pairs(pointsInside) do
        out[#out + 1] = p
    end
    return out
end

function lib.points.getClosestPoint()
    return closestPoint
end

function lib.points.count()
    return pointCount
end

function lib.points.clear()
    for id in pairs(points) do
        lib.points.remove(id)
    end
    nextPointId = 1
end

-- ============================================================================
-- lib.timer: a countdown with pause, play, restart and an end callback
-- ============================================================================
local timers = {}
local timerTickInstalled = false

local function nowMs()
    return (type(GetGameTimer) == "function" and GetGameTimer()) or floor(os.clock() * 1000)
end

-- Ends due timers at `now` (ms, default GetGameTimer()); returns how many ended.
local function stepTimers(now)
    now = tonumber(now) or nowMs()
    local ended = 0
    for t in pairs(timers) do
        if not t.paused and now >= t.endsAt then
            timers[t] = nil
            t.ended = true
            ended = ended + 1
            if type(t.onEnd) == "function" then
                local ok, err = pcall(t.onEnd)
                if not ok and type(print) == "function" then
                    print("[lib.timer] onEnd error: " .. tostring(err))
                end
            end
        end
    end
    return ended
end

local function ensureTimerTick()
    if timerTickInstalled or type(OnTick) ~= "function" then
        return
    end
    timerTickInstalled = true
    OnTick(function()
        if next(timers) ~= nil then
            stepTimers()
        end
    end)
end

local Timer = {}
Timer.__index = Timer

-- `lib.timer(ms, onEnd?, autoStart?)`: starts at once unless `autoStart` is false.
function lib.timer(ms, onEnd, autoStart)
    local length = tonumber(ms)
    if not length or length ~= length or length < 0 then
        return nil
    end
    local t = setmetatable({
        length = length,
        onEnd = onEnd,
        paused = true,
        left = length,
        endsAt = 0,
        ended = false,
    }, Timer)
    if autoStart ~= false then
        t:play()
    end
    return t
end

function Timer:play(now)
    if self.ended or not self.paused then
        return self
    end
    self.paused = false
    self.endsAt = (tonumber(now) or nowMs()) + self.left
    timers[self] = true
    ensureTimerTick()
    return self
end

function Timer:pause(now)
    if self.ended or self.paused then
        return self
    end
    self.left = max(0, self.endsAt - (tonumber(now) or nowMs()))
    self.paused = true
    timers[self] = nil
    return self
end

function Timer:restart(now)
    self.ended = false
    self.paused = true
    self.left = self.length
    return self:play(now)
end

-- Ends it now; `triggerOnEnd` (default true) runs `onEnd`.
function Timer:forceEnd(triggerOnEnd)
    if self.ended then
        return self
    end
    timers[self] = nil
    self.ended = true
    self.paused = true
    self.left = 0
    if triggerOnEnd ~= false and type(self.onEnd) == "function" then
        pcall(self.onEnd)
    end
    return self
end

function Timer:isPaused()
    return self.paused
end

function Timer:hasEnded()
    return self.ended
end

-- Time left in ms, or with `format`: "s" seconds, "m" minutes, "h" hours (2 decimals).
function Timer:getTimeLeft(format, now)
    local left = self.ended and 0 or (self.paused and self.left or max(0, self.endsAt - (tonumber(now) or nowMs())))
    if format == "s" then
        return lib.math.round(left / 1000, 2)
    elseif format == "m" then
        return lib.math.round(left / 60000, 2)
    elseif format == "h" then
        return lib.math.round(left / 3600000, 2)
    end
    return left
end

lib.timers = { step = stepTimers }

-- ============================================================================
-- lib.addKeybind: a rebindable key with press and release handlers (client)
-- ============================================================================
local keybinds = {}
local Keybind = {}
Keybind.__index = Keybind

function Keybind:disable(state)
    self.disabled = state ~= false
    if self.disabled and self.isPressed then
        self:_release()
    end
    return self
end

function Keybind:isDisabled()
    return self.disabled
end

function Keybind:_press()
    if self.disabled or self.isPressed then
        return
    end
    self.isPressed = true
    if type(self.onPressed) == "function" then
        local ok, err = pcall(self.onPressed, self)
        if not ok and type(print) == "function" then
            print(("[lib.addKeybind] %s onPressed error: %s"):format(self.name, tostring(err)))
        end
    end
end

function Keybind:_release()
    if not self.isPressed then
        return
    end
    self.isPressed = false
    if type(self.onReleased) == "function" then
        local ok, err = pcall(self.onReleased, self)
        if not ok and type(print) == "function" then
            print(("[lib.addKeybind] %s onReleased error: %s"):format(self.name, tostring(err)))
        end
    end
end

-- `lib.addKeybind({ name, description, defaultKey, defaultMapper?, onPressed?, onReleased?,
-- disabled? })`: registers `+name` / `-name` and a key mapping players can rebind; returns the
-- keybind (`isPressed`, `disable(state)`, `isDisabled()`), or nil (server side, bad name, or a
-- name already used by this resource).
function lib.addKeybind(data)
    if not isClientSide or type(data) ~= "table" or type(RegisterCommand) ~= "function" then
        return nil
    end
    local name = data.name
    if type(name) ~= "string" or not name:match("^[%w_%.:]+$") or #name > 64 or keybinds[name] then
        return nil
    end
    local kb = setmetatable({
        name = name,
        description = tostring(data.description or name),
        defaultKey = tostring(data.defaultKey or ""),
        defaultMapper = tostring(data.defaultMapper or "keyboard"),
        onPressed = data.onPressed,
        onReleased = data.onReleased,
        disabled = data.disabled == true,
        isPressed = false,
    }, Keybind)
    keybinds[name] = kb
    RegisterCommand("+" .. name, function()
        kb:_press()
    end)
    RegisterCommand("-" .. name, function()
        kb:_release()
    end)
    if type(RegisterKeyMapping) == "function" then
        RegisterKeyMapping("+" .. name, kb.description, kb.defaultMapper, kb.defaultKey)
    end
    return kb
end

function lib.getKeybind(name)
    return keybinds[name]
end



-- ============================================================================
-- ox_lib parity: cache global, string, array, class, waitFor, require, request*,
-- getClosest*/getNearby*, grid, raycast, playAnim, disableControls, addCommand,
-- triggerClientEvent, logger, cron, getRelativeCoords, checkDependency, menus,
-- vehicle properties. Names and arguments follow ox_lib's documentation.
-- ============================================================================
-- SendNUIMessage exists on both sides, so the server is told apart by a server-only global.
local isServerSide = type(rawget(_G, "SetNetEventRateLimit")) == "function"
    or (type(Compat) == "table" and Compat.IS_SERVER == true)
local isClientVm = not isServerSide
local createThread = rawget(_G, "CreateThread") or (type(Citizen) == "table" and Citizen.CreateThread)
local wait = rawget(_G, "Wait") or (type(Citizen) == "table" and Citizen.Wait)

local function call(name, ...)
    local fn = rawget(_G, name)
    if type(fn) ~= "function" then
        return nil
    end
    local ok, a, b, c, d, e = pcall(fn, ...)
    if ok then
        return a, b, c, d, e
    end
    return nil
end

local function gameTimer()
    return call("GetGameTimer") or floor(os.clock() * 1000)
end

local function toVec(v)
    if type(v) == "table" or type(v) == "userdata" then
        return { x = tonumber(v.x or v[1]) or 0.0, y = tonumber(v.y or v[2]) or 0.0, z = tonumber(v.z or v[3]) or 0.0 }
    end
    return nil
end

local function mkVec(x, y, z)
    local v3 = rawget(_G, "vector3")
    if type(v3) == "function" then
        return v3(x, y, z)
    end
    return { x = x, y = y, z = z }
end

local function dist(a, b)
    local dx, dy, dz = a.x - b.x, a.y - b.y, (a.z or 0) - (b.z or 0)
    return sqrt(dx * dx + dy * dy + dz * dz)
end

-- `cache` (ox_lib global): cache.resource, cache.game and, on the client, cache.ped,
-- cache.playerId, cache.serverId, cache.vehicle, cache.seat, cache.coords, cache.weapon.
-- lib.onCache(key, cb) runs cb(value, oldValue) when a value changes.
if type(rawget(_G, "cache")) ~= "table" or rawget(rawget(_G, "cache"), "__americasm") == nil then
    cache = setmetatable({ __americasm = true }, {
        __index = function(_, key)
            return lib.cache.get(key)
        end,
        __newindex = function(_, key, value)
            lib.cache.set(key, value)
        end,
    })
    lib.cache.set("resource", lib.resource)
    lib.cache.set("game", "americasm")
end

function lib.onCache(key, cb)
    return lib.cache.onChange(key, cb)
end

local function refreshClientCache()
    local ped = call("PlayerPedId")
    if ped ~= nil then
        lib.cache.set("ped", ped)
    end
    local pid = call("PlayerId")
    if pid ~= nil then
        lib.cache.set("playerId", pid)
        lib.cache.set("serverId", call("GetPlayerServerId", pid) or pid)
    end
    if ped ~= nil then
        local veh = call("GetVehiclePedIsIn", ped, false)
        if veh == 0 then
            veh = false
        end
        lib.cache.set("vehicle", veh or false)
        local seat = false
        if veh then
            for s = -1, 6 do
                if call("GetPedInVehicleSeat", veh, s) == ped then
                    seat = s
                    break
                end
            end
        end
        lib.cache.set("seat", seat)
        local weapon = call("GetSelectedPedWeapon", ped)
        lib.cache.set("weapon", (weapon and weapon ~= 0 and weapon ~= call("GetHashKey", "WEAPON_UNARMED")) and weapon or false)
        local cx, cy, cz = call("GetEntityCoords", ped)
        if type(cx) == "table" or type(cx) == "userdata" then
            lib.cache.set("coords", cx)
        elseif cx ~= nil then
            lib.cache.set("coords", mkVec(cx, cy, cz))
        end
    end
end
lib._refreshClientCache = refreshClientCache

if isClientVm and createThread and wait then
    refreshClientCache()
    createThread(function()
        while true do
            refreshClientCache()
            wait(100)
        end
    end)
end

-- lib.string
lib.string = {}
local CHARSETS = {
    ["1"] = "0123456789",
    ["A"] = "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
    ["a"] = "abcdefghijklmnopqrstuvwxyz",
    ["."] = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz",
}

--- `lib.string.random("1AA.a")`: 1 digit, A upper case, a lower case, . any letter or digit,
--- ^ keeps the next character as it is. `length` pads the pattern with `.`.
function lib.string.random(pattern, length)
    pattern = tostring(pattern or ".")
    length = tonumber(length)
    if length then
        local produced = #pattern - select(2, pattern:gsub("%^.", ""))
        if produced < length then
            pattern = pattern .. ("."):rep(length - produced)
        end
    end
    local out, i = {}, 1
    while i <= #pattern do
        local c = pattern:sub(i, i)
        if c == "^" and i < #pattern then
            i = i + 1
            out[#out + 1] = pattern:sub(i, i)
        else
            local set = CHARSETS[c]
            if set then
                local n = math.random(1, #set)
                out[#out + 1] = set:sub(n, n)
            else
                out[#out + 1] = c
            end
        end
        i = i + 1
    end
    return table.concat(out)
end

-- lib.class(name, super): `Cls:new(...)` runs `constructor`, `self:super(...)` runs the
-- parent's constructor, `self.private` holds fields kept off the public table.
function lib.class(name, super)
    local cls = {}
    cls.__name = tostring(name or "class")
    cls.__index = cls
    cls.__parent = super
    if super then
        setmetatable(cls, { __index = super })
    end
    function cls.new(selfCls, ...)
        local obj = setmetatable({ private = {} }, selfCls)
        if type(obj.constructor) == "function" then
            obj:constructor(...)
        end
        return obj
    end
    function cls.super(obj, ...)
        local level = rawget(obj, "__level") or getmetatable(obj)
        local parent = level and level.__parent
        if not parent then
            return
        end
        rawset(obj, "__level", parent)
        local ok, err = pcall(function(...)
            if type(parent.constructor) == "function" then
                parent.constructor(obj, ...)
            end
        end, ...)
        rawset(obj, "__level", level ~= getmetatable(obj) and level or nil)
        if not ok then
            error(err, 2)
        end
    end
    function cls.isClass(obj, other)
        local mt = getmetatable(obj)
        while mt do
            if mt == other then
                return true
            end
            mt = mt.__parent
        end
        return false
    end
    return cls
end

-- lib.array: `lib.array:new(...)` with map/filter/find/reduce... (1-based).
local Array = lib.class("Array")
lib.array = Array

function Array:constructor(...)
    local n = select("#", ...)
    for i = 1, n do
        self[i] = select(i, ...)
    end
end

function Array.isArray(tbl)
    if type(tbl) ~= "table" then
        return false
    end
    local n = 0
    for k in pairs(tbl) do
        if k ~= "private" then
            n = n + 1
            if math.type(k) ~= "integer" or k < 1 then
                return false
            end
        end
    end
    return n == #tbl
end

local function wrap(t)
    return setmetatable(t, Array)
end

function Array:map(fn)
    local out = {}
    for i = 1, #self do
        out[i] = fn(self[i], i)
    end
    return wrap(out)
end

function Array:filter(fn)
    local out = {}
    for i = 1, #self do
        if fn(self[i], i) then
            out[#out + 1] = self[i]
        end
    end
    return wrap(out)
end

function Array:forEach(fn)
    for i = 1, #self do
        fn(self[i], i)
    end
end

function Array:find(fn, last)
    local a, b, s = 1, #self, 1
    if last then
        a, b, s = #self, 1, -1
    end
    for i = a, b, s do
        if fn(self[i], i) then
            return self[i]
        end
    end
end

function Array:findIndex(fn, last)
    local a, b, s = 1, #self, 1
    if last then
        a, b, s = #self, 1, -1
    end
    for i = a, b, s do
        if fn(self[i], i) then
            return i
        end
    end
end

function Array:indexOf(value, last)
    return self:findIndex(function(v)
        return v == value
    end, last)
end

function Array:includes(value)
    return self:indexOf(value) ~= nil
end

function Array:every(fn)
    for i = 1, #self do
        if not fn(self[i], i) then
            return false
        end
    end
    return true
end

function Array:some(fn)
    for i = 1, #self do
        if fn(self[i], i) then
            return true
        end
    end
    return false
end

function Array:reduce(fn, initial, reverse)
    local acc = initial
    local a, b, s = 1, #self, 1
    if reverse then
        a, b, s = #self, 1, -1
    end
    if acc == nil then
        acc = self[a]
        a = a + s
    end
    for i = a, b, s do
        acc = fn(acc, self[i], i)
    end
    return acc
end

function Array:push(...)
    for i = 1, select("#", ...) do
        self[#self + 1] = select(i, ...)
    end
    return #self
end

function Array:pop()
    return table.remove(self)
end

function Array:shift()
    return table.remove(self, 1)
end

function Array:unshift(...)
    for i = select("#", ...), 1, -1 do
        table.insert(self, 1, (select(i, ...)))
    end
    return #self
end

function Array:merge(...)
    local out = wrap({ table.unpack(self) })
    for i = 1, select("#", ...) do
        local other = select(i, ...)
        for j = 1, #other do
            out[#out + 1] = other[j]
        end
    end
    return out
end

function Array:slice(first, last)
    local n = #self
    first = tonumber(first) or 1
    last = tonumber(last) or n
    if first < 0 then
        first = n + first + 1
    end
    if last < 0 then
        last = n + last + 1
    end
    local out = {}
    for i = math.max(first, 1), math.min(last, n) do
        out[#out + 1] = self[i]
    end
    return wrap(out)
end

function Array:reverse()
    local n = #self
    for i = 1, floor(n / 2) do
        self[i], self[n - i + 1] = self[n - i + 1], self[i]
    end
    return self
end

function Array:join(sep)
    local parts = {}
    for i = 1, #self do
        parts[i] = tostring(self[i])
    end
    return table.concat(parts, sep or ",")
end

function Array:fill(value, first, last)
    for i = first or 1, last or #self do
        self[i] = value
    end
    return self
end

-- lib.waitFor(cb, errMessage, timeout): waits until cb() returns a value (timeout in ms,
-- default 1000; false or nil timeout with no default waits forever).
function lib.waitFor(cb, errMessage, timeout)
    local value = cb()
    if value ~= nil then
        return value
    end
    if timeout == nil then
        timeout = 1000
    end
    if not wait then
        error(errMessage or "lib.waitFor needs Wait()", 2)
    end
    local start = gameTimer()
    while value == nil do
        wait(0)
        value = cb()
        if timeout and timeout ~= false and value == nil and gameTimer() - start > timeout then
            error(string.format("%s (waited %.1f s)", errMessage or "failed to resolve callback", (gameTimer() - start) / 1000), 2)
        end
    end
    return value
end

-- lib.require("modules.name"): runs a Lua file of this resource once and returns its result
-- (files listed in the manifest's files or scripts).
local modules = {}
function lib.require(name)
    name = tostring(name)
    local m = modules[name]
    if m ~= nil then
        return m
    end
    local loader = rawget(_G, "LoadResourceModule")
    if type(loader) ~= "function" then
        error(("lib.require('%s'): modules can't be loaded here"):format(name), 2)
    end
    local resource, path = name:match("^@([^%.]+)%.(.+)$")
    resource = resource or lib.resource
    path = (path or name):gsub("%.", "/") .. ".lua"
    modules[name] = false
    local ok, result = pcall(loader, path, resource)
    if not ok then
        modules[name] = nil
        error(result, 2)
    end
    if result == nil then
        result = true
    end
    modules[name] = result
    return result
end

-- ox_lib replaces the global `require` (the sandbox has none) with lib.require.
if rawget(_G, "require") == nil then
    require = lib.require
end

-- lib.load(path): runs a Lua file of this resource each time (no cache), e.g. lib.load("config.client").
function lib.load(name)
    local loader = rawget(_G, "LoadResourceModule")
    if type(loader) ~= "function" then
        error(("lib.load('%s'): files can't be loaded here"):format(tostring(name)), 2)
    end
    return loader((tostring(name):gsub("%.", "/")) .. ".lua")
end

-- Streaming requests: the game loads on demand, so these wait (up to timeout) for the
-- matching Has*Loaded native when it exists and return the asset name or hash.
local function streamingRequest(request, hasLoaded, kind, asset, timeout)
    if call(hasLoaded, asset) then
        return asset
    end
    if type(rawget(_G, request)) == "function" then
        call(request, asset)
    end
    if type(rawget(_G, hasLoaded)) ~= "function" or not wait then
        return asset
    end
    return lib.waitFor(function()
        if call(hasLoaded, asset) then
            return asset
        end
    end, ("failed to load %s '%s'"):format(kind, tostring(asset)), timeout or 10000)
end
lib.streamingRequest = function(request, hasLoaded, kind, asset, timeout)
    return streamingRequest(request, hasLoaded, kind, asset, timeout)
end

function lib.requestModel(model, timeout)
    if type(model) ~= "number" then
        model = call("GetHashKey", model) or model
    end
    if call("IsModelValid", model) == false then
        error(("attempted to load invalid model '%s'"):format(tostring(model)), 2)
    end
    return streamingRequest("RequestModel", "HasModelLoaded", "model", model, timeout)
end

function lib.requestAnimDict(dict, timeout)
    return streamingRequest("RequestAnimDict", "HasAnimDictLoaded", "animDict", dict, timeout)
end

function lib.requestAnimSet(set, timeout)
    return streamingRequest("RequestAnimSet", "HasAnimSetLoaded", "animSet", set, timeout)
end

function lib.requestNamedPtfxAsset(asset, timeout)
    return streamingRequest("RequestNamedPtfxAsset", "HasNamedPtfxAssetLoaded", "ptfxAsset", asset, timeout)
end

function lib.requestStreamedTextureDict(dict, timeout)
    return streamingRequest("RequestStreamedTextureDict", "HasStreamedTextureDictLoaded", "textureDict", dict, timeout)
end

function lib.requestScaleformMovie(name, timeout)
    local handle = call("RequestScaleformMovie", name)
    if handle == nil then
        return nil
    end
    if type(rawget(_G, "HasScaleformMovieLoaded")) ~= "function" or not wait then
        return handle
    end
    return lib.waitFor(function()
        if call("HasScaleformMovieLoaded", handle) then
            return handle
        end
    end, ("failed to load scaleform '%s'"):format(tostring(name)), timeout or 1000)
end

function lib.requestWeaponAsset(weapon, timeout)
    if type(weapon) ~= "number" then
        weapon = call("GetHashKey", weapon) or weapon
    end
    return streamingRequest("RequestWeaponAsset", "HasWeaponAssetLoaded", "weaponAsset", weapon, timeout)
end

function lib.requestAudioBank(bank, timeout)
    if type(rawget(_G, "RequestScriptAudioBank")) ~= "function" then
        return bank
    end
    return lib.waitFor(function()
        if call("RequestScriptAudioBank", bank, false) then
            return bank
        end
    end, ("failed to load audiobank '%s'"):format(tostring(bank)), timeout or 30000)
end

-- Closest and nearby things. Players and vehicles come from the compat layer's lists;
-- objects and peds from GetGamePool when the game offers them.
local function poolOf(name)
    local pool = call("GetGamePool", name)
    return type(pool) == "table" and pool or {}
end

local function entityCoords(entity)
    local x, y, z = call("GetEntityCoords", entity)
    if type(x) == "table" or type(x) == "userdata" then
        return toVec(x), x
    end
    if x == nil then
        return nil
    end
    local v = mkVec(x, y, z)
    return toVec(v), v
end

function lib.getNearbyPlayers(coords, maxDistance, includePlayer)
    local origin = toVec(coords)
    local out = {}
    if not origin then
        return out
    end
    maxDistance = tonumber(maxDistance) or 2.0
    local me = call("PlayerId")
    for _, player in ipairs(call("GetActivePlayers") or {}) do
        if includePlayer or player ~= me then
            local ped = call("GetPlayerPed", player)
            local c, raw = entityCoords(ped)
            if c and dist(origin, c) <= maxDistance then
                out[#out + 1] = { id = player, ped = ped, coords = raw }
            end
        end
    end
    return out
end

function lib.getClosestPlayer(coords, maxDistance, includePlayer)
    local best, bestDist = nil, math.huge
    for _, p in ipairs(lib.getNearbyPlayers(coords, maxDistance, includePlayer)) do
        local d = dist(toVec(coords), toVec(p.coords))
        if d < bestDist then
            best, bestDist = p, d
        end
    end
    if best then
        return best.id, best.ped, best.coords
    end
end

local function nearbyFromPool(pool, field, coords, maxDistance, skip)
    local origin = toVec(coords)
    local out = {}
    if not origin then
        return out
    end
    maxDistance = tonumber(maxDistance) or 2.0
    for _, entity in ipairs(poolOf(pool)) do
        if not (skip and skip(entity)) then
            local c, raw = entityCoords(entity)
            if c and dist(origin, c) <= maxDistance then
                out[#out + 1] = { [field] = entity, coords = raw }
            end
        end
    end
    return out
end

local function closestOf(list, field, coords)
    local best, bestDist = nil, math.huge
    local origin = toVec(coords)
    for _, e in ipairs(list) do
        local d = dist(origin, toVec(e.coords))
        if d < bestDist then
            best, bestDist = e, d
        end
    end
    if best then
        return best[field], best.coords
    end
end

function lib.getNearbyVehicles(coords, maxDistance, includePlayerVehicle)
    local own = not includePlayerVehicle and lib.cache.get("vehicle") or nil
    return nearbyFromPool("CVehicle", "vehicle", coords, maxDistance, function(v)
        return own and v == own
    end)
end

function lib.getClosestVehicle(coords, maxDistance, includePlayerVehicle)
    return closestOf(lib.getNearbyVehicles(coords, maxDistance or 2.0, includePlayerVehicle), "vehicle", coords)
end

function lib.getNearbyPeds(coords, maxDistance)
    local me = call("PlayerPedId")
    return nearbyFromPool("CPed", "ped", coords, maxDistance, function(p)
        return p == me or call("IsPedAPlayer", p) == true
    end)
end

function lib.getClosestPed(coords, maxDistance)
    return closestOf(lib.getNearbyPeds(coords, maxDistance or 2.0), "ped", coords)
end

function lib.getNearbyObjects(coords, maxDistance)
    return nearbyFromPool("CObject", "object", coords, maxDistance)
end

function lib.getClosestObject(coords, maxDistance)
    return closestOf(lib.getNearbyObjects(coords, maxDistance or 2.0), "object", coords)
end

-- lib.getRelativeCoords(coords, rotation, offset): `offset` turned by the heading (a number,
-- degrees) or by a rotation vector's z, added to coords. Keeps a vector4's heading.
function lib.getRelativeCoords(coords, rotation, offset)
    local c = toVec(coords)
    local o = toVec(offset) or { x = 0, y = 0, z = 0 }
    local heading = type(rotation) == "number" and rotation or (toVec(rotation) or { z = 0 }).z
    local h = rad(heading)
    local x = c.x + o.x * cos(h) - o.y * sin(h)
    local y = c.y + o.x * sin(h) + o.y * cos(h)
    local z = c.z + o.z
    if type(coords) ~= "number" and coords.w ~= nil and rawget(_G, "vector4") then
        return vector4(x, y, z, coords.w)
    end
    return mkVec(x, y, z)
end

-- lib.grid: entries with coords (and length/width or radius) kept in 512 m cells.
do
    local CELL = 512.0
    local cells = {}
    local function cellOf(x, y)
        return floor(x / CELL), floor(y / CELL)
    end
    local function cellsFor(entry)
        local c = toVec(entry.coords)
        local hx = (tonumber(entry.length) or (tonumber(entry.radius) or 0) * 2) / 2
        local hy = (tonumber(entry.width) or (tonumber(entry.radius) or 0) * 2) / 2
        local x0, y0 = cellOf(c.x - hx, c.y - hy)
        local x1, y1 = cellOf(c.x + hx, c.y + hy)
        return x0, y0, x1, y1
    end
    lib.grid = {}
    function lib.grid.getCellPosition(coords)
        local c = toVec(coords)
        return cellOf(c.x, c.y)
    end
    function lib.grid.getCell(coords)
        local x, y = lib.grid.getCellPosition(coords)
        local row = cells[y]
        return row and row[x] or {}
    end
    function lib.grid.getNearbyEntries(coords, filter)
        local x, y = lib.grid.getCellPosition(coords)
        local seen, out = {}, {}
        for dy = -1, 1 do
            local row = cells[y + dy]
            if row then
                for dx = -1, 1 do
                    for _, e in ipairs(row[x + dx] or {}) do
                        if not seen[e] and (not filter or filter(e)) then
                            seen[e] = true
                            out[#out + 1] = e
                        end
                    end
                end
            end
        end
        return out
    end
    function lib.grid.addEntry(entry)
        local x0, y0, x1, y1 = cellsFor(entry)
        for y = y0, y1 do
            cells[y] = cells[y] or {}
            for x = x0, x1 do
                local cell = cells[y][x] or {}
                cells[y][x] = cell
                cell[#cell + 1] = entry
            end
        end
    end
    function lib.grid.removeEntry(entry)
        local found = false
        for _, row in pairs(cells) do
            for _, cell in pairs(row) do
                for i = #cell, 1, -1 do
                    if cell[i] == entry then
                        table.remove(cell, i)
                        found = true
                    end
                end
            end
        end
        return found
    end
end

-- lib.raycast: fromCoords(from, to, flags, ignore) and cam(flags, ignore, distance) return
-- hit, entityHit, endCoords, surfaceNormal, materialHash (false when the game can't cast).
lib.raycast = {}
function lib.raycast.fromCoords(from, to, flags, ignore)
    local probe = rawget(_G, "StartShapeTestLosProbe") or rawget(_G, "StartShapeTestRay")
    local result = rawget(_G, "GetShapeTestResultIncludingMaterial") or rawget(_G, "GetShapeTestResult")
    if type(probe) ~= "function" or type(result) ~= "function" then
        return false, 0, to, mkVec(0, 0, 0), 0
    end
    local f, t = toVec(from), toVec(to)
    local handle = probe(f.x, f.y, f.z, t.x, t.y, t.z, flags or 511, call("PlayerPedId") or 0, ignore or 4)
    local status, hit, endCoords, normal, a, b
    for _ = 1, 100 do
        status, hit, endCoords, normal, a, b = result(handle)
        if status ~= 1 or not wait then
            break
        end
        wait(0)
    end
    local material, entity = 0, b
    if b == nil then
        entity = a
    else
        material = a
    end
    return hit == true or hit == 1, entity or 0, endCoords or to, normal or mkVec(0, 0, 0), material or 0
end

function lib.raycast.cam(flags, ignore, distance)
    local camCoords = call("GetFinalRenderedCamCoord") or call("GetGameplayCamCoord")
    local camRot = call("GetFinalRenderedCamRot", 2) or call("GetGameplayCamRot", 2)
    local c, r = toVec(camCoords), toVec(camRot)
    if not c or not r then
        return false, 0, nil, mkVec(0, 0, 0), 0
    end
    distance = tonumber(distance) or 10.0
    local pitch, yaw = rad(r.x), rad(r.z)
    local dir = { x = -sin(yaw) * cos(pitch), y = cos(yaw) * cos(pitch), z = sin(pitch) }
    local dest = mkVec(c.x + dir.x * distance, c.y + dir.y * distance, c.z + dir.z * distance)
    return lib.raycast.fromCoords(c, dest, flags, ignore)
end

-- lib.playAnim(ped, dict, clip, blendIn, blendOut, duration, flag, playbackRate, ...)
function lib.playAnim(ped, dict, clip, blendIn, blendOut, duration, flag, playbackRate, lockX, lockY, lockZ)
    lib.requestAnimDict(dict)
    call("TaskPlayAnim", ped, dict, clip, blendIn or 8.0, blendOut or -8.0, duration or -1, flag or 0,
        playbackRate or 0.0, lockX or false, lockY or false, lockZ or false)
    call("RemoveAnimDict", dict)
end

-- lib.disableControls: `lib.disableControls:Add(24, 25)`, then call lib.disableControls()
-- every frame; Remove/Clear take them off.
do
    local controls = {}
    local dc = {}
    function dc.Add(_, ...)
        for i = 1, select("#", ...) do
            local v = select(i, ...)
            if type(v) == "table" then
                for _, c in ipairs(v) do
                    controls[c] = (controls[c] or 0) + 1
                end
            else
                controls[v] = (controls[v] or 0) + 1
            end
        end
    end
    function dc.Remove(_, ...)
        for i = 1, select("#", ...) do
            local v = select(i, ...)
            local list = type(v) == "table" and v or { v }
            for _, c in ipairs(list) do
                if controls[c] then
                    controls[c] = controls[c] > 1 and controls[c] - 1 or nil
                end
            end
        end
    end
    function dc.Clear(_, ...)
        for i = 1, select("#", ...) do
            local v = select(i, ...)
            local list = type(v) == "table" and v or { v }
            for _, c in ipairs(list) do
                controls[c] = nil
            end
        end
    end
    function dc.isDisabled(_, control)
        return controls[control] ~= nil
    end
    lib.disableControls = setmetatable(dc, {
        __call = function()
            for c in pairs(controls) do
                call("DisableControlAction", 0, c, true)
            end
        end,
    })
end

-- lib.checkDependency(resource, minimumVersion, printMessage)
local function versionParts(v)
    local out = {}
    for n in tostring(v or ""):gmatch("%d+") do
        out[#out + 1] = tonumber(n)
    end
    return out
end

function lib.checkDependency(resource, minimumVersion, printMessage)
    local state = call("GetResourceState", resource)
    local current = call("GetResourceMetadata", resource, "version", 0)
    local ok = state == nil or state == "started" or state == "starting"
    if ok and minimumVersion and current then
        local have, need = versionParts(current), versionParts(minimumVersion)
        for i = 1, math.max(#have, #need) do
            local a, b = have[i] or 0, need[i] or 0
            if a ~= b then
                ok = a > b
                break
            end
        end
    end
    if not ok then
        local msg = ("%s requires version '%s' of '%s' (current: %s)"):format(lib.resource, tostring(minimumVersion), resource, tostring(current))
        if printMessage then
            print("^1" .. msg .. "^0")
        end
        return false, msg
    end
    return true
end

--- No update server here: a resource's version check does nothing.
function lib.versionCheck(_repository)
    return nil
end

-- Server helpers.
if isServerSide then
    -- lib.addCommand(name or names, { help, params = { { name, type, help, optional } },
    -- restricted = "group.admin" or true }, cb(source, args, raw)).
    function lib.addCommand(commandName, properties, cb)
        if type(properties) == "function" then
            cb, properties = properties, {}
        end
        properties = properties or {}
        local names = type(commandName) == "table" and commandName or { commandName }
        local params = properties.params or {}
        local restricted = properties.restricted
        for _, name in ipairs(names) do
            local handler = function(source, args, raw)
                source = tonumber(source) or 0
                if restricted and source > 0 then
                    local allowed = false
                    local groups = type(restricted) == "table" and restricted or { restricted == true and ("command." .. name) or restricted }
                    for _, g in ipairs(groups) do
                        if call("IsPlayerAceAllowed", source, g) or call("IsPlayerAceAllowed", tostring(source), g) then
                            allowed = true
                            break
                        end
                    end
                    if not allowed then
                        return
                    end
                end
                local parsed = {}
                for i, p in ipairs(params) do
                    local v = args[i]
                    if p.type == "longString" then
                        v = table.concat(args, " ", i)
                    elseif p.type == "number" then
                        v = tonumber(v)
                    elseif p.type == "playerId" then
                        v = v == "me" and source or tonumber(v)
                        if v and call("GetPlayerName", v) == nil then
                            v = nil
                        end
                    end
                    if v == nil and not p.optional then
                        local msg = ("Invalid argument %d (%s): %s"):format(i, p.name or "?", p.help or p.type or "")
                        if source > 0 and type(lib.notify) == "function" then
                            pcall(lib.notify, { type = "error", description = msg }, source)
                        else
                            print(msg)
                        end
                        return
                    end
                    parsed[p.name or i] = v
                end
                cb(source, parsed, raw)
            end
            call("RegisterCommand", name, handler, false)
        end
    end

    -- lib.triggerClientEvent(eventName, targetIds, ...): one id, -1 or a list of ids.
    function lib.triggerClientEvent(eventName, targetIds, ...)
        if type(targetIds) == "table" then
            for _, id in ipairs(targetIds) do
                TriggerClientEvent(eventName, id, ...)
            end
        else
            TriggerClientEvent(eventName, targetIds, ...)
        end
    end

    -- lib.logger(source, event, message, ...): one line in the server log.
    function lib.logger(source, event, message, ...)
        local tags = {}
        for i = 1, select("#", ...) do
            tags[#tags + 1] = tostring((select(i, ...)))
        end
        print(("[%s] %s (%s): %s%s"):format(lib.resource, tostring(event), tostring(source), tostring(message),
            #tags > 0 and (" [" .. table.concat(tags, ", ") .. "]") or ""))
    end

    -- lib.cron.new(expression, cb, { debug }): "min hour day month weekday" with *, lists,
    -- ranges and steps, or @hourly, @daily, @weekly, @monthly, @yearly. cb(task, date).
    lib.cron = {}
    local MACROS = { ["@yearly"] = "0 0 1 1 *", ["@annually"] = "0 0 1 1 *", ["@monthly"] = "0 0 1 * *",
        ["@weekly"] = "0 0 * * 0", ["@daily"] = "0 0 * * *", ["@midnight"] = "0 0 * * *", ["@hourly"] = "0 * * * *" }
    local RANGES = { { 0, 59 }, { 0, 23 }, { 1, 31 }, { 1, 12 }, { 0, 7 } }
    local function parseField(field, lo, hi)
        local set = {}
        for part in tostring(field):gmatch("[^,]+") do
            local range, step = part:match("^([^/]+)/(%d+)$")
            range = range or part
            step = tonumber(step) or 1
            local a, b
            if range == "*" or range == "?" then
                a, b = lo, hi
            else
                a, b = range:match("^(%d+)%-(%d+)$")
                a, b = tonumber(a), tonumber(b)
                if not a then
                    a = tonumber(range)
                    b = (step > 1 and part:find("/")) and hi or a
                end
            end
            if not a or a < lo or b > hi or a > b then
                return nil
            end
            for v = a, b, step do
                set[v] = true
            end
        end
        return set
    end
    function lib.cron.parse(expression)
        expression = MACROS[expression] or expression
        local fields = {}
        for f in tostring(expression):gmatch("%S+") do
            fields[#fields + 1] = f
        end
        if #fields ~= 5 then
            return nil
        end
        local out = {}
        for i = 1, 5 do
            out[i] = parseField(fields[i], RANGES[i][1], RANGES[i][2])
            if not out[i] then
                return nil
            end
        end
        if out[5][7] then
            out[5][0] = true
        end
        out.dayAny = fields[3] == "*"
        out.weekAny = fields[5] == "*"
        return out
    end
    local function dayMatches(spec, t)
        local dom, dow = spec[3][t.day], spec[5][t.wday - 1]
        if spec.dayAny or spec.weekAny then
            return dom and dow
        end
        return dom or dow
    end
    --- The next minute (timestamp) after `from` the expression matches (nil within 5 years).
    function lib.cron.getNextTime(spec, from)
        local t = (floor((from or os.time()) / 60) + 1) * 60
        for _ = 1, 5 * 366 * 2 do
            local d = os.date("*t", t)
            if not (spec[4][d.month] and dayMatches(spec, d)) then
                t = t + ((23 - d.hour) * 60 + (60 - d.min)) * 60
            elseif not spec[2][d.hour] then
                t = t + (60 - d.min) * 60
            else
                for m = d.min, 59 do
                    if spec[1][m] then
                        return t + (m - d.min) * 60
                    end
                end
                t = t + (60 - d.min) * 60
            end
        end
    end
    local Task = {}
    Task.__index = Task
    function Task:stop()
        self.isActive = false
    end
    function Task:run()
        self.isActive = true
        local task = self
        createThread(function()
            while task.isActive do
                local nextTime = lib.cron.getNextTime(task.spec)
                if not nextTime then
                    task.isActive = false
                    return
                end
                task.nextTime = nextTime
                while task.isActive and os.time() < nextTime do
                    wait(math.min(60000, math.max(500, (nextTime - os.time()) * 1000)))
                end
                if task.isActive then
                    local ok, err = pcall(task.cb, task, os.date("*t", nextTime))
                    if not ok then
                        print(("^1cron task %d failed: %s^0"):format(task.id, tostring(err)))
                    end
                end
            end
        end)
    end
    function Task:getNextTime()
        return self.nextTime or lib.cron.getNextTime(self.spec)
    end
    local nextTaskId = 0
    function lib.cron.new(expression, cb, options)
        local spec = lib.cron.parse(expression)
        if not spec then
            error(("invalid cron expression '%s'"):format(tostring(expression)), 2)
        end
        nextTaskId = nextTaskId + 1
        local task = setmetatable({ id = nextTaskId, expression = expression, spec = spec, cb = cb,
            debug = options and options.debug }, Task)
        if createThread and wait then
            task:run()
        end
        return task
    end
end

-- Menus (ox_lib lib.registerMenu / showMenu / hideMenu) drawn as an americasm-lib list.
if isClientVm then
    local menus, openMenuId = {}, nil
    function lib.registerMenu(data, cb)
        if type(data) ~= "table" or type(data.id) ~= "string" then
            error("lib.registerMenu requires a table with a string 'id'", 2)
        end
        data.cb = cb
        menus[data.id] = data
        return true
    end
    function lib.setMenuOptions(id, options, index)
        local m = menus[id]
        if not m then
            return false
        end
        if index then
            m.options[index] = options
        else
            m.options = options
        end
        return true
    end
    function lib.getOpenMenu()
        return openMenuId
    end
    function lib.showMenu(id, startIndex)
        local m = menus[id]
        if not m then
            return false
        end
        local opts = {}
        for i, o in ipairs(m.options or {}) do
            local label = tostring(o.label or ("Option " .. i))
            if type(o.values) == "table" then
                local v = o.values[o.defaultIndex or 1]
                label = label .. ": " .. tostring(type(v) == "table" and (v.label or v[1]) or v)
            elseif o.checked ~= nil then
                label = label .. (o.checked and " [x]" or " [ ]")
            end
            opts[i] = {
                title = label,
                description = o.description,
                disabled = o.disabled,
                onSelect = function()
                    openMenuId = nil
                    if o.checked ~= nil then
                        o.checked = not o.checked
                        if type(m.onCheck) == "function" then
                            pcall(m.onCheck, i, o.checked, o.args)
                        end
                    end
                    if type(m.onSelected) == "function" then
                        pcall(m.onSelected, i, o.defaultIndex, o.args)
                    end
                    if type(m.cb) == "function" then
                        pcall(m.cb, i, o.defaultIndex, o.args)
                    end
                    if o.close == false then
                        lib.showMenu(id, i)
                    end
                end,
            }
        end
        lib.registerContext({
            id = "__menu:" .. id,
            title = m.title or id,
            options = opts,
            onExit = function()
                openMenuId = nil
                if type(m.onClose) == "function" then
                    pcall(m.onClose, "Escape")
                end
            end,
        })
        openMenuId = id
        return lib.showContext("__menu:" .. id)
    end
    function lib.hideMenu(onExit)
        local id = openMenuId
        openMenuId = nil
        lib.hideContext(false)
        if onExit and id and menus[id] and type(menus[id].onClose) == "function" then
            pcall(menus[id].onClose)
        end
        return true
    end

    -- Vehicle properties: model, plate, colours, mods, extras, livery, neon and condition
    -- through whatever vehicle natives exist; unknown fields are skipped.
    function lib.getVehicleProperties(vehicle)
        if not vehicle or vehicle == 0 or call("DoesEntityExist", vehicle) == false then
            return nil
        end
        local props = { model = call("GetEntityModel", vehicle), plate = call("GetVehicleNumberPlateText", vehicle) }
        local primary, secondary = call("GetVehicleColours", vehicle)
        props.color1, props.color2 = primary, secondary
        local pearl, wheels = call("GetVehicleExtraColours", vehicle)
        props.pearlescentColor, props.wheelColor = pearl, wheels
        props.plateIndex = call("GetVehicleNumberPlateTextIndex", vehicle)
        props.bodyHealth = call("GetVehicleBodyHealth", vehicle)
        props.engineHealth = call("GetVehicleEngineHealth", vehicle)
        props.tankHealth = call("GetVehiclePetrolTankHealth", vehicle)
        props.fuelLevel = call("GetVehicleFuelLevel", vehicle)
        props.dirtLevel = call("GetVehicleDirtLevel", vehicle)
        props.windowTint = call("GetVehicleWindowTint", vehicle)
        props.livery = call("GetVehicleLivery", vehicle)
        props.wheels = call("GetVehicleWheelType", vehicle)
        local modNames = { [0] = "modSpoilers", "modFrontBumper", "modRearBumper", "modSideSkirt", "modExhaust",
            "modFrame", "modGrille", "modHood", "modFender", "modRightFender", "modRoof", "modEngine", "modBrakes",
            "modTransmission", "modHorns", "modSuspension", "modArmor", [23] = "modFrontWheels", [24] = "modBackWheels" }
        for index, name in pairs(modNames) do
            props[name] = call("GetVehicleMod", vehicle, index)
        end
        props.modTurbo = call("IsToggleModOn", vehicle, 18)
        props.modXenon = call("IsToggleModOn", vehicle, 22)
        props.extras = {}
        for id = 0, 20 do
            if call("DoesExtraExist", vehicle, id) then
                props.extras[tostring(id)] = call("IsVehicleExtraTurnedOn", vehicle, id) and 0 or 1
            end
        end
        props.neonEnabled = {}
        for i = 0, 3 do
            props.neonEnabled[i + 1] = call("IsVehicleNeonLightEnabled", vehicle, i) or false
        end
        props.neonColor = { call("GetVehicleNeonLightsColour", vehicle) }
        return props
    end

    function lib.setVehicleProperties(vehicle, props, fixVehicle)
        if not vehicle or vehicle == 0 or type(props) ~= "table" then
            return false
        end
        if props.plate then
            call("SetVehicleNumberPlateText", vehicle, props.plate)
        end
        if props.plateIndex then
            call("SetVehicleNumberPlateTextIndex", vehicle, props.plateIndex)
        end
        if props.color1 or props.color2 then
            local p, s = call("GetVehicleColours", vehicle)
            call("SetVehicleColours", vehicle, type(props.color1) == "number" and props.color1 or p or 0,
                type(props.color2) == "number" and props.color2 or s or 0)
        end
        if props.pearlescentColor or props.wheelColor then
            local p, w = call("GetVehicleExtraColours", vehicle)
            call("SetVehicleExtraColours", vehicle, props.pearlescentColor or p or 0, props.wheelColor or w or 0)
        end
        if props.bodyHealth then
            call("SetVehicleBodyHealth", vehicle, props.bodyHealth + 0.0)
        end
        if props.engineHealth then
            call("SetVehicleEngineHealth", vehicle, props.engineHealth + 0.0)
        end
        if props.tankHealth then
            call("SetVehiclePetrolTankHealth", vehicle, props.tankHealth + 0.0)
        end
        if props.fuelLevel then
            call("SetVehicleFuelLevel", vehicle, props.fuelLevel + 0.0)
        end
        if props.dirtLevel then
            call("SetVehicleDirtLevel", vehicle, props.dirtLevel + 0.0)
        end
        if props.windowTint then
            call("SetVehicleWindowTint", vehicle, props.windowTint)
        end
        if props.wheels then
            call("SetVehicleWheelType", vehicle, props.wheels)
        end
        if props.livery then
            call("SetVehicleLivery", vehicle, props.livery)
        end
        call("SetVehicleModKit", vehicle, 0)
        local modIdx = { modSpoilers = 0, modFrontBumper = 1, modRearBumper = 2, modSideSkirt = 3, modExhaust = 4,
            modFrame = 5, modGrille = 6, modHood = 7, modFender = 8, modRightFender = 9, modRoof = 10, modEngine = 11,
            modBrakes = 12, modTransmission = 13, modHorns = 14, modSuspension = 15, modArmor = 16,
            modFrontWheels = 23, modBackWheels = 24 }
        for name, index in pairs(modIdx) do
            if props[name] then
                call("SetVehicleMod", vehicle, index, props[name], false)
            end
        end
        if props.modTurbo ~= nil then
            call("ToggleVehicleMod", vehicle, 18, props.modTurbo)
        end
        if props.modXenon ~= nil then
            call("ToggleVehicleMod", vehicle, 22, props.modXenon)
        end
        if type(props.extras) == "table" then
            for id, off in pairs(props.extras) do
                call("SetVehicleExtra", vehicle, tonumber(id), off == 1)
            end
        end
        if type(props.neonEnabled) == "table" then
            for i = 1, 4 do
                if props.neonEnabled[i] ~= nil then
                    call("SetVehicleNeonLightEnabled", vehicle, i - 1, props.neonEnabled[i])
                end
            end
        end
        if type(props.neonColor) == "table" and #props.neonColor == 3 then
            call("SetVehicleNeonLightsColour", vehicle, props.neonColor[1], props.neonColor[2], props.neonColor[3])
        end
        if fixVehicle then
            call("SetVehicleFixed", vehicle)
        end
        return true
    end
end

return lib
