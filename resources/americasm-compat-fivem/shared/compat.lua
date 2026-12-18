-- AmericasM V3 Opt-In Clean-Room Compatibility Adapter (Shared)
-- 100% original Lua 5.4 implementation wrapping native AmericasM V2/V3 APIs.
-- Import into your resource via `[imports] shared = ["@americasm-compat-fivem/shared/compat.lua"]`
-- or call exported helpers via `exports["americasm-compat-fivem"]`.

if type(Compat) == "table" and Compat.__americasm_compat == true then
    return Compat
end

local type = type

local currentResource = (type(GetCurrentResourceName) == "function" and GetCurrentResourceName()) or "unknown"

Compat = {
    __americasm_compat = true,
    version = "3.1.0",
    resource = currentResource,
    _sideInstallers = {},
    EntityOrphanMode = {
        DeleteWhenNotRelevant = 0,
        DeleteOnOwnerDisconnect = 1,
        KeepEntity = 2,
    },
}

-- ============================================================================
-- State Bag Proxies (GlobalState, Player(src).state, Entity(netId).state)
-- ============================================================================

local function readStateBag(bagName, key)
    if type(GetStateBag) == "function" then
        return GetStateBag(bagName, tostring(key))
    end
    return nil
end

local function writeStateBag(bagName, key, value, replicated)
    if type(SetStateBag) == "function" then
        local rep = true
        if replicated ~= nil then
            rep = replicated == true
        end
        SetStateBag(bagName, tostring(key), value, rep)
        return true
    end
    return false
end

--- Creates a lightweight read/write State Bag proxy for `bagName`.
--- Supports `bag[key]`, `bag[key] = value`, and `bag:set(key, value, replicated)`.
--- `bagName` is a bag name, or a function returning one for bags whose name is only known
--- later (the local player's, before the server id arrives).
function Compat.MakeStateBagProxy(bagName)
    local resolve
    if type(bagName) == "function" then
        resolve = bagName
    else
        local fixed = tostring(bagName)
        resolve = function()
            return fixed
        end
    end
    local proxy = {}
    local methods = {
        set = function(_self, key, value, replicated)
            return writeStateBag(resolve(), key, value, replicated)
        end,
        get = function(_self, key)
            return readStateBag(resolve(), key)
        end,
    }
    return setmetatable(proxy, {
        __index = function(_tbl, key)
            if key == "bagName" then
                return resolve()
            end
            if methods[key] ~= nil then
                return methods[key]
            end
            return readStateBag(resolve(), key)
        end,
        __newindex = function(_tbl, key, value)
            writeStateBag(resolve(), key, value, true)
        end,
    })
end

Compat.GlobalState = Compat.MakeStateBagProxy("global")

--- Returns a `{ state = <proxy> }` wrapper for `player:<src>`.
function Compat.PlayerState(src)
    local pid = tonumber(src)
    if not pid or pid < 0 then
        return { state = Compat.MakeStateBagProxy("player:0") }
    end
    return { state = Compat.MakeStateBagProxy("player:" .. tostring(math.floor(pid))) }
end

--- Returns a `{ state = <proxy> }` wrapper for `entity:<netId>`.
function Compat.EntityState(netId)
    local nid = tonumber(netId)
    if not nid or nid < 0 then
        return { state = Compat.MakeStateBagProxy("entity:0") }
    end
    return { state = Compat.MakeStateBagProxy("entity:" .. tostring(math.floor(nid))) }
end

-- ============================================================================
-- Scheduling & Commands Shims
-- ============================================================================

function Compat.RegisterCommand(commandName, handler, restricted)
    if type(commandName) ~= "string" or commandName == "" or type(handler) ~= "function" then
        return false
    end
    if type(RegisterCommand) ~= "function" then
        return false
    end
    RegisterCommand(commandName, handler, restricted == true)
    return true
end

function Compat.CreateThread(fn)
    if type(fn) ~= "function" or type(CreateThread) ~= "function" then
        return false
    end
    CreateThread(fn)
    return true
end

function Compat.Wait(ms)
    if type(Wait) ~= "function" then
        return false
    end
    Wait(math.max(0, math.floor(tonumber(ms) or 0)))
    return true
end

function Compat.SetTimeout(delayMs, fn)
    if type(fn) ~= "function" or type(SetTimeout) ~= "function" then
        return false
    end
    SetTimeout(math.max(0, math.floor(tonumber(delayMs) or 0)), fn)
    return true
end

-- ============================================================================
-- Event Helpers
-- ============================================================================

function Compat.RegisterNetEvent(eventName, handler)
    if type(eventName) ~= "string" or eventName == "" or type(RegisterNetEvent) ~= "function" then
        return false
    end
    if type(handler) == "function" then
        RegisterNetEvent(eventName, handler)
    else
        RegisterNetEvent(eventName)
    end
    return true
end

function Compat.AddEventHandler(eventName, handler)
    if type(eventName) ~= "string" or eventName == "" or type(handler) ~= "function" then
        return false
    end
    if type(AddEventHandler) ~= "function" then
        return false
    end
    AddEventHandler(eventName, handler)
    return true
end

function Compat.TriggerEvent(eventName, ...)
    if type(eventName) ~= "string" or eventName == "" or type(TriggerEvent) ~= "function" then
        return false
    end
    TriggerEvent(eventName, ...)
    return true
end

-- ============================================================================
-- Safe Cross-Resource Export Invocation
-- ============================================================================

--- Safely calls `exports[resourceName][exportName](...)` inside `pcall`.
--- Returns `(ok, resultOrErrorMessage)`.
function Compat.SafeExport(resourceName, exportName, ...)
    if type(resourceName) ~= "string" or resourceName == "" then
        return false, "invalid resource name"
    end
    if type(exportName) ~= "string" or exportName == "" then
        return false, "invalid export name"
    end
    if type(exports) ~= "table" then
        return false, "exports table unavailable"
    end

    local okRes, resProxy = pcall(function()
        return exports[resourceName]
    end)
    if not okRes or resProxy == nil then
        return false, "resource export proxy unavailable: " .. resourceName
    end

    local okFn, fn = pcall(function()
        return resProxy[exportName]
    end)
    if not okFn or type(fn) ~= "function" then
        return false, "export not found: " .. resourceName .. "." .. exportName
    end

    return pcall(fn, ...)
end

-- ============================================================================
-- ConVars & Per-Resource Persistent KVP Shims (Shared)
-- ============================================================================

function Compat.GetConvar(key, defaultValue)
    if type(key) ~= "string" or key == "" then
        return defaultValue or ""
    end
    Compat.NoteConvarRead(key)
    if type(GetConvar) == "function" then
        return GetConvar(key, defaultValue or "")
    end
    return defaultValue or ""
end

--- `GetConvarBool(name, default)`: "true" or "1" is true.
function Compat.GetConvarBool(key, defaultValue)
    local v = Compat.GetConvar(key, defaultValue and "true" or "false")
    return v == "true" or v == "1"
end

function Compat.GetConvarInt(key, defaultValue)
    local fallback = math.floor(tonumber(defaultValue) or 0)
    if type(key) ~= "string" or key == "" then
        return fallback
    end
    if type(GetConvarInt) == "function" then
        return GetConvarInt(key, fallback)
    end
    return fallback
end

--- `GetConvarFloat(name, default)`.
function Compat.GetConvarFloat(key, defaultValue)
    local fallback = tonumber(defaultValue) or 0.0
    local raw = Compat.GetConvar(key, nil)
    return tonumber(raw) or fallback
end

--- `GetStateBagValue(bagName, key)`: same as the native `GetStateBag`.
function Compat.GetStateBagValue(bagName, key)
    return readStateBag(bagName, key)
end

-- Convar change listeners. The host has no list of convars, so a listener sees a change in
-- (a) a convar named exactly by its filter, checked every 500 ms, and (b) a convar matching a
-- wildcard filter (`*` anywhere) that was read through the compat GetConvar/GetConvarInt/
-- GetConvarFloat/GetConvarBool before. Console `set` commands show up the same way.
local convarListeners = {}
local convarNextHandle = 1
local convarSeen = {}
local convarPolling = false

local function convarMatches(filter, name)
    if not filter:find("*", 1, true) then
        return filter == name
    end
    local pattern = "^" .. filter:gsub("[%^%$%(%)%%%.%[%]%+%-%?]", "%%%0"):gsub("%*", ".*") .. "$"
    return name:find(pattern) ~= nil
end

local function convarPoll()
    for _, l in pairs(convarListeners) do
        local names = {}
        if not l.filter:find("*", 1, true) then
            names[1] = l.filter
        else
            for name in pairs(convarSeen) do
                if convarMatches(l.filter, name) then
                    names[#names + 1] = name
                end
            end
        end
        for _, name in ipairs(names) do
            local now = Compat.GetConvar(name, "")
            if l.last[name] ~= nil and l.last[name] ~= now then
                pcall(l.handler, name, nil)
            end
            l.last[name] = now
        end
    end
end

--- Records a convar name the resource reads, so wildcard listeners can follow it.
function Compat.NoteConvarRead(name)
    if type(name) == "string" and convarSeen[name] == nil then
        local count = 0
        for _ in pairs(convarSeen) do count = count + 1 end
        if count < 1024 then
            convarSeen[name] = true
        end
    end
end

function Compat.AddConvarChangeListener(filter, handler)
    if type(filter) ~= "string" or filter == "" or type(handler) ~= "function" then
        return -1
    end
    local handle = convarNextHandle
    convarNextHandle = convarNextHandle + 1
    convarListeners[handle] = { filter = filter, handler = handler, last = {} }
    if not convarPolling and type(CreateThread) == "function" and type(Wait) == "function" then
        convarPolling = true
        CreateThread(function()
            while next(convarListeners) ~= nil do
                convarPoll()
                Wait(500)
            end
            convarPolling = false
        end)
    end
    return handle
end

function Compat.RemoveConvarChangeListener(handle)
    convarListeners[handle] = nil
end

Compat._extraSelfTests = Compat._extraSelfTests or {}
Compat._extraSelfTests[#Compat._extraSelfTests + 1] = function(check)
    check(Compat.GetConvarFloat("am_selftest_no_such_convar", 1.5) == 1.5, "GetConvarFloat falls back to the default")
    check(convarMatches("am_*_x", "am_a_x") and not convarMatches("am_*_x", "am_a_y") and convarMatches("a.b", "a.b") and not convarMatches("a.b", "axb"), "convar filters match")
    local h = Compat.AddConvarChangeListener("am_selftest_listener", function() end)
    check(type(h) == "number" and h > 0, "convar listener gets a handle")
    Compat.RemoveConvarChangeListener(h)
    check(Compat.AddConvarChangeListener(5, function() end) == -1, "bad convar filter refused")
    if type(SetConvar) == "function" then
        local fired = {}
        local h2 = Compat.AddConvarChangeListener("am_selftest_fire", function(name) fired[#fired + 1] = name end)
        SetConvar("am_selftest_fire", "a")
        convarPoll()
        SetConvar("am_selftest_fire", "b")
        convarPoll()
        convarPoll()
        Compat.RemoveConvarChangeListener(h2)
        check(#fired == 1 and fired[1] == "am_selftest_fire", "convar listener fires once per change")
    end
    check(Compat.GetStateBagValue("global", "am_selftest_no_key") == nil, "missing state bag key reads nil")
end

function Compat.GetResourceKvpString(key)
    if type(key) ~= "string" or key == "" or type(GetResourceKvpString) ~= "function" then
        return nil
    end
    return GetResourceKvpString(key)
end

function Compat.GetResourceKvpInt(key)
    if type(key) ~= "string" or key == "" or type(GetResourceKvpInt) ~= "function" then
        return 0
    end
    return GetResourceKvpInt(key)
end

function Compat.GetResourceKvpFloat(key)
    if type(key) ~= "string" or key == "" or type(GetResourceKvpFloat) ~= "function" then
        return 0.0
    end
    return GetResourceKvpFloat(key)
end

function Compat.SetResourceKvp(key, value)
    if type(key) ~= "string" or key == "" or type(SetResourceKvp) ~= "function" then
        return false
    end
    SetResourceKvp(key, tostring(value))
    return true
end

function Compat.SetResourceKvpInt(key, value)
    if type(key) ~= "string" or key == "" or type(SetResourceKvpInt) ~= "function" then
        return false
    end
    SetResourceKvpInt(key, math.floor(tonumber(value) or 0))
    return true
end

function Compat.SetResourceKvpFloat(key, value)
    if type(key) ~= "string" or key == "" or type(SetResourceKvpFloat) ~= "function" then
        return false
    end
    SetResourceKvpFloat(key, tonumber(value) or 0.0)
    return true
end

function Compat.DeleteResourceKvp(key)
    if type(key) ~= "string" or key == "" or type(DeleteResourceKvp) ~= "function" then
        return false
    end
    return DeleteResourceKvp(key) == true
end

function Compat.StartFindKvp(prefix)
    if type(StartFindKvp) ~= "function" then
        return -1
    end
    return StartFindKvp(tostring(prefix or ""))
end

function Compat.FindKvp(handle)
    if type(FindKvp) ~= "function" then
        return nil
    end
    return FindKvp(math.floor(tonumber(handle) or -1))
end

function Compat.EndFindKvp(handle)
    if type(EndFindKvp) ~= "function" then
        return false
    end
    return EndFindKvp(math.floor(tonumber(handle) or -1)) == true
end

-- ============================================================================
-- Side detection & timers
-- ============================================================================

-- Set to true / false by server/compat.lua and client/compat.lua.
Compat.IS_SERVER = Compat.IS_SERVER

--- FiveM-style side check: true on the server, false on clients.
function Compat.IsDuplicityVersion()
    return Compat.IS_SERVER == true
end

--- Name hash as a signed 32-bit integer: Jenkins one-at-a-time over the lower-cased name (the
--- public algorithm the game uses for model, animation and weapon names). Natives here also
--- accept the plain name, so scripts that pass `GetHashKey("adder")` or `"adder"` both work.
-- Names seen by GetHashKey, so natives that need the name (RAGE9 models are not 32-bit hashes)
-- can recover it from the hash a script passes along.
local hashNames, hashNameCount = {}, 0

function Compat.GetHashKey(name)
    local s = string.lower(tostring(name or ""))
    local h = 0
    for i = 1, #s do
        h = (h + string.byte(s, i)) & 0xFFFFFFFF
        h = (h + (h << 10)) & 0xFFFFFFFF
        h = h ~ (h >> 6)
    end
    h = (h + (h << 3)) & 0xFFFFFFFF
    h = h ~ (h >> 11)
    h = (h + (h << 15)) & 0xFFFFFFFF
    if h >= 0x80000000 then
        h = h - 0x100000000
    end
    if #s > 0 and #s <= 64 and hashNames[h] == nil and hashNameCount < 4096 then
        hashNames[h] = s
        hashNameCount = hashNameCount + 1
    end
    return h
end

--- The name a GetHashKey result came from (signed or unsigned form), or nil.
function Compat.NameForHash(hash)
    local n = math.tointeger(tonumber(hash))
    if n == nil then
        return nil
    end
    if n >= 0x80000000 and n <= 0xFFFFFFFF then
        n = n - 0x100000000
    end
    return hashNames[n]
end

-- ============================================================================
-- data_file lines (the FiveM converter writes them to americasm_data_files.lua)
-- ============================================================================

Compat.DataVehicles = Compat.DataVehicles or {}
Compat.TextEntries = Compat.TextEntries or {}
Compat.MAX_DATA_VEHICLES = 512

local function metaText(v)
    if type(v) ~= "string" or v == "" then
        return nil
    end
    return v
end

--- Records the vehicles of a resource's vehicles.meta (so spawn commands and
--- GetDisplayNameFromVehicleModel know them) and reports the other data_file lines in the
--- server log. Returns the number of vehicles recorded.
function Compat.RegisterDataFiles(files)
    if type(files) ~= "table" then
        return 0
    end
    local resource = type(GetCurrentResourceName) == "function" and GetCurrentResourceName() or "?"
    local recorded = {}
    for _, f in ipairs(files) do
        if type(f) == "table" then
            local kind, path = tostring(f.kind or "?"), tostring(f.path or "?")
            if kind == "VEHICLE_METADATA_FILE" then
                local names = {}
                for _, v in ipairs(type(f.vehicles) == "table" and f.vehicles or {}) do
                    local model = type(v) == "table" and metaText(v.model)
                    if model and #recorded < Compat.MAX_DATA_VEHICLES then
                        model = model:lower()
                        local entry = {
                            model = model,
                            name = metaText(v.name) or model:upper(),
                            make = metaText(v.make),
                            handling = metaText(v.handling),
                            type = metaText(v.type),
                            class = metaText(v.class),
                            resource = resource,
                        }
                        Compat.DataVehicles[model] = entry
                        Compat.GetHashKey(model) -- remembers the name behind the hash scripts pass
                        recorded[#recorded + 1] = entry
                        names[#names + 1] = model
                    end
                end
                if Compat.IS_SERVER then
                    local shown = #names > 12 and (table.concat(names, ", ", 1, 12) .. ", ...") or table.concat(names, ", ")
                    print(("[compat-fivem] %s: data_file %s %s: %d vehicle(s) known (%s)"):format(
                        resource, kind, path, #names, shown))
                end
            elseif Compat.IS_SERVER then
                print(("[compat-fivem] %s: data_file %s %s is not loaded yet (no RAGE9 loader for it)"):format(
                    resource, kind, path))
            end
        end
    end
    if Compat.IS_SERVER and #recorded > 0 and resource ~= "americasm-compat-fivem" then
        pcall(function()
            exports["americasm-compat-fivem"]:RegisterDataVehicles(resource, recorded)
        end)
    end
    return #recorded
end

--- FiveM-style display name key of a vehicle model (`gameName` from vehicles.meta, else the
--- upper-case model name), or "CARNOTFOUND".
local displayNames, displayNameCount = {}, 0

function Compat.GetDisplayNameFromVehicleModel(model)
    local name = type(model) == "string" and model:lower() or Compat.NameForHash(model)
    if name == nil or name == "" then
        return "CARNOTFOUND"
    end
    local v = Compat.DataVehicles[name]
    local display = v ~= nil and v.name or name:upper()
    if displayNames[display] == nil and displayNameCount < 4096 then
        displayNames[display] = name
        displayNameCount = displayNameCount + 1
    end
    return display
end

function Compat.AddTextEntry(key, text)
    if key == nil or text == nil then
        return
    end
    Compat.TextEntries[tostring(key)] = tostring(text)
end

--- Same as AddTextEntry but the label is given as its joaat hash (signed or unsigned).
function Compat.AddTextEntryByHash(hash, text)
    if type(hash) ~= "number" or text == nil then
        return
    end
    Compat.TextEntriesByHash = Compat.TextEntriesByHash or {}
    Compat.TextEntriesByHash[hash % 4294967296] = tostring(text)
end

--- Text added with AddTextEntry. Vehicle display names without an entry read as their name in
--- title case; other unknown keys read "NULL", as in FiveM.
function Compat.GetLabelText(key)
    key = tostring(key or "")
    local text = Compat.TextEntries[key]
    if text ~= nil then
        return text
    end
    local byHash = Compat.TextEntriesByHash
    if byHash ~= nil and key ~= "" then
        local text = byHash[Compat.GetHashKey(key) % 4294967296]
        if text ~= nil then
            return text
        end
    end
    local model = displayNames[key]
    if model ~= nil then
        return (model:gsub("^%l", string.upper))
    end
    return "NULL"
end
-- ============================================================================
-- Player model & clothing (shared by the server and client natives)
-- ============================================================================
-- RAGE9 dresses player peds from wardrobe slots instead of GTA V numbered components. Each
-- supported component or overlay maps to one slot; slot value n is that slot's n-th item and
-- 0 means none, so a 0-based GTA V drawable d becomes d + 1.

Compat.APPEARANCE_EVENT = "americasm-compat:appearance"

local componentSlots = { [2] = "hair", [4] = "pants", [6] = "shoes", [7] = "accessories", [11] = "top" }
local headOverlaySlots = { [1] = "beard", [2] = "eyebrows" }
local appearanceSlots = { "hair", "hairColor", "beard", "eyebrows", "top", "pants", "shoes", "accessories" }

-- The two freemode peds most FiveM scripts use; their hashes resolve to names here.
Compat.GetHashKey("mp_m_freemode_01")
Compat.GetHashKey("mp_f_freemode_01")

--- A model value SetPlayerAppearance accepts: the name for names and GetHashKey results, a
--- full 64-bit RAGE9 model key as is, nil for a bare 32-bit GTA V hash (no RAGE9 model has one).
function Compat.ModelForAppearance(model)
    if type(model) == "string" then
        local s = string.lower((model:gsub("^%s+", ""):gsub("%s+$", "")))
        if s ~= "" and #s <= 64 then
            return s
        end
        return nil
    end
    local n = math.tointeger(tonumber(model))
    if n == nil or n == 0 then
        return nil
    end
    local name = Compat.NameForHash(n)
    if name ~= nil then
        return name
    end
    if n > 0xFFFFFFFF or n < -0x80000000 then
        return n
    end
    return nil
end

--- Patch for `SetPedComponentVariation(ped, componentId, drawableId, ...)`, or nil when the
--- component has no wardrobe slot (masks, bags, armour, decals...).
function Compat.ComponentAppearancePatch(componentId, drawableId)
    local slot = componentSlots[math.tointeger(tonumber(componentId)) or -1]
    local d = math.tointeger(tonumber(drawableId))
    if slot == nil or d == nil or d < 0 then
        return nil
    end
    return { [slot] = d + 1 }
end

--- Patch for `SetPedHeadOverlay(ped, overlayId, index, opacity)`: overlay 1 is the beard and
--- 2 the eyebrows; index 255 removes it.
function Compat.HeadOverlayAppearancePatch(overlayId, index)
    local key = headOverlaySlots[math.tointeger(tonumber(overlayId)) or -1]
    local i = math.tointeger(tonumber(index))
    if key == nil or i == nil or i < 0 then
        return nil
    end
    return { [key] = (i == 255) and 0 or (i + 1) }
end

--- Patch for `SetPedHairColor(ped, colorId, highlightId)`.
function Compat.HairColorAppearancePatch(colorId)
    local c = math.tointeger(tonumber(colorId))
    if c == nil or c < 0 then
        return nil
    end
    return { hairColor = c + 1 }
end

--- Keeps only the fields SetPlayerAppearance takes, with sane values (client requests are
--- untrusted). Returns nil when nothing is left.
function Compat.SanitizeAppearancePatch(patch)
    if type(patch) ~= "table" then
        return nil
    end
    local out, any = {}, false
    for _, key in ipairs(appearanceSlots) do
        local v = math.tointeger(tonumber(patch[key]))
        if v ~= nil and v >= 0 and v <= 65535 then
            out[key] = v
            any = true
        end
    end
    if patch.model ~= nil then
        local model = Compat.ModelForAppearance(patch.model)
        if model ~= nil then
            out.model = model
            any = true
        end
    end
    return any and out or nil
end

--- Milliseconds since this resource's VM started (monotonic).
function Compat.GetGameTimer()
    if type(os) == "table" and type(os.clock) == "function" then
        return math.floor(os.clock() * 1000)
    end
    return 0
end

-- ============================================================================
-- JSON (json.encode / json.decode), pure Lua
-- ============================================================================

local Json = {}
Compat.json = Json

local JSON_MAX_DEPTH = 256

local jsonEscapes = {
    ['"'] = '\\"',
    ["\\"] = "\\\\",
    ["\b"] = "\\b",
    ["\f"] = "\\f",
    ["\n"] = "\\n",
    ["\r"] = "\\r",
    ["\t"] = "\\t",
}

local function jsonEscapeChar(c)
    return jsonEscapes[c] or string.format("\\u%04x", c:byte())
end

-- The sandbox caps pattern functions at 4 KiB of input, so long strings are escaped in slices
-- (escaping is per byte, so slicing cannot split an escape).
local JSON_ESCAPE_SLICE = 4096

local function jsonEscapeString(s)
    if #s <= JSON_ESCAPE_SLICE then
        return '"' .. (s:gsub('[%c"\\]', jsonEscapeChar)) .. '"'
    end
    local parts = { '"' }
    for i = 1, #s, JSON_ESCAPE_SLICE do
        parts[#parts + 1] = (s:sub(i, i + JSON_ESCAPE_SLICE - 1):gsub('[%c"\\]', jsonEscapeChar))
    end
    parts[#parts + 1] = '"'
    return table.concat(parts)
end

local function jsonArrayLength(t)
    local count, maxIndex = 0, 0
    for k in pairs(t) do
        if math.type(k) ~= "integer" or k < 1 then
            return nil
        end
        count = count + 1
        if k > maxIndex then
            maxIndex = k
        end
    end
    if count ~= maxIndex then
        return nil
    end
    return maxIndex
end

local function jsonNumber(n)
    if math.type(n) == "integer" then
        return string.format("%d", n)
    end
    if n ~= n or n == math.huge or n == -math.huge then
        return "null"
    end
    if n == math.floor(n) and math.abs(n) < 1e15 then
        return string.format("%d", math.floor(n))
    end
    return string.format("%.14g", n)
end

local function jsonEncodeValue(value, indent, depth, seen, out)
    local kind = type(value)
    if kind == "nil" then
        out[#out + 1] = "null"
    elseif kind == "boolean" then
        out[#out + 1] = value and "true" or "false"
    elseif kind == "number" then
        out[#out + 1] = jsonNumber(value)
    elseif kind == "string" then
        out[#out + 1] = jsonEscapeString(value)
    elseif kind == "table" then
        if depth > JSON_MAX_DEPTH then
            error("json.encode: nesting deeper than " .. JSON_MAX_DEPTH, 0)
        end
        if seen[value] then
            error("json.encode: circular reference", 0)
        end
        seen[value] = true
        local nl, pad, padInner = "", "", ""
        if indent then
            nl = "\n"
            pad = string.rep("  ", depth)
            padInner = string.rep("  ", depth + 1)
        end
        local n = jsonArrayLength(value)
        if n ~= nil then
            if n == 0 then
                out[#out + 1] = "[]"
            else
                out[#out + 1] = "[" .. nl
                for i = 1, n do
                    out[#out + 1] = padInner
                    jsonEncodeValue(value[i], indent, depth + 1, seen, out)
                    out[#out + 1] = (i < n and "," or "") .. nl
                end
                out[#out + 1] = pad .. "]"
            end
        else
            local keys = {}
            for k in pairs(value) do
                local kt = type(k)
                if kt ~= "string" and kt ~= "number" then
                    error("json.encode: unsupported key type " .. kt, 0)
                end
                keys[#keys + 1] = tostring(k)
            end
            table.sort(keys)
            out[#out + 1] = "{" .. nl
            for i, key in ipairs(keys) do
                local v = value[key]
                if v == nil then
                    v = value[tonumber(key)]
                end
                out[#out + 1] = padInner .. jsonEscapeString(key) .. (indent and ": " or ":")
                jsonEncodeValue(v, indent, depth + 1, seen, out)
                out[#out + 1] = (i < #keys and "," or "") .. nl
            end
            out[#out + 1] = pad .. "}"
        end
        seen[value] = nil
    else
        error("json.encode: cannot encode a " .. kind, 0)
    end
end

--- Encodes a Lua value as JSON. `opts.indent = true` pretty-prints with two spaces.
function Json.encode(value, opts)
    local out = {}
    jsonEncodeValue(value, type(opts) == "table" and opts.indent == true, 0, {}, out)
    return table.concat(out)
end

local function jsonDecodeError(str, pos, msg)
    error(string.format("json.decode: %s at position %d", msg, pos), 0)
end

-- The decoder scans bytes instead of using Lua patterns: the sandbox limits pattern functions
-- to 4 KiB of input, and JSON blobs (KVP values, DB rows) are often larger.
local function jsonSkip(str, pos)
    local b = str:byte(pos)
    while b == 32 or b == 9 or b == 10 or b == 13 do
        pos = pos + 1
        b = str:byte(pos)
    end
    return pos
end

local jsonDecodeValue

local JSON_SIMPLE_ESCAPES = {
    [34] = '"', -- \"
    [92] = "\\", -- \\
    [47] = "/", -- \/
    [98] = "\b", -- \b
    [102] = "\f", -- \f
    [110] = "\n", -- \n
    [114] = "\r", -- \r
    [116] = "\t", -- \t
}

local function jsonHex4(str, i)
    local hex = str:sub(i, i + 3)
    if #hex ~= 4 then
        return nil
    end
    for k = 1, 4 do
        local b = hex:byte(k)
        local isHex = (b >= 48 and b <= 57) or (b >= 65 and b <= 70) or (b >= 97 and b <= 102)
        if not isHex then
            return nil
        end
    end
    return tonumber(hex, 16)
end

local function jsonDecodeString(str, pos)
    local out = {}
    local i = pos + 1
    local runStart = i
    while true do
        local b = str:byte(i)
        if b == nil then
            jsonDecodeError(str, pos, "unterminated string")
        elseif b == 34 then
            if i > runStart then
                out[#out + 1] = str:sub(runStart, i - 1)
            end
            return table.concat(out), i + 1
        elseif b == 92 then
            if i > runStart then
                out[#out + 1] = str:sub(runStart, i - 1)
            end
            local e = str:byte(i + 1)
            local simple = e and JSON_SIMPLE_ESCAPES[e]
            if simple then
                out[#out + 1] = simple
                i = i + 2
            elseif e == 117 then -- \u
                local code = jsonHex4(str, i + 2)
                if not code then
                    jsonDecodeError(str, i, "invalid \\u escape")
                end
                i = i + 6
                if code >= 0xD800 and code <= 0xDBFF and str:sub(i, i + 1) == "\\u" then
                    local low = jsonHex4(str, i + 2)
                    if low and low >= 0xDC00 and low <= 0xDFFF then
                        code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00)
                        i = i + 6
                    end
                end
                out[#out + 1] = utf8.char(code)
            else
                jsonDecodeError(str, i, "invalid escape")
            end
            runStart = i
        elseif b < 0x20 then
            jsonDecodeError(str, i, "control character in string")
        else
            i = i + 1
        end
    end
end

local function isJsonNumberByte(b)
    -- 0-9, '-', '+', '.', 'e', 'E'
    return b ~= nil and ((b >= 48 and b <= 57) or b == 45 or b == 43 or b == 46 or b == 101 or b == 69)
end

jsonDecodeValue = function(str, pos, depth)
    if depth > JSON_MAX_DEPTH then
        jsonDecodeError(str, pos, "nesting too deep")
    end
    pos = jsonSkip(str, pos)
    local c = str:sub(pos, pos)
    if c == "{" then
        local obj = {}
        pos = jsonSkip(str, pos + 1)
        if str:sub(pos, pos) == "}" then
            return obj, pos + 1
        end
        while true do
            pos = jsonSkip(str, pos)
            if str:sub(pos, pos) ~= '"' then
                jsonDecodeError(str, pos, "expected string key")
            end
            local key
            key, pos = jsonDecodeString(str, pos)
            pos = jsonSkip(str, pos)
            if str:sub(pos, pos) ~= ":" then
                jsonDecodeError(str, pos, "expected ':'")
            end
            local val
            val, pos = jsonDecodeValue(str, pos + 1, depth + 1)
            obj[key] = val
            pos = jsonSkip(str, pos)
            local sep = str:sub(pos, pos)
            if sep == "}" then
                return obj, pos + 1
            elseif sep ~= "," then
                jsonDecodeError(str, pos, "expected ',' or '}'")
            end
            pos = pos + 1
        end
    elseif c == "[" then
        local arr = {}
        local n = 0
        pos = jsonSkip(str, pos + 1)
        if str:sub(pos, pos) == "]" then
            return arr, pos + 1
        end
        while true do
            local val
            val, pos = jsonDecodeValue(str, pos, depth + 1)
            n = n + 1
            arr[n] = val
            pos = jsonSkip(str, pos)
            local sep = str:sub(pos, pos)
            if sep == "]" then
                return arr, pos + 1
            elseif sep ~= "," then
                jsonDecodeError(str, pos, "expected ',' or ']'")
            end
            pos = pos + 1
        end
    elseif c == '"' then
        return jsonDecodeString(str, pos)
    elseif str:sub(pos, pos + 3) == "true" then
        return true, pos + 4
    elseif str:sub(pos, pos + 4) == "false" then
        return false, pos + 5
    elseif str:sub(pos, pos + 3) == "null" then
        return nil, pos + 4
    else
        local first = str:byte(pos)
        if not (first == 45 or (first ~= nil and first >= 48 and first <= 57)) then
            jsonDecodeError(str, pos, "unexpected character '" .. c .. "'")
        end
        local numEnd = pos
        while isJsonNumberByte(str:byte(numEnd)) do
            numEnd = numEnd + 1
        end
        local num = tonumber(str:sub(pos, numEnd - 1))
        if num == nil then
            jsonDecodeError(str, pos, "invalid number")
        end
        return num, numEnd
    end
end

--- Decodes a JSON string. Returns nil for invalid input when `strict` is not true
--- (FiveM scripts commonly guard with `json.decode(x) or {}`); raises with `strict == true`.
function Json.decode(str, strict)
    if type(str) ~= "string" then
        if strict == true then
            error("json.decode: expected string", 2)
        end
        return nil
    end
    local ok, value, pos = pcall(jsonDecodeValue, str, 1, 0)
    if ok then
        pos = jsonSkip(str, pos)
        if pos <= #str then
            ok, value = false, string.format("json.decode: trailing data at position %d", pos)
        end
    end
    if not ok then
        if strict == true then
            error(value, 2)
        end
        return nil
    end
    return value
end

-- ============================================================================
-- Vectors (vector2 / vector3 / vector4, vec*), pure Lua
-- ============================================================================

local VECTOR_FIELDS = { "x", "y", "z", "w" }
local vectorMeta = {}

local function isVector(v)
    return type(v) == "table" and vectorMeta[getmetatable(v)] ~= nil
end

local function vectorSize(v)
    return vectorMeta[getmetatable(v)]
end

local makeVector

local function vectorComponents(v)
    local n = vectorSize(v)
    if n == 2 then
        return v.x, v.y
    elseif n == 3 then
        return v.x, v.y, v.z
    end
    return v.x, v.y, v.z, v.w
end

local function vectorBinary(a, b, op, opName)
    if isVector(a) and isVector(b) then
        local n = math.min(vectorSize(a), vectorSize(b))
        local out = {}
        for i = 1, n do
            local f = VECTOR_FIELDS[i]
            out[i] = op(a[f], b[f])
        end
        return makeVector(n, out[1], out[2], out[3], out[4])
    end
    local vec, num, swapped = a, b, false
    if not isVector(a) then
        vec, num, swapped = b, a, true
    end
    if type(num) ~= "number" then
        error("cannot " .. opName .. " a vector and a " .. type(num), 2)
    end
    local n = vectorSize(vec)
    local out = {}
    for i = 1, n do
        local f = VECTOR_FIELDS[i]
        out[i] = swapped and op(num, vec[f]) or op(vec[f], num)
    end
    return makeVector(n, out[1], out[2], out[3], out[4])
end

local function newVectorMeta(size)
    local names = { [2] = "vector2", [3] = "vector3", [4] = "vector4" }
    local mt = {}
    mt.__index = function(v, key)
        if type(key) == "number" then
            local f = VECTOR_FIELDS[key]
            if f and key <= size then
                return rawget(v, f)
            end
            return nil
        end
        if type(key) == "string" and #key >= 2 and #key <= 4 and not key:find("[^xyzw]") then
            local parts = {}
            for i = 1, #key do
                local value = rawget(v, key:sub(i, i))
                if value == nil then
                    return nil
                end
                parts[i] = value
            end
            return makeVector(#key, parts[1], parts[2], parts[3], parts[4])
        end
        return nil
    end
    mt.__newindex = function(v, key, value)
        if type(key) == "number" then
            key = VECTOR_FIELDS[key]
        end
        for i = 1, size do
            if VECTOR_FIELDS[i] == key then
                rawset(v, key, tonumber(value) or 0.0)
                return
            end
        end
        error("cannot set field '" .. tostring(key) .. "' on a " .. names[size], 2)
    end
    mt.__add = function(a, b)
        return vectorBinary(a, b, function(x, y) return x + y end, "add")
    end
    mt.__sub = function(a, b)
        return vectorBinary(a, b, function(x, y) return x - y end, "subtract")
    end
    mt.__mul = function(a, b)
        return vectorBinary(a, b, function(x, y) return x * y end, "multiply")
    end
    mt.__div = function(a, b)
        return vectorBinary(a, b, function(x, y) return x / y end, "divide")
    end
    mt.__unm = function(a)
        return vectorBinary(a, -1, function(x, y) return x * y end, "negate")
    end
    mt.__eq = function(a, b)
        if not (isVector(a) and isVector(b)) or vectorSize(a) ~= vectorSize(b) then
            return false
        end
        for i = 1, vectorSize(a) do
            local f = VECTOR_FIELDS[i]
            if a[f] ~= b[f] then
                return false
            end
        end
        return true
    end
    mt.__len = function(a)
        local sum = 0.0
        for i = 1, size do
            local c = rawget(a, VECTOR_FIELDS[i])
            sum = sum + c * c
        end
        return math.sqrt(sum)
    end
    mt.__tostring = function(a)
        local parts = {}
        for i = 1, size do
            parts[i] = string.format("%.6g", rawget(a, VECTOR_FIELDS[i]))
        end
        return names[size] .. "(" .. table.concat(parts, ", ") .. ")"
    end
    mt.__concat = function(a, b)
        return tostring(a) .. tostring(b)
    end
    mt.__name = names[size]
    vectorMeta[mt] = size
    return mt
end

local vectorMetaBySize = { [2] = newVectorMeta(2), [3] = newVectorMeta(3), [4] = newVectorMeta(4) }

makeVector = function(size, x, y, z, w)
    local v = { x = tonumber(x) or 0.0, y = tonumber(y) or 0.0 }
    if size >= 3 then
        v.z = tonumber(z) or 0.0
    end
    if size >= 4 then
        v.w = tonumber(w) or 0.0
    end
    return setmetatable(v, vectorMetaBySize[size])
end

local function vectorConstructor(size)
    return function(x, y, z, w)
        if type(x) == "table" then
            local src = x
            return makeVector(size, src.x or src[1], src.y or src[2], src.z or src[3], src.w or src[4])
        end
        if y == nil and z == nil and w == nil and type(x) == "number" then
            return makeVector(size, x, x, x, x)
        end
        return makeVector(size, x, y, z, w)
    end
end

Compat.vector2 = vectorConstructor(2)
Compat.vector3 = vectorConstructor(3)
Compat.vector4 = vectorConstructor(4)
Compat.IsVector = isVector
Compat.VectorComponents = vectorComponents

--- Picks vector2/3/4 by argument count (`vec(1, 2, 3)` -> vector3).
function Compat.vec(...)
    local n = select("#", ...)
    if n <= 2 then
        return Compat.vector2(...)
    elseif n == 3 then
        return Compat.vector3(...)
    end
    return Compat.vector4(...)
end

--- Returns `v` scaled to length 1 (zero vectors stay zero).
function Compat.norm(v)
    local len = #v
    if len == 0 then
        return v
    end
    return v / len
end

-- ============================================================================
-- Citizen.InvokeNative (FiveM call shape over InvokeNative*)
-- `Citizen.InvokeNative(hash, args..., Citizen.ResultAsFloat())`: result markers choose the
-- InvokeNative* variant, pointer markers become PointerValue* out arguments.

local RESULT_MARK = {}
local POINTER_MARK = {}
local resultInvoker = { i = "InvokeNative", f = "InvokeNativeFloat", s = "InvokeNativeString", v = "InvokeNativeVector", b = "InvokeNativeBool" }
local pointerMaker = { i = "PointerValueInt", f = "PointerValueFloat", v = "PointerValueVector" }

local function resultMarker(kind)
    return function()
        return setmetatable({ kind = kind }, RESULT_MARK)
    end
end

local function pointerMarker(kind)
    return function()
        return setmetatable({ kind = kind }, POINTER_MARK)
    end
end

Compat.ResultAsInteger = resultMarker("i")
Compat.ResultAsLong = resultMarker("i")
Compat.ReturnResultAnyway = resultMarker("i")
Compat.ResultAsFloat = resultMarker("f")
Compat.ResultAsString = resultMarker("s")
Compat.ResultAsVector = resultMarker("v")
Compat.PointerValueInt = pointerMarker("i")
Compat.PointerValueIntInitialized = pointerMarker("i")
Compat.PointerValueFloat = pointerMarker("f")
Compat.PointerValueFloatInitialized = pointerMarker("f")
Compat.PointerValueVector = pointerMarker("v")

function Compat.InvokeNative(hash, ...)
    if type(hash) == "string" then
        hash = tonumber(hash)
    end
    if type(hash) ~= "number" then
        error("Citizen.InvokeNative needs a native hash", 2)
    end
    local invoker = "InvokeNative"
    local args = {}
    local given = table.pack(...)
    for i = 1, given.n do
        local v = given[i]
        local mt = type(v) == "table" and getmetatable(v) or nil
        if mt == RESULT_MARK then
            invoker = resultInvoker[v.kind] or invoker
        elseif mt == POINTER_MARK then
            local make = rawget(_G, pointerMaker[v.kind])
            if type(make) ~= "function" then
                error("Citizen.InvokeNative: out arguments are not available on this side", 2)
            end
            args[#args + 1] = make()
        else
            args[#args + 1] = v
        end
    end
    local fn = rawget(_G, invoker)
    if type(fn) ~= "function" then
        error("Citizen.InvokeNative: game natives are not available on this side", 2)
    end
    return fn(hash, table.unpack(args))
end

-- Promises (promise.new / Citizen.Await)
-- ============================================================================

local Promise = {}
Promise.__index = Promise
Compat.promise = Promise

local function isPromise(p)
    return type(p) == "table" and getmetatable(p) == Promise
end

local function settle(p, state, value)
    if p.state ~= "pending" then
        return
    end
    p.state = state
    p.value = value
    local callbacks = p.callbacks
    p.callbacks = {}
    for i = 1, #callbacks do
        callbacks[i]()
    end
end

--- Creates a promise; `executor(resolve, reject)` is optional.
function Promise.new(executor)
    local p = setmetatable({ state = "pending", value = nil, callbacks = {} }, Promise)
    if type(executor) == "function" then
        local ok, err = pcall(executor, function(v)
            p:resolve(v)
        end, function(e)
            p:reject(e)
        end)
        if not ok then
            p:reject(err)
        end
    end
    return p
end

function Promise:resolve(value)
    if isPromise(value) then
        value:next(function(v)
            self:resolve(v)
        end, function(e)
            self:reject(e)
        end)
        return
    end
    settle(self, "fulfilled", value)
end

function Promise:reject(reason)
    settle(self, "rejected", reason)
end

--- Chains callbacks; returns a new promise for the callback's result.
function Promise:next(onFulfilled, onRejected)
    local nextPromise = Promise.new()
    local function run()
        local handler = self.state == "fulfilled" and onFulfilled or onRejected
        if type(handler) ~= "function" then
            if self.state == "fulfilled" then
                nextPromise:resolve(self.value)
            else
                nextPromise:reject(self.value)
            end
            return
        end
        local ok, result = pcall(handler, self.value)
        if ok then
            nextPromise:resolve(result)
        else
            nextPromise:reject(result)
        end
    end
    if self.state == "pending" then
        self.callbacks[#self.callbacks + 1] = run
    else
        run()
    end
    return nextPromise
end

--- Resolves when every promise in `list` resolves (rejects on the first rejection).
function Promise.all(list)
    local all = Promise.new()
    local results, remaining = {}, #list
    if remaining == 0 then
        all:resolve(results)
        return all
    end
    for i = 1, #list do
        local item = list[i]
        if not isPromise(item) then
            item = Promise.new(function(resolve)
                resolve(list[i])
            end)
        end
        item:next(function(v)
            results[i] = v
            remaining = remaining - 1
            if remaining == 0 then
                all:resolve(results)
            end
        end, function(e)
            all:reject(e)
        end)
    end
    return all
end

--- Yields the current thread until `p` settles; returns its value or raises its rejection.
--- Must run inside CreateThread / SetTimeout / an event handler thread.
function Compat.Await(p)
    if not isPromise(p) then
        return p
    end
    -- Event handlers here are not threads, so they cannot wait. There, a pending promise gives
    -- nil instead of an error (FiveM would wait); scripts that only await for ordering, like
    -- a UI that is not ready yet, keep working.
    if p.state == "pending" and type(coroutine) == "table"
        and type(coroutine.isyieldable) == "function" and not coroutine.isyieldable() then
        return nil
    end
    while p.state == "pending" do
        if type(Wait) ~= "function" then
            error("Citizen.Await needs Wait()", 2)
        end
        Wait(0)
    end
    if p.state == "rejected" then
        error(p.value, 2)
    end
    return p.value
end

-- ============================================================================
-- Event aliases
-- ============================================================================

--- Legacy FiveM alias of RegisterNetEvent.
function Compat.RegisterServerEvent(eventName, handler)
    return Compat.RegisterNetEvent(eventName, handler)
end

--- State bag name helpers (`player:12` -> 12, `entity:40` -> 40).
function Compat.GetPlayerFromStateBagName(bagName)
    local id = type(bagName) == "string" and bagName:match("^player:(%d+)$")
    return id and math.tointeger(tonumber(id)) or 0
end

function Compat.GetEntityFromStateBagName(bagName)
    local id = type(bagName) == "string" and bagName:match("^entity:(%d+)$")
    return id and math.tointeger(tonumber(id)) or 0
end

--- Returns `started`, `stopped` or `missing` for a resource (native when available).
function Compat.GetResourceState(resourceName)
    if type(GetResourceState) == "function" and GetResourceState ~= Compat.GetResourceState then
        return GetResourceState(resourceName)
    end
    if resourceName == Compat.resource then
        return "started"
    end
    return "missing"
end

local warnedOnce = {}

--- Prints a one-time warning for a FiveM API that has no AmericasM equivalent yet.
function Compat.Unsupported(name, hint)
    if not warnedOnce[name] then
        warnedOnce[name] = true
        print(string.format("[compat-fivem] %s is not supported on AmericasM%s", name, hint and (": " .. hint) or ""))
    end
    return nil
end

--- Returns a function that warns once and returns `fallback` (for host-only FiveM natives).
function Compat.UnsupportedStub(name, fallback, hint)
    return function()
        Compat.Unsupported(name, hint)
        return fallback
    end
end

-- ============================================================================
-- Number plates
-- ============================================================================
-- The game has no plate text natives in this build. The plate lives in the server's
-- `veh:plate` entity state bag (what SpawnServerVehicle's `plate` option sets and what
-- persisted vehicles save), so both sides read it from there.

Compat.MAX_PLATE_LEN = 8

--- Cleans plate text the way the server does: up to 8 of A-Z, 0-9, space and '-', upper case.
function Compat.SanitizePlate(text)
    if text == nil then
        return ""
    end
    local cleaned = tostring(text):upper():gsub("[^A-Z0-9 %-]", "")
    return cleaned:sub(1, Compat.MAX_PLATE_LEN)
end

--- Plate text of the vehicle with this network ID, or "" when it has none.
function Compat.PlateForNetId(netId)
    local nid = math.tointeger(tonumber(netId))
    if nid == nil or nid <= 0 then
        return ""
    end
    local plate = readStateBag("entity:" .. tostring(nid), "veh:plate")
    if type(plate) ~= "string" then
        return ""
    end
    return plate
end

-- ============================================================================
-- Self-test (exported; also used by tests/compat.test.lua)
-- ============================================================================

--- Runs the pure-Lua parts of the layer (json, vectors, promises, helpers) and returns
--- `{ ok = boolean, checks = integer, failures = string[] }`.
function Compat.SelfTest()
    local failures, checks = {}, 0
    local function check(cond, label)
        checks = checks + 1
        if not cond then
            failures[#failures + 1] = label
        end
    end
    local function near(a, b)
        return math.abs(a - b) < 1e-6
    end

    -- name hashes (known public values)
    check(Compat.GetHashKey("adder") == -1216765807, "GetHashKey(adder) = 0xB779A091 as signed")
    check(Compat.GetHashKey("ADDER") == Compat.GetHashKey("adder"), "GetHashKey ignores case")
    check(Compat.GetHashKey("") == 0, "GetHashKey of an empty name is 0")
    check(Compat.NameForHash(Compat.GetHashKey("Adder")) == "adder", "NameForHash recovers a GetHashKey name")
    check(Compat.NameForHash(0x705E61F2) == "mp_m_freemode_01", "NameForHash takes the unsigned form")
    do
        local saved = Compat.IS_SERVER
        Compat.IS_SERVER = false -- no log lines for the probe
        local n = Compat.RegisterDataFiles({
            { kind = "VEHICLE_METADATA_FILE", path = "probe", vehicles = { { model = "AmSelftestCar", name = "AMSTCAR" } } },
        })
        Compat.IS_SERVER = saved
        check(n == 1, "RegisterDataFiles records vehicles.meta vehicles")
        check(Compat.GetDisplayNameFromVehicleModel(Compat.GetHashKey("amselftestcar")) == "AMSTCAR", "display name from vehicles.meta")
        check(Compat.GetDisplayNameFromVehicleModel("adder") == "ADDER", "display name falls back to the model name")
        check(Compat.GetLabelText("ADDER") == "Adder", "label of a known display name")
        check(Compat.GetLabelText("AM_NO_SUCH_LABEL") == "NULL", "unknown labels read NULL")
        Compat.AddTextEntry("AMSTCAR", "Selftest Car")
        if Compat.TakeCommandText ~= nil then
            Compat.BeginTextCommand("STRING")
            Compat.AddTextComponent("~g~Paid~s~ ")
            Compat.AddTextComponent(50)
            check(Compat.TakeCommandText() == "Paid 50", "feed text joins its parts without colour codes")
            Compat.AddTextEntry("AM_ST_FEED", "Hello ~a~,~n~you have ~a~")
            Compat.BeginTextCommand("AM_ST_FEED")
            Compat.AddTextComponent("Bob")
            Compat.AddTextComponent("mail")
            check(Compat.TakeCommandText() == "Hello Bob, you have mail", "a feed label takes its parts in order")
            check(Compat.TakeCommandText() == "", "the feed text is taken once")
        end
        check(Compat.GetLabelText("AMSTCAR") == "Selftest Car", "AddTextEntry / GetLabelText")
        Compat.AddTextEntryByHash(Compat.GetHashKey("AM_HASH_LABEL"), "By hash")
        check(Compat.GetLabelText("AM_HASH_LABEL") == "By hash", "AddTextEntryByHash / GetLabelText")
        Compat.DataVehicles.amselftestcar = nil
        Compat.TextEntries.AMSTCAR = nil
    end    check(Compat.ModelForAppearance(0x705E61F2) == "mp_m_freemode_01", "freemode hash resolves to its name")
    check(Compat.ModelForAppearance(0x12345678) == nil, "an unknown 32-bit GTA V hash has no model")
    check(Compat.ModelForAppearance(0x682F75490EDA43FB) == 0x682F75490EDA43FB, "64-bit model keys pass through")
    check(Compat.ComponentAppearancePatch(11, 4).top == 5, "torso drawable 4 is top slot 5")
    check(Compat.ComponentAppearancePatch(1, 4) == nil, "masks have no wardrobe slot")
    check(Compat.HeadOverlayAppearancePatch(1, 255).beard == 0, "overlay index 255 removes the beard")
    check(Compat.HairColorAppearancePatch(3).hairColor == 4, "hair colour 3 is slot 4")
    local clean = Compat.SanitizeAppearancePatch({ top = 3, pants = -1, model = "MP_F_Freemode_01", evil = 1 })
    check(clean ~= nil and clean.top == 3 and clean.pants == nil and clean.model == "mp_f_freemode_01"
        and clean.evil == nil, "SanitizeAppearancePatch keeps known, valid fields")
    check(Compat.SanitizeAppearancePatch({ evil = 1 }) == nil, "SanitizeAppearancePatch drops an empty patch")

    -- json
    local encoded = Compat.json.encode({ name = "a\"b", list = { 1, 2, 3 }, nested = { ok = true }, empty = {} })
    check(type(encoded) == "string", "json.encode returns a string")
    local decoded = Compat.json.decode(encoded)
    check(type(decoded) == "table" and decoded.name == "a\"b", "json round-trips strings")
    check(type(decoded) == "table" and #decoded.list == 3 and decoded.list[3] == 3, "json round-trips arrays")
    check(type(decoded) == "table" and decoded.nested.ok == true, "json round-trips nested objects")
    check(Compat.json.decode("[1, 2.5, \"x\", false, null]")[2] == 2.5, "json decodes mixed arrays")
    check(Compat.json.decode("{\"u\":\"\\u00e9\"}").u == "\195\169", "json decodes \\u escapes to UTF-8")
    check(Compat.json.decode("{bad") == nil, "json.decode returns nil on malformed input")
    check(not pcall(Compat.json.decode, "{bad", true), "json.decode(strict) raises on malformed input")
    local big = string.rep("x", 6000) .. "\n\"end"
    local bigDecoded = Compat.json.decode(Compat.json.encode({ blob = big, n = -12.5e2 }))
    check(type(bigDecoded) == "table" and bigDecoded.blob == big, "json handles strings over 4 KiB")
    check(type(bigDecoded) == "table" and bigDecoded.n == -1250, "json number exponents")
    check(Compat.json.decode("-") == nil, "json rejects a bare minus")

    -- Citizen.InvokeNative picks the InvokeNative* variant from its result marker
    do
        local savedF, savedP = rawget(_G, "InvokeNativeFloat"), rawget(_G, "PointerValueInt")
        local seen
        _G.InvokeNativeFloat = function(hash, ...)
            seen = { hash = hash, args = table.pack(...) }
            return 1.5
        end
        _G.PointerValueInt = function()
            return "ptr"
        end
        local okCall, res = pcall(Compat.InvokeNative, "0x10", 7, Compat.PointerValueInt(), Compat.ResultAsFloat())
        check(okCall and res == 1.5 and seen and seen.hash == 16 and seen.args.n == 2 and seen.args[2] == "ptr",
            "Citizen.InvokeNative with ResultAsFloat and a pointer")
        _G.InvokeNativeFloat, _G.PointerValueInt = savedF, savedP
    end

    -- vectors
    local v = Compat.vector3(3, 4, 0)
    check(near(#v, 5), "#vector3 is its length")
    local sum = v + Compat.vector3(1, 1, 1)
    check(sum.x == 4 and sum.y == 5 and sum.z == 1, "vector3 addition")
    check((v * 2).y == 8, "vector3 scalar multiplication")
    check(v == Compat.vector3(3, 4, 0), "vector3 equality")
    local sw = v.yx
    check(Compat.IsVector(sw) and sw.x == 4 and sw.y == 3, "vector swizzle")
    check(tostring(Compat.vector2(1, 2)):match("^vector2") ~= nil, "vector tostring")
    local n = Compat.norm(v)
    check(near(n.x, 0.6) and near(n.y, 0.8), "norm()")
    check(Compat.vector4(1, 2, 3, 4).w == 4, "vector4 w component")

    -- promises (synchronous resolution; Await is covered by threads at runtime)
    local seen
    local p = Compat.promise.new()
    p:next(function(x)
        return x * 2
    end):next(function(y)
        seen = y
    end)
    p:resolve(21)
    check(seen == 42, "promise chaining")
    local allSeen
    Compat.promise.all({ 1, Compat.promise.new(function(resolve)
        resolve(2)
    end) }):next(function(list)
        allSeen = list
    end)
    check(type(allSeen) == "table" and allSeen[1] == 1 and allSeen[2] == 2, "promise.all")
    local rejected
    Compat.promise.new(function(_resolve, reject)
        reject("nope")
    end):next(nil, function(e)
        rejected = e
    end)
    check(rejected == "nope", "promise rejection")
    check(Compat.Await(7) == 7, "Await passes plain values through")

    -- helpers
    check(Compat.GetPlayerFromStateBagName("player:12") == 12, "GetPlayerFromStateBagName")
    check(Compat.GetEntityFromStateBagName("entity:40") == 40, "GetEntityFromStateBagName")
    check(Compat.GetPlayerFromStateBagName("global") == 0, "GetPlayerFromStateBagName on non-player bag")
    check(Compat.IsDuplicityVersion() == (Compat.IS_SERVER == true), "IsDuplicityVersion matches side")
    if Compat.IS_SERVER ~= true and rawget(_G, "IsEntityDead") ~= nil then
        -- The raw named native (a GTA V hash) stopped any resource that called it.
        check(IsEntityDead == Compat.IsEntityDead, "IsEntityDead is the compat check, not a raw native")
        check(IsEntityDead(PlayerPedId()) == false, "the local player is alive")
    end
    check(type(Compat.GetGameTimer()) == "number", "GetGameTimer")
    check(Compat.SanitizePlate("ab-12 c!d") == "AB-12 CD", "SanitizePlate keeps letters, digits, space and dash")
    check(Compat.SanitizePlate("123456789") == "12345678", "SanitizePlate keeps 8 characters")
    check(Compat.SanitizePlate(nil) == "", "SanitizePlate of nil is empty")
    check(Compat.PlateForNetId(0) == "", "PlateForNetId of an invalid net ID is empty")

    for _, extra in ipairs(Compat._extraSelfTests or {}) do
        extra(check)
    end

    return { ok = #failures == 0, checks = checks, failures = failures }
end

-- ============================================================================
-- Callback Namespace (populated by server/compat.lua and client/compat.lua)
-- ============================================================================

Compat.Callback = {}

-- ============================================================================
-- Opt-In Non-Destructive Global Alias Installer
-- ============================================================================

function Compat._registerSideInstaller(fn)
    if type(fn) == "function" then
        Compat._sideInstallers[#Compat._sideInstallers + 1] = fn
    end
end

local function installIfMissing(name, value)
    if _G[name] == nil and value ~= nil then
        _G[name] = value
        return true
    end
    return false
end

Compat._installIfMissing = installIfMissing

--- Installs optional ergonomic global aliases ONLY when the global slot is nil.
--- Never overwrites any existing native AmericasM binding.
function Compat.InstallGlobals()
    local installed = {}

    if installIfMissing("Citizen", {
        CreateThread = Compat.CreateThread,
        Wait = Compat.Wait,
        SetTimeout = Compat.SetTimeout,
    }) then
        installed[#installed + 1] = "Citizen"
    end

    if installIfMissing("Player", Compat.PlayerState) then
        installed[#installed + 1] = "Player"
    end

    if installIfMissing("Entity", Compat.EntityState) then
        installed[#installed + 1] = "Entity"
    end

    if installIfMissing("GlobalState", Compat.GlobalState) then
        installed[#installed + 1] = "GlobalState"
    end

    -- Fill missing members of the native Citizen table without replacing existing ones.
    if type(Citizen) == "table" then
        local citizenExtras = {
            Await = Compat.Await,
            Trace = function(msg)
                local text = tostring(msg or "")
                if text:sub(-1) == "\n" then
                    text = text:sub(1, -2)
                end
                print(text)
            end,
            CreateThreadNow = Compat.CreateThread,
            SetTimeout = Compat.SetTimeout,
            InvokeNative = Compat.InvokeNative,
            ResultAsInteger = Compat.ResultAsInteger,
            ResultAsLong = Compat.ResultAsLong,
            ReturnResultAnyway = Compat.ReturnResultAnyway,
            ResultAsFloat = Compat.ResultAsFloat,
            ResultAsString = Compat.ResultAsString,
            ResultAsVector = Compat.ResultAsVector,
            PointerValueInt = Compat.PointerValueInt,
            PointerValueIntInitialized = Compat.PointerValueIntInitialized,
            PointerValueFloat = Compat.PointerValueFloat,
            PointerValueFloatInitialized = Compat.PointerValueFloatInitialized,
            PointerValueVector = Compat.PointerValueVector,
        }
        for k, v in pairs(citizenExtras) do
            if rawget(Citizen, k) == nil then
                Citizen[k] = v
                installed[#installed + 1] = "Citizen." .. k
            end
        end
    end

    local sharedGlobals = {
        { "json", Compat.json },
        { "vector2", Compat.vector2 },
        { "vector3", Compat.vector3 },
        { "vector4", Compat.vector4 },
        { "vec2", Compat.vector2 },
        { "vec3", Compat.vector3 },
        { "vec4", Compat.vector4 },
        { "vec", Compat.vec },
        { "norm", Compat.norm },
        { "promise", Compat.promise },
        { "IsDuplicityVersion", Compat.IsDuplicityVersion },
        { "GetGameTimer", Compat.GetGameTimer },
        { "GetHashKey", Compat.GetHashKey },
        { "joaat", Compat.GetHashKey },
        { "RegisterServerEvent", Compat.RegisterServerEvent },
        { "GetPlayerFromStateBagName", Compat.GetPlayerFromStateBagName },
        { "GetEntityFromStateBagName", Compat.GetEntityFromStateBagName },
        { "GetResourceState", Compat.GetResourceState },
        { "GetConvar", Compat.GetConvar },
        { "GetConvarInt", Compat.GetConvarInt },
        { "GetConvarBool", Compat.GetConvarBool },
        { "GetConvarFloat", Compat.GetConvarFloat },
        { "GetStateBagValue", Compat.GetStateBagValue },
        { "AddConvarChangeListener", Compat.AddConvarChangeListener },
        { "RemoveConvarChangeListener", Compat.RemoveConvarChangeListener },
        { "GetGameName", function() return "gta6" end },
        { "GetResourceKvpString", Compat.GetResourceKvpString },
        { "GetResourceKvpInt", Compat.GetResourceKvpInt },
        { "GetResourceKvpFloat", Compat.GetResourceKvpFloat },
        { "SetResourceKvp", Compat.SetResourceKvp },
        { "SetResourceKvpInt", Compat.SetResourceKvpInt },
        { "SetResourceKvpFloat", Compat.SetResourceKvpFloat },
        { "DeleteResourceKvp", Compat.DeleteResourceKvp },
        { "StartFindKvp", Compat.StartFindKvp },
        { "FindKvp", Compat.FindKvp },
        { "EndFindKvp", Compat.EndFindKvp },
    }
    for i = 1, #sharedGlobals do
        local entry = sharedGlobals[i]
        if installIfMissing(entry[1], entry[2]) then
            installed[#installed + 1] = entry[1]
        end
    end

    for i = 1, #Compat._sideInstallers do
        local ok, names = pcall(Compat._sideInstallers[i], installIfMissing)
        if ok and type(names) == "table" then
            for j = 1, #names do
                installed[#installed + 1] = names[j]
            end
        end
    end

    return installed
end

return Compat
