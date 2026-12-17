-- Client-side V2 Job Center blip/marker, Flat Industrial NUI job selector, dynamic GPS blips & lib.progressBar checkpoints.

local JOB_CENTER_COORDS = { x = -5344.0, y = 3470.0, z = 66.8 }

local clientJobState = {
    job = JobsConfig.defaultJob,
    label = "Unemployed",
    onDuty = false,
    vehicleModel = nil,
    checkpoint = nil,
}

local activeRouteBlip = nil
local activeRouteZone = nil
local jobCenterBlip = nil
local jobCenterZoneId = nil

local function notifyJobs(msg, kind)
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ title = "Jobs", description = tostring(msg), type = kind or "info" })
    elseif ShowNotification then
        ShowNotification(tostring(msg))
    end
end

local function clearRouteGuidance()
    if activeRouteBlip ~= nil then
        pcall(function() activeRouteBlip:remove() end)
        activeRouteBlip = nil
    end
    if activeRouteZone ~= nil then
        pcall(function() activeRouteZone:remove() end)
        activeRouteZone = nil
    end
end

local function syncRouteGuidance(cp)
    clearRouteGuidance()
    if type(cp) ~= "table" or type(lib) ~= "table" then
        return
    end
    local label = tostring(cp.label or "Job Checkpoint")
    if type(lib.blips) == "table" and type(lib.blips.add) == "function" then
        activeRouteBlip = lib.blips.add({ x = cp.x, y = cp.y, z = cp.z, label = "GPS: " .. label })
    end
    if type(lib.zones) == "table" and type(lib.zones.sphere) == "function" then
        activeRouteZone = lib.zones.sphere({
            coords = { x = cp.x, y = cp.y, z = cp.z },
            radius = tonumber(cp.radius) or 6.0,
            marker = { kind = "chevron", radius = 2.0, drawDist = 60.0 },
            prompt = "[E] Complete " .. label,
            onEnter = function()
                if type(lib.showTextUI) == "function" then
                    lib.showTextUI("Complete " .. label, { key = "E" })
                end
            end,
            onExit = function()
                if type(lib.hideTextUI) == "function" then
                    lib.hideTextUI()
                end
            end,
            onInteract = function()
                if type(lib.progressBar) == "function" and not lib.progressActive() then
                    lib.progressBar({
                        duration = 2500,
                        label = "Completing " .. label .. "...",
                        canCancel = true,
                        onComplete = function(completed)
                            if completed then
                                TriggerServerEvent("cta:jobs:checkpointReached")
                            end
                        end,
                    })
                else
                    TriggerServerEvent("cta:jobs:checkpointReached")
                end
            end,
        })
    end
end

local function openJobCenterMenu()
    if type(lib) ~= "table" or type(lib.registerContext) ~= "function" then
        return
    end
    local options = {}
    for jobId, def in pairs(JobsConfig.jobs) do
        options[#options + 1] = {
            title = tostring(def.label or jobId),
            description = string.format("Paycheck: $%d | Vehicle: %s", tonumber(def.paycheck) or 0, tostring(def.vehicleModel or "None")),
            onSelect = function()
                lib.callback.trigger("americasm:jobs:select", function(ok, res)
                    if ok and type(res) == "table" and res.ok then
                        notifyJobs("Selected job: " .. tostring(def.label) .. ". Type /duty to start working.", "success")
                    else
                        notifyJobs("Could not change job.", "error")
                    end
                end, jobId)
            end,
        }
    end
    table.sort(options, function(a, b)
        return a.title < b.title
    end)
    lib.registerContext({
        id = "americasm_job_center",
        title = "Harbor City Job Center",
        options = options,
    })
    lib.showContext("americasm_job_center")
end

local function registerJobCenter()
    if type(lib) ~= "table" then
        return
    end
    if type(lib.blips) == "table" and type(lib.blips.add) == "function" then
        jobCenterBlip = lib.blips.add({ x = JOB_CENTER_COORDS.x, y = JOB_CENTER_COORDS.y, z = JOB_CENTER_COORDS.z, label = "Job Center" })
    end
    if type(lib.target) == "table" and type(lib.target.addSphereZone) == "function" then
        jobCenterZoneId = lib.target.addSphereZone({
            coords = JOB_CENTER_COORDS,
            radius = 2.5,
            distance = 3.5,
            label = "Harbor City Job Center",
            drawMarker = true,
            prompt = "[E] Open Job Center",
            options = {
                {
                    name = "job_center_open",
                    label = "Browse Available Jobs",
                    onSelect = function()
                        openJobCenterMenu()
                    end,
                },
            },
        })
    end
end

RegisterNetEvent("cta:jobs:stateUpdated", function(st)
    if type(st) ~= "table" then
        return
    end
    clientJobState.job = tostring(st.job or JobsConfig.defaultJob)
    clientJobState.label = tostring(st.label or "Unemployed")
    clientJobState.onDuty = (st.onDuty == true)
    clientJobState.vehicleModel = st.vehicleModel
    clientJobState.checkpoint = st.checkpoint
    local dutyTag = clientJobState.onDuty and "ON DUTY" or "OFF DUTY"
    notifyJobs("Job: " .. clientJobState.label .. " (" .. dutyTag .. ")", "info")
    syncRouteGuidance(clientJobState.checkpoint)
    if clientJobState.checkpoint ~= nil and ShowHelpText then
        ShowHelpText("Route Target: " .. tostring(clientJobState.checkpoint.label or "Checkpoint"))
    end
end)

RegisterNetEvent("cta:jobs:vehicleApproved", function(info)
    if type(info) == "table" then
        notifyJobs("Service vehicle ready: " .. tostring(info.model or "vehicle"), "success")
    end
end)

exports("GetClientJobState", function()
    return clientJobState
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-jobs-starter" then
        registerJobCenter()
        print("americasm-jobs-starter client v2 tracker ready (Job Center, GPS blips, progressBar)")
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-jobs-starter" then
        clearRouteGuidance()
        if jobCenterBlip ~= nil and type(jobCenterBlip.remove) == "function" then
            pcall(function() jobCenterBlip:remove() end)
            jobCenterBlip = nil
        end
        if jobCenterZoneId ~= nil and type(lib) == "table" and type(lib.target) == "table" and type(lib.target.removeZone) == "function" then
            pcall(lib.target.removeZone, jobCenterZoneId)
            jobCenterZoneId = nil
        end
        if type(lib) == "table" then
            if type(lib.getOpenContextMenu) == "function" and lib.getOpenContextMenu() == "americasm_job_center" then
                pcall(lib.hideContext, false)
            end
            if type(lib.hideTextUI) == "function" then
                pcall(lib.hideTextUI)
            end
        end
    end
end)
