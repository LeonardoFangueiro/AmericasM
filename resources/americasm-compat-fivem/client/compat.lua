-- AmericasM V3 Opt-In Clean-Room Compatibility Adapter (Client)
-- Provides client-side state bag proxy, ped handle shim, and RPC callback helpers.
local type = type


Compat.IS_SERVER = false

-- The host knows bags by player id, so the local player's bag follows our server id.
Compat.LocalPlayerState = Compat.MakeStateBagProxy(function()
    return "player:" .. tostring(Compat.LocalServerId())
end)

--- The local player's server ID (falls back to 1 before the host reports it).
function Compat.LocalServerId()
    if type(GetLocalPlayerServerId) == "function" then
        local id = math.tointeger(tonumber(GetLocalPlayerServerId()))
        if id and id > 0 then
            return id
        end
    end
    return 1
end

--- Ped handles are player server IDs: omitted / -1 / PlayerId() -> the local player's ped,
--- any other player ID -> that player's ped (0 if invalid).
function Compat.GetPlayerPed(playerId)
    if playerId == nil or playerId == -1 then
        return Compat.LocalServerId()
    end
    local pid = tonumber(playerId)
    if not pid or pid < 0 then
        return 0
    end
    return math.floor(pid)
end

--- Returns `(x, y, z)` world coordinates using native `GetPlayerCoords`.
function Compat.GetEntityCoords(playerId)
    if type(GetPlayerCoords) ~= "function" then
        return 0.0, 0.0, 0.0
    end
    if playerId == nil or playerId == -1 or playerId == Compat.LocalServerId() then
        local x, y, z = GetPlayerCoords()
        return x or 0.0, y or 0.0, z or 0.0
    end
    local pid = tonumber(playerId)
    if not pid or pid <= 0 then
        return 0.0, 0.0, 0.0
    end
    local x, y, z = GetPlayerCoords(math.floor(pid))
    return x or 0.0, y or 0.0, z or 0.0
end

--- Thin wrapper around `TriggerServerEvent`.
function Compat.TriggerServerEvent(eventName, ...)
    if type(eventName) ~= "string" or eventName == "" or type(TriggerServerEvent) ~= "function" then
        return false
    end
    TriggerServerEvent(eventName, ...)
    return true
end

--- `TriggerLatentServerEvent(name, bytesPerSecond, ...)`: sent at once (payloads are bounded).
function Compat.TriggerLatentServerEvent(eventName, _bytesPerSecond, ...)
    return Compat.TriggerServerEvent(eventName, ...)
end

local function isLocalPed(ped)
    local n = tonumber(ped)
    return n == nil or n == -1 or n == Compat.LocalServerId()
end

--- `TaskPlayAnim(ped, dict, clip, blendIn, blendOut, duration, flag, ...)` for the local ped:
--- plays through the synced emote system, so other players see it too. Other peds are not
--- driven from client scripts here.
function Compat.TaskPlayAnim(ped, dict, clip, blendIn, _blendOut, duration, flag)
    if not isLocalPed(ped) then
        Compat.Unsupported("TaskPlayAnim on another ped", "only the local player's ped plays animations from client scripts")
        return false
    end
    if type(PlayEmote) ~= "function" then
        return false
    end
    if type(dict) == "number" then dict = tostring(dict) end
    if type(clip) == "number" then clip = tostring(clip) end
    return PlayEmote(dict, clip, math.tointeger(tonumber(flag)) or 1, nil,
        math.tointeger(tonumber(duration)) or -1, tonumber(blendIn) or 4.0) == true
end

--- `ClearPedTasks` / `ClearPedTasksImmediately` / `StopAnimTask` for the local ped.
function Compat.ClearPedTasks(ped)
    if isLocalPed(ped) and type(StopEmote) == "function" then
        return StopEmote() == true
    end
    return false
end

-- ============================================================================
-- Player model & clothing (client)
-- ============================================================================
-- Clothing menus call these many times per change. Changes to the local player are collected
-- for a moment and sent to the server as one request; the server applies them to the saved
-- character when the server allows looks from client scripts (see amcompat_client_appearance).

local pendingLook, lookFlushQueued = nil, false

local function flushLook()
    lookFlushQueued = false
    local patch = pendingLook
    pendingLook = nil
    if patch ~= nil then
        Compat.TriggerServerEvent(Compat.APPEARANCE_EVENT, patch)
    end
end

local function queueLook(patch)
    if patch == nil then
        return false
    end
    pendingLook = pendingLook or {}
    for k, v in pairs(patch) do
        pendingLook[k] = v
    end
    if not lookFlushQueued then
        lookFlushQueued = true
        if type(SetTimeout) == "function" then
            SetTimeout(150, flushLook)
        else
            flushLook()
        end
    end
    return true
end

local function localPedOnly(name, ped)
    if isLocalPed(ped) then
        return true
    end
    Compat.Unsupported(name .. " on another ped", "client scripts change only the local player's look")
    return false
end

function Compat.SetPlayerModelClient(player, model)
    if not localPedOnly("SetPlayerModel", player) then
        return false
    end
    local value = Compat.ModelForAppearance(model)
    if value == nil then
        Compat.Unsupported("SetPlayerModel with a bare GTA V model hash",
            "pass the model name, or a GetHashKey(\"name\") result")
        return false
    end
    return queueLook({ model = value })
end

function Compat.SetPedComponentVariationClient(ped, componentId, drawableId)
    return localPedOnly("SetPedComponentVariation", ped)
        and queueLook(Compat.ComponentAppearancePatch(componentId, drawableId))
end

function Compat.SetPedHeadOverlayClient(ped, overlayId, index)
    return localPedOnly("SetPedHeadOverlay", ped)
        and queueLook(Compat.HeadOverlayAppearancePatch(overlayId, index))
end

function Compat.SetPedHairColorClient(ped, colorId)
    return localPedOnly("SetPedHairColor", ped) and queueLook(Compat.HairColorAppearancePatch(colorId))
end

-- ============================================================================
-- DrawMarker (client)
-- ============================================================================
-- FiveM draws a marker for one frame per call. Here each distinct marker becomes a world
-- marker while scripts keep drawing it, and is removed about a quarter second after they stop.

local drawnMarkers, markerGen, markerSweepStarted = {}, 0, false
-- FiveM marker types that are cylinders, circles or spheres; arrows, chevrons, cones and
-- numbers draw as a chevron.
local ringMarkerTypes = { [1] = true, [23] = true, [25] = true, [26] = true, [27] = true, [28] = true }

local function markerKind(markerType, scaleZ)
    local t = math.tointeger(tonumber(markerType)) or 1
    if ringMarkerTypes[t] then
        return (scaleZ >= 3.0) and 2 or 0
    end
    return 1
end

local function colorByte(v, default)
    local n = math.tointeger(tonumber(v)) or default
    return math.max(0, math.min(255, n))
end

local function clearAllDrawnMarkers()
    for key, entry in pairs(drawnMarkers) do
        if type(RemoveWorldMarker) == "function" and entry and entry.handle then
            pcall(RemoveWorldMarker, entry.handle)
        end
        drawnMarkers[key] = nil
    end
end

local function startMarkerSweep()
    if markerSweepStarted or type(CreateThread) ~= "function" or type(Wait) ~= "function" then
        return
    end
    markerSweepStarted = true
    CreateThread(function()
        while next(drawnMarkers) ~= nil do
            Wait(250)
            for key, entry in pairs(drawnMarkers) do
                if entry.gen ~= markerGen then
                    if type(RemoveWorldMarker) == "function" then
                        RemoveWorldMarker(entry.handle)
                    end
                    drawnMarkers[key] = nil
                end
            end
            markerGen = markerGen + 1
        end
        markerSweepStarted = false
    end)
end

if type(AddEventHandler) == "function" then
    AddEventHandler("onResourceStop", function(resName)
        local cur = type(GetCurrentResourceName) == "function" and GetCurrentResourceName() or nil
        if resName == cur or resName == "americasm-compat-fivem" then
            clearAllDrawnMarkers()
        end
    end)
end

--- `DrawMarker(type, x, y, z, dirX, dirY, dirZ, rotX, rotY, rotZ, scaleX, scaleY, scaleZ,
--- r, g, b, a, ...)`. Direction, rotation, bobbing, facing and textures are not drawn.
function Compat.DrawMarker(markerType, x, y, z, _dx, _dy, _dz, _rx, _ry, _rz, sx, sy, sz, r, g, b, a)
    if type(RegisterWorldMarker) ~= "function" then
        return
    end
    x, y, z = tonumber(x), tonumber(y), tonumber(z)
    if x == nil or y == nil or z == nil then
        return
    end
    sx, sy, sz = tonumber(sx) or 1.0, tonumber(sy) or 1.0, tonumber(sz) or 1.0
    local kind = markerKind(markerType, sz)
    r, g, b, a = colorByte(r, 255), colorByte(g, 255), colorByte(b, 255), colorByte(a, 255)
    local key = string.format("%d|%.1f|%.1f|%.1f|%.1f|%.1f|%.1f|%d|%d|%d|%d", kind, x, y, z, sx, sy, sz, r, g, b, a)
    local entry = drawnMarkers[key]
    if entry == nil then
        local handle = RegisterWorldMarker({
            x = x, y = y, z = z, kind = kind, drawDist = 100.0,
            scale = { x = sx, y = sy, z = sz },
            color = { r = r, g = g, b = b, a = a },
        })
        if handle == nil or handle == 0 then
            return -- this resource already has as many markers as it may
        end
        entry = { handle = handle }
        drawnMarkers[key] = entry
        startMarkerSweep()
    end
    entry.gen = markerGen
end

--- Number of markers DrawMarker is currently showing (for tests and debugging).
function Compat.DrawnMarkerCount()
    local n = 0
    for _ in pairs(drawnMarkers) do
        n = n + 1
    end
    return n
end

-- Models and animation dictionaries stream in on demand when they are used, so the request /
-- release pair is a no-op and the "loaded" checks report ready (scripts that wait on them in a
-- loop carry on at once).
local function streamedNoop() end
local function streamedReady()
    return true
end

--- Invokes a server RPC callback asynchronously via `lib.callback.trigger` or native `TriggerServerCallback`.
function Compat.Callback.trigger(name, cb, ...)
    if type(name) ~= "string" or name == "" or type(cb) ~= "function" then
        return 0
    end
    if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.trigger) == "function" then
        return lib.callback.trigger(name, cb, ...)
    end
    if type(TriggerServerCallback) == "function" then
        return TriggerServerCallback(name, cb, ...)
    end
    return 0
end

--- Coroutine-yielding client RPC call (must run inside CreateThread/SetTimeout).
--- Returns `(ok, result)` with bounded timeout cleanup (default 10000 ms).
function Compat.Callback.await(name, timeoutMs, ...)
    if type(name) ~= "string" or name == "" then
        return false, "invalid callback name"
    end
    local timeout = tonumber(timeoutMs) or 10000
    if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.awaitWithTimeout) == "function" then
        local res, ok = lib.callback.awaitWithTimeout(name, timeout, ...)
        if ok == true then
            return true, res
        end
        return false, ok
    end
    if type(AwaitServerCallback) == "function" then
        return AwaitServerCallback(name, timeout, ...)
    end
    return false, "rpc unavailable"
end

-- Host-provided death checks, taken before Compat.InstallGlobals puts these shims (or the raw
-- named natives, whose GTA V hashes don't exist in this game: calling one stopped the resource)
-- into the globals. Delegating to the globals afterwards would call the shim itself.
local hostIsEntityDead = rawget(_G, "IsEntityDead")
local hostIsPedDeadOrDying = rawget(_G, "IsPedDeadOrDying")
local hostIsPlayerDead = rawget(_G, "IsPlayerDead")

--- Returns true if the given entity handle is dead (a host `IsEntityDead` if there is one,
--- else the local player's health / local or entity state bag `isDead`).
function Compat.IsEntityDead(entity)
    if type(hostIsEntityDead) == "function" then
        return hostIsEntityDead(entity) == true
    end
    local eid = tonumber(entity)
    if not eid or eid <= 0 then
        return false
    end
    eid = math.floor(eid)
    if eid == Compat.LocalServerId() then
        if Compat.LocalPlayerState.isDead == true then
            return true
        end
        if type(GetPlayerHealth) == "function" then
            local hp = tonumber(GetPlayerHealth())
            if hp ~= nil and hp <= 0 then
                return true
            end
        end
    end
    local bag = Compat.EntityState(eid)
    return bag.state.isDead == true
end

--- Returns true if the given ped handle is dead or dying (FiveM `IsPedDeadOrDying` parity).
function Compat.IsPedDeadOrDying(ped, _checkMelee)
    if type(hostIsPedDeadOrDying) == "function" then
        return hostIsPedDeadOrDying(ped, _checkMelee) == true
    end
    return Compat.IsEntityDead(ped)
end

--- Returns true if the specified player (omitted or -1 = local player) is currently dead.
function Compat.IsPlayerDead(playerId)
    if type(hostIsPlayerDead) == "function" then
        return hostIsPlayerDead(playerId) == true
    end
    if playerId == nil or playerId == -1 then
        return Compat.IsEntityDead(Compat.LocalServerId())
    end
    local pid = tonumber(playerId)
    if not pid or pid <= 0 then
        return false
    end
    local pstate = Compat.PlayerState(math.floor(pid))
    if pstate.state.isDead == true then
        return true
    end
    return Compat.IsEntityDead(Compat.GetPlayerPed(pid))
end

-- ============================================================================
-- FiveM-style player & entity natives (client)
-- ============================================================================

local function knownPlayer(pid)
    if pid == Compat.LocalServerId() then
        return true
    end
    if type(GetPlayerCoords) == "function" then
        return GetPlayerCoords(pid) ~= nil
    end
    return false
end

function Compat.PlayerPedId()
    return Compat.LocalServerId()
end

--- Client player index; equal to the server ID here, so GetPlayerServerId is the identity.
function Compat.PlayerId()
    return Compat.LocalServerId()
end

function Compat.GetPlayerServerId(player)
    if player == nil or player == -1 then
        return Compat.LocalServerId()
    end
    return math.tointeger(tonumber(player)) or 0
end

function Compat.GetPlayerFromServerId(serverId)
    local pid = math.tointeger(tonumber(serverId))
    if pid and knownPlayer(pid) then
        return pid
    end
    return -1
end

--- Players this client knows about (local player first), as integers.
function Compat.GetActivePlayers()
    local out = { Compat.LocalServerId() }
    if type(GetPlayers) == "function" then
        for _, id in ipairs(GetPlayers() or {}) do
            local pid = math.tointeger(tonumber(id))
            if pid and pid ~= out[1] then
                out[#out + 1] = pid
            end
        end
    end
    return out
end

function Compat.NetworkIsPlayerActive(player)
    local pid = math.tointeger(tonumber(player))
    return pid ~= nil and knownPlayer(pid)
end

function Compat.GetPlayerNameClient(player)
    local pid = Compat.GetPlayerServerId(player)
    if type(GetStateBag) == "function" then
        local name = GetStateBag("player:" .. pid, "name")
        if type(name) == "string" and name ~= "" then
            return name
        end
    end
    return "Player " .. pid
end

-- Vehicles. A vehicle handle is its network id plus `Compat.VEHICLE_HANDLE_BASE`, so it never
-- equals a ped handle (a player server id). The client sees the vehicles players sit in.
Compat.VEHICLE_HANDLE_BASE = 0x100000

--- The network id behind a vehicle handle, or nil.
function Compat.VehicleNetId(entity)
    local h = math.tointeger(tonumber(entity))
    if h and h > Compat.VEHICLE_HANDLE_BASE then
        return h - Compat.VEHICLE_HANDLE_BASE
    end
    return nil
end

--- The host's view of a vehicle handle (`GetVehicleState`), or nil.
function Compat.VehicleState(entity)
    local net = Compat.VehicleNetId(entity)
    if not net or type(GetVehicleState) ~= "function" then
        return nil
    end
    return GetVehicleState(net)
end

local function pedPlayer(ped)
    local pid = math.tointeger(tonumber(ped))
    if pid == nil or pid == -1 then
        return Compat.LocalServerId()
    end
    return pid
end

local lastLocalVehicle = nil

function Compat.GetVehiclePedIsIn(ped, lastVehicle)
    if type(GetPlayerVehicle) ~= "function" then
        return 0
    end
    local pid = pedPlayer(ped)
    local net = math.tointeger(GetPlayerVehicle(pid)) or 0
    local isLocal = pid == Compat.LocalServerId()
    if net > 0 then
        if isLocal then
            lastLocalVehicle = net
        end
        return Compat.VEHICLE_HANDLE_BASE + net
    end
    if lastVehicle and isLocal and lastLocalVehicle then
        return Compat.VEHICLE_HANDLE_BASE + lastLocalVehicle
    end
    return 0
end

function Compat.IsPedInVehicle(ped, vehicle, _atGetIn)
    local v = math.tointeger(tonumber(vehicle))
    return v ~= nil and v ~= 0 and Compat.GetVehiclePedIsIn(ped, false) == v
end

--- Seat -1 is the driver, 0 and up the passengers (the host counts the driver as 0).
function Compat.GetPedInVehicleSeat(vehicle, seat)
    local st = Compat.VehicleState(vehicle)
    local s = math.tointeger(tonumber(seat))
    if not st or s == nil or type(st.occupants) ~= "table" then
        return 0
    end
    return math.tointeger(st.occupants[s + 1]) or 0
end

function Compat.IsVehicleSeatFree(vehicle, seat)
    return Compat.VehicleState(vehicle) ~= nil and Compat.GetPedInVehicleSeat(vehicle, seat) == 0
end

--- Metres per second. A vehicle or seated ped reads the vehicle's speed; a ped on foot reads
--- its measured movement velocity.
function Compat.GetEntitySpeed(entity)
    local st = Compat.VehicleState(entity)
    if not st then
        local veh = Compat.GetVehiclePedIsIn(entity, false)
        st = veh ~= 0 and Compat.VehicleState(veh) or nil
    end
    if st then
        return tonumber(st.speed) or 0.0
    end
    local v = Compat.GetEntityVelocity(entity)
    return math.sqrt(v.x * v.x + v.y * v.y + v.z * v.z)
end

function Compat.GetEntityModel(entity)
    local st = Compat.VehicleState(entity)
    return st and (math.tointeger(st.model) or 0) or 0
end

--- True when two fuel percents differ by at least 0.5 (the report/apply threshold).
function Compat.FuelShareDue(last, now)
    return math.abs((tonumber(now) or 0.0) - (tonumber(last) or 0.0)) >= 0.5
end

--- `GetVehicleNumberPlateText(vehicle)`: the plate the server set in `veh:plate`, or "".
function Compat.GetVehicleNumberPlateText(vehicle)
    local net = Compat.VehicleNetId(vehicle)
    return net and Compat.PlateForNetId(net) or ""
end

--- `GetIsVehicleEngineRunning(vehicle)`: the engine flag the server tracks, for a car someone sits
--- in (an empty parked car reads as off).
function Compat.GetIsVehicleEngineRunning(vehicle)
    local st = Compat.VehicleState(vehicle)
    if st == nil or st.engine_on ~= true or type(st.occupants) ~= "table" then
        return false
    end
    return next(st.occupants) ~= nil
end

--- `GetVehicleCurrentGear(vehicle)`: the gearbox gear (0 = reverse), 0 when the game has none.
function Compat.GetVehicleCurrentGear(vehicle)
    local net = Compat.VehicleNetId(vehicle)
    if net == nil or type(GetVehicleNativeHandle) ~= "function" or type(GetVehicleGear) ~= "function" then
        return 0
    end
    local h = GetVehicleNativeHandle(net)
    if h == nil then
        return 0
    end
    return math.tointeger(GetVehicleGear(h)) or 0
end

function Compat.IsEntityAVehicle(entity)
    return Compat.VehicleState(entity) ~= nil
end

function Compat.IsEntityAPed(entity)
    return Compat.VehicleNetId(entity) == nil and Compat.DoesEntityExist(entity)
end

-- Model hashes from GetHashKey are 32-bit; vehicles report the game's 64-bit model key.
local function vehicleModelKey(model)
    if model == nil or model == 0 then
        return nil
    end
    local name = type(model) == "string" and model or (type(Compat.NameForHash) == "function" and Compat.NameForHash(model) or nil)
    if name and type(GetModelKey) == "function" then
        return GetModelKey(name)
    end
    return math.tointeger(tonumber(model))
end

--- `GetVehicleNumberOfPassengers(vehicle)`: count of occupied non-driver seats (seat >= 1).
function Compat.GetVehicleNumberOfPassengers(vehicle)
    local st = Compat.VehicleState(vehicle)
    if not st or type(st.occupants) ~= "table" then
        return 0
    end
    local n = 0
    for seat in pairs(st.occupants) do
        local s = math.tointeger(seat)
        if s and s >= 1 then
            n = n + 1
        end
    end
    return n
end

--- `GetClosestVehicle(x, y, z, radius, modelHash, flags)`: nearest known vehicle within `radius`
--- metres matching `modelHash` (any model when nil or 0), or 0.
--- Accepts `(x, y, z, ...)` or `(vector3, ...)`, as FiveM natives do: returns x, y, z and the rest.
local function coordsThen(x, ...)
    if type(x) == "table" or type(x) == "userdata" then
        return x.x, x.y, x.z, ...
    end
    return x, ...
end

function Compat.GetClosestVehicle(...)
    local x, y, z, radius, model = coordsThen(...)
    if type(GetKnownVehicles) ~= "function" or type(GetVehicleState) ~= "function" then
        return 0
    end
    x, y, z = tonumber(x) or 0.0, tonumber(y) or 0.0, tonumber(z) or 0.0
    local r = tonumber(radius) or 0.0
    if r < 0.0 then
        return 0
    end
    local best, bestSq = 0, r * r
    local wantKey = vehicleModelKey(model)
    for _, net in ipairs(GetKnownVehicles()) do
        local st = GetVehicleState(net)
        if type(st) == "table" then
            local m = math.tointeger(st.model) or 0
            if wantKey == nil or wantKey == 0 or m == wantKey then
                local dx = (tonumber(st.x) or 0.0) - x
                local dy = (tonumber(st.y) or 0.0) - y
                local dz = (tonumber(st.z) or 0.0) - z
                local sq = dx * dx + dy * dy + dz * dz
                if sq <= bestSq then
                    best, bestSq = Compat.VEHICLE_HANDLE_BASE + net, sq
                end
            end
        end
    end
    return best
end

function Compat.IsAnyVehicleNearPoint(...)
    local x, y, z, radius = coordsThen(...)
    return Compat.GetClosestVehicle(x, y, z, radius, 0, 0) ~= 0
end

function Compat.IsVehicleModel(vehicle, model)
    local st = Compat.VehicleState(vehicle)
    local want = vehicleModelKey(model)
    return st ~= nil and want ~= nil and (math.tointeger(st.model) or 0) == want
end

--- `GetEntityType(entity)`: 1 for peds, 2 for vehicles, 0 otherwise.
function Compat.GetEntityType(entity)
    if Compat.IsEntityAVehicle(entity) then
        return 2
    end
    return Compat.IsEntityAPed(entity) and 1 or 0
end

--- Control: the local ped, or a vehicle the local player is driving.
function Compat.HasControlOf(entity)
    if Compat.IsEntityAVehicle(entity) then
        return Compat.GetPedInVehicleSeat(entity, -1) == Compat.LocalServerId()
    end
    return isLocalPed(entity)
end

-- Network IDs: a player's ped is its own network ID; vehicles use their vehicle net ID.
local function playerNetId(value)
    local id = math.tointeger(tonumber(value))
    if id and id > 0 and Compat.IsEntityAPed(id) then
        return id
    end
    return 0
end

function Compat.VehToNet(entity)
    return Compat.VehicleNetId(entity) or 0
end

function Compat.NetToVeh(netId)
    local net = math.tointeger(tonumber(netId))
    if not net or net <= 0 or type(GetVehicleState) ~= "function" or GetVehicleState(net) == nil then
        return 0
    end
    return Compat.VEHICLE_HANDLE_BASE + net
end

function Compat.NetworkGetNetworkIdFromEntity(entity)
    local vehNet = Compat.VehicleNetId(entity)
    if vehNet then
        return vehNet
    end
    return playerNetId(entity)
end

function Compat.NetworkGetEntityFromNetworkId(netId)
    local veh = Compat.NetToVeh(netId)
    if veh ~= 0 then
        return veh
    end
    return playerNetId(netId)
end

function Compat.NetworkDoesNetworkIdExist(netId)
    return Compat.NetworkGetEntityFromNetworkId(netId) ~= 0
end

--- `GetGamePool("CVehicle")` / `GetGamePool("CPed")`: known vehicles or active player peds.
function Compat.GetGamePool(pool)
    local out = {}
    if pool == "CVehicle" and type(GetKnownVehicles) == "function" then
        for _, net in ipairs(GetKnownVehicles()) do
            out[#out + 1] = Compat.VEHICLE_HANDLE_BASE + net
        end
    elseif pool == "CPed" then
        out = Compat.GetActivePlayers()
    end
    return out
end

--- `GetEntityCoords(entity)` as a vector3: player peds and the vehicles players sit in.
function Compat.GetEntityCoordsVec(entity)
    local st = Compat.VehicleState(entity)
    if st then
        return Compat.vector3(st.x or 0.0, st.y or 0.0, st.z or 0.0)
    end
    local x, y, z = Compat.GetEntityCoords(entity == Compat.LocalServerId() and -1 or entity)
    return Compat.vector3(x, y, z)
end

--- Heading in degrees (0..360), FiveM convention.
function Compat.GetEntityHeading(entity)
    local st = Compat.VehicleState(entity)
    if st then
        return math.deg(tonumber(st.heading) or 0.0) % 360.0
    end
    if type(GetPlayerHeading) ~= "function" then
        return 0.0
    end
    local pid = math.tointeger(tonumber(entity))
    local rad
    if pid == nil or pid == Compat.LocalServerId() then
        rad = GetPlayerHeading()
    else
        rad = GetPlayerHeading(pid)
    end
    if type(rad) ~= "number" then
        return 0.0
    end
    return math.deg(rad) % 360.0
end

function Compat.GetEntityHealth(entity)
    if type(GetPlayerHealth) ~= "function" then
        return 0
    end
    local pid = math.tointeger(tonumber(entity))
    local hp
    if pid == nil or pid == Compat.LocalServerId() then
        hp = GetPlayerHealth()
    else
        hp = GetPlayerHealth(pid)
    end
    return math.floor(tonumber(hp) or 0)
end

-- Armor (#165): the local player's worn armor pieces, 0..100. Another player's armor is their
-- `ped:armor` state bag; only the local player's armor can be set.
function Compat.GetPedArmour(ped)
    local pid = math.tointeger(tonumber(ped))
    if pid == nil or pid == Compat.LocalServerId() then
        return type(GetPlayerArmour) == "function" and math.floor(tonumber(GetPlayerArmour()) or 0) or 0
    end
    local v = type(GetStateBag) == "function" and GetStateBag("player:" .. pid, "ped:armor") or nil
    return math.floor(tonumber(v) or 0)
end

function Compat.SetPedArmour(ped, amount)
    local pid = math.tointeger(tonumber(ped))
    if (pid ~= nil and pid ~= Compat.LocalServerId()) or type(SetPlayerArmour) ~= "function" then
        return
    end
    SetPlayerArmour(tonumber(amount) or 0)
end

function Compat.AddArmourToPed(ped, amount)
    Compat.SetPedArmour(ped, Compat.GetPedArmour(ped) + (tonumber(amount) or 0))
end

function Compat.IsPedInAnyVehicle(ped, _atGetIn)
    if type(IsPlayerInVehicle) ~= "function" then
        return false
    end
    local pid = math.tointeger(tonumber(ped))
    if pid == nil or pid == Compat.LocalServerId() then
        return IsPlayerInVehicle() == true
    end
    return IsPlayerInVehicle(pid) == true
end

function Compat.DoesEntityExist(entity)
    if Compat.VehicleNetId(entity) then
        return Compat.VehicleState(entity) ~= nil
    end
    local pid = math.tointeger(tonumber(entity))
    return pid ~= nil and pid > 0 and knownPlayer(pid)
end

-- FiveM GetGroundZFor_3dCoord(x, y, z, ignoreWater) -> found, groundZ. Backed by the host's
-- `GetGroundZAt`, which gives the topmost surface at (x, y): indoors that is the roof, so a
-- result far above z means the point is under cover. `found` is false where the world is not
-- loaded yet.
function Compat.GetGroundZFor_3dCoord(x, y, _z, _ignoreWater)
    if type(GetGroundZAt) ~= "function" then
        return false, 0.0
    end
    local gz = GetGroundZAt(tonumber(x) or 0.0, tonumber(y) or 0.0)
    if gz == nil then
        return false, 0.0
    end
    return true, gz
end

function Compat.ExecuteCommandClient(cmd)
    Compat.Unsupported("ExecuteCommand", "call the command's handler function directly, or TriggerEvent")
    return false, cmd
end

-- GTA's text commands for the notification feed and help text, as ESX's ShowNotification and
-- many scripts call them: Begin* names the text (a label, or "STRING"), AddTextComponent*
-- adds its parts, End* shows it as an AmericasM notice. GTA colour codes (~g~, ~s~, ...) are
-- dropped and ~n~ is a space.
local textCommand = { entry = "STRING", parts = {} }

local function beginTextCommand(entry)
    textCommand.entry = tostring(entry or "STRING")
    textCommand.parts = {}
end

local function addTextComponent(value)
    local parts = textCommand.parts
    if #parts < 32 and value ~= nil then
        parts[#parts + 1] = tostring(value)
    end
end

Compat.BeginTextCommand = beginTextCommand
Compat.AddTextComponent = addTextComponent

--- The text built since the last Begin*, its parts in a label's ~a~ places (or joined).
function Compat.TakeCommandText()
    local entry, parts = textCommand.entry, textCommand.parts
    textCommand.entry, textCommand.parts = "STRING", {}
    local text
    local label = Compat.TextEntries[entry]
    if label ~= nil then
        local i = 0
        text = label:gsub("~a~", function()
            i = i + 1
            return parts[i] or ""
        end)
    else
        text = table.concat(parts)
    end
    text = text:gsub("~n~", " "):gsub("~[%a_]+~", "")
    return text
end

local function showNotice(notice)
    if type(Notify) == "function" then
        Notify(notice)
    elseif type(ShowNotification) == "function" then
        ShowNotification(type(notice) == "table" and (notice.description or "") or notice)
    end
end

function Compat.EndTextCommandThefeedPostTicker()
    local text = Compat.TakeCommandText()
    if text ~= "" then
        showNotice(text)
    end
    return 0
end

--- `EndTextCommandThefeedPostMessagetext(txd, txn, flash, iconType, sender, subject)`: a
--- notice titled with the sender (the picture is not shown).
function Compat.EndTextCommandThefeedPostMessagetext(_txd, _txn, _flash, _icon, sender, subject)
    local text = Compat.TakeCommandText()
    local title = tostring(sender or "")
    if subject ~= nil and tostring(subject) ~= "" then
        title = title ~= "" and (title .. " - " .. tostring(subject)) or tostring(subject)
    end
    if text ~= "" or title ~= "" then
        showNotice({ title = title, description = text })
    end
    return 0
end

function Compat.EndTextCommandDisplayHelp()
    local text = Compat.TakeCommandText()
    if text ~= "" and type(ShowHelpText) == "function" then
        ShowHelpText(text)
    end
end

-- ============================================================================
-- Entity maths, motion and weapons (client)
-- ============================================================================
-- Ped handles are player server IDs (see GetPlayerPed). These natives answer from the
-- player's position, heading and weapon wheel; other entities give the usual "not found" values.

local function headingRad(entity)
    return math.rad(Compat.GetEntityHeading(entity))
end

--- `GetEntityForwardVector(entity)`: unit vector the ped faces (heading 0 = +Y).
function Compat.GetEntityForwardVector(entity)
    local h = headingRad(entity)
    return Compat.vector3(-math.sin(h), math.cos(h), 0.0)
end

--- `GetOffsetFromEntityInWorldCoords(entity, x, y, z)`: x to the ped's right, y ahead, z up.
function Compat.GetOffsetFromEntityInWorldCoords(entity, ox, oy, oz)
    local px, py, pz = Compat.GetEntityCoords(entity == Compat.LocalServerId() and -1 or entity)
    local h = headingRad(entity)
    local s, c = math.sin(h), math.cos(h)
    ox, oy, oz = tonumber(ox) or 0.0, tonumber(oy) or 0.0, tonumber(oz) or 0.0
    return Compat.vector3(px + ox * c - oy * s, py + ox * s + oy * c, pz + oz)
end

--- `GetEntityRotation(entity)`: peds stand upright, so pitch and roll are 0.
function Compat.GetEntityRotation(entity)
    return Compat.vector3(0.0, 0.0, Compat.GetEntityHeading(entity))
end

-- Velocity from position samples: one sample per player per game time, kept for 1 s. A jump
-- faster than any car (a teleport or respawn) restarts the measurement instead of reporting it.
local MOTION_WINDOW_MS = 1000
local MOTION_MAX_SPEED = 150.0
local motion = {}

local function now_ms()
    if type(GetGameTimer) == "function" then
        return tonumber(GetGameTimer()) or 0
    end
    return 0
end

--- One position sample at game time `t` (ms) into motion state `m` (nil to start); returns the
--- new state with its velocity `vx, vy, vz`. Pure, for tests.
function Compat.MotionStep(m, x, y, z, t)
    if m == nil then
        return { x = x, y = y, z = z, t = t, vx = 0.0, vy = 0.0, vz = 0.0 }
    end
    local dt = (t - m.t) / 1000.0
    if dt <= 0 then
        return m
    end
    local vx, vy, vz = (x - m.x) / dt, (y - m.y) / dt, (z - m.z) / dt
    if (t - m.t) > MOTION_WINDOW_MS or math.sqrt(vx * vx + vy * vy + vz * vz) > MOTION_MAX_SPEED then
        vx, vy, vz = 0.0, 0.0, 0.0
    end
    return { x = x, y = y, z = z, t = t, vx = vx, vy = vy, vz = vz }
end

function Compat.GetEntityVelocity(entity)
    local pid = math.tointeger(tonumber(entity))
    if pid == nil or pid == -1 then
        pid = Compat.LocalServerId()
    end
    if not Compat.DoesEntityExist(pid) then
        return Compat.vector3(0.0, 0.0, 0.0)
    end
    local x, y, z = Compat.GetEntityCoords(pid == Compat.LocalServerId() and -1 or pid)
    local m = Compat.MotionStep(motion[pid], x, y, z, now_ms())
    motion[pid] = m
    return Compat.vector3(m.vx, m.vy, m.vz)
end

-- Weapons: the game's own items are not GTA V weapons, so a legacy `WEAPON_*` name matches
-- any owned weapon of the same kind (WEAPON_PISTOL -> a pistol).
local LEGACY_WEAPON_GROUPS = {
    pistol = { "WEAPON_PISTOL", "WEAPON_PISTOL_MK2", "WEAPON_COMBATPISTOL", "WEAPON_APPISTOL",
        "WEAPON_HEAVYPISTOL", "WEAPON_SNSPISTOL", "WEAPON_VINTAGEPISTOL", "WEAPON_PISTOL50" },
    revolver = { "WEAPON_REVOLVER", "WEAPON_REVOLVER_MK2", "WEAPON_DOUBLEACTION" },
    smg = { "WEAPON_MICROSMG", "WEAPON_SMG", "WEAPON_SMG_MK2", "WEAPON_ASSAULTSMG", "WEAPON_COMBATPDW",
        "WEAPON_MINISMG", "WEAPON_MACHINEPISTOL" },
    rifle = { "WEAPON_ASSAULTRIFLE", "WEAPON_ASSAULTRIFLE_MK2", "WEAPON_CARBINERIFLE",
        "WEAPON_CARBINERIFLE_MK2", "WEAPON_ADVANCEDRIFLE", "WEAPON_SPECIALCARBINE", "WEAPON_BULLPUPRIFLE",
        "WEAPON_COMPACTRIFLE" },
    shotgun = { "WEAPON_PUMPSHOTGUN", "WEAPON_SAWNOFFSHOTGUN", "WEAPON_ASSAULTSHOTGUN",
        "WEAPON_BULLPUPSHOTGUN", "WEAPON_HEAVYSHOTGUN", "WEAPON_DBSHOTGUN" },
    sniper = { "WEAPON_SNIPERRIFLE", "WEAPON_HEAVYSNIPER", "WEAPON_MARKSMANRIFLE" },
    launcher = { "WEAPON_RPG", "WEAPON_GRENADELAUNCHER", "WEAPON_HOMINGLAUNCHER" },
    heavy = { "WEAPON_MINIGUN", "WEAPON_MG", "WEAPON_COMBATMG" },
    thrown = { "WEAPON_GRENADE", "WEAPON_MOLOTOV", "WEAPON_STICKYBOMB", "WEAPON_PIPEBOMB",
        "WEAPON_SMOKEGRENADE", "WEAPON_BZGAS" },
    stungun = { "WEAPON_STUNGUN" },
    melee = { "WEAPON_KNIFE", "WEAPON_BAT", "WEAPON_NIGHTSTICK", "WEAPON_CROWBAR", "WEAPON_HAMMER",
        "WEAPON_GOLFCLUB", "WEAPON_MACHETE", "WEAPON_SWITCHBLADE", "WEAPON_KNUCKLE", "WEAPON_FLASHLIGHT" },
}
local legacyWeaponGroup = {}
for group, names in pairs(LEGACY_WEAPON_GROUPS) do
    for i = 1, #names do
        legacyWeaponGroup[Compat.GetHashKey(names[i])] = group
    end
end
local WEAPON_UNARMED = Compat.GetHashKey("WEAPON_UNARMED")

local function weaponHash(value)
    if type(value) == "string" then
        return Compat.GetHashKey(value)
    end
    return math.tointeger(tonumber(value)) or 0
end

local function sameHash(a, b)
    return (a & 0xFFFFFFFF) == (b & 0xFFFFFFFF)
end

--- The owned item (a `GetOwnedWeapons` entry) that `hash` names: the game's own item hash, or a
--- legacy `WEAPON_*` name/hash matched by kind. Pure, for tests: `owned` is the wheel's list.
function Compat.FindOwnedWeapon(owned, hash)
    local h = weaponHash(hash)
    if h == 0 or type(owned) ~= "table" then
        return nil
    end
    for i = 1, #owned do
        local w = owned[i]
        if type(w) == "table" and sameHash(math.tointeger(w.hash) or 0, h) then
            return w
        end
    end
    local group = legacyWeaponGroup[h] or legacyWeaponGroup[h - 0x100000000] or legacyWeaponGroup[h + 0x100000000]
    if group then
        for i = 1, #owned do
            local w = owned[i]
            if type(w) == "table" and w.group == group then
                return w
            end
        end
    end
    return nil
end

--- `IsPedArmed` flags for a weapon group: 1 melee, 2 explosives, 4 other guns.
function Compat.WeaponGroupArmedFlags(group)
    if group == "melee" then
        return 1
    elseif group == "thrown" then
        return 2
    elseif group == nil or group == "unarmed" or group == "gadget" then
        return 0
    end
    return 4
end

local function ownedWeapons()
    if type(GetOwnedWeapons) == "function" then
        return GetOwnedWeapons() or {}
    end
    return {}
end

local function heldItem()
    if type(GetSelectedWeapon) ~= "function" then
        return 0, nil
    end
    local held = math.tointeger(tonumber(GetSelectedWeapon())) or 0
    if held == 0 then
        return 0, nil
    end
    local w = Compat.FindOwnedWeapon(ownedWeapons(), held)
    return held, w and w.group or nil
end

--- `GetSelectedPedWeapon(ped)`: the game's item hash in the local player's hands, or
--- `WEAPON_UNARMED` (also for other players, whose hands this client does not read).
function Compat.GetSelectedPedWeapon(ped)
    if not isLocalPed(ped) then
        return WEAPON_UNARMED
    end
    local held = heldItem()
    return held ~= 0 and held or WEAPON_UNARMED
end

--- `GetCurrentPedWeapon(ped)` -> armed, hash.
function Compat.GetCurrentPedWeapon(ped, _p2)
    local hash = Compat.GetSelectedPedWeapon(ped)
    return hash ~= WEAPON_UNARMED, hash
end

function Compat.IsPedArmed(ped, flags)
    if not isLocalPed(ped) then
        return false
    end
    local held, group = heldItem()
    if held == 0 then
        return false
    end
    return (Compat.WeaponGroupArmedFlags(group) & (math.tointeger(tonumber(flags)) or 7)) ~= 0
end

function Compat.HasPedGotWeapon(ped, hash, _p2)
    return isLocalPed(ped) and Compat.FindOwnedWeapon(ownedWeapons(), hash) ~= nil
end

--- `SetCurrentPedWeapon(ped, hash, equipNow)`: draws an owned weapon (legacy names match by
--- kind); `WEAPON_UNARMED` puts the hands away. Other players' peds are not ours to change.
function Compat.SetCurrentPedWeapon(ped, hash, _equipNow)
    if not isLocalPed(ped) or type(SelectWeapon) ~= "function" then
        return
    end
    local h = weaponHash(hash)
    if sameHash(h, WEAPON_UNARMED) then
        SelectWeapon(0)
        return
    end
    local w = Compat.FindOwnedWeapon(ownedWeapons(), h)
    if w then
        SelectWeapon(w.hash)
    end
end

-- The game clock as the server runs it (`GetWorldTime`); noon when the server does not control
-- the clock.
local function clockPart(index, fallback)
    if type(GetWorldTime) ~= "function" then
        return fallback
    end
    local parts = { GetWorldTime() }
    return math.tointeger(parts[index]) or fallback
end

--- `TriggerLatentEvent(name, bytesPerSecond, ...)`: a local event, triggered at once.
function Compat.TriggerLatentEvent(eventName, _bytesPerSecond, ...)
    if type(TriggerEvent) ~= "function" then
        return false
    end
    TriggerEvent(eventName, ...)
    return true
end

--- `SendNuiMessage(jsonString)`: the string form of `SendNUIMessage`.
function Compat.SendNuiMessage(message)
    if type(SendNUIMessage) ~= "function" or type(message) ~= "string" then
        return false
    end
    return SendNUIMessage(message)
end

-- Screen fades: a black box drawn over the whole screen, every frame while it shows.
local fade = { alpha = 0.0, from = 0.0, to = 0.0, start = 0, ms = 0, drawing = false }

local function fadeNow()
    return tonumber(Compat.GetGameTimer()) or 0
end

--- Fade alpha (0 clear .. 1 black) at time `now`.
function Compat.FadeAlphaAt(now)
    if fade.ms <= 0 then
        return fade.to
    end
    local t = math.min(math.max((now - fade.start) / fade.ms, 0.0), 1.0)
    return fade.from + (fade.to - fade.from) * t
end

local function startFade(target, duration)
    local now = fadeNow()
    fade.from = Compat.FadeAlphaAt(now)
    fade.to = target
    fade.start = now
    fade.ms = math.max(math.tointeger(tonumber(duration) or 0) or 0, 0)
    fade.alpha = fade.from
    if fade.drawing or type(DrawRect) ~= "function" then
        return
    end
    fade.drawing = true
    Compat.CreateThread(function()
        while true do
            fade.alpha = Compat.FadeAlphaAt(fadeNow())
            if fade.alpha <= 0.0 and fade.to <= 0.0 then
                break
            end
            DrawRect(0.5, 0.5, 1.0, 1.0, 0, 0, 0, math.floor(fade.alpha * 255 + 0.5))
            Compat.Wait(0)
        end
        fade.drawing = false
    end)
end

--- `DoScreenFadeOut(ms)` / `DoScreenFadeIn(ms)`.
function Compat.DoScreenFadeOut(duration)
    startFade(1.0, duration)
end

function Compat.DoScreenFadeIn(duration)
    startFade(0.0, duration)
end

function Compat.IsScreenFadedOut()
    return Compat.FadeAlphaAt(fadeNow()) >= 1.0
end

function Compat.IsScreenFadedIn()
    return Compat.FadeAlphaAt(fadeNow()) <= 0.0
end

function Compat.IsScreenFadingOut()
    local a = Compat.FadeAlphaAt(fadeNow())
    return fade.to >= 1.0 and a < 1.0
end

function Compat.IsScreenFadingIn()
    local a = Compat.FadeAlphaAt(fadeNow())
    return fade.to <= 0.0 and a > 0.0
end

-- Register non-destructive client global aliases for Compat.InstallGlobals()
Compat._registerSideInstaller(function(installIfMissing)
    local added = {}
    local fivemNatives = {
        { "PlayerPedId", Compat.PlayerPedId },
        { "PlayerId", Compat.PlayerId },
        { "GetPlayerServerId", Compat.GetPlayerServerId },
        { "GetPlayerFromServerId", Compat.GetPlayerFromServerId },
        { "GetActivePlayers", Compat.GetActivePlayers },
        { "NetworkIsPlayerActive", Compat.NetworkIsPlayerActive },
        { "GetPlayerName", Compat.GetPlayerNameClient },
        { "GetEntityCoords", Compat.GetEntityCoordsVec },
        { "GetEntityHeading", Compat.GetEntityHeading },
        { "GetEntityHealth", Compat.GetEntityHealth },
        { "GetPedArmour", Compat.GetPedArmour },
        { "SetPedArmour", Compat.SetPedArmour },
        { "AddArmourToPed", Compat.AddArmourToPed },
        { "IsEntityDead", Compat.IsEntityDead },
        { "IsPedDeadOrDying", Compat.IsPedDeadOrDying },
        { "IsPedFatallyInjured", Compat.IsPedDeadOrDying },
        { "IsPlayerDead", Compat.IsPlayerDead },
        { "GetEntityMaxHealth", function() return 200 end },
        { "GetGroundZFor_3dCoord", Compat.GetGroundZFor_3dCoord },
        { "IsPedInAnyVehicle", Compat.IsPedInAnyVehicle },
        { "IsPedSittingInAnyVehicle", Compat.IsPedInAnyVehicle },
        { "GetVehiclePedIsIn", Compat.GetVehiclePedIsIn },
        { "GetIsVehicleEngineRunning", Compat.GetIsVehicleEngineRunning },
        { "GetVehicleCurrentGear", Compat.GetVehicleCurrentGear },
        { "GetVehiclePedIsUsing", function(ped) return Compat.GetVehiclePedIsIn(ped, false) end },
        { "IsPedInVehicle", Compat.IsPedInVehicle },
        { "IsPedSittingInVehicle", Compat.IsPedInVehicle },
        { "GetPedInVehicleSeat", Compat.GetPedInVehicleSeat },
        { "IsVehicleSeatFree", Compat.IsVehicleSeatFree },
        { "GetVehicleNumberOfPassengers", Compat.GetVehicleNumberOfPassengers },
        { "GetClosestVehicle", Compat.GetClosestVehicle },
        { "IsAnyVehicleNearPoint", Compat.IsAnyVehicleNearPoint },
        { "IsVehicleModel", Compat.IsVehicleModel },
        { "GetEntityType", Compat.GetEntityType },
        { "GetEntitySpeed", Compat.GetEntitySpeed },
        { "GetEntityModel", Compat.GetEntityModel },
        { "IsEntityAVehicle", Compat.IsEntityAVehicle },
        { "GetVehicleNumberPlateText", Compat.GetVehicleNumberPlateText },
        { "SetVehicleNumberPlateText", Compat.UnsupportedStub("SetVehicleNumberPlateText", nil, "set plates from a server script (SetVehicleNumberPlateText there, or SpawnServerVehicle's plate option)") },
        { "IsEntityAPed", Compat.IsEntityAPed },
        { "NetworkGetNetworkIdFromEntity", Compat.NetworkGetNetworkIdFromEntity },
        { "NetworkGetEntityFromNetworkId", Compat.NetworkGetEntityFromNetworkId },
        { "NetworkDoesNetworkIdExist", Compat.NetworkDoesNetworkIdExist },
        { "NetworkDoesEntityExistWithNetworkId", Compat.NetworkDoesNetworkIdExist },
        { "VehToNet", Compat.VehToNet },
        { "NetToVeh", Compat.NetToVeh },
        { "GetGamePool", Compat.GetGamePool },
        { "IsPedAPlayer", Compat.IsEntityAPed },
        { "DoesEntityExist", Compat.DoesEntityExist },
        { "NetworkGetPlayerIndexFromPed", function(ped) return math.tointeger(tonumber(ped)) or -1 end },
        { "ExecuteCommand", Compat.ExecuteCommandClient },
        { "TriggerLatentServerEvent", Compat.TriggerLatentServerEvent },
        { "TriggerLatentEvent", Compat.TriggerLatentEvent },
        { "SendNuiMessage", Compat.SendNuiMessage },
        -- Client scripts only run once the player is in the session.
        { "NetworkIsSessionStarted", function() return true end },
        { "DoScreenFadeOut", Compat.DoScreenFadeOut },
        { "DoScreenFadeIn", Compat.DoScreenFadeIn },
        { "IsScreenFadedOut", Compat.IsScreenFadedOut },
        { "IsScreenFadedIn", Compat.IsScreenFadedIn },
        { "IsScreenFadingOut", Compat.IsScreenFadingOut },
        { "IsScreenFadingIn", Compat.IsScreenFadingIn },
        { "TaskPlayAnim", Compat.TaskPlayAnim },
        { "SetPlayerModel", Compat.SetPlayerModelClient },
        { "SetPedComponentVariation", Compat.SetPedComponentVariationClient },
        { "SetPedHeadOverlay", Compat.SetPedHeadOverlayClient },
        { "SetPedHairColor", Compat.SetPedHairColorClient },
        { "DrawMarker", Compat.DrawMarker },
        { "ClearPedTasks", Compat.ClearPedTasks },
        { "ClearPedTasksImmediately", Compat.ClearPedTasks },
        { "StopAnimTask", function(ped) return Compat.ClearPedTasks(ped) end },
        { "RequestAnimDict", streamedNoop },
        { "RemoveAnimDict", streamedNoop },
        { "HasAnimDictLoaded", streamedReady },
        { "DoesAnimDictExist", streamedReady },
        { "RequestModel", streamedNoop },
        { "SetModelAsNoLongerNeeded", streamedNoop },
        { "HasModelLoaded", streamedReady },
        { "IsModelInCdimage", streamedReady },
        { "IsModelValid", streamedReady },
        { "GetDisplayNameFromVehicleModel", Compat.GetDisplayNameFromVehicleModel },
        { "AddTextEntry", Compat.AddTextEntry },
        { "AddTextEntryByHash", Compat.AddTextEntryByHash },
        { "GetLabelText", Compat.GetLabelText },
        { "BeginTextCommandThefeedPost", beginTextCommand },
        { "SetNotificationTextEntry", beginTextCommand },
        { "BeginTextCommandDisplayHelp", beginTextCommand },
        { "AddTextComponentSubstringPlayerName", addTextComponent },
        { "AddTextComponentString", addTextComponent },
        { "AddTextComponentSubstringKeyboardDisplay", addTextComponent },
        { "AddTextComponentSubstringWebsite", addTextComponent },
        { "AddTextComponentInteger", addTextComponent },
        { "AddTextComponentFloat", function(value, decimals)
            addTextComponent(string.format("%." .. (math.tointeger(decimals) or 2) .. "f", tonumber(value) or 0))
        end },
        { "AddTextComponentSubstringTextLabel", function(label) addTextComponent(Compat.GetLabelText(label)) end },
        { "EndTextCommandThefeedPostTicker", Compat.EndTextCommandThefeedPostTicker },
        { "DrawNotification", Compat.EndTextCommandThefeedPostTicker },
        { "EndTextCommandThefeedPostMessagetext", Compat.EndTextCommandThefeedPostMessagetext },
        { "EndTextCommandDisplayHelp", Compat.EndTextCommandDisplayHelp },
        { "ThefeedSetNextPostBackgroundColor", function() end },
        { "ThefeedRemoveItem", function() end },
        { "GetEntityForwardVector", Compat.GetEntityForwardVector },
        { "GetOffsetFromEntityInWorldCoords", Compat.GetOffsetFromEntityInWorldCoords },
        { "GetEntityRotation", Compat.GetEntityRotation },
        { "GetEntityVelocity", Compat.GetEntityVelocity },
        { "IsPedOnFoot", function(ped) return Compat.IsEntityAPed(ped) and not Compat.IsPedInAnyVehicle(ped) end },
        { "GetSelectedPedWeapon", Compat.GetSelectedPedWeapon },
        { "GetCurrentPedWeapon", Compat.GetCurrentPedWeapon },
        { "IsPedArmed", Compat.IsPedArmed },
        { "HasPedGotWeapon", Compat.HasPedGotWeapon },
        { "SetCurrentPedWeapon", Compat.SetCurrentPedWeapon },
        { "PedToNet", playerNetId },
        { "NetToPed", playerNetId },
        { "NetworkHasControlOfEntity", Compat.HasControlOf },
        { "NetworkRequestControlOfEntity", Compat.HasControlOf },
        { "GetClockHours", function() return clockPart(1, 12) end },
        { "GetClockMinutes", function() return clockPart(2, 0) end },
        { "GetClockSeconds", function() return clockPart(3, 0) end },
        { "LoadResourceFile", Compat.UnsupportedStub("LoadResourceFile", nil, "ship data as Lua tables in shared scripts") },
    }
    for i = 1, #fivemNatives do
        if installIfMissing(fivemNatives[i][1], fivemNatives[i][2]) then
            added[#added + 1] = fivemNatives[i][1]
        end
    end
    if installIfMissing("LocalPlayer", { state = Compat.LocalPlayerState }) then
        added[#added + 1] = "LocalPlayer"
    end
    if installIfMissing("GetPlayerPed", Compat.GetPlayerPed) then
        added[#added + 1] = "GetPlayerPed"
    end
    if installIfMissing("IsEntityDead", Compat.IsEntityDead) then
        added[#added + 1] = "IsEntityDead"
    end
    if installIfMissing("IsPedDeadOrDying", Compat.IsPedDeadOrDying) then
        added[#added + 1] = "IsPedDeadOrDying"
    end
    if installIfMissing("IsPlayerDead", Compat.IsPlayerDead) then
        added[#added + 1] = "IsPlayerDead"
    end
    return added
end)

-- Mumble-style voice functions (pma-voice and the radio and phone scripts built on it), mapped
-- onto AmericasM voice. Proximity voice and channels need nothing: the server already routes
-- by distance and routing bucket. What scripts add on top is kept here:
--   * voice targets: players this player's voice reaches at any distance (radio, calls), sent
--     to the server as `__americasm:voice:targets`;
--   * volume overrides and submixes: players heard directly, at a gain, through the radio
--     filter when the submix has radio effects (`__americasm:voice:listen`);
--   * who is talking, from the client's `__americasm:voice:talking` and `cta:voice:txState`.
Compat.Mumble = {
    proximity = 12.0,
    channel = -1,
    activeTarget = 0,
    targets = {},
    sentTargets = "",
    flushQueued = false,
    talking = {},
    localTalking = false,
    overrides = {},
    submixOf = {},
    submixes = {},
    nextSubmix = 0,
}
local M = Compat.Mumble
local EVENT_VOICE_TARGETS = "__americasm:voice:targets"
local EVENT_VOICE_LISTEN = "__americasm:voice:listen"

local function serverIdOf(v)
    local n = math.tointeger(tonumber(v))
    if n and n > 0 then
        return n
    end
    return nil
end

--- The active voice target's players, sorted, as the server gets them.
function Compat.MumbleTargetList()
    local list = {}
    local players = M.targets[M.activeTarget]
    if players then
        for id in pairs(players) do
            list[#list + 1] = id
        end
    end
    table.sort(list)
    return list
end

local function flushTargets()
    M.flushQueued = false
    local list = Compat.MumbleTargetList()
    local key = table.concat(list, ",")
    if key == M.sentTargets then
        return
    end
    M.sentTargets = key
    if type(TriggerServerEvent) == "function" then
        TriggerServerEvent(EVENT_VOICE_TARGETS, list)
    end
end

-- Radio scripts clear and refill the list in one go: send once, after they finish.
local function targetsChanged(target)
    if target ~= M.activeTarget or M.flushQueued then
        return
    end
    M.flushQueued = true
    if type(Compat.SetTimeout) == "function" then
        Compat.SetTimeout(0, flushTargets)
    else
        flushTargets()
    end
end

local function targetPlayers(target)
    local t = math.tointeger(tonumber(target)) or 0
    M.targets[t] = M.targets[t] or {}
    return M.targets[t], t
end

function Compat.MumbleSetVoiceTarget(target)
    M.activeTarget = math.tointeger(tonumber(target)) or 0
    targetsChanged(M.activeTarget)
end

function Compat.MumbleGetVoiceTarget()
    return M.activeTarget
end

function Compat.MumbleAddVoiceTargetPlayerByServerId(target, serverId)
    local id = serverIdOf(serverId)
    if not id or id == Compat.LocalServerId() then
        return
    end
    local players, t = targetPlayers(target)
    if not players[id] then
        players[id] = true
        targetsChanged(t)
    end
end

function Compat.MumbleRemoveVoiceTargetPlayerByServerId(target, serverId)
    local players, t = targetPlayers(target)
    local id = serverIdOf(serverId)
    if id and players[id] then
        players[id] = nil
        targetsChanged(t)
    end
end

function Compat.MumbleClearVoiceTargetPlayers(target)
    local players, t = targetPlayers(target)
    if next(players) ~= nil then
        M.targets[t] = {}
        targetsChanged(t)
    end
end

function Compat.MumbleIsPlayerTalking(player)
    local id = serverIdOf(player)
    if id ~= nil and M.talkOverride ~= nil and M.talkOverride[id] then
        return true
    end
    if id == nil or id == Compat.LocalServerId() then
        return M.localTalking
    end
    return M.talking[id] == true
end

--- `SetPlayerTalkingOverride(player, state)`: while on, the player reads as talking
--- (`NetworkIsPlayerTalking`, `MumbleIsPlayerTalking`) whether they speak or not.
function Compat.SetPlayerTalkingOverride(player, state)
    local id = serverIdOf(player)
    if id == nil then
        return
    end
    M.talkOverride = M.talkOverride or {}
    M.talkOverride[id] = (state == true or state == 1) or nil
end

--- `MumbleClearVoiceChannel()`: back to no channel of our own.
function Compat.MumbleClearVoiceChannel()
    M.channel = -1
end

--- `MumbleDoesChannelExist(channel)`: channels are our own (once set) and every known player's
--- server id, as `MumbleGetVoiceChannelFromServerId` reports them.
function Compat.MumbleDoesChannelExist(channel)
    local c = math.tointeger(tonumber(channel))
    if c == nil or c < 0 then
        return false
    end
    if c == M.channel then
        return true
    end
    return Compat.GetPlayerFromServerId(c) ~= -1
end

-- What a player hears for one speaker: their override volume, and the radio filter when the
-- submix they set has radio effects.
local function sendListen(id)
    local volume = M.overrides[id]
    if type(TriggerEvent) ~= "function" then
        return
    end
    if volume == nil then
        TriggerEvent(EVENT_VOICE_LISTEN, id, -1.0, false)
        return
    end
    local submix = M.submixes[M.submixOf[id] or -1]
    TriggerEvent(EVENT_VOICE_LISTEN, id, volume + 0.0, submix ~= nil and submix.radio == true)
end

function Compat.MumbleSetVolumeOverrideByServerId(serverId, volume)
    local id = serverIdOf(serverId)
    if not id then
        return
    end
    local v = tonumber(volume)
    M.overrides[id] = (v ~= nil and v >= 0) and v or nil
    sendListen(id)
end

function Compat.MumbleSetSubmixForServerId(serverId, submixId)
    local id = serverIdOf(serverId)
    if not id then
        return
    end
    local s = math.tointeger(tonumber(submixId))
    M.submixOf[id] = (s ~= nil and s >= 0) and s or nil
    if M.overrides[id] ~= nil then
        sendListen(id)
    end
end

function Compat.CreateAudioSubmix(_name)
    local id = M.nextSubmix
    M.nextSubmix = id + 1
    M.submixes[id] = { radio = false }
    return id
end

function Compat.SetAudioSubmixEffectRadioFx(submixId, _slot)
    local s = M.submixes[math.tointeger(tonumber(submixId)) or -1]
    if s then
        s.radio = true
    end
end

--- Proximity in metres maps to the nearest voice range (whisper, normal, shout).
function Compat.MumbleSetTalkerProximity(distance)
    local d = tonumber(distance)
    if not d or d <= 0 then
        return
    end
    M.proximity = d + 0.0
    local range = d <= 5.0 and "whisper" or (d <= 20.0 and "normal" or "shout")
    if exports ~= nil then
        pcall(function()
            return exports["americasm-voice-ui"]:RequestVoiceRange(range)
        end)
    end
end

function Compat.MumbleGetTalkerProximity()
    return M.proximity
end

function Compat.MumbleSetVoiceChannel(channel)
    M.channel = math.tointeger(tonumber(channel)) or -1
end

--- Everyone is reachable: our own channel once set, otherwise a known player's id.
function Compat.MumbleGetVoiceChannelFromServerId(serverId)
    local id = serverIdOf(serverId)
    if not id then
        return -1
    end
    if id == Compat.LocalServerId() then
        return M.channel
    end
    return Compat.GetPlayerFromServerId(id) ~= -1 and id or -1
end

if type(AddEventHandler) == "function" then
    AddEventHandler("__americasm:voice:talking", function(list)
        local now = {}
        if type(list) == "table" then
            for _, id in ipairs(list) do
                local n = serverIdOf(id)
                if n then
                    now[n] = true
                end
            end
        end
        M.talking = now
    end)
    AddEventHandler("cta:voice:txState", function(on)
        M.localTalking = on == true
    end)
end

-- Voice is always connected here. Scripts wait for `mumbleConnected` before they set up, so the
-- compat resource itself sends it once resources have started (debounced: one after a burst).
if type(GetCurrentResourceName) == "function" and type(AddEventHandler) == "function"
    and GetCurrentResourceName() == "americasm-compat-fivem" then
    local generation = 0
    AddEventHandler("onClientResourceStart", function(res)
        if res == "americasm-compat-fivem" then
            return
        end
        generation = generation + 1
        local mine = generation
        Compat.SetTimeout(1000, function()
            if mine == generation and type(TriggerEvent) == "function" then
                TriggerEvent("mumbleConnected", "", false)
            end
        end)
    end)
end

local function noop() end

Compat._registerSideInstaller(function(installIfMissing)
    local added = {}
    local fns = {
        { "MumbleIsConnected", function() return true end },
        { "MumbleSetServerAddress", noop },
        { "MumbleSetAudioInputIntent", noop },
        { "MumbleSetAudioOutputIntent", noop },
        { "MumbleSetAudioInputDistance", Compat.MumbleSetTalkerProximity },
        { "MumbleSetAudioOutputDistance", noop },
        { "MumbleSetTalkerProximity", Compat.MumbleSetTalkerProximity },
        { "MumbleGetTalkerProximity", Compat.MumbleGetTalkerProximity },
        { "MumbleSetVoiceChannel", Compat.MumbleSetVoiceChannel },
        { "MumbleClearVoiceChannel", Compat.MumbleClearVoiceChannel },
        { "MumbleDoesChannelExist", Compat.MumbleDoesChannelExist },
        { "SetPlayerTalkingOverride", Compat.SetPlayerTalkingOverride },
        { "MumbleGetVoiceChannelFromServerId", Compat.MumbleGetVoiceChannelFromServerId },
        { "MumbleAddVoiceChannelListen", noop },
        { "MumbleRemoveVoiceChannelListen", noop },
        { "MumbleAddVoiceTargetChannel", noop },
        { "MumbleRemoveVoiceTargetChannel", noop },
        { "MumbleClearVoiceTargetChannels", noop },
        { "MumbleSetVoiceTarget", Compat.MumbleSetVoiceTarget },
        { "MumbleGetVoiceTarget", Compat.MumbleGetVoiceTarget },
        { "MumbleClearVoiceTarget", Compat.MumbleClearVoiceTargetPlayers },
        { "MumbleClearVoiceTargetPlayers", Compat.MumbleClearVoiceTargetPlayers },
        { "MumbleAddVoiceTargetPlayerByServerId", Compat.MumbleAddVoiceTargetPlayerByServerId },
        { "MumbleAddVoiceTargetPlayer", Compat.MumbleAddVoiceTargetPlayerByServerId },
        { "MumbleRemoveVoiceTargetPlayerByServerId", Compat.MumbleRemoveVoiceTargetPlayerByServerId },
        { "MumbleRemoveVoiceTargetPlayer", Compat.MumbleRemoveVoiceTargetPlayerByServerId },
        -- 1 while talking and false otherwise, so both `== 1` and plain truth tests work.
        { "MumbleIsPlayerTalking", function(p) return Compat.MumbleIsPlayerTalking(p) and 1 or false end },
        { "NetworkIsPlayerTalking", Compat.MumbleIsPlayerTalking },
        { "MumbleSetVolumeOverrideByServerId", Compat.MumbleSetVolumeOverrideByServerId },
        { "MumbleSetVolumeOverride", Compat.MumbleSetVolumeOverrideByServerId },
        { "MumbleSetSubmixForServerId", Compat.MumbleSetSubmixForServerId },
        { "CreateAudioSubmix", Compat.CreateAudioSubmix },
        { "SetAudioSubmixEffectRadioFx", Compat.SetAudioSubmixEffectRadioFx },
        { "SetAudioSubmixEffectParamInt", noop },
        { "SetAudioSubmixEffectParamFloat", noop },
        { "SetAudioSubmixOutputVolumes", noop },
        { "AddAudioSubmixOutput", noop },
        { "GetRenderingCam", function() return -1 end },
        { "NetworkIsInSpectatorMode", function() return false end },
    }
    for i = 1, #fns do
        if installIfMissing(fns[i][1], fns[i][2]) then
            added[#added + 1] = fns[i][1]
        end
    end
    return added
end)

-- Named game natives (client/natives_named.lua): each entry (name, hash, codes) becomes a
-- FiveM-style global that calls the native by hash. Registered after the hand-written shims
-- above, so those keep their names; a name a script or AmericasM already defines is kept too.
--
-- Arguments follow FiveM: a vector parameter takes a vector or three numbers, a hash parameter
-- takes a name or a number, and out-parameters are left out of the call and returned after the
-- result. Entity parameters take a handle a native returned; the compat ped and vehicle numbers
-- (PlayerPedId(), GetVehiclePedIsIn()) work for the local player and the car they are in, and
-- any other number is passed as no entity. A native that returns no entity gives 0.
local PLAYER_PED_ID = 0x6471F11FF69D8A77
local GET_VEHICLE_PED_IS_USING = 0xE5D157829F6B52FE
local NO_ENTITY = 0

local function nativeHandle(hash, ...)
    local h = InvokeNativeHandle(hash, ...)
    if type(h) == "table" and h[1] == 0 and h[2] == 0 then
        return NO_ENTITY
    end
    return h
end

local function toEntity(value)
    if type(value) == "table" then
        return value
    end
    local n = math.tointeger(tonumber(value))
    if not n or n <= 0 then
        return nil
    end
    local h
    if n == Compat.LocalServerId() then
        h = nativeHandle(PLAYER_PED_ID)
    elseif n > Compat.VEHICLE_HANDLE_BASE then
        -- Any synced car the client shows (parked, other players', ours).
        if type(GetVehicleNativeHandle) == "function" then
            h = GetVehicleNativeHandle(n - Compat.VEHICLE_HANDLE_BASE)
        end
        if h == nil and n == Compat.GetVehiclePedIsIn(Compat.LocalServerId(), false) then
            local ped = nativeHandle(PLAYER_PED_ID)
            if ped ~= NO_ENTITY then
                h = nativeHandle(GET_VEHICLE_PED_IS_USING, ped, false)
            end
        end
    elseif n <= 0xFFFF and type(GetPlayerPedNativeHandle) == "function" then
        -- Another player's character.
        h = GetPlayerPedNativeHandle(n)
    end
    -- Always a handle table: an entity parameter takes two argument slots.
    return type(h) == "table" and h or nil
end

local function zeroHandle()
    return { __americasm_native_handle = true, 0, 0 }
end

local function asVector(t)
    if type(t) ~= "table" then
        return t
    end
    if type(Compat.vector3) == "function" then
        return Compat.vector3(t.x or 0.0, t.y or 0.0, t.z or 0.0)
    end
    return t
end

local outMakers = {
    I = "PointerValueInt", F = "PointerValueFloat", B = "PointerValueInt", V = "PointerValueVector",
    -- An entity passed by pointer: the native may change it (a delete clears it).
    E = "PointerValueHandle",
}
local invokers = {
    ["0"] = "InvokeNative", i = "InvokeNative", f = "InvokeNativeFloat", b = "InvokeNativeBool",
    v = "InvokeNativeVector", s = "InvokeNativeString", e = "InvokeNativeHandle",
}

local function parseCodes(params)
    local codes, outs = {}, {}
    for i = 1, #params do
        local c = params:sub(i, i)
        codes[i] = c
        if outMakers[c] then
            outs[#outs + 1] = c
        end
    end
    return { codes, outs }
end

-- Calls one native: `spec` is parseCodes() of its parameter codes, `ret` its return code.
local function callNamedNative(hash, ret, spec, ...)
    local codes, outs = spec[1], spec[2]
    local invokerName = invokers[ret]
    local given = table.pack(...)
    local args = {}
    local g = 1
    for i = 1, #codes do
        local c = codes[i]
        local maker = outMakers[c]
        if c == "E" then
            args[i] = _G[maker](toEntity(given[g]) or zeroHandle())
            g = g + 1
        elseif maker then
            args[i] = _G[maker]()
        elseif c == "v" then
            local first = given[g]
            if type(first) == "table" then
                args[i] = first
                g = g + 1
            else
                args[i] = { x = tonumber(first) or 0.0, y = tonumber(given[g + 1]) or 0.0, z = tonumber(given[g + 2]) or 0.0 }
                g = g + 3
            end
        else
            local v = given[g]
            g = g + 1
            if c == "f" then
                v = (tonumber(v) or 0) + 0.0
            elseif c == "i" then
                if type(v) == "boolean" then
                    v = v and 1 or 0
                elseif v ~= nil then
                    local n = tonumber(v) or 0
                    v = math.tointeger(n) or math.floor(n)
                end
            elseif c == "h" then
                if type(v) == "string" then
                    v = Compat.GetHashKey(v)
                elseif v ~= nil then
                    local n = tonumber(v) or 0
                    v = math.tointeger(n) or math.floor(n)
                end
            elseif c == "b" then
                if v ~= nil and type(v) ~= "boolean" then
                    v = (tonumber(v) or 0) ~= 0
                end
            elseif c == "e" then
                v = toEntity(v) or zeroHandle()
            elseif c == "s" and v ~= nil then
                v = tostring(v)
            end
            args[i] = v
        end
    end
    local res = table.pack(_G[invokerName](hash, table.unpack(args, 1, #codes)))
    local first = res[1]
    if ret == "e" then
        if type(first) == "table" and first[1] == 0 and first[2] == 0 then
            first = NO_ENTITY
        end
    elseif ret == "v" then
        first = asVector(first)
    end
    for i = 1, #outs do
        local o = res[i + 1]
        if outs[i] == "B" then
            o = o ~= nil and o ~= 0
        elseif outs[i] == "E" then
            if type(o) == "table" and o[1] == 0 and o[2] == 0 then
                o = NO_ENTITY
            end
        elseif outs[i] == "V" then
            o = asVector(o)
        end
        res[i + 1] = o
    end
    if ret == "0" then
        return table.unpack(res, 2, #outs + 1)
    end
    return first, table.unpack(res, 2, #outs + 1)
end

--- Builds the Lua function for one native from its hash, return code and parameter codes (see
--- tools/gen_named_natives.py).
function Compat.MakeNamedNative(hash, ret, params)
    local spec = parseCodes(params or "")
    return function(...)
        return callNamedNative(hash, ret, spec, ...)
    end
end

-- Returns no names: the count goes to Compat.NamedNativesInstalled instead of a list of 2,000.
Compat.NamedNativesInstalled = 0
Compat._registerSideInstaller(function(installIfMissing)
    if type(InvokeNative) ~= "function" then
        return {}
    end
    -- The game has no direct relative-camera setters: cut to the asked angle, keeping the other.
    -- The game works in radians (the cut and both getters, checked in game); scripts use degrees.
    local cut = Compat.MakeNamedNative(0x19A22EB794602C16, "0", "ff")
    local camHeading = Compat.MakeNamedNative(0xFB7667553B540AC9, "f", "")
    local camPitch = Compat.MakeNamedNative(0x57FC07D866552144, "f", "")
    local function radians(deg)
        return math.rad(tonumber(deg) or 0.0)
    end
    local camShims = {
        SetGameplayCamRelativeHeading = function(heading)
            cut(radians(heading), camPitch() or 0.0)
        end,
        SetGameplayCamRelativePitch = function(pitch, _scale)
            cut(camHeading() or 0.0, radians(pitch))
        end,
        GetGameplayCamRelativeHeading = function()
            return math.deg(camHeading() or 0.0)
        end,
        GetGameplayCamRelativePitch = function()
            return math.deg(camPitch() or 0.0)
        end,
    }
    -- Script cameras: FiveM's CreateCam/CreateCamWithParams are the game's CreateCamera and
    -- CreateCameraWithParams; the camera name is hashed (DEFAULT_SCRIPTED_CAMERA is 0x19286A9 in
    -- both games). The script camera guard keeps each camera to the resource that made it.
    local createCamera = Compat.MakeNamedNative(0x15B993B9A8320786, "i", "hb")
    local createCameraWithParams = Compat.MakeNamedNative(0xD81D29F467466460, "i", "hvvfbi")
    camShims.CreateCam = function(camName, active)
        return createCamera(camName, active)
    end
    camShims.CreateCamWithParams = function(camName, x, y, z, rx, ry, rz, fov, active, rotOrder)
        return createCameraWithParams(camName, x, y, z, rx, ry, rz, fov, active, rotOrder or 2)
    end
    -- Scenario names go through the hash forms the game has.
    local isPedUsingScenarioHash = Compat.MakeNamedNative(0xA837DD93CB2953EE, "b", "eh")
    local setScenarioGroupEnabledHash = Compat.MakeNamedNative(0x9154773266DA1224, "0", "hb")
    camShims.IsPedUsingScenario = function(ped, scenario)
        return isPedUsingScenarioHash(ped, scenario) == true
    end
    camShims.SetScenarioGroupEnabled = function(group, enabled)
        setScenarioGroupEnabledHash(group, enabled)
    end
    -- Fuel is a percent (0..100) for scripts; the game keeps a level per tank and works in fractions.
    local petrol = Compat.MakeNamedNative(0x9D3825FF88C2ACF0, "0", "eFF")
    local setPetrol = Compat.MakeNamedNative(0x27AF2B2CB362AC7B, "0", "ef")
    local setMinPetrol = Compat.MakeNamedNative(0x6B5AE56CDDA2D72A, "0", "ef")
    local function fraction(percent)
        local f = (tonumber(percent) or 0.0) / 100.0
        if f ~= f or f < 0.0 then
            return 0.0
        end
        return math.min(f, 1.0)
    end
    camShims.GetVehicleFuelLevel = function(vehicle)
        local cap, level = petrol(vehicle)
        cap, level = tonumber(cap) or 0.0, tonumber(level) or 0.0
        if cap <= 0.0 then
            return 0.0
        end
        return math.max(0.0, math.min(100.0, level / cap * 100.0))
    end
    -- One shared tank per car: the level lives in the car's `entity:custom:fuel` entity state bag (percent).
    -- Scripts that set it, and the driver as the game burns fuel, write it; every client applies it.
    local lastShared, pendingFuel = {}, {}
    local function shareFuel(net, pct)
        lastShared[net] = pct
        if type(SetStateBag) == "function" then
            SetStateBag("entity:" .. tostring(net), "entity:custom:fuel", pct, true)
        end
    end
    camShims.SetVehicleFuelLevel = function(vehicle, level)
        setPetrol(vehicle, fraction(level))
        local net = Compat.VehicleNetId(vehicle)
        if net and Compat.HasControlOf(vehicle) then -- the server drops writers that don't own the car
            shareFuel(net, fraction(level) * 100.0)
        end
    end
    local function applyFuel(net, pct)
        local veh = Compat.NetToVeh(net)
        if veh == 0 then
            return false
        end
        if Compat.FuelShareDue(camShims.GetVehicleFuelLevel(veh), pct) then
            setPetrol(veh, fraction(pct))
        end
        lastShared[net] = pct
        return true
    end
    if type(AddStateBagChangeHandler) == "function" then
        AddStateBagChangeHandler("entity:custom:fuel", nil, function(bag, _key, val)
            local net = math.tointeger(tonumber(tostring(bag):match("^entity:(%d+)$")))
            if net and type(val) == "number" and not applyFuel(net, val) then
                pendingFuel[net] = val -- the car is not on this client yet
            end
        end)
    end
    if type(Compat.CreateThread) == "function" and type(Compat.Wait) == "function" then
        Compat.CreateThread(function()
            while true do
                Compat.Wait(1000)
                for net, pct in pairs(pendingFuel) do
                    if applyFuel(net, pct) then
                        pendingFuel[net] = nil
                    end
                end
                local veh = Compat.GetVehiclePedIsIn(Compat.PlayerPedId(), false)
                local net = veh and veh ~= 0 and Compat.VehicleNetId(veh)
                if net and Compat.HasControlOf(veh) then
                    local pct = camShims.GetVehicleFuelLevel(veh)
                    if lastShared[net] == nil or Compat.FuelShareDue(lastShared[net], pct) then
                        shareFuel(net, pct)
                    end
                end
            end
        end)
    end
    -- Keeps the tank from going below this percent: 100 is infinite fuel, 0 turns it off.
    camShims.SetVehicleMinFuelLevel = function(vehicle, level)
        setMinPetrol(vehicle, fraction(level))
    end
    local count = 0
    local list = Compat._namedNatives or {}
    -- Each global is a small closure over its index; codes are parsed on first call.
    local specs = {}
    for i = 1, #list - 3, 4 do
        local name = list[i]
        if _G[name] == nil and camShims[name] == nil then
            local fn = function(...)
                local spec = specs[i]
                if spec == nil then
                    local params = list[i + 3]
                    spec = parseCodes(params == "-" and "" or params)
                    specs[i] = spec
                end
                return callNamedNative(list[i + 1], list[i + 2], spec, ...)
            end
            if installIfMissing(name, fn) then
                count = count + 1
            end
        end
    end
    for name, fn in pairs(camShims) do
        if installIfMissing(name, fn) then
            count = count + 1
        end
    end
    Compat.NamedNativesInstalled = Compat.NamedNativesInstalled + count
    return {}
end)

-- Cross-resource exports
if type(exports) == "function" or type(exports) == "table" then
    exports("GetPlayerPed", Compat.GetPlayerPed)
    exports("IsEntityDead", Compat.IsEntityDead)
    exports("IsPedDeadOrDying", Compat.IsPedDeadOrDying)
    exports("IsPlayerDead", Compat.IsPlayerDead)
    exports("DrawMarker", Compat.DrawMarker)
    exports("DrawnMarkerCount", Compat.DrawnMarkerCount)
    exports("GetVehicleNumberPlateText", Compat.GetVehicleNumberPlateText)
    exports("FuelShareDue", Compat.FuelShareDue)
    exports("FindOwnedWeapon", Compat.FindOwnedWeapon)
    exports("WeaponGroupArmedFlags", Compat.WeaponGroupArmedFlags)
    exports("MotionStep", Compat.MotionStep)
    exports("GetEntityVelocity", Compat.GetEntityVelocity)
    exports("GetOffsetFromEntityInWorldCoords", Compat.GetOffsetFromEntityInWorldCoords)
    exports("GetEntityForwardVector", Compat.GetEntityForwardVector)
    exports("GetVehiclePedIsIn", Compat.GetVehiclePedIsIn)
    exports("GetPedInVehicleSeat", Compat.GetPedInVehicleSeat)
    exports("GetVehicleNumberOfPassengers", Compat.GetVehicleNumberOfPassengers)
    exports("GetClosestVehicle", Compat.GetClosestVehicle)
    exports("IsAnyVehicleNearPoint", Compat.IsAnyVehicleNearPoint)
    exports("IsVehicleModel", Compat.IsVehicleModel)
    exports("GetEntityType", Compat.GetEntityType)
    exports("GetGamePool", Compat.GetGamePool)
    exports("HasControlOf", Compat.HasControlOf)
    exports("SafeExport", Compat.SafeExport)
    exports("SelfTest", Compat.SelfTest)
end
