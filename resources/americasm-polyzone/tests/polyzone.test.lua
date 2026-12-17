local result = Test.callClientExport("americasm-polyzone", "SelfTest")
Test.assert(type(result) == "table", "SelfTest returned a table")
if not result.ok then
    error("PolyZone SelfTest failed: " .. table.concat(result.failures or {}, "; "))
end
Test.assert((result.checks or 0) >= 12, "SelfTest ran its checks")
