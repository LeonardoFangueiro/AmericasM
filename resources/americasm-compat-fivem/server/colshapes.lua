-- FiveM collision shapes (server): CreateColshape*, IsPointInsideColshape, the *Data getters and
-- the onColshapeEnter / onColshapeExit events. Players are checked every 200 ms while at least
-- one shape exists. Only players trigger the events (the server has no position query for other
-- peds, vehicles or objects), so entity type 11 (player) is the one that is ever reported.

local shapes = {}
local nextId = 1
local MAX_SHAPES = 512
local MAX_POLYGON_POINTS = 256
local CHECK_MS = 200
local PLAYER_ENTITY_TYPE = 11
local running = false

--- Event delivery (replaced by the self-test to capture events).
function Compat.ColshapeEmit(name, entity, id)
    TriggerEvent(name, entity, id)
end

local function num(v)
    v = tonumber(v)
    if v == nil or v ~= v or v == math.huge or v == -math.huge then
        return nil
    end
    return v
end

local function add(shape)
    local count = 0
    for _ in pairs(shapes) do
        count = count + 1
    end
    if count >= MAX_SHAPES then
        return -1
    end
    local id = nextId
    nextId = nextId + 1
    shape.types = {}
    shape.inside = {}
    shapes[id] = shape
    Compat.ColshapesWake()
    return id
end

local function all(...)
    local out = {}
    for i = 1, select("#", ...) do
        local v = num((select(i, ...)))
        if v == nil then
            return nil
        end
        out[i] = v
    end
    return out
end

function Compat.CreateColshapeSphere(x, y, z, radius)
    local a = all(x, y, z, radius)
    if not a or a[4] <= 0 then return -1 end
    return add({ kind = "sphere", x = a[1], y = a[2], z = a[3], r = a[4] })
end

function Compat.CreateColshapeCircle(x, y, radius)
    local a = all(x, y, radius)
    if not a or a[3] <= 0 then return -1 end
    return add({ kind = "circle", x = a[1], y = a[2], r = a[3] })
end

function Compat.CreateColshapeCuboid(x, y, z, width, depth, height)
    local a = all(x, y, z, width, depth, height)
    if not a or a[4] <= 0 or a[5] <= 0 or a[6] <= 0 then return -1 end
    return add({ kind = "cuboid", x = a[1], y = a[2], z = a[3], w = a[4], d = a[5], h = a[6] })
end

function Compat.CreateColshapeCylinder(x, y, z, radius, height)
    local a = all(x, y, z, radius, height)
    if not a or a[4] <= 0 or a[5] <= 0 then return -1 end
    return add({ kind = "cylinder", x = a[1], y = a[2], z = a[3], r = a[4], h = a[5] })
end

function Compat.CreateColshapeRectangle(x, y, z, width, depth, heading)
    local a = all(x, y, z, width, depth, heading)
    if not a or a[4] <= 0 or a[5] <= 0 then return -1 end
    return add({ kind = "rectangle", x = a[1], y = a[2], z = a[3], w = a[4], d = a[5], heading = a[6] })
end

function Compat.CreateColshapePolygon(minZ, maxZ, points)
    local lo, hi = num(minZ), num(maxZ)
    if lo == nil or hi == nil or hi < lo or type(points) ~= "table" then return -1 end
    local pts = {}
    for i = 1, #points do
        local v = num(points[i])
        if v == nil then return -1 end
        pts[i] = v
    end
    if #pts < 6 or #pts % 2 ~= 0 or #pts > MAX_POLYGON_POINTS * 2 then return -1 end
    return add({ kind = "polygon", minZ = lo, maxZ = hi, pts = pts })
end

local function pointInPolygon(pts, px, py)
    local inside = false
    local n = #pts // 2
    local j = n
    for i = 1, n do
        local xi, yi = pts[2 * i - 1], pts[2 * i]
        local xj, yj = pts[2 * j - 1], pts[2 * j]
        if (yi > py) ~= (yj > py) and px < (xj - xi) * (py - yi) / (yj - yi) + xi then
            inside = not inside
        end
        j = i
    end
    return inside
end

local function contains(s, px, py, pz)
    local k = s.kind
    if k == "sphere" then
        local dx, dy, dz = px - s.x, py - s.y, pz - s.z
        return dx * dx + dy * dy + dz * dz <= s.r * s.r
    elseif k == "circle" then
        local dx, dy = px - s.x, py - s.y
        return dx * dx + dy * dy <= s.r * s.r
    elseif k == "cuboid" then
        return math.abs(px - s.x) <= s.w / 2 and math.abs(py - s.y) <= s.d / 2 and math.abs(pz - s.z) <= s.h / 2
    elseif k == "cylinder" then
        local dx, dy = px - s.x, py - s.y
        return dx * dx + dy * dy <= s.r * s.r and math.abs(pz - s.z) <= s.h / 2
    elseif k == "rectangle" then
        -- 2D: rotate the point into the rectangle's frame (heading in degrees)
        local a = math.rad(s.heading)
        local c, sn = math.cos(a), math.sin(a)
        local dx, dy = px - s.x, py - s.y
        local lx, ly = dx * c + dy * sn, -dx * sn + dy * c
        return math.abs(lx) <= s.w / 2 and math.abs(ly) <= s.d / 2
    elseif k == "polygon" then
        return pz >= s.minZ and pz <= s.maxZ and pointInPolygon(s.pts, px, py)
    end
    return false
end

function Compat.DoesColshapeExist(id)
    return shapes[math.tointeger(tonumber(id)) or -1] ~= nil
end

function Compat.DeleteColshape(id)
    id = math.tointeger(tonumber(id)) or -1
    local s = shapes[id]
    if s == nil then return end
    shapes[id] = nil
    for entity in pairs(s.inside) do
        Compat.ColshapeEmit("onColshapeExit", entity, id)
    end
end

function Compat.IsPointInsideColshape(id, x, y, z)
    local s = shapes[math.tointeger(tonumber(id)) or -1]
    local a = all(x, y, z)
    if s == nil or a == nil then return false end
    return contains(s, a[1], a[2], a[3])
end

local function isKind(kind)
    return function(id)
        local s = shapes[math.tointeger(tonumber(id)) or -1]
        return s ~= nil and s.kind == kind
    end
end
Compat.IsColshapeSphere = isKind("sphere")
Compat.IsColshapeCircle = isKind("circle")
Compat.IsColshapeCuboid = isKind("cuboid")
Compat.IsColshapeCylinder = isKind("cylinder")
Compat.IsColshapeRectangle = isKind("rectangle")
Compat.IsColshapePolygon = isKind("polygon")

local function dataOf(kind, ...)
    local fields = { ... }
    return function(id)
        local s = shapes[math.tointeger(tonumber(id)) or -1]
        if s == nil or s.kind ~= kind then return false end
        local out = { true }
        for i = 1, #fields do out[i + 1] = s[fields[i]] end
        return table.unpack(out)
    end
end
Compat.GetColshapeSphereData = dataOf("sphere", "x", "y", "z", "r")
Compat.GetColshapeCircleData = dataOf("circle", "x", "y", "r")
Compat.GetColshapeCuboidData = dataOf("cuboid", "x", "y", "z", "w", "d", "h")
Compat.GetColshapeCylinderData = dataOf("cylinder", "x", "y", "z", "r", "h")
Compat.GetColshapeRectangleData = dataOf("rectangle", "x", "y", "z", "w", "d", "heading")
Compat.GetColshapePolygonData = dataOf("polygon", "minZ", "maxZ")

function Compat.SetColshapeEntityType(id, entityType, value)
    local s = shapes[math.tointeger(tonumber(id)) or -1]
    local t = math.tointeger(tonumber(entityType))
    if s == nil or t == nil then return end
    s.types[t] = value and true or false
end

function Compat.IsColshapeEntityTypeSet(id, entityType)
    local s = shapes[math.tointeger(tonumber(id)) or -1]
    local t = math.tointeger(tonumber(entityType))
    if s == nil or t == nil then return false end
    return s.types[t] ~= false
end

--- One pass over entities `{ handle, x, y, z, type }`: fires enter/exit events on changes.
function Compat.ColshapeStep(entities)
    for id, s in pairs(shapes) do
        local seen = {}
        for i = 1, #entities do
            local e = entities[i]
            if s.types[e.type] ~= false then
                seen[e.handle] = true
                local now = contains(s, e.x, e.y, e.z)
                if now and not s.inside[e.handle] then
                    s.inside[e.handle] = true
                    Compat.ColshapeEmit("onColshapeEnter", e.handle, id)
                elseif not now and s.inside[e.handle] then
                    s.inside[e.handle] = nil
                    Compat.ColshapeEmit("onColshapeExit", e.handle, id)
                end
            end
        end
        for handle in pairs(s.inside) do
            if not seen[handle] then
                s.inside[handle] = nil
                Compat.ColshapeEmit("onColshapeExit", handle, id)
            end
        end
    end
end

local function playerEntities()
    local list = {}
    for _, pid in ipairs(Compat.GetPlayers()) do
        local ped = Compat.GetPlayerPedServer(pid)
        local c = Compat.GetEntityCoordsServer(ped)
        if c ~= nil then
            list[#list + 1] = { handle = ped, x = c.x, y = c.y, z = c.z, type = PLAYER_ENTITY_TYPE }
        end
    end
    return list
end

function Compat.ColshapesWake()
    if running or type(CreateThread) ~= "function" or type(Wait) ~= "function" then
        return
    end
    running = true
    CreateThread(function()
        while next(shapes) ~= nil do
            Compat.ColshapeStep(playerEntities())
            Wait(CHECK_MS)
        end
        running = false
    end)
end

Compat._extraSelfTests = Compat._extraSelfTests or {}
Compat._extraSelfTests[#Compat._extraSelfTests + 1] = function(check)
    if Compat.CreateColshapeSphere == nil then return end
    local events = {}
    local realEmit = Compat.ColshapeEmit
    Compat.ColshapeEmit = function(name, entity, id)
        if id == Compat._selfTestShape then
            events[#events + 1] = name .. ":" .. entity .. ":" .. id
        end
    end
    local sph = Compat.CreateColshapeSphere(0.0, 0.0, 0.0, 5.0)
    Compat._selfTestShape = sph
    check(sph > 0 and Compat.DoesColshapeExist(sph), "colshape sphere is created")
    check(Compat.IsPointInsideColshape(sph, 3.0, 3.0, 0.0) and not Compat.IsPointInsideColshape(sph, 4.0, 4.0, 0.0), "sphere containment")
    local ok, x, y, z, r = Compat.GetColshapeSphereData(sph)
    check(ok and x == 0.0 and r == 5.0 and Compat.IsColshapeSphere(sph) and not Compat.IsColshapeCircle(sph), "sphere data and kind")
    local rect = Compat.CreateColshapeRectangle(0.0, 0.0, 0.0, 10.0, 2.0, 90.0)
    check(Compat.IsPointInsideColshape(rect, 0.0, 4.0, 99.0) and not Compat.IsPointInsideColshape(rect, 4.0, 0.0, 0.0), "rectangle is rotated by heading")
    local poly = Compat.CreateColshapePolygon(0.0, 10.0, { 0, 0, 10, 0, 10, 10, 0, 10 })
    check(Compat.IsPointInsideColshape(poly, 5.0, 5.0, 5.0) and not Compat.IsPointInsideColshape(poly, 5.0, 5.0, 11.0) and not Compat.IsPointInsideColshape(poly, 15.0, 5.0, 5.0), "polygon containment with z bounds")
    check(Compat.CreateColshapePolygon(0.0, 1.0, { 0, 0, 1, 1 }) == -1, "polygon needs three points")
    check(Compat.CreateColshapeSphere(0.0, 0.0, 0.0, -1.0) == -1, "negative radius refused")
    check(Compat.IsColshapeEntityTypeSet(sph, 11), "entity types default on")
    Compat.SetColshapeEntityType(sph, 6, false)
    check(not Compat.IsColshapeEntityTypeSet(sph, 6) and Compat.IsColshapeEntityTypeSet(sph, 11), "one entity type switched off")
    Compat.ColshapeStep({ { handle = 7, x = 1.0, y = 0.0, z = 0.0, type = 11 } })
    Compat.ColshapeStep({ { handle = 7, x = 1.0, y = 0.0, z = 0.0, type = 11 } })
    Compat.ColshapeStep({ { handle = 7, x = 50.0, y = 0.0, z = 0.0, type = 11 } })
    local want = "onColshapeEnter:7:" .. sph
    check(events[1] == want and events[2] == "onColshapeExit:7:" .. sph and #events == 2, "enter once, then exit")
    Compat.ColshapeEmit = realEmit
    Compat.DeleteColshape(sph)
    Compat.DeleteColshape(rect)
    Compat.DeleteColshape(poly)
    check(not Compat.DoesColshapeExist(sph), "colshape deleted")
end

Compat._registerSideInstaller(function(installIfMissing)
    local added = {}
    local names = {
        "CreateColshapeSphere", "CreateColshapeCircle", "CreateColshapeCuboid", "CreateColshapeCylinder",
        "CreateColshapeRectangle", "CreateColshapePolygon", "DoesColshapeExist", "DeleteColshape",
        "IsPointInsideColshape", "IsColshapeSphere", "IsColshapeCircle", "IsColshapeCuboid",
        "IsColshapeCylinder", "IsColshapeRectangle", "IsColshapePolygon", "GetColshapeSphereData",
        "GetColshapeCircleData", "GetColshapeCuboidData", "GetColshapeCylinderData",
        "GetColshapeRectangleData", "GetColshapePolygonData", "SetColshapeEntityType",
        "IsColshapeEntityTypeSet",
    }
    for _, name in ipairs(names) do
        if installIfMissing(name, Compat[name]) then
            added[#added + 1] = name
        end
    end
    return added
end)
