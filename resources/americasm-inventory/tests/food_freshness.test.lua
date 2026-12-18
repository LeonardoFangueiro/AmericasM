-- Food with a shelf life gets one expiry per unit; the oldest units leave first.

Test.connectPlayer(1, "FoodTester")
Test.advanceTicks(2)

local a = Test.callServerExport("americasm-inventory", "AddItem", 1, "harbor_burger", 2)
Test.assert(type(a) == "table" and a.ok == true, "AddItem burger")
local f = Test.callServerExport("americasm-inventory", "GetFreshness", 1)
Test.assert(type(f) == "table" and type(f.harbor_burger) == "table", "burger is tracked")
Test.assertEq(#f.harbor_burger, 2, "one expiry per burger")
Test.assert(f.harbor_burger[1] > 7000 and f.harbor_burger[1] <= 7200, "burger lasts two hours")

Test.callServerExport("americasm-inventory", "AddItem", 1, "water_bottle", 1)
f = Test.callServerExport("americasm-inventory", "GetFreshness", 1)
Test.assertEq(f.water_bottle, nil, "water does not go bad")

local r = Test.callServerExport("americasm-inventory", "RemoveItem", 1, "harbor_burger", 1)
Test.assert(type(r) == "table" and r.ok == true, "RemoveItem burger")
f = Test.callServerExport("americasm-inventory", "GetFreshness", 1)
Test.assertEq(#f.harbor_burger, 1, "used burger leaves the list")

Test.callServerExport("americasm-inventory", "RemoveItem", 1, "harbor_burger", 1)
f = Test.callServerExport("americasm-inventory", "GetFreshness", 1)
Test.assertEq(f.harbor_burger, nil, "no burgers, nothing tracked")

-- Items from other resources can go bad too (ox_inventory's `degrade` is in minutes).
local reg = Test.callServerExport("americasm-inventory", "RegisterItems", {
    test_sandwich = { label = "Sandwich", weight = 200, degrade = 30 },
})
Test.assert(type(reg) == "table" and reg.ok ~= false, "RegisterItems sandwich")
Test.callServerExport("americasm-inventory", "AddItem", 1, "test_sandwich", 1)
f = Test.callServerExport("americasm-inventory", "GetFreshness", 1)
Test.assert(type(f.test_sandwich) == "table" and f.test_sandwich[1] <= 1800 and f.test_sandwich[1] > 1700, "degrade sets the shelf life")

-- Test files share one server: leave the inventory empty for the next file.
Test.callServerExport("americasm-inventory", "RemoveItem", 1, "water_bottle", 1)
Test.callServerExport("americasm-inventory", "RemoveItem", 1, "test_sandwich", 1)
