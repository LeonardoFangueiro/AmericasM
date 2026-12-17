-- americasm-compat-framework: ESX-style and QBCore-style objects for converted FiveM resources.
--
-- Imported into each resource that depends on `es_extended` or `qb-core` (the fxmanifest converter
-- adds `@americasm-compat-framework/shared/framework.lua`). It builds `ESX` and `QBCore` in the
-- importing resource's own VM, because functions and objects cannot cross resources here; the
-- player data itself lives in americasm-compat-framework and is reached through plain-value exports.
--
-- Also answers `exports.qbx_core` (Qbox) and defines its `qbx` helpers and client `QBX.PlayerData`
-- (`@qbx_core/modules/lib.lua` and `@qbx_core/modules/playerdata.lua` imports load this file).
--
-- Covered: getSharedObject / GetCoreObject (export and legacy event forms), players, money and
-- accounts, jobs, items, metadata, server callbacks, usable items, commands, notifications and the
-- usual player events. Not covered: menus, ESX.Game/QBCore.Functions spawn helpers, MySQL.

if AmFramework ~= nil then
    return
end

local BRIDGE = "americasm-compat-framework"
local IS_SERVER = type(TriggerClientEvent) == "function"

AmFramework = { BRIDGE = BRIDGE, IS_SERVER = IS_SERVER }

local nativeExports = exports
local nativeAddEventHandler = AddEventHandler
local nativeTriggerEvent = TriggerEvent

local function bridge(name, ...)
    local proxy = nativeExports[BRIDGE]
    return proxy[name](...)
end

local function safeBridge(name, ...)
    local ok, res = pcall(bridge, name, ...)
    if not ok then
        print(("[%s] %s failed: %s"):format(BRIDGE, name, tostring(res)))
        return nil
    end
    return res
end
AmFramework.call = safeBridge

-- Shapes -----------------------------------------------------------------------------------

local ACCOUNT_LABELS = { money = "Cash", bank = "Bank", black_money = "Dirty Money" }

--- Item map `name -> count` from whatever the inventory backend returned.
function AmFramework.itemsMap(items)
    local out = {}
    if type(items) ~= "table" then
        return out
    end
    local list = items.items or items
    for k, v in pairs(list) do
        if type(v) == "number" then
            out[tostring(k)] = v
        elseif type(v) == "table" then
            local id = v.id or v.itemId or v.name
            local count = tonumber(v.qty or v.count or v.amount) or 0
            if id ~= nil and count > 0 then
                out[tostring(id)] = (out[tostring(id)] or 0) + count
            end
        end
    end
    return out
end

function AmFramework.esxJob(job)
    job = job or {}
    return {
        name = job.name or "unemployed",
        label = job.label or job.name or "Unemployed",
        grade = job.grade or 0,
        grade_name = job.grade_name or tostring(job.grade or 0),
        grade_label = job.grade_label or tostring(job.grade or 0),
        grade_salary = job.salary or 0,
        onDuty = job.onduty == true,
    }
end

function AmFramework.qbJob(job)
    job = job or {}
    return {
        name = job.name or "unemployed",
        label = job.label or job.name or "Unemployed",
        payment = job.salary or 0,
        onduty = job.onduty == true,
        isboss = false,
        grade = { level = job.grade or 0, name = job.grade_label or tostring(job.grade or 0) },
    }
end

function AmFramework.esxPlayerData(data)
    data = data or {}
    local money = data.money or {}
    local accounts = {}
    for _, name in ipairs({ "money", "bank", "black_money" }) do
        local key = name == "money" and "cash" or name
        accounts[#accounts + 1] = { name = name, money = money[key] or 0, label = ACCOUNT_LABELS[name] }
    end
    local inventory = {}
    for item, count in pairs(AmFramework.itemsMap(data.items)) do
        inventory[#inventory + 1] = { name = item, count = count, label = item, weight = 0, usable = false, rare = false, canRemove = true }
    end
    table.sort(inventory, function(a, b)
        return a.name < b.name
    end)
    return {
        source = data.source,
        playerId = data.source,
        identifier = data.identifier,
        name = data.name,
        accounts = accounts,
        money = money.cash or 0,
        job = AmFramework.esxJob(data.job),
        inventory = inventory,
        loadout = {},
        metadata = data.metadata or {},
    }
end

function AmFramework.qbPlayerData(data)
    data = data or {}
    local money = data.money or {}
    local items = {}
    local slot = 0
    for item, count in pairs(AmFramework.itemsMap(data.items)) do
        slot = slot + 1
        items[slot] = { name = item, label = item, amount = count, count = count, info = {}, slot = slot, type = "item" }
    end
    local fullName = tostring(data.name or "")
    local space = fullName:find(" ", 1, true)
    local first = space and fullName:sub(1, space - 1) or fullName
    local last = space and fullName:sub(space + 1) or ""
    return {
        source = data.source,
        citizenid = data.identifier,
        license = data.identifier,
        name = data.name,
        money = { cash = money.cash or 0, bank = money.bank or 0, crypto = 0 },
        job = AmFramework.qbJob(data.job),
        gang = { name = "none", label = "No Gang", isboss = false, grade = { level = 0, name = "none" } },
        items = items,
        metadata = data.metadata or {},
        charinfo = { firstname = first, lastname = last },
    }
end

local function countIn(data, item)
    return AmFramework.itemsMap(data and data.items)[tostring(item)] or 0
end

-- Shared objects ---------------------------------------------------------------------------

ESX = ESX or {}
QBCore = QBCore or {}
QBCore.Functions = QBCore.Functions or {}
QBCore.Shared = QBCore.Shared or { Items = {}, Jobs = {}, Gangs = {}, Vehicles = {} }
QBCore.Config = QBCore.Config or {}
QBCore.Commands = QBCore.Commands or {}
QBCore.Players = QBCore.Players or {}

function ESX.GetConfig()
    return {}
end

function ESX.Trace(msg)
    print(("[ESX] %s"):format(tostring(msg)))
end

function ESX.GetItemLabel(item)
    return tostring(item)
end

QBCore.Debug = function(value)
    print(("[QBCore] %s"):format(tostring(value)))
end

-- `exports['es_extended']` / `exports['qb-core']` resolve to these local stand-ins.
local aliasProxies = {
    es_extended = {
        getSharedObject = function()
            return ESX
        end,
    },
    ["qb-core"] = {
        GetCoreObject = function()
            return QBCore
        end,
    },
}
exports = setmetatable({}, {
    __index = function(_, key)
        local alias = aliasProxies[key]
        if alias ~= nil then
            return alias
        end
        return nativeExports[key]
    end,
    __call = function(_, ...)
        return nativeExports(...)
    end,
})

-- Legacy `TriggerEvent('esx:getSharedObject', function(obj) ESX = obj end)`.
TriggerEvent = function(name, ...)
    local first = ...
    if type(first) == "function" then
        if name == "esx:getSharedObject" then
            first(ESX)
            return
        elseif name == "QBCore:GetObject" then
            first(QBCore)
            return
        end
    end
    return nativeTriggerEvent(name, ...)
end

-- Server side --------------------------------------------------------------------------------

if IS_SERVER then
    local nativeRegisterServerCallback = RegisterServerCallback
    local nativeRegisterCommand = RegisterCommand
    local usable = {}
    AmFramework.usable = usable
    local warnedAsync = {}

    local function registerCallback(name, handler)
        if type(nativeRegisterServerCallback) ~= "function" or type(handler) ~= "function" then
            return false
        end
        return nativeRegisterServerCallback(name, function(src, ...)
            local results
            handler(src, function(...)
                results = table.pack(...)
            end, ...)
            if results == nil then
                if not warnedAsync[name] then
                    warnedAsync[name] = true
                    print(("[%s] callback '%s' did not answer before returning; call cb() synchronously"):format(BRIDGE, name))
                end
                return { __amfw = true, n = 0, args = {} }
            end
            return { __amfw = true, n = results.n, args = results }
        end)
    end

    nativeAddEventHandler("amfw:server:useItem", function(src, item)
        local fn = usable[item]
        if fn ~= nil then
            fn(src, item, { name = item, count = 1, amount = 1 })
        end
    end)

    -- xPlayer ------------------------------------------------------------------------------
    local function makeXPlayer(src)
        local data = safeBridge("GetPlayerData", src)
        if data == nil then
            return nil
        end
        local x = AmFramework.esxPlayerData(data)
        x.source = src
        x.playerId = src

        local function refresh()
            local fresh = safeBridge("GetPlayerData", src)
            if fresh ~= nil then
                local shaped = AmFramework.esxPlayerData(fresh)
                x.accounts, x.money, x.job, x.inventory, x.metadata = shaped.accounts, shaped.money, shaped.job, shaped.inventory, shaped.metadata
            end
        end
        local function account(name)
            return name == "money" and "cash" or name
        end

        function x.getName()
            return x.name
        end
        function x.getIdentifier()
            return x.identifier
        end
        function x.getMoney()
            return safeBridge("GetMoney", src, "cash") or 0
        end
        function x.addMoney(amount)
            local ok = safeBridge("AddMoney", src, "cash", amount) == true
            refresh()
            return ok
        end
        function x.removeMoney(amount)
            local ok = safeBridge("RemoveMoney", src, "cash", amount) == true
            refresh()
            return ok
        end
        function x.setMoney(amount)
            local ok = safeBridge("SetMoney", src, "cash", amount) == true
            refresh()
            return ok
        end
        function x.getAccount(name)
            return { name = name, money = safeBridge("GetMoney", src, account(name)) or 0, label = ACCOUNT_LABELS[name] or name }
        end
        function x.getAccounts()
            refresh()
            return x.accounts
        end
        function x.addAccountMoney(name, amount)
            local ok = safeBridge("AddMoney", src, account(name), amount) == true
            refresh()
            return ok
        end
        function x.removeAccountMoney(name, amount)
            local ok = safeBridge("RemoveMoney", src, account(name), amount) == true
            refresh()
            return ok
        end
        function x.setAccountMoney(name, amount)
            local ok = safeBridge("SetMoney", src, account(name), amount) == true
            refresh()
            return ok
        end
        function x.getJob()
            return x.job
        end
        function x.setJob(name, grade)
            local ok = safeBridge("SetJob", src, name, grade) == true
            refresh()
            return ok
        end
        function x.getInventory()
            refresh()
            return x.inventory
        end
        function x.getInventoryItem(item)
            return { name = item, count = safeBridge("GetItemCount", src, item) or 0, label = item, weight = 0 }
        end
        function x.addInventoryItem(item, count)
            local ok = safeBridge("AddItem", src, item, count or 1) == true
            refresh()
            return ok
        end
        function x.removeInventoryItem(item, count)
            local ok = safeBridge("RemoveItem", src, item, count or 1) == true
            refresh()
            return ok
        end
        function x.hasItem(item)
            local count = safeBridge("GetItemCount", src, item) or 0
            if count <= 0 then
                return false, 0
            end
            return { name = item, count = count, label = item }, count
        end
        function x.canCarryItem()
            return true
        end
        function x.get(key)
            return safeBridge("GetMetadata", src, key)
        end
        function x.set(key, value)
            return safeBridge("SetMetadata", src, key, value) == true
        end
        x.getMeta = x.get
        x.setMeta = x.set
        function x.getGroup()
            if type(IsPlayerAceAllowed) == "function" and IsPlayerAceAllowed(src, "command") then
                return "admin"
            end
            return "user"
        end
        function x.showNotification(msg)
            safeBridge("Notify", src, msg, "inform")
        end
        function x.triggerEvent(name, ...)
            TriggerClientEvent(name, src, ...)
        end
        function x.kick(reason)
            if type(DropPlayer) == "function" then
                DropPlayer(src, reason or "Kicked")
            end
        end
        return x
    end

    function ESX.GetPlayerFromId(src)
        src = tonumber(src)
        return src and makeXPlayer(src) or nil
    end

    function ESX.GetPlayerFromIdentifier(identifier)
        local src = safeBridge("GetPlayerByIdentifier", identifier)
        return src and makeXPlayer(src) or nil
    end

    function ESX.GetPlayers()
        return safeBridge("GetPlayers") or {}
    end

    function ESX.GetExtendedPlayers(key, value)
        local out = {}
        for _, src in ipairs(ESX.GetPlayers()) do
            local x = makeXPlayer(src)
            if x ~= nil then
                local keep = key == nil
                    or (key == "job" and x.job.name == value)
                    or (key == "group" and x.getGroup() == value)
                    or (key ~= "job" and key ~= "group" and x[key] == value)
                if keep then
                    out[#out + 1] = x
                end
            end
        end
        return out
    end

    ESX.RegisterServerCallback = registerCallback

    function ESX.RegisterUsableItem(item, fn)
        usable[tostring(item)] = fn
    end

    function ESX.UseItem(src, item)
        return safeBridge("UseItem", src, item) == true
    end

    function ESX.RegisterCommand(name, group, fn, allowConsole)
        local names = type(name) == "table" and name or { name }
        for _, cmd in ipairs(names) do
            nativeRegisterCommand(cmd, function(src, args, raw)
                if (src == 0 or src == nil) and not allowConsole then
                    return
                end
                local x = src and src > 0 and makeXPlayer(src) or nil
                fn(x, args or {}, function(msg)
                    print(("[%s] /%s: %s"):format(BRIDGE, cmd, tostring(msg)))
                end, raw)
            end, group ~= nil and group ~= "user")
        end
    end

    function ESX.GetJobs()
        return {}
    end

    -- QBCore Player -------------------------------------------------------------------------
    local function makeQbPlayer(src)
        local data = safeBridge("GetPlayerData", src)
        if data == nil then
            return nil
        end
        local p = { PlayerData = AmFramework.qbPlayerData(data), Functions = {}, Offline = false }
        local function refresh()
            local fresh = safeBridge("GetPlayerData", src)
            if fresh ~= nil then
                p.PlayerData = AmFramework.qbPlayerData(fresh)
            end
        end
        local F = p.Functions
        function F.UpdatePlayerData()
            refresh()
        end
        function F.GetMoney(kind)
            return safeBridge("GetMoney", src, kind or "cash") or 0
        end
        function F.AddMoney(kind, amount)
            local ok = safeBridge("AddMoney", src, kind or "cash", amount) == true
            refresh()
            return ok
        end
        function F.RemoveMoney(kind, amount)
            local ok = safeBridge("RemoveMoney", src, kind or "cash", amount) == true
            refresh()
            return ok
        end
        function F.SetMoney(kind, amount)
            local ok = safeBridge("SetMoney", src, kind or "cash", amount) == true
            refresh()
            return ok
        end
        function F.SetJob(name, grade)
            local ok = safeBridge("SetJob", src, name, grade) == true
            refresh()
            return ok
        end
        function F.SetJobDuty(onDuty)
            local ok = safeBridge("SetDuty", src, onDuty == true) == true
            refresh()
            return ok
        end
        function F.AddItem(item, amount)
            local ok = safeBridge("AddItem", src, item, amount or 1) == true
            refresh()
            return ok
        end
        function F.RemoveItem(item, amount)
            local ok = safeBridge("RemoveItem", src, item, amount or 1) == true
            refresh()
            return ok
        end
        function F.GetItemByName(item)
            local count = safeBridge("GetItemCount", src, item) or 0
            if count <= 0 then
                return nil
            end
            return { name = item, label = item, amount = count, count = count, info = {} }
        end
        function F.GetItemsByName(item)
            local one = F.GetItemByName(item)
            return one and { one } or {}
        end
        function F.HasItem(item, amount)
            return (safeBridge("GetItemCount", src, item) or 0) >= (tonumber(amount) or 1)
        end
        function F.SetMetaData(key, value)
            local ok = safeBridge("SetMetadata", src, key, value) == true
            refresh()
            return ok
        end
        function F.GetMetaData(key)
            return safeBridge("GetMetadata", src, key)
        end
        function F.Save() end
        function F.Notify(text, kind)
            safeBridge("Notify", src, text, kind or "primary")
        end
        return p
    end

    function QBCore.Functions.GetPlayer(src)
        src = tonumber(src)
        return src and makeQbPlayer(src) or nil
    end

    function QBCore.Functions.GetPlayerByCitizenId(citizenid)
        local src = safeBridge("GetPlayerByIdentifier", citizenid)
        return src and makeQbPlayer(src) or nil
    end
    QBCore.Functions.GetPlayerByLicense = QBCore.Functions.GetPlayerByCitizenId

    function QBCore.Functions.GetPlayers()
        return safeBridge("GetPlayers") or {}
    end

    function QBCore.Functions.GetQBPlayers()
        local out = {}
        for _, src in ipairs(QBCore.Functions.GetPlayers()) do
            out[src] = makeQbPlayer(src)
        end
        return out
    end

    function QBCore.Functions.GetIdentifier(src)
        return type(GetPlayerIdentifier) == "function" and GetPlayerIdentifier(src) or nil
    end

    QBCore.Functions.CreateCallback = registerCallback

    function QBCore.Functions.CreateUseableItem(item, fn)
        usable[tostring(item)] = fn
    end

    function QBCore.Functions.UseItem(src, item)
        return safeBridge("UseItem", src, type(item) == "table" and item.name or item) == true
    end

    function QBCore.Functions.Notify(src, text, kind)
        safeBridge("Notify", src, text, kind or "primary")
    end

    function QBCore.Functions.HasPermission(src, permission)
        return type(IsPlayerAceAllowed) == "function" and IsPlayerAceAllowed(src, tostring(permission or "command")) == true
    end

    function QBCore.Commands.Add(name, _help, _arguments, _argsRequired, fn, permission)
        nativeRegisterCommand(name, function(src, args, raw)
            fn(src, args or {}, raw)
        end, permission ~= nil and permission ~= "user")
    end

    -- Rich player events: handlers get xPlayer / Player objects built in this VM.
    local rich = {}
    AddEventHandler = function(name, handler)
        if name == "esx:playerLoaded" or name == "QBCore:Server:PlayerLoaded" then
            rich[name] = rich[name] or {}
            table.insert(rich[name], handler)
            return { name = name, handler = handler }
        end
        return nativeAddEventHandler(name, handler)
    end

    nativeAddEventHandler("amfw:server:playerLoaded", function(src)
        local esxHandlers = rich["esx:playerLoaded"]
        if esxHandlers ~= nil then
            local x = makeXPlayer(src)
            if x ~= nil then
                for _, h in ipairs(esxHandlers) do
                    h(src, x, false)
                end
            end
        end
        local qbHandlers = rich["QBCore:Server:PlayerLoaded"]
        if qbHandlers ~= nil then
            local p = makeQbPlayer(src)
            if p ~= nil then
                for _, h in ipairs(qbHandlers) do
                    h(p)
                end
            end
        end
    end)
end

-- Client side --------------------------------------------------------------------------------

if not IS_SERVER then
    local nativeTriggerServerCallback = TriggerServerCallback

    QBX = QBX or {}
    QBX.PlayerData = QBX.PlayerData or {}

    ESX.PlayerData = ESX.PlayerData or {}
    ESX.PlayerLoaded = false
    QBCore.PlayerData = QBCore.PlayerData or {}

    local function triggerCallback(name, cb, ...)
        if type(nativeTriggerServerCallback) ~= "function" then
            return
        end
        nativeTriggerServerCallback(name, function(ok, res)
            if not ok then
                print(("[%s] server callback '%s' failed: %s"):format(BRIDGE, tostring(name), tostring(res)))
                return
            end
            if type(cb) ~= "function" then
                return
            end
            if type(res) == "table" and res.__amfw then
                cb(table.unpack(res.args or {}, 1, res.n or 0))
            else
                cb(res)
            end
        end, ...)
    end

    local function onPlayerData(data)
        AmFramework.raw = data
        ESX.PlayerData = AmFramework.esxPlayerData(data)
        ESX.PlayerLoaded = true
        QBCore.PlayerData = AmFramework.qbPlayerData(data)
        QBX.PlayerData = QBCore.PlayerData
    end
    if type(RegisterNetEvent) == "function" then
        RegisterNetEvent("amfw:client:playerData", onPlayerData)
    else
        nativeAddEventHandler("amfw:client:playerData", onPlayerData)
    end

    function ESX.GetPlayerData()
        return ESX.PlayerData
    end

    function ESX.IsPlayerLoaded()
        return ESX.PlayerLoaded
    end

    function ESX.SetPlayerData(key, value)
        ESX.PlayerData[key] = value
    end

    function ESX.ShowNotification(msg)
        if type(ShowNotification) == "function" then
            ShowNotification(tostring(msg))
        end
    end

    function ESX.ShowHelpNotification(msg)
        if type(ShowHelpText) == "function" then
            ShowHelpText(tostring(msg))
        end
    end

    function ESX.SearchInventory(item, count)
        local have = countIn(AmFramework.raw, item)
        if count then
            return have
        end
        return { name = item, count = have, label = item }
    end

    ESX.TriggerServerCallback = triggerCallback

    function QBCore.Functions.GetPlayerData(cb)
        if type(cb) == "function" then
            cb(QBCore.PlayerData)
        end
        return QBCore.PlayerData
    end

    QBCore.Functions.TriggerCallback = triggerCallback

    function QBCore.Functions.Notify(text, _kind)
        if type(text) == "table" then
            text = text.text or text.caption or ""
        end
        if type(ShowNotification) == "function" then
            ShowNotification(tostring(text))
        end
    end

    function QBCore.Functions.HasItem(items, amount)
        amount = tonumber(amount) or 1
        if type(items) == "table" then
            for _, item in pairs(items) do
                if countIn(AmFramework.raw, item) < amount then
                    return false
                end
            end
            return true
        end
        return countIn(AmFramework.raw, items) >= amount
    end
end

-- Qbox (qbx_core) ----------------------------------------------------------------------------
-- `exports.qbx_core:Fn(...)` on both sides, the `qbx` helper table from modules/lib.lua and the
-- client `QBX.PlayerData` from modules/playerdata.lua. Jobs and gangs come from the bridge's single
-- job; a player has no gang ("none").

qbx = qbx or {}
qbx.string = qbx.string or {}
qbx.math = qbx.math or {}
qbx.table = qbx.table or {}
qbx.array = qbx.array or {}

function qbx.string.trim(str)
    str = tostring(str)
    local first = str:find("%S")
    if first == nil then
        return ""
    end
    local last = #str
    while str:sub(last, last):find("%s") do
        last = last - 1
    end
    return str:sub(first, last)
end

function qbx.string.capitalize(str)
    return (tostring(str):gsub("^%l", string.upper))
end

function qbx.math.round(num, decimalPlaces)
    local mult = 10 ^ (decimalPlaces or 0)
    return math.floor(num * mult + 0.5) / mult
end

function qbx.math.isFinite(value)
    return type(value) == "number" and value == value and value ~= math.huge and value ~= -math.huge
end

function qbx.table.size(tbl)
    local n = 0
    for _ in pairs(tbl or {}) do
        n = n + 1
    end
    return n
end

function qbx.table.mapBySubfield(tbl, subfield)
    local out = {}
    for _, v in pairs(tbl or {}) do
        local key = type(v) == "table" and v[subfield] or nil
        if key ~= nil then
            out[key] = out[key] or {}
            table.insert(out[key], v)
        end
    end
    return out
end

function qbx.array.contains(arr, val)
    for _, v in ipairs(arr or {}) do
        if v == val then
            return true
        end
    end
    return false
end

function qbx.getVehiclePlate(vehicle)
    if not vehicle or vehicle == 0 or type(GetVehicleNumberPlateText) ~= "function" then
        return nil
    end
    return qbx.string.trim(GetVehicleNumberPlateText(vehicle) or "")
end

function qbx.generateRandomPlate(pattern)
    pattern = tostring(pattern or "........")
    local out, i = {}, 1
    while i <= #pattern and #out < 8 do
        local ch = pattern:sub(i, i)
        if ch == "^" and i < #pattern then
            i = i + 1
            out[#out + 1] = pattern:sub(i, i)
        elseif ch == "1" then
            out[#out + 1] = tostring(math.random(0, 9))
        elseif ch == "A" then
            out[#out + 1] = string.char(math.random(65, 90))
        elseif ch == "." then
            out[#out + 1] = math.random() < 0.5 and tostring(math.random(0, 9)) or string.char(math.random(65, 90))
        else
            out[#out + 1] = ch
        end
        i = i + 1
    end
    return table.concat(out):upper()
end

function qbx.getCardinalDirection(entity)
    if type(GetEntityHeading) ~= "function" then
        return "North"
    end
    local h = (GetEntityHeading(entity) or 0) % 360
    if h < 45 or h >= 315 then
        return "North"
    elseif h < 135 then
        return "West"
    elseif h < 225 then
        return "South"
    end
    return "East"
end

local function qbxGroups(pd)
    local groups = {}
    if type(pd) ~= "table" then
        return groups
    end
    if pd.job and pd.job.name and pd.job.name ~= "unemployed" then
        groups[pd.job.name] = pd.job.grade and pd.job.grade.level or 0
    end
    if pd.gang and pd.gang.name and pd.gang.name ~= "none" then
        groups[pd.gang.name] = pd.gang.grade and pd.gang.grade.level or 0
    end
    return groups
end

-- filter: "police" | { "police", "ems" } | { police = 2 } (minimum grade).
local function qbxHasGroup(pd, filter, primaryOnly)
    local groups = qbxGroups(pd)
    if primaryOnly then
        local only = {}
        if pd and pd.job and groups[pd.job.name] then
            only[pd.job.name] = groups[pd.job.name]
        end
        if pd and pd.gang and groups[pd.gang.name] then
            only[pd.gang.name] = groups[pd.gang.name]
        end
        groups = only
    end
    if type(filter) == "string" then
        local grade = groups[filter]
        return grade ~= nil, grade
    end
    if type(filter) == "table" then
        for k, v in pairs(filter) do
            if type(k) == "number" then
                if groups[v] ~= nil then
                    return true, groups[v]
                end
            elseif groups[k] ~= nil and groups[k] >= (tonumber(v) or 0) then
                return true, groups[k]
            end
        end
    end
    return false
end
AmFramework.qbxHasGroup = qbxHasGroup

local function vehiclesBy(field)
    return function(_)
        local out = {}
        for name, v in pairs(QBCore.Shared.Vehicles or {}) do
            if field == "hash" then
                local hash = v.hash or (type(GetHashKey) == "function" and GetHashKey(name)) or name
                out[hash] = v
            else
                out[name] = v
            end
        end
        return out
    end
end

local qbxApi = {
    GetCoreVersion = function()
        return "1.24.1-americasm"
    end,
    GetJobs = function()
        return QBCore.Shared.Jobs or {}
    end,
    GetJob = function(name)
        return (QBCore.Shared.Jobs or {})[name]
    end,
    GetGangs = function()
        return QBCore.Shared.Gangs or {}
    end,
    GetGang = function(name)
        return (QBCore.Shared.Gangs or {})[name]
    end,
    GetVehiclesByName = vehiclesBy("name"),
    GetVehiclesByHash = vehiclesBy("hash"),
    GetWeapons = function()
        return QBCore.Shared.Weapons or {}
    end,
    GetLocations = function()
        return QBCore.Shared.Locations or {}
    end,
}

if IS_SERVER then
    local function resolveSource(id)
        if type(id) == "number" then
            return id
        end
        local n = tonumber(id)
        if n ~= nil then
            return n
        end
        return safeBridge("GetPlayerByIdentifier", id)
    end
    local function playerData(id)
        local src = resolveSource(id)
        local data = src and safeBridge("GetPlayerData", src)
        return src, data and AmFramework.qbPlayerData(data) or nil
    end
    local function moneyCall(op)
        return function(id, kind, amount, _reason)
            local src = resolveSource(id)
            if src == nil then
                return false
            end
            return safeBridge(op, src, kind or "cash", amount) == true
        end
    end

    qbxApi.GetPlayer = function(id)
        local src = resolveSource(id)
        return src and QBCore.Functions.GetPlayer(src) or nil
    end
    qbxApi.GetPlayerByCitizenId = QBCore.Functions.GetPlayerByCitizenId
    qbxApi.GetPlayerByLicense = QBCore.Functions.GetPlayerByCitizenId
    qbxApi.GetPlayerByUserId = function()
        return nil
    end
    qbxApi.GetPlayerByPhone = function()
        return nil
    end
    qbxApi.GetOfflinePlayer = function()
        return nil
    end
    qbxApi.GetSource = function(identifier)
        return safeBridge("GetPlayerByIdentifier", identifier) or 0
    end
    qbxApi.GetPlayers = QBCore.Functions.GetPlayers
    qbxApi.GetQBPlayers = QBCore.Functions.GetQBPlayers
    qbxApi.GetPlayersData = function()
        local out = {}
        for _, src in ipairs(QBCore.Functions.GetPlayers()) do
            local _, pd = playerData(src)
            out[#out + 1] = pd
        end
        return out
    end
    qbxApi.Notify = function(src, text, kind, duration)
        if type(text) == "table" then
            text = text.text or text.description or text.title or ""
        end
        QBCore.Functions.Notify(src, text, kind, duration)
    end
    qbxApi.GetMoney = function(id, kind)
        local src = resolveSource(id)
        return src and safeBridge("GetMoney", src, kind or "cash") or 0
    end
    qbxApi.AddMoney = moneyCall("AddMoney")
    qbxApi.RemoveMoney = moneyCall("RemoveMoney")
    qbxApi.SetMoney = moneyCall("SetMoney")
    qbxApi.SetMetadata = function(id, key, value)
        local src = resolveSource(id)
        return src ~= nil and safeBridge("SetMetadata", src, key, value) == true
    end
    qbxApi.GetMetadata = function(id, key)
        local src = resolveSource(id)
        return src and safeBridge("GetMetadata", src, key) or nil
    end
    qbxApi.HasGroup = function(src, filter)
        local _, pd = playerData(src)
        return qbxHasGroup(pd, filter, false)
    end
    qbxApi.HasPrimaryGroup = function(src, filter)
        local _, pd = playerData(src)
        return qbxHasGroup(pd, filter, true)
    end
    qbxApi.GetGroups = function(src)
        local _, pd = playerData(src)
        return qbxGroups(pd)
    end
    qbxApi.IsGradeBoss = function()
        return false
    end
    qbxApi.SetPlayerPrimaryJob = function(id, name)
        local src = resolveSource(id)
        local _, pd = playerData(src)
        local grade = pd and pd.job and pd.job.name == name and pd.job.grade.level or 0
        return src ~= nil and safeBridge("SetJob", src, name, grade) == true
    end
    qbxApi.AddPlayerToJob = function(id, name, grade)
        local src = resolveSource(id)
        return src ~= nil and safeBridge("SetJob", src, name, tonumber(grade) or 0) == true
    end
    qbxApi.RemovePlayerFromJob = function(id, name)
        local src = resolveSource(id)
        local _, pd = playerData(src)
        if src == nil or not pd or pd.job.name ~= name then
            return false
        end
        return safeBridge("SetJob", src, "unemployed", 0) == true
    end
    qbxApi.SetJob = qbxApi.AddPlayerToJob
    qbxApi.SetJobDuty = function(id, onDuty)
        local src = resolveSource(id)
        return src ~= nil and safeBridge("SetDuty", src, onDuty == true) == true
    end
    qbxApi.GetDutyCountJob = function(name)
        local count, list = 0, {}
        for _, src in ipairs(QBCore.Functions.GetPlayers()) do
            local _, pd = playerData(src)
            if pd and pd.job.name == name and pd.job.onduty then
                count = count + 1
                list[#list + 1] = src
            end
        end
        return count, list
    end
    qbxApi.GetDutyCountType = function()
        return 0, {}
    end
    qbxApi.IsWhitelisted = function(src)
        return QBCore.Functions.HasPermission(src, "command")
    end
    qbxApi.IsPlayerBanned = function()
        return false
    end
    qbxApi.CreateUseableItem = QBCore.Functions.CreateUseableItem
    qbxApi.CanUseItem = function(item)
        return AmFramework.usable ~= nil and AmFramework.usable[tostring(item)] or nil
    end
    qbxApi.UseItem = QBCore.Functions.UseItem
    qbxApi.Login = function()
        return false
    end
    qbxApi.Logout = function() end
else
    qbxApi.GetPlayerData = function()
        return QBX.PlayerData
    end
    qbxApi.Notify = function(text, kind, duration)
        QBCore.Functions.Notify(text, kind, duration)
    end
    qbxApi.HasGroup = function(filter)
        return qbxHasGroup(QBX.PlayerData, filter, false)
    end
    qbxApi.HasPrimaryGroup = function(filter)
        return qbxHasGroup(QBX.PlayerData, filter, true)
    end
    qbxApi.GetGroups = function()
        return qbxGroups(QBX.PlayerData)
    end
    qbxApi.HasItem = QBCore.Functions.HasItem
end

-- `exports.qbx_core:Fn(a)` passes the proxy as `self`; `exports.qbx_core.Fn(a)` does not.
local qbxProxy = {}
for name, fn in pairs(qbxApi) do
    qbxProxy[name] = function(first, ...)
        if first == qbxProxy then
            return fn(...)
        end
        return fn(first, ...)
    end
end
aliasProxies.qbx_core = qbxProxy
