-- americasm-playermenu client: the menu (M or /menu). The server checks every action.

local Config = PlayerMenuConfig
local allowedActions = {}
local openMenu

local function act(action, args, reopen)
    local res = lib.callback.await("americasm-playermenu:act", action, args or {})
    if type(res) ~= "table" then
        lib.notify({ title = "Menu", description = "The server did not answer.", type = "error" })
        return nil
    end
    if res.message then
        lib.notify({ title = "Menu", description = res.message, type = res.ok and "success" or "error" })
    end
    if reopen then
        reopen()
    end
    return res.ok and res.data or nil
end

local function can(action)
    return allowedActions[action] == true
end

local function show(id, title, options, back)
    if #options == 0 then
        options[1] = { title = "Nothing here", disabled = true }
    end
    lib.registerContext({ id = id, title = title, menu = back, options = options })
    lib.showContext(id)
end

local function playerMenu(p)
    local options = {}
    local function again()
        playerMenu(p)
    end
    if can("players.goto") then
        options[#options + 1] = { title = "Go to player", onSelect = function() act("players.goto", { p.id }, again) end }
    end
    if can("players.bring") then
        options[#options + 1] = { title = "Bring player", onSelect = function() act("players.bring", { p.id }, again) end }
    end
    if can("players.message") then
        options[#options + 1] = {
            title = "Send message",
            onSelect = function()
                lib.inputDialog("Message to " .. p.name, { { type = "input", label = "Message", required = true } }, function(values)
                    if type(values) == "table" and values[1] then
                        act("players.message", { p.id, tostring(values[1]) }, again)
                    end
                end)
            end,
        }
    end
    if can("players.kick") then
        options[#options + 1] = {
            title = "Kick",
            description = "Removes the player from the server",
            onSelect = function()
                lib.inputDialog("Kick " .. p.name, { { type = "input", label = "Reason" } }, function(values)
                    if type(values) == "table" then
                        act("players.kick", { p.id, tostring(values[1] or "") }, function() openMenu() end)
                    end
                end)
            end,
        }
    end
    show("americasm_playermenu_player", ("%s (%d)"):format(p.name, p.id), options, "americasm_playermenu_players")
end

local function playersMenu()
    local list = act("players.list", {}) or {}
    local options = {}
    for _, p in ipairs(list) do
        options[#options + 1] = {
            title = ("%s (%d)%s"):format(p.name, p.id, p.self and " - you" or ""),
            disabled = p.self,
            onSelect = function()
                playerMenu(p)
            end,
        }
    end
    show("americasm_playermenu_players", "Online players", options, "americasm_playermenu_main")
end

local function vehiclesMenu()
    local list = act("vehicles.spawn", {}) or {}
    local options = {}
    for _, v in ipairs(list) do
        options[#options + 1] = {
            title = v.label,
            description = v.class and (v.class .. ", " .. tostring(v.seats or "?") .. " seats") or nil,
            onSelect = function()
                act("vehicles.spawn", { v.model })
            end,
        }
    end
    show("americasm_playermenu_vehicles", "Spawn a vehicle", options, "americasm_playermenu_main")
end

local function worldMenu()
    local options = {}
    if can("world.time") then
        for _, t in ipairs({ { "Morning", 8 }, { "Noon", 12 }, { "Evening", 18 }, { "Night", 23 } }) do
            options[#options + 1] = { title = "Time: " .. t[1], onSelect = function() act("world.time", { t[2], 0 }, worldMenu) end }
        end
        options[#options + 1] = {
            title = "Set exact time",
            onSelect = function()
                lib.inputDialog("Time", {
                    { type = "number", label = "Hour (0-23)", default = 12 },
                    { type = "number", label = "Minute (0-59)", default = 0 },
                }, function(values)
                    if type(values) == "table" then
                        act("world.time", { tonumber(values[1]), tonumber(values[2]) }, worldMenu)
                    end
                end)
            end,
        }
    end
    if can("world.freeze") then
        options[#options + 1] = { title = "Freeze time", onSelect = function() act("world.freeze", { true }, worldMenu) end }
        options[#options + 1] = { title = "Unfreeze time", onSelect = function() act("world.freeze", { false }, worldMenu) end }
    end
    if can("world.weather") then
        for _, w in ipairs(Config.weathers) do
            options[#options + 1] = { title = "Weather: " .. w:sub(1, 1) .. w:sub(2):lower(), onSelect = function() act("world.weather", { w }, worldMenu) end }
        end
    end
    show("americasm_playermenu_world", "Time and weather", options, "americasm_playermenu_main")
end

local function selfMenu()
    local options = {}
    if can("self.heal") then
        options[#options + 1] = { title = "Heal", onSelect = function() act("self.heal", {}, selfMenu) end }
    end
    if can("self.teleport") then
        options[#options + 1] = {
            title = "Teleport to coordinates",
            onSelect = function()
                local x, y, z = GetPlayerCoords()
                lib.inputDialog("Teleport", {
                    { type = "number", label = "X", default = math.floor(x or 0) },
                    { type = "number", label = "Y", default = math.floor(y or 0) },
                    { type = "number", label = "Z", default = math.floor(z or 0) },
                }, function(values)
                    if type(values) == "table" then
                        act("self.teleport", { tonumber(values[1]), tonumber(values[2]), tonumber(values[3]) }, selfMenu)
                    end
                end)
            end,
        }
    end
    show("americasm_playermenu_self", "Myself", options, "americasm_playermenu_main")
end

local function anyIn(section)
    for action in pairs(allowedActions) do
        if action:sub(1, #section + 1) == section .. "." then
            return true
        end
    end
    return false
end

openMenu = function()
    allowedActions = lib.callback.await("americasm-playermenu:allowed") or {}
    local options = {}
    if can("players.list") then
        options[#options + 1] = { title = "Online players", arrow = true, onSelect = playersMenu }
    end
    if can("vehicles.spawn") then
        options[#options + 1] = { title = "Vehicles", arrow = true, onSelect = vehiclesMenu }
    end
    if anyIn("world") then
        options[#options + 1] = { title = "Time and weather", arrow = true, onSelect = worldMenu }
    end
    if anyIn("self") then
        options[#options + 1] = { title = "Myself", arrow = true, onSelect = selfMenu }
    end
    show("americasm_playermenu_main", "Menu", options)
end

RegisterCommand("menu", function()
    CreateThread(openMenu)
end, false)
RegisterCommand("+americasm_playermenu", function()
    CreateThread(openMenu)
end, false)
RegisterCommand("-americasm_playermenu", function() end, false)
RegisterKeyMapping("+americasm_playermenu", "Open the player menu", "keyboard", Config.key)
