-- PolyZone stand-in (clean-room): PolyZone, BoxZone, CircleZone, EntityZone and ComboZone with
-- the methods FiveM scripts use. Converted resources that import '@PolyZone/client.lua' (and the
-- other PolyZone files) get this file instead; the zones live in the importing resource.
-- debugPoly / debugGrid are accepted and draw nothing.

if PolyZone ~= nil and PolyZone.__americasm then
    return
end

local sqrt, cos, sin, rad, min, max, abs, huge = math.sqrt, math.cos, math.sin, math.rad, math.min, math.max, math.abs, math.huge

local function xyz(v)
    if type(v) == "table" or type(v) == "userdata" then
        return tonumber(v.x or v[1]) or 0.0, tonumber(v.y or v[2]) or 0.0, tonumber(v.z or v[3])
    end
    return 0.0, 0.0, nil
end

local function vec3(x, y, z)
    if type(vector3) == "function" then
        return vector3(x, y, z)
    end
    return { x = x, y = y, z = z }
end

local function vec2(x, y)
    if type(vector2) == "function" then
        return vector2(x, y)
    end
    return { x = x, y = y }
end

local function playerPoint()
    if type(GetPlayerCoords) == "function" then
        local x, y, z = GetPlayerCoords()
        if type(x) == "number" then
            return vec3(x, y, z)
        end
    end
    if type(PlayerPedId) == "function" and type(GetEntityCoords) == "function" then
        local c = GetEntityCoords(PlayerPedId())
        if type(c) == "table" or type(c) == "userdata" then
            return c
        end
    end
    return nil
end

local function wait(ms)
    if type(Wait) == "function" then
        Wait(ms)
    elseif type(Citizen) == "table" then
        Citizen.Wait(ms)
    end
end

local function thread(fn)
    if type(CreateThread) == "function" then
        CreateThread(fn)
    elseif type(Citizen) == "table" then
        Citizen.CreateThread(fn)
    end
end

-- Watching a point: cb(isInside, point) once per change.
local function watch(zone, getPoint, cb, waitInMS)
    local inside = false
    zone._watchers = (zone._watchers or 0) + 1
    thread(function()
        while not zone.destroyed do
            if not zone.paused then
                local p = getPoint()
                if p then
                    local now = zone:isPointInside(p)
                    if now ~= inside then
                        inside = now
                        cb(inside, p)
                    end
                end
            end
            wait(waitInMS or 500)
        end
    end)
end

local function baseMethods(cls)
    function cls:onPointInOut(getPoint, cb, waitInMS)
        watch(self, getPoint, cb, waitInMS)
    end
    function cls:onPlayerInOut(cb, waitInMS)
        watch(self, playerPoint, cb, waitInMS)
    end
    function cls:destroy()
        self.destroyed = true
    end
    function cls:setPaused(paused)
        self.paused = paused == true
    end
    function cls:isPaused()
        return self.paused == true
    end
    function cls:getBoundingBoxMin()
        return self.min
    end
    function cls:getBoundingBoxMax()
        return self.max
    end
    function cls:getBoundingBoxSize()
        return vec2(self.max.x - self.min.x, self.max.y - self.min.y)
    end
    function cls:getBoundingBoxCenter()
        return vec2((self.max.x + self.min.x) / 2, (self.max.y + self.min.y) / 2)
    end
    function cls:draw() end
    function cls:addDebugBlip() end
end

local function zInside(zone, z)
    if z == nil then
        return true
    end
    if zone.minZ and z < zone.minZ then
        return false
    end
    if zone.maxZ and z > zone.maxZ then
        return false
    end
    return true
end

-- PolyZone ---------------------------------------------------------------------------------
PolyZone = { __americasm = true }
PolyZone.__index = PolyZone
baseMethods(PolyZone)

local function pointInPolygon(px, py, pts)
    local inside, n = false, #pts
    local j = n
    for i = 1, n do
        local xi, yi = pts[i][1], pts[i][2]
        local xj, yj = pts[j][1], pts[j][2]
        if ((yi > py) ~= (yj > py)) and (px < (xj - xi) * (py - yi) / (yj - yi) + xi) then
            inside = not inside
        end
        j = i
    end
    return inside
end

function PolyZone:Create(points, options)
    options = options or {}
    local pts = {}
    local minX, minY, maxX, maxY = huge, huge, -huge, -huge
    for _, p in ipairs(points or {}) do
        local x, y = xyz(p)
        pts[#pts + 1] = { x, y }
        minX, minY, maxX, maxY = min(minX, x), min(minY, y), max(maxX, x), max(maxY, y)
    end
    if #pts < 3 then
        error("PolyZone:Create needs at least 3 points", 2)
    end
    local zone = setmetatable({
        name = options.name,
        points = points,
        _pts = pts,
        minZ = tonumber(options.minZ),
        maxZ = tonumber(options.maxZ),
        debugPoly = options.debugPoly,
        data = options.data or {},
        min = vec2(minX, minY),
        max = vec2(maxX, maxY),
        center = vec2((minX + maxX) / 2, (minY + maxY) / 2),
        size = vec2(maxX - minX, maxY - minY),
    }, self)
    return zone
end

function PolyZone:isPointInside(point)
    if self.destroyed then
        return false
    end
    local x, y, z = xyz(point)
    if x < self.min.x or x > self.max.x or y < self.min.y or y > self.max.y then
        return false
    end
    return zInside(self, z) and pointInPolygon(x, y, self._pts)
end

-- BoxZone ----------------------------------------------------------------------------------
BoxZone = setmetatable({ __americasm = true }, { __index = PolyZone })
BoxZone.__index = BoxZone
baseMethods(BoxZone)

local function boxCorners(cx, cy, length, width, heading, scale, offset)
    scale = scale or { 1.0, 1.0, 1.0 }
    offset = offset or { 0.0, 0.0, 0.0, 0.0, 0.0, 0.0 }
    -- PolyZone's BoxZone: width runs along x, length along y before the heading turn; the
    -- offset is { forward, back, left, right, up, down }.
    local halfW = width * (scale[1] or 1.0) / 2
    local halfL = length * (scale[2] or 1.0) / 2
    local left, right = -halfW - (offset[3] or 0.0), halfW + (offset[4] or 0.0)
    local back, front = -halfL - (offset[2] or 0.0), halfL + (offset[1] or 0.0)
    local h = rad(heading or 0.0)
    local c, s = cos(h), sin(h)
    local out = {}
    for _, p in ipairs({ { left, back }, { right, back }, { right, front }, { left, front } }) do
        out[#out + 1] = vec2(cx + p[1] * c - p[2] * s, cy + p[1] * s + p[2] * c)
    end
    return out
end

function BoxZone:Create(center, length, width, options)
    options = options or {}
    local cx, cy, cz = xyz(center)
    local corners = boxCorners(cx, cy, tonumber(length) or 1.0, tonumber(width) or 1.0, tonumber(options.heading) or 0.0,
        options.scale, options.offset)
    local zone = PolyZone.Create(self, corners, options)
    zone.center = center
    zone.length = tonumber(length) or 1.0
    zone.width = tonumber(width) or 1.0
    zone.heading = tonumber(options.heading) or 0.0
    zone.startPos = center
    zone.offsetPos = vec3(cx, cy, cz or 0.0)
    return zone
end

function BoxZone:setHeading(heading)
    local fresh = BoxZone:Create(self.center, self.length, self.width,
        { heading = heading, minZ = self.minZ, maxZ = self.maxZ })
    self._pts, self.min, self.max, self.points, self.heading = fresh._pts, fresh.min, fresh.max, fresh.points, heading
end

function BoxZone:setCenter(center)
    local fresh = BoxZone:Create(center, self.length, self.width,
        { heading = self.heading, minZ = self.minZ, maxZ = self.maxZ })
    self._pts, self.min, self.max, self.points, self.center = fresh._pts, fresh.min, fresh.max, fresh.points, center
end

-- CircleZone -------------------------------------------------------------------------------
CircleZone = { __americasm = true }
CircleZone.__index = CircleZone
baseMethods(CircleZone)

function CircleZone:Create(center, radius, options)
    options = options or {}
    local cx, cy, cz = xyz(center)
    radius = tonumber(radius) or 1.0
    return setmetatable({
        name = options.name,
        center = center,
        radius = radius,
        diameter = radius * 2,
        useZ = options.useZ == true,
        data = options.data or {},
        _c = { cx, cy, cz or 0.0 },
        min = vec2(cx - radius, cy - radius),
        max = vec2(cx + radius, cy + radius),
    }, self)
end

function CircleZone:isPointInside(point)
    if self.destroyed then
        return false
    end
    local x, y, z = xyz(point)
    local dx, dy = x - self._c[1], y - self._c[2]
    local dz = (self.useZ and z) and (z - self._c[3]) or 0.0
    return dx * dx + dy * dy + dz * dz <= self.radius * self.radius
end

function CircleZone:setRadius(radius)
    self.radius = tonumber(radius) or self.radius
    self.diameter = self.radius * 2
end

function CircleZone:setCenter(center)
    local x, y, z = xyz(center)
    self.center, self._c = center, { x, y, z or 0.0 }
end

-- EntityZone -------------------------------------------------------------------------------
EntityZone = setmetatable({ __americasm = true }, { __index = BoxZone })
EntityZone.__index = EntityZone
baseMethods(EntityZone)

local function entityBox(entity)
    local length, width = 2.0, 2.0
    if type(GetEntityModel) == "function" and type(GetModelDimensions) == "function" then
        local ok, a, b = pcall(GetModelDimensions, GetEntityModel(entity))
        if ok and a and b then
            local ax, ay = xyz(a)
            local bx, by = xyz(b)
            width, length = abs(bx - ax), abs(by - ay)
        end
    end
    local c = type(GetEntityCoords) == "function" and GetEntityCoords(entity) or vec3(0, 0, 0)
    local h = type(GetEntityHeading) == "function" and (GetEntityHeading(entity) or 0.0) or 0.0
    return c, length, width, h
end

function EntityZone:Create(entity, options)
    options = options or {}
    local c, length, width, heading = entityBox(entity)
    local opts = { name = options.name, heading = heading, scale = options.scale, offset = options.offset,
        data = options.data, debugPoly = options.debugPoly }
    if options.useZ then
        local _, _, z = xyz(c)
        opts.minZ, opts.maxZ = (z or 0) - 2.0, (z or 0) + 2.0
    end
    local zone = BoxZone.Create(self, c, length, width, opts)
    zone.entity = entity
    zone.useZ = options.useZ
    return zone
end

function EntityZone:isPointInside(point)
    if self.destroyed then
        return false
    end
    if type(DoesEntityExist) == "function" and DoesEntityExist(self.entity) == false then
        return false
    end
    local c, length, width, heading = entityBox(self.entity)
    local fresh = BoxZone:Create(c, length, width, { heading = heading })
    self._pts, self.min, self.max = fresh._pts, fresh.min, fresh.max
    return PolyZone.isPointInside(self, point)
end

-- ComboZone --------------------------------------------------------------------------------
ComboZone = { __americasm = true }
ComboZone.__index = ComboZone
baseMethods(ComboZone)

function ComboZone:Create(zones, options)
    options = options or {}
    return setmetatable({ name = options.name, zones = zones or {}, data = options.data or {} }, self)
end

function ComboZone:AddZone(zone)
    self.zones[#self.zones + 1] = zone
end

function ComboZone:RemoveZone(nameOrFn)
    for i = #self.zones, 1, -1 do
        local z = self.zones[i]
        local hit = type(nameOrFn) == "function" and nameOrFn(z) or z.name == nameOrFn
        if hit then
            table.remove(self.zones, i)
            return z
        end
    end
end

function ComboZone:isPointInside(point, zoneName)
    if self.destroyed then
        return false
    end
    for _, z in ipairs(self.zones) do
        if (zoneName == nil or z.name == zoneName) and z:isPointInside(point) then
            return true, z
        end
    end
    return false, nil
end

function ComboZone:isPointInsideExhaustive(point, insideZones)
    insideZones = insideZones or {}
    for _, z in ipairs(self.zones) do
        if z:isPointInside(point) then
            insideZones[#insideZones + 1] = z
        end
    end
    return #insideZones > 0, insideZones
end

function ComboZone:onPlayerInOut(cb, waitInMS)
    local current = nil
    thread(function()
        while not self.destroyed do
            local p = playerPoint()
            if p and not self.paused then
                local inside, zone = self:isPointInside(p)
                if zone ~= current then
                    if current then
                        cb(false, p, current)
                    end
                    if inside then
                        cb(true, p, zone)
                    end
                    current = zone
                end
            end
            wait(waitInMS or 500)
        end
    end)
end

function ComboZone:onPlayerInOutExhaustive(cb, waitInMS)
    local was = {}
    thread(function()
        while not self.destroyed do
            local p = playerPoint()
            if p and not self.paused then
                local _, now = self:isPointInsideExhaustive(p, {})
                local nowSet = {}
                for _, z in ipairs(now) do
                    nowSet[z] = true
                end
                local enter, leave = {}, {}
                for _, z in ipairs(now) do
                    if not was[z] then
                        enter[#enter + 1] = z
                    end
                end
                for z in pairs(was) do
                    if not nowSet[z] then
                        leave[#leave + 1] = z
                    end
                end
                if #enter > 0 or #leave > 0 then
                    cb(#now > 0, p, now, enter, leave)
                end
                was = nowSet
            end
            wait(waitInMS or 500)
        end
    end)
end

function ComboZone:destroy()
    self.destroyed = true
    for _, z in ipairs(self.zones) do
        z:destroy()
    end
end
