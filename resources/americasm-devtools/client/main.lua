-- Developer tools on the client: /coords and /devhud. Both ask the server once whether this
-- player has the ACE devtools.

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

RegisterCommand("devhud", function()
    if not isAllowed() then
        say("You need the ACE permission 'devtools'.")
        return
    end
    hudOn = not hudOn
    say(hudOn and "Dev HUD on (/devhud to hide)." or "Dev HUD off.")
    if hudOn then
        CreateThread(hudLoop)
    end
end, false)
