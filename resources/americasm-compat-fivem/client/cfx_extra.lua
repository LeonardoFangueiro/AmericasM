-- FiveM client names added for the 4.0 parity push (team/40p-cli).
-- Batch 1: the entity finders (FindFirst/FindNext/EndFind for peds, vehicles, objects and
-- pickups) over the entities this client knows (Compat.GetGamePool), and GetCurrentGameName.

local finders = {}
local nextFinder = 1

local function startFind(pool)
    local list = Compat.GetGamePool(pool)
    if #list == 0 then
        return -1, 0
    end
    local handle = nextFinder
    nextFinder = nextFinder + 1
    finders[handle] = { list = list, index = 1 }
    return handle, list[1]
end

local function stepFind(handle)
    local f = finders[handle]
    if not f then
        return false, 0
    end
    f.index = f.index + 1
    local entity = f.list[f.index]
    if entity == nil then
        return false, 0
    end
    return true, entity
end

local function endFind(handle)
    finders[handle] = nil
end

--- Open finders (for tests).
function Compat.OpenFinderCount()
    local n = 0
    for _ in pairs(finders) do
        n = n + 1
    end
    return n
end

Compat.FindFirstPed = function() return startFind("CPed") end
Compat.FindNextPed = stepFind
Compat.EndFindPed = endFind
Compat.FindFirstVehicle = function() return startFind("CVehicle") end
Compat.FindNextVehicle = stepFind
Compat.EndFindVehicle = endFind
Compat.FindFirstObject = function() return startFind("CObject") end
Compat.FindNextObject = stepFind
Compat.EndFindObject = endFind
Compat.FindFirstPickup = function() return startFind("CPickup") end
Compat.FindNextPickup = stepFind
Compat.EndFindPickup = endFind

--- The game this runs in, as FiveM names it.
Compat.GetCurrentGameName = function() return "gta5" end

-- Packed event arguments. `msgpack.pack_args(...)` keeps the values as they are (as on the
-- server); a real MessagePack string (from a script's own packer) is decoded here.
local MAX_PACK_DEPTH = 32

local function mpDecode(s, pos, depth)
    if depth > MAX_PACK_DEPTH then
        error("msgpack: nested too deep")
    end
    local b = s:byte(pos)
    if b == nil then
        error("msgpack: truncated")
    end
    local function arr(n, p)
        local t = {}
        for i = 1, n do
            t[i], p = mpDecode(s, p, depth + 1)
        end
        return t, p
    end
    local function map(n, p)
        local t = {}
        for _ = 1, n do
            local k, v
            k, p = mpDecode(s, p, depth + 1)
            v, p = mpDecode(s, p, depth + 1)
            if k ~= nil then
                t[k] = v
            end
        end
        return t, p
    end
    if b <= 0x7f then return b, pos + 1 end
    if b >= 0xe0 then return b - 0x100, pos + 1 end
    if b >= 0x80 and b <= 0x8f then return map(b - 0x80, pos + 1) end
    if b >= 0x90 and b <= 0x9f then return arr(b - 0x90, pos + 1) end
    if b >= 0xa0 and b <= 0xbf then
        local n = b - 0xa0
        return s:sub(pos + 1, pos + n), pos + 1 + n
    end
    if b == 0xc0 then return nil, pos + 1 end
    if b == 0xc2 then return false, pos + 1 end
    if b == 0xc3 then return true, pos + 1 end
    local fmt = ({
        [0xca] = ">f", [0xcb] = ">d", [0xcc] = ">I1", [0xcd] = ">I2", [0xce] = ">I4", [0xcf] = ">I8",
        [0xd0] = ">i1", [0xd1] = ">i2", [0xd2] = ">i4", [0xd3] = ">i8",
    })[b]
    if fmt then
        return string.unpack(fmt, s, pos + 1)
    end
    local lenFmt = ({ [0xd9] = ">I1", [0xda] = ">I2", [0xdb] = ">I4", [0xc4] = ">I1", [0xc5] = ">I2", [0xc6] = ">I4" })[b]
    if lenFmt then
        local n, p = string.unpack(lenFmt, s, pos + 1)
        if p + n - 1 > #s then
            error("msgpack: truncated")
        end
        return s:sub(p, p + n - 1), p + n
    end
    if b == 0xdc or b == 0xdd then
        local n, p = string.unpack(b == 0xdc and ">I2" or ">I4", s, pos + 1)
        if n > #s then error("msgpack: bad length") end
        return arr(n, p)
    end
    if b == 0xde or b == 0xdf then
        local n, p = string.unpack(b == 0xde and ">I2" or ">I4", s, pos + 1)
        if n > #s then error("msgpack: bad length") end
        return map(n, p)
    end
    if (b >= 0xc7 and b <= 0xc9) or (b >= 0xd4 and b <= 0xd8) then
        error("msgpack: ext type") -- FiveM's packed vectors and quaternions
    end
    error(("msgpack: unsupported type 0x%02x"):format(b))
end

--- The event arguments of a payload: a `msgpack.pack_args` result or a MessagePack string
--- holding an array. Returns a packed table (`n` set), or nil for anything else.
function Compat.UnpackEventPayload(payload, len)
    if type(payload) == "table" and type(payload.args) == "table" then
        return payload.args
    end
    if type(payload) ~= "string" then
        return nil
    end
    local n = math.tointeger(tonumber(len))
    if n ~= nil and n >= 0 and n < #payload then
        payload = payload:sub(1, n)
    end
    if payload == "" then
        return { n = 0 }
    end
    local ok, v, next = pcall(mpDecode, payload, 1, 0)
    if not ok and tostring(v):find("msgpack: ext type", 1, true) and type(Compat.Unsupported) == "function" then
        Compat.Unsupported("packed vector or quaternion event arguments",
            "send x, y, z as numbers (or a table) instead of vector3 values")
    end
    if not ok or type(v) ~= "table" or next ~= #payload + 1 then
        return nil
    end
    local count = 0
    for k in pairs(v) do
        if math.type(k) ~= "integer" or k < 1 then
            return nil
        end
        if k > count then count = k end
    end
    -- Every argument takes at least one byte: a bigger index is a hostile map, not arguments.
    if count > #payload then
        return nil
    end
    v.n = count
    return v
end

--- Bytes from hex text (for tests: binary strings do not cross exports).
function Compat.FromHex(hex)
    return (tostring(hex):gsub("%x%x", function(h) return string.char(tonumber(h, 16)) end))
end

--- Test helpers: decode or send a payload given as hex.
function Compat.UnpackHexPayload(hex)
    local b = Compat.FromHex(hex)
    local args = Compat.UnpackEventPayload(b, #b)
    if args == nil then
        return nil
    end
    local out = { n = args.n }
    for i = 1, args.n do
        out["a" .. i] = args[i]
    end
    return out
end

function Compat.SendHexPayload(name, hex)
    local b = Compat.FromHex(hex)
    return Compat.TriggerServerEventInternal(name, b, #b)
end

if Compat.msgpack == nil then
    Compat.msgpack = {
        pack_args = function(...)
            local packed = table.pack(...)
            return setmetatable({ args = packed }, {
                __index = { len = function() return 0 end },
            })
        end,
        unpack_args = function(payload)
            local args = Compat.UnpackEventPayload(payload)
            if args then
                return table.unpack(args, 1, args.n)
            end
        end,
    }
end

--- `TriggerServerEventInternal(name, payload, length)`: the server event with packed arguments.
function Compat.TriggerServerEventInternal(eventName, payload, len)
    local args = Compat.UnpackEventPayload(payload, len)
    if type(eventName) ~= "string" or args == nil then
        return false
    end
    return Compat.TriggerServerEvent(eventName, table.unpack(args, 1, args.n))
end

--- `TriggerLatentServerEventInternal(name, payload, length, bps)`: as above; events here are
--- not rate-limited per call, so `bps` is not used.
function Compat.TriggerLatentServerEventInternal(eventName, payload, len, _bps)
    return Compat.TriggerServerEventInternal(eventName, payload, len)
end

--- How compat registers a NUI callback (tests swap it).
function Compat._registerNui(name, fn)
    if type(RegisterNUICallback) == "function" then
        RegisterNUICallback(name, fn)
    end
end

--- `RegisterNuiCallbackType(name)`: NUI posts to `name` raise the local event
--- `__cfx_nui:<name>` with `(data, cb)`, as FiveM's own `RegisterNUICallback` does.
function Compat.RegisterNuiCallbackType(name)
    if type(name) ~= "string" or name == "" then
        return
    end
    Compat._registerNui(name, function(data, cb)
        if type(TriggerEvent) == "function" then
            TriggerEvent("__cfx_nui:" .. name, data, cb)
        end
    end)
end

-- Raw NUI callbacks: name -> handler(request, respond). Registered with the host once per
-- name; unregistering leaves the host's callback answering 404.
local rawNui = {}
local rawNuiHosted = {}

local function encodeBody(data)
    if type(data) == "string" then
        return data
    end
    if data == nil then
        return ""
    end
    if type(json) == "table" and type(json.encode) == "function" then
        local ok, s = pcall(json.encode, data)
        if ok and type(s) == "string" then
            return s
        end
    end
    return ""
end

local function decodeBody(body)
    if type(body) ~= "string" or body == "" then
        return {}
    end
    if type(json) == "table" and type(json.decode) == "function" then
        local ok, v = pcall(json.decode, body)
        if ok and v ~= nil then
            return v
        end
    end
    return body
end

--- `RegisterRawNuiCallback(name, handler)`: `handler(request, respond)` gets the request as
--- `{ method, path, headers, body }` (body is the posted text) and answers with
--- `respond({ status, headers, body })`; the page receives `body` (JSON is decoded). Status and
--- headers are not passed on: the page always gets HTTP 200.
function Compat.RegisterRawNuiCallback(name, handler)
    if type(name) ~= "string" or name == "" or type(handler) ~= "function" then
        return
    end
    rawNui[name] = handler
    if rawNuiHosted[name] then
        return
    end
    rawNuiHosted[name] = true
    Compat._registerNui(name, function(data, cb)
        local h = rawNui[name]
        if h == nil then
            cb({ ok = false, status = 404 })
            return
        end
        local request = {
            method = "POST",
            path = "/" .. name,
            headers = { ["Content-Type"] = "application/json; charset=UTF-8" },
            body = encodeBody(data),
        }
        h(request, function(response)
            local r = type(response) == "table" and response or {}
            cb(decodeBody(r.body))
        end)
    end)
end

--- `UnregisterRawNuiCallback(name)`: the page's posts to `name` get a 404 answer again.
function Compat.UnregisterRawNuiCallback(name)
    rawNui[name] = nil
end

--- Runs a NUI callback that compat registered, as the page would post it (for tests):
--- returns what the callback answered.
function Compat.NuiCallbackProbe(kind, name, data)
    local registered = {}
    local real = Compat._registerNui
    Compat._registerNui = function(n, fn) registered[n] = fn end
    local events = {}
    if kind == "type" then
        Compat.RegisterNuiCallbackType(name)
    elseif kind == "raw" then
        Compat.RegisterRawNuiCallback(name, function(req, respond)
            events[#events + 1] = req
            respond({ status = 200, body = encodeBody({ echo = req.body, method = req.method, path = req.path }) })
        end)
    end
    Compat._registerNui = real
    local fn = registered[name]
    if fn == nil then
        return { registered = false }
    end
    local answer
    fn(data, function(v) answer = v end)
    if kind == "raw" then
        Compat.UnregisterRawNuiCallback(name)
        local after
        fn(data, function(v) after = v end)
        rawNuiHosted[name] = nil
        return { registered = true, answer = answer, after = after, requests = #events }
    end
    return { registered = true, answer = answer }
end

Compat._registerSideInstaller(function(installIfMissing)
    local added = {}
    for _, name in ipairs({
        "FindFirstPed", "FindNextPed", "EndFindPed",
        "FindFirstVehicle", "FindNextVehicle", "EndFindVehicle",
        "FindFirstObject", "FindNextObject", "EndFindObject",
        "FindFirstPickup", "FindNextPickup", "EndFindPickup",
        "GetCurrentGameName",
        "RegisterNuiCallbackType", "RegisterRawNuiCallback", "UnregisterRawNuiCallback",
        "TriggerServerEventInternal", "TriggerLatentServerEventInternal", "msgpack",
    }) do
        if installIfMissing(name, Compat[name]) then
            added[#added + 1] = name
        end
    end
    return added
end)

-- ============================================================================
-- FiveM getters built on the game's own natives
-- ============================================================================
-- `n` holds the natives (so tests can pass their own): pedStamina, pedMaxStamina, changeStamina,
-- petrol (capacity and level of the tank) and entitySpeed.

local function num(v)
    v = tonumber(v)
    if v == nil or v ~= v then
        return nil
    end
    return v
end

function Compat.MakeNativeGetters(n)
    local g = {}
    -- Stamina of a player's character, through the ped natives (player IDs as FiveM passes them).
    g.GetPlayerStamina = function(player)
        return num(n.pedStamina(Compat.GetPlayerPed(player))) or 0.0
    end
    g.GetPlayerMaxStamina = function(player)
        return num(n.pedMaxStamina(Compat.GetPlayerPed(player))) or 0.0
    end
    -- The game only adds to stamina, so set it by adding the difference.
    g.SetPlayerStamina = function(player, stamina)
        local ped = Compat.GetPlayerPed(player)
        local want, now = num(stamina), num(n.pedStamina(ped))
        if want == nil or now == nil then
            return false
        end
        local max = num(n.pedMaxStamina(ped))
        if max ~= nil and max > 0.0 then
            want = math.min(want, max)
        end
        want = math.max(want, 0.0)
        if want ~= now then
            n.changeStamina(ped, want - now)
        end
        return true
    end
    -- A vehicle uses fuel when the game gives it a tank.
    g.DoesVehicleUseFuel = function(vehicle)
        return (num(n.petrol(vehicle)) or 0.0) > 0.0
    end
    -- The fuel gauge: the tank's level as a fraction, 0..1.
    g.GetVehicleDashboardFuel = function(vehicle)
        local cap, level = n.petrol(vehicle)
        cap, level = num(cap) or 0.0, num(level) or 0.0
        if cap <= 0.0 then
            return 0.0
        end
        return math.max(0.0, math.min(1.0, level / cap))
    end
    -- The speedometer shows the vehicle's speed, in meters per second.
    g.GetVehicleDashboardSpeed = function(vehicle)
        return num(n.entitySpeed(vehicle)) or 0.0
    end
    g.GetTrainSpeed = function(train)
        return num(n.entitySpeed(train)) or 0.0
    end
    -- This game has no GTA V Enhanced edition.
    g.IsGameEnhancedVersion = function()
        return false
    end
    return g
end

local nativeGetterNames = {
    "GetPlayerStamina", "GetPlayerMaxStamina", "SetPlayerStamina", "DoesVehicleUseFuel",
    "GetVehicleDashboardFuel", "GetVehicleDashboardSpeed", "GetTrainSpeed", "IsGameEnhancedVersion",
}

Compat._registerSideInstaller(function(installIfMissing)
    if type(InvokeNative) ~= "function" or type(Compat.MakeNamedNative) ~= "function" then
        return {}
    end
    local g = Compat.MakeNativeGetters({
        pedStamina = Compat.MakeNamedNative(0x76C5574A88A5E358, "f", "e"),
        pedMaxStamina = Compat.MakeNamedNative(0x49EC11AA34BD501D, "f", "e"),
        changeStamina = Compat.MakeNamedNative(0x3F1794613C2B48AB, "b", "ef"),
        petrol = Compat.MakeNamedNative(0x9D3825FF88C2ACF0, "0", "eFF"),
        entitySpeed = Compat.MakeNamedNative(0x5ACC207E04945AEF, "f", "e"),
    })
    local added = {}
    for _, name in ipairs(nativeGetterNames) do
        if installIfMissing(name, g[name]) then
            added[#added + 1] = name
        end
    end
    return added
end)

-- Picking an entity under a screen point: a line from the camera through the point
-- (`GetWorldCoordFromScreenCoord`), cast with the game's synchronous probe. `n` holds
-- screenRay(x, y) -> from, dir; probe(from, to, flags, ignore, options) -> handle;
-- result(handle) -> status, hit, endCoords, normal, entity; cursor() -> x, y in pixels;
-- resolution() -> width, height; localPed().
local SELECT_DISTANCE = 1000.0

function Compat.MakeEntitySelect(n)
    local s = {}
    s.SelectEntityAtPos = function(fracX, fracY, hitFlags, _precise)
        local x, y = num(fracX), num(fracY)
        if x == nil or y == nil or x < 0.0 or x > 1.0 or y < 0.0 or y > 1.0 then
            return 0
        end
        local from, dir = n.screenRay(x, y)
        if type(from) ~= "table" and type(from) ~= "userdata" or dir == nil
            or (dir.x == 0 and dir.y == 0 and dir.z == 0) then
            return 0 -- no camera yet
        end
        local to = {
            x = from.x + dir.x * SELECT_DISTANCE,
            y = from.y + dir.y * SELECT_DISTANCE,
            z = from.z + dir.z * SELECT_DISTANCE,
        }
        local flags = math.tointeger(num(hitFlags) or -1) or -1
        local handle = n.probe(from, Compat.vector3 and Compat.vector3(to.x, to.y, to.z) or to, flags,
            n.localPed(), 7)
        local _, hit, _, _, entity = n.result(handle)
        if (hit == true or hit == 1) and entity ~= nil and entity ~= 0 then
            return entity
        end
        return 0
    end
    s.SelectEntityAtCursor = function(hitFlags, precise)
        local cx, cy = n.cursor()
        local w, h = n.resolution()
        cx, cy, w, h = num(cx), num(cy), num(w), num(h)
        if cx == nil or cy == nil or w == nil or h == nil or w <= 0 or h <= 0 then
            return 0
        end
        return s.SelectEntityAtPos(cx / w, cy / h, hitFlags, precise)
    end
    return s
end

Compat._registerSideInstaller(function(installIfMissing)
    if type(InvokeNative) ~= "function" or type(Compat.MakeNamedNative) ~= "function" then
        return {}
    end
    local result = Compat.MakeNamedNative(0xAEF704E212175383, "i", "iBVVE")
    local resolution = Compat.MakeNamedNative(0xB7AE79EB148BBA50, "0", "II")
    local s = Compat.MakeEntitySelect({
        screenRay = function(x, y)
            if type(GetWorldCoordFromScreenCoord) ~= "function" then
                return nil
            end
            return GetWorldCoordFromScreenCoord(x, y)
        end,
        probe = Compat.MakeNamedNative(0x5CE1AA79C886F927, "i", "vviei"),
        result = result,
        cursor = function()
            if type(GetNuiCursorPosition) ~= "function" then
                return nil
            end
            return GetNuiCursorPosition()
        end,
        resolution = resolution,
        localPed = function() return Compat.PlayerPedId() end,
    })
    local added = {}
    for name, fn in pairs({
        SelectEntityAtPos = s.SelectEntityAtPos,
        SelectEntityAtCursor = s.SelectEntityAtCursor,
        GetShapeTestResult = result,
    }) do
        if installIfMissing(name, fn) then
            added[#added + 1] = name
        end
    end
    return added
end)

--- Runs the entity picker on fakes: the camera at the origin looking down +Y, a car (net 88) on
--- the screen centre, nothing elsewhere; the cursor is at the centre of a 1920x1080 screen.
function Compat.EntitySelectProbe()
    local probes = {}
    local s = Compat.MakeEntitySelect({
        screenRay = function(x, y)
            return { x = 0.0, y = 0.0, z = 0.0 }, { x = (x - 0.5), y = 1.0, z = (0.5 - y) }
        end,
        probe = function(from, to, flags, ignore, options)
            probes[#probes + 1] = { to = to, flags = flags, ignore = ignore, options = options }
            return #probes
        end,
        result = function(handle)
            local p = probes[handle]
            if math.abs(p.to.x) < 1.0 and math.abs(p.to.z) < 1.0 then
                return 2, 1, p.to, { x = 0, y = -1, z = 0 }, 88
            end
            return 2, 0, p.to, { x = 0, y = 0, z = 0 }, 0
        end,
        cursor = function() return 960, 540 end,
        resolution = function() return 1920, 1080 end,
        localPed = function() return 5 end,
    })
    local out = {
        centre = s.SelectEntityAtPos(0.5, 0.5, 2, false),
        corner = s.SelectEntityAtPos(0.0, 0.0),
        outside = s.SelectEntityAtPos(1.5, 0.5),
        cursor = s.SelectEntityAtCursor(-1),
    }
    out.toY = probes[1].to.y
    out.flags = probes[1].flags
    out.defaultFlags = probes[2].flags
    out.ignore = probes[1].ignore
    out.probes = #probes
    return out
end

--- Runs the getters above on fake natives, for tests: a ped with 40 of 100 stamina, a car with a
--- 60 l tank holding 15 l going 12.5 m/s, and a bike with no tank.
function Compat.NativeGettersProbe()
    local stamina, calls = 40.0, {}
    local g = Compat.MakeNativeGetters({
        pedStamina = function(_) return stamina end,
        pedMaxStamina = function(_) return 100.0 end,
        changeStamina = function(ped, d)
            calls[#calls + 1] = d
            stamina = stamina + d
            return true
        end,
        petrol = function(v)
            if v == 7 then return 60.0, 15.0 end
            return 0.0, 0.0
        end,
        entitySpeed = function(_) return 12.5 end,
    })
    local out = {
        stamina = g.GetPlayerStamina(-1), max = g.GetPlayerMaxStamina(-1),
        set = g.SetPlayerStamina(-1, 70.0), after = stamina, over = (g.SetPlayerStamina(-1, 500.0) and stamina),
        bad = g.SetPlayerStamina(-1, "x"), usesFuel = g.DoesVehicleUseFuel(7), bikeFuel = g.DoesVehicleUseFuel(8),
        gauge = g.GetVehicleDashboardFuel(7), noTank = g.GetVehicleDashboardFuel(8),
        speed = g.GetVehicleDashboardSpeed(7), train = g.GetTrainSpeed(9), enhanced = g.IsGameEnhancedVersion(),
    }
    out.calls = #calls
    out.firstDelta = calls[1]
    return out
end

--- Runs a whole finder walk and returns the entities (and the finder state afterwards), for tests.
function Compat.FindWalk(kind)
    local first = Compat["FindFirst" .. kind]
    local nxt = Compat["FindNext" .. kind]
    local done = Compat["EndFind" .. kind]
    local handle, entity = first()
    local out = {}
    if handle ~= -1 then
        out[1] = entity
        while true do
            local ok, e = nxt(handle)
            if not ok then break end
            out[#out + 1] = e
        end
        done(handle)
    end
    return { handle = handle, entities = out, open = Compat.OpenFinderCount() }
end

if type(exports) == "function" or type(exports) == "table" then
    exports("FindFirstPed", Compat.FindFirstPed)
    exports("FindNextPed", Compat.FindNextPed)
    exports("EndFindPed", Compat.EndFindPed)
    exports("FindFirstVehicle", Compat.FindFirstVehicle)
    exports("FindNextVehicle", Compat.FindNextVehicle)
    exports("EndFindVehicle", Compat.EndFindVehicle)
    exports("FindFirstObject", Compat.FindFirstObject)
    exports("EndFindObject", Compat.EndFindObject)
    exports("FindWalk", Compat.FindWalk)
    exports("OpenFinderCount", Compat.OpenFinderCount)
    exports("GetCurrentGameName", Compat.GetCurrentGameName)
    -- Any client compat function by name, for the resource's own tests.
    exports("CallCompat", function(name, ...)
        local f = Compat[name]
        if type(f) ~= "function" then
            error("no compat function " .. tostring(name))
        end
        return f(...)
    end)
end
