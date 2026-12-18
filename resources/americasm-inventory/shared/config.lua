-- Shared item registry & capacity configuration for the server-authoritative inventory add-on.

InventoryConfig = {
    enabled = true,
    maxSlots = 30,
    maxWeightGrams = 50000,
    minQty = 1,
    maxQty = 100000,
    -- Full health for /use (the server's health scale: 100 = full, 0 = down).
    maxHealth = 100,
    -- Food with `shelfLifeMinutes` goes bad that many real minutes after it was bought or made
    -- (also while its owner is offline). Bad food is taken out of the inventory. false = never.
    spoilage = true,
    spoilCheckSeconds = 30,
    items = {
        -- `heal` items can be used with /use <item_id>: one is consumed and health goes up by
        -- `heal` (never above `maxHealth`).
        water_bottle = { label = "Water Bottle", weightGrams = 500, stackable = true, maxStack = 20, heal = 5 },
        bread_loaf = { label = "Bread Loaf", weightGrams = 350, stackable = true, maxStack = 20, heal = 10, shelfLifeMinutes = 240 },
        harbor_burger = { label = "Harbor Burger", weightGrams = 300, stackable = true, maxStack = 10, heal = 15, shelfLifeMinutes = 120 },
        bandage = { label = "Medical Bandage", weightGrams = 150, stackable = true, maxStack = 25, heal = 20 },
        medkit = { label = "First Aid Kit", weightGrams = 1800, stackable = true, maxStack = 5, heal = 100 },
        repair_kit = { label = "Vehicle Repair Kit", weightGrams = 3500, stackable = true, maxStack = 3 },
        radio_handset = { label = "Handheld Radio", weightGrams = 600, stackable = false, maxStack = 1, usable = "radio" },
        id_card = { label = "Citizen ID Card", weightGrams = 20, stackable = false, maxStack = 1 },
        toolkit = { label = "Mechanic Toolkit", weightGrams = 4200, stackable = false, maxStack = 1 },
    },
}

function NormalizeInventoryItemId(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local key = string.lower(string.gsub(raw, "%s+", ""))
    if #key == 0 or #key > 48 or string.match(key, "^[%w_]+$") == nil then
        return nil
    end
    if InventoryConfig.items[key] == nil then
        return nil
    end
    return key
end

function InventoryEscapeJson(str)
    local s = tostring(str or "")
    s = string.gsub(s, "\\", "\\\\")
    s = string.gsub(s, '"', '\\"')
    s = string.gsub(s, "[%c]", "")
    return s
end
