-- americasm-oxinventory client: `exports.ox_inventory` over the americasm-inventory mirror.

Items = {}

local function localInventory()
    local ok, inv = pcall(function()
        return exports["americasm-inventory"].GetLocalInventory()
    end)
    return ok and type(inv) == "table" and inv or { items = {}, weightGrams = 0, maxWeightGrams = 0 }
end

local function slotList()
    local items = localInventory().items or {}
    local names = {}
    for name, count in pairs(items) do
        if count > 0 then
            names[#names + 1] = name
        end
    end
    table.sort(names)
    local list = {}
    for i, name in ipairs(names) do
        local def = Items[name] or { label = name, weight = 0 }
        list[i] = { name = name, label = def.label, count = items[name], slot = i, metadata = {}, weight = (def.weight or 0) * items[name] }
    end
    return list
end

local function onItems(list)
    if type(list) == "table" then
        Items = list
    end
end
if type(RegisterNetEvent) == "function" then
    RegisterNetEvent("americasm-oxinventory:items", onItems)
else
    AddEventHandler("americasm-oxinventory:items", onItems)
end

local function countOf(item)
    return (localInventory().items or {})[tostring(item):lower()] or 0
end

local function search(kind, items)
    local single = type(items) == "string"
    local wanted = single and { items } or items or {}
    local out = {}
    for _, name in ipairs(wanted) do
        name = tostring(name):lower()
        if kind == "count" then
            out[name] = countOf(name)
        else
            local found = {}
            for _, s in ipairs(slotList()) do
                if s.name == name then
                    found[#found + 1] = s
                end
            end
            out[name] = found
        end
    end
    if single then
        return out[tostring(items):lower()]
    end
    return out
end

local function openStash(id)
    local stash = lib.callback.await("americasm-oxinventory:stash", id)
    if type(stash) ~= "table" then
        lib.notify({ title = "Stash", description = "You can't open this.", type = "error" })
        return
    end
    local options = {}
    for _, s in ipairs(stash.items or {}) do
        options[#options + 1] = {
            title = ("Take %s x%d"):format(s.label or s.name, s.count),
            onSelect = function()
                lib.callback.await("americasm-oxinventory:move", stash.id, s.name, 1, false)
                openStash(id)
            end,
        }
    end
    for _, s in ipairs(slotList()) do
        options[#options + 1] = {
            title = ("Put in %s x%d"):format(s.label or s.name, s.count),
            onSelect = function()
                lib.callback.await("americasm-oxinventory:move", stash.id, s.name, 1, true)
                openStash(id)
            end,
        }
    end
    if #options == 0 then
        options[1] = { title = "Empty", disabled = true }
    end
    lib.registerContext({ id = "americasm_oxinv_stash", title = stash.label or "Stash", options = options })
    lib.showContext("americasm_oxinv_stash")
end

local function openInventory(kind, data)
    if kind == "stash" then
        local id = type(data) == "table" and data.id or data
        if id ~= nil then
            openStash(id)
        end
        return
    end
    pcall(function()
        exports["americasm-inventory"].OpenMenu()
    end)
end

RegisterNetEvent("americasm-oxinventory:open", openInventory)

-- Items with `client = { event = '...' }` or `client = { export = 'res.fn' }` in their definition.
RegisterNetEvent("americasm-oxinventory:useClient", function(name)
    local item = Items[name]
    local spec = item and item.client
    if type(spec) ~= "table" then
        return
    end
    if type(spec.event) == "string" then
        TriggerEvent(spec.event, item)
    end
    if type(spec.export) == "string" then
        local res, fn = spec.export:match("^([^%.]+)%.(.+)$")
        if res then
            pcall(function()
                exports[res][fn](item, { name = name, count = countOf(name) })
            end)
        end
    end
end)

exports("Items", function(name)
    if name ~= nil then
        return Items[tostring(name):lower()]
    end
    return Items
end)
exports("Search", search)
exports("GetItemCount", countOf)
exports("GetPlayerItems", slotList)
exports("GetPlayerWeight", function()
    return localInventory().weightGrams or 0
end)
exports("GetPlayerMaxWeight", function()
    return localInventory().maxWeightGrams or 0
end)
exports("openInventory", openInventory)
exports("closeInventory", function()
    if type(lib.hideContext) == "function" then
        lib.hideContext()
    end
end)
exports("useItem", function(data, cb)
    local name = type(data) == "table" and data.name or data
    if type(name) == "string" then
        TriggerServerEvent("cta:inventory:use", name)
    end
    if type(cb) == "function" then
        cb(data)
    end
end)
exports("displayMetadata", function() end)
exports("getCurrentWeapon", function()
    return nil
end)
exports("setStashTarget", function() end)
exports("weaponWheel", function() end)
