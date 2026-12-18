-- Server-authoritative vehicle spawning, lock/unlock, seat management & despawn cleanup (/dv).

local vehiclesById = {}      -- [netId] = { id, owner, model, label, maxSeats, locked, seats = { [seatIdx] = playerId }, pos = {x,y,z} }
local playerOwnedVehicle = {} -- [playerId] = netId
local ownerIdentities = {} -- [netId] = private identifier, never part of exported vehicle records
local committed = {} -- Last published server seats, keyed by player
local requests = {}  -- At most one outstanding intent per player
local lastRevision
local REQUEST_MS = 5000
local VEHICLE_SEAT_RADIUS = 15.0

local function isFiniteInRange(n, lo, hi)
    return type(n) == "number" and n == n and n >= lo and n <= hi
end

local function parseFiniteInt(raw, lo, hi)
    local n = tonumber(raw)
    if not isFiniteInRange(n, lo, hi) or math.floor(n) ~= n then
        return nil
    end
    return math.floor(n)
end

local function parsePlayerId(raw)
    return parseFiniteInt(raw, 1, 65535)
end

-- Vehicle actors and these UI events must have the same audience.
local function tellVehicleWorld(veh, name, ...)
    local players = GetPlayers()
    local all = true
    for i, raw in ipairs(players) do
        local pid = parsePlayerId(raw)
        if pid and GetPlayerRoutingBucket(pid) == veh.bucket then
            players[i] = pid
        else
            players[i] = false
            all = false
        end
    end
    -- The host snapshots all connected clients before dispatch. Encode
    -- the payload once when everyone is in the same world.
    if all and #players > 0 then
        TriggerClientEvent(name, -1, ...)
    else
        for _, pid in ipairs(players) do
            if pid then
                TriggerClientEvent(name, pid, ...)
            end
        end
    end
end

local function isNearVehicle(pid, veh)
    if veh == nil or veh.pos == nil or GetPlayerRoutingBucket(pid) ~= veh.bucket then
        return false
    end
    local px, py, pz = GetPlayerCoords(pid)
    if not isFiniteInRange(px, -1e6, 1e6) or not isFiniteInRange(py, -1e6, 1e6) or not isFiniteInRange(pz, -1e6, 1e6) then
        return false
    end
    local dx = px - veh.pos.x
    local dy = py - veh.pos.y
    local dz = pz - veh.pos.z
    local dist = math.sqrt(dx * dx + dy * dy + dz * dz)
    return isFiniteInRange(dist, 0.0, VEHICLE_SEAT_RADIUS)
end

local function countActiveVehicles()
    local n = 0
    for _ in pairs(vehiclesById) do
        n = n + 1
    end
    return n
end

-- Never substitute the spawn point for a missing server actor. The
-- personal record may exist briefly while the spawn is still queued.
local function refresh(veh)
    local live = GetSpawnedVehicleState(veh.id)
    veh.pos = live and live.pos
    veh.seats = {}
    if live then
        veh.seenLive = true
        veh.bucket = live.bucket
        for seat, pid in pairs(live.seats) do
            if GetPlayerRoutingBucket(pid) == live.bucket then veh.seats[seat] = pid end
        end
    end
    return live
end

local function isLocked(veh)
    local locked = GetStateBag("entity:" .. veh.id, "veh:locked")
    if type(locked) == "boolean" then return locked end
    return veh.locked
end

-- A host without identifiers still supports session-local management. Only
-- a nonempty identity or a confirmed seat can bypass a lock for entry.
local function canManage(pid, veh)
    return veh and veh.owner == pid and ownerIdentities[veh.id] == GetPlayerIdentifier(pid)
end

local function personalVehicle(playerId)
    local pid = parsePlayerId(playerId)
    local veh = vehiclesById[playerOwnedVehicle[pid]]
    if not canManage(pid, veh) then return nil end
    refresh(veh)
    veh.locked = isLocked(veh)
    return veh
end

local function publishSeats()
    if not next(vehiclesById) and not next(committed) then return end
    local revision = GetVehicleSeatRevision()
    if lastRevision == revision then return end
    local current = {}
    for id, veh in pairs(vehiclesById) do
        refresh(veh)
        for seat, pid in pairs(veh.seats) do
            current[pid] = { netId = id, seat = seat }
            local old = committed[pid]
            if not old or old.netId ~= id or old.seat ~= seat then
                SetStateBag("player:" .. tostring(pid), "vehicle:seat", seat, true)
                tellVehicleWorld(veh, "cta:vehicles:seatChanged", id, pid, seat)
            end
        end
    end
    for pid, old in pairs(committed) do
        if not current[pid] then
            SetStateBag("player:" .. tostring(pid), "vehicle:seat", -1, true)
            local veh = vehiclesById[old.netId]
            if veh then
                tellVehicleWorld(veh, "cta:vehicles:seatChanged", old.netId, pid, -1)
            else
                TriggerClientEvent("cta:vehicles:seatChanged", pid, old.netId, pid, -1)
            end
        end
    end
    committed = current
    lastRevision = revision
end

local function cancelRequest(pid, reason)
    requests[pid] = nil
    TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[DENIED] " .. reason)
end

local function canRequest(pid, veh)
    local live = veh and refresh(veh)
    if not live then return "vehicle not found" end
    local owner = ownerIdentities[veh.id]
    if isLocked(veh) and not (owner and owner == GetPlayerIdentifier(pid)) then
        local seated = false
        for _, occupant in pairs(veh.seats) do
            if occupant == pid then seated = true break end
        end
        if not seated then return "vehicle is locked" end
    end
    if (GetPlayerHealth(pid) or 1) <= 0 then return "player is down" end
    if not isNearVehicle(pid, veh) then return "too far from vehicle (must be within 15m)" end
    return nil, live.seats
end

local despawnVehicle

local function pruneRemovedVehicles()
    local gone = {}
    for id, veh in pairs(vehiclesById) do
        if veh.seenLive and not refresh(veh) then
            gone[#gone + 1] = id
        end
    end
    for i = 1, #gone do
        despawnVehicle(gone[i], "server_removed", true)
    end
end

local PRUNE_FALLBACK_MS = 1000
local pruneAccumMs = 0
local lastPruneRevision

OnTick(function(dt)
    local hasVehicles = next(vehiclesById) ~= nil
    local hasCommitted = next(committed) ~= nil
    if hasVehicles or hasCommitted then
        local revision = GetVehicleSeatRevision()
        local revChanged = (revision ~= lastPruneRevision)
        if hasVehicles then
            if revChanged or next(requests) ~= nil then
                pruneAccumMs = 0
                lastPruneRevision = revision
                pruneRemovedVehicles()
            else
                local stepMs = (type(dt) == "number" and dt == dt and dt > 0) and dt or 0
                pruneAccumMs = pruneAccumMs + stepMs
                if pruneAccumMs >= PRUNE_FALLBACK_MS then
                    pruneAccumMs = 0
                    pruneRemovedVehicles()
                end
            end
        else
            pruneAccumMs = 0
            lastPruneRevision = revision
        end
        publishSeats()
    else
        pruneAccumMs = 0
    end
    for pid, pending in pairs(requests) do
        local veh = vehiclesById[pending.netId]
        local reason, seats = canRequest(pid, veh)
        pending.remaining = pending.remaining - dt
        if veh and veh.seats[pending.seat] == pid then
            requests[pid] = nil
        elseif reason or veh.bucket ~= pending.bucket or seats[pending.seat] then
            cancelRequest(pid, reason or "seat no longer available")
        elseif pending.remaining <= 0 then
            cancelRequest(pid, "seat request expired")
        end
    end
end)

despawnVehicle = function(netId, reason, alreadyGone)
    local veh = vehiclesById[netId]
    if not veh then
        return false
    end

    if not alreadyGone then
        refresh(veh)
    end
    for pid, pending in pairs(requests) do
        if pending.netId == netId then cancelRequest(pid, "vehicle removed") end
    end
    for pid, seat in pairs(committed) do
        if seat.netId == netId then
            committed[pid] = nil
            SetStateBag("player:" .. tostring(pid), "vehicle:seat", -1, true)
        end
    end
    for seatIdx, occupantId in pairs(veh.seats) do
        TriggerClientEvent("cta:vehicles:ejected", occupantId, netId, seatIdx, tostring(reason or "despawn"))
    end

    if playerOwnedVehicle[veh.owner] == netId then
        playerOwnedVehicle[veh.owner] = nil
        SetStateBag("player:" .. tostring(veh.owner), "vehicle:active_id", 0, true)
    end

    local entityBag = "entity:" .. tostring(netId)
    SetStateBag(entityBag, "vehicle:owner", nil, true)
    SetStateBag(entityBag, "vehicle:locked", nil, true)
    SetStateBag(entityBag, "vehicle:model", nil, true)

    if not alreadyGone and veh.serverEntityNetId and veh.serverEntityNetId > 0 and type(DeleteServerVehicle) == "function" then
        pcall(DeleteServerVehicle, veh.serverEntityNetId)
    end

    vehiclesById[netId] = nil
    ownerIdentities[netId] = nil
    GlobalState.active_vehicles = countActiveVehicles()
    tellVehicleWorld(veh, "cta:vehicles:despawned", netId, tostring(reason or "despawn"))
    return true
end

local function spawnVehicleForPlayer(playerId, modelName)
    local pid = math.floor(tonumber(playerId) or 0)
    if pid <= 0 then
        return nil, "invalid player"
    end
    local spec = LookupVehicleModel(modelName)
    if not spec then
        return nil, "unknown vehicle model (try: cheetah, sultan, buffalo, granger, comet, sanchez)"
    end

    local prevId = playerOwnedVehicle[pid]
    if prevId and not canManage(pid, vehiclesById[prevId]) then
        return nil, "Vehicle spawn failed. Previous vehicle belongs to another session."
    end
    local ownerIdentity = GetPlayerIdentifier(pid)
    local x, y, z = GetPlayerCoords(pid)
    if not isFiniteInRange(x, -1e6, 1e6) or not isFiniteInRange(y, -1e6, 1e6)
        or not isFiniteInRange(z, -1e6, 1e6) then
        return nil, "Vehicle spawn failed. Wait for your character to enter the world."
    end
    local bucket = GetPlayerRoutingBucket(pid)
    local hdg = (type(GetPlayerHeading) == "function" and GetPlayerHeading(pid)) or 0.0
    -- Spawn 4.8m ahead of the player and offset laterally if another vehicle occupies the bay.
    local spawnX = x - math.sin(hdg) * 4.8
    local spawnY = y + math.cos(hdg) * 4.8
    local spawnZ = z + 0.35
    local rightX = math.cos(hdg)
    local rightY = math.sin(hdg)
    for _, existing in pairs(vehiclesById) do refresh(existing) end
    for attempt = 0, 5 do
        local cx = spawnX + rightX * (attempt * 6.5)
        local cy = spawnY + rightY * (attempt * 6.5)
        local occupied = false
        for id, existing in pairs(vehiclesById) do
            if id ~= prevId and existing.bucket == bucket and existing.pos then
                local dx = existing.pos.x - cx
                local dy = existing.pos.y - cy
                if (dx * dx + dy * dy) < (6.0 * 6.0) then
                    occupied = true
                    break
                end
            end
        end
        if not occupied then
            spawnX = cx
            spawnY = cy
            break
        end
    end
    local vehHeading = hdg + 1.5707963

    -- Queue the replacement first. A refused spawn leaves the existing car
    -- and all its occupants intact. Keep the host id for bags and commands.
    local ok, netId = pcall(SpawnServerVehicle, spec.hash or spec.model, spawnX, spawnY, spawnZ, vehHeading, {
        plate = "AM" .. tostring(pid),
        locked = false,
        persist = false,
        routing_bucket = bucket,
        owner_identity = ownerIdentity,
    })
    if not ok or not parseFiniteInt(netId, 1, 0xFFFFFFFF) then
        return nil, "Vehicle spawn failed. Please try again."
    end
    -- Re-verify routing bucket in case the player switched worlds while the spawn was in flight (D07).
    if GetPlayerRoutingBucket(pid) ~= bucket then
        if type(DeleteServerVehicle) == "function" then
            pcall(DeleteServerVehicle, netId)
        end
        return nil, "Vehicle spawn cancelled because your world changed."
    end
    if prevId then
        despawnVehicle(prevId, "replaced")
    end
    local veh = {
        id = netId,
        serverEntityNetId = netId,
        bucket = bucket,
        owner = pid,
        model = spec.model,
        label = spec.label,
        maxSeats = spec.seats,
        locked = false,
        headlights = false,
        engine = true,
        seats = {},
    }
    vehiclesById[netId] = veh
    ownerIdentities[netId] = ownerIdentity
    playerOwnedVehicle[pid] = netId

    local entityBag = "entity:" .. tostring(netId)
    SetStateBag(entityBag, "vehicle:owner", pid, true)
    SetStateBag(entityBag, "vehicle:locked", false, true)
    SetStateBag(entityBag, "vehicle:model", spec.model, true)

    local playerBag = "player:" .. tostring(pid)
    SetStateBag(playerBag, "vehicle:active_id", netId, true)

    GlobalState.active_vehicles = countActiveVehicles()

    tellVehicleWorld(veh, "cta:vehicles:spawned", {
        net_id = netId,
        owner = pid,
        model = spec.model,
        label = spec.label,
        seats = spec.seats,
        locked = false,
        x = spawnX,
        y = spawnY,
        z = spawnZ,
    })
    return veh, nil
end

local function toggleVehicleLock(playerId)
    local pid = math.floor(tonumber(playerId) or 0)
    local netId = playerOwnedVehicle[pid]
    if not canManage(pid, vehiclesById[netId]) then
        return nil, "you do not own an active vehicle"
    end
    local veh = vehiclesById[netId]
    refresh(veh)
    veh.locked = not isLocked(veh)
    SetStateBag("entity:" .. tostring(netId), "vehicle:locked", veh.locked, true)
    SetStateBag("entity:" .. tostring(netId), "veh:locked", veh.locked, true)
    tellVehicleWorld(veh, "cta:vehicles:lockChanged", netId, veh.locked)
    return veh.locked, nil
end

local function assignSeat(playerId, netId, seatIndex)
    local pid = parsePlayerId(playerId)
    local vid = parseFiniteInt(netId, 1, 2147483647)
    local seat = parseFiniteInt(seatIndex, 0, 15)
    if pid == nil or vid == nil or seat == nil then
        return false, "invalid player, vehicle id, or seat index"
    end
    local veh = vehiclesById[vid]
    local reason, seats = canRequest(pid, veh)
    if reason then return false, reason end
    if seat >= veh.maxSeats then
        return false, "invalid seat index (0.." .. tostring(veh.maxSeats - 1) .. ")"
    end
    if veh.seats[seat] == pid then
        requests[pid] = nil
        return true, "already in seat " .. tostring(seat), "occupied"
    end
    if seats[seat] then return false, "seat is already occupied" end

    -- Only serialize script requests. Native entry remains authoritative.
    for other, pending in pairs(requests) do
        if pending.netId == vid and pending.seat == seat then
            if other ~= pid then return false, "seat already requested" end
            return true, "seat request already pending", "pending"
        end
    end
    requests[pid] = { netId = vid, seat = seat, bucket = veh.bucket, remaining = REQUEST_MS }
    return true, "Enter seat " .. tostring(seat) .. " in the vehicle within 5 seconds.", "pending"
end

-- /veh <model>
RegisterCommand("veh", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    if not lib.throttle("vehicles:spawn", pid, 3, 0.2) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[DENIED] Slow down.")
        return
    end
    local model = args and args[1] or "sultan"
    local veh, err = spawnVehicleForPlayer(pid, model)
    if veh then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "Spawned " .. veh.label .. " (net #" .. tostring(veh.id) .. ").")
    else
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[ERROR] " .. tostring(err))
    end
end, false)

-- /dv — despawn owned vehicle (or explicit netId if owned by caller)
RegisterCommand("dv", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local vid
    if args and args[1] ~= nil then
        vid = parseFiniteInt(args[1], 1, 2147483647)
        if vid == nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "Invalid vehicle id.")
            return
        end
    else
        vid = playerOwnedVehicle[pid]
    end
    if not vid then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "No active vehicle to despawn.")
        return
    end
    local veh = vehiclesById[vid]
    if not canManage(pid, veh) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "You can only despawn your own vehicle.")
        return
    end
    despawnVehicle(vid, "player_dv")
    TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "Despawned vehicle #" .. tostring(vid) .. ".")
end, false)

-- /vlock — toggle owner vehicle lock
RegisterCommand("vlock", function(src, _args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    if not lib.throttle("vehicles:lock", pid, 4, 1) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[DENIED] Slow down.")
        return
    end
    local locked, err = toggleVehicleLock(pid)
    if err then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[ERROR] " .. tostring(err))
    else
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "Vehicle " .. (locked and "LOCKED" or "UNLOCKED") .. ".")
    end
end, false)

local function answerSeatRequest(pid, vid, seatIdx)
    local ok, msg, status = assignSeat(pid, vid, seatIdx)
    local prefix = status == "pending" and "[PENDING] " or (ok and "[OK] " or "[DENIED] ")
    TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", prefix .. msg)
end

-- /seat <index> [net_id]
RegisterCommand("seat", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local seatIdx = parseFiniteInt(args and args[1], 0, 15)
    if seatIdx == nil then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "Usage: /seat <0-3> [vehicle_id]")
        return
    end
    publishSeats()
    local cur = committed[pid]
    local vid
    if args and args[2] ~= nil then
        vid = parseFiniteInt(args[2], 1, 2147483647)
    else
        vid = (cur and cur.netId) or playerOwnedVehicle[pid]
    end
    if not vid then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "No target vehicle.")
        return
    end
    if not lib.throttle("vehicles:seat", pid, 4, 2) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[DENIED] Slow down.")
        return
    end
    answerSeatRequest(pid, vid, seatIdx)
end, false)

RegisterNetEvent("cta:vehicles:toggleLock", function()
    local src = source
    if src and src > 0 and lib.throttle("vehicles:lock", src, 4, 1) then
        toggleVehicleLock(src)
    end
end)

RegisterNetEvent("cta:vehicles:enterSeat", function(netId, seatIdx)
    local src = source
    if src and src > 0 and lib.throttle("vehicles:seat", src, 4, 2) then
        answerSeatRequest(src, netId, seatIdx)
    end
end)

AddEventHandler("playerDied", function(playerId)
    local pid = parsePlayerId(playerId)
    if pid and requests[pid] then cancelRequest(pid, "player is down") end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = math.floor(tonumber(playerId) or tonumber(source) or 0)
    if pid <= 0 then
        return
    end
    requests[pid] = nil
    committed[pid] = nil
    local owned = playerOwnedVehicle[pid]
    if owned then
        despawnVehicle(owned, "owner_disconnected")
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-vehicles" then
        local ids = {}
        for id in pairs(vehiclesById) do
            ids[#ids + 1] = id
        end
        for i = 1, #ids do
            despawnVehicle(ids[i], "resource_stop")
        end
    end
end)

exports("getPlayerVehicle", personalVehicle)

-- Spawns the player's personal vehicle as /veh does (one per player, the old one goes).
exports("spawnPlayerVehicle", function(playerId, model)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return { ok = false, error = "invalid player id" }
    end
    local veh, err = spawnVehicleForPlayer(pid, model)
    if not veh then
        return { ok = false, error = tostring(err) }
    end
    return { ok = true, id = veh.id, label = veh.label }
end)

-- The curated catalog: { model, label, class, seats } sorted by label.
exports("listModels", function()
    local list = {}
    for key, spec in pairs(VehicleCatalog.models) do
        list[#list + 1] = { model = key, label = spec.label, class = spec.class, seats = spec.seats }
    end
    table.sort(list, function(a, b)
        return a.label < b.label
    end)
    return list
end)

exports("isVehicleLocked", function(netId)
    local veh = vehiclesById[math.floor(tonumber(netId) or 0)]
    return veh ~= nil and isLocked(veh)
end)

exports("getActiveVehicleCount", function()
    return countActiveVehicles()
end)

exports("enterSeat", function(playerId, netId, seatIdx)
    local ok, msg, status = assignSeat(playerId, netId, seatIdx)
    return { ok = ok, message = msg, status = status or "denied" }
end)

-- /vlights — toggle headlights on owned vehicle
RegisterCommand("vlights", function(src, _args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    if not lib.throttle("vehicles:controls", pid, 5, 1) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[DENIED] Slow down.")
        return
    end
    local netId = playerOwnedVehicle[pid]
    local veh = netId and vehiclesById[netId]
    if not canManage(pid, veh) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[ERROR] You do not own an active vehicle.")
        return
    end
    veh.headlights = not veh.headlights
    SetStateBag("entity:" .. tostring(netId), "vehicle:headlights", veh.headlights, true)
    TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "Headlights " .. (veh.headlights and "ON" or "OFF") .. ".")
end, false)

-- /vengine — toggle engine on owned vehicle
RegisterCommand("vengine", function(src, _args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    if not lib.throttle("vehicles:controls", pid, 5, 1) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[DENIED] Slow down.")
        return
    end
    local netId = playerOwnedVehicle[pid]
    local veh = netId and vehiclesById[netId]
    if not canManage(pid, veh) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[ERROR] You do not own an active vehicle.")
        return
    end
    veh.engine = not veh.engine
    SetStateBag("entity:" .. tostring(netId), "vehicle:engine", veh.engine, true)
    TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "Engine " .. (veh.engine and "STARTED" or "STOPPED") .. ".")
end, false)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-vehicles" then
        GlobalState.active_vehicles = 0
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:vehicles:mine", function(src)
                if src and src > 0 and type(lib.throttle) == "function" and not lib.throttle("vehicles:mine", src, 6, 2) then
                    return nil
                end
                return personalVehicle(src)
            end)
        end
        print("americasm-vehicles v2 ready (/veh, /dv, /vlock, /vlights, /vengine, /seat with SpawnServerVehicle)")
    end
end)
