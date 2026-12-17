-- Developer tools: who may use them. Grant with `add_ace group.admin devtools allow` (or to a
-- single identifier) in server.cfg.

local function isAllowed(src)
    local pid = math.tointeger(tonumber(src))
    if pid == nil then
        return false
    end
    if pid == 0 then
        return true
    end
    if type(IsPlayerAceAllowed) == "function" and IsPlayerAceAllowed(pid, "devtools") then
        return true
    end
    return type(lib) == "table" and type(lib.isAllowed) == "function" and lib.isAllowed(pid, "devtools") == true
end

exports("IsAllowed", isAllowed)

if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
    lib.callback.register("americasm-devtools:allowed", function(src)
        if not lib.throttle("devtools:allowed", src, 5, 1) then
            return false
        end
        return isAllowed(src)
    end)
end
