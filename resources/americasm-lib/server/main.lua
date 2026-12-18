-- Server-side developer toolkit: async server<->client callbacks & notification helpers.

local registeredCallbacks = {}
local callbackCount = 0

local function registerCallback(name, handler)
    local key = CtaLib.Trim(name)
    if key == "" or type(handler) ~= "function" then
        return false
    end
    if registeredCallbacks[key] == nil then
        callbackCount = callbackCount + 1
    end
    registeredCallbacks[key] = handler
    return true
end

local MAX_CALLBACK_ARGS = 16

local function invokeCallback(name, src, args)
    local key = CtaLib.Trim(name)
    local handler = registeredCallbacks[key]
    if type(handler) ~= "function" then
        return false, "unknown callback: " .. key
    end
    local argList = type(args) == "table" and args or {}
    local argCount = math.min(#argList, MAX_CALLBACK_ARGS)
    local ok, result = pcall(handler, src, table.unpack(argList, 1, argCount))
    if not ok then
        return false, tostring(result)
    end
    return true, result
end

-- Built-in server info callback so clients and tests always have a baseline health callback.
registerCallback("cta:lib:serverInfo", function(src)
    return {
        city = CtaLibConfig.cityName,
        players = GetPlayersCount(),
        caller = src,
        timestamp = os.time(),
    }
end)

RegisterNetEvent("cta:lib:callbackRequest", function(reqId, name, args)
    local src = source
    if not src or src <= 0 then
        return
    end
    local id = tonumber(reqId) or 0
    if type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("lib:callback", src, 20, 10) then
        TriggerClientEvent("cta:lib:callbackResponse", src, id, false, "rate limited")
        return
    end
    local ok, result = invokeCallback(name, src, args)
    if not ok then
        -- Keep Lua error text (file/line) server-side; the client only gets a generic message.
        print("[americasm-lib] callback request from #" .. tostring(src) .. " failed: " .. tostring(result))
        result = "callback failed"
    end
    TriggerClientEvent("cta:lib:callbackResponse", src, id, ok, result)
end)

exports("RegisterCallback", function(name, handler)
    return registerCallback(name, handler)
end)

exports("InvokeCallback", function(name, src, args)
    local ok, result = invokeCallback(name, tonumber(src) or 0, args)
    return { ok = ok, result = result }
end)

exports("HasCallback", function(name)
    return registeredCallbacks[CtaLib.Trim(name)] ~= nil
end)

exports("GetCallbackCount", function()
    return callbackCount
end)

exports("Notify", function(target, message)
    local clean = CtaLib.Trim(tostring(message or ""))
    if clean == "" then
        return false
    end
    TriggerClientEvent("cta:lib:notify", tonumber(target) or -1, clean)
    return true
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-lib" then
        GlobalState.cta_lib_ready = true
        print("americasm-lib server toolkit ready (" .. tostring(callbackCount) .. " callbacks registered)")
    end
end)

-- Checks of the ox_lib-style helpers on the server (`americasm-cli test resources/americasm-lib`).
exports("OxSelfTest", function()
    local checks, failures = 0, {}
    local function check(ok, what)
        checks = checks + 1
        if not ok then
            failures[#failures + 1] = what
        end
    end

    -- lib.string.random
    local s = lib.string.random("1A.a^-", 8)
    check(#s == 8 and s:sub(1, 1):match("%d") and s:sub(2, 2):match("%u") and s:sub(4, 4):match("%l")
        and s:sub(5, 5) == "-", "string.random follows the pattern")

    -- lib.class with super and private
    local Animal = lib.class("Animal")
    function Animal:constructor(name)
        self.name = name
        self.private.secret = 1
    end
    function Animal:speak()
        return self.name .. " makes a sound"
    end
    local Dog = lib.class("Dog", Animal)
    function Dog:constructor(name)
        self:super(name)
        self.kind = "dog"
    end
    function Dog:speak()
        return self.name .. " barks"
    end
    local d = Dog:new("Rex")
    check(d.name == "Rex" and d.kind == "dog" and d.private.secret == 1, "class constructor and super")
    check(d:speak() == "Rex barks" and Animal:new("Cat"):speak() == "Cat makes a sound", "class methods")
    check(d:isClass(Animal) and not Animal:new("x"):isClass(Dog), "isClass")

    -- lib.array
    local a = lib.array:new(1, 2, 3, 4)
    check(a:map(function(v) return v * 2 end):join() == "2,4,6,8", "array map/join")
    check(#a:filter(function(v) return v % 2 == 0 end) == 2, "array filter")
    check(a:reduce(function(acc, v) return acc + v end) == 10, "array reduce")
    check(a:find(function(v) return v > 2 end) == 3 and a:findIndex(function(v) return v > 2 end) == 3, "array find")
    check(a:indexOf(4) == 4 and a:includes(2) and not a:includes(9), "array indexOf/includes")
    check(a:slice(2, 3):join() == "2,3" and a:slice(-2):join() == "3,4", "array slice")
    a:push(5)
    check(a:pop() == 5 and a:shift() == 1 and a:unshift(0) == 4 and a[1] == 0, "array push/pop/shift/unshift")
    check(lib.array.isArray({ 1, 2 }) and not lib.array.isArray({ x = 1 }), "array isArray")

    -- lib.getRelativeCoords
    local r = lib.getRelativeCoords({ x = 10, y = 0, z = 0 }, 90.0, { x = 0, y = 1, z = 2 })
    check(math.abs(r.x - 9) < 1e-6 and math.abs(r.y) < 1e-6 and r.z == 2, "relative coords turn with heading")

    -- lib.grid
    local e1 = { coords = { x = 10, y = 10, z = 0 }, radius = 5 }
    local e2 = { coords = { x = 5000, y = 5000, z = 0 }, radius = 5 }
    lib.grid.addEntry(e1)
    lib.grid.addEntry(e2)
    local near = lib.grid.getNearbyEntries({ x = 0, y = 0, z = 0 })
    check(#near == 1 and near[1] == e1, "grid finds nearby entries only")
    check(lib.grid.removeEntry(e1) and #lib.grid.getNearbyEntries({ x = 0, y = 0, z = 0 }) == 0, "grid remove")
    lib.grid.removeEntry(e2)

    -- lib.waitFor returns at once when the value is there
    check(lib.waitFor(function() return 7 end) == 7, "waitFor")

    -- lib.cron parsing and next run time
    check(lib.cron.parse("*/15 * * * *") ~= nil and lib.cron.parse("61 * * * *") == nil, "cron parse")
    check(lib.cron.parse("@daily") ~= nil and lib.cron.parse("bad") == nil, "cron macros")
    local base = os.time({ year = 2030, month = 1, day = 1, hour = 10, min = 7, sec = 0 })
    local nxt = os.date("*t", lib.cron.getNextTime(lib.cron.parse("*/15 * * * *"), base))
    check(nxt.hour == 10 and nxt.min == 15, "cron next quarter hour")
    nxt = os.date("*t", lib.cron.getNextTime(lib.cron.parse("30 4 * * 1"), base)) -- Mondays 04:30
    check(nxt.wday == 2 and nxt.hour == 4 and nxt.min == 30 and nxt.day == 7, "cron next Monday")
    check(lib.cron.getNextTime(lib.cron.parse("0 0 30 2 *"), base) == nil, "cron never-matching date ends")

    -- lib.checkDependency / versionCheck / logger / addCommand exist
    check(lib.checkDependency("americasm-lib") == true, "checkDependency on a running resource")
    check(lib.versionCheck("x/y") == nil, "versionCheck is a no-op")
    check(type(lib.addCommand) == "function" and type(lib.triggerClientEvent) == "function"
        and type(lib.logger) == "function", "server helpers")
    check(type(cache) == "table" and cache.resource == lib.resource, "cache.resource")
    return { ok = #failures == 0, checks = checks, failures = failures }
end)
