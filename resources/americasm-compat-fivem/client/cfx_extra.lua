-- FiveM client names added for the 4.0 parity push (team/40p-cli).
-- Batch 1: the entity finders (FindFirst/FindNext/EndFind for peds, vehicles, objects and
-- pickups) over the entities this client knows (Compat.GetGamePool), and GetCurrentGameName.

local finders = {}
local nextFinder = 1

local function startFind(pool)
    local list = Compat.GetGamePool(pool)
    if #list == 0 then
        return -1, 0
    end
    local handle = nextFinder
    nextFinder = nextFinder + 1
    finders[handle] = { list = list, index = 1 }
    return handle, list[1]
end

local function stepFind(handle)
    local f = finders[handle]
    if not f then
        return false, 0
    end
    f.index = f.index + 1
    local entity = f.list[f.index]
    if entity == nil then
        return false, 0
    end
    return true, entity
end

local function endFind(handle)
    finders[handle] = nil
end

--- Open finders (for tests).
function Compat.OpenFinderCount()
    local n = 0
    for _ in pairs(finders) do
        n = n + 1
    end
    return n
end

Compat.FindFirstPed = function() return startFind("CPed") end
Compat.FindNextPed = stepFind
Compat.EndFindPed = endFind
Compat.FindFirstVehicle = function() return startFind("CVehicle") end
Compat.FindNextVehicle = stepFind
Compat.EndFindVehicle = endFind
Compat.FindFirstObject = function() return startFind("CObject") end
Compat.FindNextObject = stepFind
Compat.EndFindObject = endFind
Compat.FindFirstPickup = function() return startFind("CPickup") end
Compat.FindNextPickup = stepFind
Compat.EndFindPickup = endFind

--- The game this runs in, as FiveM names it.
Compat.GetCurrentGameName = function() return "gta5" end

Compat._registerSideInstaller(function(installIfMissing)
    local added = {}
    for _, name in ipairs({
        "FindFirstPed", "FindNextPed", "EndFindPed",
        "FindFirstVehicle", "FindNextVehicle", "EndFindVehicle",
        "FindFirstObject", "FindNextObject", "EndFindObject",
        "FindFirstPickup", "FindNextPickup", "EndFindPickup",
        "GetCurrentGameName",
    }) do
        if installIfMissing(name, Compat[name]) then
            added[#added + 1] = name
        end
    end
    return added
end)

--- Runs a whole finder walk and returns the entities (and the finder state afterwards), for tests.
function Compat.FindWalk(kind)
    local first = Compat["FindFirst" .. kind]
    local nxt = Compat["FindNext" .. kind]
    local done = Compat["EndFind" .. kind]
    local handle, entity = first()
    local out = {}
    if handle ~= -1 then
        out[1] = entity
        while true do
            local ok, e = nxt(handle)
            if not ok then break end
            out[#out + 1] = e
        end
        done(handle)
    end
    return { handle = handle, entities = out, open = Compat.OpenFinderCount() }
end

if type(exports) == "function" or type(exports) == "table" then
    exports("FindFirstPed", Compat.FindFirstPed)
    exports("FindNextPed", Compat.FindNextPed)
    exports("EndFindPed", Compat.EndFindPed)
    exports("FindFirstVehicle", Compat.FindFirstVehicle)
    exports("FindNextVehicle", Compat.FindNextVehicle)
    exports("EndFindVehicle", Compat.EndFindVehicle)
    exports("FindFirstObject", Compat.FindFirstObject)
    exports("EndFindObject", Compat.EndFindObject)
    exports("FindWalk", Compat.FindWalk)
    exports("OpenFinderCount", Compat.OpenFinderCount)
    exports("GetCurrentGameName", Compat.GetCurrentGameName)
end
