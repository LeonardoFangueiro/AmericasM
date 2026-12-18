-- americasm-playermenu server: permission checks and the actions themselves.

local Config = PlayerMenuConfig
local known = {}
for _, a in ipairs(Config.actions) do
    known[a] = true
end

local function finite(n)
    return type(n) == "number" and n == n and n ~= math.huge and n ~= -math.huge
end

local function allowed(src, action)
    if not known[action] then
        return false
    end
    if Config.everyone[action] then
        return true
    end
    local section = action:match("^([^.]+)%.")
    return lib.isAllowed(src, "menu." .. action) or lib.isAllowed(src, "menu." .. section) or lib.isAllowed(src, "menu.all")
end

local function allowedSet(src)
    local out = {}
    for _, a in ipairs(Config.actions) do
        if allowed(src, a) then
            out[a] = true
        end
    end
    return out
end

local function playerName(id)
    if type(GetPlayerCharacterName) == "function" then
        local ok, name = pcall(GetPlayerCharacterName, id)
        if ok and type(name) == "string" and name ~= "" then
            return name
        end
    end
    return "Player " .. tostring(id)
end

local function online(id)
    id = math.tointeger(tonumber(id))
    if id == nil then
        return nil
    end
    for _, p in ipairs(GetPlayers()) do
        if tonumber(p) == id then
            return id
        end
    end
    return nil
end

local function cleanText(text, max)
    if type(text) ~= "string" then
        return nil
    end
    text = text:gsub("[%c]", " "):sub(1, max)
    return text ~= "" and text or nil
end

local function log(src, action, detail)
    print(("[playermenu] %s (%d) %s %s"):format(playerName(src), src, action, detail or ""))
end

local handlers = {}

handlers["players.list"] = function(src)
    local list = {}
    for _, p in ipairs(GetPlayers()) do
        local id = tonumber(p)
        list[#list + 1] = { id = id, name = playerName(id), self = id == src }
    end
    table.sort(list, function(a, b)
        return a.id < b.id
    end)
    return true, nil, list
end

handlers["players.goto"] = function(src, args)
    local target = online(args[1])
    if target == nil or target == src then
        return false, "That player is not online."
    end
    local x, y, z = GetPlayerCoords(target)
    if not finite(x) then
        return false, "That player is not in the world yet."
    end
    SetPlayerCoords(src, x + 1.5, y, z)
    log(src, "goto", tostring(target))
    return true, "Teleported to " .. playerName(target) .. "."
end

handlers["players.bring"] = function(src, args)
    local target = online(args[1])
    if target == nil or target == src then
        return false, "That player is not online."
    end
    local x, y, z = GetPlayerCoords(src)
    if not finite(x) then
        return false, "You are not in the world yet."
    end
    SetPlayerCoords(target, x + 1.5, y, z)
    log(src, "bring", tostring(target))
    return true, "Brought " .. playerName(target) .. "."
end

handlers["players.message"] = function(src, args)
    local target = online(args[1])
    local text = cleanText(args[2], Config.maxMessage)
    if target == nil or text == nil then
        return false, "Pick an online player and write a message."
    end
    lib.notify({ title = "Message from " .. playerName(src), description = text, type = "inform" }, target)
    return true, "Message sent."
end

handlers["players.kick"] = function(src, args)
    local target = online(args[1])
    if target == nil or target == src then
        return false, "That player is not online."
    end
    local reason = cleanText(args[2], Config.maxReason) or "Kicked"
    log(src, "kick", tostring(target) .. " " .. reason)
    DropPlayer(target, reason)
    return true, "Kicked " .. tostring(target) .. "."
end

handlers["vehicles.spawn"] = function(src, args)
    if args[1] == nil then
        local ok, list = pcall(function()
            return exports["americasm-vehicles"]:listModels()
        end)
        return ok, ok and nil or "The vehicle list is not available.", ok and list or nil
    end
    if type(args[1]) ~= "string" or #args[1] > 48 then
        return false, "Unknown vehicle."
    end
    local ok, res = pcall(function()
        return exports["americasm-vehicles"]:spawnPlayerVehicle(src, args[1])
    end)
    if not ok or type(res) ~= "table" or not res.ok then
        return false, "Spawn failed: " .. tostring(ok and type(res) == "table" and res.error or res)
    end
    return true, "Spawned " .. tostring(res.label) .. "."
end

handlers["world.time"] = function(src, args)
    local h, m = math.tointeger(tonumber(args[1])), math.tointeger(tonumber(args[2] or 0))
    if h == nil or m == nil or h < 0 or h > 23 or m < 0 or m > 59 then
        return false, "Time must be 0-23 hours and 0-59 minutes."
    end
    SetWorldTime(h, m)
    log(src, "time", ("%02d:%02d"):format(h, m))
    return true, ("Time set to %02d:%02d."):format(h, m)
end

handlers["world.freeze"] = function(src, args)
    local on = args[1] == true
    FreezeWorldTime(on)
    log(src, "freeze", tostring(on))
    return true, on and "Time frozen." or "Time runs again."
end

handlers["world.weather"] = function(src, args)
    local name = type(args[1]) == "string" and args[1]:upper() or nil
    local valid = false
    for _, w in ipairs(Config.weathers) do
        valid = valid or w == name
    end
    if not valid then
        return false, "Unknown weather."
    end
    SetWorldWeather(name)
    log(src, "weather", name)
    return true, "Weather set to " .. name .. "."
end

handlers["self.heal"] = function(src)
    local max = type(GetPedMaxHealth) == "function" and tonumber(GetPedMaxHealth(src)) or 100
    SetPlayerHealth(src, max or 100)
    return true, "Healed."
end

handlers["self.teleport"] = function(src, args)
    local x, y, z = tonumber(args[1]), tonumber(args[2]), tonumber(args[3])
    local lim = Config.maxCoord
    if not (finite(x) and finite(y) and finite(z)) or math.abs(x) > lim or math.abs(y) > lim or z < -500 or z > 5000 then
        return false, "Coordinates must be numbers within the map."
    end
    SetPlayerCoords(src, x, y, z)
    log(src, "teleport", ("%.1f %.1f %.1f"):format(x, y, z))
    return true, "Teleported."
end

local function act(src, action, args)
    src = math.tointeger(tonumber(src))
    if src == nil or type(action) ~= "string" or handlers[action] == nil then
        return { ok = false, message = "Unknown action." }
    end
    if not allowed(src, action) then
        return { ok = false, message = "You don't have permission for that." }
    end
    local ok, message, data = handlers[action](src, type(args) == "table" and args or {})
    return { ok = ok == true, message = message, data = data }
end

exports("GetAllowed", allowedSet)
exports("Act", act)

lib.callback.register("americasm-playermenu:allowed", function(src)
    return allowedSet(src)
end)

lib.callback.register("americasm-playermenu:act", function(src, action, args)
    if not lib.throttle("playermenu:act", src, 6, 2) then
        return { ok = false, message = "Slow down." }
    end
    return act(src, action, args)
end)
