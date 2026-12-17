-- Developer tools on the client: /coords, /devhud, /devtime, /devweather, /devbag and the
-- /devtools menu. They ask the server once whether this player has the ACE devtools.

local allowed = nil
local hudOn = false

local function say(msg)
    print("[devtools] " .. msg)
    TriggerEvent("cta:ui:chatMessage", "Devtools", msg)
end

local function isAllowed()
    if allowed == nil then
        allowed = lib.callback.await("americasm-devtools:allowed") == true
    end
    return allowed
end

local function round2(n)
    return math.floor((tonumber(n) or 0.0) * 100.0 + 0.5) / 100.0
end

local function num(n)
    return string.format("%.2f", round2(n))
end

local function formatCoords(x, y, z, heading)
    local h = num(heading or 0.0)
    return {
        vector3 = string.format("vector3(%s, %s, %s)", num(x), num(y), num(z)),
        vector4 = string.format("vector4(%s, %s, %s, %s)", num(x), num(y), num(z), h),
        heading = h,
        json = string.format('{"x":%s,"y":%s,"z":%s,"heading":%s}', num(x), num(y), num(z), h),
    }
end

exports("FormatCoords", formatCoords)
exports("IsHudOn", function()
    return hudOn
end)

local function myPosition()
    local x, y, z = GetPlayerCoords()
    if x == nil then
        return nil
    end
    -- GetPlayerHeading is in radians; scripts (and FiveM) use degrees 0..360.
    local rad = type(GetPlayerHeading) == "function" and tonumber(GetPlayerHeading()) or 0.0
    return x, y, z, math.deg(rad or 0.0) % 360.0
end

RegisterCommand("coords", function()
    if not isAllowed() then
        say("You need the ACE permission 'devtools'.")
        return
    end
    local x, y, z, h = myPosition()
    if x == nil then
        say("Position unavailable.")
        return
    end
    local f = formatCoords(x, y, z, h)
    say(f.vector3)
    say(f.vector4)
    say("heading " .. f.heading)
end, false)

local function carLines()
    local net = type(GetPlayerVehicle) == "function" and GetPlayerVehicle() or nil
    net = math.tointeger(tonumber(net))
    if net == nil or net <= 0 or type(GetVehicleState) ~= "function" then
        return {}
    end
    local st = GetVehicleState(net)
    if type(st) ~= "table" then
        return { "car net " .. net }
    end
    local lines = {
        string.format("car net %d  model %s", net, tostring(st.model)),
        string.format("speed %.1f m/s  gear %s  engine %s  lights %s",
            tonumber(st.speed) or 0.0, tostring(st.gear), tostring(st.engine_on), tostring(st.lights)),
    }
    local plate = type(GetStateBag) == "function" and GetStateBag("entity:" .. net, "veh:plate") or nil
    if plate ~= nil then
        lines[#lines + 1] = "plate " .. tostring(plate)
    end
    return lines
end

local function drawLine(text, y)
    SetTextFont(4)
    SetTextScale(0.0, 0.32)
    SetTextColour(255, 255, 255, 230)
    SetTextOutline()
    BeginTextCommandDisplayText("STRING")
    AddTextComponentString(text)
    EndTextCommandDisplayText(0.012, y)
end

local function hudLoop()
    while hudOn do
        local x, y, z, h = myPosition()
        local lines = {}
        if x ~= nil then
            local f = formatCoords(x, y, z, h)
            lines[1] = f.vector4
        end
        for _, l in ipairs(carLines()) do
            lines[#lines + 1] = l
        end
        for i, text in ipairs(lines) do
            drawLine(text, 0.30 + (i - 1) * 0.028)
        end
        Wait(0)
    end
end

local function toggleHud()
    hudOn = not hudOn
    say(hudOn and "Dev HUD on (/devhud to hide)." or "Dev HUD off.")
    if hudOn then
        CreateThread(hudLoop)
    end
end

RegisterCommand("devhud", function()
    if not isAllowed() then
        say("You need the ACE permission 'devtools'.")
        return
    end
    toggleHud()
end, false)

local function needAllowed()
    if isAllowed() then
        return true
    end
    say("You need the ACE permission 'devtools'.")
    return false
end

local function askServer(name, ...)
    local res, err = lib.callback.await(name, ...)
    if type(res) ~= "table" then
        say("Not done: " .. tostring(err or "no answer"))
        return
    end
    say((res.ok and "Done: " or "Not done: ") .. tostring(res.msg))
end

RegisterCommand("devtime", function(_, args)
    if not needAllowed() then
        return
    end
    if args[1] == nil then
        say("Use /devtime <hour> [minute], for example /devtime 22 30.")
        return
    end
    askServer("americasm-devtools:setTime", args[1], args[2] or 0)
end, false)

RegisterCommand("devweather", function(_, args)
    if not needAllowed() then
        return
    end
    if args[1] == nil then
        say("Use /devweather <name>: CLEAR, EXTRASUNNY, CLOUDS, OVERCAST, RAIN, THUNDER, FOGGY.")
        return
    end
    askServer("americasm-devtools:setWeather", args[1])
end, false)

--- Turns a state bag value into one line of text (JSON-like for tables, keys sorted).
local function describe(value, depth)
    depth = depth or 0
    if type(value) == "string" then
        return string.format("%q", value)
    end
    if type(value) ~= "table" then
        return tostring(value)
    end
    if depth >= 4 then
        return "{...}"
    end
    local n = #value
    local parts = {}
    if n > 0 then
        for i = 1, math.min(n, 50) do
            parts[#parts + 1] = describe(value[i], depth + 1)
        end
        return "[" .. table.concat(parts, ",") .. "]"
    end
    local keys = {}
    for k in pairs(value) do
        keys[#keys + 1] = k
    end
    table.sort(keys, function(a, b) return tostring(a) < tostring(b) end)
    for i = 1, math.min(#keys, 50) do
        local k = keys[i]
        parts[#parts + 1] = string.format("%q", tostring(k)) .. ":" .. describe(value[k], depth + 1)
    end
    return "{" .. table.concat(parts, ",") .. "}"
end
exports("Describe", function(value)
    return describe(value)
end)

RegisterCommand("devbag", function(_, args)
    if not needAllowed() then
        return
    end
    local bag, key = args[1], args[2]
    if bag == nil or key == nil then
        say("Use /devbag <bag> <key>, for example /devbag player:1 admin:noclip.")
        return
    end
    say(bag .. " " .. key .. " = " .. describe(GetStateBag(bag, key)))
end, false)

local function printCoords()
    local x, y, z, h = myPosition()
    if x == nil then
        say("Position unavailable.")
        return
    end
    local f = formatCoords(x, y, z, h)
    say(f.vector3)
    say(f.vector4)
end

RegisterCommand("devtools", function()
    if not needAllowed() then
        return
    end
    local times = {}
    for _, t in ipairs({ { "Morning", 7 }, { "Noon", 12 }, { "Evening", 19 }, { "Night", 23 } }) do
        times[#times + 1] = {
            title = t[1] .. string.format(" (%02d:00)", t[2]),
            onSelect = function() askServer("americasm-devtools:setTime", t[2], 0) end,
        }
    end
    local weathers = {}
    for _, w in ipairs({ "CLEAR", "EXTRASUNNY", "CLOUDS", "OVERCAST", "RAIN", "THUNDER", "FOGGY" }) do
        weathers[#weathers + 1] = {
            title = w:sub(1, 1) .. w:sub(2):lower(),
            onSelect = function() askServer("americasm-devtools:setWeather", w) end,
        }
    end
    lib.registerContext({ id = "americasm_devtools_time", title = "Time", menu = "americasm_devtools", options = times })
    lib.registerContext({ id = "americasm_devtools_weather", title = "Weather", menu = "americasm_devtools", options = weathers })
    lib.registerContext({
        id = "americasm_devtools",
        title = "Developer tools",
        options = {
            { title = "Print my coordinates", description = "vector3 and vector4 in chat and F8", onSelect = printCoords },
            {
                title = hudOn and "Hide the dev HUD" or "Show the dev HUD",
                description = "Live position, heading and car",
                onSelect = toggleHud,
            },
            { title = "Time", menu = "americasm_devtools_time", arrow = true },
            { title = "Weather", menu = "americasm_devtools_weather", arrow = true },
            { title = "State bags", description = "Type /devbag <bag> <key>", disabled = true },
        },
    })
    lib.showContext("americasm_devtools")
end, false)
