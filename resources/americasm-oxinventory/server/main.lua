-- americasm-oxinventory: `exports.ox_inventory` over americasm-inventory.
--
-- A number is a player (their americasm-inventory), a string is a stash kept here. Items carry no
-- metadata: one stack per item name, slots are numbered by item name order.

local INV = "americasm-inventory"
local KVP_PREFIX = "stash:"
local MAX_STASHES = 4096
local MAX_STASH_ITEMS = 256

Items = {}
local stashes = {}
local stashCount = 0
local hooks, nextHookId = {}, 1

local function inv(name, ...)
    return exports[INV][name](...)
end

local function safeInv(name, ...)
    local ok, res = pcall(inv, name, ...)
    if not ok then
        print(("[americasm-oxinventory] %s.%s failed: %s"):format(INV, name, tostring(res)))
        return nil
    end
    return res
end

local function toCount(v, default)
    local n = tonumber(v)
    if n == nil then
        return default
    end
    n = math.floor(n)
    if n < 1 or n > 100000 then
        return nil
    end
    return n
end

-- Items ------------------------------------------------------------------------------------

local function oxItem(name, def)
    return {
        name = name,
        label = def.label or name,
        weight = def.weightGrams or def.weight or 0,
        stack = def.stackable ~= false and def.stack ~= false,
        close = def.close ~= false,
        description = def.description,
        consume = def.consume,
        server = def.server,
        client = def.client,
        usable = def.usable == true or def.server ~= nil or def.client ~= nil,
        degrade = tonumber(def.degrade),
    }
end

local function toInventoryDef(item)
    return {
        label = item.label,
        weight = item.weight,
        stack = item.stack,
        description = item.description,
        usable = item.usable,
        degrade = item.degrade,
    }
end

local function registerItems(list)
    local defs = {}
    for name, def in pairs(list or {}) do
        if type(name) == "string" and type(def) == "table" then
            local key = name:lower()
            local item = oxItem(key, def)
            Items[key] = item
            defs[key] = toInventoryDef(item)
        end
    end
    local res = safeInv("RegisterItems", defs) or { ok = false, errors = { "americasm-inventory is not running" } }
    for _, err in ipairs(res.errors or {}) do
        print("[americasm-oxinventory] item not registered: " .. tostring(err))
    end
    if type(TriggerClientEvent) == "function" then
        TriggerClientEvent("americasm-oxinventory:items", -1, Items)
    end
    return res
end

local function loadItems()
    for name, def in pairs(safeInv("GetItemDefs") or {}) do
        if Items[name] == nil then
            Items[name] = oxItem(name, def)
        end
    end
    registerItems(OxItems or {})
end

-- Stashes ----------------------------------------------------------------------------------

local function encodeItems(items)
    local parts = {}
    for name, count in pairs(items) do
        parts[#parts + 1] = name .. "=" .. count
    end
    table.sort(parts)
    return table.concat(parts, ";")
end

local function decodeItems(text)
    local items = {}
    for name, count in tostring(text or ""):gmatch("([%w_]+)=(%d+)") do
        items[name] = tonumber(count)
    end
    return items
end

local function saveStash(stash)
    if type(SetResourceKvp) == "function" then
        pcall(SetResourceKvp, KVP_PREFIX .. stash.id, encodeItems(stash.items))
    end
end

local function getStash(id)
    return stashes[id]
end

-- `owner = true` stashes get one copy per owner, stored as "<id>:<owner>".
local function ownedStash(template, owner)
    local key = template.id .. ":" .. tostring(owner)
    local stash = stashes[key]
    if stash ~= nil then
        return stash
    end
    if stashCount >= MAX_STASHES then
        return nil
    end
    stash = {
        id = key, label = template.label, slots = template.slots, maxWeight = template.maxWeight,
        groups = template.groups, items = {}, type = "stash",
    }
    if type(GetResourceKvpString) == "function" then
        local ok, text = pcall(GetResourceKvpString, KVP_PREFIX .. key)
        if ok and text then
            stash.items = decodeItems(text)
        end
    end
    stashes[key] = stash
    stashCount = stashCount + 1
    return stash
end

local function registerStash(id, label, slots, maxWeight, owner, groups)
    if type(id) ~= "string" and type(id) ~= "number" then
        return
    end
    id = tostring(id)
    if #id == 0 or #id > 64 then
        return
    end
    local stash = stashes[id]
    if stash == nil then
        if stashCount >= MAX_STASHES then
            print("[americasm-oxinventory] too many stashes; '" .. id .. "' not registered")
            return
        end
        stash = { id = id, items = {}, type = "stash" }
        stashes[id] = stash
        stashCount = stashCount + 1
        if type(GetResourceKvpString) == "function" then
            local ok, text = pcall(GetResourceKvpString, KVP_PREFIX .. id)
            if ok and text then
                stash.items = decodeItems(text)
            end
        end
    end
    stash.label = tostring(label or id)
    stash.slots = math.max(1, math.min(tonumber(slots) or 50, MAX_STASH_ITEMS))
    stash.maxWeight = math.max(0, tonumber(maxWeight) or 100000)
    stash.owner = owner
    stash.groups = type(groups) == "table" and groups or nil
end

-- Inventories ------------------------------------------------------------------------------

local function weightOf(items)
    local w = 0
    for name, count in pairs(items) do
        local def = Items[name]
        w = w + (def and def.weight or 0) * count
    end
    return w
end

-- Returns { kind = "player"|"stash", id, items = {name=count}, slots, maxWeight, label } or nil.
local function resolve(id)
    if type(id) == "table" then
        local template = id.owner ~= nil and stashes[tostring(id.id)] or nil
        if template ~= nil then
            local stash = ownedStash(template, id.owner)
            return stash and { kind = "stash", id = stash.id, items = stash.items, slots = stash.slots, maxWeight = stash.maxWeight, label = stash.label, stash = stash }
        end
        id = id.id or id.source
    end
    local src = tonumber(id)
    if src ~= nil then
        local data = safeInv("GetInventory", src)
        if type(data) ~= "table" then
            return nil
        end
        return {
            kind = "player", id = src, items = data.items or {}, slots = data.maxSlots or 30,
            maxWeight = data.maxWeightGrams or 50000, label = type(GetPlayerName) == "function" and GetPlayerName(src) or tostring(src),
        }
    end
    if type(id) ~= "string" then
        return nil
    end
    local stash = getStash(id)
    if stash == nil then
        return nil
    end
    return { kind = "stash", id = stash.id, items = stash.items, slots = stash.slots, maxWeight = stash.maxWeight, label = stash.label, stash = stash }
end

local function slotList(view)
    local names = {}
    for name, count in pairs(view.items) do
        if count > 0 then
            names[#names + 1] = name
        end
    end
    table.sort(names)
    local list = {}
    for i, name in ipairs(names) do
        local def = Items[name] or { label = name, weight = 0 }
        local count = view.items[name]
        list[i] = {
            name = name, label = def.label, count = count, slot = i, metadata = {},
            weight = (def.weight or 0) * count, stack = def.stack, close = def.close, description = def.description,
        }
    end
    return list
end

local function canCarry(view, item, count)
    local def = Items[item]
    if def == nil then
        return false
    end
    local weight = weightOf(view.items) + (def.weight or 0) * count
    if weight > view.maxWeight then
        return false
    end
    if (view.items[item] or 0) == 0 then
        local used = 0
        for _, c in pairs(view.items) do
            if c > 0 then
                used = used + 1
            end
        end
        if used >= view.slots then
            return false
        end
    end
    return true
end

local function addItem(id, item, count, _metadata, _slot, cb)
    local view = resolve(id)
    item = type(item) == "string" and item:lower() or nil
    count = toCount(count, 1)
    local ok, res
    if view == nil then
        ok, res = false, "invalid_inventory"
    elseif item == nil or Items[item] == nil then
        ok, res = false, "invalid_item"
    elseif count == nil then
        ok, res = false, "invalid_count"
    elseif view.kind == "player" then
        local r = safeInv("AddItem", view.id, item, count) or {}
        ok, res = r.ok == true, r.ok and { name = item, count = r.count } or "inventory_full"
    elseif not canCarry(view, item, count) then
        ok, res = false, "inventory_full"
    else
        view.items[item] = (view.items[item] or 0) + count
        saveStash(view.stash)
        ok, res = true, { name = item, count = view.items[item] }
    end
    if type(cb) == "function" then
        cb(ok, res)
    end
    return ok, res
end

local function removeItem(id, item, count)
    local view = resolve(id)
    item = type(item) == "string" and item:lower() or nil
    count = toCount(count, 1)
    if view == nil then
        return false, "invalid_inventory"
    elseif item == nil or count == nil then
        return false, "invalid_item"
    elseif (view.items[item] or 0) < count then
        return false, "not_enough_items"
    end
    if view.kind == "player" then
        local r = safeInv("RemoveItem", view.id, item, count) or {}
        return r.ok == true, r.ok and { name = item, count = r.count } or "not_enough_items"
    end
    local left = view.items[item] - count
    view.items[item] = left > 0 and left or nil
    saveStash(view.stash)
    return true, { name = item, count = left }
end

local function countOf(id, item)
    local view = resolve(id)
    if view == nil or type(item) ~= "string" then
        return 0
    end
    return view.items[item:lower()] or 0
end

local function search(id, kind, items)
    local view = resolve(id)
    if view == nil then
        return false
    end
    local single = type(items) == "string"
    local wanted = single and { items } or items or {}
    local slots = slotList(view)
    local out = {}
    for _, name in ipairs(wanted) do
        name = tostring(name):lower()
        if kind == "count" then
            out[name] = view.items[name] or 0
        else
            local found = {}
            for _, s in ipairs(slots) do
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

local function slotsWith(id, item)
    return search(id, "slots", tostring(item)) or {}
end

-- Exports ----------------------------------------------------------------------------------

exports("Items", function(name)
    if name ~= nil then
        return Items[tostring(name):lower()]
    end
    return Items
end)
exports("ItemList", function()
    return Items
end)
exports("RegisterItems", registerItems)
exports("AddItem", addItem)
exports("RemoveItem", removeItem)
exports("GetItemCount", countOf)
exports("CanCarryItem", function(id, item, count)
    local view = resolve(id)
    return view ~= nil and type(item) == "string" and canCarry(view, item:lower(), toCount(count, 1) or 1)
end)
exports("CanCarryWeight", function(id, weight)
    local view = resolve(id)
    return view ~= nil and weightOf(view.items) + (tonumber(weight) or 0) <= view.maxWeight
end)
exports("GetItem", function(id, item, _metadata, returnsCount)
    if type(item) ~= "string" then
        return nil
    end
    local count = countOf(id, item)
    if returnsCount then
        return count
    end
    local def = Items[item:lower()]
    if def == nil then
        return nil
    end
    local copy = {}
    for k, v in pairs(def) do
        copy[k] = v
    end
    copy.count = count
    return copy
end)
exports("Search", search)
exports("GetInventory", function(id)
    local view = resolve(id)
    if view == nil then
        return nil
    end
    return {
        id = view.id, label = view.label, type = view.kind, slots = view.slots,
        weight = weightOf(view.items), maxWeight = view.maxWeight, items = slotList(view),
    }
end)
exports("GetInventoryItems", function(id)
    local view = resolve(id)
    return view and slotList(view) or nil
end)
exports("GetSlot", function(id, slot)
    local view = resolve(id)
    return view and slotList(view)[tonumber(slot) or 0] or nil
end)
exports("GetSlotsWithItem", slotsWith)
exports("GetSlotWithItem", function(id, item)
    return slotsWith(id, item)[1]
end)
exports("GetSlotIdWithItem", function(id, item)
    local s = slotsWith(id, item)[1]
    return s and s.slot or nil
end)
exports("GetSlotIdsWithItem", function(id, item)
    local ids = {}
    for _, s in ipairs(slotsWith(id, item)) do
        ids[#ids + 1] = s.slot
    end
    return ids
end)
exports("GetEmptySlot", function(id)
    local view = resolve(id)
    if view == nil then
        return nil
    end
    local used = #slotList(view)
    return used < view.slots and used + 1 or nil
end)
exports("RegisterStash", registerStash)
exports("ClearInventory", function(id, keep)
    local view = resolve(id)
    if view == nil then
        return
    end
    local keepSet = {}
    for _, k in ipairs(type(keep) == "table" and keep or { keep }) do
        keepSet[tostring(k):lower()] = true
    end
    for name, count in pairs(view.items) do
        if not keepSet[name] and count > 0 then
            removeItem(id, name, count)
        end
    end
end)
exports("SetMetadata", function() end)
exports("SetDurability", function() end)
exports("GetCurrentWeapon", function()
    return nil
end)
exports("registerHook", function(event, fn, options)
    if type(fn) ~= "function" then
        return nil
    end
    local id = nextHookId
    nextHookId = nextHookId + 1
    hooks[id] = { event = tostring(event), fn = fn, options = type(options) == "table" and options or {}, owner = GetInvokingResource and GetInvokingResource() or nil }
    return id
end)
exports("removeHooks", function(id)
    if id ~= nil then
        hooks[id] = nil
        return
    end
    local owner = GetInvokingResource and GetInvokingResource() or nil
    for k, h in pairs(hooks) do
        if h.owner == owner then
            hooks[k] = nil
        end
    end
end)
exports("forceOpenInventory", function(src, kind, data)
    if type(TriggerClientEvent) == "function" then
        TriggerClientEvent("americasm-oxinventory:open", tonumber(src), kind, data)
    end
end)

-- Item use ---------------------------------------------------------------------------------

local function runHooks(event, payload)
    for _, h in pairs(hooks) do
        if h.event == event then
            local filter = h.options.itemFilter
            if type(filter) ~= "table" or filter[payload.item.name] then
                local ok, res = pcall(h.fn, payload)
                if ok and res == false then
                    return false
                end
            end
        end
    end
    return true
end

local function callItemExport(spec, ...)
    local res, fn = tostring(spec):match("^([^%.]+)%.(.+)$")
    if res == nil then
        return nil
    end
    local ok, out = pcall(function(...)
        return exports[res][fn](...)
    end, ...)
    if not ok then
        print(("[americasm-oxinventory] item export %s failed: %s"):format(spec, tostring(out)))
        return false
    end
    return out
end

local function useItem(src, itemId)
    local item = Items[itemId]
    if item == nil or (item.server == nil and item.client == nil) then
        return
    end
    local slot = slotsWith(src, itemId)[1]
    if not runHooks("usingItem", { source = src, inventoryId = src, item = item, slot = slot and slot.slot or 1 }) then
        return
    end
    local used = true
    if item.server and item.server.export then
        used = callItemExport(item.server.export, "usingItem", item, { id = src }, slot and slot.slot or 1) ~= false
    end
    if used and item.client and type(TriggerClientEvent) == "function" then
        TriggerClientEvent("americasm-oxinventory:useClient", src, itemId)
    end
    local consume = tonumber(item.consume)
    if consume == nil then
        consume = 1
    end
    if used and consume >= 1 then
        removeItem(src, itemId, math.floor(consume))
    end
end
OxInventoryUseItem = useItem
AddEventHandler("cta:inventory:itemUsed", useItem)

-- Stash menu for players --------------------------------------------------------------------

local function memberOf(src, groups)
    if groups == nil then
        return true
    end
    local ok, data = pcall(function()
        return exports["americasm-compat-framework"].GetPlayerData(src)
    end)
    local job = ok and type(data) == "table" and data.job or nil
    if job == nil then
        return false
    end
    if groups[1] ~= nil then
        for _, g in ipairs(groups) do
            if g == job.name then
                return true
            end
        end
        return false
    end
    local min = groups[job.name]
    return min ~= nil and (job.grade or 0) >= (tonumber(min) or 0)
end

local function playerStash(src, id)
    local stash = stashes[tostring(id)]
    if stash ~= nil and stash.owner == true then
        local ident = type(GetPlayerIdentifier) == "function" and GetPlayerIdentifier(src) or tostring(src)
        stash = ownedStash(stash, ident)
    end
    if stash == nil or not memberOf(src, stash.groups) then
        return nil
    end
    return stash
end

-- Runs when the script loads: americasm-inventory (a dependency) is already running.
do
    loadItems()
    lib.callback.register("americasm-oxinventory:stash", function(src, id)
        if not lib.throttle("oxinv:read", src, 5, 2) then
            return nil
        end
        local stash = playerStash(src, id)
        if stash == nil then
            return nil
        end
        return { id = stash.id, label = stash.label, items = slotList({ items = stash.items }) }
    end)
    lib.callback.register("americasm-oxinventory:move", function(src, id, item, count, toStash)
        if not lib.throttle("oxinv:move", src, 5, 2) then
            return false
        end
        local stash = playerStash(src, id)
        count = toCount(count, 1)
        if stash == nil or type(item) ~= "string" or count == nil then
            return false
        end
        item = item:lower()
        local from, to = toStash and src or stash.id, toStash and stash.id or src
        local ok = removeItem(from, item, count)
        if not ok then
            return false
        end
        if not addItem(to, item, count) then
            addItem(from, item, count)
            return false
        end
        return true
    end)
end

AddEventHandler("playerJoining", function(src)
    src = tonumber(src) or tonumber(source)
    if src ~= nil and type(TriggerClientEvent) == "function" then
        TriggerClientEvent("americasm-oxinventory:items", src, Items)
    end
end)
