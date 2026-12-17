-- Developer tools: who may use them. Grant with `add_ace group.admin devtools allow` (or to a
-- single identifier) in server.cfg.

local function isAllowed(src)
    local pid = math.tointeger(tonumber(src))
    if pid == nil then
        return false
    end
    if pid == 0 then
        return true
    end
    if type(IsPlayerAceAllowed) == "function" and IsPlayerAceAllowed(pid, "devtools") then
        return true
    end
    return type(lib) == "table" and type(lib.isAllowed) == "function" and lib.isAllowed(pid, "devtools") == true
end

exports("IsAllowed", isAllowed)

if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
    lib.callback.register("americasm-devtools:allowed", function(src)
        if not lib.throttle("devtools:allowed", src, 5, 1) then
            return false
        end
        return isAllowed(src)
    end)
end

-- World clock and weather for testing. Every change is logged with who made it.
local WEATHERS = {
    CLEAR = true, EXTRASUNNY = true, CLOUDS = true, OVERCAST = true, RAIN = true,
    THUNDER = true, FOGGY = true, SMOG = true, CLEARING = true,
}

local function setTime(src, hour, minute)
    if not isAllowed(src) then
        return false, "no permission"
    end
    local h, m = math.tointeger(tonumber(hour)), math.tointeger(tonumber(minute or 0))
    if h == nil or m == nil or h < 0 or h > 23 or m < 0 or m > 59 then
        return false, "use an hour 0-23 and a minute 0-59"
    end
    if SetWorldTime(h, m) ~= true then
        return false, "the server refused that time"
    end
    print(("[devtools] player %s set the time to %02d:%02d"):format(tostring(src), h, m))
    return true, ("%02d:%02d"):format(h, m)
end

local function setWeather(src, name)
    if not isAllowed(src) then
        return false, "no permission"
    end
    local w = string.upper(tostring(name or ""))
    if not WEATHERS[w] then
        return false, "unknown weather; try CLEAR, EXTRASUNNY, CLOUDS, OVERCAST, RAIN, THUNDER, FOGGY"
    end
    if SetWorldWeather(w) == false then
        return false, "the server refused that weather"
    end
    print(("[devtools] player %s set the weather to %s"):format(tostring(src), w))
    return true, w
end

exports("SetTime", setTime)
exports("SetWeather", setWeather)

if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
    lib.callback.register("americasm-devtools:setTime", function(src, hour, minute)
        if not lib.throttle("devtools:world", src, 5, 1) then
            return { ok = false, msg = "slow down" }
        end
        local ok, msg = setTime(src, hour, minute)
        return { ok = ok, msg = msg }
    end)
    lib.callback.register("americasm-devtools:setWeather", function(src, name)
        if not lib.throttle("devtools:world", src, 5, 1) then
            return { ok = false, msg = "slow down" }
        end
        local ok, msg = setWeather(src, name)
        return { ok = ok, msg = msg }
    end)
end
