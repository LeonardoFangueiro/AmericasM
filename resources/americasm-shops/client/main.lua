-- Client-side V2 shop blips, 3D markers, lib.target prompts, Flat Industrial NUI catalog & SubmitShopAppearance bridge.

local activeShopZone = nil
local shopBlips = {}
local shopZoneIds = {}

local APPEARANCE_PATCHES = {
    outfit_street = { top_drawable = 4, top_texture = 0 },
    outfit_denim = { pants_drawable = 2, pants_texture = 0 },
    outfit_sneakers = { shoes_drawable = 3, shoes_texture = 1 },
    outfit_shades = { accessories_drawable = 5, accessories_texture = 0 },
    barber_fade = { hair_style = 2, hair_color = 1 },
    barber_waves = { hair_style = 5, hair_color = 3 },
    barber_beard = { beard_style = 3 },
}

local function notify(msg, kind)
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ title = "Shops", description = tostring(msg), type = kind or "info" })
    elseif ShowNotification then
        ShowNotification(tostring(msg))
    end
end

local function openShopContextMenu(zoneInfo)
    if type(lib) ~= "table" or type(lib.registerContext) ~= "function" then
        return
    end
    local kind = string.lower(tostring(zoneInfo.kind or ""))
    local options = {}
    for _, item in pairs(ShopsCatalog.items) do
        if string.lower(tostring(item.kind or "")) == kind then
            options[#options + 1] = {
                title = string.format("%s — $%d", tostring(item.label), tonumber(item.price) or 0),
                description = "Slot: " .. tostring(item.slot or "item"),
                onSelect = function()
                    TriggerServerEvent("cta:shops:buy", item.id, 1)
                end,
            }
        end
    end
    table.sort(options, function(a, b)
        return a.title < b.title
    end)
    if #options == 0 then
        options[1] = { title = "No items stocked", disabled = true }
    end
    lib.registerContext({
        id = "americasm_shop_catalog",
        title = tostring(zoneInfo.zone_name or "Shop"),
        options = options,
    })
    lib.showContext("americasm_shop_catalog")
end

local function registerShopWorldMarkers()
    if type(lib) ~= "table" then
        return
    end
    local zones = {}
    if type(GetShopZones) == "function" then
        local srvZones = GetShopZones()
        if type(srvZones) == "table" then
            for i = 1, #srvZones do
                zones[#zones + 1] = srvZones[i]
            end
        end
    end
    if type(ShopsCatalog.extraZones) == "table" then
        for i = 1, #ShopsCatalog.extraZones do
            zones[#zones + 1] = ShopsCatalog.extraZones[i]
        end
    end
    for i = 1, #zones do
        local z = zones[i]
        local x = tonumber(z.x) or 0.0
        local y = tonumber(z.y) or 0.0
        local zz = tonumber(z.z) or 0.0
        local name = tostring(z.name or z.id or "Shop")
        if type(lib.blips) == "table" and type(lib.blips.add) == "function" then
            shopBlips[#shopBlips + 1] = lib.blips.add({ x = x, y = y, z = zz, label = name })
        end
        if type(lib.target) == "table" and type(lib.target.addSphereZone) == "function" then
            local zid = lib.target.addSphereZone({
                coords = { x = x, y = y, z = zz },
                radius = math.min(tonumber(z.radius) or 4.0, 4.0),
                distance = 4.5,
                label = name,
                drawMarker = true,
                prompt = "[E] " .. name,
                markerCoords = type(z.marker) == "table" and z.marker or nil,
                markerRadius = type(z.marker) == "table" and tonumber(z.marker.radius) or nil,
                options = {
                    {
                        name = "open_shop",
                        label = "Browse " .. name,
                        onSelect = function()
                            TriggerServerEvent("cta:shops:open")
                        end,
                    },
                },
            })
            if zid ~= nil then
                shopZoneIds[#shopZoneIds + 1] = zid
            end
        end
    end
end

-- Shop interaction uses `lib.target.addSphereZone` (+ `/shop`) via `+cta_lib_interact` ("E"),
-- avoiding a duplicate global "E" keybind collision with Garages and Job Centers.

RegisterNetEvent("cta:ui:shopZoneChanged", function(zoneId, zoneKind)
    if zoneId and zoneId ~= "" then
        notify("Entered " .. tostring(zoneKind or "shop") .. " zone (" .. tostring(zoneId) .. "). Press [E]", "info")
    end
end)

RegisterNetEvent("cta:shops:openResult", function(res)
    if type(res) ~= "table" then
        return
    end
    if res.ok then
        activeShopZone = res
        local msg = "Opened " .. tostring(res.zone_name) .. " (" .. tostring(res.kind) .. ")"
        print("[Shops] " .. msg)
        notify(msg, "info")
        openShopContextMenu(res)
    else
        activeShopZone = nil
        local msg = "Shop access denied: " .. tostring(res.error or "not in shop zone")
        print("[Shops] " .. msg)
        notify(msg, "warn")
    end
end)

RegisterNetEvent("cta:shops:purchaseResult", function(res)
    if type(res) ~= "table" then
        return
    end
    if res.ok and res.pending then
        -- Payment is held until the server confirms the new look; the success notice follows.
        notify("Applying " .. tostring(res.label) .. "...", "info")
        local patch = APPEARANCE_PATCHES[tostring(res.item_id or "")]
        if patch ~= nil and (res.kind == "clothing" or res.kind == "barber") and type(SubmitShopAppearance) == "function" then
            pcall(SubmitShopAppearance, tostring(res.zone_id or ""), tostring(res.kind), patch)
        end
    elseif res.ok then
        local msg = "Purchased " .. tostring(res.label) .. " ($" .. tostring(res.price) .. ", cash left $" .. tostring(res.cash_remaining) .. ")"
        print("[Shops] " .. msg)
        notify(msg, "success")
    else
        local msg = "Purchase rejected: " .. tostring(res.error or "denied")
        print("[Shops] " .. msg)
        notify(msg, "error")
    end
end)

exports("getActiveShopZone", function()
    return activeShopZone
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-shops" then
        registerShopWorldMarkers()
        print("americasm-shops client v2 bridge active (blips, 3D markers, lib.target, SubmitShopAppearance)")
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-shops" then
        activeShopZone = nil
        for i = 1, #shopBlips do
            if shopBlips[i] and type(shopBlips[i].remove) == "function" then
                pcall(function() shopBlips[i]:remove() end)
            end
        end
        shopBlips = {}
        if type(lib) == "table" and type(lib.target) == "table" and type(lib.target.removeZone) == "function" then
            for i = 1, #shopZoneIds do
                pcall(lib.target.removeZone, shopZoneIds[i])
            end
        end
        shopZoneIds = {}
        if type(lib) == "table" and type(lib.getOpenContextMenu) == "function" and lib.getOpenContextMenu() == "americasm_shop_catalog" then
            pcall(lib.hideContext, false)
        end
    end
end)
