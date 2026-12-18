-- Client-side V2 inventory state mirror, [I] Flat Industrial NUI panel & 3D WorldProp [E] pickups.

local localInventory = {
    items = {},
    slots = 0,
    maxSlots = InventoryConfig.maxSlots,
    weightGrams = 0,
    maxWeightGrams = InventoryConfig.maxWeightGrams,
}
local dropTargets = {} -- [dropId] = targetZoneId
local freshIn, freshAt = {}, 0 -- seconds until the oldest unit of a food goes bad, and when we heard

local function freshText(itemId)
    local secs = freshIn[itemId]
    if secs == nil then
        return nil
    end
    local elapsed = 0
    if type(GetGameTimer) == "function" then
        elapsed = math.floor((GetGameTimer() - freshAt) / 1000)
    end
    local left = math.max(0, secs - elapsed)
    if left < 60 then
        return "goes bad in under a minute"
    elseif left < 3600 then
        return string.format("goes bad in %d min", math.floor(left / 60))
    end
    return string.format("goes bad in %dh %02dmin", math.floor(left / 3600), math.floor((left % 3600) / 60))
end
local hasInitialSync = false

local function notifyInv(msg, kind)
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ title = "Inventory", description = tostring(msg), type = kind or "info" })
    elseif ShowNotification then
        ShowNotification(tostring(msg))
    end
end

-- Item definitions other resources registered on the server (RegisterItems).
local function onItemDefs(defs)
    if type(defs) ~= "table" then
        return
    end
    for id, def in pairs(defs) do
        if type(id) == "string" and type(def) == "table" then
            local current = InventoryConfig.items[id]
            if current == nil or current.registered then
                def.registered = true
                InventoryConfig.items[id] = def
            end
        end
    end
end
if type(RegisterNetEvent) == "function" then
    RegisterNetEvent("cta:inventory:itemDefs", onItemDefs)
else
    AddEventHandler("cta:inventory:itemDefs", onItemDefs)
end

local function isItemUsable(def)
    return type(def) == "table" and ((tonumber(def.heal) or 0) > 0 or def.usable ~= nil)
end

local function openItemActionMenu(itemId, count, def)
    if type(lib) ~= "table" or type(lib.registerContext) ~= "function" then
        return
    end
    local label = (def and def.label) or itemId
    local grams = ((def and def.weightGrams) or 0) * count
    local actions = {}
    if isItemUsable(def) then
        local actionTitle = (def and def.usable == "radio") and ("Open " .. label) or ("Use " .. label)
        local actionDesc
        if def and def.usable == "radio" then
            actionDesc = "Open Handheld Radio tuner (not consumed)"
        elseif def and def.usable == "event" then
            actionDesc = def.description or string.format("Use 1x %s", label)
        else
            actionDesc = string.format("Consume 1x %s (+%d health)", label, tonumber(def.heal) or 0)
        end
        actions[#actions + 1] = {
            title = actionTitle,
            description = actionDesc,
            onSelect = function()
                TriggerServerEvent("cta:inventory:use", itemId)
            end,
        }
    end
    actions[#actions + 1] = {
        title = "Drop 1x " .. label,
        description = "Place 1x on the ground as a world pickup",
        onSelect = function()
            TriggerServerEvent("cta:inventory:drop", itemId, 1)
        end,
    }
    if count > 1 then
        actions[#actions + 1] = {
            title = string.format("Drop All (%dx %s)", count, label),
            description = string.format("Place all %.2f kg on the ground", grams / 1000.0),
            onSelect = function()
                TriggerServerEvent("cta:inventory:drop", itemId, count)
            end,
        }
    end
    lib.registerContext({
        id = "americasm_inventory_item_actions",
        title = string.format("%s (x%d · %.2f kg)", label, count, grams / 1000.0),
        menu = "americasm_inventory_grid",
        options = actions,
    })
    lib.showContext("americasm_inventory_item_actions")
end

local function openInventoryMenu()
    if type(lib) ~= "table" or type(lib.registerContext) ~= "function" then
        return
    end
    local options = {}
    for itemId, count in pairs(localInventory.items) do
        if count > 0 then
            local def = InventoryConfig.items[itemId]
            local label = (def and def.label) or itemId
            local grams = ((def and def.weightGrams) or 0) * count
            local hint = isItemUsable(def) and "click to use or drop" or "click for actions"
            local fresh = freshText(itemId)
            if fresh ~= nil then
                hint = fresh .. " — " .. hint
            end
            options[#options + 1] = {
                title = string.format("%s x%d", label, count),
                description = string.format("%.2f kg — %s", grams / 1000.0, hint),
                onSelect = function()
                    openItemActionMenu(itemId, count, def)
                end,
            }
        end
    end
    table.sort(options, function(a, b)
        return a.title < b.title
    end)
    if #options == 0 then
        options[1] = { title = "Inventory Empty", description = "Visit a 24/7 Market to stock up.", disabled = true }
    end
    lib.registerContext({
        id = "americasm_inventory_grid",
        title = string.format(
            "Inventory (%d/%d slots · %.1f/%.1f kg)",
            localInventory.slots,
            localInventory.maxSlots,
            localInventory.weightGrams / 1000.0,
            localInventory.maxWeightGrams / 1000.0
        ),
        options = options,
    })
    lib.showContext("americasm_inventory_grid")
end

RegisterKeyMapping("+americasm_inventory", "Open Inventory", "keyboard", "I")

RegisterCommand("+americasm_inventory", function(_src, _args)
    if type(lib) == "table" and type(lib.getOpenContextMenu) == "function" then
        local openMenu = lib.getOpenContextMenu()
        if openMenu == "americasm_inventory_grid" or openMenu == "americasm_inventory_item_actions" then
            lib.hideContext(false)
            return
        end
    end
    openInventoryMenu()
end, false)

RegisterNetEvent("cta:inventory:spoiled", function(itemId, count, label)
    local n = tonumber(count) or 1
    notifyInv(string.format("%dx %s went bad and was thrown away.", n, tostring(label or itemId)), "warning")
end)

exports("GetFreshness", function()
    local out = {}
    for itemId in pairs(freshIn) do
        out[itemId] = freshText(itemId)
    end
    return out
end)

RegisterNetEvent("cta:inventory:updated", function(payload)
    if type(payload) ~= "table" then
        return
    end
    localInventory.items = (type(payload.items) == "table") and payload.items or {}
    freshIn = (type(payload.freshIn) == "table") and payload.freshIn or {}
    freshAt = (type(GetGameTimer) == "function") and GetGameTimer() or 0
    localInventory.slots = tonumber(payload.slots) or 0
    localInventory.maxSlots = tonumber(payload.maxSlots) or InventoryConfig.maxSlots
    localInventory.weightGrams = tonumber(payload.weightGrams) or 0
    localInventory.maxWeightGrams = tonumber(payload.maxWeightGrams) or InventoryConfig.maxWeightGrams
    if not hasInitialSync or payload.silent == true then
        hasInitialSync = true
        return
    end
    notifyInv(string.format(
        "Inventory updated (%d/%d slots, %.1f kg)",
        localInventory.slots,
        localInventory.maxSlots,
        localInventory.weightGrams / 1000.0
    ), "info")
end)

RegisterNetEvent("cta:inventory:useResult", function(ok, msg)
    if type(msg) == "string" and msg ~= "" then
        notifyInv(msg, ok == true and "success" or "error")
    end
end)

RegisterNetEvent("cta:inventory:dropSpawned", function(drop)
    if type(drop) ~= "table" or not drop.id then
        return
    end
    if type(lib) == "table" and type(lib.target) == "table" and type(lib.target.addSphereZone) == "function" then
        if dropTargets[drop.id] then
            lib.target.removeZone(dropTargets[drop.id])
        end
        local label = string.format("%s x%d", tostring(drop.label or drop.itemId), tonumber(drop.qty) or 1)
        dropTargets[drop.id] = lib.target.addSphereZone({
            coords = { x = drop.x, y = drop.y, z = drop.z },
            radius = 1.8,
            distance = 3.0,
            label = label,
            drawMarker = true,
            prompt = "[E] Pick up " .. label,
            options = {
                {
                    name = "pickup_drop",
                    label = "Pick up " .. label,
                    onSelect = function()
                        TriggerServerEvent("cta:inventory:pickup", drop.id)
                    end,
                },
            },
        })
    end
end)

RegisterNetEvent("cta:inventory:dropRemoved", function(dropId)
    local zid = dropTargets[dropId]
    if zid ~= nil then
        dropTargets[dropId] = nil
        if type(lib) == "table" and type(lib.target) == "table" and type(lib.target.removeZone) == "function" then
            lib.target.removeZone(zid)
        end
    end
end)

exports("OpenMenu", function()
    openInventoryMenu()
end)

exports("GetLocalInventory", function()
    return localInventory
end)

exports("GetActiveDropTargetCount", function()
    local n = 0
    for _ in pairs(dropTargets) do
        n = n + 1
    end
    return n
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-inventory" then
        print("americasm-inventory client v2 ready ([I] Flat Industrial panel + 3D WorldProp pickups)")
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-inventory" then
        for dropId, zid in pairs(dropTargets) do
            if zid ~= nil and type(lib) == "table" and type(lib.target) == "table" and type(lib.target.removeZone) == "function" then
                pcall(lib.target.removeZone, zid)
            end
            dropTargets[dropId] = nil
        end
        if type(lib) == "table" and type(lib.getOpenContextMenu) == "function" then
            local openMenu = lib.getOpenContextMenu()
            if openMenu == "americasm_inventory_grid" or openMenu == "americasm_inventory_item_actions" then
                pcall(lib.hideContext, false)
            end
        end
    end
end)
