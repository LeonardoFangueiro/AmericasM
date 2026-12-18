-- ox_lib-style helpers (lib.string, lib.class, lib.array, lib.grid, lib.cron, menus ...).
for _, side in ipairs({ "server", "client" }) do
    local result = side == "server" and Test.callServerExport("americasm-lib", "OxSelfTest")
        or Test.callClientExport("americasm-lib", "OxSelfTest")
    Test.assert(type(result) == "table", side .. " OxSelfTest returned a table")
    if not result.ok then
        error(side .. " OxSelfTest failed: " .. table.concat(result.failures or {}, "; "))
    end
    Test.assert((result.checks or 0) >= 10, side .. " OxSelfTest ran its checks")
end
