-- Client-side V2 RP-locked Character Creator event handler & Flat Industrial NUI dialog bridge.

local creatorOpen = false
local characterLocked = false

local function notify(msg, kind)
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ title = "Character Creator", description = tostring(msg), type = kind or "info" })
    elseif ShowNotification then
        ShowNotification(tostring(msg))
    end
end

RegisterNetEvent("cta:creator:open", function(info)
    creatorOpen = true
    local city = (type(info) == "table" and info.city) or CreatorConfig.defaultCity
    print("[Creator] Opened first-login character studio for " .. tostring(city))
    notify("Welcome to " .. tostring(city) .. ". Make your character, then lock it in.", "info")
    -- With asx-identity the name is already known and the platform creator is on screen, so a
    -- second name dialog would sit on top of it.
    local deferred = type(GlobalState) == "table" and GlobalState["americasm:creator_deferred"] == true
    if not deferred and type(lib) == "table" and type(lib.inputDialog) == "function" then
        lib.inputDialog("Create RP Character (" .. tostring(city) .. ")", {
            { type = "input", label = "First Name", default = "" },
            { type = "input", label = "Last Name", default = "" },
            { type = "input", label = "Ped Model", default = "human_default" },
        }, function(values)
            if type(values) == "table" and values[1] and values[2] then
                TriggerServerEvent("cta:creator:submit", tostring(values[1]), tostring(values[2]), tostring(values[3] or "human_default"))
            else
                creatorOpen = false
                TriggerServerEvent("cta:creator:cancel")
            end
        end)
    end
end)

RegisterNetEvent("cta:creator:locked", function(info)
    creatorOpen = false
    characterLocked = true
    local name = (type(info) == "table" and info.name) or "Character"
    if type(info) == "table" and info.restored == true then
        return
    end
    print("[Creator] Character locked: " .. tostring(name))
    notify("Character locked: " .. tostring(name) .. ". Visit Clothing Stores or Barber Shops for style updates.", "success")
end)

RegisterNetEvent("cta:creator:rejected", function(reason)
    creatorOpen = false
    print("[Creator] Rejected: " .. tostring(reason))
    notify(tostring(reason), "error")
end)

exports("IsCreatorOpen", function()
    return creatorOpen
end)

exports("IsCharacterLocked", function()
    return characterLocked
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-character-creator" then
        print("americasm-character-creator client v2 ready")
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-character-creator" then
        if creatorOpen then
            creatorOpen = false
            if type(lib) == "table" and type(lib.closeInputDialog) == "function" then
                pcall(lib.closeInputDialog)
            end
        end
    end
end)
