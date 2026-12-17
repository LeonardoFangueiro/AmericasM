-- ox_target / qb-target stand-in: zones, options and qb translation.
local result = Test.callClientExport("americasm-target", "SelfTest")
Test.assert(type(result) == "table", "SelfTest returned a table")
if not result.ok then
    error("target SelfTest failed: " .. table.concat(result.failures or {}, "; "))
end
Test.assert((result.checks or 0) >= 15, "SelfTest ran its checks")
