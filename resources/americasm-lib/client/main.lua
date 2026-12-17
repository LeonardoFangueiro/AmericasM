-- Client-side developer toolkit: async TriggerCallback, [E] interaction zones, and toast/help wrappers.

local nextReqId = 1
local clockMs = 0
local MAX_PENDING_CALLBACKS = 256
local MAX_COMPLETED_RESULTS = 256
local DEFAULT_CALLBACK_TIMEOUT_MS = 10000

local pendingCallbacks = {}
local pendingOrder = {}
local pendingHead = 1
local pendingTail = 0
local pendingCount = 0

local completedResults = {}
local completedOrder = {}
local completedHead = 1
local completedTail = 0
local completedCount = 0

local interactZones = {}

local function getCallbackTimeoutMs()
    local configured = CtaLibConfig and tonumber(CtaLibConfig.callbackTimeoutMs) or DEFAULT_CALLBACK_TIMEOUT_MS
    if configured < 100 then
        return 100
    end
    return math.floor(configured)
end

local function getResultTtlMs()
    local configured = CtaLibConfig and tonumber(CtaLibConfig.callbackResultTtlMs) or getCallbackTimeoutMs()
    if configured < 100 then
        return 100
    end
    return math.floor(configured)
end

local function compactPendingQueue()
    if pendingCount <= 0 then
        pendingOrder = {}
        pendingHead = 1
        pendingTail = 0
        pendingCount = 0
    end
end

local function compactCompletedQueue()
    if completedCount <= 0 then
        completedOrder = {}
        completedHead = 1
        completedTail = 0
        completedCount = 0
    end
end

local function evictOldestPending()
    while pendingHead <= pendingTail do
        local oldId = pendingOrder[pendingHead]
        pendingOrder[pendingHead] = nil
        pendingHead = pendingHead + 1
        if oldId ~= nil and pendingCallbacks[oldId] ~= nil then
            pendingCallbacks[oldId] = nil
            pendingCount = pendingCount - 1
            break
        end
    end
    compactPendingQueue()
end

local function evictOldestCompleted()
    while completedHead <= completedTail do
        local oldId = completedOrder[completedHead]
        completedOrder[completedHead] = nil
        completedHead = completedHead + 1
        if oldId ~= nil and completedResults[oldId] ~= nil then
            completedResults[oldId] = nil
            completedCount = completedCount - 1
            break
        end
    end
    compactCompletedQueue()
end

local function pruneCallbacks(now)
    while pendingHead <= pendingTail do
        local id = pendingOrder[pendingHead]
        local entry = id ~= nil and pendingCallbacks[id] or nil
        if entry == nil then
            pendingOrder[pendingHead] = nil
            pendingHead = pendingHead + 1
        elseif now >= entry.expiresAtMs then
            pendingOrder[pendingHead] = nil
            pendingHead = pendingHead + 1
            pendingCallbacks[id] = nil
            pendingCount = pendingCount - 1
        else
            break
        end
    end
    compactPendingQueue()

    while completedHead <= completedTail do
        local id = completedOrder[completedHead]
        local entry = id ~= nil and completedResults[id] or nil
        if entry == nil then
            completedOrder[completedHead] = nil
            completedHead = completedHead + 1
        elseif now >= entry.expiresAtMs then
            completedOrder[completedHead] = nil
            completedHead = completedHead + 1
            completedResults[id] = nil
            completedCount = completedCount - 1
        else
            break
        end
    end
    compactCompletedQueue()
end

local function clearCallbacks()
    pendingCallbacks = {}
    pendingOrder = {}
    pendingHead = 1
    pendingTail = 0
    pendingCount = 0
    completedResults = {}
    completedOrder = {}
    completedHead = 1
    completedTail = 0
    completedCount = 0
end

if type(OnTick) == "function" then
    OnTick(function(dtMs)
        local delta = tonumber(dtMs) or 0
        if delta > 0 then
            clockMs = clockMs + delta
        end
        if pendingCount > 0 or completedCount > 0 then
            pruneCallbacks(clockMs)
        end
    end)
end

local function notifyClient(text)
    local msg = CtaLib.Trim(tostring(text or ""))
    if msg == "" then
        return false
    end
    if ShowNotification then
        ShowNotification(msg)
    end
    print("[Notify] " .. msg)
    return true
end

local function showHelpClient(text)
    local msg = CtaLib.Trim(tostring(text or ""))
    if msg == "" then
        return false
    end
    if ShowHelpText then
        ShowHelpText(msg)
    end
    return true
end

local function triggerCallback(name, ...)
    local key = CtaLib.Trim(name)
    if key == "" then
        return 0
    end
    pruneCallbacks(clockMs)
    while pendingCount >= MAX_PENDING_CALLBACKS do
        evictOldestPending()
    end
    local reqId = nextReqId
    nextReqId = nextReqId + 1
    local args = { ... }
    pendingCallbacks[reqId] = {
        name = key,
        createdAtMs = clockMs,
        expiresAtMs = clockMs + getCallbackTimeoutMs(),
    }
    pendingTail = pendingTail + 1
    pendingOrder[pendingTail] = reqId
    pendingCount = pendingCount + 1
    TriggerServerEvent("cta:lib:callbackRequest", reqId, key, args)
    return reqId
end

local function registerInteractZone(id, x, y, z, radius, prompt, eventName)
    local key = CtaLib.Trim(id)
    if key == "" then
        return false
    end
    interactZones[key] = {
        id = key,
        x = tonumber(x) or 0.0,
        y = tonumber(y) or 0.0,
        z = tonumber(z) or 0.0,
        radius = CtaLib.Clamp(radius or CtaLibConfig.defaultInteractRadius, 0.5, 50.0),
        prompt = CtaLib.Trim(prompt or "[E] Interact"),
        eventName = CtaLib.Trim(eventName or ""),
    }
    return true
end

local function findNearestZone(px, py, pz)
    local best = nil
    local bestDist = 1e9
    for _, zone in pairs(interactZones) do
        local d = CtaLib.Distance3D(px, py, pz, zone.x, zone.y, zone.z)
        if d <= zone.radius and d < bestDist then
            best = zone
            bestDist = d
        end
    end
    return best
end

RegisterKeyMapping("+cta_lib_interact", "Interact With Nearby Point", "keyboard", CtaLibConfig.defaultInteractKey)

RegisterCommand("+cta_lib_interact", function(src, args)
    if not GetPlayerCoords then
        return
    end
    local px, py, pz = GetPlayerCoords(src or 0)
    if px == nil then
        return
    end
    local zone = findNearestZone(px, py, pz)
    if zone ~= nil then
        showHelpClient(zone.prompt)
        if zone.eventName ~= "" then
            TriggerEvent(zone.eventName, zone.id)
        end
    end
end, false)

RegisterNetEvent("cta:lib:callbackResponse", function(reqId, ok, result)
    pruneCallbacks(clockMs)
    local id = tonumber(reqId)
    if id == nil or id <= 0 or pendingCallbacks[id] == nil then
        return
    end
    pendingCallbacks[id] = nil
    pendingCount = pendingCount - 1
    compactPendingQueue()
    while completedCount >= MAX_COMPLETED_RESULTS do
        evictOldestCompleted()
    end
    completedResults[id] = {
        ok = (ok == true),
        result = result,
        completedAtMs = clockMs,
        expiresAtMs = clockMs + getResultTtlMs(),
    }
    completedTail = completedTail + 1
    completedOrder[completedTail] = id
    completedCount = completedCount + 1
end)

RegisterNetEvent("cta:lib:notify", function(text)
    notifyClient(text)
    if type(SendNUIMessage) == "function" then
        pcall(SendNUIMessage, {
            action = "notify",
            data = { description = tostring(text or ""), type = "info", duration = 4000 },
        })
    end
end)

-- Shared Flat Industrial NUI bridge for all resources importing `@americasm-lib/init.lua`
AddEventHandler("americasm:lib:nui:send", function(action, data)
    if type(SendNUIMessage) == "function" then
        pcall(SendNUIMessage, {
            action = tostring(action or ""),
            data = type(data) == "table" and data or {},
        })
    end
end)

-- Set when a lib UI asks for focus; the reply callbacks below use it to not take focus away from
-- a UI that the reply's own handler just opened (e.g. a radial item opening an alert dialog).
local focusAskedDuringReply = false
local libFocusOwned = false

AddEventHandler("americasm:lib:nui:focus", function(hasFocus, hasCursor, keepInput)
    if hasFocus == true then
        focusAskedDuringReply = true
        libFocusOwned = true
    else
        libFocusOwned = false
    end
    if type(SetNuiFocus) == "function" then
        pcall(SetNuiFocus, hasFocus == true, hasCursor == true)
    end
    if type(SetNuiFocusKeepInput) == "function" then
        pcall(SetNuiFocusKeepInput, keepInput == true)
    end
end)

if type(RegisterNUICallback) == "function" then
    local function releaseLibFocus()
        if type(SetNuiFocus) == "function" then
            pcall(SetNuiFocus, false, false)
        end
        if type(SetNuiFocusKeepInput) == "function" then
            pcall(SetNuiFocusKeepInput, false)
        end
    end

    -- Delivers a reply, then releases focus unless its handler opened another lib UI.
    local function replyThenRelease(kind, data)
        focusAskedDuringReply = false
        TriggerEvent("americasm:lib:nui:reply", kind, data or {})
        if not focusAskedDuringReply then
            releaseLibFocus()
        end
    end

    RegisterNUICallback("lib:contextSelect", function(data, cb)
        releaseLibFocus()
        TriggerEvent("americasm:lib:nui:reply", "contextSelect", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:contextBack", function(data, cb)
        TriggerEvent("americasm:lib:nui:reply", "contextBack", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:contextClose", function(data, cb)
        releaseLibFocus()
        TriggerEvent("americasm:lib:nui:reply", "contextClose", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:progressComplete", function(data, cb)
        TriggerEvent("americasm:lib:nui:reply", "progressComplete", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:skillCheckResult", function(data, cb)
        releaseLibFocus()
        TriggerEvent("americasm:lib:nui:reply", "skillCheckResult", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:inputSubmit", function(data, cb)
        releaseLibFocus()
        TriggerEvent("americasm:lib:nui:reply", "inputSubmit", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:inputCancel", function(data, cb)
        releaseLibFocus()
        TriggerEvent("americasm:lib:nui:reply", "inputCancel", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:alertResult", function(data, cb)
        replyThenRelease("alertResult", data)
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:radialSelect", function(data, cb)
        replyThenRelease("radialSelect", data)
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:radialClose", function(data, cb)
        replyThenRelease("radialClose", data)
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:targetSelect", function(data, cb)
        releaseLibFocus()
        TriggerEvent("americasm:lib:nui:reply", "targetSelect", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:targetClose", function(data, cb)
        releaseLibFocus()
        TriggerEvent("americasm:lib:nui:reply", "targetClose", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)
end

exports("TriggerCallback", function(name, ...)
    return triggerCallback(name, ...)
end)

exports("GetCallbackResult", function(reqId)
    pruneCallbacks(clockMs)
    local id = tonumber(reqId)
    if id == nil or id <= 0 then
        return nil
    end
    local entry = completedResults[id]
    if entry == nil then
        return nil
    end
    completedResults[id] = nil
    completedCount = completedCount - 1
    compactCompletedQueue()
    return {
        ok = entry.ok,
        result = entry.result,
    }
end)

exports("GetCallbackStats", function()
    pruneCallbacks(clockMs)
    return {
        pending = pendingCount,
        completed = completedCount,
    }
end)

exports("RegisterInteractZone", function(id, x, y, z, radius, prompt, eventName)
    return registerInteractZone(id, x, y, z, radius, prompt, eventName)
end)

exports("RemoveInteractZone", function(id)
    local key = CtaLib.Trim(id)
    if interactZones[key] ~= nil then
        interactZones[key] = nil
        return true
    end
    return false
end)

exports("FindNearestZone", function(px, py, pz)
    return findNearestZone(px, py, pz)
end)

exports("Notify", function(text)
    return notifyClient(text)
end)

exports("HelpText", function(text)
    return showHelpClient(text)
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-lib" then
        print("americasm-lib client toolkit ready")
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-lib" then
        clearCallbacks()
        interactZones = {}
        if libFocusOwned then
            libFocusOwned = false
            if type(SetNuiFocus) == "function" then
                pcall(SetNuiFocus, false, false)
            end
            if type(SetNuiFocusKeepInput) == "function" then
                pcall(SetNuiFocusKeepInput, false)
            end
        end
    end
end)

-- Checks of the pure-logic helpers (`americasm-cli test resources/americasm-lib`).
exports("SelfTest", function()
    local checks, failures = 0, {}
    local function check(ok, what)
        checks = checks + 1
        if not ok then
            failures[#failures + 1] = what
        end
    end

    -- lib.points: enter, nearby, closest, exit, remove.
    lib.points.clear()
    local log = {}
    local a = lib.points.new({
        coords = { x = 0, y = 0, z = 0 },
        distance = 5,
        label = "a",
        onEnter = function(p) log[#log + 1] = "enter:" .. p.label end,
        onExit = function(p) log[#log + 1] = "exit:" .. p.label end,
        nearby = function(p) log[#log + 1] = "near:" .. p.label end,
    })
    local b = lib.points.new({ coords = { x = 3, y = 0, z = 0 }, distance = 2, label = "b" })
    check(a ~= nil and b ~= nil and a.label == "a", "points.new keeps fields")
    check(lib.points.new({ coords = { x = 0, y = 0, z = 0 }, distance = -1 }) == nil, "bad distance refused")
    lib.points.step(20, 0, 0)
    check(#log == 0 and lib.points.getClosestPoint() == nil, "far away: nothing")
    lib.points.step(1, 0, 0)
    check(log[1] == "enter:a" and log[2] == "near:a", "enter then nearby")
    check(lib.points.getClosestPoint() == a and a.isClosest, "closest is a")
    lib.points.step(2.6, 0, 0)
    check(lib.points.getClosestPoint() == b and not a.isClosest, "closest moves to b")
    check(#lib.points.getNearbyPoints() == 2, "inside both")
    check(math.abs(a.currentDistance - 2.6) < 1e-6, "currentDistance")
    lib.points.step(9, 0, 0)
    check(log[#log] == "exit:a", "exit when leaving")
    lib.points.step(1, 0, 0)
    check(a:remove() and log[#log] == "exit:a", "remove while inside exits")
    check(lib.points.count() == 1, "count after remove")
    lib.points.clear()
    check(lib.points.count() == 0, "clear")

    -- lib.timer: runs out, pause holds, restart, force end.
    local ended = 0
    local t = lib.timer(1000, function() ended = ended + 1 end, false)
    check(t:isPaused() and t:getTimeLeft() == 1000, "not started")
    t:play(0)
    lib.timers.step(500)
    check(ended == 0 and t:getTimeLeft(nil, 500) == 500, "half way")
    t:pause(500)
    lib.timers.step(5000)
    check(ended == 0 and t:getTimeLeft() == 500, "paused holds")
    t:play(6000)
    check(t:getTimeLeft("s", 6250) == 0.25, "seconds format")
    lib.timers.step(6500)
    check(ended == 1 and t:hasEnded(), "ends after the rest")
    t:restart(10000)
    t:forceEnd(false)
    check(ended == 1 and t:hasEnded(), "force end without onEnd")
    check(lib.timer(-5) == nil, "negative length refused")

    -- lib.addKeybind: press/release once each, disable, duplicate names.
    local presses, releases = 0, 0
    local kb = lib.addKeybind({
        name = "libselftest_kb",
        description = "lib self test",
        defaultKey = "F7",
        onPressed = function() presses = presses + 1 end,
        onReleased = function() releases = releases + 1 end,
    })
    check(kb ~= nil and lib.getKeybind("libselftest_kb") == kb, "keybind made")
    check(lib.addKeybind({ name = "libselftest_kb" }) == nil, "duplicate name refused")
    check(lib.addKeybind({ name = "bad name!" }) == nil, "bad name refused")
    kb:_press()
    kb:_press()
    check(presses == 1 and kb.isPressed, "press once while held")
    kb:_release()
    kb:_release()
    check(releases == 1 and not kb.isPressed, "release once")
    kb:_press()
    kb:disable(true)
    check(releases == 2 and kb:isDisabled(), "disable releases a held key")
    kb:_press()
    check(presses == 2, "disabled ignores presses")

    -- lib.registerRadial / showRadial: submenu, back, select, close.
    local picked = nil
    check(lib.registerRadial({ id = "st_main", items = {
        { label = "Car", menu = "st_car" },
        { label = "Wave", onSelect = function(args) picked = args end, args = "wave" },
    } }), "radial registered")
    lib.registerRadial({ id = "st_car", items = { { label = "Lock", onSelect = function() picked = "lock" end } } })
    check(lib.registerRadial({ items = {} }) == false, "radial without id refused")
    check(lib.showRadial("st_main") and lib.getOpenRadial() == "st_main", "radial open")
    lib._handleRadialReply("radialSelect", { id = "st_main", index = 1 })
    check(lib.getOpenRadial() == "st_car", "submenu opens")
    lib._handleRadialReply("radialClose", { id = "st_car" })
    check(lib.getOpenRadial() == "st_main", "back returns to the parent")
    lib._handleRadialReply("radialSelect", { id = "st_main", index = 2 })
    check(picked == "wave" and lib.getOpenRadial() == nil, "select runs onSelect and closes")
    lib.showRadial("st_main")
    lib._handleRadialReply("radialSelect", { id = "st_other", index = 2 })
    check(lib.getOpenRadial() == "st_main", "reply for another menu ignored")
    check(lib.hideRadial() and lib.getOpenRadial() == nil, "hide")

    -- lib.alertDialog: closing it answers "cancel".
    local answer = nil
    check(type(lib.alertDialog({ header = "Sure?", content = "Line 1\nLine 2", cancel = true }, function(r) answer = r end)) == "number", "alert opens")
    check(lib.closeAlertDialog() and answer == "cancel", "close answers cancel")
    check(lib.closeAlertDialog() == false, "nothing to close")

    return { ok = #failures == 0, checks = checks, failures = failures }
end)

-- Checks of the ox_lib-style helpers on the client.
exports("OxSelfTest", function()
    local checks, failures = 0, {}
    local function check(ok, what)
        checks = checks + 1
        if not ok then
            failures[#failures + 1] = what
        end
    end
    -- disableControls keeps a count per control
    lib.disableControls:Add(24, 25)
    lib.disableControls:Add({ 24 })
    lib.disableControls:Remove(24)
    check(lib.disableControls:isDisabled(24) and lib.disableControls:isDisabled(25), "disableControls counts")
    lib.disableControls:Clear(24, 25)
    check(not lib.disableControls:isDisabled(24), "disableControls clear")
    lib.disableControls()

    -- menus open as a list and run the callback with the picked index
    local picked, closed = nil, false
    lib.registerMenu({
        id = "oxst_menu",
        title = "Test",
        options = { { label = "One", args = { n = 1 } }, { label = "Two", checked = false } },
        onClose = function() closed = true end,
    }, function(selected, _scroll, args) picked = { selected, args } end)
    check(lib.showMenu("oxst_menu") and lib.getOpenMenu() == "oxst_menu", "menu opens")
    lib._handleNuiReply("contextSelect", { caller = lib.resource, id = "__menu:oxst_menu", index = 1 })
    check(picked and picked[1] == 1 and picked[2].n == 1 and lib.getOpenMenu() == nil, "menu select")
    lib.showMenu("oxst_menu")
    check(lib.hideMenu(true) and closed and lib.getOpenMenu() == nil, "menu hide runs onClose")

    -- cache and getClosest* with no game answer quietly
    check(type(cache) == "table" and type(lib.onCache) == "function", "cache global")
    check(lib.getClosestVehicle({ x = 0, y = 0, z = 0 }, 5.0) == nil, "no vehicles nearby")
    check(type(lib.getNearbyPlayers({ x = 0, y = 0, z = 0 }, 5.0)) == "table", "nearby players list")
    check(type(lib.raycast.cam) == "function" and type(lib.playAnim) == "function", "raycast and playAnim")
    check(lib.requestAnimDict("mp_common") == "mp_common", "request returns the asset")
    check(lib.getVehicleProperties(0) == nil, "no properties of no vehicle")
    return { ok = #failures == 0, checks = checks, failures = failures }
end)
