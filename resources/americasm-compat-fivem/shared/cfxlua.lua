if type(Compat) ~= "table" then return end

-- CfxLua-style language extras in pure Lua 5.4: vector-aware `type`, `quat`, `each`, an
-- `__ipairs` aware `ipairs`, and a `glm` table. Nothing is installed until
-- `Compat.InstallCfxLua()` runs; the objects are also reachable on `Compat` for tests.

-- Captured before InstallCfxLua replaces the globals.
local origType = type
local origIpairs = ipairs
local type = origType

local sqrt, sin, cos, acos, tan = math.sqrt, math.sin, math.cos, math.acos, math.tan
local floor, ceil = math.floor, math.ceil

local function metaOf(v)
    local mt = getmetatable(v)
    if type(mt) == "table" then
        return mt
    end
    return nil
end

local function metaName(v)
    if type(v) ~= "table" then
        return nil
    end
    local mt = metaOf(v)
    return mt and rawget(mt, "__name") or nil
end

local function isVec3(v)
    return metaName(v) == "vector3"
end

local function isVec(v)
    local n = metaName(v)
    return n == "vector2" or n == "vector3" or n == "vector4"
end

local function vec3(x, y, z)
    return Compat.vector3(x, y, z)
end

-- ----------------------------------------------------------------------------
-- type()
-- ----------------------------------------------------------------------------

local function cfxType(v)
    local t = origType(v)
    if t == "table" then
        local n = metaName(v)
        if n == "vector2" or n == "vector3" or n == "vector4" or n == "quat" then
            return n
        end
    end
    return t
end

-- ----------------------------------------------------------------------------
-- Small vector helpers
-- ----------------------------------------------------------------------------

local function dot3(a, b)
    return a.x * b.x + a.y * b.y + a.z * b.z
end

local function cross3(a, b)
    return vec3(a.y * b.z - a.z * b.y, a.z * b.x - a.x * b.z, a.x * b.y - a.y * b.x)
end

local function norm3(a)
    local len = sqrt(dot3(a, a))
    if len == 0 then
        return vec3(0, 0, 0)
    end
    return vec3(a.x / len, a.y / len, a.z / len)
end

local function clampNum(x, lo, hi)
    if x < lo then
        return lo
    elseif x > hi then
        return hi
    end
    return x
end

-- ----------------------------------------------------------------------------
-- Polygon (declared first: quat * polygon needs its metatable)
-- ----------------------------------------------------------------------------

local polyMethods = {}
local polyMeta = { __name = "polygon", __index = polyMethods }

local function newPolygon(points)
    local poly = {}
    for i = 1, #points do
        local p = points[i]
        poly[i] = vec3(p.x, p.y, p.z or 0.0)
    end
    return setmetatable(poly, polyMeta)
end

local function isPolygon(p)
    return type(p) == "table" and metaOf(p) == polyMeta
end

local function planeZ(poly)
    local n = #poly
    if n == 0 then
        return 0.0
    end
    local sum = 0.0
    for i = 1, n do
        sum = sum + poly[i].z
    end
    return sum / n
end

local function inside2d(poly, px, py)
    local n = #poly
    local result = false
    local j = n
    for i = 1, n do
        local a, b = poly[i], poly[j]
        if (a.y > py) ~= (b.y > py) then
            local xAt = (b.x - a.x) * (py - a.y) / (b.y - a.y) + a.x
            if px < xAt then
                result = not result
            end
        end
        j = i
    end
    return result
end

function polyMethods.contains(poly, point, thickness)
    if #poly < 3 then
        return false
    end
    if not inside2d(poly, point.x, point.y) then
        return false
    end
    if thickness ~= nil then
        local pz = point.z or 0.0
        if math.abs(pz - planeZ(poly)) > thickness / 2 then
            return false
        end
    end
    return true
end

function polyMethods.centroid(poly)
    local n = #poly
    if n == 0 then
        return vec3(0, 0, 0)
    end
    local sx, sy, sz = 0.0, 0.0, 0.0
    for i = 1, n do
        sx, sy, sz = sx + poly[i].x, sy + poly[i].y, sz + poly[i].z
    end
    return vec3(sx / n, sy / n, sz / n)
end

function polyMethods.isConvex(poly)
    local n = #poly
    if n < 3 then
        return false
    end
    local sign = 0
    for i = 1, n do
        local a, b, c = poly[i], poly[i % n + 1], poly[(i + 1) % n + 1]
        local cr = (b.x - a.x) * (c.y - b.y) - (b.y - a.y) * (c.x - b.x)
        if cr ~= 0 then
            local s = cr > 0 and 1 or -1
            if sign == 0 then
                sign = s
            elseif sign ~= s then
                return false
            end
        end
    end
    return true
end

local function orient(a, b, c)
    local v = (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
    if v > 0 then
        return 1
    elseif v < 0 then
        return -1
    end
    return 0
end

local function segmentsCross(a, b, c, d)
    local o1, o2, o3, o4 = orient(a, b, c), orient(a, b, d), orient(c, d, a), orient(c, d, b)
    return o1 ~= o2 and o3 ~= o4
end

function polyMethods.isSimple(poly)
    local n = #poly
    if n < 3 then
        return false
    end
    for i = 1, n do
        local a, b = poly[i], poly[i % n + 1]
        for j = i + 1, n do
            -- Neighbouring edges share a point, so they are skipped.
            if j ~= i and j ~= i % n + 1 and (j % n + 1) ~= i then
                local c, d = poly[j], poly[j % n + 1]
                if segmentsCross(a, b, c, d) then
                    return false
                end
            end
        end
    end
    return true
end

function polyMethods.isPlanar(poly)
    local n = #poly
    for i = 2, n do
        if math.abs(poly[i].z - poly[1].z) > 1e-3 then
            return false
        end
    end
    return true
end

function polyMethods.containsSegment(poly, a, b)
    if not (polyMethods.contains(poly, a) and polyMethods.contains(poly, b)) then
        return false
    end
    local mid = { x = (a.x + b.x) / 2, y = (a.y + b.y) / 2, z = ((a.z or 0) + (b.z or 0)) / 2 }
    return polyMethods.contains(poly, mid)
end

local function translatePolygon(poly, v, sign)
    local out = {}
    for i = 1, #poly do
        local p = poly[i]
        out[i] = vec3(p.x + sign * v.x, p.y + sign * v.y, p.z + sign * (v.z or 0))
    end
    return setmetatable(out, polyMeta)
end

polyMeta.__add = function(a, b)
    if isPolygon(a) and isVec(b) then
        return translatePolygon(a, b, 1)
    end
    error("polygon can only be added to a vector", 2)
end

polyMeta.__sub = function(a, b)
    if isPolygon(a) and isVec(b) then
        return translatePolygon(a, b, -1)
    end
    error("polygon can only be subtracted by a vector", 2)
end

-- ----------------------------------------------------------------------------
-- Quaternions
-- ----------------------------------------------------------------------------

local quatMeta = { __name = "quat" }

local function makeQuat(w, x, y, z)
    return setmetatable({ x = x, y = y, z = z, w = w }, quatMeta)
end

local function isQuat(q)
    return type(q) == "table" and metaOf(q) == quatMeta
end

local function quatNormalized(q)
    local len = sqrt(q.w * q.w + q.x * q.x + q.y * q.y + q.z * q.z)
    if len == 0 then
        return makeQuat(1.0, 0.0, 0.0, 0.0)
    end
    return makeQuat(q.w / len, q.x / len, q.y / len, q.z / len)
end

local function quatMul(a, b)
    return makeQuat(
        a.w * b.w - a.x * b.x - a.y * b.y - a.z * b.z,
        a.w * b.x + a.x * b.w + a.y * b.z - a.z * b.y,
        a.w * b.y - a.x * b.z + a.y * b.w + a.z * b.x,
        a.w * b.z + a.x * b.y - a.y * b.x + a.z * b.w
    )
end

local function quatRotate(q, v)
    local u = vec3(q.x, q.y, q.z)
    local t = cross3(u, v)
    t = vec3(2 * t.x, 2 * t.y, 2 * t.z)
    local ut = cross3(u, t)
    return vec3(v.x + q.w * t.x + ut.x, v.y + q.w * t.y + ut.y, v.z + q.w * t.z + ut.z)
end

local function quatFromAngleAxis(degrees, axis)
    local n = norm3(axis)
    local half = math.rad(degrees) / 2
    local s = sin(half)
    return makeQuat(cos(half), n.x * s, n.y * s, n.z * s)
end

local function quatShortestArc(from, to)
    local a, b = norm3(from), norm3(to)
    local d = dot3(a, b)
    if d >= 1 - 1e-9 then
        return makeQuat(1.0, 0.0, 0.0, 0.0)
    end
    if d <= -1 + 1e-9 then
        local axis = cross3(vec3(1, 0, 0), a)
        if dot3(axis, axis) < 1e-9 then
            axis = cross3(vec3(0, 1, 0), a)
        end
        axis = norm3(axis)
        return makeQuat(0.0, axis.x, axis.y, axis.z)
    end
    local c = cross3(a, b)
    return quatNormalized(makeQuat(1 + d, c.x, c.y, c.z))
end

quatMeta.__index = function(q, key)
    if key == "angle" then
        local n = quatNormalized(q)
        return math.deg(2 * acos(clampNum(n.w, -1, 1)))
    elseif key == "axis" then
        local n = quatNormalized(q)
        local s = sqrt(1 - clampNum(n.w * n.w, 0, 1))
        if s < 1e-9 then
            return vec3(0, 0, 1)
        end
        return vec3(n.x / s, n.y / s, n.z / s)
    end
    return nil
end

quatMeta.__mul = function(a, b)
    if isQuat(a) and isQuat(b) then
        return quatMul(a, b)
    elseif isQuat(a) and isVec3(b) then
        return quatRotate(a, b)
    elseif isQuat(a) and isPolygon(b) then
        local out = {}
        for i = 1, #b do
            out[i] = quatRotate(a, b[i])
        end
        return setmetatable(out, polyMeta)
    end
    error("cannot multiply a quat by a " .. cfxType(b), 2)
end

quatMeta.__unm = function(q)
    return makeQuat(-q.w, -q.x, -q.y, -q.z)
end

quatMeta.__eq = function(a, b)
    return a.w == b.w and a.x == b.x and a.y == b.y and a.z == b.z
end

quatMeta.__len = function(q)
    return sqrt(q.w * q.w + q.x * q.x + q.y * q.y + q.z * q.z)
end

quatMeta.__tostring = function(q)
    return string.format("quat(%.6g, {%.6g, %.6g, %.6g})", q.w, q.x, q.y, q.z)
end

local function quatConstructor(...)
    local n = select("#", ...)
    local a, b, c, d = ...
    if n == 0 then
        return makeQuat(1.0, 0.0, 0.0, 0.0)
    end
    if isQuat(a) then
        return makeQuat(a.w, a.x, a.y, a.z)
    end
    if n >= 4 and type(a) == "number" then
        return makeQuat(a, b, c, d)
    end
    if isVec3(a) and (b == nil or type(b) == "number") then
        return makeQuat(b or 1.0, a.x, a.y, a.z)
    end
    if type(a) == "number" and isVec3(b) then
        return quatFromAngleAxis(a, b)
    end
    if isVec3(a) and isVec3(b) then
        return quatShortestArc(a, b)
    end
    error("quat: unsupported arguments", 2)
end

-- ----------------------------------------------------------------------------
-- each / ipairs
-- ----------------------------------------------------------------------------

local function cfxEach(t)
    local mt = metaOf(t)
    local iter = mt and rawget(mt, "__iter")
    if iter ~= nil then
        return iter(t)
    end
    return next, t, nil
end

local function cfxIpairs(t)
    local mt = metaOf(t)
    local custom = mt and rawget(mt, "__ipairs")
    if custom ~= nil then
        return custom(t)
    end
    return origIpairs(t)
end

-- ----------------------------------------------------------------------------
-- glm
-- ----------------------------------------------------------------------------

local glm = {}

-- Applies `f` to a number or to each component of a vector.
local function mapValue(v, f)
    if type(v) == "number" then
        return f(v)
    end
    if isVec(v) then
        local out = {}
        local n = select("#", Compat.VectorComponents(v))
        local c = { Compat.VectorComponents(v) }
        for i = 1, n do
            out[i] = f(c[i])
        end
        return Compat.vec(table.unpack(out, 1, n))
    end
    error("glm: expected a number or a vector", 3)
end

-- Applies `f` to pairs of numbers; either side may be a vector.
local function zipValue(a, b, f)
    if type(a) == "number" and type(b) == "number" then
        return f(a, b)
    end
    local va, vb = isVec(a), isVec(b)
    if not (va or vb) then
        error("glm: expected numbers or vectors", 3)
    end
    local ca = va and { Compat.VectorComponents(a) } or nil
    local cb = vb and { Compat.VectorComponents(b) } or nil
    local n = math.min(ca and #ca or math.huge, cb and #cb or math.huge)
    local out = {}
    for i = 1, n do
        out[i] = f(ca and ca[i] or a, cb and cb[i] or b)
    end
    return Compat.vec(table.unpack(out, 1, n))
end

function glm.rad(x)
    return mapValue(x, math.rad)
end

function glm.deg(x)
    return mapValue(x, math.deg)
end

function glm.tointeger(x)
    if type(x) ~= "number" then
        return nil
    end
    return math.tointeger(floor(x))
end

function glm.abs(x)
    return mapValue(x, math.abs)
end

function glm.floor(x)
    return mapValue(x, floor)
end

function glm.ceil(x)
    return mapValue(x, ceil)
end

function glm.sign(x)
    return mapValue(x, function(n)
        if n > 0 then
            return 1.0
        elseif n < 0 then
            return -1.0
        end
        return 0.0
    end)
end

function glm.min(a, b, ...)
    local r = zipValue(a, b, math.min)
    for i = 1, select("#", ...) do
        r = zipValue(r, (select(i, ...)), math.min)
    end
    return r
end

function glm.max(a, b, ...)
    local r = zipValue(a, b, math.max)
    for i = 1, select("#", ...) do
        r = zipValue(r, (select(i, ...)), math.max)
    end
    return r
end

function glm.clamp(x, lo, hi)
    return zipValue(zipValue(x, lo, math.max), hi, math.min)
end

function glm.mix(a, b, t)
    local diff = zipValue(b, a, function(p, q) return p - q end)
    local scaled = zipValue(diff, t, function(p, q) return p * q end)
    return zipValue(a, scaled, function(p, q) return p + q end)
end

function glm.dot(a, b)
    local ca, cb = { Compat.VectorComponents(a) }, { Compat.VectorComponents(b) }
    local sum = 0.0
    for i = 1, math.min(#ca, #cb) do
        sum = sum + ca[i] * cb[i]
    end
    return sum
end

function glm.cross(a, b)
    return cross3(a, b)
end

function glm.length(v)
    if type(v) == "number" then
        return math.abs(v)
    end
    return sqrt(glm.dot(v, v))
end

function glm.distance(a, b)
    return glm.length(a - b)
end

function glm.normalize(v)
    local len = glm.length(v)
    if len == 0 then
        return v
    end
    return v / len
end

function glm.up() return vec3(0, 0, 1) end
function glm.forward() return vec3(0, 1, 0) end
function glm.right() return vec3(1, 0, 0) end

function glm.quatEulerAngleZYX(z, y, x)
    local qz = makeQuat(cos(z / 2), 0.0, 0.0, sin(z / 2))
    local qy = makeQuat(cos(y / 2), 0.0, sin(y / 2), 0.0)
    local qx = makeQuat(cos(x / 2), sin(x / 2), 0.0, 0.0)
    return quatMul(quatMul(qz, qy), qx)
end

function glm.rayPicking(camForward, camUp, fov, aspect, near, far, mouseX, mouseY)
    local fwd = norm3(camForward)
    local right = norm3(cross3(fwd, camUp))
    local up = cross3(right, fwd)
    local h = tan(fov / 2)
    local sx, sy = mouseX * h * aspect, mouseY * h
    return norm3(vec3(
        fwd.x + right.x * sx + up.x * sy,
        fwd.y + right.y * sx + up.y * sy,
        fwd.z + right.z * sx + up.z * sy
    ))
end

glm.segment2d = {
    getPoint = function(a, b, t)
        return a + (b - a) * t
    end,
}

glm.polygon = {
    new = newPolygon,
    contains = polyMethods.contains,
    centroid = polyMethods.centroid,
    isConvex = polyMethods.isConvex,
    isSimple = polyMethods.isSimple,
    isPlanar = polyMethods.isPlanar,
    containsSegment = polyMethods.containsSegment,
}

Compat.cfxType = cfxType
Compat.quat = quatConstructor
Compat.each = cfxEach
Compat.cfxIpairs = cfxIpairs
Compat.glm = glm

-- ----------------------------------------------------------------------------
-- Install
-- ----------------------------------------------------------------------------

function Compat.InstallCfxLua()
    if Compat._cfxluaInstalled == true then
        return
    end
    Compat._cfxluaInstalled = true
    _ENV.type = cfxType
    _ENV.ipairs = cfxIpairs
    if _ENV.quat == nil then
        _ENV.quat = quatConstructor
    end
    if _ENV.qua == nil then
        _ENV.qua = quatConstructor
    end
    if _ENV.each == nil then
        _ENV.each = cfxEach
    end
    if _ENV.glm == nil then
        _ENV.glm = glm
    end
end

-- ----------------------------------------------------------------------------
-- Self test
-- ----------------------------------------------------------------------------

function Compat.CfxLuaSelfTest()
    local checks, failures = 0, {}
    local function check(name, cond)
        checks = checks + 1
        if not cond then
            failures[#failures + 1] = name
        end
    end
    local function near(a, b)
        return math.abs(a - b) < 1e-6
    end
    local function nearVec(a, b)
        return near(a.x, b.x) and near(a.y, b.y) and near(a.z, b.z)
    end

    local V = Compat.vector3
    check("type vector2", cfxType(Compat.vector2(1, 2)) == "vector2")
    check("type vector3", cfxType(V(1, 2, 3)) == "vector3")
    check("type vector4", cfxType(Compat.vector4(1, 2, 3, 4)) == "vector4")
    check("type quat", cfxType(quatConstructor()) == "quat")
    check("type plain table", cfxType({}) == "table")
    check("type string", cfxType("a") == "string")
    check("type locked metatable", cfxType(setmetatable({}, { __metatable = "locked" })) == "table")

    local q = quatConstructor(90, V(0, 0, 1))
    check("quat rotate", nearVec(q * V(1, 0, 0), V(0, 1, 0)))
    check("quat angle", near(q.angle, 90))
    check("quat axis", nearVec(q.axis, V(0, 0, 1)))
    check("quat identity", nearVec(quatConstructor() * V(1, 2, 3), V(1, 2, 3)))
    check("quat arc", nearVec(quatConstructor(V(1, 0, 0), V(0, 1, 0)) * V(1, 0, 0), V(0, 1, 0)))
    check("quat xyz,w", quatConstructor(V(0, 0, 0), 1) == quatConstructor())
    check("quat len", near(#q, 1))
    check("quat unm", (-q).w == -q.w)
    check("quat mul", nearVec((q * q) * V(1, 0, 0), V(-1, 0, 0)))
    check("quat tostring", tostring(quatConstructor()) == "quat(1, {0, 0, 0})")

    local half = math.pi / 2
    local e = glm.quatEulerAngleZYX(half, 0, 0)
    check("euler z", nearVec(e * V(1, 0, 0), V(0, 1, 0)))
    local e2 = glm.quatEulerAngleZYX(0.3, 0.4, 0.5)
    local rz = quatConstructor(math.deg(0.3), V(0, 0, 1))
    local ry = quatConstructor(math.deg(0.4), V(0, 1, 0))
    local rx = quatConstructor(math.deg(0.5), V(1, 0, 0))
    check("euler zyx", nearVec(e2 * V(1, 2, 3), (rz * ry * rx) * V(1, 2, 3)))

    local ray = glm.rayPicking(glm.forward(), glm.up(), 1.0, 1.5, 0.1, 100.0, 0, 0)
    check("ray centre", nearVec(ray, glm.forward()))
    local rayR = glm.rayPicking(glm.forward(), glm.up(), 1.0, 1.5, 0.1, 100.0, 1, 0)
    check("ray right", rayR.x > 0 and near(glm.length(rayR), 1))

    local poly = glm.polygon.new({ V(0, 0, 5), V(4, 0, 5), V(4, 4, 5), V(0, 4, 5) })
    check("poly type", getmetatable(poly).__name == "polygon")
    check("poly count", #poly == 4)
    check("poly contains", poly:contains(V(2, 2, 5)))
    check("poly outside", not poly:contains(V(5, 2, 5)))
    check("poly thickness in", poly:contains(V(2, 2, 5.5), 2))
    check("poly thickness out", not poly:contains(V(2, 2, 8), 2))
    check("poly static contains", glm.polygon.contains(poly, V(1, 1, 5)))
    check("poly centroid", nearVec(poly:centroid(), V(2, 2, 5)))
    check("poly convex", poly:isConvex())
    check("poly simple", poly:isSimple())
    check("poly planar", poly:isPlanar())
    check("poly segment", poly:containsSegment(V(1, 1, 5), V(3, 3, 5)))
    check("poly segment out", not poly:containsSegment(V(1, 1, 5), V(9, 9, 5)))
    local concave = glm.polygon.new({ V(0, 0, 0), V(4, 0, 0), V(4, 4, 0), V(2, 1, 0), V(0, 4, 0) })
    check("poly concave", not concave:isConvex() and concave:isSimple())
    local bow = glm.polygon.new({ V(0, 0, 0), V(4, 4, 0), V(4, 0, 0), V(0, 4, 0) })
    check("poly bowtie", not bow:isSimple())
    local tilted = glm.polygon.new({ V(0, 0, 0), V(1, 0, 1), V(1, 1, 0) })
    check("poly not planar", not tilted:isPlanar())
    local moved = poly + V(10, 0, 0)
    check("poly add", moved:contains(V(12, 2, 5)) and #moved == 4)
    check("poly sub", (moved - V(10, 0, 0)):contains(V(2, 2, 5)))
    local turned = quatConstructor(90, V(0, 0, 1)) * poly
    check("quat*polygon", isPolygon(turned) and nearVec(turned[2], V(0, 4, 5)))

    local plain = { a = 1 }
    local seen = 0
    for _ in cfxEach(plain) do
        seen = seen + 1
    end
    check("each plain", seen == 1)
    local custom = setmetatable({}, {
        __iter = function()
            local i = 0
            return function()
                i = i + 1
                if i <= 3 then
                    return i, i * 2
                end
            end
        end,
    })
    local total = 0
    for _, v in cfxEach(custom) do
        total = total + v
    end
    check("each __iter", total == 12)

    local ip = setmetatable({}, {
        __ipairs = function()
            return function(_, i)
                if i < 2 then
                    return i + 1, "x"
                end
            end, nil, 0
        end,
    })
    local cnt = 0
    for _ in cfxIpairs(ip) do
        cnt = cnt + 1
    end
    check("ipairs __ipairs", cnt == 2)
    cnt = 0
    for _ in cfxIpairs({ 1, 2, 3 }) do
        cnt = cnt + 1
    end
    check("ipairs plain", cnt == 3)

    check("tointeger", glm.tointeger(3.7) == 3 and math.type(glm.tointeger(3.7)) == "integer")
    local r = glm.rad(V(180, 90, 0))
    check("rad vector", near(r.x, math.pi) and near(r.y, half) and near(r.z, 0))
    check("deg number", near(glm.deg(math.pi), 180))
    check("clamp", glm.clamp(5, 0, 3) == 3)
    check("mix", near(glm.mix(0, 10, 0.25), 2.5))
    check("mix vec", nearVec(glm.mix(V(0, 0, 0), V(2, 4, 6), 0.5), V(1, 2, 3)))
    check("dot cross", glm.dot(V(1, 0, 0), V(0, 1, 0)) == 0 and nearVec(glm.cross(V(1, 0, 0), V(0, 1, 0)), V(0, 0, 1)))
    check("distance", near(glm.distance(V(0, 0, 0), V(3, 4, 0)), 5))
    check("normalize", near(glm.length(glm.normalize(V(3, 4, 0))), 1))
    check("segment", nearVec(glm.segment2d.getPoint(V(0, 0, 0), V(2, 2, 2), 0.5), V(1, 1, 1)))

    return { ok = #failures == 0, checks = checks, failures = failures }
end
