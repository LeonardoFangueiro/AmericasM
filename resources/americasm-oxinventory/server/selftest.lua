-- americasm-oxinventory: headless self-check (`americasm-cli test resources/americasm-oxinventory`).

exports("SelfTest", function(src)
    src = tonumber(src)
    local checks, failures = 0, {}
    local function check(cond, label)
        checks = checks + 1
        if not cond then
            failures[#failures + 1] = label
        end
    end
    local ox = exports.ox_inventory

    local reg = ox:RegisterItems({ selftest_burger = { label = "Test Burger", weight = 220, stack = true, server = { export = "americasm-oxinventory.SelfTestUse" } } })
    check(type(reg) == "table" and reg.ok, "RegisterItems accepts an ox item")
    check(ox:Items("selftest_burger") ~= nil and ox:Items("selftest_burger").weight == 220, "Items(name)")
    check(ox:Items("water_bottle") ~= nil, "built-in items are listed")

    local ok = ox:AddItem(src, "selftest_burger", 3)
    check(ok == true, "AddItem to a player")
    check(ox:GetItemCount(src, "selftest_burger") == 3, "GetItemCount")
    check(ox:Search(src, "count", "selftest_burger") == 3, "Search count (single)")
    local counts = ox:Search(src, "count", { "selftest_burger", "medkit" })
    check(counts.selftest_burger == 3 and counts.medkit == 0, "Search count (list)")
    local slots = ox:Search(src, "slots", "selftest_burger")
    check(#slots == 1 and slots[1].count == 3, "Search slots")
    check(ox:GetItem(src, "selftest_burger", nil, true) == 3, "GetItem returnsCount")
    check(ox:CanCarryItem(src, "selftest_burger", 1) == true, "CanCarryItem")
    check(ox:CanCarryItem(src, "selftest_burger", 100000) == false, "CanCarryItem refuses overweight")
    local bad, why = ox:AddItem(src, "no_such_item", 1)
    check(bad == false and why == "invalid_item", "AddItem refuses unknown items")
    check(ox:RemoveItem(src, "selftest_burger", 1) == true and ox:GetItemCount(src, "selftest_burger") == 2, "RemoveItem")
    check(ox:RemoveItem(src, "selftest_burger", 50) == false, "RemoveItem refuses too many")

    ox:RegisterStash("selftest_locker", "Locker", 5, 2000)
    check(ox:AddItem("selftest_locker", "selftest_burger", 2) == true, "AddItem to a stash")
    check(ox:GetItemCount("selftest_locker", "selftest_burger") == 2, "stash count")
    check(ox:AddItem("selftest_locker", "selftest_burger", 50) == false, "stash weight limit")
    local stash = ox:GetInventory("selftest_locker")
    check(stash and stash.type == "stash" and stash.weight == 440 and #stash.items == 1, "GetInventory(stash)")
    ox:RegisterStash("selftest_personal", "Personal", 5, 2000, true)
    check(ox:AddItem({ id = "selftest_personal", owner = "abc" }, "selftest_burger", 1) == true, "owned stash by { id, owner }")
    check(ox:GetItemCount({ id = "selftest_personal", owner = "abc" }, "selftest_burger") == 1, "owned stash keeps its items")
    check(ox:GetItemCount({ id = "selftest_personal", owner = "xyz" }, "selftest_burger") == 0, "owned stashes are separate")

    local seen
    local hook = ox:registerHook("usingItem", function(payload)
        seen = payload.item.name
    end, { itemFilter = { selftest_burger = true } })
    check(type(hook) == "number", "registerHook")
    OxInventoryUseItem(src, "selftest_burger")
    check(seen == "selftest_burger", "usingItem hook runs")
    check(SelfTestUsed == "usingItem", "server.export runs on use")
    check(ox:GetItemCount(src, "selftest_burger") == 1, "use consumes one")
    ox:removeHooks(hook)

    ox:ClearInventory("selftest_locker")
    check(ox:GetItemCount("selftest_locker", "selftest_burger") == 0, "ClearInventory")
    return { ok = #failures == 0, checks = checks, failures = failures }
end)

exports("SelfTestUse", function(event)
    SelfTestUsed = event
end)
