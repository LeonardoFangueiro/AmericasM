-- Server-authoritative weight & slot inventory add-on.
-- Automatically persists into isolated SQLite WAL table `res_americasm_inventory_items` via
-- parameterized `DbExecute`/`DbQuery` when configured on the server VM, with clean
-- in-memory fallback for standalone tests.

local playerInventories = {} -- [ownerCtaId] = { [itemId] = count }
local activeCtaByPid = {}    -- [playerId] = ownerCtaId
local storage = "unloaded"
local DB_UNAVAILABLE = "inventory database unavailable, please try again"
-- [ownerCtaId] = { [itemId] = qty } lying in world drops. These items stay counted in the
-- owner's persisted row until someone picks them up, so a resource restart or crash returns
-- them to the owner instead of destroying them.
local dropEscrow = {}

local function escrowOf(ownerCtaId, itemId)
    local e = dropEscrow[ownerCtaId]
    return (e ~= nil and e[itemId]) or 0
end

local function adjustEscrow(ownerCtaId, itemId, delta)
    local e = dropEscrow[ownerCtaId] or {}
    local nextQty = (e[itemId] or 0) + delta
    if nextQty > 0 then
        e[itemId] = nextQty
    else
        e[itemId] = nil
    end
    dropEscrow[ownerCtaId] = (next(e) ~= nil) and e or nil
end

local function isFiniteNumber(n)
    return type(n) == "number" and n == n and n ~= math.huge and n ~= -math.huge
end

local function parsePlayerId(raw)
    local n = tonumber(raw)
    if not isFiniteNumber(n) then
        return nil
    end
    local pid = math.floor(n)
    if pid < 1 or pid > 65535 then
        return nil
    end
    return pid
end

local function parseQuantity(raw)
    local n = tonumber(raw)
    if not isFiniteNumber(n) then
        return nil
    end
    if math.floor(n) ~= n then
        return nil
    end
    local qty = math.floor(n)
    if qty < InventoryConfig.minQty or qty > InventoryConfig.maxQty then
        return nil
    end
    return qty
end

local function resolvePlayerIdentity(rawPlayerId)
    local pid = parsePlayerId(rawPlayerId)
    if pid == nil then
        return nil, nil
    end
    if type(GetPlayerIdentifier) ~= "function" then
        return nil, nil
    end
    local ctaId = GetPlayerIdentifier(pid)
    if type(ctaId) ~= "string" or ctaId == "" then
        return nil, nil
    end
    activeCtaByPid[pid] = ctaId
    return pid, ctaId
end

local function initInventoryDb()
    if storage == "memory" or storage == "sqlite" then return storage == "sqlite" end
    if type(DbExecute) ~= "function" or type(DbQuery) ~= "function" then
        if storage == "unloaded" then storage = "memory" end
        return false
    end
    local ok, result = pcall(
        DbExecute,
        "CREATE TABLE IF NOT EXISTS res_americasm_inventory_items (owner_cta_id TEXT NOT NULL, item_id TEXT NOT NULL, qty INTEGER NOT NULL, PRIMARY KEY (owner_cta_id, item_id))",
        {}
    )
    if ok and type(result) == "number" then
        storage = "sqlite"
    elseif storage == "unloaded" and not ok
        and string.find(tostring(result), "database bridge is not available on this server", 1, true) then
        -- The Lua host registers DbExecute even for standalone runtimes without a bridge.
        storage = "memory"
    else
        storage = "unavailable"
    end
    return storage == "sqlite"
end

local function buildPersistStatement(ownerCtaId, itemId, persistedQty)
    if persistedQty <= 0 then
        return {
            "DELETE FROM res_americasm_inventory_items WHERE owner_cta_id = ? AND item_id = ?",
            { ownerCtaId, itemId },
        }
    end
    return {
        "INSERT OR REPLACE INTO res_americasm_inventory_items (owner_cta_id, item_id, qty) VALUES (?, ?, ?)",
        { ownerCtaId, itemId, persistedQty },
    }
end

local function persistItemRow(ownerCtaId, itemId, qty)
    if storage == "memory" then return true end
    if storage ~= "sqlite" or type(ownerCtaId) ~= "string" or ownerCtaId == "" then return false end
    local persistedQty = qty + escrowOf(ownerCtaId, itemId)
    local stmt = buildPersistStatement(ownerCtaId, itemId, persistedQty)
    local ok, res = pcall(DbExecute, stmt[1], stmt[2])
    return ok == true and type(res) == "number"
end

-- Persists multiple inventory row changes atomically via SQLite `DbTransaction` when supported.
-- Falls back to sequential writes with rollback ONLY when a standalone test mock reports that
-- its bridge does not implement transactions; real SQLite errors abort immediately.
local function persistInventoryBatch(updates)
    if storage == "memory" then return true end
    if storage ~= "sqlite" then return false end
    local steps = {}
    for i = 1, #updates do
        local u = updates[i]
        if type(u.ownerCtaId) ~= "string" or u.ownerCtaId == "" then
            return false
        end
        steps[i] = buildPersistStatement(u.ownerCtaId, u.itemId, u.persistedQty)
    end
    if type(DbTransaction) == "function" then
        local ok, res = pcall(DbTransaction, steps)
        if ok and type(res) == "table" then
            return true
        end
        if not string.find(tostring(res), "does not support transactions", 1, true) then
            return false
        end
    end
    -- Fallback only for test bridges without execute_transaction: apply in order and roll back
    -- prior writes if a later write fails.
    local applied = 0
    for i = 1, #steps do
        local ok, res = pcall(DbExecute, steps[i][1], steps[i][2])
        if not (ok == true and type(res) == "number") then
            for j = applied, 1, -1 do
                local prev = updates[j]
                if prev.prevPersistedQty ~= nil then
                    local rb = buildPersistStatement(prev.ownerCtaId, prev.itemId, prev.prevPersistedQty)
                    pcall(DbExecute, rb[1], rb[2])
                end
            end
            return false
        end
        applied = i
    end
    return true
end

local function loadInventoryFromDb(ownerCtaId)
    if storage == "unloaded" or storage == "unavailable" then initInventoryDb() end
    if storage == "memory" then return {} end
    if storage ~= "sqlite" then return nil end
    local inv = {}
    local ok, rows = pcall(
        DbQuery,
        "SELECT item_id, qty FROM res_americasm_inventory_items WHERE owner_cta_id = ?",
        { ownerCtaId }
    )
    if not ok or type(rows) ~= "table" then return nil end
    for _, row in ipairs(rows) do
        if type(row) == "table" then
            local itemId = NormalizeInventoryItemId(row.item_id)
            local qty = parseQuantity(row.qty)
            if itemId ~= nil and qty ~= nil then
                -- The persisted row still counts this owner's items lying in world drops.
                qty = qty - escrowOf(ownerCtaId, itemId)
                if qty > 0 then
                    inv[itemId] = qty
                end
            end
        end
    end
    return inv
end

local function hasAdminPermission(src, perm)
    if src == 0 then
        return true
    end
    local pid = parsePlayerId(src)
    if pid == nil then
        return false
    end
    if lib.isAllowed(pid, perm) then
        return true
    end
    return false
end

local function ensureInventory(playerId)
    local pid, ctaId = resolvePlayerIdentity(playerId)
    if pid == nil or ctaId == nil then
        return nil, nil, nil, "player identity unavailable"
    end
    if playerInventories[ctaId] == nil then
        playerInventories[ctaId] = loadInventoryFromDb(ctaId)
        if playerInventories[ctaId] == nil then return nil, pid, ctaId, DB_UNAVAILABLE end
    end
    return playerInventories[ctaId], pid, ctaId
end

-- Food that goes bad. Items with `shelfLifeMinutes` get one expiry time (wall clock) per unit.
-- The oldest units are used, dropped and given away first. Times are kept per character in the
-- resource KVP store, so they survive restarts; food keeps ageing while its owner is offline.
local freshness = {} -- [ownerCtaId] = { [itemId] = { expiresAt, ... } sorted oldest first }
local FRESH_KVP = "fresh:"

local function shelfLifeSeconds(itemId)
    if InventoryConfig.spoilage == false then
        return nil
    end
    local def = InventoryConfig.items[itemId]
    local minutes = def and tonumber(def.shelfLifeMinutes)
    if minutes == nil or not isFiniteNumber(minutes) or minutes <= 0 then
        return nil
    end
    return math.floor(minutes * 60)
end

local function encodeFresh(byItem)
    local parts = {}
    for itemId, list in pairs(byItem) do
        if #list > 0 then
            local times = {}
            for i = 1, #list do
                times[i] = tostring(math.floor(list[i]))
            end
            parts[#parts + 1] = itemId .. "=" .. table.concat(times, ",")
        end
    end
    table.sort(parts)
    return table.concat(parts, ";")
end

local function decodeFresh(text)
    local byItem = {}
    if type(text) ~= "string" then
        return byItem
    end
    for itemId, times in string.gmatch(text, "([%w_]+)=([%d,]+)") do
        local list = {}
        for t in string.gmatch(times, "%d+") do
            list[#list + 1] = tonumber(t)
        end
        table.sort(list)
        byItem[itemId] = list
    end
    return byItem
end

local function freshOf(ctaId)
    local byItem = freshness[ctaId]
    if byItem == nil then
        local text = nil
        if type(GetResourceKvpString) == "function" then
            local ok, value = pcall(GetResourceKvpString, FRESH_KVP .. ctaId)
            if ok then
                text = value
            end
        end
        byItem = decodeFresh(text)
        freshness[ctaId] = byItem
    end
    return byItem
end

local function saveFresh(ctaId)
    local byItem = freshness[ctaId]
    if byItem == nil then
        return
    end
    local text = encodeFresh(byItem)
    if text == "" and type(DeleteResourceKvp) == "function" then
        pcall(DeleteResourceKvp, FRESH_KVP .. ctaId)
    elseif type(SetResourceKvp) == "function" then
        pcall(SetResourceKvp, FRESH_KVP .. ctaId, text)
    end
end

-- Takes the `qty` oldest expiry times of an item out of an owner's list (for a give or a drop).
local function takeFresh(ctaId, itemId, qty)
    local list = freshOf(ctaId)[itemId]
    local taken = {}
    if list == nil then
        return taken
    end
    for _ = 1, math.min(qty, #list) do
        taken[#taken + 1] = table.remove(list, 1)
    end
    return taken
end

local function putFresh(ctaId, itemId, times)
    if #times == 0 or shelfLifeSeconds(itemId) == nil then
        return
    end
    local byItem = freshOf(ctaId)
    local list = byItem[itemId] or {}
    for i = 1, #times do
        list[#list + 1] = times[i]
    end
    table.sort(list)
    byItem[itemId] = list
end

-- Makes the expiry lists match the item counts: new units get a full shelf life, used units
-- leave from the oldest end. Returns { [itemId] = seconds until the oldest unit goes bad }.
local function reconcileFresh(ctaId, inv)
    local byItem = freshOf(ctaId)
    local now = os.time()
    local changed = false
    local soonest = {}
    for itemId, list in pairs(byItem) do
        if (inv[itemId] or 0) <= 0 or shelfLifeSeconds(itemId) == nil then
            byItem[itemId] = nil
            changed = true
        end
    end
    for itemId, count in pairs(inv) do
        local life = shelfLifeSeconds(itemId)
        if life ~= nil and count > 0 then
            local list = byItem[itemId] or {}
            while #list > count do
                table.remove(list, 1)
                changed = true
            end
            while #list < count do
                list[#list + 1] = now + life
                changed = true
            end
            byItem[itemId] = list
            soonest[itemId] = math.max(0, list[1] - now)
        end
    end
    if changed then
        saveFresh(ctaId)
    end
    return soonest
end

local function computeInventoryStats(inv)
    local slots = 0
    local totalWeight = 0
    for itemId, count in pairs(inv) do
        if count > 0 then
            local def = InventoryConfig.items[itemId]
            if def ~= nil then
                slots = slots + 1
                totalWeight = totalWeight + (def.weightGrams * count)
            end
        end
    end
    return slots, totalWeight
end

local function syncInventoryState(pid)
    local inv = ensureInventory(pid)
    if inv == nil then
        return
    end
    local slots, weightGrams = computeInventoryStats(inv)
    local bag = "player:" .. tostring(pid)
    SetStateBag(
        bag,
        "inventory:summary",
        string.format(
            '{"slots":%d,"maxSlots":%d,"weightGrams":%d,"maxWeightGrams":%d}',
            slots,
            InventoryConfig.maxSlots,
            weightGrams,
            InventoryConfig.maxWeightGrams
        ),
        true
    )
    local snapshot = {}
    for itemId, count in pairs(inv) do
        if count > 0 then
            snapshot[itemId] = count
        end
    end
    local freshIn = {}
    local ctaId = activeCtaByPid[pid]
    if ctaId ~= nil then
        freshIn = reconcileFresh(ctaId, inv)
    end
    TriggerClientEvent("cta:inventory:updated", pid, {
        items = snapshot,
        freshIn = freshIn,
        slots = slots,
        maxSlots = InventoryConfig.maxSlots,
        weightGrams = weightGrams,
        maxWeightGrams = InventoryConfig.maxWeightGrams,
    })
end

local function validateCanAdd(inv, itemId, qty)
    local def = InventoryConfig.items[itemId]
    if def == nil then
        return false, "invalid item id or quantity (must be integer 1..100000)"
    end
    local cur = inv[itemId] or 0
    local nextCount = cur + qty
    if not isFiniteNumber(nextCount) or nextCount > InventoryConfig.maxQty then
        return false, "quantity exceeds maximum inventory cap"
    end
    if def.maxStack and nextCount > def.maxStack then
        return false, "exceeds max stack size (" .. tostring(def.maxStack) .. ") for " .. def.label
    end
    local slots, curWeight = computeInventoryStats(inv)
    if cur == 0 and slots >= InventoryConfig.maxSlots then
        return false, "inventory slot limit reached"
    end
    local addWeight = def.weightGrams * qty
    if not isFiniteNumber(addWeight) or (curWeight + addWeight) > InventoryConfig.maxWeightGrams then
        return false, "inventory weight capacity exceeded"
    end
    return true, nextCount
end

local function addItem(playerId, rawItemId, rawQty)
    local inv, pid, ctaId, err = ensureInventory(playerId)
    if not inv then return false, err end
    local itemId = NormalizeInventoryItemId(rawItemId)
    local qty = parseQuantity(rawQty)
    if itemId == nil or qty == nil then
        return false, "invalid item id or quantity (must be integer 1..100000)"
    end
    local canAdd, nextOrErr = validateCanAdd(inv, itemId, qty)
    if not canAdd then
        return false, nextOrErr
    end
    local nextCount = nextOrErr
    if not persistItemRow(ctaId, itemId, nextCount) then
        return false, "inventory database write failed"
    end
    inv[itemId] = nextCount
    syncInventoryState(pid)
    return true, nextCount
end

local function removeItem(playerId, rawItemId, rawQty)
    local inv, pid, ctaId, err = ensureInventory(playerId)
    if not inv then return false, err end
    local itemId = NormalizeInventoryItemId(rawItemId)
    local qty = parseQuantity(rawQty)
    if itemId == nil or qty == nil then
        return false, "invalid item id or quantity"
    end
    local cur = inv[itemId] or 0
    if cur < qty then
        return false, "insufficient item quantity"
    end
    local remaining = cur - qty
    if remaining <= 0 then
        remaining = 0
    end
    if not persistItemRow(ctaId, itemId, remaining) then
        return false, "inventory database write failed"
    end
    if remaining <= 0 then
        inv[itemId] = nil
    else
        inv[itemId] = remaining
    end
    syncInventoryState(pid)
    return true, remaining
end

local function hasItem(playerId, rawItemId, rawMinQty)
    local inv, _, _, err = ensureInventory(playerId)
    if not inv then return false, err end
    local itemId = NormalizeInventoryItemId(rawItemId)
    local minQty = parseQuantity(rawMinQty or 1)
    if itemId == nil or minQty == nil then
        return false
    end
    return (inv[itemId] or 0) >= minQty
end

local function getInventory(playerId)
    local inv, _, _, err = ensureInventory(playerId)
    if not inv then return nil, err end
    local slots, weightGrams = computeInventoryStats(inv)
    local itemsCopy = {}
    for itemId, count in pairs(inv) do
        if count > 0 then
            itemsCopy[itemId] = count
        end
    end
    return {
        items = itemsCopy,
        slots = slots,
        maxSlots = InventoryConfig.maxSlots,
        weightGrams = weightGrams,
        maxWeightGrams = InventoryConfig.maxWeightGrams,
    }
end

local function playerBucket(pid)
    if type(GetPlayerRoutingBucket) ~= "function" then
        return 0
    end
    local ok, bucket = pcall(GetPlayerRoutingBucket, pid)
    if ok and isFiniteNumber(bucket) then
        return math.floor(bucket)
    end
    return 0
end

local function transferItem(fromPlayerId, toPlayerId, rawItemId, rawQty)
    local fromInv, fromPid, fromCtaId, fromErr = ensureInventory(fromPlayerId)
    if not fromInv then
        return false, fromErr
    end
    local toInv, toPid, toCtaId, toErr = ensureInventory(toPlayerId)
    if not toInv then
        return false, toErr
    end
    local itemId = NormalizeInventoryItemId(rawItemId)
    local qty = parseQuantity(rawQty)
    if fromPid == toPid or fromCtaId == toCtaId or itemId == nil or qty == nil then
        return false, "invalid transfer parameters"
    end
    if playerBucket(fromPid) ~= playerBucket(toPid) then
        return false, "recipient is not in the same routing bucket"
    end
    if type(GetPlayerCoords) == "function" then
        local fx, fy, fz = GetPlayerCoords(fromPid)
        local tx, ty, tz = GetPlayerCoords(toPid)
        if not (isFiniteNumber(fx) and isFiniteNumber(fy) and isFiniteNumber(fz)
            and isFiniteNumber(tx) and isFiniteNumber(ty) and isFiniteNumber(tz))
        then
            -- Fail closed when coordinates are unavailable so players cannot bypass proximity (`SEC-MED-08`).
            return false, "player coordinates unavailable"
        end
        local dx, dy, dz = fx - tx, fy - ty, fz - tz
        if (dx * dx + dy * dy + dz * dz) > (10.0 * 10.0) then
            return false, "recipient must be within 10m to transfer items"
        end
    end
    local fromCur = fromInv[itemId] or 0
    if fromCur < qty then
        return false, "sender lacks required item quantity"
    end
    local canAdd, toNextOrErr = validateCanAdd(toInv, itemId, qty)
    if not canAdd then
        return false, toNextOrErr
    end
    local fromRemaining = fromCur - qty
    local toCur = toInv[itemId] or 0
    local toNext = toNextOrErr
    local fromEscrow = escrowOf(fromCtaId, itemId)
    local toEscrow = escrowOf(toCtaId, itemId)

    -- Persist both owner rows in one atomic SQLite transaction before publishing any event.
    local committed = persistInventoryBatch({
        {
            ownerCtaId = fromCtaId,
            itemId = itemId,
            persistedQty = fromRemaining + fromEscrow,
            prevPersistedQty = fromCur + fromEscrow,
        },
        {
            ownerCtaId = toCtaId,
            itemId = itemId,
            persistedQty = toNext + toEscrow,
            prevPersistedQty = toCur + toEscrow,
        },
    })
    if not committed then
        return false, "inventory database write failed"
    end

    if fromRemaining <= 0 then
        fromInv[itemId] = nil
    else
        fromInv[itemId] = fromRemaining
    end
    toInv[itemId] = toNext
    -- Food keeps its age when it changes hands.
    putFresh(toCtaId, itemId, takeFresh(fromCtaId, itemId, qty))
    syncInventoryState(fromPid)
    syncInventoryState(toPid)
    return true, "transferred " .. tostring(qty) .. "x " .. itemId
end

-- /inv : displays player's current inventory slots, weight, and items.
RegisterCommand("inv", function(src, _args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local snap, err = getInventory(pid)
    if snap == nil then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] " .. err)
        return
    end
    local parts = {}
    for itemId, count in pairs(snap.items) do
        local def = InventoryConfig.items[itemId]
        local label = (def and def.label) or itemId
        parts[#parts + 1] = label .. " x" .. tostring(count)
    end
    table.sort(parts)
    local body = (#parts > 0) and table.concat(parts, ", ") or "(empty)"
    local msg = string.format(
        "Slots %d/%d | Weight %.1f/%.1f kg | %s",
        snap.slots,
        snap.maxSlots,
        snap.weightGrams / 1000.0,
        snap.maxWeightGrams / 1000.0,
        body
    )
    TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", msg)
end, false)

-- /use <item_id> : activates usable tools (e.g. radio_handset) or consumes healing items.
local function useItem(playerId, rawItemId)
    local pid = parsePlayerId(playerId)
    local itemId = NormalizeInventoryItemId(rawItemId)
    if pid == nil then
        return false, "invalid player id"
    end
    if itemId == nil then
        return false, "unknown item"
    end
    local def = InventoryConfig.items[itemId]
    if def and def.usable == "radio" then
        local enough, err = hasItem(pid, itemId, 1)
        if not enough then
            return false, err or ("you have no " .. def.label)
        end
        local inv = ensureInventory(pid)
        local remaining = (inv and inv[itemId]) or 1
        TriggerClientEvent("cta:voice:openRadio", pid)
        TriggerEvent("cta:inventory:itemUsed", pid, itemId, nil)
        return true, { itemId = itemId, label = def.label, action = "radio", remaining = remaining }
    end
    if def and def.usable == "event" then
        -- Items registered by other resources (RegisterItems): the owner handles the use.
        local enough, err = hasItem(pid, itemId, 1)
        if not enough then
            return false, err or ("you have no " .. def.label)
        end
        local inv = ensureInventory(pid)
        TriggerEvent("cta:inventory:itemUsed", pid, itemId, nil)
        return true, { itemId = itemId, label = def.label, action = "event", remaining = (inv and inv[itemId]) or 0 }
    end
    local heal = def and tonumber(def.heal) or nil
    if heal == nil or not isFiniteNumber(heal) or heal <= 0 then
        return false, (def and def.label or itemId) .. " cannot be used"
    end
    local enough, err = hasItem(pid, itemId, 1)
    if not enough then
        return false, err or ("you have no " .. def.label)
    end
    if type(GetPlayerHealth) ~= "function" or type(SetPlayerHealth) ~= "function" then
        return false, "health service unavailable"
    end
    local hp = tonumber(GetPlayerHealth(pid))
    if hp == nil or not isFiniteNumber(hp) then
        return false, "health unavailable"
    end
    if hp <= 0 then
        return false, "you are down; wait for a revive or respawn"
    end
    local maxHp = tonumber(InventoryConfig.maxHealth) or 100
    if hp >= maxHp then
        return false, "you are already at full health"
    end
    -- Take the item first: a failed removal must never heal for free.
    local okRemove, remaining = removeItem(pid, itemId, 1)
    if not okRemove then
        return false, tostring(remaining)
    end
    local target = math.min(maxHp, hp + heal)
    if SetPlayerHealth(pid, target) == false then
        -- Give the item back when the heal did not go through.
        addItem(pid, itemId, 1)
        return false, "could not apply the heal; item returned"
    end
    TriggerEvent("cta:inventory:itemUsed", pid, itemId, target)
    return true, { itemId = itemId, label = def.label, health = target, remaining = remaining }
end

local function formatUseSuccess(res)
    if res.action == "radio" then
        return "Opened " .. tostring(res.label) .. "."
    end
    return string.format("Used %s: health %d (left: %d).", res.label, math.floor(res.health + 0.5), res.remaining)
end

RegisterCommand("use", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    if not lib.throttle("inventory:use", pid, 3, 1) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] Slow down.")
        return
    end
    local itemId = args and args[1]
    if itemId == nil then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "Usage: /use <item_id> (radio_handset, water_bottle, harbor_burger, bandage, medkit)")
        return
    end
    local ok, res = useItem(pid, itemId)
    if ok then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", formatUseSuccess(res))
    else
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] " .. tostring(res))
    end
end, false)

-- Admin /giveitem <player_id> <item_id> <qty>
RegisterCommand("giveitem", function(src, args)
    if not hasAdminPermission(src, "admin.inventory") then
        local pid = parsePlayerId(src)
        if pid ~= nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] Missing permission: admin.inventory")
        end
        return
    end
    local target = parsePlayerId(args and args[1])
    local itemId = args and args[2]
    local qty = parseQuantity(args and args[3])
    if target == nil or itemId == nil or qty == nil then
        local pid = parsePlayerId(src)
        if pid ~= nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "Usage: /giveitem <player_id> <item_id> <qty>")
        end
        return
    end
    local ok, res = addItem(target, itemId, qty)
    local pid = parsePlayerId(src)
    if pid ~= nil then
        TriggerClientEvent(
            "cta:ui:chatMessage",
            pid,
            "Inventory",
            ok and ("Gave " .. tostring(qty) .. "x " .. tostring(itemId) .. " to #" .. tostring(target) .. " (now " .. tostring(res) .. ").")
                or ("[ERROR] " .. tostring(res))
        )
    end
    if ok then
        TriggerClientEvent("cta:ui:chatMessage", target, "Inventory", "Received " .. tostring(qty) .. "x " .. tostring(itemId) .. ".")
    end
end, true)

local worldDrops = {} -- [dropId] = { id, itemId, label, qty, x, y, z, propNetId, createdAt }
local dropOwners = {} -- [dropId] = ownerCtaId (kept out of the drop table, which is broadcast to clients)
local dropBuckets = {} -- [dropId] = routing bucket the drop was created in (server-only)
local dropFresh = {} -- [dropId] = expiry times of dropped food (server-only)
local nextDropId = 1
local MAX_WORLD_DROPS = 64
local MAX_WORLD_DROPS_PER_PLAYER = 16
local DROP_PICKUP_RADIUS = 5.0

local function countWorldDrops()
    local n = 0
    for _ in pairs(worldDrops) do
        n = n + 1
    end
    return n
end

-- Only players in the drop's routing bucket are told about it.
local function sendToBucket(bucket, eventName, payload)
    if type(GetPlayers) ~= "function" or type(GetPlayerRoutingBucket) ~= "function" then
        TriggerClientEvent(eventName, -1, payload)
        return
    end
    local okP, list = pcall(GetPlayers)
    if not okP or type(list) ~= "table" then
        return
    end
    for _, rawPid in ipairs(list) do
        local target = parsePlayerId(rawPid)
        if target ~= nil and playerBucket(target) == bucket then
            TriggerClientEvent(eventName, target, payload)
        end
    end
end

-- Deletes the prop and tells clients; the drop must already be out of the tables.
local function finalizeWorldDrop(drop)
    if drop.propNetId and drop.propNetId > 0 and type(DeleteWorldProp) == "function" then
        pcall(DeleteWorldProp, drop.propNetId)
    end
    if drop.bucket ~= nil then
        sendToBucket(drop.bucket, "cta:inventory:dropRemoved", drop.id)
    else
        TriggerClientEvent("cta:inventory:dropRemoved", -1, drop.id)
    end
end

local function removeWorldDrop(dropId)
    local drop = worldDrops[dropId]
    if drop == nil then
        return false
    end
    worldDrops[dropId] = nil
    dropOwners[dropId] = nil
    dropBuckets[dropId] = nil
    dropFresh[dropId] = nil
    finalizeWorldDrop(drop)
    return true
end

local function countDropsOwnedBy(ownerCtaId)
    local n = 0
    for _, owner in pairs(dropOwners) do
        if owner == ownerCtaId then
            n = n + 1
        end
    end
    return n
end

local function dropItemToWorld(playerId, rawItemId, rawQty)
    local pid = parsePlayerId(playerId)
    local itemId = NormalizeInventoryItemId(rawItemId)
    local qty = parseQuantity(rawQty)
    if pid == nil or itemId == nil or qty == nil then
        return false, "invalid player, item id, or quantity"
    end
    if type(GetPlayerHealth) == "function" then
        local hp = GetPlayerHealth(pid)
        if type(hp) == "number" and hp <= 0 then
            return false, "cannot drop items while incapacitated"
        end
    end
    local px, py, pz
    if type(GetPlayerCoords) == "function" then
        px, py, pz = GetPlayerCoords(pid)
    end
    if not (isFiniteNumber(px) and isFiniteNumber(py) and isFiniteNumber(pz)) then
        return false, "player coordinates unavailable"
    end
    -- Load the cached inventory before the escrow changes (loadInventoryFromDb subtracts escrow).
    local inv, _, ownerCtaId, err = ensureInventory(pid)
    if not inv then return false, err end
    -- Refuse instead of evicting: eviction destroyed another player's items.
    if countWorldDrops() >= MAX_WORLD_DROPS then
        return false, "too many dropped items in the world; pick some up first"
    end
    if countDropsOwnedBy(ownerCtaId) >= MAX_WORLD_DROPS_PER_PLAYER then
        return false, "you have too many dropped items in the world"
    end
    adjustEscrow(ownerCtaId, itemId, qty)
    local droppedFresh = takeFresh(ownerCtaId, itemId, qty)
    local okRem, remOrErr = removeItem(pid, itemId, qty)
    if not okRem then
        adjustEscrow(ownerCtaId, itemId, -qty)
        putFresh(ownerCtaId, itemId, droppedFresh)
        return false, remOrErr
    end
    local dropId = nextDropId
    nextDropId = nextDropId + 1
    local def = InventoryConfig.items[itemId]
    local label = (def and def.label) or itemId
    local propNetId = nil
    local bucket = playerBucket(pid)
    if type(SpawnWorldProp) == "function" then
        local metaJson = string.format(
            '{"dropId":%d,"itemId":"%s","qty":%d}',
            dropId,
            InventoryEscapeJson(itemId),
            qty
        )
        local okProp, netId = pcall(SpawnWorldProp, "prop_cs_box_clothes", px, py, pz - 0.5, 0.0, {
            frozen = true,
            persist = false,
            routing_bucket = bucket,
            meta_json = metaJson,
        })
        if okProp and type(netId) == "number" and netId > 0 then
            propNetId = netId
        end
    end
    local drop = {
        id = dropId,
        itemId = itemId,
        label = label,
        qty = qty,
        x = px,
        y = py,
        z = pz,
        bucket = bucket,
        propNetId = propNetId,
        createdAt = os.time(),
    }
    worldDrops[dropId] = drop
    dropFresh[dropId] = droppedFresh
    dropOwners[dropId] = ownerCtaId
    dropBuckets[dropId] = bucket
    sendToBucket(bucket, "cta:inventory:dropSpawned", drop)
    return true, { remaining = remOrErr, dropId = dropId, propNetId = propNetId }
end

local function pickupWorldDrop(playerId, rawDropId)
    local pid = parsePlayerId(playerId)
    local dropId = tonumber(rawDropId)
    if pid == nil or not isFiniteNumber(dropId) or math.floor(dropId) ~= dropId then
        return false, "invalid player or drop id"
    end
    if type(GetPlayerHealth) == "function" then
        local hp = GetPlayerHealth(pid)
        if type(hp) == "number" and hp <= 0 then
            return false, "cannot pick up items while incapacitated"
        end
    end
    local drop = worldDrops[math.floor(dropId)]
    if drop == nil then
        return false, "pickup no longer exists"
    end
    if type(GetPlayerCoords) ~= "function" then
        return false, "player coordinates unavailable"
    end
    local px, py, pz = GetPlayerCoords(pid)
    if not (isFiniteNumber(px) and isFiniteNumber(py) and isFiniteNumber(pz)) then
        return false, "player coordinates unavailable"
    end
    if (dropBuckets[drop.id] or 0) ~= playerBucket(pid) then
        return false, "pickup no longer exists"
    end
    local dx, dy, dz = px - drop.x, py - drop.y, pz - drop.z
    local dist = math.sqrt(dx * dx + dy * dy + dz * dz)
    if not isFiniteNumber(dist) or dist > DROP_PICKUP_RADIUS then
        return false, "too far from dropped item"
    end
    -- Load the picker's cache, then read the owner's live count, before the escrow changes
    -- (loadInventoryFromDb subtracts escrow).
    local pickerInv, _, pickerCtaId, err = ensureInventory(pid)
    if not pickerInv then return false, err end
    local canAdd, pickerNextOrErr = validateCanAdd(pickerInv, drop.itemId, drop.qty)
    if not canAdd then
        return false, pickerNextOrErr
    end
    local pickerCur = pickerInv[drop.itemId] or 0
    local pickerNext = pickerNextOrErr
    local ownerCtaId = dropOwners[drop.id]
    local ownerInv = nil
    if ownerCtaId ~= nil then
        ownerInv = playerInventories[ownerCtaId] or loadInventoryFromDb(ownerCtaId)
        if not ownerInv then return false, DB_UNAVAILABLE end
    end

    -- Commit the owner escrow release + picker credit in ONE atomic SQLite transaction before
    -- mutating in-memory drop/escrow state or publishing client events. A crash at any boundary
    -- therefore leaves the total item count across both inventories + escrow strictly conserved.
    local rewriteOwnerRow = ownerCtaId ~= nil and ownerCtaId ~= pickerCtaId
    local batch = {}
    if rewriteOwnerRow then
        local ownerCur = ownerInv[drop.itemId] or 0
        local ownerPrevEscrow = escrowOf(ownerCtaId, drop.itemId)
        local ownerNextEscrow = math.max(0, ownerPrevEscrow - drop.qty)
        batch[#batch + 1] = {
            ownerCtaId = ownerCtaId,
            itemId = drop.itemId,
            persistedQty = ownerCur + ownerNextEscrow,
            prevPersistedQty = ownerCur + ownerPrevEscrow,
        }
        local pickerEscrow = escrowOf(pickerCtaId, drop.itemId)
        batch[#batch + 1] = {
            ownerCtaId = pickerCtaId,
            itemId = drop.itemId,
            persistedQty = pickerNext + pickerEscrow,
            prevPersistedQty = pickerCur + pickerEscrow,
        }
    else
        local prevEscrow = escrowOf(pickerCtaId, drop.itemId)
        local nextEscrow = (ownerCtaId == pickerCtaId) and math.max(0, prevEscrow - drop.qty) or prevEscrow
        batch[#batch + 1] = {
            ownerCtaId = pickerCtaId,
            itemId = drop.itemId,
            persistedQty = pickerNext + nextEscrow,
            prevPersistedQty = pickerCur + prevEscrow,
        }
    end
    if not persistInventoryBatch(batch) then
        return false, "inventory database write failed"
    end

    worldDrops[drop.id] = nil
    dropOwners[drop.id] = nil
    dropBuckets[drop.id] = nil
    if ownerCtaId ~= nil then
        adjustEscrow(ownerCtaId, drop.itemId, -drop.qty)
    end
    pickerInv[drop.itemId] = pickerNext
    putFresh(pickerCtaId, drop.itemId, dropFresh[drop.id] or {})
    dropFresh[drop.id] = nil
    syncInventoryState(pid)
    finalizeWorldDrop(drop)
    return true, { itemId = drop.itemId, qty = drop.qty, count = pickerNext }
end

-- /dropitem <item_id> <qty>
RegisterCommand("dropitem", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    if not lib.throttle("inventory:drop", pid, 5, 1) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] Slow down.")
        return
    end
    local itemId = args and args[1]
    local qty = parseQuantity(args and args[2])
    if itemId == nil or qty == nil then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "Usage: /dropitem <item_id> <qty>")
        return
    end
    local ok, res = dropItemToWorld(pid, itemId, qty)
    if ok then
        TriggerClientEvent(
            "cta:ui:chatMessage",
            pid,
            "Inventory",
            "Dropped " .. tostring(qty) .. "x " .. tostring(itemId) .. " (remaining: " .. tostring(res.remaining) .. ")."
        )
    else
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] " .. tostring(res))
    end
end, false)

RegisterNetEvent("cta:inventory:use", function(rawItemId)
    local pid = parsePlayerId(source)
    if pid == nil then
        return
    end
    if not lib.throttle("inventory:use", pid, 3, 1) then
        TriggerClientEvent("cta:inventory:useResult", pid, false, "Slow down.")
        return
    end
    local ok, res = useItem(pid, rawItemId)
    if ok then
        if res.action ~= "radio" then
            TriggerClientEvent("cta:inventory:useResult", pid, true, formatUseSuccess(res))
        end
    else
        TriggerClientEvent("cta:inventory:useResult", pid, false, tostring(res))
    end
end)

RegisterNetEvent("cta:inventory:drop", function(itemId, qty)
    local pid = parsePlayerId(source)
    if pid ~= nil and lib.throttle("inventory:drop", pid, 5, 1) then
        dropItemToWorld(pid, itemId, qty)
    end
end)

RegisterNetEvent("cta:inventory:pickup", function(dropId)
    local pid = parsePlayerId(source)
    if pid ~= nil and lib.throttle("inventory:pickup", pid, 5, 2) then
        local ok, res = pickupWorldDrop(pid, dropId)
        if ok then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "Picked up " .. tostring(res.qty) .. "x " .. tostring(res.itemId) .. ".")
        else
            TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] " .. tostring(res))
        end
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-inventory" then
        local ids = {}
        for id in pairs(worldDrops) do
            ids[#ids + 1] = id
        end
        for i = 1, #ids do
            removeWorldDrop(ids[i])
        end
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        -- Evict memory cache only; SQLite WAL rows keyed by owner_cta_id persist across reconnects/restarts.
        local ctaId = activeCtaByPid[pid]
        if ctaId == nil and type(GetPlayerIdentifier) == "function" then
            ctaId = GetPlayerIdentifier(pid)
        end
        if storage == "sqlite" and type(ctaId) == "string" and ctaId ~= "" then
            playerInventories[ctaId] = nil
        end
        activeCtaByPid[pid] = nil
    end
end)

-- Items other resources add at runtime (ox_inventory stand-in, converted scripts). Built-in items
-- from shared/config.lua are never replaced.
local MAX_EXTRA_ITEMS = 2048
local extraItems, extraCount = {}, 0

local function sendExtraItems(target)
    if extraCount > 0 and type(TriggerClientEvent) == "function" then
        TriggerClientEvent("cta:inventory:itemDefs", target, extraItems)
    end
end

local function registerItem(id, raw)
    if type(id) ~= "string" or type(raw) ~= "table" then
        return false, "item id must be a string and its definition a table"
    end
    local key = string.lower(id)
    if #key == 0 or #key > 48 or not key:match("^[%w_]+$") then
        return false, "item id must be 1-48 letters, digits or _"
    end
    local existing = InventoryConfig.items[key]
    if existing ~= nil and extraItems[key] == nil then
        return true, "built-in"
    end
    if existing == nil and extraCount >= MAX_EXTRA_ITEMS then
        return false, "too many registered items"
    end
    local weight = tonumber(raw.weightGrams or raw.weight) or 0
    if not isFiniteNumber(weight) or weight < 0 or weight > 1000000 then
        return false, "weight must be 0..1000000 grams"
    end
    local stackable = raw.stackable ~= false and raw.stack ~= false
    local maxStack = math.floor(tonumber(raw.maxStack) or (stackable and InventoryConfig.maxQty or 1))
    if maxStack < 1 or maxStack > InventoryConfig.maxQty then
        maxStack = stackable and InventoryConfig.maxQty or 1
    end
    local label = tostring(raw.label or key):sub(1, 64)
    local def = {
        label = label,
        weightGrams = math.floor(weight),
        stackable = stackable,
        maxStack = maxStack,
        usable = raw.usable and "event" or nil,
        description = raw.description and tostring(raw.description):sub(1, 256) or nil,
    }
    -- `shelfLifeMinutes`, or ox_inventory's `degrade` (minutes): the item goes bad after that.
    local life = tonumber(raw.shelfLifeMinutes or raw.degrade)
    if life ~= nil and isFiniteNumber(life) and life > 0 then
        def.shelfLifeMinutes = math.min(life, 525600)
    end
    if existing == nil then
        extraCount = extraCount + 1
    end
    extraItems[key] = def
    InventoryConfig.items[key] = def
    return true
end

exports("RegisterItems", function(defs)
    if type(defs) ~= "table" then
        return { ok = false, error = "expected a table of item definitions" }
    end
    local added, errors = 0, {}
    for id, def in pairs(defs) do
        local ok, err = registerItem(id, def)
        if ok then
            added = added + 1
        else
            errors[#errors + 1] = tostring(id) .. ": " .. tostring(err)
        end
    end
    if added > 0 and storage == "sqlite" then
        -- Rows for items that were unknown when a player's inventory was read come back now.
        playerInventories = {}
    end
    sendExtraItems(-1)
    return { ok = #errors == 0, count = added, errors = errors }
end)

exports("GetItemDefs", function()
    local out = {}
    for id, def in pairs(InventoryConfig.items) do
        out[id] = {
            label = def.label,
            weightGrams = def.weightGrams,
            stackable = def.stackable ~= false,
            maxStack = def.maxStack,
            usable = def.usable ~= nil or (tonumber(def.heal) or 0) > 0,
            description = def.description,
        }
    end
    return out
end)

AddEventHandler("playerJoining", function(src)
    local pid = parsePlayerId(src) or parsePlayerId(source)
    if pid ~= nil then
        sendExtraItems(pid)
    end
end)

-- Removes food that went bad from online players and tells them.
local function spoilExpiredFood()
    if InventoryConfig.spoilage == false then
        return
    end
    local now = os.time()
    for pid, ctaId in pairs(activeCtaByPid) do
        local inv = playerInventories[ctaId]
        local byItem = freshness[ctaId]
        if inv ~= nil and byItem ~= nil then
            local spoiled = {}
            for itemId, list in pairs(byItem) do
                local n = 0
                while list[n + 1] ~= nil and list[n + 1] <= now do
                    n = n + 1
                end
                if n > 0 then
                    spoiled[itemId] = math.min(n, inv[itemId] or 0)
                end
            end
            for itemId, n in pairs(spoiled) do
                if n > 0 and removeItem(pid, itemId, n) then
                    local def = InventoryConfig.items[itemId]
                    local label = (def and def.label) or itemId
                    TriggerClientEvent("cta:inventory:spoiled", pid, itemId, n, label)
                    TriggerEvent("cta:inventory:itemSpoiled", pid, itemId, n)
                end
            end
        end
    end
end
SpoilExpiredFood = spoilExpiredFood

if type(CreateThread) == "function" and type(Wait) == "function" then
    CreateThread(function()
        while true do
            Wait(math.max(5, tonumber(InventoryConfig.spoilCheckSeconds) or 30) * 1000)
            spoilExpiredFood()
        end
    end)
end

exports("GetFreshness", function(src)
    local inv, _, ctaId = ensureInventory(src)
    if not inv or ctaId == nil then
        return {}
    end
    reconcileFresh(ctaId, inv)
    local now = os.time()
    local out = {}
    for itemId, list in pairs(freshOf(ctaId)) do
        local left = {}
        for i = 1, #list do
            left[i] = math.max(0, list[i] - now)
        end
        out[itemId] = left
    end
    return out
end)

exports("AddItem", function(src, itemId, qty)
    local ok, res = addItem(src, itemId, qty)
    return { ok = ok, count = ok and res or nil, error = (not ok) and res or nil }
end)

exports("RemoveItem", function(src, itemId, qty)
    local ok, res = removeItem(src, itemId, qty)
    return { ok = ok, count = ok and res or nil, error = (not ok) and res or nil }
end)

exports("GetInventory", function(src)
    return (getInventory(src))
end)

exports("UseItem", function(src, itemId)
    local ok, res = useItem(src, itemId)
    return { ok = ok, health = ok and res.health or nil, remaining = ok and res.remaining or nil, error = (not ok) and res or nil }
end)

exports("HasItem", function(src, itemId, minQty)
    return (hasItem(src, itemId, minQty))
end)

exports("TransferItem", function(fromSrc, toSrc, itemId, qty)
    local ok, msg = transferItem(fromSrc, toSrc, itemId, qty)
    return { ok = ok, message = msg }
end)

exports("DropItem", function(src, itemId, qty)
    local ok, res = dropItemToWorld(src, itemId, qty)
    return { ok = ok, dropId = ok and res.dropId or nil, remaining = ok and res.remaining or nil, error = (not ok) and res or nil }
end)

exports("PickupDrop", function(src, dropId)
    local ok, res = pickupWorldDrop(src, dropId)
    return { ok = ok, result = ok and res or nil, error = (not ok) and res or nil }
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-inventory" then
        local persisted = initInventoryDb()
        GlobalState.inventory_addon_enabled = InventoryConfig.enabled
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:inventory:get", function(src)
                if not lib.throttle("inventory:read", src, 5, 1) then
                    return {}
                end
                return (getInventory(src))
            end)
        end
        print("americasm-inventory v2 ready (sqlite=" .. tostring(persisted) .. ", WorldProp drops, /inv, /giveitem, /dropitem)")
    end
end)
