-- qb-target exports, translated to the ox_target-style core.

--- qb-target options { options = { { type, event, label, action, canInteract, job, gang,
--- item, ... } }, distance } as ox-style options.
local function fromQb(params)
    params = type(params) == "table" and params or {}
    local distance = tonumber(params.distance) or 2.5
    local out = {}
    for _, o in ipairs(params.options or {}) do
        if type(o) == "table" then
            local groups
            if o.job or o.gang then
                groups = {}
                for _, g in ipairs({ o.job, o.gang }) do
                    if type(g) == "string" and g ~= "all" then
                        groups[#groups + 1] = g
                    elseif type(g) == "table" then
                        for k, v in pairs(g) do
                            if type(k) == "number" then
                                groups[#groups + 1] = v
                            else
                                groups[k] = v
                            end
                        end
                    end
                end
                if next(groups) == nil then
                    groups = nil
                end
            end
            out[#out + 1] = {
                name = o.name or o.label,
                label = o.label,
                icon = o.icon,
                distance = tonumber(o.distance) or distance,
                groups = groups,
                items = o.item,
                canInteract = type(o.canInteract) == "function" and function(entity, dist)
                    return o.canInteract(entity, dist, o)
                end or nil,
                onSelect = function(data)
                    local payload = {}
                    for k, v in pairs(o) do
                        if type(v) ~= "function" then
                            payload[k] = v
                        end
                    end
                    payload.entity = data.entity
                    if type(o.action) == "function" then
                        o.action(data.entity)
                    elseif o.type == "server" then
                        payload.entity = data.entity ~= 0 and (NetworkGetNetworkIdFromEntity and NetworkGetNetworkIdFromEntity(data.entity)) or 0
                        TriggerServerEvent(o.event, payload)
                    elseif o.type == "command" then
                        ExecuteCommand(o.event)
                    elseif o.type == "qbcommand" then
                        TriggerServerEvent("QBCore:CallCommand", o.event, payload)
                    elseif o.event then
                        TriggerEvent(o.event, payload)
                    end
                end,
            }
        end
    end
    return out
end
Target.fromQb = fromQb

local function vec(v, z)
    local x, y, vz = Target.xyz(v)
    return { x = x, y = y, z = z or vz }
end

exports("AddCircleZone", function(name, center, radius, zoneOptions, targetOptions)
    return Target.addZone("sphere", { name = name, coords = center, radius = radius }, fromQb(targetOptions))
end)

exports("AddBoxZone", function(name, center, length, width, zoneOptions, targetOptions)
    zoneOptions = zoneOptions or {}
    local _, _, cz = Target.xyz(center)
    local minZ, maxZ = tonumber(zoneOptions.minZ), tonumber(zoneOptions.maxZ)
    local height = (minZ and maxZ) and (maxZ - minZ) or 4.0
    local midZ = (minZ and maxZ) and (minZ + maxZ) / 2 or cz
    return Target.addZone("box", {
        name = name,
        coords = vec(center, midZ),
        size = { x = tonumber(width) or 1.0, y = tonumber(length) or 1.0, z = height },
        rotation = tonumber(zoneOptions.heading) or 0.0,
    }, fromQb(targetOptions))
end)

exports("AddPolyZone", function(name, points, zoneOptions, targetOptions)
    zoneOptions = zoneOptions or {}
    local pts = {}
    for _, p in ipairs(points or {}) do
        local x, y = Target.xyz(p)
        pts[#pts + 1] = { x = x, y = y, z = 0.0 }
    end
    return Target.addZone("poly", { name = name, points = pts, minZ = zoneOptions.minZ, maxZ = zoneOptions.maxZ },
        fromQb(targetOptions))
end)

exports("AddEntityZone", function(_name, entity, _zoneOptions, targetOptions)
    local key = Target.keyOf(entity)
    local le = Target.localEntities[key] or { entity = entity, options = {} }
    Target.append(le.options, fromQb(targetOptions))
    Target.localEntities[key] = le
end)

exports("AddTargetEntity", function(entities, targetOptions)
    local opts = fromQb(targetOptions)
    for _, e in ipairs(Target.list(entities)) do
        local key = Target.keyOf(e)
        local le = Target.localEntities[key] or { entity = e, options = {} }
        Target.append(le.options, opts)
        Target.localEntities[key] = le
    end
end)

exports("RemoveTargetEntity", function(entities, labels)
    for _, e in ipairs(Target.list(entities)) do
        local key = Target.keyOf(e)
        local le = Target.localEntities[key]
        if le then
            le.options = Target.dropOptions(le.options, labels)
            if #le.options == 0 then
                Target.localEntities[key] = nil
            end
        end
    end
end)

exports("AddTargetModel", function(models, targetOptions)
    local opts = fromQb(targetOptions)
    for _, m in ipairs(Target.list(models)) do
        local key = Target.modelKey(m)
        Target.models[key] = Target.append(Target.models[key] or {}, opts)
    end
end)

exports("RemoveTargetModel", function(models, labels)
    for _, m in ipairs(Target.list(models)) do
        local key = Target.modelKey(m)
        if Target.models[key] then
            local left = Target.dropOptions(Target.models[key], labels)
            Target.models[key] = #left > 0 and left or nil
        end
    end
end)

exports("AddTargetBone", function(_bones, targetOptions)
    Target.append(Target.entityOptions.vehicle, fromQb(targetOptions))
end)

for _, kind in ipairs({ "Ped", "Vehicle", "Object", "Player" }) do
    local key = kind:lower()
    exports("AddGlobal" .. kind, function(targetOptions)
        Target.append(Target.entityOptions[key], fromQb(targetOptions))
    end)
    exports("RemoveGlobal" .. kind, function(labels)
        Target.entityOptions[key] = Target.dropOptions(Target.entityOptions[key], labels)
    end)
end

exports("RemoveZone", function(name)
    return Target.removeZone(name)
end)

exports("AllowTargeting", function(state)
    Target.disabled = state == false
end)

exports("IsTargetActive", function()
    return lib.target.isOpen() == true
end)

-- Checks of the zone logic (`americasm-cli test resources/americasm-target`).
exports("SelfTest", function()
    local checks, failures = 0, {}
    local function check(ok, what)
        checks = checks + 1
        if not ok then
            failures[#failures + 1] = what
        end
    end
    local ran = {}
    local where = { 0.0, 0.0, 0.0 }
    local realCoords = Target.playerCoords
    Target.playerCoords = function()
        return where[1], where[2], where[3]
    end

    local id = Target.addZone("box", { name = "st_box", coords = { x = 10, y = 0, z = 0 }, size = { x = 2, y = 4, z = 2 }, rotation = 0 }, {
        { name = "open", label = "Open", onSelect = function(d) ran[#ran + 1] = d.zone end },
        { name = "hidden", label = "Hidden", canInteract = function() return false end },
    })
    check(Target.findZone("st_box") == id and Target.findZone(id) == id, "zone found by id and name")
    local zone = lib.target.getZones()[Target.zones[id].libId]
    check(zone ~= nil and #zone.options == 2, "zone backed by a lib.target zone")
    where = { 10.0, 2.5, 0.0 }
    check(zone.options[1].canInteract(zone, 1.0) == true, "inside the box (with margin) shows")
    check(zone.options[2].canInteract(zone, 1.0) == false, "canInteract false hides")
    where = { 10.0, 6.0, 0.0 }
    check(zone.options[1].canInteract(zone, 1.0) == false, "outside the box hides")
    zone.options[1].onSelect({})
    check(ran[1] == id, "onSelect gets the zone id")

    local pid = Target.addZone("poly", { name = "st_poly", points = { { x = 0, y = 0, z = 0 }, { x = 4, y = 0, z = 0 }, { x = 4, y = 4, z = 0 }, { x = 0, y = 4, z = 0 } } }, { { label = "Poly" } })
    local pz = lib.target.getZones()[Target.zones[pid].libId]
    where = { 2.0, 2.0, 0.0 }
    check(pz.options[1].canInteract(pz, 1.0), "inside the polygon")
    where = { 5.0, 2.0, 0.0 }
    check(pz.options[1].canInteract(pz, 1.0), "next to an edge")
    where = { 9.0, 9.0, 0.0 }
    check(not pz.options[1].canInteract(pz, 1.0), "far from the polygon")

    -- qb-target options run their action / event.
    local acted = nil
    local qb = fromQb({ distance = 3.0, options = { { label = "Rob", action = function(e) acted = e end, job = { police = 1 } } } })
    check(#qb == 1 and qb[1].distance == 3.0 and qb[1].groups.police == 1, "qb option translated")
    qb[1].onSelect({ entity = 42 })
    check(acted == 42, "qb action gets the entity")

    check(Target.dropOptions({ { name = "a" }, { label = "b" } }, "b")[1].name == "a", "remove by label")
    check(#Target.dropOptions({ { name = "a" } }, nil) == 0, "remove all")
    check(Target.removeZone("st_box") and not Target.removeZone("st_box"), "remove zone once")
    Target.removeZone(pid)
    Target.disabled = true
    where = { 0, 0, 0 }
    check(Target.scan() == nil, "disabled: nothing targeted")
    Target.disabled = false
    Target.playerCoords = realCoords
    return { ok = #failures == 0, checks = checks, failures = failures }
end)
