-- Client-side V2 downed state bleedout HUD, hospital blips, EMS distress pings & lib.progressBar CPR revive.

local localDowned = false
local localRespawnPending = false
local localRecoveryGen = 0
local lastHospital = nil
local hospitalBlips = {}
local distressBlips = {} -- [patientId] = blipHandle

local function nowMs()
    if type(GetGameTimer) == "function" then
        local ok, t = pcall(GetGameTimer)
        if ok and type(t) == "number" then
            return t
        end
    end
    if type(os) == "table" and type(os.time) == "function" then
        return os.time() * 1000
    end
    return 0
end

local function acceptGeneration(info)
    if type(info) ~= "table" or info.generation == nil then
        return true
    end
    local gen = tonumber(info.generation)
    if gen == nil then
        return true
    end
    gen = math.floor(gen)
    if gen < localRecoveryGen then
        return false
    end
    if gen > localRecoveryGen then
        localRecoveryGen = gen
    end
    return true
end

local function notifyMed(msg, kind)
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ title = "Medical", description = tostring(msg), type = kind or "info" })
    elseif ShowNotification then
        ShowNotification(tostring(msg))
    end
end

local function registerHospitalBlips()
    if type(lib) ~= "table" or type(lib.blips) ~= "table" or type(lib.blips.add) ~= "function" then
        return
    end
    for i = 1, #DeathRespawnConfig.hospitals do
        local h = DeathRespawnConfig.hospitals[i]
        hospitalBlips[#hospitalBlips + 1] = lib.blips.add({ x = h.x, y = h.y, z = h.z, label = h.label })
    end
end

RegisterCommand("emsrevive", function(_src, args)
    local raw = args and args[1]
    local targetId = raw and raw:match("^%d+$") and tonumber(raw)
    if not targetId or targetId < 1 or targetId > 65535 then
        notifyMed("Usage: /emsrevive <player_id>", "warn")
        return
    end
    if type(lib) == "table" and type(lib.progressBar) == "function" then
        lib.progressBar({
            duration = 3500,
            label = "Administering CPR to #" .. tostring(targetId) .. "...",
            canCancel = true,
            onComplete = function(completed)
                if completed then
                    TriggerServerEvent("cta:death:requestRevive", targetId)
                end
            end,
        })
    end
end, false)

local respawnAtMs = nil -- monotonic ms at which /respawn unlocks while downed
local shownSecsLeft = nil
local countdownWatcherRunning = false

local function showDownedText(text)
    if type(lib) == "table" and type(lib.showTextUI) == "function" then
        lib.showTextUI(text, { key = "EMS" })
    elseif ShowHelpText then
        ShowHelpText(text)
    end
end

local function computeRespawnSecondsLeft()
    if not localDowned or respawnAtMs == nil then
        return 0
    end
    local remMs = respawnAtMs - nowMs()
    if remMs <= 0 then
        return 0
    end
    return math.ceil(remMs / 1000)
end

-- Redraws the downed prompt only when the whole-second countdown changes.
local function refreshDownedCountdown()
    if not localDowned or respawnAtMs == nil then
        return
    end
    local left = computeRespawnSecondsLeft()
    if left == shownSecsLeft then
        return
    end
    shownSecsLeft = left
    if left > 0 then
        showDownedText(string.format(
            "You're down. Wait for EMS, or /respawn in %d:%02d",
            math.floor(left / 60),
            left % 60
        ))
    else
        showDownedText("You're down. Type /respawn to go to the hospital")
    end
end

local function startCountdownWatcher()
    if countdownWatcherRunning or type(CreateThread) ~= "function" or type(Wait) ~= "function" then
        return
    end
    countdownWatcherRunning = true
    CreateThread(function()
        while localDowned and respawnAtMs ~= nil do
            Wait(250)
            refreshDownedCountdown()
        end
        countdownWatcherRunning = false
    end)
end

local function clearDownedCountdown()
    localDowned = false
    respawnAtMs = nil
    shownSecsLeft = nil
end

RegisterNetEvent("cta:death:respawnPending", function(info)
    if not acceptGeneration(info) then
        return
    end
    localRespawnPending = true
end)

RegisterNetEvent("cta:death:respawnCancelled", function(info)
    if not acceptGeneration(info) then
        return
    end
    localRespawnPending = false
    clearDownedCountdown()
    if type(lib) == "table" and type(lib.hideTextUI) == "function" then
        lib.hideTextUI()
    end
end)

RegisterNetEvent("cta:death:downed", function(info)
    if not acceptGeneration(info) then
        return
    end
    localRespawnPending = true
    localDowned = true
    local secs = (type(info) == "table" and tonumber(info.respawnTimerSecs)) or DeathRespawnConfig.respawnTimerSecs
    respawnAtMs = nowMs() + math.max(0, math.floor(tonumber(secs) or 0)) * 1000
    shownSecsLeft = nil
    refreshDownedCountdown()
    startCountdownWatcher()
end)

RegisterNetEvent("cta:death:timerSync", function(info)
    if type(info) ~= "table" or not acceptGeneration(info) or not localDowned then
        return
    end
    local left = tonumber(info.respawnSecsLeft)
    if left ~= nil then
        respawnAtMs = nowMs() + math.max(0, math.floor(left)) * 1000
        shownSecsLeft = nil
        refreshDownedCountdown()
        startCountdownWatcher()
    end
end)

local function clearDistress(pid)
    local blip = distressBlips[pid]
    if blip then
        blip:remove()
        distressBlips[pid] = nil
    end
end

RegisterNetEvent("cta:death:clearDistress", clearDistress)

RegisterNetEvent("cta:death:emsDistress", function(info)
    if type(info) ~= "table" or not info.patientId then
        return
    end
    local pid = math.floor(tonumber(info.patientId) or 0)
    if pid <= 0 then
        return
    end
    if type(lib) == "table" and type(lib.blips) == "table" and type(lib.blips.add) == "function" then
        clearDistress(pid)
        distressBlips[pid] = lib.blips.add({
            x = info.x,
            y = info.y,
            z = info.z,
            label = "EMS Distress #" .. tostring(pid),
        })
    end
end)

RegisterNetEvent("cta:death:revived", function(info)
    if not acceptGeneration(info) then
        return
    end
    localRespawnPending = false
    clearDownedCountdown()
    if type(lib) == "table" and type(lib.hideTextUI) == "function" then
        lib.hideTextUI()
    end
    notifyMed("You were revived by EMS.", "success")
end)

RegisterNetEvent("cta:death:respawnAt", function(hosp)
    if not acceptGeneration(hosp) then
        return
    end
    localRespawnPending = false
    clearDownedCountdown()
    if type(lib) == "table" and type(lib.hideTextUI) == "function" then
        lib.hideTextUI()
    end
    if type(hosp) == "table" then
        lastHospital = hosp
        notifyMed("Respawned at " .. tostring(hosp.label or "Hospital"), "info")
    end
end)

exports("IsLocalDowned", function()
    return localDowned
end)

exports("IsRespawnPending", function()
    return localRespawnPending or localDowned
end)

exports("GetRecoveryGeneration", function()
    return localRecoveryGen
end)

exports("GetLastHospital", function()
    return lastHospital
end)

exports("GetRespawnSecondsLeft", function()
    return computeRespawnSecondsLeft()
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-death-respawn" then
        clearDownedCountdown()
        localRespawnPending = false
        for i = 1, #hospitalBlips do
            if hospitalBlips[i] and type(hospitalBlips[i].remove) == "function" then
                pcall(function() hospitalBlips[i]:remove() end)
            end
        end
        hospitalBlips = {}
        for pid, blip in pairs(distressBlips) do
            if blip and type(blip.remove) == "function" then
                pcall(function() blip:remove() end)
            end
            distressBlips[pid] = nil
        end
        if type(lib) == "table" and type(lib.hideTextUI) == "function" then
            pcall(lib.hideTextUI)
        end
    end
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-death-respawn" then
        registerHospitalBlips()
        print("americasm-death-respawn client v2 state ready (hospital blips, bleedout HUD, EMS distress)")
    end
end)
