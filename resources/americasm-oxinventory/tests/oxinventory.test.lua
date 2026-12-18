-- ox_inventory stand-in over americasm-inventory.
Test.connectPlayer(3, "Ox Tester")
Test.advanceTicks(2)
local result = Test.callServerExport("americasm-oxinventory", "SelfTest", 3)
Test.assert(type(result) == "table", "SelfTest returned a table")
if not result.ok then
    error("oxinventory SelfTest failed: " .. table.concat(result.failures or {}, "; "))
end
Test.assert((result.checks or 0) >= 25, "SelfTest ran its checks")
