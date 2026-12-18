-- Target core shared by the ox_target and qb-target faces of this resource: zones and entity
-- options on top of the americasm-lib target menu (Alt opens it, E picks the first option).
-- Option functions (canInteract, onSelect, action) stay in the resource that passed them and
-- are called across resources.

Target = {
    zones = {}, -- id -> zone
    byName = {}, -- name -> id
    nextId = 1,
    disabled = false,
    entityOptions = { ped = {}, vehicle = {}, object = {}, player = {} },
    localEntities = {}, -- entity key -> { entity, options }
    netEntities = {}, -- netId -> options
    models = {}, -- model hash -> options
    current = nil, -- the entity the floating zone is on
}

local sqrt, cos, sin, rad, max, abs = math.sqrt, math.cos, math.sin, math.rad, math.max, math.abs
local DEFAULT_DISTANCE = 2.0

local function call(name, ...)
    local fn = rawget(_G, name)
    if type(fn) ~= "function" then
        return nil
    end
    local ok, a, b, c = pcall(fn, ...)
    if ok then
        return a, b, c
    end
    return nil
end

local function xyz(v)
    if type(v) == "table" or type(v) == "userdata" then
        return tonumber(v.x or v[1]) or 0.0, tonumber(v.y or v[2]) or 0.0, tonumber(v.z or v[3]) or 0.0
    end
    return 0.0, 0.0, 0.0
end
Target.xyz = xyz

local function vec(x, y, z)
    if type(vector3) == "function" then
        return vector3(x, y, z)
    end
    return { x = x, y = y, z = z }
end

function Target.playerCoords()
    local x, y, z = call("GetPlayerCoords")
    if type(x) == "number" then
        return x, y, z
    end
    return nil
end

function Target.entityCoords(entity)
    local x, y, z = call("GetEntityCoords", entity)
    if type(x) == "table" or type(x) == "userdata" then
        return xyz(x)
    end
    return x, y, z
end

--- One option or a list of options as a list.
function Target.optionList(options)
    if type(options) ~= "table" then
        return {}
    end
    if options.label ~= nil or options.name ~= nil or options.onSelect ~= nil or options.event ~= nil then
        return { options }
    end
    local out = {}
    for _, o in ipairs(options) do
        if type(o) == "table" then
            out[#out + 1] = o
        end
    end
    return out
end

function Target.list(value)
    if type(value) == "table" and not (value.x or value.__americasm_native_handle) then
        return value
    end
    return { value }
end

local function keyOf(entity)
    if type(entity) == "table" then
        return tostring(entity[1]) .. ":" .. tostring(entity[2])
    end
    return tostring(entity)
end
Target.keyOf = keyOf

-- Groups and items ---------------------------------------------------------------------------
local function playerData()
    if call("GetResourceState", "americasm-compat-framework") ~= "started" then
        return nil
    end
    local ok, data = pcall(function()
        return exports["americasm-compat-framework"]:GetPlayerData()
    end)
    return ok and type(data) == "table" and data or nil
end

--- `groups`: "police", { "police", "ems" } or { police = 2 } (minimum grade). Without a
--- framework running there are no groups to check, so the option shows.
function Target.groupsOk(groups)
    if groups == nil then
        return true
    end
    local data = playerData()
    if not data then
        return call("GetResourceState", "americasm-compat-framework") ~= "started"
    end
    local held = {}
    for _, g in ipairs({ data.job, data.gang }) do
        if type(g) == "table" and g.name then
            held[g.name] = tonumber(type(g.grade) == "table" and g.grade.level or g.grade) or 0
        end
    end
    if type(groups) == "string" then
        return held[groups] ~= nil
    end
    for k, v in pairs(groups) do
        if type(k) == "number" then
            if held[v] ~= nil then
                return true
            end
        elseif held[k] ~= nil and held[k] >= (tonumber(v) or 0) then
            return true
        end
    end
    return false
end

--- `items`: "lockpick", { "a", "b" } (any) or { lockpick = 2 } (counts).
function Target.itemsOk(items)
    if items == nil then
        return true
    end
    local data = playerData()
    if not data or type(data.items) ~= "table" then
        return true
    end
    local have = {}
    for k, v in pairs(data.items) do
        if type(v) == "number" then
            have[k] = v
        elseif type(v) == "table" and (v.name or v.id) then
            local n = v.name or v.id
            have[n] = (have[n] or 0) + (tonumber(v.count or v.amount or v.qty) or 1)
        end
    end
    if type(items) == "string" then
        return (have[items] or 0) > 0
    end
    for k, v in pairs(items) do
        if type(k) == "number" then
            if (have[v] or 0) > 0 then
                return true
            end
        elseif (have[k] or 0) >= (tonumber(v) or 1) then
            return true
        end
    end
    return false
end

-- Running an option ----------------------------------------------------------------------------
function Target.selectData(opt, entity, distance, zoneId)
    local data = {}
    for k, v in pairs(opt) do
        if type(v) ~= "function" then
            data[k] = v
        end
    end
    data.entity = entity or 0
    local x, y, z = Target.playerCoords()
    if entity and entity ~= 0 then
        x, y, z = Target.entityCoords(entity)
    end
    data.coords = x and vec(x, y, z) or nil
    data.distance = distance
    data.zone = zoneId
    return data
end

function Target.run(opt, entity, distance, zoneId)
    local data = Target.selectData(opt, entity, distance, zoneId)
    if type(opt.onSelect) == "function" then
        opt.onSelect(data)
    elseif type(opt.export) == "string" then
        local res, name = opt.export:match("^([^%.]+)%.(.+)$")
        if res then
            exports[res][name](nil, data)
        end
    elseif type(opt.event) == "string" then
        TriggerEvent(opt.event, data)
    elseif type(opt.serverEvent) == "string" then
        local netId = entity and entity ~= 0 and call("NetworkGetNetworkIdFromEntity", entity) or nil
        data.entity = netId or 0
        TriggerServerEvent(opt.serverEvent, data)
    elseif type(opt.command) == "string" then
        call("ExecuteCommand", opt.command)
    end
end

--- lib.target options for these script options. `inside()` (zones) and `entity()` (entity
--- targets) narrow when they show.
function Target.libOptions(options, ctx)
    local out = {}
    for i, opt in ipairs(options) do
        out[i] = {
            name = opt.name,
            label = opt.label or opt.name or "Interact",
            distance = (tonumber(opt.distance) or DEFAULT_DISTANCE) + (ctx.extra or 0.0),
            canInteract = function(_, dist)
                if Target.disabled then
                    return false
                end
                if ctx.inside and not ctx.inside() then
                    return false
                end
                if not Target.groupsOk(opt.groups) or not Target.itemsOk(opt.items) then
                    return false
                end
                if type(opt.canInteract) == "function" then
                    local entity = ctx.entity and ctx.entity() or 0
                    local x, y, z = Target.playerCoords()
                    local ok, res = pcall(opt.canInteract, entity, dist, x and vec(x, y, z), opt.name)
                    return ok and res and true or false
                end
                return true
            end,
            onSelect = function(payload)
                local entity = ctx.entity and ctx.entity() or 0
                Target.run(opt, entity, nil, ctx.zoneId)
            end,
        }
    end
    return out
end

-- Zones ------------------------------------------------------------------------------------------
local function inBox(cx, cy, cz, sx, sy, sz, heading, margin)
    local px, py, pz = Target.playerCoords()
    if not px then
        return false
    end
    local h = rad(-(heading or 0.0))
    local dx, dy = px - cx, py - cy
    local lx = dx * cos(h) - dy * sin(h)
    local ly = dx * sin(h) + dy * cos(h)
    return abs(lx) <= sx / 2 + margin and abs(ly) <= sy / 2 + margin and abs(pz - cz) <= sz / 2 + 2.0
end
Target.inBox = inBox

local function inPoly(points, minZ, maxZ, margin)
    local px, py, pz = Target.playerCoords()
    if not px then
        return false
    end
    if pz < minZ - 2.0 or pz > maxZ + 2.0 then
        return false
    end
    local inside, n = false, #points
    local j = n
    for i = 1, n do
        local xi, yi = points[i][1], points[i][2]
        local xj, yj = points[j][1], points[j][2]
        if ((yi > py) ~= (yj > py)) and (px < (xj - xi) * (py - yi) / (yj - yi) + xi) then
            inside = not inside
        end
        j = i
    end
    if inside then
        return true
    end
    -- Close to an edge counts too (players stand at a counter, not in it).
    j = n
    for i = 1, n do
        local ax, ay = points[j][1], points[j][2]
        local bx, by = points[i][1], points[i][2]
        local ex, ey = bx - ax, by - ay
        local len2 = ex * ex + ey * ey
        local t = len2 > 0 and math.min(1, math.max(0, ((px - ax) * ex + (py - ay) * ey) / len2)) or 0
        local qx, qy = ax + ex * t - px, ay + ey * t - py
        if qx * qx + qy * qy <= margin * margin then
            return true
        end
        j = i
    end
    return false
end

--- Adds a zone: kind "sphere" { coords, radius }, "box" { coords, size, rotation } or "poly"
--- { points, thickness / minZ, maxZ }. Returns its id.
function Target.addZone(kind, data, options)
    data = type(data) == "table" and data or {}
    local id = Target.nextId
    Target.nextId = id + 1
    local ctx = { zoneId = id }
    local cx, cy, cz, radius
    if kind == "sphere" then
        cx, cy, cz = xyz(data.coords)
        radius = tonumber(data.radius) or 2.0
    elseif kind == "box" then
        cx, cy, cz = xyz(data.coords)
        local sx, sy, sz = xyz(data.size or { x = 2, y = 2, z = 2 })
        local heading = tonumber(data.rotation) or 0.0
        radius = sqrt(sx * sx + sy * sy) / 2
        ctx.inside = function()
            return inBox(cx, cy, cz, sx, sy, sz, heading, 1.5)
        end
    else
        local pts, zs = {}, {}
        for _, p in ipairs(data.points or {}) do
            local x, y, z = xyz(p)
            pts[#pts + 1] = { x, y }
            zs[#zs + 1] = z
        end
        if #pts < 3 then
            return nil
        end
        cx, cy, cz = 0.0, 0.0, 0.0
        for i, p in ipairs(pts) do
            cx, cy, cz = cx + p[1], cy + p[2], cz + (zs[i] or 0)
        end
        cx, cy, cz = cx / #pts, cy / #pts, cz / #pts
        radius = 0.0
        for _, p in ipairs(pts) do
            radius = max(radius, sqrt((p[1] - cx) ^ 2 + (p[2] - cy) ^ 2))
        end
        local thickness = tonumber(data.thickness) or 4.0
        local minZ = tonumber(data.minZ) or (cz - thickness / 2)
        local maxZ = tonumber(data.maxZ) or (cz + thickness / 2)
        cz = (minZ + maxZ) / 2
        ctx.inside = function()
            return inPoly(pts, minZ, maxZ, 1.5)
        end
    end
    ctx.extra = radius
    local list = Target.optionList(options or data.options)
    local libId = lib.target.addSphereZone({
        coords = { x = cx, y = cy, z = cz },
        radius = max(0.3, radius),
        distance = radius + DEFAULT_DISTANCE,
        label = data.name or "Target",
        options = Target.libOptions(list, ctx),
    })
    Target.zones[id] = { id = id, libId = libId, name = data.name, kind = kind, options = list,
        resource = call("GetInvokingResource") }
    if data.name then
        Target.byName[data.name] = id
    end
    return id
end

function Target.findZone(idOrName)
    if type(idOrName) == "string" then
        return Target.byName[idOrName]
    end
    return Target.zones[tonumber(idOrName) or -1] and tonumber(idOrName) or nil
end

function Target.removeZone(idOrName)
    local id = Target.findZone(idOrName)
    local z = id and Target.zones[id]
    if not z then
        return false
    end
    lib.target.removeZone(z.libId)
    Target.zones[id] = nil
    if z.name and Target.byName[z.name] == id then
        Target.byName[z.name] = nil
    end
    return true
end

-- Entity options ---------------------------------------------------------------------------------
--- Removes options by name (or label) from a list; all of them without names.
function Target.dropOptions(list, names)
    if names == nil then
        return {}
    end
    local drop = {}
    for _, n in ipairs(Target.list(names)) do
        drop[n] = true
    end
    local out = {}
    for _, o in ipairs(list or {}) do
        if not (drop[o.name] or drop[o.label]) then
            out[#out + 1] = o
        end
    end
    return out
end

function Target.append(list, options)
    for _, o in ipairs(Target.optionList(options)) do
        list[#list + 1] = o
    end
    return list
end

local function modelKey(model)
    if type(model) == "string" then
        return call("GetHashKey", model) or model
    end
    return model
end
Target.modelKey = modelKey

--- Options that apply to `entity` of `kind` (ped, vehicle, object, player).
function Target.optionsFor(entity, kind, netId)
    local out = {}
    Target.append(out, Target.entityOptions[kind])
    local m = call("GetEntityModel", entity)
    if m and Target.models[m] then
        Target.append(out, Target.models[m])
    end
    local le = Target.localEntities[keyOf(entity)]
    if le then
        Target.append(out, le.options)
    end
    if netId and Target.netEntities[netId] then
        Target.append(out, Target.netEntities[netId])
    end
    return out
end

local SCAN_RANGE = 6.0

--- Candidate entities near the player: { entity, kind, netId }.
function Target.candidates()
    local out = {}
    local me = call("PlayerPedId")
    local myPlayer = call("PlayerId")
    for _, player in ipairs(call("GetActivePlayers") or {}) do
        if player ~= myPlayer then
            out[#out + 1] = { entity = call("GetPlayerPed", player), kind = "player" }
        end
    end
    for _, kind in ipairs({ { "CVehicle", "vehicle" }, { "CPed", "ped" }, { "CObject", "object" } }) do
        local pool = call("GetGamePool", kind[1])
        for _, e in ipairs(type(pool) == "table" and pool or {}) do
            if e ~= me and not (kind[2] == "ped" and call("IsPedAPlayer", e)) then
                out[#out + 1] = { entity = e, kind = kind[2] }
            end
        end
    end
    for _, le in pairs(Target.localEntities) do
        out[#out + 1] = { entity = le.entity, kind = "object" }
    end
    for netId in pairs(Target.netEntities) do
        local e = call("NetworkGetEntityFromNetworkId", netId)
        if e and e ~= 0 then
            out[#out + 1] = { entity = e, kind = "object", netId = netId }
        end
    end
    return out
end

--- Moves the floating target zone onto the nearest entity with options (nil: none near).
function Target.scan()
    local px, py, pz = Target.playerCoords()
    local best, bestD, bestOpts = nil, SCAN_RANGE, nil
    if px and not Target.disabled then
        for _, c in ipairs(Target.candidates()) do
            local ex, ey, ez = Target.entityCoords(c.entity)
            if ex then
                local d = sqrt((ex - px) ^ 2 + (ey - py) ^ 2 + (ez - pz) ^ 2)
                if d < bestD then
                    local opts = Target.optionsFor(c.entity, c.kind, c.netId)
                    if #opts > 0 then
                        best, bestD, bestOpts = c, d, opts
                        best.x, best.y, best.z = ex, ey, ez
                    end
                end
            end
        end
    end
    local cur = Target.current
    if cur and best and keyOf(cur.entity) == keyOf(best.entity) and #cur.options == #bestOpts
        and abs(cur.x - best.x) + abs(cur.y - best.y) + abs(cur.z - best.z) < 0.5 then
        return cur
    end
    if cur then
        lib.target.removeZone(cur.libId)
        Target.current = nil
    end
    if not best then
        return nil
    end
    local entity = best.entity
    local libId = lib.target.addSphereZone({
        coords = { x = best.x, y = best.y, z = best.z },
        radius = 1.0,
        distance = 1.0 + DEFAULT_DISTANCE,
        label = "Target",
        options = Target.libOptions(bestOpts, {
            entity = function()
                return entity
            end,
            extra = 1.0,
        }),
    })
    Target.current = { entity = entity, libId = libId, options = bestOpts, x = best.x, y = best.y, z = best.z }
    return Target.current
end

local function anyEntityOptions()
    for _, l in pairs(Target.entityOptions) do
        if #l > 0 then
            return true
        end
    end
    return next(Target.localEntities) ~= nil or next(Target.netEntities) ~= nil or next(Target.models) ~= nil
end

if type(CreateThread) == "function" and type(Wait) == "function" then
    CreateThread(function()
        while true do
            if anyEntityOptions() or Target.current then
                pcall(Target.scan)
                Wait(250)
            else
                Wait(1000)
            end
        end
    end)
end

-- Zones and options of a stopped resource go with it.
AddEventHandler("onResourceStop", function(resource)
    for id, z in pairs(Target.zones) do
        if z.resource == resource then
            Target.removeZone(id)
        end
    end
end)
